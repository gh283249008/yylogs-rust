//! A pending hit may belong to the preceding pull. Only independent ordinary
//! skill accounting can prove that. Never select hits by the size of a gap.
use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use yysls_config::rdps_policy::RecordedPendingMembershipPolicy;

use crate::attribution_stream::{
    parse_rfc3339_ms, ActivePull, AdmittedHit, AttributionEstimateSnapshot,
};
use crate::personal_buffs::PersonalBuffEngine;
use crate::recorded::close;

pub(crate) struct Membership {
    pub excluded: HashSet<usize>,
    pub proof: Value,
}

fn unique<T>(mut it: impl Iterator<Item = T>) -> Option<T> {
    let first = it.next()?;
    it.next().is_none().then_some(first)
}

fn safe(v: Option<u64>) -> Option<u64> {
    v.filter(|n| *n <= 9_007_199_254_740_991)
}

fn find<'a>(list: &'a Value, field: &str, key: &str) -> Option<&'a Value> {
    unique(list.as_array()?.iter().filter(|v| v[field].as_str() == Some(key)))
}

fn skill(list: &Value, id: i64) -> Option<&Value> {
    let key = id.to_string();
    unique(list.as_array()?.iter().filter(|v| {
        let value = &v["skillId"];
        value.as_i64() == Some(id) || value.as_str() == Some(&key)
    }))
}

fn authenticates(detail: &Value, total: f64, kept: impl Iterator<Item = f64>) -> bool {
    let Some(count) = safe(detail["count"].as_u64()) else { return false };
    let Some(min) = detail["min"].as_f64() else { return false };
    let Some(max) = detail["max"].as_f64() else { return false };
    if count == 0 || min <= 0.0 || max < min {
        return false;
    }
    let mut n = 0;
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    let mut sum = 0.0;
    for amount in kept {
        sum += amount;
        low = low.min(amount);
        high = high.max(amount);
        n += 1;
    }
    n == count && close(low, min) && close(high, max) && close(sum, total)
}

type Key<'a> = (&'a str, &'a str, i64);

fn key(hit: &AdmittedHit) -> Option<Key<'_>> {
    let skill = hit.raw_skill_id.filter(|s| *s > 0)?;
    Some((&hit.source_actor_hash, &hit.target_actor_hash, skill))
}

struct Check<'a> {
    pull: &'a ActivePull,
    snapshot: &'a AttributionEstimateSnapshot,
    engine: &'a PersonalBuffEngine,
    settlement: &'a Value,
    last: u64,
    end: f64,
    roster: HashSet<&'a str>,
}

impl Check<'_> {
    fn prove(&self, group: Key<'_>, pending: &[usize]) -> Option<Value> {
        let (src, tgt, id) = group;
        if tgt.is_empty() || src.is_empty() {
            return None;
        }
        let actor = find(&self.settlement["actors"], "actorHash", src)?;
        let view = unique(self.snapshot.actors.iter().filter(|a| a.id == src))?;
        let counters = self.pull.counters.as_ref()?;
        let counter = unique(counters.actors.iter().filter(|a| a.id_hash == src))?;
        if !close(actor["totals"]["damage"].as_f64()?, view.damage)
            || !close(counter.damage, view.damage)
        {
            return None;
        }
        let initial = self.pull.stat_history.iter().find(|t| t.actors.contains_key(src))?;
        let first = safe(initial.transport_record_ordinal)?;
        if initial.actors.get(src) != Some(&0.0) {
            return None;
        }
        let target = find(&actor["targets"], "targetActorHash", tgt)?;
        let details = find(&actor["ownSkillDetails"]["targets"], "targetActorHash", tgt)?;
        let total = skill(&target["categories"]["damage"]["skills"], id)?["amount"].as_f64()?;
        let detail = skill(&details["categories"]["damage"], id)?;
        let mut observed = 0.0;
        let mut previous = 0;
        let mut refs = HashSet::new();
        let mut kept = Vec::new();
        let mut removed = Vec::new();
        let mut amount = 0.0;
        for h in &self.pull.hits {
            if h.source_actor_hash != src || self.roster.contains(h.target_actor_hash.as_str()) {
                continue;
            }
            observed += h.amount;
            if key(h) != Some(group) {
                continue;
            }
            let raw = &h.hit_input;
            let ord = safe(h.transport_record_ordinal)?;
            let seq = safe(raw.sequence)?;
            if ord < previous || ord > self.last || !refs.insert((ord, seq))
                || h.timestamp_ms > self.end || !h.timestamp_ms.is_finite()
                || !h.amount.is_finite() || h.amount <= 0.0
                || raw.source_actor_hash != src || raw.target_actor_hash.as_deref() != Some(tgt)
                || raw.transport_record_ordinal != Some(ord)
                || raw.observed_at.as_deref().and_then(parse_rfc3339_ms) != Some(h.timestamp_ms)
                || raw.amount != h.amount || raw.raw_skill_id != Some(id)
                || raw.raw_calcpoint_id != h.raw_calcpoint_id
                || self.engine.normal_damage_eligible(h.raw_calcpoint_id, raw.schema_preset) != Some(true)
            {
                return None;
            }
            previous = ord;
            if h.timestamp_ms < self.pull.start_ms {
                if ord >= first {
                    return None;
                }
                removed.push(json!({"record": ord, "sequence": seq, "amount": h.amount}));
                amount += h.amount;
            } else {
                kept.push(h.amount);
            }
        }
        if removed.len() != pending.len() || !close(observed, view.observed_damage)
            || !authenticates(detail, total, kept.into_iter())
        {
            return None;
        }
        Some(json!({
            "source": src, "target": tgt, "skill": id.to_string(), "serverTotal": total,
            "detail": {"count": detail["count"], "min": detail["min"], "max": detail["max"]},
            "excluded": removed, "excludedAmount": amount,
        }))
    }
}

pub(crate) fn confirmed_exclusions(
    pull: &ActivePull,
    snapshot: &AttributionEstimateSnapshot,
    settlements: &[Value],
    policy: &RecordedPendingMembershipPolicy,
    engine: &PersonalBuffEngine,
) -> Option<Membership> {
    let end = pull.end_ms?;
    if settlements.is_empty() || !policy.enabled || snapshot.status != "estimated" || pull.transport_gaps != 0
        || pull.history_incomplete || pull.overflow || pull.hits.len() > policy.max_hits
        || snapshot.encounter_anchor.as_deref() != Some(&pull.start_observed_at)
        || !pull.hits.iter().any(|h| h.timestamp_ms < pull.start_ms)
    {
        return None;
    }
    let counters = pull.counters.as_ref()?;
    let last = safe(counters.transport_record_ordinal)?;
    let cutoff = parse_rfc3339_ms(&counters.observed_at)?;
    if !end.is_finite() || end < pull.start_ms || cutoff < end
        || snapshot.through_observed_at.as_deref() != Some(&counters.observed_at)
    {
        return None;
    }
    let settlement = settlements.iter().rev().find(|e| {
        e["encounterContext"]["startObservedAt"] == pull.start_observed_at
            && e["observedAt"].as_str().and_then(parse_rfc3339_ms).is_some_and(|t| t <= cutoff)
    })?;
    if safe(settlement["transportRecordOrdinal"].as_u64())? > last
        || parse_rfc3339_ms(settlement["observedAt"].as_str()?)? < end
    {
        return None;
    }
    let check = Check {
        pull, snapshot, engine, settlement, last, end,
        roster: snapshot.actors.iter().map(|a| a.id.as_str()).collect(),
    };
    let mut groups: HashMap<Key<'_>, Vec<usize>> = HashMap::new();
    for (idx, h) in pull.hits.iter().enumerate() {
        if h.timestamp_ms >= pull.start_ms {
            continue;
        }
        if let Some(k) = key(h) {
            if check.roster.contains(k.0) && !check.roster.contains(k.1) {
                groups.entry(k).or_default().push(idx);
            }
        }
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, indices)| indices[0]);
    let mut excluded = HashSet::new();
    let mut proofs = Vec::new();
    let mut amount = 0.0;
    for (k, pending) in groups {
        if pending.len() > policy.max_pending_hits {
            continue;
        }
        if let Some(proof) = check.prove(k, &pending) {
            for idx in pending {
                excluded.insert(idx);
                amount += pull.hits[idx].amount;
            }
            proofs.push(proof);
        }
        if excluded.len() > policy.max_pending_hits {
            return None;
        }
    }
    if excluded.is_empty() {
        return None;
    }
    let proof = json!({
        "basis": "independent-ordinary-skill-settlement", "groups": proofs,
        "excludedHits": excluded.len(), "excludedAmount": amount
    });
    Some(Membership { excluded, proof })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sum_alone_cannot_exclude_pending_notifications() {
        let mut detail = json!({"count":3, "min":2, "max":10});
        let accepts = |d: &Value, values: &[f64]| authenticates(d, 16.0, values.iter().copied());
        assert!(accepts(&detail, &[2.0, 10.0, 4.0]));
        assert!(!accepts(&detail, &[2.0, 2.0, 2.0, 10.0]));
        assert!(!accepts(&detail, &[3.0, 3.0, 10.0]));
        assert!(!accepts(&detail, &[2.0, 5.0, 9.0]));
        assert!(!accepts(&detail, &[2.0, 4.02, 10.0]));
        detail["min"] = Value::Null;
        assert!(!accepts(&detail, &[2.0, 10.0, 4.0]));
    }

    #[test]
    fn reject_ambiguous_independent_entries_and_unobserved_ordinals() {
        assert!(skill(&json!([{"skillId":"42"}]), 42).is_some());
        assert!(skill(&json!([{"skillId":42}, {"skillId":"42"}]), 42).is_none());
        assert!(find(&json!([{"id":"a"}, {"id":"a"}]), "id", "a").is_none());
        assert_eq!(safe(None), None);
        assert_eq!(safe(Some(0)), Some(0));
        assert_eq!(safe(Some(1 << 53)), None);
    }
}

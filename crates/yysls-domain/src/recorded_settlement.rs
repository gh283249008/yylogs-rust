//! Replace an estimated interval only when the independent settlement
//! and the frozen counter history support the same allocation.
use super::*;
use crate::attribution_stream::GapSecondRow;
use crate::gap_reconstruct::{GapWindow, ReconstructedGapResult};
use serde_json::Value;

pub(super) const MISSING_DETAIL: &str = "missing-independent-skill-detail";
const MISMATCH: &str = "settlement-model-mismatch";
const MISSING_TOTAL: &str = "missing-skill-settlement-total";

pub(super) struct Check<'a> {
    pub pull: &'a ActivePull,
    pub policy: &'a RecordedDamagePolicy,
    pub snapshot: &'a AttributionEstimateSnapshot,
    pub bundle: &'a RdpsRuleBundle,
    pub baseline: &'a ActiveBaselineProfile,
    pub engine: &'a PersonalBuffEngine,
    pub excluded: &'a Ledger,
}

struct Change {
    key: String,
    index: usize,
    old: ReconstructedGapResult,
    fraction: f64,
    credits: Vec<CreditEntry>,
    proof: Value,
}

pub(super) struct Whole {
    pub prior: Vec<CreditEntry>,
    pub credits: Vec<CreditEntry>,
    pub intervals: Vec<(usize, Value)>,
    pub records: Vec<Value>,
    pub summary: Value,
}

#[derive(Default)]
pub(super) struct Plan {
    changes: Vec<Change>,
    whole: Vec<Whole>,
    rejected: Vec<Value>,
}

fn lookup<'a>(rows: &'a Value, key: &str, id: &str) -> Result<Option<&'a Value>, &'static str> {
    let mut matching = rows.as_array().into_iter().flatten().filter(|r| {
        let v = &r[key];
        v.as_str() == Some(id) || (key == "skillId" && v.as_i64().is_some_and(|n| n.to_string() == id))
    });
    let row = matching.next();
    if matching.next().is_some() {
        return Err(MISMATCH);
    }
    Ok(row)
}

fn validate(
    settlement: &Value, group: &Group<'_>, allow_missing: bool,
) -> Result<bool, &'static str> {
    let actor = lookup(&settlement["actors"], "actorHash", group.source)?.ok_or(MISSING_TOTAL)?;
    let target = lookup(&actor["targets"], "targetActorHash", group.target)?.ok_or(MISSING_TOTAL)?;
    let skill = lookup(&target["categories"]["damage"]["skills"], "skillId", group.skill)?
        .ok_or(MISSING_TOTAL)?;
    let amount = skill["amount"].as_f64().ok_or(MISMATCH)?;
    let details = lookup(&actor["ownSkillDetails"]["targets"], "targetActorHash", group.target)?;
    let detail = if let Some(d) = details {
        lookup(&d["categories"]["damage"], "skillId", group.skill)?
    } else {
        None
    };
    let independent = detail.and_then(|d| Some((
        ordinal(d["count"].as_u64())?, d["min"].as_f64()?, d["max"].as_f64()?,
    )));
    if independent.is_none() && !allow_missing {
        return Err("missing-independent-settlement-detail");
    }
    if group.unknown || group.outputs.is_empty() {
        return Err(MISMATCH);
    }
    let mut count = 0u64;
    let mut total = 0.0;
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for o in &group.outputs {
        if o.count == 0 || o.amount <= 0.0 || !o.amount.is_finite() {
            return Err(MISMATCH);
        }
        count = count.checked_add(o.count as u64).ok_or(MISMATCH)?;
        total += o.amount * o.count as f64;
        min = min.min(o.amount);
        max = max.max(o.amount);
    }
    if !close(total, amount) || independent.is_some_and(|(n, low, high)| {
        n != count || !close(min, low) || !close(max, high)
    }) {
        return Err(MISMATCH);
    }
    Ok(independent.is_some())
}

pub(super) fn proof(group: &Group<'_>, output: &Output<'_>) -> Value {
    let mut proof = json!({
        "source":group.source, "target":group.target, "skill":group.skill,
        "boundaryModel":output.bounds, "amount":output.amount,
    });
    if let Some(record) = output.remove {
        proof["removeRecord"] = json!(record);
    }
    if let Some(record) = output.generation {
        proof["generationRecord"] = json!(record);
    }
    proof
}

pub(super) fn valid_credits(snapshot: &AttributionEstimateSnapshot, credits: &[CreditEntry]) -> bool {
    credits.iter().all(|x| {
        x.credited_damage.is_finite() && x.credited_damage >= 0.0
            && (snapshot.actors.iter().any(|a| a.id == x.provider_id)
                || snapshot.mechanics.iter().any(|a| a.id == x.provider_id))
            && snapshot.actors.iter().any(|a| a.id == x.beneficiary_id)
    })
}

impl Check<'_> {
    pub fn previous(&self, gap: &GapSecondRow, raw: &GapWindow<'_>) -> Option<ReconstructedGapResult> {
        let prev = reconstruct_gap_jump(
            self.bundle, self.baseline, self.engine, &gap.source_actor_hash,
            gap.target_actor_hash.as_deref(), gap.missing, raw,
            self.snapshot.encounter_schools.get(&gap.source_actor_hash),
        ).ok()?;
        close(prev.gain, gap.gain).then_some(prev)
    }

    pub fn plan(&self, settlement: &Value, groups: &[Group<'_>]) -> Plan {
        let mut plan = Plan::default();
        let mut counts = HashMap::new();
        for group in groups {
            *counts.entry(group.source).or_insert(0usize) += 1;
        }
        for group in groups {
            let independent = match validate(settlement, group, self.policy.allow_missing_independent_detail) {
                Ok(value) => value,
                Err(reason) => {
                    plan.reject(group, reason);
                    continue;
                }
            };
            let mine = self.pull.hits.iter()
                .filter(|h| h.source_actor_hash == group.source)
                .map(|h| SimpleHitRef {
                    amount: h.amount, timestamp_ms: h.timestamp_ms,
                    transport_record_ordinal: h.transport_record_ordinal,
                }).collect::<Vec<_>>();
            let raw = gap_windows(&self.pull.stat_history, &mine, group.source);
            let partitions = self.partitions(group, &raw).unwrap_or_default();
            let first = plan.changes.len();
            let previous_rejections = plan.rejected.len();
            for (oi, output) in group.outputs.iter().enumerate() {
                let matches = self.snapshot.gap_seconds.iter().enumerate().filter(|(i, gap)| {
                    gap.source_actor_hash == group.source
                        && gap.target_actor_hash.as_deref().is_none_or(|t| t == group.target)
                        && output.in_range(gap.to_ms)
                        && (close(gap.missing, output.amount)
                            || partitions.get(i).is_some_and(|part| part.output == oi))
                }).collect::<Vec<_>>();
                if matches.is_empty() || matches.len() > output.count {
                    plan.reject(group, "nonunique-or-missing-residual");
                    continue;
                }
                if matches.len() < output.count {
                    plan.rejected.push(json!({
                        "key":group.key, "reason":"unmatched-series-ticks",
                        "generationRecord":output.generation, "count":output.count - matches.len(),
                    }));
                }
                for (index, gap) in matches {
                    let mut candidates = raw.iter().filter(|w| {
                        w.from_ms == gap.from_ms && w.to_ms == gap.to_ms
                    });
                    let Some(window) = candidates.next().filter(|_| candidates.next().is_none()) else {
                        plan.reject(group, "missing-frozen-gap-state");
                        continue;
                    };
                    let Some(old) = self.previous(gap, window) else {
                        plan.reject(group, "residual-policy-mismatch");
                        continue;
                    };
                    let Some(credits) = output.credits(self.policy, independent) else {
                        plan.reject(group, "inconsistent-origin-credit");
                        continue;
                    };
                    let mut info = proof(group, output);
                    info["fromMs"] = json!(gap.from_ms);
                    info["toMs"] = json!(gap.to_ms);
                    info["oldTarget"] = json!(gap.target_actor_hash);
                    let mut fraction = 1.0;
                    if let Some(part) = partitions.get(&index) {
                        if part.output != oi {
                            plan.reject(group, "conflicting-gap-or-provider");
                            continue;
                        }
                        fraction = output.amount / gap.missing;
                        info["partition"] = part.proof.clone();
                    }
                    if !independent {
                        info["estimateBasis"] = json!(MISSING_DETAIL);
                    }
                    plan.changes.push(Change {
                        key: group.key.clone(), index, old, fraction, credits, proof: info,
                    });
                }
            }
            // Even a rejected second group prevents whole-source accounting.
            if independent && counts[group.source] == 1
                && plan.changes.len() - first != group.outputs.iter().map(|o| o.count).sum::<usize>()
            {
                if let Some(whole) = self.whole_source(group) {
                    plan.changes.truncate(first);
                    plan.rejected.truncate(previous_rejections);
                    plan.whole.push(whole);
                }
            }
        }
        plan
    }
}

pub(super) fn gain(credits: &[CreditEntry]) -> f64 {
    credits.iter().map(|c| c.credited_damage).sum()
}

fn account(out: &mut AttributionEstimateSnapshot, credits: &[CreditEntry], factor: f64) {
    for c in credits {
        let n = c.credited_damage * factor;
        if let Some(a) = out.actors.iter_mut().find(|a| a.id == c.provider_id) {
            a.external_given += n;
            a.reconstructed_given += n;
        } else if let Some(m) = out.mechanics.iter_mut().find(|m| m.id == c.provider_id) {
            m.external_given += n;
            m.reconstructed_given += n;
        }
        if let Some(a) = out.actors.iter_mut().find(|a| a.id == c.beneficiary_id) {
            a.external_gain += n;
            a.reconstructed_gain += n;
        }
        if let Some(t) = out.transfers.iter_mut().find(|t| {
            t.reconstructed && t.provider_id == c.provider_id && t.beneficiary_id == c.beneficiary_id
                && t.rule_id == c.rule_id && t.estimate_basis == c.estimate_basis
        }) {
            t.credited_damage += n;
        } else {
            out.transfers.push(TransferRow {
                provider_id: c.provider_id.clone(), beneficiary_id: c.beneficiary_id.clone(),
                rule_id: c.rule_id.clone(), name: c.name.clone(), credited_damage: n,
                reconstructed: true, estimate_basis: c.estimate_basis.clone(),
            });
        }
    }
}

impl Plan {
    fn reject(&mut self, group: &Group<'_>, reason: &str) {
        self.rejected.push(json!({"key":group.key, "reason":reason}));
    }

    pub fn apply(mut self, mut out: AttributionEstimateSnapshot, p: &RecordedDamagePolicy)
        -> AttributionEstimateSnapshot
    {
        let mut replaced = Vec::new();
        let mut whole_sources = Vec::new();
        let mut counts = HashMap::new();
        for change in &self.changes {
            *counts.entry(change.index).or_insert(0usize) += 1;
        }
        // A rejected or empty plan does not need a second copy of every gap.
        let mut original = None;
        for change in self.changes {
            if counts[&change.index] != 1 || !valid_credits(&out, &change.old.credit)
                || !valid_credits(&out, &change.credits)
                || !(0.0..=1.0).contains(&change.fraction)
            {
                self.rejected.push(json!({"key":change.key, "reason":"conflicting-gap-or-provider"}));
                continue;
            }
            original.get_or_insert_with(|| out.clone());
            account(&mut out, &change.old.credit, -change.fraction);
            account(&mut out, &change.credits, 1.0);
            let new_gain = gain(&change.credits);
            let gap = &mut out.gap_seconds[change.index];
            gap.gain = new_gain + change.old.gain * (1.0 - change.fraction);
            gap.recorded_damage = true;
            out.reconstructed_gain += new_gain - change.old.gain * change.fraction;
            replaced.push(change.proof);
        }
        for whole in self.whole {
            original.get_or_insert_with(|| out.clone());
            account(&mut out, &whole.prior, -1.0);
            account(&mut out, &whole.credits, 1.0);
            out.reconstructed_gain += gain(&whole.credits) - gain(&whole.prior);
            for (idx, fields) in whole.intervals {
                let gap = &mut out.gap_seconds[idx];
                gap.recorded_damage = true;
                gap.source_allocation = Some(fields);
            }
            replaced.extend(whole.records);
            whole_sources.push(whole.summary);
        }
        let given = out.actors.iter().map(|a| a.external_given)
            .chain(out.mechanics.iter().map(|a| a.external_given)).sum::<f64>();
        let taken = out.actors.iter().map(|a| a.external_gain).sum::<f64>();
        if out.actors.iter().any(|a| !a.external_given.is_finite() || a.external_given < -0.01
            || !a.external_gain.is_finite() || a.external_gain < -0.01 || a.external_gain > a.damage + 0.01)
            || out.mechanics.iter().any(|m| !m.external_given.is_finite() || m.external_given < -0.01)
            || out.transfers.iter().any(|t| !t.credited_damage.is_finite() || t.credited_damage < -0.01)
            || !given.is_finite() || !taken.is_finite()
            || (given - taken).abs() > 1e-7 * given.max(taken).max(1.0)
        {
            let mut snapshot = original.unwrap_or(out);
            snapshot.reasons.push("recorded_replacement_not_conserved".into());
            return snapshot;
        }
        out.transfers.retain(|t| t.credited_damage > 1e-8);
        out.total_given = given;
        out.total_taken = taken;
        let unverified = replaced.iter().filter(|r| r["estimateBasis"] == MISSING_DETAIL).count();
        let mut report = json!({
            "estimated":true, "replaced":replaced, "rejected":self.rejected,
            "policy":p.id, "unverifiedReplacements":unverified,
        });
        if !whole_sources.is_empty() {
            report["wholeSources"] = Value::Array(whole_sources);
        }
        out.recorded_damage = Some(report);
        out
    }
}

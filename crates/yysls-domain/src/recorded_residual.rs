//! A mixed interval must close over the entire fight. Only an actual excluded
//! self/roster hit may retain part of the frozen gap estimate.
use super::*;
use crate::gap_reconstruct::{at_or_before, GapWindow, StatHistoryTick};
use observations::Excluded;
use serde_json::Value;
use settlement::{gain, proof, valid_credits, Check, Whole};

pub(super) struct Partition {
    pub output: usize,
    pub proof: Value,
}

fn sole<T>(mut it: impl Iterator<Item = T>) -> Option<T> {
    let item = it.next()?;
    it.next().is_none().then_some(item)
}

fn total(gaps: &[GapWindow<'_>]) -> f64 {
    gaps.iter().map(|w| w.missing).sum()
}

fn history_with_exclusions<'a>(
    history: impl IntoIterator<Item = &'a StatHistoryTick>,
    source: &str,
    mine: &[&AdmittedHit],
    extra: &[&Excluded],
) -> Option<Vec<GapWindow<'a>>> {
    let mut hits = Vec::with_capacity(mine.len() + extra.len());
    for h in mine {
        hits.push((ordinal(h.transport_record_ordinal)?, h.hit_input.sequence.unwrap_or_default(),
            h.timestamp_ms, h.amount));
    }
    for h in extra {
        hits.push((h.record, h.sequence, h.time, h.amount));
    }
    hits.sort_by_key(|h| (h.0, h.1));
    let ordered = hits.into_iter().map(|(record, _, timestamp_ms, amount)| SimpleHitRef {
        timestamp_ms, amount, transport_record_ordinal: Some(record),
    }).collect::<Vec<_>>();
    Some(gap_windows(history, &ordered, source))
}

impl Check<'_> {
    pub(super) fn partitions(&self, g: &Group<'_>, raw: &[GapWindow<'_>])
        -> Option<HashMap<usize, Partition>>
    {
        self.policy.partition.as_ref().filter(|p| p.enabled)?;
        let events = self.excluded.events(self.pull)?;
        let roster = |id: &str| self.snapshot.actors.iter().any(|a| a.id == id);
        if events.is_empty() || !roster(g.source) || roster(g.target) {
            return None;
        }
        let cutoff = parse_rfc3339_ms(self.snapshot.through_observed_at.as_deref()?)?;
        let end = self.pull.end_ms?;
        let history = self.pull.stat_history.iter().filter(|s| s.t <= cutoff);
        let last = ordinal(history.clone().next_back()?.transport_record_ordinal)?;
        let extra = events.iter().filter(|e| e.source == g.source && e.record <= last
            && e.time <= cutoff && e.time <= end && roster(&e.target)).collect::<Vec<_>>();
        if extra.is_empty() {
            return None;
        }
        let mine = self.pull.hits.iter().map(|h| h.as_ref()).filter(|h| {
            h.source_actor_hash == g.source && h.transport_record_ordinal.is_some_and(|o| o <= last)
        }).collect::<Vec<_>>();
        let refs: HashSet<_> = mine.iter().map(|h| (h.transport_record_ordinal, h.hit_input.sequence)).collect();
        if extra.iter().any(|e| refs.contains(&(Some(e.record), Some(e.sequence)))) {
            return None;
        }
        let corrected = history_with_exclusions(history.clone(), g.source, &mine, &extra)?;
        let expected = g.outputs.iter().map(|o| o.amount * o.count as f64).sum::<f64>();
        let observed = extra.iter().map(|e| e.amount).sum::<f64>();
        if !close(total(&corrected), expected) || !close(total(raw) - total(&corrected), observed) {
            return None;
        }
        let mut used = HashSet::new();
        let mut parts = HashMap::new();
        for (output, o) in g.outputs.iter().enumerate() {
            let candidates = corrected.iter().filter(|w| o.in_range(w.to_ms)
                && close(w.missing, o.amount)).collect::<Vec<_>>();
            if candidates.len() != o.count {
                return None;
            }
            for w in candidates {
                let original = sole(raw.iter().filter(|r| r.from_ms == w.from_ms && r.to_ms == w.to_ms))?;
                let (idx, projected) = sole(self.snapshot.gap_seconds.iter().enumerate().filter(|(_, gap)| {
                    gap.source_actor_hash == g.source && gap.from_ms == w.from_ms && gap.to_ms == w.to_ms
                        && gap.target_actor_hash.as_deref().is_none_or(|t| t == g.target)
                }))?;
                let from = sole(history.clone().filter(|s| Some(s.t) == w.from_ms))?;
                let to = sole(history.clone().filter(|s| s.t == w.to_ms))?;
                let (a, b) = (ordinal(from.transport_record_ordinal)?, ordinal(to.transport_record_ordinal)?);
                if !used.insert(idx) || a >= b || !close(original.missing, projected.missing) {
                    return None;
                }
                let local = extra.iter().filter(|e| a < e.record && e.record <= b);
                let retained = local.clone().map(|e| e.amount).sum::<f64>();
                if !close(original.missing - o.amount, retained) {
                    return None;
                }
                if retained > 0.01 {
                    parts.insert(idx, Partition {
                        output,
                        proof: json!({
                            "basis":"observed-excluded-hits-and-whole-fight-closure",
                            "retainedAmount":retained,
                            "observedExcluded":local.map(|e| e.proof()).collect::<Vec<_>>(),
                        }),
                    });
                }
            }
        }
        (used.len() == corrected.len()).then_some(parts)
    }

    /// The caller already checked the sole group against independent total,
    /// count, minimum and maximum. This path cannot assign its gain to a second.
    pub(super) fn whole_source(&self, g: &Group<'_>) -> Option<Whole> {
        let config = self.policy.whole_source.as_ref().filter(|p| p.enabled)?;
        let cur = self.pull;
        let s = self.snapshot;
        let rule = g.rule?;
        let counter = cur.counters.as_ref()?;
        let cutoff = parse_rfc3339_ms(s.through_observed_at.as_deref()?)?;
        let record = ordinal(counter.transport_record_ordinal)?;
        let end = cur.end_ms?;
        let roster = |id: &str| s.actors.iter().any(|a| a.id == id);
        let actor = sole(s.actors.iter().filter(|a| a.id == g.source))?;
        if !config.skill_ids.iter().any(|id| id == g.skill)
            || cur.history_incomplete || cur.overflow || cur.transport_gaps > 0
            || s.recorded_damage.is_some() || s.encounter_anchor.as_deref() != Some(&cur.start_observed_at)
            || s.through_observed_at.as_deref() != Some(&counter.observed_at)
            || cutoff < end || roster(g.target)
            || !close(actor.damage, sole(counter.actors.iter().filter(|a| a.id_hash == g.source))?.damage)
        {
            return None;
        }
        let history = cur.stat_history.iter().filter(|t| {
            at_or_before(t.t, t.transport_record_ordinal, cutoff, Some(record))
        });
        let last = history.clone().next_back()?;
        if last.t != cutoff || last.transport_record_ordinal != Some(record)
            || !close(*last.actors.get(g.source)?, actor.damage) || !ordered(history.clone(), g.source, cur.start_ms)
        {
            return None;
        }
        let mine = cur.hits.iter().map(|h| h.as_ref()).filter(|h| {
            h.source_actor_hash == g.source && !roster(&h.target_actor_hash)
                && at_or_before(h.timestamp_ms, h.transport_record_ordinal, cutoff, Some(record))
        }).collect::<Vec<_>>();
        if mine.len() > config.max_origins || g.outputs.is_empty() || g.outputs.len() > self.policy.max_windows {
            return None;
        }
        let mut known = HashSet::new();
        let mut refs = HashSet::new();
        let mut last_record = 0;
        let mut observed = 0.0;
        for &h in &mine {
            let ord = ordinal(h.transport_record_ordinal)?;
            if !refs.insert((ord, ordinal(h.hit_input.sequence)?)) || ord < last_record
                || !h.timestamp_ms.is_finite() || h.timestamp_ms > end || !h.amount.is_finite() || h.amount <= 0.0
            {
                return None;
            }
            known.insert(std::ptr::from_ref(h));
            observed += h.amount;
            last_record = ord;
        }
        let residual = actor.damage - observed;
        if !close(observed, actor.observed_damage) || !close(actor.reconstructed_damage, residual)
            || !close(actor.unreconstructed_damage, 0.0)
        {
            return None;
        }
        let amount = g.outputs.iter().map(|o| o.amount).sum::<f64>();
        let mut excluded = Vec::new();
        if !close(residual, amount) {
            if !config.retain_observed_excluded || !self.policy.partition.as_ref().is_some_and(|r| r.enabled) {
                return None;
            }
            last_record = 0;
            for h in self.excluded.events(cur)?.iter().filter(|h| h.source == g.source) {
                if h.record > record || h.time > cutoff || h.time > end {
                    continue;
                }
                if h.time < cur.start_ms || h.record < last_record || !refs.insert((h.record, h.sequence))
                    || !roster(&h.target)
                {
                    return None;
                }
                excluded.push(h);
                last_record = h.record;
            }
            if excluded.is_empty() || !close(residual - amount, excluded.iter().map(|h| h.amount).sum()) {
                return None;
            }
        }
        let mut origins = HashSet::new();
        let mut credits = Vec::new();
        for o in &g.outputs {
            let removed = ordinal(o.remove)?;
            if o.count != 1 || o.origins.is_empty() || o.ratio != rule.ratio || removed > record
                || !o.at.is_finite() || o.at < cur.start_ms || o.at > end
            {
                return None;
            }
            for &h in &o.origins {
                let id = std::ptr::from_ref(h);
                if !known.contains(&id) || !origins.insert(id) || h.source_actor_hash != g.source
                    || h.target_actor_hash != g.target || h.timestamp_ms < cur.start_ms
                    || h.transport_record_ordinal? > removed
                    || recorded_hit_eligible(self.engine, rule, h) != Some(true)
                {
                    return None;
                }
            }
            credits.extend(o.credits(self.policy, true)?);
        }
        let raw = history_with_exclusions(history.clone(), g.source, &mine, &[])?;
        let projected = s.gap_seconds.iter().enumerate()
            .filter(|(_, gap)| gap.source_actor_hash == g.source).collect::<Vec<_>>();
        if projected.is_empty() || projected.len() != raw.len() || !close(total(&raw), residual)
            || !close(projected.iter().map(|(_, gap)| gap.missing).sum(), residual)
        {
            return None;
        }
        let corrected = history_with_exclusions(history, g.source, &mine, &excluded)?;
        if !close(total(&corrected), amount) || corrected.iter().any(|part| {
            !raw.iter().any(|r| r.from_ms == part.from_ms && r.to_ms == part.to_ms)
        }) {
            return None;
        }
        let model_gain = gain(&credits);
        let mut prior = Vec::new();
        let mut intervals = Vec::new();
        let mut retained = Vec::new();
        let mut retained_amount = 0.0;
        let mut retained_gain = 0.0;
        let mut used = HashSet::new();
        for (index, gap) in projected {
            let start = gap.from_ms?;
            if !start.is_finite() || !gap.to_ms.is_finite() || start > gap.to_ms || gap.recorded_damage
                || !used.insert((start.to_bits(), gap.to_ms.to_bits()))
            {
                return None;
            }
            let row = sole(raw.iter().filter(|r| r.from_ms == gap.from_ms && r.to_ms == gap.to_ms))?;
            if !close(row.missing, gap.missing) {
                return None;
            }
            let old = self.previous(gap, row)?;
            let mut fields = json!({"recordedSource":g.key});
            if !excluded.is_empty() {
                let mut parts = corrected.iter().filter(|w| w.from_ms == gap.from_ms && w.to_ms == gap.to_ms);
                let amount = gap.missing - parts.next().map_or(0.0, |w| w.missing);
                if parts.next().is_some() || amount < -0.01 {
                    return None;
                }
                if amount > 0.01 {
                    let mut credit = old.credit.clone();
                    for entry in &mut credit {
                        entry.credited_damage *= amount / gap.missing;
                    }
                    let scaled = gain(&credit);
                    retained_amount += amount;
                    retained_gain += scaled;
                    retained.push(json!({"fromMs":start,"toMs":gap.to_ms,"amount":amount,
                        "gain":scaled,"credit":credit}));
                    fields["retainedAmount"] = json!(amount);
                    fields["retainedGain"] = json!(scaled);
                    credits.extend(credit);
                }
            }
            intervals.push((index, fields));
            prior.extend(old.credit);
        }
        let excluded_amount = excluded.iter().map(|h| h.amount).sum::<f64>();
        if !close(retained_amount, excluded_amount) || !matches_transfers(&prior, &s.transfers, g.source)
            || !valid_credits(s, &prior) || !valid_credits(s, &credits)
        {
            return None;
        }
        let basis = if excluded.is_empty() {
            "independent-settlement-and-complete-source-residual"
        } else {
            "independent-settlement-and-observed-excluded-source-residual"
        };
        let mut summary = json!({
            "source":g.source, "target":g.target, "skill":g.skill, "basis":basis,
            "amount":amount, "gain":gain(&credits), "previousGain":gain(&prior),
            "originCount":origins.len(), "intervals":intervals.len(),
        });
        if !excluded.is_empty() {
            summary["retained"] = Value::Array(retained);
            summary["retainedAmount"] = json!(excluded_amount);
            summary["retainedGain"] = json!(retained_gain);
            summary["modelGain"] = json!(model_gain);
            summary["observedExcluded"] = json!(excluded.iter().map(|h| h.proof()).collect::<Vec<_>>());
        }
        let records = g.outputs.iter().map(|o| {
            let mut item = proof(g, o);
            item["fromMs"] = Value::Null;
            item["toMs"] = Value::Null;
            item["basis"] = json!(basis);
            item
        }).collect();
        Some(Whole { prior, credits, intervals, records, summary })
    }
}

fn ordered<'a>(
    ticks: impl Iterator<Item = &'a StatHistoryTick>, source: &str, start: f64,
) -> bool {
    let mut last = None;
    let mut time = f64::NEG_INFINITY;
    let mut damage = 0.0;
    for t in ticks {
        let Some(record) = ordinal(t.transport_record_ordinal) else { return false };
        let current = t.actors.get(source).copied();
        if !t.t.is_finite() || t.t < start || t.t < time
            || current.is_some_and(|n| !n.is_finite() || n < damage)
            || last.is_some_and(|prev| prev > record)
            || (last == Some(record) && (time != t.t || current != Some(damage)))
        {
            return false;
        }
        last = Some(record);
        time = t.t;
        damage = current.unwrap_or(damage);
    }
    true
}

fn matches_transfers(previous: &[CreditEntry], transfers: &[TransferRow], source: &str) -> bool {
    let mut sums = HashMap::<(&str, &str, &str), f64>::new();
    for c in previous {
        *sums.entry((&c.provider_id, &c.beneficiary_id, &c.rule_id)).or_default() += c.credited_damage;
    }
    for t in transfers.iter().filter(|t| t.reconstructed && t.beneficiary_id == source) {
        if !t.credited_damage.is_finite() || t.credited_damage < 0.0 {
            return false;
        }
        *sums.entry((&t.provider_id, &t.beneficiary_id, &t.rule_id)).or_default() -= t.credited_damage;
    }
    sums.values().all(|v| close(*v, 0.0))
}

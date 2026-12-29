//! Recorded-damage (`步乱` / delayed-output) tracker & allocation math matching:
//! - `modules/domain/recorded-credit.cjs`
//! - `modules/domain/recorded-damage.cjs` & `modules/rdps-20261225/recorded-damage.cjs`
//! - `recorded-window-context`, `recorded-series-context`, `recorded-residual-context`,
//!   `recorded-prestart-context`, `settled-hit-membership`, `recorded-whole-source`.

use anyhow::{bail, Result};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, HashMap, HashSet};
use yysls_config::rdps_policy::{
    ActiveBaselineProfile, RecordedDamagePolicy, RecordedModelRule, RdpsRuleBundle,
};

use crate::attribution_stream::{
    AdmittedHit, AttributionEstimateSnapshot, SimpleRdpsStream, TransferRow,
};
use crate::gap_reconstruct::{gap_windows, reconstruct_gap_jump, SimpleHitRef};
use crate::hit_credit::{CreditEntry, HitCreditResult};
use crate::personal_buffs::PersonalBuffEngine;

pub(crate) fn close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 0.01
}

#[derive(Debug, Clone)]
pub struct RecordedCreditResult {
    pub amount: f64,
    pub gain: f64,
    pub credit: Vec<CreditEntry>,
}

/// Exact port of `modules/domain/recorded-credit.cjs::recordedComponentCredit`.
pub fn recorded_component_credit(
    origin_amount: f64,
    origin_result: &HitCreditResult,
    ratio: f64,
    source_actor_hash: &str,
    provider_actor_hash: Option<&str>,
    recorded_rate: f64,
    rule_id: &str,
    rule_name: &str,
) -> Result<RecordedCreditResult> {
    if !origin_amount.is_finite()
        || origin_amount < 0.0
        || !ratio.is_finite()
        || ratio <= 0.0
        || source_actor_hash.is_empty()
        || !recorded_rate.is_finite()
        || recorded_rate < 0.0
        || (recorded_rate > 0.0 && provider_actor_hash.is_none())
    {
        bail!("invalid_recorded_component");
    }
    let eps = 1e-8 * origin_amount.max(1.0);
    let mut raw_l = 0.0f64;
    for p in &origin_result.pools {
        if !p.effective_multiplier.is_finite() || p.effective_multiplier < 1.0 {
            bail!("invalid_origin_multiplier");
        }
        raw_l += p.effective_multiplier.ln();
    }
    let mut sum = 0.0f64;
    for c in &origin_result.credit {
        if !c.credited_damage.is_finite()
            || c.credited_damage < 0.0
            || c.provider_id.is_empty()
            || c.provider_id == source_actor_hash
            || c.beneficiary_id != source_actor_hash
        {
            bail!("invalid_origin_credit");
        }
        sum += c.credited_damage;
    }
    let base_origin_gain = if origin_result.unweighted_gain.is_finite() {
        origin_result.unweighted_gain
    } else {
        origin_result.gain
    };
    if (sum - origin_result.gain).abs() > eps
        || (origin_amount * (-(-raw_l).exp_m1()) - base_origin_gain).abs() > eps
    {
        bail!("inconsistent_origin_allocation");
    }

    let b = match provider_actor_hash {
        Some(p) if p != source_actor_hash => recorded_rate.ln_1p(),
        _ => 0.0,
    };
    let total = raw_l + b;
    let amount = origin_amount * ratio * (1.0 + recorded_rate);
    let unweighted_gain = amount * (-(-total).exp_m1());
    let origin_scale = if total != 0.0 && base_origin_gain != 0.0 {
        unweighted_gain * raw_l / total / base_origin_gain
    } else {
        0.0
    };

    let attack_pool = origin_result.pools.iter().find(|p| p.id == "attack");
    let channel_attack = attack_pool
        .and_then(|p| p.components.as_ref())
        .filter(|comps| {
            comps.values().all(|c| {
                c.log_gain.is_finite() && c.other_log_gain.is_finite() && c.share.is_finite()
            })
        });

    let mut credit: Vec<CreditEntry> = Vec::with_capacity(origin_result.credit.len() + 1);
    for c in &origin_result.credit {
        let mut cd = c.credited_damage * origin_scale;
        if c.pool_id == "attack" {
            if let Some(comps) = channel_attack {
                if !c.weight.is_finite() || c.weight < 0.0 || c.weight > 1.0 {
                    bail!("invalid_origin_attack_weight");
                }
                cd = comps
                    .values()
                    .map(|ch| {
                        let joint = ch.other_log_gain + ch.log_gain + b;
                        if joint != 0.0 {
                            amount * (-(-joint).exp_m1()) * ch.log_gain / joint * ch.share * c.weight
                        } else {
                            0.0
                        }
                    })
                    .sum();
            }
        }
        let mut copy = c.clone();
        copy.credited_damage = cd;
        copy.stage = Some("origin".into());
        credit.push(copy);
    }

    if b > 0.0 {
        if let Some(prov) = provider_actor_hash {
            credit.push(CreditEntry {
                provider_id: prov.to_string(),
                beneficiary_id: source_actor_hash.to_string(),
                rule_id: rule_id.to_string(),
                effect_id: None,
                name: rule_name.to_string(),
                pool_id: "recorded".into(),
                weight: 1.0,
                credited_damage: unweighted_gain * b / total,
                stage: Some("recorded".into()),
                estimate_basis: None,
            });
        }
    }

    let gain: f64 = credit.iter().map(|c| c.credited_damage).sum();
    if !amount.is_finite() || !gain.is_finite() || gain > amount + 1e-8 * amount.max(1.0) {
        bail!("recorded_allocation_not_conserved");
    }

    Ok(RecordedCreditResult {
        amount,
        gain,
        credit,
    })
}

pub fn recorded_hit_eligible(
    personal_engine: &PersonalBuffEngine,
    rule: &RecordedModelRule,
    hit: &AdmittedHit,
) -> Option<bool> {
    let id = hit.raw_calcpoint_id;
    let preset = hit.hit_input.schema_preset;
    let positive = if let Some(ref cids) = rule.calcpoint_ids {
        id.filter(|&v| v > 0).map(|v| cids.contains(&v))
    } else if rule.normal_damage_only.unwrap_or(false) {
        personal_engine.normal_damage_eligible(id, preset)
    } else if let Some(tag) = rule.calcpoint_tag {
        personal_engine.calcpoint_has_tag(id, tag, preset)
    } else {
        None
    };

    if let Some(excl_tag) = rule.excluded_calcpoint_tag {
        let excluded = personal_engine.calcpoint_has_tag(id, excl_tag, preset);
        if positive == Some(false) || excluded == Some(true) {
            return Some(false);
        }
        return match (positive, excluded) {
            (Some(true), Some(false)) => Some(true),
            _ => None,
        };
    }
    positive
}

#[cfg(test)]
#[path = "recorded_tests.rs"]
mod recorded_tests;
#[path = "recorded_windows.rs"]
mod windows;
#[path = "recorded_observations.rs"]
mod observations;
#[path = "recorded_settlement.rs"]
mod settlement;
#[path = "recorded_residual.rs"]
mod residual;

use crate::attribution_stream::{parse_rfc3339_ms, ActivePull};
use observations::{EarlyWindow, Ledger, Observation};
use serde_json::json;
use windows::Event;

fn ordinal(n: Option<u64>) -> Option<u64> {
    n.filter(|v| *v <= 9_007_199_254_740_991)
}

struct StageBuff {
    target: String,
    source: Option<String>,
    id: i64,
    raw_start: Option<f64>,
    duration: Option<f64>,
    expires: f64,
}

struct OpenWindow {
    apply: Event,
    early: Option<EarlyWindow>,
}

struct RecordedWindow {
    apply: Event,
    remove: Event,
    early: Option<EarlyWindow>,
    provider: Option<String>,
}

struct Output<'a> {
    origins: Vec<&'a AdmittedHit>,
    amount: f64,
    ratio: f64,
    provider: Option<&'a str>,
    count: usize,
    at: f64,
    max_delay: f64,
    generation: Option<u64>,
    remove: Option<u64>,
    bounds: JsonValue,
}

impl Output<'_> {
    fn credits(&self, policy: &RecordedDamagePolicy, independent: bool) -> Option<Vec<CreditEntry>> {
        let mut credits = Vec::new();
        let mut amount = 0.0;
        let id = policy.buff_no.to_string();
        for h in &self.origins {
            let part = recorded_component_credit(
                h.amount, &h.result, self.ratio, &h.source_actor_hash, self.provider,
                if self.provider.is_some() { policy.rate } else { 0.0 }, &id, &policy.name,
            ).ok()?;
            amount += part.amount;
            credits.extend(part.credit);
        }
        if !close(amount, self.amount) {
            return None;
        }
        if !independent {
            for c in &mut credits {
                c.estimate_basis = Some(settlement::MISSING_DETAIL.to_string());
            }
        }
        Some(credits)
    }

    fn in_range(&self, time: f64) -> bool {
        time >= self.at && time <= self.at + self.max_delay
    }
}

struct Group<'a> {
    key: String,
    source: &'a str,
    target: &'a str,
    skill: &'a str,
    rule: Option<&'a RecordedModelRule>,
    outputs: Vec<Output<'a>>,
    unknown: bool,
}

// Insertion order is observable in the sealed report and in floating-point sums.
#[derive(Default)]
struct Groups<'a> {
    slots: HashMap<String, usize>,
    items: Vec<Group<'a>>,
}

impl<'a> Groups<'a> {
    fn get(
        &mut self, source: &'a str, target: &'a str, skill: &'a str, rule: Option<&'a RecordedModelRule>,
    ) -> &mut Group<'a> {
        let key = format!("{source}:{target}:{skill}");
        let idx = *self.slots.entry(key.clone()).or_insert_with(|| {
            let i = self.items.len();
            self.items.push(Group { key, source, target, skill, rule, outputs: vec![], unknown: false });
            i
        });
        &mut self.items[idx]
    }
}

/// Optional sealed-report estimator for delayed-output skills. It cannot
/// manufacture an observed hit or alter authoritative damage totals.
pub struct RecordedDamageTracker {
    policy: Option<RecordedDamagePolicy>,
    active: HashMap<String, OpenWindow>,
    stage: HashMap<String, StageBuff>,
    windows: Vec<RecordedWindow>,
    settlements: Vec<JsonValue>,
    context: windows::Context,
    excluded: Ledger,
    early_count: usize,
    overflow: bool,
}

impl RecordedDamageTracker {
    pub fn new(policy: Option<RecordedDamagePolicy>) -> Self {
        Self {
            context: windows::Context::new(policy.as_ref()),
            policy, active: HashMap::new(), stage: HashMap::new(), windows: Vec::new(),
            settlements: Vec::new(), excluded: Ledger::default(), early_count: 0, overflow: false,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.policy.take());
    }

    /// Live details are written to the ledger before ownership is transferred.
    /// Both membership and delayed skills require this exact clock. An unbound
    /// detail can never be used. A clock edge does not erase cross-pull skills.
    pub fn observe_live_settlement(&mut self, settlement: JsonValue) {
        if self.policy.as_ref().is_some_and(|p| p.enabled)
            && settlement["encounterContext"]["startObservedAt"].as_str().is_some_and(|s| !s.is_empty())
        {
            self.observe_settlement(settlement);
        }
    }

    pub fn clear_live_settlements(&mut self) {
        self.settlements.clear();
    }

    pub fn observe_settlement(&mut self, settlement: JsonValue) {
        if settlement["kind"] == "server-detailed-settlement" {
            self.settlements.push(settlement);
            if self.settlements.len() > 128 {
                self.settlements.remove(0);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_damage(
        &mut self,
        stream: &SimpleRdpsStream,
        previous_hits: usize,
        source: &str,
        target: &str,
        amount: f64,
        calcpoint: Option<i64>,
        observed: &str,
        record: Option<u64>,
        sequence: Option<u64>,
        engine: &PersonalBuffEngine,
    ) {
        let Some(p) = self.policy.as_ref().filter(|p| p.enabled) else { return };
        let current = stream.current.as_ref();
        let e = Observation {
            source, target, amount, calcpoint, time: parse_rfc3339_ms(observed),
            record, sequence, schema: stream.schema_preset,
            included: current.is_some_and(|c| c.hits.len() > previous_hits), current,
        };
        if let Some(limit) = p.partition.as_ref().filter(|r| r.enabled).map(|r| r.max_excluded_hits) {
            self.excluded.observe(&e, limit);
        }
        for open in self.active.values_mut() {
            let Some(early) = &mut open.early else { continue };
            if open.apply.source.as_deref() != Some(source) || open.apply.target != target {
                continue;
            }
            if let Some(rule) = p.models.get(&open.apply.id.to_string()) {
                early.observe(&e, &open.apply, rule, engine, &mut self.early_count, p.max_context_events);
            }
        }
    }

    pub fn observe_buff(&mut self, b: &JsonValue) {
        let Some(p) = self.policy.as_ref().filter(|p| p.enabled) else { return };
        let target = b["targetActorHash"].as_str().unwrap_or_default();
        let instance = b["buffInstanceHash"].as_str().unwrap_or_default();
        let bag = b["bag"].as_str().unwrap_or_default();
        let key = format!("{target}:{bag}:{instance}");
        let tracked = self.active.contains_key(&key) || self.stage.contains_key(&key);
        let Some(ev) = self.context.observe(b, p.max_context_events, tracked) else {
            if tracked {
                self.active.remove(&key);
                self.stage.remove(&key);
            }
            return;
        };
        if ev.is_clear() {
            self.active.retain(|_, v| !target.is_empty() && v.apply.target != target);
            self.stage.retain(|_, v| !target.is_empty() && v.target != target);
            return;
        }
        if target.is_empty() || instance.is_empty() {
            self.active.remove(&key);
            self.stage.remove(&key);
            return;
        }
        if self.active.get(&key).is_some_and(|open| {
            let old = &open.apply;
            ev.changed || ev.kind == "snapshot" || ev.id != old.id || ev.source != old.source
                || ev.time < old.time || ev.record < old.record
                || (ev.kind != "remove_candidate" && ev.duration != old.duration)
        }) {
            self.active.remove(&key);
        }
        if ev.kind == "apply_candidate" && !ev.initial && ev.source.is_some() {
            if let Some(rule) = p.models.get(&ev.id.to_string()) {
                let early = rule.prestart.as_ref().filter(|p| p.enabled).map(|_| EarlyWindow::default());
                self.active.insert(key.clone(), OpenWindow { apply: ev.clone(), early });
            }
        }
        if ev.kind == "remove_candidate" {
            if let Some(open) = self.active.remove(&key) {
                let relevant = self.stage.values().filter(|v| v.target == target && v.expires > ev.time);
                let mut stages = relevant.clone().filter(|v| v.id == p.buff_no);
                let first = stages.next();
                let provider = first.filter(|_| stages.next().is_none()
                    && relevant.filter(|v| v.id == p.prerequisite_buff_no).count() == 1)
                    .and_then(|stage| stage.source.clone());
                if self.windows.len() >= p.max_windows {
                    self.overflow = true;
                } else {
                    self.windows.push(RecordedWindow {
                        apply: open.apply, early: open.early, remove: ev, provider,
                    });
                }
            }
            self.stage.remove(&key);
        } else if ev.id == p.buff_no || ev.id == p.prerequisite_buff_no {
            if let Some(seconds) = ev.seconds.filter(|d| *d > 0.0) {
                let expires = self.stage.get(&key)
                    .filter(|v| v.raw_start == ev.raw_start && v.duration == ev.duration)
                    .map_or(ev.time + seconds * 1000.0, |v| v.expires);
                self.stage.insert(key, StageBuff {
                    target: ev.target, source: ev.source, id: ev.id,
                    raw_start: ev.raw_start, duration: ev.duration, expires,
                });
            } else {
                self.stage.remove(&key);
            }
        }
    }

    fn model<'a>(
        &'a self,
        cur: &'a ActivePull,
        p: &'a RecordedDamagePolicy,
        engine: &PersonalBuffEngine,
        rule: &'a RecordedModelRule,
        w: &'a RecordedWindow,
    ) -> Option<Output<'a>> {
        let mut bounds = self.context.bounds(w, rule)?;
        let mut origins = Vec::new();
        for h in &cur.hits {
            if Some(h.source_actor_hash.as_str()) != w.apply.source.as_deref()
                || h.target_actor_hash != w.apply.target
            {
                continue;
            }
            let ord = ordinal(h.transport_record_ordinal)?;
            if ord < w.apply.record || ord > w.remove.record {
                continue;
            }
            let tag = recorded_hit_eligible(engine, rule, h);
            let (at_open, at_close) = (ord == w.apply.record, ord == w.remove.record);
            if rule.reject_boundary_hits == Some(true) && (at_open || at_close) && tag != Some(false) {
                return None;
            }
            if (at_open && bounds["includeApply"] != true) || (at_close && bounds["includeRemove"] != true) {
                continue;
            }
            if tag? {
                origins.push(h.as_ref());
            }
        }
        if w.apply.time < cur.start_ms {
            if self.early_count > p.max_context_events {
                return None;
            }
            bounds["prestartEvidence"] = w.early.as_ref()?.proof(cur, w, &origins)?;
        }
        let provider = w.provider.as_deref();
        let factor = if provider.is_some() { 1.0 + p.rate } else { 1.0 };
        let amount = origins.iter().map(|h| h.amount * rule.ratio * factor).sum();
        Some(Output {
            origins, amount, ratio: rule.ratio, provider, bounds, count: 1,
            at: w.remove.time, max_delay: p.max_gap_delay_ms as f64,
            remove: Some(w.remove.record), generation: None,
        })
    }

    pub fn apply(
        &self,
        stream: &mut SimpleRdpsStream,
        snapshot: AttributionEstimateSnapshot,
        bundle: &RdpsRuleBundle,
        baseline: &ActiveBaselineProfile,
        personal_engine: &PersonalBuffEngine,
    ) -> AttributionEstimateSnapshot {
        let plan = self.policy.as_ref().filter(|p| p.enabled)
            .and_then(|p| p.pending_membership.as_ref())
            .and_then(|p| crate::recorded_membership::confirmed_exclusions(
                stream.current.as_ref()?, &snapshot, &self.settlements, p, personal_engine,
            ));
        let (Some(plan), Some(pull)) = (plan, stream.current.as_mut()) else {
            return self.apply_recorded(stream, snapshot, bundle, baseline, personal_engine);
        };
        // Sharing hits keeps the original fixed-school results intact. Only
        // a change of school during reevaluation needs its own copy.
        let original = std::mem::take(&mut pull.hits);
        pull.hits = original.iter().enumerate()
            .filter(|(i, _)| !plan.excluded.contains(i))
            .map(|(_, h)| h.clone())
            .collect();
        let normalized = stream.snapshot(bundle, baseline, personal_engine);
        let matches = normalized.status == "estimated"
            && normalized.actors.len() == snapshot.actors.len()
            && normalized.actors.iter().all(|a| snapshot.actors.iter()
                .any(|b| a.id == b.id && a.damage == b.damage));
        let result = matches.then(|| self.apply_recorded(
            stream, normalized, bundle, baseline, personal_engine,
        ));
        // Neither snapshot nor apply_recorded can start or end a pull.
        if let Some(pull) = &mut stream.current {
            pull.hits = original;
        }
        if let Some(mut result) = result.filter(|s| s.status == "estimated") {
            result.settlement_membership = Some(plan.proof);
            return result;
        }
        let mut fallback = self.apply_recorded(stream, snapshot, bundle, baseline, personal_engine);
        fallback.reasons.push("settlement_membership_normalization_failed".into());
        fallback
    }

    fn apply_recorded(
        &self,
        stream: &SimpleRdpsStream,
        snapshot: AttributionEstimateSnapshot,
        bundle: &RdpsRuleBundle,
        baseline: &ActiveBaselineProfile,
        personal_engine: &PersonalBuffEngine,
    ) -> AttributionEstimateSnapshot {
        let Some(ref policy) = self.policy else {
            return snapshot;
        };
        let Some(ref cur) = stream.current else {
            return snapshot;
        };
        let Some(end_ms) = cur.end_ms else {
            return snapshot;
        };
        if !policy.enabled
            || cur.overflow
            || snapshot.status != "estimated"
            || self.overflow
            || cur.transport_gaps > 0
            || cur.history_incomplete
        {
            return snapshot;
        }
        let cutoff = snapshot
            .through_observed_at
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp_millis() as f64)
            .unwrap_or(f64::NAN);
        let Some(settlement) = self
            .settlements
            .iter()
            .filter(|e| {
                e.get("encounterContext")
                    .and_then(|c| c.get("startObservedAt"))
                    .and_then(|v| v.as_str())
                    == Some(cur.start_observed_at.as_str())
                    && e.get("observedAt")
                        .and_then(|v| v.as_str())
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                        .is_some_and(|dt| (dt.timestamp_millis() as f64) <= cutoff)
            })
            .next_back()
        else {
            return snapshot;
        };

        let mut groups = Groups::default();
        for w in &self.windows {
            let Some(rule) = policy.models.get(&w.apply.id.to_string()) else { continue };
            let Some(src) = &w.apply.source else { continue };
            if w.remove.time < cur.start_ms || w.remove.time > end_ms || (w.apply.time < cur.start_ms
                && !rule.prestart.as_ref().is_some_and(|r| r.enabled))
            {
                continue;
            }
            let group = groups.get(src, &w.apply.target, &rule.skill_id, Some(rule));
            match self.model(cur, policy, personal_engine, rule, w) {
                Some(o) if o.amount > 0.0 => group.outputs.push(o),
                Some(_) => {}
                None => group.unknown = true,
            }
        }
        self.context.add_series(cur, policy, bundle, personal_engine, &mut groups);
        let check = settlement::Check {
            pull: cur, policy, snapshot: &snapshot, bundle, baseline,
            engine: personal_engine, excluded: &self.excluded,
        };
        let plan = check.plan(settlement, &groups.items);
        plan.apply(snapshot, policy)
    }
}

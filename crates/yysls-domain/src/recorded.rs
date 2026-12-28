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

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct RecordedBuffEvent {
    target_actor_hash: String,
    source_actor_hash: Option<String>,
    bag: String,
    buff_instance_hash: String,
    buff_no: i64,
    kind: String,
    initial: bool,
    source_changed: bool,
    duration: Option<f64>,
    duration_seconds: Option<f64>,
    raw_start_timestamp: Option<f64>,
    observed_at_ms: f64,
    transport_record_ordinal: u64,
}

#[derive(Debug, Clone)]
struct StageBuff {
    target_actor_hash: String,
    source_actor_hash: Option<String>,
    buff_no: i64,
    raw_start_timestamp: Option<f64>,
    duration: Option<f64>,
    expires_ms: f64,
}

#[derive(Debug, Clone)]
struct RecordedWindow {
    apply: RecordedBuffEvent,
    remove: RecordedBuffEvent,
    provider: Option<String>,
    covered: bool,
}

/// Optional sealed-report estimator for `步乱` (221004) / delayed-output skills.
/// Preserves exact conservation and never fabricates observed hits or raw damage.
pub struct RecordedDamageTracker {
    policy: Option<RecordedDamagePolicy>,
    active: HashMap<String, RecordedBuffEvent>,
    stage: HashMap<String, StageBuff>,
    windows: Vec<RecordedWindow>,
    settlements: Vec<JsonValue>,
    overflow: bool,
}

impl RecordedDamageTracker {
    pub fn new(policy: Option<RecordedDamagePolicy>) -> Self {
        Self {
            policy,
            active: HashMap::new(),
            stage: HashMap::new(),
            windows: Vec::new(),
            settlements: Vec::new(),
            overflow: false,
        }
    }

    pub fn reset(&mut self) {
        self.active.clear();
        self.stage.clear();
        self.windows.clear();
        self.overflow = false;
    }

    pub fn observe_settlement(&mut self, settlement: JsonValue) {
        if settlement.get("kind").and_then(|v| v.as_str()) == Some("server-detailed-settlement") {
            self.settlements.push(settlement);
            if self.settlements.len() > 128 {
                self.settlements.remove(0);
            }
        }
    }

    pub fn observe_buff(&mut self, b: &JsonValue) {
        let Some(ref policy) = self.policy else {
            return;
        };
        if !policy.enabled {
            return;
        }
        let kind = b.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let target = b.get("targetActorHash").and_then(|v| v.as_str());
        let bag = b.get("bag").and_then(|v| v.as_str()).unwrap_or("");
        let inst = b.get("buffInstanceHash").and_then(|v| v.as_str());
        let obs_ms = b
            .get("observedAt")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp_millis() as f64);
        let Some(t) = obs_ms.filter(|x| x.is_finite()) else {
            return;
        };

        if kind.contains("clear")
            || kind.contains("leave")
            || kind.contains("aoi")
            || kind.contains("gap")
        {
            self.active
                .retain(|_, v| target.is_some_and(|tgt| v.target_actor_hash != tgt));
            self.stage
                .retain(|_, v| target.is_some_and(|tgt| v.target_actor_hash != tgt));
            return;
        }

        let (Some(tgt), Some(inst_hash), Some(ord)) = (
            target,
            inst,
            b.get("transportRecordOrdinal").and_then(|v| v.as_u64()),
        ) else {
            return;
        };
        let key = format!("{tgt}:{bag}:{inst_hash}");
        let buff_no = b.get("buffNo").and_then(|v| v.as_i64()).unwrap_or(-1);
        let source = b
            .get("sourceActorHash")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let duration = b.get("duration").and_then(|v| v.as_f64());
        let duration_secs = b.get("durationSeconds").and_then(|v| v.as_f64());
        let raw_start = b.get("rawStartTimestamp").and_then(|v| v.as_f64());
        let initial = b.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);
        let source_changed = b
            .get("sourceChanged")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if let Some(prev) = self.active.get(&key) {
            if source_changed
                || kind == "snapshot"
                || buff_no != prev.buff_no
                || source != prev.source_actor_hash
                || t < prev.observed_at_ms
                || ord < prev.transport_record_ordinal
                || (kind != "remove_candidate" && duration != prev.duration)
            {
                self.active.remove(&key);
            }
        }

        let ev = RecordedBuffEvent {
            target_actor_hash: tgt.to_string(),
            source_actor_hash: source.clone(),
            bag: bag.to_string(),
            buff_instance_hash: inst_hash.to_string(),
            buff_no,
            kind: kind.to_string(),
            initial,
            source_changed,
            duration,
            duration_seconds: duration_secs,
            raw_start_timestamp: raw_start,
            observed_at_ms: t,
            transport_record_ordinal: ord,
        };

        if policy.models.contains_key(&buff_no.to_string())
            && kind == "apply_candidate"
            && !initial
            && source.is_some()
        {
            self.active.insert(key.clone(), ev.clone());
        }

        if kind == "remove_candidate" {
            if let Some(apply) = self.active.remove(&key) {
                let ctx: Vec<&StageBuff> = self
                    .stage
                    .values()
                    .filter(|v| v.target_actor_hash == tgt && v.expires_ms > t)
                    .collect();
                let bu: Vec<&&StageBuff> = ctx
                    .iter()
                    .filter(|v| v.buff_no == policy.buff_no)
                    .collect();
                let li: Vec<&&StageBuff> = ctx
                    .iter()
                    .filter(|v| v.buff_no == policy.prerequisite_buff_no)
                    .collect();
                let provider = if bu.len() == 1 && li.len() == 1 {
                    bu[0].source_actor_hash.clone()
                } else {
                    None
                };
                let covered = bu.len() == 1 && li.len() == 1 && provider.is_some();
                self.windows.push(RecordedWindow {
                    apply,
                    remove: ev,
                    provider,
                    covered,
                });
                let max_w = policy.max_windows;
                if self.windows.len() > max_w {
                    self.overflow = true;
                    self.windows.remove(0);
                }
            }
            self.stage.remove(&key);
            return;
        }

        if (buff_no == policy.buff_no || buff_no == policy.prerequisite_buff_no)
            && duration_secs.is_some_and(|d| d > 0.0)
        {
            let d = duration_secs.unwrap();
            let old = self.stage.get(&key);
            let refresh = old.is_none_or(|o| {
                o.raw_start_timestamp != raw_start || o.duration != duration
            });
            let expires_ms = if refresh {
                t + d * 1000.0
            } else {
                old.unwrap().expires_ms
            };
            self.stage.insert(
                key,
                StageBuff {
                    target_actor_hash: tgt.to_string(),
                    source_actor_hash: source,
                    buff_no,
                    raw_start_timestamp: raw_start,
                    duration,
                    expires_ms,
                },
            );
        }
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

        // Group windows by (source, target, skillId)
        struct WinGroup<'a> {
            source: String,
            target: String,
            rule: &'a RecordedModelRule,
            windows: Vec<&'a RecordedWindow>,
        }
        let mut groups: BTreeMap<String, WinGroup<'_>> = BTreeMap::new();
        for w in &self.windows {
            let Some(rule) = policy.models.get(&w.apply.buff_no.to_string()) else {
                continue;
            };
            if w.remove.observed_at_ms < cur.start_ms
                || w.remove.observed_at_ms > end_ms
                || w.apply.observed_at_ms < cur.start_ms
            {
                continue;
            }
            let Some(ref src) = w.apply.source_actor_hash else {
                continue;
            };
            let key = format!("{}:{}:{}", src, w.apply.target_actor_hash, rule.skill_id);
            groups
                .entry(key)
                .or_insert_with(|| WinGroup {
                    source: src.clone(),
                    target: w.apply.target_actor_hash.clone(),
                    rule,
                    windows: Vec::new(),
                })
                .windows
                .push(w);
        }

        if groups.is_empty() {
            return snapshot;
        }

        let rate = policy.rate;
        let max_delay = policy.max_gap_delay_ms as f64;
        let buff_no_str = policy.buff_no.to_string();
        let rule_name = bundle
            .policy
            .rules
            .get(&buff_no_str)
            .map(|r| r.name.as_str())
            .unwrap_or("步乱");

        struct Plan {
            source: String,
            from_ms: f64,
            to_ms: f64,
            previous_gain: f64,
            previous_credit: Vec<CreditEntry>,
            credits: Vec<CreditEntry>,
        }
        let mut plans: Vec<Plan> = Vec::new();

        for (_k, g) in &groups {
            let Some(actor_s) = settlement
                .get("actors")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter().find(|a| {
                        a.get("actorHash").and_then(|x| x.as_str()) == Some(g.source.as_str())
                    })
                })
            else {
                continue;
            };
            let sum_amt = actor_s
                .get("targets")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter().find(|t| {
                        t.get("targetActorHash").and_then(|x| x.as_str()) == Some(g.target.as_str())
                    })
                })
                .and_then(|t| t.get("categories"))
                .and_then(|c| c.get("damage"))
                .and_then(|d| d.get("skills"))
                .and_then(|s| s.as_array())
                .and_then(|arr| {
                    arr.iter().find(|s| {
                        s.get("skillId").and_then(|x| x.as_str()) == Some(g.rule.skill_id.as_str())
                    })
                })
                .and_then(|s| s.get("amount"))
                .and_then(|v| v.as_f64());
            let Some(sum_amt) = sum_amt else {
                continue;
            };

            let mut unknown = false;
            struct ModeledOut<'a> {
                origins: Vec<&'a AdmittedHit>,
                amount: f64,
                ratio: f64,
                covered: bool,
                provider: Option<String>,
                at_ms: f64,
            }
            let mut outputs: Vec<ModeledOut<'_>> = Vec::new();
            for w in &g.windows {
                let mut origins = Vec::new();
                for h in &cur.hits {
                    let Some(hord) = h.transport_record_ordinal else {
                        continue;
                    };
                    if h.source_actor_hash != g.source
                        || h.target_actor_hash != g.target
                        || hord < w.apply.transport_record_ordinal
                        || hord > w.remove.transport_record_ordinal
                    {
                        continue;
                    }
                    let tag = recorded_hit_eligible(personal_engine, g.rule, h);
                    let at_apply = hord == w.apply.transport_record_ordinal;
                    let at_remove = hord == w.remove.transport_record_ordinal;
                    if g.rule.reject_boundary_hits.unwrap_or(false)
                        && (at_apply || at_remove)
                        && tag != Some(false)
                    {
                        unknown = true;
                        continue;
                    }
                    if at_apply || (at_remove && !g.rule.include_remove.unwrap_or(false)) {
                        continue;
                    }
                    if tag.is_none() {
                        unknown = true;
                    }
                    if tag == Some(true) {
                        origins.push(h.as_ref());
                    }
                }
                let amt: f64 = origins
                    .iter()
                    .map(|h| h.amount * g.rule.ratio * if w.covered { 1.0 + rate } else { 1.0 })
                    .sum();
                if amt > 0.0 {
                    outputs.push(ModeledOut {
                        origins,
                        amount: amt,
                        ratio: g.rule.ratio,
                        covered: w.covered,
                        provider: w.provider.clone(),
                        at_ms: w.remove.observed_at_ms,
                    });
                }
            }
            let total_out: f64 = outputs.iter().map(|o| o.amount).sum();
            if unknown || outputs.is_empty() || !close(total_out, sum_amt) {
                continue;
            }

            let mine: Vec<SimpleHitRef> = cur
                .hits
                .iter()
                .filter(|h| h.source_actor_hash == g.source)
                .map(|h| SimpleHitRef {
                    amount: h.amount,
                    timestamp_ms: h.timestamp_ms,
                    transport_record_ordinal: h.transport_record_ordinal,
                })
                .collect();
            let raw_gaps = gap_windows(&cur.stat_history, &mine, &g.source);

            for o in &outputs {
                let matches: Vec<_> = snapshot
                    .gap_seconds
                    .iter()
                    .filter(|x| {
                        x.source_actor_hash == g.source
                            && (x.target_actor_hash.as_deref() == Some(g.target.as_str())
                                || x.target_actor_hash.is_none())
                            && x.to_ms >= o.at_ms
                            && x.to_ms <= o.at_ms + max_delay
                            && close(x.missing, o.amount)
                    })
                    .collect();
                if matches.len() != 1 {
                    continue;
                }
                let gap = matches[0];
                let Some(raw) = raw_gaps
                    .iter()
                    .find(|x| x.from_ms == gap.from_ms && (x.to_ms - gap.to_ms).abs() < 1e-6)
                else {
                    continue;
                };
                let school = snapshot.encounter_schools.get(&g.source).cloned();
                let Ok(prev) = reconstruct_gap_jump(
                    bundle,
                    baseline,
                    personal_engine,
                    &g.source,
                    gap.target_actor_hash.as_deref(),
                    gap.missing,
                    raw,
                    school,
                ) else {
                    continue;
                };
                if !close(prev.gain, gap.gain) {
                    continue;
                }
                let mut new_credits = Vec::new();
                let mut ok = true;
                for h in &o.origins {
                    match recorded_component_credit(
                        h.amount,
                        &h.result,
                        o.ratio,
                        &g.source,
                        if o.covered { o.provider.as_deref() } else { None },
                        if o.covered { rate } else { 0.0 },
                        &buff_no_str,
                        rule_name,
                    ) {
                        Ok(rc) => new_credits.extend(rc.credit),
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    continue;
                }
                if let Some(fms) = gap.from_ms {
                    plans.push(Plan {
                        source: g.source.clone(),
                        from_ms: fms,
                        to_ms: gap.to_ms,
                        previous_gain: prev.gain,
                        previous_credit: prev.credit,
                        credits: new_credits,
                    });
                }
            }
        }

        if plans.is_empty() {
            return snapshot;
        }

        // Apply unique non-conflicting replacement plans while enforcing exact conservation
        let mut plan_counts: HashMap<String, usize> = HashMap::new();
        for pl in &plans {
            let k = format!("{}:{}:{}", pl.source, pl.from_ms, pl.to_ms);
            *plan_counts.entry(k).or_insert(0) += 1;
        }

        let mut out = snapshot.clone();
        let valid_ids: HashSet<String> = out
            .actors
            .iter()
            .map(|a| a.id.clone())
            .chain(out.mechanics.iter().map(|m| m.id.clone()))
            .collect();

        for pl in plans {
            let k = format!("{}:{}:{}", pl.source, pl.from_ms, pl.to_ms);
            if plan_counts.get(&k).copied().unwrap_or(0) != 1 {
                continue;
            }
            if pl
                .previous_credit
                .iter()
                .chain(pl.credits.iter())
                .any(|c| !valid_ids.contains(&c.provider_id) || !valid_ids.contains(&c.beneficiary_id))
            {
                continue;
            }

            let apply_delta = |out: &mut AttributionEstimateSnapshot, credits: &[CreditEntry], sign: f64| {
                for x in credits {
                    let delta = x.credited_damage * sign;
                    if let Some(p) = out.actors.iter_mut().find(|a| a.id == x.provider_id) {
                        p.external_given += delta;
                        p.reconstructed_given += delta;
                    } else if let Some(m) = out.mechanics.iter_mut().find(|m| m.id == x.provider_id)
                    {
                        m.external_given += delta;
                        m.reconstructed_given += delta;
                    }
                    if let Some(b) = out.actors.iter_mut().find(|a| a.id == x.beneficiary_id) {
                        b.external_gain += delta;
                        b.reconstructed_gain += delta;
                    }
                    if let Some(tr) = out.transfers.iter_mut().find(|t| {
                        t.provider_id == x.provider_id
                            && t.beneficiary_id == x.beneficiary_id
                            && t.rule_id == x.rule_id
                            && t.reconstructed
                    }) {
                        tr.credited_damage += delta;
                    } else if delta > 0.0 {
                        out.transfers.push(TransferRow {
                            provider_id: x.provider_id.clone(),
                            beneficiary_id: x.beneficiary_id.clone(),
                            rule_id: x.rule_id.clone(),
                            name: x.name.clone(),
                            credited_damage: delta,
                            reconstructed: true,
                        });
                    }
                }
            };

            apply_delta(&mut out, &pl.previous_credit, -1.0);
            apply_delta(&mut out, &pl.credits, 1.0);
            let new_gain: f64 = pl.credits.iter().map(|c| c.credited_damage).sum();
            out.reconstructed_gain += new_gain - pl.previous_gain;
            if let Some(g) = out.gap_seconds.iter_mut().find(|g| {
                g.source_actor_hash == pl.source
                    && g.from_ms == Some(pl.from_ms)
                    && (g.to_ms - pl.to_ms).abs() < 1e-6
            }) {
                g.gain = new_gain;
                g.recorded_damage = true;
            }
        }

        out.transfers.retain(|t| t.credited_damage > 1e-8);
        let given: f64 = out.actors.iter().map(|a| a.external_given).sum::<f64>()
            + out.mechanics.iter().map(|m| m.external_given).sum::<f64>();
        let taken: f64 = out.actors.iter().map(|a| a.external_gain).sum();
        let bad = out
            .actors
            .iter()
            .any(|a| !a.external_given.is_finite() || a.external_given < -0.01 || !a.external_gain.is_finite() || a.external_gain < -0.01 || a.external_gain > a.damage + 0.01)
            || (given - taken).abs() > 1e-7 * given.abs().max(taken.abs()).max(1.0);
        if bad {
            return snapshot;
        }
        out.total_given = given;
        out.total_taken = taken;
        out
    }
}

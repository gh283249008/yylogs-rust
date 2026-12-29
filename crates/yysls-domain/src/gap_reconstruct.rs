//! Residual gap-window discovery and frozen-jump reconstruction matching
//! `modules/domain/gap-reconstruction.cjs` and `modules/rdps-20261225/gap-reconstruction.cjs`.

use anyhow::{bail, Result};
use std::collections::HashMap;
use std::sync::Arc;
use yysls_config::rdps_policy::{ActiveBaselineProfile, RdpsRuleBundle};

use crate::hit_credit::{hit_credit_in_school, CreditEntry, HitCreditInput};
use crate::kungfu::EncounterSchool;
use crate::personal_buffs::{ActiveBuffEffect, ActorAttributes, PersonalBuffEngine};

// A tick shares each actor table until the next write to that table. Keys
// remain immutable across versions even when a write separates the tables.
pub type SharedActorTable<T> = Arc<HashMap<Arc<str>, T>>;

#[derive(Debug, Clone)]
pub struct StatJumpSnapshot {
    pub target_state_known: bool,
    pub game_data_manifest_sha: Option<Option<String>>,
    pub schema_preset: Option<u32>,
    pub effects: Vec<Arc<ActiveBuffEffect>>,
    pub revisions: SharedActorTable<u64>,
    pub attributes: SharedActorTable<Arc<ActorAttributes>>,
    pub weak: SharedActorTable<Option<bool>>,
}

#[derive(Debug, Clone)]
pub struct StatHistoryTick {
    pub t: f64,
    pub transport_record_ordinal: Option<u64>,
    pub actors: HashMap<String, f64>,
    pub jump: Option<StatJumpSnapshot>,
}

#[derive(Debug, Clone)]
pub struct SimpleHitRef {
    pub amount: f64,
    pub timestamp_ms: f64,
    pub transport_record_ordinal: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GapWindow<'a> {
    /// Index of this frozen statistics tick. Multiple ticks can share a timestamp.
    pub(crate) tick_index: usize,
    pub from_ms: Option<f64>,
    pub to_ms: f64,
    pub missing: f64,
    pub transport_record_ordinal: Option<u64>,
    pub jump: Option<&'a StatJumpSnapshot>,
    pub previous_jump: Option<&'a StatJumpSnapshot>,
}

#[inline]
pub fn at_or_before(
    hit_ts: f64,
    hit_ord: Option<u64>,
    tick_ts: f64,
    tick_ord: Option<u64>,
) -> bool {
    match (hit_ord, tick_ord) {
        (Some(ho), Some(to)) => ho <= to,
        _ => hit_ts <= tick_ts,
    }
}

pub fn gap_windows<'a>(
    history: impl IntoIterator<Item = &'a StatHistoryTick>,
    hits: &[SimpleHitRef],
    actor_id: &str,
) -> Vec<GapWindow<'a>> {
    let mut captured = 0.0f64;
    let mut index = 0usize;
    let mut residual = 0.0f64;
    let mut previous: Option<&StatHistoryTick> = None;
    let mut windows: Vec<GapWindow<'a>> = Vec::new();

    for (tick_index, tick) in history.into_iter().enumerate() {
        while index < hits.len()
            && at_or_before(
                hits[index].timestamp_ms,
                hits[index].transport_record_ordinal,
                tick.t,
                tick.transport_record_ordinal,
            )
        {
            captured += hits[index].amount;
            index += 1;
        }
        let Some(&server) = tick.actors.get(actor_id) else {
            continue;
        };
        if !server.is_finite() {
            continue;
        }
        let next = (server - captured).max(0.0);
        let change = next - residual;
        if change > 1e-7 {
            windows.push(GapWindow {
                tick_index,
                from_ms: previous.map(|p| p.t),
                to_ms: tick.t,
                missing: change,
                transport_record_ordinal: tick.transport_record_ordinal,
                jump: tick.jump.as_ref(),
                previous_jump: previous.and_then(|p| p.jump.as_ref()),
            });
        } else if change < 0.0 {
            let mut retract = -change;
            while retract > 1e-7 && !windows.is_empty() {
                let last = windows.last_mut().unwrap();
                let take = last.missing.min(retract);
                last.missing -= take;
                retract -= take;
                if last.missing < 1e-7 {
                    windows.pop();
                }
            }
        }
        if previous.is_none() || previous.and_then(|p| p.actors.get(actor_id).copied()) != Some(server)
        {
            previous = Some(tick);
        }
        residual = next;
    }

    windows.retain(|w| w.missing > 0.01);
    windows
}

#[derive(Debug, Clone)]
pub struct ReconstructedGapResult {
    pub gain: f64,
    pub credit: Vec<CreditEntry>,
    pub issues: Vec<String>,
    pub buff_changed_in_interval: bool,
    pub interval_start_ms: Option<f64>,
    pub buff_snapshot_at_ms: f64,
}

type EffectSignature<'a> = (&'a str, Option<&'a str>, i64, Option<&'a str>, Option<i64>, Option<i64>);

fn effect_sig<'a>(
    effects: &'a [Arc<ActiveBuffEffect>], src: &str, tgt: Option<&str>,
) -> Vec<EffectSignature<'a>> {
    let mut v: Vec<_> = effects
        .iter()
        .filter(|b| b.target_actor_hash == src || tgt == Some(b.target_actor_hash.as_str()))
        .map(|b| (
            b.target_actor_hash.as_str(),
            b.buff_instance_hash.as_deref(),
            b.buff_no,
            b.source_actor_hash.as_deref(),
            b.charge_level,
            b.level,
        ))
        .collect();
    v.sort_unstable();
    v
}

#[allow(clippy::too_many_arguments)]
pub fn reconstruct_gap_jump(
    bundle: &RdpsRuleBundle,
    baseline_profile: &ActiveBaselineProfile,
    personal_engine: &PersonalBuffEngine,
    source_actor_hash: &str,
    target_actor_hash: Option<&str>,
    missing_amount: f64,
    window: &GapWindow<'_>,
    encounter_school: Option<&EncounterSchool>,
) -> Result<ReconstructedGapResult> {
    let Some(jump) = window.jump else {
        bail!("missing_statistic_jump_snapshot");
    };
    if !missing_amount.is_finite() || missing_amount <= 0.0 {
        bail!("invalid_gap_missing_amount");
    }
    let relevant: Vec<_> = jump
        .effects
        .iter()
        .filter(|b| {
            b.target_actor_hash == source_actor_hash
                || target_actor_hash == Some(b.target_actor_hash.as_str())
        })
        .cloned()
        .collect();

    let buff_changed_in_interval = if let Some(prev) = window.previous_jump {
        let rev_changed = |h: &str| {
            jump.revisions.get(h).copied().unwrap_or(0)
                != prev.revisions.get(h).copied().unwrap_or(0)
        };
        rev_changed(source_actor_hash)
            || target_actor_hash.is_some_and(rev_changed)
            || effect_sig(&relevant, source_actor_hash, target_actor_hash)
                != effect_sig(&prev.effects, source_actor_hash, target_actor_hash)
    } else {
        false
    };

    let src_attrs = jump
        .attributes
        .get(source_actor_hash)
        .cloned()
        .unwrap_or_default();
    let tgt_attrs = target_actor_hash
        .and_then(|t| jump.attributes.get(t).cloned())
        .unwrap_or_default();
    let tgt_weak = target_actor_hash
        .and_then(|t| jump.weak.get(t).copied())
        .flatten();
    let src_absent = src_attrs.absent_personal_buffs.clone();

    let input = HitCreditInput {
        game_data_manifest_sha: jump.game_data_manifest_sha.clone(),
        target_state_known: jump.target_state_known,
        amount: missing_amount,
        source_actor_hash: source_actor_hash.to_string(),
        target_actor_hash: target_actor_hash.map(|s| s.to_string()),
        effects: relevant,
        target_attributes: tgt_attrs,
        source_attributes: src_attrs,
        source_absent_buffs: src_absent,
        current_kungfu: None,
        target_weak: tgt_weak,
        personal_damage_bonus: None,
        conditional_damage_eligible: None,
        raw_calcpoint_id: None,
        raw_skill_id: None,
        encounter_school: None,
        schema_preset: jump.schema_preset,
        damage_flags: None,
        observed_at: None,
        transport_record_ordinal: window.transport_record_ordinal,
        sequence: None,
    };

    let res = hit_credit_in_school(bundle, baseline_profile, personal_engine, &input, encounter_school)?;
    let mut issues = res.issues;
    if buff_changed_in_interval {
        issues.push("buff_changed_in_statistic_interval".into());
    }
    Ok(ReconstructedGapResult {
        gain: res.gain,
        credit: res.credit,
        issues,
        buff_changed_in_interval,
        interval_start_ms: window.from_ms,
        buff_snapshot_at_ms: window.to_ms,
    })
}

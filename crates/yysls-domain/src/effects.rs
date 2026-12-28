//! v49 (`rdps-20261225`) effect helpers matching `modules/rdps-20261225/effects.cjs`:
//! - `normalize_chain` (幻鸣·固 stack-owner preservation & equal-split fallback)
//! - `missing_target_bonus` (迷津 conditional bonus when target lacks specific buff)
//! - `collect_typed` & `typed_pool` (泉威 / 浮梁一夜 channel-weighted SCALE pool)

use std::borrow::{Borrow, Cow};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use yysls_config::rdps_policy::{DamageCompositionRow, RdpsBuffRule, RdpsSimplePolicy};

use crate::kungfu::EncounterSchool;
use crate::personal_buffs::{ActiveBuffEffect, PersonalBaselineTotals, PersonalBuffEngine};

pub fn effect_providers(e: &ActiveBuffEffect) -> Vec<String> {
    if let Some(ref cp) = e.chain_providers {
        return cp.clone();
    }
    e.source_actor_hash.iter().cloned().collect()
}

pub fn normalize_chain(
    effects: &[ActiveBuffEffect],
    target: Option<&str>,
    policy: &RdpsSimplePolicy,
    issues: &mut Vec<String>,
) -> Vec<ActiveBuffEffect> {
    normalized_effects(effects, target, policy, issues).into_owned()
}

pub(crate) fn normalized_effects<'a, E>(
    effects: &'a [E],
    target: Option<&str>,
    policy: &RdpsSimplePolicy,
    issues: &mut Vec<String>,
) -> Cow<'a, [E]>
where
    E: Borrow<ActiveBuffEffect> + From<ActiveBuffEffect> + Clone,
{
    let Some(ref decisions) = policy.attribution_decisions else {
        return Cow::Borrowed(effects);
    };
    let regular = decisions.external.huanming.regular;
    let upgraded = decisions.external.huanming.upgraded;
    let Some(tgt) = target else {
        return Cow::Borrowed(effects);
    };
    let is_relevant = |e: &ActiveBuffEffect| {
        e.target_actor_hash == tgt && (e.buff_no == upgraded || e.buff_no == regular)
    };
    let borrowed = effects.iter().map(<E as Borrow<ActiveBuffEffect>>::borrow);
    if !borrowed.clone().any(|e| e.buff_no == upgraded && is_relevant(e)) {
        return Cow::Borrowed(effects);
    }

    let members: Vec<&ActiveBuffEffect> = borrowed.filter(|e| is_relevant(e)).collect();
    let chain: Vec<&ActiveBuffEffect> = members.iter().copied().filter(|e| e.buff_no == upgraded).collect();
    let mut others: Vec<E> = effects
        .iter()
        .filter(|&e| !is_relevant(e.borrow()))
        .cloned()
        .collect();

    let mut owners_set: BTreeSet<String> = BTreeSet::new();
    for m in &members {
        for p in effect_providers(m) {
            if !p.is_empty() {
                owners_set.insert(p);
            }
        }
    }
    let owners: Vec<String> = owners_set.into_iter().collect();

    let total = chain[0].charge_level;
    let max_stacks = policy
        .rules
        .get(&upgraded.to_string())
        .and_then(|r| r.max_stacks)
        .unwrap_or(0);
    let Some(total) = total.filter(|&t| t >= 1 && t <= max_stacks) else {
        issues.push(format!("unknown_stacks:{upgraded}"));
        return Cow::Owned(others);
    };
    if chain.iter().any(|e| e.charge_level != Some(total)) {
        issues.push(format!("unknown_stacks:{upgraded}"));
        return Cow::Owned(others);
    }
    if owners.is_empty() {
        issues.push("missing_provider:huanming".into());
        return Cow::Owned(others);
    }

    let mut parts = if chain.len() == 1 {
        chain[0].stack_parts.clone()
    } else {
        None
    };

    let valid_parts = parts.as_ref().is_some_and(|ps| {
        ps.len() == owners.len()
            && ps
                .iter()
                .all(|(id, n)| owners.contains(id) && *n >= 1.0 && (n.fract() == 0.0))
            && (ps.iter().map(|(_, n)| *n).sum::<f64>() - total as f64).abs() < 1e-9
    });
    if !valid_parts {
        let share = (total as f64) / (owners.len() as f64);
        parts = Some(owners.iter().map(|id| (id.clone(), share)).collect());
        issues.push(format!("huanming_equal_confirmed_providers:{}", owners.len()));
    }

    let parts_val = parts.unwrap();
    let mut merged = chain[0].clone();
    merged.ambiguous_stack_owner = false;
    merged.source_actor_hash = Some(parts_val[0].0.clone());
    merged.stack_parts = Some(parts_val);
    others.push(merged.into());
    Cow::Owned(others)
}

pub fn missing_target_bonus(
    rule: &RdpsBuffRule,
    effects: &[Arc<ActiveBuffEffect>],
    target: Option<&str>,
    target_state_known: bool,
    issues: &mut Vec<String>,
    buff_no: i64,
) -> f64 {
    let Some(absent_id) = rule.absent_target_buff else {
        return 0.0;
    };
    if let Some(tgt) = target {
        if effects
            .iter()
            .any(|b| b.target_actor_hash == tgt && b.buff_no == absent_id)
        {
            return 0.0;
        }
    }
    if target_state_known {
        rule.absent_rate.unwrap_or(0.0)
    } else {
        issues.push(format!("target_buff_absence_unknown:{buff_no}"));
        0.0
    }
}

#[derive(Debug, Clone)]
pub struct TypedDamageItem {
    pub provider_id: String,
    pub rule_id: String,
    pub effect_id: Option<String>,
    pub name: String,
    pub rate: f64,
}

#[allow(clippy::too_many_arguments)]
pub fn collect_typed(
    list: &mut Vec<TypedDamageItem>,
    buff_no: i64,
    provider_id: &str,
    effect_id: Option<&str>,
    rule: &RdpsBuffRule,
    personal_buffs: &PersonalBuffEngine,
    raw_calcpoint_id: Option<i64>,
    schema_preset: Option<u32>,
    effects: &[Arc<ActiveBuffEffect>],
    source_actor_hash: &str,
    issues: &mut Vec<String>,
    observed_personal: &mut PersonalBaselineTotals,
) {
    let mut rate = rule.rate.unwrap_or(0.0);
    if let Some(ref tags) = rule.tags {
        let mut unknown = false;
        let matched = tags.iter().any(|&tag| {
            let state = personal_buffs.calcpoint_has_tag(raw_calcpoint_id, tag, schema_preset);
            unknown |= state.is_none();
            state == Some(true)
        });
        if matched {
            rate += rule.tag_rate.unwrap_or(0.0);
            if let Some(att_buff) = rule.attacker_buff {
                if effects
                    .iter()
                    .any(|b| b.target_actor_hash == source_actor_hash && b.buff_no == att_buff)
                {
                    let p_rate = rule.personal_rate.unwrap_or(0.0);
                    for val in observed_personal.typed_damage.values_mut() {
                        *val += p_rate;
                    }
                    observed_personal.entries.push(json!({
                        "buffNo": att_buff,
                        "viaBuffNo": buff_no,
                        "name": rule.personal_name.as_deref().unwrap_or(""),
                        "pool": "typedDamage",
                        "channel": "all",
                        "rate": p_rate,
                        "sourceActorHash": source_actor_hash,
                        "conditionBasis": "attacker-buff-and-target-tag"
                    }));
                }
            }
        } else if unknown {
            issues.push(format!("typed_damage_tag_unknown:{buff_no}"));
        }
    }
    list.push(TypedDamageItem {
        provider_id: provider_id.to_string(),
        rule_id: buff_no.to_string(),
        effect_id: effect_id.map(|s| s.to_string()),
        name: rule.name.clone(),
        rate,
    });
}

/// Helper used by `SimpleRdpsStream` (v49) when ingesting buffs to link `幻鸣` -> `幻鸣·固` stack chains.
#[allow(clippy::too_many_arguments)]
pub fn link_stacks_v49(
    buffs: &mut BTreeMap<String, Arc<ActiveBuffEffect>>,
    just_removed: &mut Option<(f64, Option<u64>, Arc<ActiveBuffEffect>)>,
    regular_id: i64,
    next: &mut ActiveBuffEffect,
    prior: Option<&Arc<ActiveBuffEffect>>,
    rule: Option<&RdpsBuffRule>,
    t: f64,
    close_interval: &mut dyn FnMut(&str, f64),
) {
    let Some(rule) = rule else {
        return;
    };
    let Some(ref stack_chain) = rule.stack_chain else {
        return;
    };
    let upgraded = stack_chain == "upgraded";
    let is_active = |b: &ActiveBuffEffect| b.target_actor_hash == next.target_actor_hash && b.expires_ms > t;
    let is_base = |b: &ActiveBuffEffect| b.buff_no == regular_id;

    let same = prior.filter(|p| is_active(p) && (p.buff_no == next.buff_no || (upgraded && is_base(p))));
    let incoming = next.source_actor_hash.clone();
    let mut before = same.cloned();

    if upgraded {
        let mut linked = Vec::new();
        let mut to_remove_keys: Vec<String> = Vec::new();
        for (k, b) in buffs.iter() {
            if is_active(b) && is_base(b) {
                let is_same = same.is_some_and(|s| s.buff_instance_hash == b.buff_instance_hash && s.buff_no == b.buff_no);
                if !is_same {
                    linked.push(b.clone());
                }
                let is_prior = prior.is_some_and(|p| p.buff_instance_hash == b.buff_instance_hash && p.target_actor_hash == b.target_actor_hash);
                if !is_prior {
                    to_remove_keys.push(k.clone());
                }
            }
        }
        for k in to_remove_keys {
            close_interval(&k, t);
            buffs.remove(&k);
        }
        if before.is_none() && linked.is_empty() {
            if let Some((rt, rord, ref rbuff)) = just_removed {
                if (*rt - t).abs() < 1e-9
                    && *rord == next.transport_record_ordinal
                    && is_active(rbuff)
                    && is_base(rbuff)
                {
                    linked.push(rbuff.clone());
                }
            }
        }
        *just_removed = None;
        if before.is_none() && linked.len() == 1 {
            before = Some(linked[0].clone());
        }
        let mut cp = Vec::new();
        for b in &linked {
            cp.extend(effect_providers(b));
        }
        next.chain_providers = Some(cp);
    }

    let max_stacks = rule.max_stacks.unwrap_or(1);
    let Some(n) = next.charge_level.filter(|&v| v >= 1 && v <= max_stacks) else {
        return;
    };
    let previous = before.as_ref().and_then(|b| b.charge_level);
    let mut known_set: HashSet<String> = HashSet::new();
    let mut known: Vec<String> = Vec::new();
    if let Some(ref b) = before {
        for p in effect_providers(b) {
            if !p.is_empty() && known_set.insert(p.clone()) {
                known.push(p);
            }
        }
    }
    if let Some(ref cp) = next.chain_providers {
        for p in cp {
            if !p.is_empty() && known_set.insert(p.clone()) {
                known.push(p.clone());
            }
        }
    }
    if let Some(ref inc) = incoming {
        if !inc.is_empty() && known_set.insert(inc.clone()) {
            known.push(inc.clone());
        }
    }

    let snapshot = next.initial || next.kind == "snapshot";
    let mut parts: Option<Vec<(String, f64)>> = None;

    if let (Some(ref b), Some(prev_n)) = (&before, previous) {
        if prev_n > 0 {
            if let Some(ref b_parts) = b.stack_parts {
                let same_instance = b.buff_instance_hash == next.buff_instance_hash
                    && next.raw_start_timestamp.is_some()
                    && next.raw_start_timestamp == b.raw_start_timestamp;
                if (!snapshot || same_instance)
                    && n == prev_n
                    && known.iter().all(|k| b_parts.iter().any(|(p, _)| p == k))
                {
                    parts = Some(b_parts.clone());
                }
                if !snapshot && n == prev_n + 1 {
                    if let Some(ref inc) = incoming {
                        if known
                            .iter()
                            .all(|k| k == inc || b_parts.iter().any(|(p, _)| p == k))
                        {
                            let mut tally: Vec<(String, f64)> = b_parts.clone();
                            if let Some(entry) = tally.iter_mut().find(|(p, _)| p == inc) {
                                entry.1 += 1.0;
                            } else {
                                tally.push((inc.clone(), 1.0));
                            }
                            parts = Some(tally);
                        }
                    }
                }
            }
        }
    }

    if (!upgraded || n == 1)
        && incoming.is_some()
        && (n == 1 || (!next.ambiguous_stack_owner && known.len() == 1))
    {
        parts = Some(vec![(incoming.unwrap(), n as f64)]);
    }

    if let Some(ps) = parts {
        next.chain_providers = Some(ps.iter().map(|(p, _)| p.clone()).collect());
        next.stack_parts = Some(ps);
    } else {
        next.chain_providers = Some(known);
    }

    if upgraded
        && next
            .chain_providers
            .as_ref()
            .is_some_and(|cp| !cp.is_empty())
    {
        next.ambiguous_stack_owner = false;
    }
}

/// Computes weighted typed-damage pool removal fraction for `typed_pool`.
pub fn compute_typed_removed_fraction(
    personal_typed: &BTreeMap<String, f64>,
    self_rate: f64,
    external_sum: f64,
    school: Option<&EncounterSchool>,
    composition: Option<&DamageCompositionRow>,
    issues: &mut Vec<String>,
) -> Option<f64> {
    let base = |k: &str| 1.0 + self_rate + personal_typed.get(k).copied().unwrap_or(0.0);
    let frac = |k: &str| external_sum / (base(k) + external_sum);

    if let (Some(comp), Some(sc)) = (composition, school) {
        if !sc.channel.is_empty() {
            return Some(frac("physical") * comp.physical + frac(&sc.channel) * comp.attribute);
        }
    }
    // Check if all personal typed_damage channels have identical value
    let mut vals = personal_typed.values();
    if let Some(&first) = vals.next() {
        if vals.all(|&v| (v - first).abs() < 1e-12) {
            return Some(frac("physical"));
        }
    }
    issues.push("typed_damage_school_unknown".into());
    None
}

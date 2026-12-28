//! Single-hit counterfactual rDPS credit engine supporting both legacy
//! (`modules/domain/hit-credit.cjs`) and v49 (`modules/rdps-20261225/hit-credit.cjs`).

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use yysls_config::client_build::GameDataProfilesConfig;
use yysls_config::rdps_policy::{ActiveBaselineProfile, RdpsBuffRule, RdpsRuleBundle};

use crate::effects::{
    collect_typed, compute_typed_removed_fraction, missing_target_bonus, normalized_effects,
    TypedDamageItem,
};
use crate::kungfu::{resolve_encounter_school, EncounterSchool};
use crate::personal_buffs::{ActiveBuffEffect, ActorAttributes, PersonalBuffEngine};
use crate::resistance::physical_resistance_multiplier;

#[derive(Debug, Clone)]
pub struct HitCreditInput {
    pub game_data_manifest_sha: Option<Option<String>>,
    pub target_state_known: bool,
    pub amount: f64,
    pub source_actor_hash: String,
    pub target_actor_hash: Option<String>,
    pub effects: Vec<Arc<ActiveBuffEffect>>,
    pub target_attributes: Arc<ActorAttributes>,
    pub source_attributes: Arc<ActorAttributes>,
    pub source_absent_buffs: Vec<i64>,
    pub current_kungfu: Option<i64>,
    pub target_weak: Option<bool>,
    pub personal_damage_bonus: Option<f64>,
    pub conditional_damage_eligible: Option<bool>,
    pub raw_calcpoint_id: Option<i64>,
    pub raw_skill_id: Option<i64>,
    pub encounter_school: Option<EncounterSchool>,
    pub schema_preset: Option<u32>,
    pub damage_flags: Option<i64>,
    pub observed_at: Option<String>,
    pub transport_record_ordinal: Option<u64>,
    pub sequence: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditEntry {
    pub provider_id: String,
    pub beneficiary_id: String,
    pub rule_id: String,
    pub effect_id: Option<String>,
    pub name: String,
    pub pool_id: String,
    pub weight: f64,
    pub credited_damage: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_basis: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttackChannelComponent {
    pub baseline: f64,
    pub personal_baseline: f64,
    pub self_baseline: f64,
    pub attribute_channel: String,
    pub external_sum: f64,
    pub original_fraction: f64,
    pub share: f64,
    pub log_gain: f64,
    pub other_log_gain: f64,
    pub effective_multiplier: f64,
    pub unweighted_credited_damage: f64,
    pub credited_damage: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolAllocationSummary {
    pub id: String,
    pub baseline: Option<f64>,
    pub external_sum: Option<f64>,
    pub effective_multiplier: f64,
    pub log_weight: f64,
    pub credit_weight: f64,
    pub unweighted_credited_damage: f64,
    pub credited_damage: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub components: Option<BTreeMap<String, AttackChannelComponent>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HitCreditResult {
    pub status: String,
    pub gain: f64,
    pub unweighted_gain: f64,
    pub credit: Vec<CreditEntry>,
    pub issues: Vec<String>,
    pub personal_baseline_known: bool,
    pub personal_damage_bonus: f64,
    pub observed_personal_entries_count: usize,
    pub self_damage_bonus: f64,
    pub damage_without_external: f64,
    pub conservation_error: f64,
    pub pools: Vec<PoolAllocationSummary>,
}

struct ActiveChosen<'a> {
    effect: &'a ActiveBuffEffect,
    rule: &'a RdpsBuffRule,
    defense_per_stack: Option<f64>,
    stacks: i64,
    provider_id: Option<&'a str>,
}

struct PoolEntry {
    provider_id: String,
    beneficiary_id: String,
    rule_id: String,
    effect_id: Option<String>,
    name: String,
    weight: f64,
}

struct CalcPool {
    id: String,
    baseline: Option<f64>,
    external_sum: Option<f64>,
    log_gain: f64,
    credit_weight_override: Option<f64>,
    components: Option<BTreeMap<String, AttackChannelComponent>>,
    entries: Vec<PoolEntry>,
}

// Defense is the only versioned field. The outer None means the profile
// cannot be resolved. A resolved rule may have no defense component.
fn resolve_defense_per_stack(
    profiles: &GameDataProfilesConfig,
    base: Option<f64>,
    buff_id: &str,
    game_data_manifest_sha: Option<Option<&str>>,
) -> Option<Option<f64>> {
    if !profiles.versioned_rule_ids.iter().any(|id| id == buff_id) {
        return Some(base);
    }
    let Some(manifest_opt) = game_data_manifest_sha else {
        return Some(base);
    };
    let hash = manifest_opt?;
    let prof = profiles.profiles.get(hash)?;
    let ov = prof.rule_overrides.get(buff_id)?;
    Some(Some(ov.defense_per_stack))
}

pub fn simple_hit_credit(
    bundle: &RdpsRuleBundle,
    baseline_profile: &ActiveBaselineProfile,
    personal_engine: &PersonalBuffEngine,
    input: &HitCreditInput,
) -> Result<HitCreditResult> {
    hit_credit_in_school(bundle, baseline_profile, personal_engine, input, input.encounter_school.as_ref())
}

pub(crate) fn hit_credit_in_school(
    bundle: &RdpsRuleBundle,
    baseline_profile: &ActiveBaselineProfile,
    personal_engine: &PersonalBuffEngine,
    input: &HitCreditInput,
    encounter_school: Option<&EncounterSchool>,
) -> Result<HitCreditResult> {
    if !input.amount.is_finite() || input.amount < 0.0 {
        bail!("invalid_simple_hit");
    }
    let gd_ref: Option<Option<&str>> = input
        .game_data_manifest_sha
        .as_ref()
        .map(|o| o.as_deref());

    let conditional_damage_eligible = input.conditional_damage_eligible.or_else(|| {
        personal_engine.normal_damage_eligible(input.raw_calcpoint_id, input.schema_preset)
    });

    let mut issues: Vec<String> = Vec::new();
    let effects = if bundle.is_current_v49 {
        normalized_effects(
            &input.effects,
            input.target_actor_hash.as_deref(),
            &bundle.policy,
            &mut issues,
        )
    } else {
        std::borrow::Cow::Borrowed(input.effects.as_slice())
    };

    let fixed_school = if bundle
        .policy
        .fixed_encounter_school
        .as_ref()
        .is_some_and(|f| f.enabled)
    {
        encounter_school.filter(|s| s.basis == "fixed-encounter-school")
    } else {
        None
    };

    let fallback_school = if fixed_school.is_none() {
        resolve_encounter_school(
            &bundle.kungfu_channels,
            bundle.is_current_v49,
            input.raw_skill_id,
            input.raw_calcpoint_id,
            input.current_kungfu,
        )
    } else {
        None
    };
    let school = fixed_school.or(fallback_school.as_ref());
    let liupai_key = school.map(|s| s.liupai_id.to_string());
    let composition = liupai_key
        .as_ref()
        .and_then(|id| bundle.damage_composition.by_liupai.get(id));
    let attack_weight = liupai_key
        .as_ref()
        .and_then(|id| bundle.attack_weights.by_liupai.get(id));

    // 1. Choose strongest active effect per rule family
    struct ChosenSlot<'a> {
        score: f64,
        item: ActiveChosen<'a>,
        ambiguous: bool,
    }
    let mut chosen: BTreeMap<&str, ChosenSlot<'_>> = BTreeMap::new();

    for eff in effects.iter() {
        let bno_str = eff.buff_no.to_string();
        let Some(rule) = bundle.policy.rules.get(&bno_str) else {
            continue;
        };
        let expected_holder = if rule.holder == "source" {
            Some(input.source_actor_hash.as_str())
        } else {
            input.target_actor_hash.as_deref()
        };
        if expected_holder != Some(eff.target_actor_hash.as_str()) {
            continue;
        }
        let Some(defense_per_stack) = resolve_defense_per_stack(
            &bundle.game_data_profiles, rule.defense_per_stack, &bno_str, gd_ref,
        ) else {
            issues.push(format!("game_data_version_unknown:{}", eff.buff_no));
            continue;
        };
        if let Some(ref lvls) = rule.levels {
            if !eff.level.is_some_and(|l| lvls.contains(&l)) {
                issues.push(format!("unknown_level:{}", eff.buff_no));
                continue;
            }
        }
        if rule.requires_normal_damage.unwrap_or(false) {
            let elig = personal_engine.normal_damage_eligible(input.raw_calcpoint_id, input.schema_preset);
            if elig != Some(true) {
                if elig.is_none() {
                    issues.push(format!("normal_damage_unknown:{}", eff.buff_no));
                }
                continue;
            }
        }
        if rule.requires_resource_success.unwrap_or(false) && eff.resource_change_success != Some(true) {
            if eff.resource_change_success != Some(false) {
                issues.push(format!("resource_success_unknown:{}", eff.buff_no));
            }
            continue;
        }
        let max_stacks = rule.max_stacks.unwrap_or(1);
        let stacks = if rule.max_stacks.is_some() {
            eff.charge_level
        } else {
            Some(1)
        };
        let Some(stacks) = stacks.filter(|&s| s >= 1 && s <= max_stacks) else {
            issues.push(format!("unknown_stacks:{}", eff.buff_no));
            continue;
        };
        if eff.ambiguous_stack_owner {
            issues.push(format!("ambiguous_stack_owner:{}", eff.buff_no));
            continue;
        }
        let provider_id = rule
            .credit_provider_id
            .as_deref()
            .or(eff.source_actor_hash.as_deref());
        let mag = rule
            .rate
            .or_else(|| rule.resistance_per_stack.map(|r| r * stacks as f64))
            .or_else(|| defense_per_stack.map(|d| d * stacks as f64))
            .unwrap_or(0.0);
        let score = (rule.priority.unwrap_or(0) as f64) * 100.0 + mag;

        let item = ActiveChosen {
            effect: eff,
            rule,
            defense_per_stack,
            stacks,
            provider_id,
        };
        match chosen.get_mut(rule.family.as_str()) {
            None => {
                chosen.insert(
                    rule.family.as_str(),
                    ChosenSlot {
                        score,
                        item,
                        ambiguous: false,
                    },
                );
            }
            Some(old) => {
                if score > old.score {
                    *old = ChosenSlot {
                        score,
                        item,
                        ambiguous: false,
                    };
                } else if (score - old.score).abs() == 0.0 && provider_id != old.item.provider_id {
                    old.ambiguous = true;
                }
            }
        }
    }

    if let Some(att) = chosen.get("attack") {
        if att.item.rule.provider_only.unwrap_or(false)
            && att.item.provider_id != Some(input.source_actor_hash.as_str())
        {
            issues.push("source_only_attack_variant".into());
        }
    }

    let mut active = Vec::with_capacity(chosen.len());
    for slot in chosen.into_values() {
        if slot.ambiguous {
            issues.push(format!("ambiguous_provider:{}", slot.item.rule.family));
            continue;
        }
        if slot.item.provider_id.is_none() {
            issues.push(format!("missing_provider:{}", slot.item.rule.family));
            continue;
        }
        if slot.item.rule.provider_only.unwrap_or(false)
            && slot.item.provider_id != Some(input.source_actor_hash.as_str())
        {
            issues.push(format!("provider_only:{}", slot.item.effect.buff_no));
            continue;
        }
        if slot.item.rule.requires_weak.unwrap_or(false) && input.target_weak != Some(true) {
            if input.target_weak.is_none() {
                issues.push(format!("target_weak_unknown:{}", slot.item.effect.buff_no));
            }
            continue;
        }
        active.push(slot.item);
    }

    let personal_baseline_known = input.personal_damage_bonus.is_some();
    if let Some(pdb) = input.personal_damage_bonus {
        if !pdb.is_finite() || pdb < 0.0 {
            bail!("invalid_personal_damage_bonus");
        }
    }

    let replaced: HashSet<i64> = active
        .iter()
        .filter(|e| e.rule.replaces_personal_baseline.unwrap_or(false))
        .map(|e| e.effect.buff_no)
        .collect();

    let mut observed_personal = personal_engine.observed_personal_baseline(
        &effects,
        &replaced,
        &input.source_actor_hash,
        input.target_actor_hash.as_deref(),
        &input.target_attributes,
        &input.source_attributes,
        input.target_weak,
        input.current_kungfu,
        fixed_school,
        &input.source_absent_buffs,
        &bundle.game_data_profiles,
        gd_ref,
        input.schema_preset,
        input.raw_calcpoint_id,
        input.raw_skill_id,
        input.damage_flags,
    );
    issues.append(&mut observed_personal.issues);

    let personal_damage_bonus = match input.personal_damage_bonus {
        Some(v) => v,
        None => {
            issues.push("personal_damage_bonus_unobserved".into());
            observed_personal.damage
        }
    };

    // 2. Collect pool contributions
    let mut pools: Vec<CalcPool> = Vec::new();
    if observed_personal.archer > 0.0 {
        pools.push(CalcPool {
            id: "archer".into(),
            baseline: Some(1.0 + observed_personal.archer),
            external_sum: Some(0.0),
            log_gain: 0.0,
            credit_weight_override: None,
            components: None,
            entries: Vec::new(),
        });
    }
    if observed_personal.pre_damage_multiplier > 1.0 {
        pools.push(CalcPool {
            id: "pre-damage".into(),
            baseline: Some(observed_personal.pre_damage_multiplier),
            external_sum: Some(0.0),
            log_gain: 0.0,
            credit_weight_override: None,
            components: None,
            entries: Vec::new(),
        });
    }
    if !bundle.is_current_v49 {
        for (ch, &rate) in &observed_personal.typed_damage {
            if rate > 0.0 {
                pools.push(CalcPool {
                    id: format!("typed-damage-{ch}"),
                    baseline: Some(1.0 + rate),
                    external_sum: Some(0.0),
                    log_gain: 0.0,
                    credit_weight_override: None,
                    components: None,
                    entries: Vec::new(),
                });
            }
        }
    }
    if let Some(ref sf) = observed_personal.skill_formula {
        for (ch, &rate) in sf {
            if rate > 0.0 {
                pools.push(CalcPool {
                    id: format!("skill-formula-{ch}"),
                    baseline: Some(1.0 + rate),
                    external_sum: Some(0.0),
                    log_gain: 0.0,
                    credit_weight_override: None,
                    components: None,
                    entries: Vec::new(),
                });
            }
        }
    }

    struct PoolItem {
        provider_id: String,
        buff_no: i64,
        effect_id: Option<String>,
        name: String,
        attack_channels: Option<Vec<String>>,
        reduction: f64,
        synthetic_penetration: bool,
    }

    let mut resistance: Vec<PoolItem> = Vec::new();
    let mut attribute_resistance: Vec<PoolItem> = Vec::new();
    let mut defense: Vec<PoolItem> = Vec::new();
    let mut damage_pool: Vec<PoolItem> = Vec::new();
    let mut attack_pool: Vec<PoolItem> = Vec::new();
    let mut separate_pool: Vec<PoolItem> = Vec::new();
    let mut typed_list: Vec<TypedDamageItem> = Vec::new();

    let make_entry = |provider_id: &str,
                      buff_no: i64,
                      effect_id: Option<&str>,
                      name: &str,
                      weight: f64| PoolEntry {
        provider_id: provider_id.to_string(),
        beneficiary_id: input.source_actor_hash.clone(),
        rule_id: buff_no.to_string(),
        effect_id: effect_id.map(|s| s.to_string()),
        name: name.to_string(),
        weight,
    };

    for e in &active {
        let r = e.rule;
        let provider_id = e.provider_id.unwrap();
        if bundle.is_current_v49 && r.pool.as_deref() == Some("typedDamage") {
            collect_typed(
                &mut typed_list,
                e.effect.buff_no,
                provider_id,
                e.effect.buff_instance_hash.as_deref(),
                r,
                personal_engine,
                input.raw_calcpoint_id,
                input.schema_preset,
                &effects,
                &input.source_actor_hash,
                &mut issues,
                &mut observed_personal,
            );
            continue;
        }

        let mut rate = r.rate.unwrap_or(0.0);
        if bundle.is_current_v49 && r.absent_target_buff.is_some() {
            rate += missing_target_bonus(
                r,
                &effects,
                input.target_actor_hash.as_deref(),
                input.target_state_known,
                &mut issues,
                e.effect.buff_no,
            );
        }

        if let Some(dot_rate) = r.dot_rate_per_stack {
            rate = 0.0;
            let kind = personal_engine.calcpoint_type(input.raw_calcpoint_id, input.schema_preset);
            if conditional_damage_eligible == Some(true) && kind == Some(2) {
                rate = dot_rate * (e.stacks as f64);
                if let Some(dot_cond) = r.dot_conditional_rate_per_stack {
                    let matches = if let Some(ck) = input.current_kungfu {
                        Some(r.kungfu.as_ref().is_some_and(|ks| ks.contains(&ck)))
                    } else if let Some(fs) = fixed_school {
                        Some(
                            r.conditional_school_ids
                                .as_ref()
                                .is_some_and(|cs| cs.contains(&fs.liupai_id)),
                        )
                    } else {
                        None
                    };
                    if matches == Some(true) {
                        rate += dot_cond * (e.stacks as f64);
                        if input.current_kungfu.is_none() {
                            issues.push(format!("conditional_extra_fixed_school:{}", e.effect.buff_no));
                        }
                    } else if matches.is_none() {
                        issues.push(format!("conditional_extra_not_applied:{}", e.effect.buff_no));
                    }
                }
            } else if conditional_damage_eligible == Some(true)
                && kind == Some(1)
                && input.raw_calcpoint_id == r.special_calcpoint_id
            {
                rate = r.special_rate_per_stack.unwrap_or(0.0) * (e.stacks as f64);
            } else if conditional_damage_eligible.is_none() || kind.is_none() {
                issues.push(format!("jingshen_damage_condition_unknown:{}", e.effect.buff_no));
            }
        }

        if let Some(cond_rate) = r.conditional_rate {
            let matches = if let Some(ck) = input.current_kungfu {
                Some(r.kungfu.as_ref().is_some_and(|ks| ks.contains(&ck)))
            } else if let Some(fs) = fixed_school {
                Some(
                    r.conditional_school_ids
                        .as_ref()
                        .is_some_and(|cs| cs.contains(&fs.liupai_id)),
                )
            } else {
                None
            };
            let eligibility = if conditional_damage_eligible.is_none()
                && fixed_school.is_some()
                && bundle
                    .policy
                    .fixed_encounter_school
                    .as_ref()
                    .and_then(|f| f.unknown_hp_damage_type.as_deref())
                    == Some("normal-damage-estimate")
            {
                Some(true)
            } else {
                conditional_damage_eligible
            };
            if matches == Some(true) && eligibility == Some(true) {
                rate += cond_rate;
                if input.current_kungfu.is_none() {
                    issues.push(format!("conditional_extra_fixed_school:{}", e.effect.buff_no));
                }
                if conditional_damage_eligible.is_none() {
                    issues.push(format!(
                        "conditional_extra_hp_type_estimate:{}",
                        e.effect.buff_no
                    ));
                }
            } else if matches.is_none() || (matches == Some(true) && eligibility.is_none()) {
                issues.push(format!("conditional_extra_not_applied:{}", e.effect.buff_no));
            }
        }

        if bundle.is_current_v49 {
            if let Some(fsar) = r.full_stack_attribute_resistance {
                if Some(e.stacks) == r.max_stacks {
                    attribute_resistance.push(PoolItem {
                        provider_id: provider_id.to_string(),
                        buff_no: e.effect.buff_no,
                        effect_id: e.effect.buff_instance_hash.clone(),
                        name: r.name.clone(),
                        attack_channels: None,
                        reduction: fsar,
                        synthetic_penetration: false,
                    });
                }
            }
        }
        if let Some(arr) = r.attribute_resistance_reduction {
            attribute_resistance.push(PoolItem {
                provider_id: provider_id.to_string(),
                buff_no: e.effect.buff_no,
                effect_id: e.effect.buff_instance_hash.clone(),
                name: r.name.clone(),
                attack_channels: None,
                reduction: arr,
                synthetic_penetration: false,
            });
        }
        if let Some(ref ap) = r.attribute_penetration {
            if let Some(sc) = school {
                if sc.channel == ap.channel {
                    attribute_resistance.push(PoolItem {
                        provider_id: provider_id.to_string(),
                        buff_no: e.effect.buff_no,
                        effect_id: e.effect.buff_instance_hash.clone(),
                        name: r.name.clone(),
                        attack_channels: None,
                        reduction: ap.points,
                        synthetic_penetration: true,
                    });
                }
            } else {
                issues.push("penetration_school_composition_unknown".into());
            }
        }

        if r.pool.as_deref() == Some("separate") {
            separate_pool.push(PoolItem {
                provider_id: provider_id.to_string(),
                buff_no: e.effect.buff_no,
                effect_id: e.effect.buff_instance_hash.clone(),
                name: r.name.clone(),
                attack_channels: None,
                reduction: rate,
                synthetic_penetration: false,
            });
            continue;
        }
        if r.pool.as_deref() == Some("damage") {
            if rate > 0.0 {
                damage_pool.push(PoolItem {
                    provider_id: provider_id.to_string(),
                    buff_no: e.effect.buff_no,
                    effect_id: e.effect.buff_instance_hash.clone(),
                    name: r.name.clone(),
                    attack_channels: None,
                    reduction: rate,
                    synthetic_penetration: false,
                });
            }
            continue;
        }
        if r.family == "attack" {
            attack_pool.push(PoolItem {
                provider_id: provider_id.to_string(),
                buff_no: e.effect.buff_no,
                effect_id: e.effect.buff_instance_hash.clone(),
                name: r.name.clone(),
                attack_channels: r.attack_channels.clone(),
                reduction: rate,
                synthetic_penetration: false,
            });
            continue;
        }
        if bundle.is_current_v49 && r.stack_chain.as_deref() == Some("upgraded") {
            if let Some(ref parts) = e.effect.stack_parts {
                let per_stack = r.resistance_per_stack.unwrap_or(0.0);
                for (prov, count) in parts {
                    resistance.push(PoolItem {
                        provider_id: prov.clone(),
                        buff_no: e.effect.buff_no,
                        effect_id: e.effect.buff_instance_hash.clone(),
                        name: r.name.clone(),
                        attack_channels: None,
                        reduction: per_stack * count,
                        synthetic_penetration: false,
                    });
                }
            }
            continue;
        }
        if r.resistance_per_stack.is_some() || r.full_stack_resistance.is_some() {
            let red = r.resistance_per_stack.unwrap_or(0.0) * (e.stacks as f64)
                + if Some(e.stacks) == r.max_stacks {
                    r.full_stack_resistance.unwrap_or(0.0)
                } else {
                    0.0
                };
            if red != 0.0 {
                resistance.push(PoolItem {
                    provider_id: provider_id.to_string(),
                    buff_no: e.effect.buff_no,
                    effect_id: e.effect.buff_instance_hash.clone(),
                    name: r.name.clone(),
                    attack_channels: None,
                    reduction: red,
                    synthetic_penetration: false,
                });
            }
        }
        if let Some(dps) = e.defense_per_stack {
            defense.push(PoolItem {
                provider_id: provider_id.to_string(),
                buff_no: e.effect.buff_no,
                effect_id: e.effect.buff_instance_hash.clone(),
                name: r.name.clone(),
                attack_channels: None,
                reduction: dps * (e.stacks as f64),
                synthetic_penetration: false,
            });
        }
        if r.rate.is_some_and(|v| v > 0.0) && provider_id != input.source_actor_hash {
            pools.push(CalcPool {
                id: r.family.clone(),
                baseline: Some(1.0),
                external_sum: Some(rate),
                log_gain: rate.ln_1p(),
                credit_weight_override: None,
                components: None,
                entries: vec![make_entry(
                    provider_id,
                    e.effect.buff_no,
                    e.effect.buff_instance_hash.as_deref(),
                    &r.name,
                    1.0,
                )],
            });
        }
    }

    // v49 typedDamage pool (泉威 / 浮梁一夜)
    if bundle.is_current_v49 {
        let ext: Vec<&TypedDamageItem> = typed_list
            .iter()
            .filter(|x| x.provider_id != input.source_actor_hash)
            .collect();
        let external_sum: f64 = ext.iter().map(|x| x.rate).sum();
        let self_typed: f64 = typed_list
            .iter()
            .filter(|x| x.provider_id == input.source_actor_hash)
            .map(|x| x.rate)
            .sum();
        for (ch, &n) in &observed_personal.typed_damage {
            if n + self_typed > 0.0 {
                pools.push(CalcPool {
                    id: format!("typed-damage-{ch}"),
                    baseline: Some(1.0 + n + self_typed),
                    external_sum: Some(0.0),
                    log_gain: 0.0,
                    credit_weight_override: None,
                    components: None,
                    entries: Vec::new(),
                });
            }
        }
        if external_sum > 0.0 {
            if let Some(removed) = compute_typed_removed_fraction(
                &observed_personal.typed_damage,
                self_typed,
                external_sum,
                school,
                composition,
                &mut issues,
            ) {
                pools.push(CalcPool {
                    id: "typed-damage".into(),
                    baseline: Some(external_sum * (1.0 / removed - 1.0)),
                    external_sum: Some(external_sum),
                    log_gain: -(-removed).ln_1p(),
                    credit_weight_override: None,
                    components: None,
                    entries: ext
                        .iter()
                        .map(|x| PoolEntry {
                            provider_id: x.provider_id.clone(),
                            beneficiary_id: input.source_actor_hash.clone(),
                            rule_id: x.rule_id.clone(),
                            effect_id: x.effect_id.clone(),
                            name: x.name.clone(),
                            weight: x.rate / external_sum,
                        })
                        .collect(),
                });
            }
        }
    }

    // Separate-damage pool
    let has_personal_separate = observed_personal
        .entries
        .iter()
        .any(|e| e.get("pool").and_then(|v| v.as_str()) == Some("separate"));
    if !separate_pool.is_empty() || has_personal_separate {
        let external: Vec<&PoolItem> = separate_pool
            .iter()
            .filter(|x| x.provider_id != input.source_actor_hash)
            .collect();
        let external_sum: f64 = external.iter().map(|x| x.reduction).sum();
        let self_sep: f64 = separate_pool
            .iter()
            .filter(|x| x.provider_id == input.source_actor_hash)
            .map(|x| x.reduction)
            .sum();
        let baseline = 1.0 + observed_personal.separate + self_sep;
        if baseline > 0.0 {
            pools.push(CalcPool {
                id: "separate-damage".into(),
                baseline: Some(baseline),
                external_sum: Some(external_sum),
                log_gain: (external_sum / baseline).ln_1p(),
                credit_weight_override: None,
                components: None,
                entries: if external_sum > 0.0 {
                    external
                        .iter()
                        .map(|x| {
                            make_entry(
                                &x.provider_id,
                                x.buff_no,
                                x.effect_id.as_deref(),
                                &x.name,
                                x.reduction / external_sum,
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                },
            });
        } else {
            issues.push("personal_separate_baseline_nonpositive".into());
        }
    }

    // Shared damage pool (SUM)
    let external_damage: Vec<&PoolItem> = damage_pool
        .iter()
        .filter(|x| x.provider_id != input.source_actor_hash)
        .collect();
    let external_rate: f64 = external_damage.iter().map(|x| x.reduction).sum();
    let self_rate: f64 = damage_pool
        .iter()
        .filter(|x| x.provider_id == input.source_actor_hash)
        .map(|x| x.reduction)
        .sum();
    if external_rate > 0.0 {
        let baseline = 1.0 + personal_damage_bonus + self_rate;
        pools.push(CalcPool {
            id: "damage".into(),
            baseline: Some(baseline),
            external_sum: Some(external_rate),
            log_gain: (external_rate / baseline).ln_1p(),
            credit_weight_override: None,
            components: None,
            entries: external_damage
                .iter()
                .map(|x| {
                    make_entry(
                        &x.provider_id,
                        x.buff_no,
                        x.effect_id.as_deref(),
                        &x.name,
                        x.reduction / external_rate,
                    )
                })
                .collect(),
        });
    }

    // Attack pool (channel-split personal denominator + post-allocation weight)
    let external_attack: Vec<&PoolItem> = attack_pool
        .iter()
        .filter(|x| x.provider_id != input.source_actor_hash)
        .collect();
    let attack_rate: f64 = external_attack.iter().map(|x| x.reduction).sum();
    if attack_rate > 0.0 {
        if let (Some(aw), Some(sc)) = (attack_weight, school) {
            let self_att: f64 = attack_pool
                .iter()
                .filter(|x| x.provider_id == input.source_actor_hash)
                .map(|x| x.reduction)
                .sum();
            let baseline = 1.0 + observed_personal.attack + self_att;
            let mut components = BTreeMap::new();
            let mut credit_weight = 0.0f64;
            for ch in ["physical", "attribute"] {
                let ext_sum: f64 = external_attack
                    .iter()
                    .filter(|x| {
                        x.attack_channels
                            .as_ref()
                            .is_some_and(|cs| cs.iter().any(|c| c == ch))
                    })
                    .map(|x| x.reduction)
                    .sum();
                let original_fraction = ext_sum / attack_rate;
                let share = if ch == "physical" {
                    aw.physical
                } else {
                    aw.attribute
                };
                let attr_channel = if ch == "physical" {
                    "physical"
                } else {
                    sc.channel.as_str()
                };
                let personal_bl = observed_personal
                    .attack_by_channel
                    .get(attr_channel)
                    .copied();
                if ext_sum > 0.0 && !personal_bl.is_some_and(|v| v.is_finite()) {
                    bail!("personal_attack_channel_unknown");
                }
                let pbl = personal_bl.unwrap_or(0.0);
                let self_bl: f64 = attack_pool
                    .iter()
                    .filter(|x| {
                        x.provider_id == input.source_actor_hash
                            && x.attack_channels
                                .as_ref()
                                .is_some_and(|cs| cs.iter().any(|c| c == ch))
                    })
                    .map(|x| x.reduction)
                    .sum();
                let channel_baseline = 1.0 + pbl + self_bl;
                let ch_log_gain = if ext_sum > 0.0 {
                    (ext_sum / channel_baseline).ln_1p()
                } else {
                    0.0
                };
                components.insert(
                    ch.to_string(),
                    AttackChannelComponent {
                        baseline: channel_baseline,
                        personal_baseline: pbl,
                        self_baseline: self_bl,
                        attribute_channel: attr_channel.to_string(),
                        external_sum: ext_sum,
                        original_fraction,
                        share,
                        log_gain: ch_log_gain,
                        other_log_gain: 0.0,
                        effective_multiplier: ch_log_gain.exp(),
                        unweighted_credited_damage: 0.0,
                        credited_damage: 0.0,
                    },
                );
                credit_weight += original_fraction * share;
            }
            pools.push(CalcPool {
                id: "attack".into(),
                baseline: Some(baseline),
                external_sum: Some(attack_rate),
                log_gain: (attack_rate / baseline).ln_1p(),
                credit_weight_override: Some(credit_weight),
                components: Some(components),
                entries: external_attack
                    .iter()
                    .map(|x| {
                        make_entry(
                            &x.provider_id,
                            x.buff_no,
                            x.effect_id.as_deref(),
                            &x.name,
                            x.reduction / attack_rate,
                        )
                    })
                    .collect(),
            });
        } else {
            issues.push("attack_school_composition_unknown".into());
        }
    }

    // Physical resistance pool
    {
        let external: Vec<&PoolItem> = resistance
            .iter()
            .filter(|x| x.provider_id != input.source_actor_hash)
            .collect();
        if !external.is_empty() {
            if composition.is_none() {
                issues.push("penetration_school_composition_unknown".into());
            } else if let Some(base_res) = input.target_attributes.base_resistance.filter(|v| v.is_finite()) {
                let all: f64 = resistance.iter().map(|x| x.reduction).sum();
                let ext: f64 = external.iter().map(|x| x.reduction).sum();
                let personal_phys_pen = observed_personal
                    .penetration
                    .get("physical")
                    .copied()
                    .unwrap_or(0.0);
                let signal = base_res
                    - all
                    - baseline_profile.profile.physical_penetration
                    - personal_phys_pen;
                let mult = physical_resistance_multiplier(signal)?
                    / physical_resistance_multiplier(signal + ext)?;
                pools.push(CalcPool {
                    id: "resistance".into(),
                    baseline: None,
                    external_sum: None,
                    log_gain: mult.ln(),
                    credit_weight_override: None,
                    components: None,
                    entries: external
                        .iter()
                        .map(|x| {
                            make_entry(
                                &x.provider_id,
                                x.buff_no,
                                x.effect_id.as_deref(),
                                &x.name,
                                x.reduction / ext,
                            )
                        })
                        .collect(),
                });
            } else {
                issues.push("missing_base_resistance".into());
            }
        }
    }

    // Physical defense pool
    {
        let external: Vec<&PoolItem> = defense
            .iter()
            .filter(|x| x.provider_id != input.source_actor_hash)
            .collect();
        if !external.is_empty() {
            let all: f64 = defense.iter().map(|x| x.reduction).sum();
            let ext: f64 = external.iter().map(|x| x.reduction).sum();
            match input.target_attributes.base_defense {
                Some(d) if d.is_finite() && d > 0.0 && all < 1.0 => {
                    let per_pt = bundle.policy.defense_damage_gain_per_point;
                    let with_eff = 1.0 + d * all * per_pt;
                    let without_ext = 1.0 + d * (all - ext) * per_pt;
                    let mult = with_eff / without_ext;
                    pools.push(CalcPool {
                        id: "defense".into(),
                        baseline: None,
                        external_sum: None,
                        log_gain: mult.ln(),
                        credit_weight_override: None,
                        components: None,
                        entries: external
                            .iter()
                            .map(|x| {
                                make_entry(
                                    &x.provider_id,
                                    x.buff_no,
                                    x.effect_id.as_deref(),
                                    &x.name,
                                    x.reduction / ext,
                                )
                            })
                            .collect(),
                    });
                }
                _ => {
                    issues.push("missing_or_invalid_base_defense".into());
                }
            }
        }
    }

    // Attribute resistance pool (惧刃 / 鸣金穿透 / 幻鸣·固满层)
    {
        let prop_ext: Vec<&PoolItem> = attribute_resistance
            .iter()
            .filter(|x| x.provider_id != input.source_actor_hash)
            .collect();
        if !prop_ext.is_empty() {
            if composition.is_none() {
                issues.push("penetration_school_composition_unknown".into());
            } else if school.is_none_or(|s| s.channel.is_empty()) {
                issues.push("juren_school_channel_unknown".into());
            } else {
                let ch = school.unwrap().channel.as_str();
                match input
                    .target_attributes
                    .attribute_resistance_with_effects
                    .get(ch)
                    .copied()
                    .filter(|v| v.is_finite())
                {
                    None => {
                        for x in &prop_ext {
                            issues.push(format!("missing_attribute_resistance:{}", x.buff_no));
                        }
                    }
                    Some(val) => {
                        let ext_sum: f64 = prop_ext.iter().map(|x| x.reduction).sum();
                        let synth_pen: f64 = attribute_resistance
                            .iter()
                            .filter(|x| x.synthetic_penetration)
                            .map(|x| x.reduction)
                            .sum();
                        let personal_ch_pen =
                            observed_personal.penetration.get(ch).copied().unwrap_or(0.0);
                        let signal = val
                            - baseline_profile.profile.attribute_penetration
                            - personal_ch_pen
                            - synth_pen;
                        let mult = physical_resistance_multiplier(signal)?
                            / physical_resistance_multiplier(signal + ext_sum)?;
                        pools.push(CalcPool {
                            id: "attribute-resistance".into(),
                            baseline: Some(val),
                            external_sum: Some(ext_sum),
                            log_gain: mult.ln(),
                            credit_weight_override: None,
                            components: None,
                            entries: prop_ext
                                .iter()
                                .map(|x| {
                                    make_entry(
                                        &x.provider_id,
                                        x.buff_no,
                                        x.effect_id.as_deref(),
                                        &x.name,
                                        x.reduction / ext_sum,
                                    )
                                })
                                .collect(),
                        });
                    }
                }
            }
        }
    }

    // 3. Log-weight allocation across pools
    let log_gain: f64 = pools.iter().map(|p| p.log_gain).sum();
    let unweighted_gain = input.amount * (-(-log_gain).exp_m1());

    let pool_weight = |p: &CalcPool| -> f64 {
        if p.id == "attack" {
            p.credit_weight_override.unwrap_or(1.0)
        } else if p.id == "resistance" {
            composition.map(|c| c.physical).unwrap_or(1.0)
        } else if p.id == "attribute-resistance" {
            composition.map(|c| c.attribute).unwrap_or(1.0)
        } else {
            1.0
        }
    };

    let mut pool_credits: Vec<f64> = Vec::with_capacity(pools.len());
    for p in &pools {
        let w = pool_weight(p);
        let base_c = if log_gain != 0.0 {
            unweighted_gain * p.log_gain / log_gain * w
        } else {
            0.0
        };
        pool_credits.push(base_c);
    }

    // Per-channel attack pool override
    for idx in 0..pools.len() {
        if pools[idx].id == "attack" {
            let other_log_gain: f64 = pools
                .iter()
                .enumerate()
                .filter(|&(j, _)| j != idx)
                .map(|(_, p)| p.log_gain)
                .sum();
            let mut channel_total = 0.0f64;
            if let Some(ref mut comps) = pools[idx].components {
                for c in comps.values_mut() {
                    let total_lg = other_log_gain + c.log_gain;
                    c.other_log_gain = other_log_gain;
                    c.effective_multiplier = c.log_gain.exp();
                    c.unweighted_credited_damage = if total_lg != 0.0 {
                        input.amount * (-(-total_lg).exp_m1()) * c.log_gain / total_lg
                    } else {
                        0.0
                    };
                    c.credited_damage = c.unweighted_credited_damage * c.share;
                    channel_total += c.credited_damage;
                }
            }
            pool_credits[idx] = channel_total;
        }
    }

    let gain: f64 = pool_credits.iter().sum();
    let mut credit = Vec::with_capacity(pools.iter().map(|p| p.entries.len()).sum());
    let mut pool_summaries: Vec<PoolAllocationSummary> = Vec::with_capacity(pools.len());

    for (idx, p) in pools.into_iter().enumerate() {
        let pc = pool_credits[idx];
        let w = pool_weight(&p);
        for e in p.entries {
            credit.push(CreditEntry {
                provider_id: e.provider_id,
                beneficiary_id: e.beneficiary_id,
                rule_id: e.rule_id,
                effect_id: e.effect_id,
                name: e.name,
                pool_id: p.id.clone(),
                weight: e.weight,
                credited_damage: pc * e.weight,
                stage: None,
                estimate_basis: None,
            });
        }
        pool_summaries.push(PoolAllocationSummary {
            id: p.id,
            baseline: p.baseline,
            external_sum: p.external_sum,
            effective_multiplier: p.log_gain.exp(),
            log_weight: if log_gain != 0.0 { p.log_gain / log_gain } else { 0.0 },
            credit_weight: w,
            unweighted_credited_damage: if log_gain != 0.0 {
                unweighted_gain * p.log_gain / log_gain
            } else {
                0.0
            },
            credited_damage: pc,
            components: p.components,
        });
    }

    let credited: f64 = credit.iter().map(|c| c.credited_damage).sum();
    let conservation_error = credited - gain;
    if !gain.is_finite()
        || gain < 0.0
        || gain > input.amount + 1e-9 * input.amount.max(1.0)
        || credit
            .iter()
            .any(|c| !c.credited_damage.is_finite() || c.credited_damage < 0.0)
        || conservation_error.abs() > 1e-9 * input.amount.max(1.0)
    {
        bail!("invalid_simple_allocation");
    }

    // Deduplicate issues preserving order
    if issues.len() > 1 {
        let mut seen_issues = HashSet::new();
        issues.retain(|s| seen_issues.insert(s.clone()));
    }

    Ok(HitCreditResult {
        status: "estimated".into(),
        gain,
        unweighted_gain,
        credit,
        issues,
        personal_baseline_known,
        personal_damage_bonus,
        observed_personal_entries_count: observed_personal.entries.len(),
        self_damage_bonus: self_rate,
        damage_without_external: input.amount - gain,
        conservation_error,
        pools: pool_summaries,
    })
}

pub fn format_hit_estimate_json(
    result: &HitCreditResult,
    source: &JsonValue,
    model: &str,
    policy_sha256: &str,
) -> JsonValue {
    json!({
        "status": result.status,
        "gain": result.gain,
        "credit": result.credit,
        "issues": result.issues,
        "source": source,
        "model": model,
        "policySha256": policy_sha256
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defense_override_distinguishes_missing_marker_unknown_profile_and_no_component() {
        let profiles: GameDataProfilesConfig = serde_json::from_value(json!({
            "schemaVersion":1, "legacyWithoutMarker":"old", "versionedRuleIds":["7", "8"],
            "profiles":{"new":{"id":"fixture","ruleOverrides":{"7":{"defensePerStack":2.5}}}}
        })).unwrap();
        let resolve = |id: &str, marker: Option<Option<&str>>| {
            resolve_defense_per_stack(&profiles, Some(1.5), id, marker)
        };
        assert_eq!(resolve("7", None), Some(Some(1.5)));
        assert_eq!(resolve("7", Some(None)), None);
        assert_eq!(resolve("7", Some(Some("unknown"))), None);
        assert_eq!(resolve("7", Some(Some("new"))), Some(Some(2.5)));
        assert_eq!(resolve("8", Some(Some("new"))), None);
        assert_eq!(resolve("9", Some(None)), Some(Some(1.5)));
        assert_eq!(resolve_defense_per_stack(&profiles, None, "9", Some(None)), Some(None));
    }
}

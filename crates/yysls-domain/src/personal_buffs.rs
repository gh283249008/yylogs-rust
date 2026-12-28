//! Personal buff baseline & calcpoint table evaluator matching
//! `modules/domain/personal-buff-baselines.cjs` and `modules/rdps-20261225/personal-buff-baselines.cjs`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use yysls_config::client_build::GameDataProfilesConfig;

use crate::kungfu::EncounterSchool;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActorAttributes {
    pub base_resistance: Option<f64>,
    pub base_defense: Option<f64>,
    pub attribute_resistance_with_effects: HashMap<String, f64>,
    pub current_hp: Option<f64>,
    pub max_hp: Option<f64>,
    pub hp_percent: Option<f64>,
    pub qi_percent: Option<f64>,
    pub self_shield_value: Option<f64>,
    pub total_shield_value: Option<f64>,
    pub combat_resources: HashMap<i64, f64>,
    pub final_effective_crit_probability: Option<f64>,
    pub final_effective_bash_probability: Option<f64>,
    pub flying: Option<bool>,
    pub controlled: Option<bool>,
    pub be_hit: Option<bool>,
    pub npc_template_no: Option<i64>,
    pub is_boss: Option<bool>,
    pub is_monster: Option<bool>,
    pub boss_identity_basis: Option<String>,
    pub attribute_salt_generation: Option<u64>,
    pub absent_personal_buffs: Vec<i64>,
    pub absent_own_personal_buffs: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveBuffEffect {
    pub buff_no: i64,
    pub level: Option<i64>,
    pub charge_level: Option<i64>,
    pub buff_instance_hash: Option<String>,
    pub source_actor_hash: Option<String>,
    pub target_actor_hash: String,
    pub resource_change_success: Option<bool>,
    pub ambiguous_stack_owner: bool,
    pub expires_ms: f64,
    pub raw_start_timestamp: Option<f64>,
    pub duration: Option<f64>,
    pub duration_seconds: Option<f64>,
    pub initial: bool,
    pub kind: String,
    pub transport_record_ordinal: Option<u64>,
    /// v49 stack chain fields (`幻鸣·固`)
    pub chain_providers: Option<Vec<String>>,
    pub stack_parts: Option<Vec<(String, f64)>>,
}

#[derive(Debug, Clone, Default)]
pub struct PersonalBaselineTotals {
    pub forced_crit_probability: f64,
    pub critical_physical_damage: f64,
    pub critical_bash_damage: f64,
    pub added_crit_probability: f64,
    pub direct_crit_probability: f64,
    pub direct_bash_probability: f64,
    pub damage: f64,
    pub attack: f64,
    pub attack_by_channel: BTreeMap<String, f64>,
    pub separate: f64,
    pub archer: f64,
    pub pre_damage_multiplier: f64,
    pub penetration: BTreeMap<String, f64>,
    pub typed_damage: BTreeMap<String, f64>,
    pub skill_formula: Option<BTreeMap<String, f64>>,
    pub entries: Vec<JsonValue>,
    pub issues: Vec<String>,
}

impl PersonalBaselineTotals {
    pub fn zero() -> Self {
        let mut ch_map = BTreeMap::new();
        for k in ["physical", "A", "B", "C", "D", "E"] {
            ch_map.insert(k.to_string(), 0.0);
        }
        Self {
            pre_damage_multiplier: 1.0,
            attack_by_channel: ch_map.clone(),
            penetration: ch_map.clone(),
            typed_damage: ch_map,
            ..Default::default()
        }
    }
}

pub struct PersonalBuffEngine {
    data: Arc<JsonValue>,
    context_ids: HashSet<i64>,
    absence_ids: HashSet<i64>,
    own_absence_ids: HashSet<i64>,
    versioned_rules: HashSet<i64>,
    versioned_calcpoints: HashSet<String>,
    combat_mode: String,
    archer_weakpoint_flags: Vec<i64>,
}

impl PersonalBuffEngine {
    pub fn from_raw(data: impl Into<Arc<JsonValue>>) -> Self {
        let data = data.into();
        // Some v49 states are read by the shared damage pools, not by
        // personal rule conditions. The legacy table has no explicit list.
        let mut context_ids: HashSet<i64> = data.get("contextIds")
            .and_then(JsonValue::as_array).into_iter().flatten()
            .filter_map(JsonValue::as_i64).collect();
        let mut absence_ids = HashSet::new();
        let mut own_absence_ids = HashSet::new();

        fn collect_ctx(
            c: &JsonValue,
            ctx: &mut HashSet<i64>,
            abs: &mut HashSet<i64>,
            own_abs: &mut HashSet<i64>,
        ) {
            for key in ["sourceBuffs", "targetBuffs"] {
                if let Some(arr) = c.get(key).and_then(|v| v.as_array()) {
                    for r in arr {
                        if let Some(id) = r.get("buffNo").and_then(|v| v.as_i64()) {
                            ctx.insert(id);
                        }
                    }
                }
            }
            if let Some(arr) = c.get("sourceOwnBuffsAbsent").and_then(|v| v.as_array()) {
                for id in arr.iter().filter_map(|v| v.as_i64()) {
                    ctx.insert(id);
                    own_abs.insert(id);
                }
            }
            if let Some(arr) = c.get("sourceBuffsAbsent").and_then(|v| v.as_array()) {
                for id in arr.iter().filter_map(|v| v.as_i64()) {
                    ctx.insert(id);
                    abs.insert(id);
                }
            }
            for key in ["all", "any"] {
                if let Some(arr) = c.get(key).and_then(|v| v.as_array()) {
                    for node in arr {
                        collect_ctx(node, ctx, abs, own_abs);
                    }
                }
            }
        }

        let mut rule_maps: Vec<&JsonValue> = Vec::new();
        if let Some(r) = data.get("rules") {
            rule_maps.push(r);
        }
        if let Some(sp) = data.get("schemaProfiles").and_then(|v| v.as_object()) {
            for prof in sp.values() {
                if let Some(ov) = prof.get("ruleOverrides") {
                    rule_maps.push(ov);
                }
            }
        }
        for rm in rule_maps {
            if let Some(obj) = rm.as_object() {
                for rule in obj.values() {
                    if let Some(comps) = rule.get("components").and_then(|v| v.as_array()) {
                        for part in comps {
                            if let Some(c) = part.get("condition") {
                                collect_ctx(c, &mut context_ids, &mut absence_ids, &mut own_absence_ids);
                            }
                        }
                    } else if let Some(c) = rule.get("condition") {
                        collect_ctx(c, &mut context_ids, &mut absence_ids, &mut own_absence_ids);
                    }
                }
            }
        }

        let versioned_rules: HashSet<i64> = data
            .get("versionedRuleIds")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
            .unwrap_or_default();

        let mut versioned_calcpoints = HashSet::new();
        if let Some(sp) = data.get("schemaProfiles").and_then(|v| v.as_object()) {
            for prof in sp.values() {
                if let Some(ov) = prof.get("calcpointOverrides").and_then(|v| v.as_object()) {
                    for k in ov.keys() {
                        versioned_calcpoints.insert(k.clone());
                    }
                }
            }
        }

        let combat_mode = data
            .get("combatMode")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let archer_weakpoint_flags: Vec<i64> = data
            .get("hitConditions")
            .and_then(|h| h.get("archerWeakpointFlags"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
            .unwrap_or_default();

        Self {
            data,
            context_ids,
            absence_ids,
            own_absence_ids,
            versioned_rules,
            versioned_calcpoints,
            combat_mode,
            archer_weakpoint_flags,
        }
    }

    pub fn has_personal_rule(&self, buff_no: i64) -> bool {
        self.data
            .get("rules")
            .and_then(|r| r.as_object())
            .is_some_and(|m| m.contains_key(&buff_no.to_string()))
    }

    pub fn has_source_bound_stacks(&self, buff_no: i64) -> bool {
        self.data
            .get("rules")
            .and_then(|r| r.get(buff_no.to_string()))
            .is_some_and(|rule| {
                rule.get("sourceBound").and_then(|v| v.as_bool()) == Some(true)
                    && rule.get("maxStacks").and_then(|v| v.as_i64()).unwrap_or(1) > 1
            })
    }

    pub fn has_context_rule(&self, buff_no: i64) -> bool {
        self.context_ids.contains(&buff_no)
    }

    pub fn has_own_absence_rule(&self, buff_no: i64) -> bool {
        self.own_absence_ids.contains(&buff_no)
    }

    pub fn has_absence_rule(&self, buff_no: i64) -> bool {
        self.absence_ids.contains(&buff_no)
    }

    fn schema_profile(&self, schema_preset: Option<u32>) -> Option<&JsonValue> {
        let p = schema_preset?;
        self.data
            .get("schemaProfiles")
            .and_then(|sp| sp.get(p.to_string()))
    }

    fn calcpoint_record(&self, raw_calcpoint_id: Option<i64>, schema_preset: Option<u32>) -> Option<&JsonValue> {
        let id = raw_calcpoint_id?;
        let id_str = id.to_string();
        if self.versioned_calcpoints.contains(&id_str) {
            let prof = self.schema_profile(schema_preset)?;
            if let Some(ov) = prof.get("calcpointOverrides").and_then(|o| o.get(&id_str)) {
                return if ov.is_null() { None } else { Some(ov) };
            }
            return self.data.get("calcpoints").and_then(|c| c.get(&id_str));
        }
        self.data.get("calcpoints").and_then(|c| c.get(&id_str))
    }

    pub fn normal_damage_eligible(
        &self,
        raw_calcpoint_id: Option<i64>,
        schema_preset: Option<u32>,
    ) -> Option<bool> {
        let rec = self.calcpoint_record(raw_calcpoint_id, schema_preset)?;
        let v = rec.get(0)?.as_i64()?;
        Some(v == 1)
    }

    pub fn calcpoint_type(
        &self,
        raw_calcpoint_id: Option<i64>,
        schema_preset: Option<u32>,
    ) -> Option<i64> {
        let rec = self.calcpoint_record(raw_calcpoint_id, schema_preset)?;
        rec.get(2)?.as_i64()
    }

    pub fn calcpoint_class(
        &self,
        raw_calcpoint_id: Option<i64>,
        schema_preset: Option<u32>,
        game_data_profiles: &GameDataProfilesConfig,
        game_data_manifest_sha: Option<Option<&str>>,
    ) -> Option<i64> {
        let original = self
            .calcpoint_record(raw_calcpoint_id, schema_preset)
            .and_then(|r| r.get(1))
            .and_then(|v| v.as_i64());
        let id = raw_calcpoint_id?;
        let Some(row) = game_data_profiles.calcpoint_classes.get(&id.to_string()) else {
            return original;
        };
        let Some(manifest_opt) = game_data_manifest_sha else {
            return original;
        };
        if schema_preset != Some(row.preset) {
            return None;
        }
        let hash = manifest_opt?;
        row.by_manifest.get(hash).copied()
    }

    pub fn calcpoint_has_tag(
        &self,
        raw_calcpoint_id: Option<i64>,
        tag: i64,
        schema_preset: Option<u32>,
    ) -> Option<bool> {
        let rec = self.calcpoint_record(raw_calcpoint_id, schema_preset)?;
        let tags = rec.get(3)?.as_array()?;
        Some(tags.iter().any(|t| t.as_i64() == Some(tag)))
    }

    #[allow(clippy::too_many_arguments)]
    fn matches_condition(
        &self,
        c: &JsonValue,
        raw_calcpoint_id: Option<i64>,
        raw_skill_id: Option<i64>,
        effects: &[Arc<ActiveBuffEffect>],
        source_actor_hash: &str,
        target_actor_hash: Option<&str>,
        target_attrs: &ActorAttributes,
        source_attrs: &ActorAttributes,
        target_weak: Option<bool>,
        current_kungfu: Option<i64>,
        encounter_school: Option<&EncounterSchool>,
        source_absent_buffs: &[i64],
        game_data_profiles: &GameDataProfilesConfig,
        game_data_manifest_sha: Option<Option<&str>>,
        schema_preset: Option<u32>,
        hit_result: Option<&str>,
        damage_flags: Option<i64>,
    ) -> Option<bool> {
        let profile = self.schema_profile(schema_preset);
        let cp = self.calcpoint_record(raw_calcpoint_id, schema_preset);
        let skill_class: Option<i64> = raw_skill_id.and_then(|sid| {
            let sid_str = sid.to_string();
            if self.data.get("schemaProfiles").is_some() {
                let p = profile?;
                if p.get("skillClassesBasis").and_then(|v| v.as_str()) == Some("legacy-table") {
                    self.data
                        .get("skillClasses")
                        .and_then(|m| m.get(&sid_str))
                        .and_then(|v| v.as_i64())
                } else {
                    p.get("skillClasses")
                        .and_then(|m| m.get(&sid_str))
                        .and_then(|v| v.as_i64())
                }
            } else {
                self.data
                    .get("skillClasses")
                    .and_then(|m| m.get(&sid_str))
                    .and_then(|v| v.as_i64())
            }
        });

        // Each check returns Option<bool>: Some(true), Some(false), or None (unknown)
        let mut results: Vec<Option<bool>> = Vec::new();

        macro_rules! check_if_present {
            ($key:literal, $expr:expr) => {
                if let Some(req) = c.get($key) {
                    if !req.is_null() {
                        let r: Option<bool> = $expr(req);
                        if r == Some(false) {
                            return Some(false);
                        }
                        results.push(r);
                    }
                }
            };
        }

        check_if_present!("archerWeakpoint", |_req: &JsonValue| {
            damage_flags.map(|v| {
                v >= 0
                    && !self.archer_weakpoint_flags.is_empty()
                    && self
                        .archer_weakpoint_flags
                        .iter()
                        .all(|&mask| (v & mask) == mask)
            })
        });
        check_if_present!("sourceShield", |_| {
            source_attrs
                .total_shield_value
                .map(|v| v.is_finite() && v > 0.0)
        });
        check_if_present!("targetShield", |_| {
            target_attrs
                .total_shield_value
                .map(|v| v.is_finite() && v > 0.0)
        });
        check_if_present!("targetFlying", |_| target_attrs.flying);
        check_if_present!("targetControlled", |_| target_attrs.controlled);
        check_if_present!("targetBeHit", |_| target_attrs.be_hit);
        check_if_present!("sourceResourceMin", |req: &JsonValue| {
            let code = req.get("code")?.as_i64()?;
            let min_val = req.get("value")?.as_f64()?;
            source_attrs
                .combat_resources
                .get(&code)
                .map(|&v| v.is_finite() && v >= min_val)
        });
        check_if_present!("targetPlayer", |_| {
            if self.combat_mode == "pve-only" {
                Some(false)
            } else {
                None
            }
        });
        check_if_present!("targetNonBossMonster", |_| {
            if target_attrs.is_boss == Some(true) {
                Some(false)
            } else if target_attrs.is_monster == Some(true) && target_attrs.is_boss == Some(false) {
                Some(true)
            } else {
                None
            }
        });
        check_if_present!("sourceCritThreshold", |req: &JsonValue| {
            let thr = req.as_f64()?;
            source_attrs.final_effective_crit_probability.map(|v| {
                v.is_finite()
                    && (0.0..=1.0).contains(&v)
                    && if thr > 0.0 {
                        v * 100.0 < thr
                    } else {
                        v * 100.0 >= -thr
                    }
            })
        });
        check_if_present!("unresolvedPredicate", |_| None);
        check_if_present!("hitResult", |req: &JsonValue| {
            let want = req.as_str()?;
            hit_result.map(|h| h == want)
        });
        check_if_present!("sourceSelfShield", |_| {
            source_attrs
                .self_shield_value
                .map(|v| v.is_finite() && v > 0.0)
        });
        check_if_present!("sourceHpPercent", |req: &JsonValue| {
            let max_inc = req.get("maxInclusive")?.as_f64()?;
            let min_exc = req.get("minExclusive").and_then(|v| v.as_f64());
            source_attrs.hp_percent.map(|v| {
                v.is_finite()
                    && (0.0..=100.0).contains(&v)
                    && v <= max_inc
                    && min_exc.is_none_or(|m| v > m)
            })
        });
        check_if_present!("targetQiPercent", |req: &JsonValue| {
            let thr = req.as_f64()?;
            let val = if target_weak == Some(true) {
                Some(0.0)
            } else {
                target_attrs.qi_percent
            };
            val.map(|v| {
                v.is_finite()
                    && (0.0..=100.0).contains(&v)
                    && if thr > 0.0 { v < thr } else { v > -thr }
            })
        });
        check_if_present!("damageType", |req: &JsonValue| {
            let want = req.as_i64()?;
            cp.and_then(|r| r.get(0)).and_then(|v| v.as_i64()).map(|v| v == want)
        });
        check_if_present!("calcpointClassAny", |req: &JsonValue| {
            let arr = req.as_array()?;
            let cls = self.calcpoint_class(
                raw_calcpoint_id,
                schema_preset,
                game_data_profiles,
                game_data_manifest_sha,
            )?;
            Some(arr.iter().any(|x| x.as_i64() == Some(cls)))
        });
        check_if_present!("calcpointType", |req: &JsonValue| {
            let want = req.as_i64()?;
            cp.and_then(|r| r.get(2)).and_then(|v| v.as_i64()).map(|v| v == want)
        });
        check_if_present!("calcpointTagsAny", |req: &JsonValue| {
            let want = req.as_array()?;
            let tags = cp.and_then(|r| r.get(3)).and_then(|v| v.as_array())?;
            Some(
                tags.iter()
                    .any(|t| want.iter().any(|w| w.as_i64() == t.as_i64())),
            )
        });
        check_if_present!("calcpointTagsNone", |req: &JsonValue| {
            let banned = req.as_array()?;
            let tags = cp.and_then(|r| r.get(3)).and_then(|v| v.as_array())?;
            Some(
                !tags
                    .iter()
                    .any(|t| banned.iter().any(|w| w.as_i64() == t.as_i64())),
            )
        });
        check_if_present!("pveTarget", |_| {
            if self.combat_mode == "pve-only" {
                Some(true)
            } else {
                None
            }
        });
        check_if_present!("targetBoss", |_| target_attrs.is_boss);
        check_if_present!("targetWeak", |req: &JsonValue| {
            let want = req.as_bool()?;
            target_weak.map(|v| v == want)
        });
        check_if_present!("sourceKungfuAny", |req: &JsonValue| {
            let arr = req.as_array()?;
            current_kungfu.map(|v| arr.iter().any(|x| x.as_i64() == Some(v)))
        });
        check_if_present!("sourceSchoolAny", |req: &JsonValue| {
            let arr = req.as_array()?;
            if current_kungfu.is_some() {
                None
            } else {
                encounter_school.map(|s| arr.iter().any(|x| x.as_i64() == Some(s.liupai_id)))
            }
        });
        check_if_present!("targetHpPercent", |req: &JsonValue| {
            let max_inc = req.get("maxInclusive")?.as_f64()?;
            let min_exc = req.get("minExclusive").and_then(|v| v.as_f64());
            target_attrs.hp_percent.map(|v| {
                v.is_finite()
                    && (0.0..=100.0).contains(&v)
                    && v <= max_inc
                    && min_exc.is_none_or(|m| v > m)
            })
        });
        check_if_present!("calcpointIds", |req: &JsonValue| {
            let arr = req.as_array()?;
            raw_calcpoint_id.map(|v| arr.iter().any(|x| x.as_i64() == Some(v)))
        });
        check_if_present!("skillIds", |req: &JsonValue| {
            let arr = req.as_array()?;
            raw_skill_id.map(|v| arr.iter().any(|x| x.as_i64() == Some(v)))
        });
        check_if_present!("skillClasses", |req: &JsonValue| {
            let arr = req.as_array()?;
            skill_class.map(|v| arr.iter().any(|x| x.as_i64() == Some(v)))
        });
        check_if_present!("targetNpcTemplateAny", |req: &JsonValue| {
            let arr = req.as_array()?;
            target_attrs
                .npc_template_no
                .map(|v| arr.iter().any(|x| x.as_i64() == Some(v)))
        });
        check_if_present!("targetObservedNpc", |_| {
            if target_attrs.npc_template_no.is_some_and(|n| n > 0) {
                Some(true)
            } else {
                None
            }
        });

        // Absence and presence buff checks
        if let Some(arr) = c.get("sourceOwnBuffsAbsent").and_then(|v| v.as_array()) {
            for bno in arr.iter().filter_map(|v| v.as_i64()) {
                let mut unknown = false;
                for e in effects.iter().filter(|e| {
                    e.target_actor_hash == source_actor_hash && e.buff_no == bno
                }) {
                    if e.source_actor_hash.as_deref() == Some(source_actor_hash) {
                        return Some(false);
                    }
                    unknown |= e.source_actor_hash.is_none();
                }
                let res = if unknown {
                    None
                } else if source_attrs.absent_own_personal_buffs.contains(&bno) {
                    Some(true)
                } else {
                    None
                };
                results.push(res);
            }
        }
        if let Some(arr) = c.get("sourceBuffsAbsent").and_then(|v| v.as_array()) {
            for bno in arr.iter().filter_map(|v| v.as_i64()) {
                let active = effects
                    .iter()
                    .any(|e| e.target_actor_hash == source_actor_hash && e.buff_no == bno);
                let res = if active {
                    Some(false)
                } else if source_absent_buffs.contains(&bno) {
                    Some(true)
                } else {
                    None
                };
                if res == Some(false) {
                    return Some(false);
                }
                results.push(res);
            }
        }

        for (key, holder_opt) in [
            ("sourceBuffs", Some(source_actor_hash)),
            ("targetBuffs", target_actor_hash),
        ] {
            if let Some(arr) = c.get(key).and_then(|v| v.as_array()) {
                for req in arr {
                    let bno = req.get("buffNo").and_then(|v| v.as_i64()).unwrap_or(-1);
                    let src_bound = req
                        .get("sourceBound")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let min_stacks = req.get("minStacks").and_then(|v| v.as_i64());
                    let matched = holder_opt.is_some_and(|holder| {
                        effects.iter().any(|e| {
                            e.target_actor_hash == holder
                                && e.buff_no == bno
                                && (!src_bound
                                    || e.source_actor_hash.as_deref() == Some(source_actor_hash))
                                && min_stacks.is_none_or(|ms| {
                                    e.charge_level.is_some_and(|cl| cl >= ms)
                                })
                        })
                    });
                    results.push(if matched { Some(true) } else { None });
                }
            }
        }

        if let Some(all_arr) = c.get("all").and_then(|v| v.as_array()) {
            for node in all_arr {
                let r = self.matches_condition(
                    node,
                    raw_calcpoint_id,
                    raw_skill_id,
                    effects,
                    source_actor_hash,
                    target_actor_hash,
                    target_attrs,
                    source_attrs,
                    target_weak,
                    current_kungfu,
                    encounter_school,
                    source_absent_buffs,
                    game_data_profiles,
                    game_data_manifest_sha,
                    schema_preset,
                    hit_result,
                    damage_flags,
                );
                if r == Some(false) {
                    return Some(false);
                }
                results.push(r);
            }
        }

        if let Some(any_arr) = c.get("any").and_then(|v| v.as_array()) {
            let mut saw_true = false;
            let mut saw_null = false;
            for node in any_arr {
                match self.matches_condition(
                    node,
                    raw_calcpoint_id,
                    raw_skill_id,
                    effects,
                    source_actor_hash,
                    target_actor_hash,
                    target_attrs,
                    source_attrs,
                    target_weak,
                    current_kungfu,
                    encounter_school,
                    source_absent_buffs,
                    game_data_profiles,
                    game_data_manifest_sha,
                    schema_preset,
                    hit_result,
                    damage_flags,
                ) {
                    Some(true) => saw_true = true,
                    None => saw_null = true,
                    Some(false) => {}
                }
            }
            let r = if saw_true {
                Some(true)
            } else if saw_null {
                None
            } else {
                Some(false)
            };
            if r == Some(false) {
                return Some(false);
            }
            results.push(r);
        }

        if results.contains(&Some(false)) {
            Some(false)
        } else if results.contains(&None) {
            None
        } else {
            Some(true)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observed_personal_baseline(
        &self,
        effects: &[Arc<ActiveBuffEffect>],
        excluded_baseline_buff_nos: &HashSet<i64>,
        source_actor_hash: &str,
        target_actor_hash: Option<&str>,
        target_attrs: &ActorAttributes,
        source_attrs: &ActorAttributes,
        target_weak: Option<bool>,
        current_kungfu: Option<i64>,
        encounter_school: Option<&EncounterSchool>,
        source_absent_buffs: &[i64],
        game_data_profiles: &GameDataProfilesConfig,
        game_data_manifest_sha: Option<Option<&str>>,
        schema_preset: Option<u32>,
        raw_calcpoint_id: Option<i64>,
        raw_skill_id: Option<i64>,
        damage_flags: Option<i64>,
    ) -> PersonalBaselineTotals {
        let hit_result = damage_flags
            .filter(|&f| f >= 0)
            .and_then(|f| match f / 16_777_216 {
                0 => Some("normal"),
                1 => Some("abrasion"),
                2 => Some("bash"),
                4 => Some("crit"),
                8 => Some("critHeal"),
                16 => Some("evade"),
                _ => None,
            });

        let mut totals = PersonalBaselineTotals::zero();
        let mut seen: HashSet<String> = HashSet::new();
        let mut groups: BTreeMap<String, (f64, JsonValue)> = BTreeMap::new();
        let profile = self.schema_profile(schema_preset);
        let rules_obj = self.data.get("rules").and_then(|v| v.as_object());
        let empty_condition = json!({});

        for e in effects {
            let bno_str = e.buff_no.to_string();
            let Some(base_rule) = rules_obj.and_then(|m| m.get(&bno_str)) else {
                continue;
            };
            if excluded_baseline_buff_nos.contains(&e.buff_no) {
                continue;
            }
            if self.versioned_rules.contains(&e.buff_no) && profile.is_none() {
                totals
                    .issues
                    .push(format!("personal_buff_schema_unknown:{}", e.buff_no));
                continue;
            }
            let rule = profile
                .and_then(|p| p.get("ruleOverrides"))
                .and_then(|ov| ov.get(&bno_str))
                .unwrap_or(base_rule);

            let holder = if rule.get("holder").and_then(|v| v.as_str()) == Some("target") {
                target_actor_hash
            } else {
                Some(source_actor_hash)
            };
            if holder != Some(e.target_actor_hash.as_str()) {
                continue;
            }
            let source_bound = rule
                .get("sourceBound")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if source_bound && e.source_actor_hash.as_deref() != Some(source_actor_hash) {
                if e.source_actor_hash.is_none() {
                    totals
                        .issues
                        .push(format!("personal_buff_source_unknown:{}", e.buff_no));
                }
                continue;
            }
            if e.ambiguous_stack_owner {
                totals
                    .issues
                    .push(format!("personal_buff_stack_owner_unknown:{}", e.buff_no));
                continue;
            }
            let key = format!(
                "{}:{}:{}",
                e.buff_no,
                e.target_actor_hash,
                e.buff_instance_hash.as_deref().unwrap_or("")
            );
            if !seen.insert(key) {
                continue;
            }
            let levels_ok = rule
                .get("levels")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| {
                    e.level
                        .is_some_and(|lvl| arr.iter().any(|x| x.as_i64() == Some(lvl)))
                });
            if !levels_ok {
                totals
                    .issues
                    .push(format!("personal_buff_level_unknown:{}", e.buff_no));
                continue;
            }
            let max_stacks = rule
                .get("maxStacks")
                .and_then(|v| v.as_i64())
                .unwrap_or(1);
            let stacks = if max_stacks == 1 {
                Some(1)
            } else {
                e.charge_level
            };
            let Some(stacks) = stacks.filter(|&s| s >= 1 && s <= max_stacks) else {
                totals
                    .issues
                    .push(format!("personal_buff_stacks_unknown:{}", e.buff_no));
                continue;
            };

            let parts = rule.get("components").and_then(|v| v.as_array())
                .map(Vec::as_slice)
                .unwrap_or_else(|| std::slice::from_ref(rule));
            let has_components = rule.get("components").is_some();

            for (idx, part) in parts.iter().enumerate() {
                let cond = part.get("condition").unwrap_or(&empty_condition);
                let eligible = self.matches_condition(
                    cond,
                    raw_calcpoint_id,
                    raw_skill_id,
                    effects,
                    source_actor_hash,
                    target_actor_hash,
                    target_attrs,
                    source_attrs,
                    target_weak,
                    current_kungfu,
                    encounter_school,
                    source_absent_buffs,
                    game_data_profiles,
                    game_data_manifest_sha,
                    schema_preset,
                    hit_result,
                    damage_flags,
                );
                if eligible == Some(false) {
                    continue;
                }
                if eligible.is_none() {
                    totals
                        .issues
                        .push(format!("personal_buff_hit_condition_unknown:{}", e.buff_no));
                    continue;
                }
                if rule
                    .get("partialBaseline")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    totals
                        .issues
                        .push(format!("personal_buff_partial_baseline:{}", e.buff_no));
                }
                let base_rate = part.get("rate").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let scale_by_stacks = part
                    .get("scaleByStacks")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let mut rate = base_rate * if scale_by_stacks { stacks as f64 } else { 1.0 };
                if part.get("dynamicMagnitude").and_then(|v| v.as_str())
                    == Some("effective-bash-capped")
                {
                    match source_attrs.final_effective_bash_probability {
                        Some(prob) if prob.is_finite() && (0.0..=1.0).contains(&prob) => {
                            let sign = if rate > 0.0 {
                                1.0
                            } else if rate < 0.0 {
                                -1.0
                            } else {
                                0.0
                            };
                            rate = sign * rate.abs().min(prob);
                        }
                        _ => {
                            totals.issues.push(format!(
                                "personal_buff_dynamic_attribute_unknown:{}",
                                e.buff_no
                            ));
                            continue;
                        }
                    }
                }
                let pool = part.get("pool").and_then(|v| v.as_str()).unwrap_or("");
                let channel = part.get("channel").and_then(|v| v.as_str()).unwrap_or("");
                let mut entry = json!({
                    "buffNo": e.buff_no,
                    "name": rule.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                    "pool": pool,
                    "rate": rate,
                    "stacks": stacks,
                    "level": e.level,
                    "sourceActorHash": e.source_actor_hash,
                });
                if matches!(pool, "penetration" | "typedDamage" | "critical" | "skillFormula") {
                    entry["channel"] = json!(channel);
                }
                if pool == "attack" {
                    if let Some(ac) = part.get("attackChannels") {
                        entry["attackChannels"] = ac.clone();
                    }
                }
                if has_components {
                    entry["component"] = json!(idx);
                }

                if let Some(mf) = rule.get("mutexFamily").and_then(|v| v.as_str()) {
                    let gkey = format!("{mf}:{pool}:{channel}");
                    let replace = groups
                        .get(&gkey)
                        .is_none_or(|(old_rate, _)| rate > *old_rate);
                    if replace {
                        groups.insert(gkey, (rate, entry));
                    }
                } else {
                    totals.entries.push(entry);
                }
            }
        }

        for (_, entry) in groups.into_values() {
            totals.entries.push(entry);
        }

        for entry in &totals.entries {
            let pool = entry.get("pool").and_then(|v| v.as_str()).unwrap_or("");
            let rate = entry.get("rate").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let channel = entry.get("channel").and_then(|v| v.as_str()).unwrap_or("");
            match pool {
                "preDamage" => totals.pre_damage_multiplier *= 1.0 + rate,
                "skillFormula" => {
                    let map = totals.skill_formula.get_or_insert_with(|| {
                        let mut m = BTreeMap::new();
                        m.insert("physicalPower".into(), 0.0);
                        m.insert("attributePower".into(), 0.0);
                        m.insert("numericalRatio".into(), 0.0);
                        m
                    });
                    *map.entry(channel.to_string()).or_insert(0.0) += rate;
                }
                "penetration" => {
                    *totals.penetration.entry(channel.to_string()).or_insert(0.0) += rate;
                }
                "typedDamage" => {
                    *totals.typed_damage.entry(channel.to_string()).or_insert(0.0) += rate;
                }
                "critical" => match channel {
                    "forcedCritProbability" => {
                        totals.forced_crit_probability = totals.forced_crit_probability.max(rate)
                    }
                    "physicalDamage" => totals.critical_physical_damage += rate,
                    "bashDamage" => totals.critical_bash_damage += rate,
                    "addedCritProbability" => totals.added_crit_probability += rate,
                    "directCritProbability" => totals.direct_crit_probability += rate,
                    "directBashProbability" => totals.direct_bash_probability += rate,
                    _ => {}
                },
                "damage" => totals.damage += rate,
                "attack" => {
                    totals.attack += rate;
                    if let Some(arr) = entry.get("attackChannels").and_then(|v| v.as_array()) {
                        for ch in arr.iter().filter_map(|v| v.as_str()) {
                            *totals
                                .attack_by_channel
                                .entry(ch.to_string())
                                .or_insert(0.0) += rate;
                        }
                    }
                }
                "separate" => totals.separate += rate,
                "archer" => totals.archer += rate,
                _ => {}
            }
        }

        totals
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_and_conditional_contexts_are_combined_and_scoped_to_the_loaded_table() {
        let engine = PersonalBuffEngine::from_raw(serde_json::json!({
            "contextIds": [11, 13, 11],
            "rules": {"1":{"condition":{"any":[
                {"sourceOwnBuffsAbsent":[14]}, {"targetBuffs":[{"buffNo":17}]}
            ]}}},
            "schemaProfiles": {"8":{"ruleOverrides":{
                "2":{"components":[{"condition":{"sourceBuffsAbsent":[19]}}]}
            }}}
        }));
        for id in [11, 13, 14, 17, 19] {
            assert!(engine.has_context_rule(id));
        }
        assert!(!engine.has_personal_rule(13));
        assert!(engine.has_own_absence_rule(14));
        assert!(engine.has_absence_rule(19));
        assert!(!PersonalBuffEngine::from_raw(serde_json::json!({})).has_context_rule(11));
    }
}

#[test]
fn personal_rule_sources_are_shared_across_replays() {
    let raw = Arc::new(serde_json::json!({"contextIds": [11]}));
    let a = PersonalBuffEngine::from_raw(raw.clone());
    let b = PersonalBuffEngine::from_raw(raw.clone());
    assert!(Arc::ptr_eq(&a.data, &b.data));
    assert!(a.has_context_rule(11) && b.has_context_rule(11));
}

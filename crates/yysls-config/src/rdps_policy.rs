use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::path::Path;

use crate::client_build::GameDataProfilesConfig;
use crate::crypto::sha256_hex;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineProfile {
    pub label: String,
    pub revision: u32,
    pub authorized_on: String,
    pub source: String,
    pub physical_penetration: f64,
    pub attribute_penetration: f64,
    pub semantics: String,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttributionBaselinesFile {
    pub schema_version: u32,
    pub active_profile_id: String,
    pub profiles: HashMap<String, BaselineProfile>,
}

#[derive(Debug, Clone)]
pub struct ActiveBaselineProfile {
    pub id: String,
    pub profile: BaselineProfile,
    pub config_sha256: String,
}

impl ActiveBaselineProfile {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        let config_sha256 = sha256_hex(&bytes);
        let cfg: AttributionBaselinesFile = serde_json::from_slice(&bytes)?;
        if cfg.schema_version != 1 {
            bail!("invalid_baseline_config");
        }
        let profile = cfg
            .profiles
            .get(&cfg.active_profile_id)
            .ok_or_else(|| anyhow!("missing active baseline profile {}", cfg.active_profile_id))?
            .clone();
        if profile.mode != "version-baseline-estimate"
            || profile.semantics != "effective-penetration-baseline"
            || profile.revision < 1
            || !profile.physical_penetration.is_finite()
            || profile.physical_penetration < 0.0
            || !profile.attribute_penetration.is_finite()
            || profile.attribute_penetration < 0.0
        {
            bail!("invalid_baseline_profile");
        }
        Ok(Self {
            id: cfg.active_profile_id,
            profile,
            config_sha256,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpsRouteConfig {
    pub schema_version: u32,
    pub policy_id: String,
    pub manifest_sha256: String,
    pub policy_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigFileRef {
    pub file: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttributePenetrationRule {
    pub channel: String,
    pub points: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpsBuffRule {
    pub name: String,
    pub holder: String,
    pub family: String,
    #[serde(default)]
    pub pool: Option<String>,
    #[serde(default)]
    pub rate: Option<f64>,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default)]
    pub levels: Option<Vec<i64>>,
    #[serde(default)]
    pub max_stacks: Option<i64>,
    #[serde(default)]
    pub provider_only: Option<bool>,
    #[serde(default)]
    pub requires_weak: Option<bool>,
    #[serde(default)]
    pub requires_normal_damage: Option<bool>,
    #[serde(default)]
    pub requires_resource_success: Option<bool>,
    #[serde(default)]
    pub resource_change_resource: Option<i64>,
    #[serde(default)]
    pub replaces_personal_baseline: Option<bool>,
    #[serde(default)]
    pub credit_provider_id: Option<String>,
    #[serde(default)]
    pub attack_channels: Option<Vec<String>>,
    #[serde(default)]
    pub resistance_per_stack: Option<f64>,
    #[serde(default)]
    pub full_stack_resistance: Option<f64>,
    #[serde(default)]
    pub full_stack_attribute_resistance: Option<f64>,
    #[serde(default)]
    pub attribute_resistance_reduction: Option<f64>,
    #[serde(default)]
    pub attribute_penetration: Option<AttributePenetrationRule>,
    #[serde(default)]
    pub defense_per_stack: Option<f64>,
    #[serde(default)]
    pub conditional_rate: Option<f64>,
    #[serde(default)]
    pub kungfu: Option<Vec<i64>>,
    #[serde(default)]
    pub conditional_school_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub dot_rate_per_stack: Option<f64>,
    #[serde(default)]
    pub dot_conditional_rate_per_stack: Option<f64>,
    #[serde(default)]
    pub special_calcpoint_id: Option<i64>,
    #[serde(default)]
    pub special_rate_per_stack: Option<f64>,
    #[serde(default)]
    pub stack_chain: Option<String>,
    #[serde(default)]
    pub absent_target_buff: Option<i64>,
    #[serde(default)]
    pub absent_rate: Option<f64>,
    #[serde(default)]
    pub tags: Option<Vec<i64>>,
    #[serde(default)]
    pub tag_rate: Option<f64>,
    #[serde(default)]
    pub attacker_buff: Option<i64>,
    #[serde(default)]
    pub personal_rate: Option<f64>,
    #[serde(default)]
    pub personal_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixedEncounterSchoolPolicy {
    pub enabled: bool,
    #[serde(default)]
    pub unknown_hp_damage_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MechanicProviderSpec {
    pub name: String,
    pub rule_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedStartSpec {
    pub buff_no: i64,
    pub cause: String,
    pub order: String,
    #[serde(default)]
    pub removal_stacks: Option<i64>,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub require_parent_removal: Option<bool>,
    pub include_apply: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedPrestartPolicy {
    pub enabled: bool,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default = "default_max_origins_per_window")]
    pub max_origins_per_window: usize,
}
fn default_max_origins_per_window() -> usize {
    10000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedModelRule {
    pub name: String,
    pub skill_id: String,
    pub ratio: f64,
    #[serde(default)]
    pub normal_damage_only: Option<bool>,
    #[serde(default)]
    pub calcpoint_tag: Option<i64>,
    #[serde(default)]
    pub excluded_calcpoint_tag: Option<i64>,
    #[serde(default)]
    pub calcpoint_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub required_source_buffs: Option<Vec<i64>>,
    #[serde(default)]
    pub include_remove: Option<bool>,
    #[serde(default)]
    pub reject_boundary_hits: Option<bool>,
    #[serde(default)]
    pub starts: Option<Vec<RecordedStartSpec>>,
    #[serde(default)]
    pub prestart: Option<RecordedPrestartPolicy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedSeriesModelRule {
    pub name: String,
    pub skill_id: String,
    pub ratio: f64,
    pub ticks: usize,
    pub tick_interval_ms: i64,
    pub marker_buff_no: i64,
    pub marker_duration_seconds: f64,
    pub calcpoint_class: i64,
    pub excluded_calcpoint_tag: i64,
    pub max_record_distance: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedPartitionPolicy {
    pub enabled: bool,
    #[serde(default = "default_max_context")]
    pub max_excluded_hits: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedWholeSourcePolicy {
    pub enabled: bool,
    #[serde(default)]
    pub skill_ids: Vec<String>,
    #[serde(default = "default_max_context")]
    pub max_origins: usize,
    #[serde(default)]
    pub retain_observed_excluded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedPendingMembershipPolicy {
    pub enabled: bool,
    #[serde(default = "default_max_context")]
    pub max_hits: usize,
    #[serde(default = "default_max_origins_per_window")]
    pub max_pending_hits: usize,
}

fn default_max_context() -> usize {
    100000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedDamagePolicy {
    pub id: String,
    pub enabled: bool,
    #[serde(default)]
    pub allow_missing_independent_detail: bool,
    pub name: String,
    pub buff_no: i64,
    pub prerequisite_buff_no: i64,
    pub rate: f64,
    pub max_gap_delay_ms: i64,
    pub max_windows: usize,
    #[serde(default = "default_max_context")]
    pub max_context_events: usize,
    #[serde(default)]
    pub models: HashMap<String, RecordedModelRule>,
    #[serde(default)]
    pub series_models: HashMap<String, RecordedSeriesModelRule>,
    #[serde(default)]
    pub partition: Option<RecordedPartitionPolicy>,
    #[serde(default)]
    pub whole_source: Option<RecordedWholeSourcePolicy>,
    #[serde(default)]
    pub pending_membership: Option<RecordedPendingMembershipPolicy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HuanmingDecision {
    pub regular: i64,
    pub upgraded: i64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalDecisions {
    pub huanming: HuanmingDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttributionDecisions {
    pub external: ExternalDecisions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpsSimplePolicy {
    pub id: String,
    pub enabled: bool,
    pub label: String,
    pub resource: String,
    pub defense_model: String,
    pub defense_damage_gain_per_point: f64,
    pub allocation_policy: String,
    #[serde(default)]
    pub compatible_without_rules: HashMap<String, Vec<String>>,
    pub rules: HashMap<String, RdpsBuffRule>,
    #[serde(default)]
    pub fixed_encounter_school: Option<FixedEncounterSchoolPolicy>,
    #[serde(default)]
    pub mechanic_providers: BTreeMap<String, MechanicProviderSpec>,
    #[serde(default)]
    pub recorded_damage: Option<RecordedDamagePolicy>,
    #[serde(default)]
    pub personal_buff_baseline: Option<ConfigFileRef>,
    #[serde(default)]
    pub kungfu_attribute_channels: Option<ConfigFileRef>,
    #[serde(default)]
    pub damage_composition: Option<ConfigFileRef>,
    #[serde(default)]
    pub attack_source_weights: Option<ConfigFileRef>,
    #[serde(default)]
    pub game_data_profiles: Option<ConfigFileRef>,
    #[serde(default)]
    pub manifest_sha256: Option<String>,
    #[serde(default)]
    pub registry: Option<ConfigFileRef>,
    #[serde(default)]
    pub display: Option<ConfigFileRef>,
    #[serde(default)]
    pub attribution_decisions: Option<AttributionDecisions>,
    #[serde(skip)]
    pub policy_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DamageCompositionRow {
    #[serde(default)]
    pub liupai_id: Option<i64>,
    pub liupai_name: String,
    pub physical: f64,
    pub attribute: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DamageCompositionConfig {
    pub id: String,
    pub by_liupai: HashMap<String, DamageCompositionRow>,
    #[serde(skip)]
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttackSourceWeightRow {
    pub physical: f64,
    pub attribute: f64,
    #[serde(default)]
    pub reported_attribute: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttackSourceWeightsConfig {
    pub id: String,
    pub by_liupai: HashMap<String, AttackSourceWeightRow>,
    #[serde(skip)]
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KungfuRow {
    pub channel: String,
    pub attribute_name: String,
    pub liupai_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiupaiRow {
    pub liupai_id: i64,
    pub liupai_name: String,
    pub channel: String,
    #[serde(default)]
    pub attribute_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute_no: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KungfuCandidate {
    pub kungfu_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KungfuAttributeChannelsConfig {
    #[serde(default)]
    pub new_school_id: Option<i64>,
    #[serde(default)]
    pub placeholder_kungfu_ids: Vec<i64>,
    #[serde(default)]
    pub by_skill: HashMap<String, KungfuCandidate>,
    #[serde(default)]
    pub by_calcpoint: HashMap<String, KungfuCandidate>,
    #[serde(default)]
    pub by_kungfu: HashMap<String, KungfuRow>,
    #[serde(default)]
    pub by_liupai: HashMap<String, LiupaiRow>,
    #[serde(skip)]
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpsRegistryRule {
    #[serde(default)]
    pub selected_for_attribution: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpsRegistryConfig {
    #[serde(default)]
    pub manifest_sha256: Option<String>,
    #[serde(default)]
    pub rules: HashMap<String, RdpsRegistryRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayKungfuInfo {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub placeholder: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorExtraSpec {
    pub slot: String,
    pub name: String,
    #[serde(default)]
    pub variant: String,
    #[serde(default)]
    pub max_stacks: Option<i64>,
    #[serde(default)]
    pub requires_resource_success: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdpsDisplayConfig {
    pub schema_version: u32,
    pub manifest_sha256: String,
    #[serde(default)]
    pub kungfu: HashMap<String, DisplayKungfuInfo>,
    #[serde(default)]
    pub skills: HashMap<String, KungfuCandidate>,
    #[serde(default)]
    pub calcpoints: HashMap<String, KungfuCandidate>,
    #[serde(default)]
    pub buff_names: HashMap<String, String>,
    #[serde(default)]
    pub monitor_extras: HashMap<String, MonitorExtraSpec>,
}

/// Complete validated rule bundle for either legacy or `rdps-20261225` v49.
#[derive(Debug, Clone)]
pub struct RdpsRuleBundle {
    pub is_current_v49: bool,
    pub policy: RdpsSimplePolicy,
    pub personal_buffs_raw: Arc<serde_json::Value>,
    pub personal_buffs_sha256: String,
    pub kungfu_channels: KungfuAttributeChannelsConfig,
    pub damage_composition: DamageCompositionConfig,
    pub attack_weights: AttackSourceWeightsConfig,
    pub game_data_profiles: GameDataProfilesConfig,
    pub registry: RdpsRegistryConfig,
}

impl RdpsRuleBundle {
    pub fn load_legacy(resources_root: &Path) -> Result<Self> {
        let policy_bytes = std::fs::read(resources_root.join("config/rdps-simple-v1.json"))?;
        let policy_sha256 = sha256_hex(&policy_bytes);
        let mut policy: RdpsSimplePolicy = serde_json::from_slice(&policy_bytes)?;
        policy.policy_sha256 = policy_sha256;

        let pb_bytes = std::fs::read(resources_root.join("config/personal-buff-baselines.json"))?;
        let pb_sha = sha256_hex(&pb_bytes);
        let personal_buffs_raw: serde_json::Value = serde_json::from_slice(&pb_bytes)?;

        let kc_bytes = std::fs::read(resources_root.join("config/kungfu-attribute-channels.json"))?;
        let kc_sha = sha256_hex(&kc_bytes);
        let mut kungfu_channels: KungfuAttributeChannelsConfig = serde_json::from_slice(&kc_bytes)?;
        kungfu_channels.sha256 = kc_sha;

        let dc_bytes = std::fs::read(resources_root.join("config/rd-damage-composition.json"))?;
        let dc_sha = sha256_hex(&dc_bytes);
        let mut damage_composition: DamageCompositionConfig = serde_json::from_slice(&dc_bytes)?;
        damage_composition.sha256 = dc_sha;

        let aw_bytes = std::fs::read(resources_root.join("config/attack-source-weights.json"))?;
        let aw_sha = sha256_hex(&aw_bytes);
        let mut attack_weights: AttackSourceWeightsConfig = serde_json::from_slice(&aw_bytes)?;
        attack_weights.sha256 = aw_sha;

        let game_data_profiles =
            GameDataProfilesConfig::load(&resources_root.join("config/game-data-profiles.json"))?;

        let reg_path = resources_root.join("evidence/p1/rdps-rules/registry.json");
        let registry: RdpsRegistryConfig = if reg_path.exists() {
            serde_json::from_slice(&std::fs::read(&reg_path)?)?
        } else {
            RdpsRegistryConfig {
                manifest_sha256: None,
                rules: HashMap::new(),
            }
        };

        Self::verify_hashes(
            &policy,
            &pb_sha,
            &kungfu_channels.sha256,
            &damage_composition.sha256,
            &attack_weights.sha256,
            &game_data_profiles.config_sha256,
        )?;

        Ok(Self {
            is_current_v49: false,
            policy,
            personal_buffs_raw: Arc::new(personal_buffs_raw),
            personal_buffs_sha256: pb_sha,
            kungfu_channels,
            damage_composition,
            attack_weights,
            game_data_profiles,
            registry,
        })
    }

    pub fn load_v49(resources_root: &Path, route: &RdpsRouteConfig) -> Result<Self> {
        let dir = resources_root.join("config/rdps-20261225");
        let policy_bytes = std::fs::read(dir.join("rdps-simple-v1.json"))?;
        let policy_sha256 = sha256_hex(&policy_bytes);
        if route.schema_version != 1 || policy_sha256 != route.policy_sha256 {
            bail!("rdps_v49_policy_sha256_mismatch");
        }
        let mut policy: RdpsSimplePolicy = serde_json::from_slice(&policy_bytes)?;
        if policy.id != route.policy_id
            || policy.manifest_sha256.as_deref() != Some(route.manifest_sha256.as_str())
        {
            bail!("rdps_v49_manifest_policy_mismatch");
        }
        policy.policy_sha256 = policy_sha256;

        let pb_bytes = std::fs::read(dir.join("personal-buff-baselines.json"))?;
        let pb_sha = sha256_hex(&pb_bytes);
        let personal_buffs_raw: serde_json::Value = serde_json::from_slice(&pb_bytes)?;

        let kc_bytes = std::fs::read(dir.join("kungfu-attribute-channels.json"))?;
        let kc_sha = sha256_hex(&kc_bytes);
        let mut kungfu_channels: KungfuAttributeChannelsConfig = serde_json::from_slice(&kc_bytes)?;
        kungfu_channels.sha256 = kc_sha;

        let dc_bytes = std::fs::read(dir.join("rd-damage-composition.json"))?;
        let dc_sha = sha256_hex(&dc_bytes);
        let mut damage_composition: DamageCompositionConfig = serde_json::from_slice(&dc_bytes)?;
        damage_composition.sha256 = dc_sha;

        let aw_bytes = std::fs::read(dir.join("attack-source-weights.json"))?;
        let aw_sha = sha256_hex(&aw_bytes);
        let mut attack_weights: AttackSourceWeightsConfig = serde_json::from_slice(&aw_bytes)?;
        attack_weights.sha256 = aw_sha;

        let game_data_profiles =
            GameDataProfilesConfig::load(&dir.join("game-data-profiles.json"))?;

        let reg_bytes = std::fs::read(dir.join("registry.json"))?;
        if let Some(ref rref) = policy.registry {
            if sha256_hex(&reg_bytes) != rref.sha256 {
                bail!("rdps_v49_registry_hash_mismatch");
            }
        }
        let registry: RdpsRegistryConfig = serde_json::from_slice(&reg_bytes)?;

        Self::verify_hashes(
            &policy,
            &pb_sha,
            &kungfu_channels.sha256,
            &damage_composition.sha256,
            &attack_weights.sha256,
            &game_data_profiles.config_sha256,
        )?;

        Ok(Self {
            is_current_v49: true,
            policy,
            personal_buffs_raw: Arc::new(personal_buffs_raw),
            personal_buffs_sha256: pb_sha,
            kungfu_channels,
            damage_composition,
            attack_weights,
            game_data_profiles,
            registry,
        })
    }

    fn verify_hashes(
        policy: &RdpsSimplePolicy,
        pb_sha: &str,
        kc_sha: &str,
        dc_sha: &str,
        aw_sha: &str,
        gd_sha: &str,
    ) -> Result<()> {
        if policy.defense_model != "linear-damage-gain-per-defense-point-v1"
            || !policy.defense_damage_gain_per_point.is_finite()
            || policy.defense_damage_gain_per_point <= 0.0
            || policy.defense_damage_gain_per_point >= 1.0
        {
            bail!("invalid_defense_model");
        }
        if let Some(r) = &policy.personal_buff_baseline {
            if r.sha256 != pb_sha {
                bail!("personal_buff_policy_hash_mismatch");
            }
        }
        if let Some(r) = &policy.kungfu_attribute_channels {
            if r.sha256 != kc_sha {
                bail!("kungfu_channel_policy_hash_mismatch");
            }
        }
        if let Some(r) = &policy.damage_composition {
            if r.sha256 != dc_sha {
                bail!("damage_composition_policy_hash_mismatch");
            }
        }
        if let Some(r) = &policy.attack_source_weights {
            if r.sha256 != aw_sha {
                bail!("attack_source_weights_policy_hash_mismatch");
            }
        }
        if let Some(r) = &policy.game_data_profiles {
            if r.sha256 != gd_sha {
                bail!("game_data_policy_hash_mismatch");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_providers_have_stable_order_after_a_policy_reload() {
        // Both the live snapshot and historical rebuild enumerate this map.
        // A changing order alters the compressed chunks of an interrupted job.
        let read = |providers: &str| -> RdpsSimplePolicy {
            let mut policy = serde_json::json!({
                "id":"test", "enabled":true, "label":"test", "resource":"HP",
                "defenseModel":"test", "defenseDamageGainPerPoint":0.0,
                "allocationPolicy":"test", "rules":{}
            });
            policy["mechanicProviders"] = serde_json::from_str(providers).unwrap();
            serde_json::from_value(policy).unwrap()
        };
        let a = read(r#"{"z":{"name":"Z","ruleIds":["1"]},"a":{"name":"A","ruleIds":["2"]}}"#);
        let b = read(r#"{"a":{"name":"A","ruleIds":["2"]},"z":{"name":"Z","ruleIds":["1"]}}"#);
        for policy in [a, b] {
            let ids: Vec<_> = policy.mechanic_providers.keys().map(String::as_str).collect();
            assert_eq!(ids, ["a", "z"]);
            assert_eq!(policy.mechanic_providers["z"].rule_ids, ["1"]);
        }
        assert!(read("{}").mechanic_providers.is_empty());
    }
}

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopedMatchTuple {
    pub dungeon_sid: i64,
    pub dungeon_game_id: i64,
    pub npc_template_no: i64,
    #[serde(default)]
    pub custom_value_id: Option<i64>,
    pub serial_id: i64,
    pub dungeon_serial_id: i64,
    pub statistic_npc_no: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopedCatalogEntry {
    #[serde(rename = "match")]
    pub match_tuple: ScopedMatchTuple,
    pub boss_name: String,
    #[serde(default)]
    pub dungeon_name: Option<String>,
    #[serde(default)]
    pub name_source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopedCatalog {
    pub schema_version: u32,
    pub preset: u32,
    pub entries: Vec<ScopedCatalogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DifficultyTag {
    pub mode: String,
    #[serde(default)]
    pub variant: Option<String>,
    pub basis: String,
    #[serde(default)]
    pub buff_no: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitPeerTuple {
    pub npc_template_no: i64,
    pub custom_value_id: i64,
    pub serial_id: i64,
    pub dungeon_serial_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayNameEntry {
    pub boss_name: String,
    #[serde(default)]
    pub dungeon_name: Option<String>,
    #[serde(rename = "match")]
    pub match_tuple: ScopedMatchTuple,
    #[serde(default)]
    pub difficulty: Option<DifficultyTag>,
    #[serde(default)]
    pub split_peer: Option<SplitPeerTuple>,
    #[serde(default)]
    pub evidence: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayNameProfile {
    pub schema_profile_ids: Vec<String>,
    pub entries: Vec<DisplayNameEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitHpRule {
    pub dungeon_sid: i64,
    pub dungeon_game_id: i64,
    pub statistic_npc_no: i64,
    pub fake: SplitPeerTuple,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BossQiConfig {
    pub base_ms: i64,
    pub extension_ms_per_stack: i64,
    pub max_stacks_by_buff: HashMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncounterDisplayNamesConfig {
    pub schema_version: u32,
    pub legacy_without_marker: String,
    pub profiles: HashMap<String, DisplayNameProfile>,
    #[serde(default)]
    pub split_hp: Vec<SplitHpRule>,
    pub boss_qi: BossQiConfig,
}

impl ScopedCatalog {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path)?;
        Ok(serde_json::from_slice(&raw)?)
    }
}

impl EncounterDisplayNamesConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path)?;
        let cfg: Self = serde_json::from_slice(&raw)?;
        if cfg.schema_version != 1 || cfg.legacy_without_marker != "existing-catalog-only" {
            bail!("invalid_encounter_display_names");
        }
        if cfg.boss_qi.base_ms <= 0
            || cfg.boss_qi.extension_ms_per_stack <= 0
            || cfg.boss_qi.max_stacks_by_buff.is_empty()
        {
            bail!("invalid_boss_qi");
        }
        Ok(cfg)
    }
}

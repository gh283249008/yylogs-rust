use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayBuffSpec {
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
pub struct CooldownEstimateRule {
    pub id: i64,
    pub parent_buff_ids: Vec<i64>,
    pub trigger_buff_ids: Vec<i64>,
    pub cooldown_seconds: f64,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayBuffsConfig {
    pub schema_version: u32,
    pub slots: Vec<String>,
    pub buffs: HashMap<String, OverlayBuffSpec>,
    #[serde(default)]
    pub cooldown_estimates: Vec<CooldownEstimateRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorBuffNamesConfig {
    pub schema_version: u32,
    pub names: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlaySchoolEntry {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub placeholder: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlaySchoolsConfig {
    pub schema_version: u32,
    pub schools: HashMap<String, OverlaySchoolEntry>,
    pub skills: HashMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityLeadInRule {
    pub id: String,
    pub buff_no: i64,
    pub source_skill_id: i64,
    pub hit_skill_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityLeadInsConfig {
    pub schema_version: u32,
    pub hit_window_ms: i64,
    pub rules: Vec<ActivityLeadInRule>,
}

impl OverlayBuffsConfig {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

impl MonitorBuffNamesConfig {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

impl OverlaySchoolsConfig {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

impl ActivityLeadInsConfig {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

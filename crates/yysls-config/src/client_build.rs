use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

use crate::crypto::{is_sha256_hex, parse_hex_rva, sha256_hex};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateOffsets {
    pub lua_root_rva: String,
    pub wrapper_vtable_rva: String,
    pub rc4_vtable_rva: String,
}

impl StateOffsets {
    pub fn lua_root_rva_u64(&self) -> Result<u64> {
        parse_hex_rva(&self.lua_root_rva)
    }
    pub fn wrapper_vtable_rva_u64(&self) -> Result<u64> {
        parse_hex_rva(&self.wrapper_vtable_rva)
    }
    pub fn rc4_vtable_rva_u64(&self) -> Result<u64> {
        parse_hex_rva(&self.rc4_vtable_rva)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeGuard {
    pub rva: String,
    pub bytes: String,
    pub purpose: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcHandlerType {
    pub registered_rva: String,
    pub expected: u16,
}

impl RpcHandlerType {
    pub fn registered_rva_u64(&self) -> Result<u64> {
        parse_hex_rva(&self.registered_rva)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientBuildProfile {
    pub id: String,
    pub image_sha256: String,
    #[serde(default)]
    pub build: Option<String>,
    pub state_offsets: StateOffsets,
    #[serde(default)]
    pub code_guards: Vec<CodeGuard>,
    #[serde(default)]
    pub rpc_handler_type: Option<RpcHandlerType>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientBuildCatalog {
    pub id: String,
    pub image_sha256: String,
    pub state_offsets: StateOffsets,
    #[serde(default)]
    pub code_guards: Vec<CodeGuard>,
    #[serde(default)]
    pub rpc_handler_type: Option<RpcHandlerType>,
    #[serde(default)]
    pub profiles: Vec<ClientBuildProfile>,
}

impl ClientBuildCatalog {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path)?;
        let catalog: Self = serde_json::from_slice(&raw)?;
        Ok(catalog)
    }

    pub fn find_by_sha256(&self, image_sha256: &str) -> Option<ClientBuildProfile> {
        if self.image_sha256.eq_ignore_ascii_case(image_sha256) {
            return Some(ClientBuildProfile {
                id: self.id.clone(),
                image_sha256: self.image_sha256.clone(),
                build: None,
                state_offsets: self.state_offsets.clone(),
                code_guards: self.code_guards.clone(),
                rpc_handler_type: self.rpc_handler_type.clone(),
            });
        }
        self.profiles
            .iter()
            .find(|p| p.image_sha256.eq_ignore_ascii_case(image_sha256))
            .cloned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDataRuleOverride {
    pub defense_per_stack: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDataProfileEntry {
    pub id: String,
    pub rule_overrides: HashMap<String, GameDataRuleOverride>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalcpointClassVersion {
    pub preset: u32,
    pub by_manifest: HashMap<String, i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDataProfilesConfig {
    pub schema_version: u32,
    pub legacy_without_marker: String,
    pub versioned_rule_ids: Vec<String>,
    pub profiles: HashMap<String, GameDataProfileEntry>,
    #[serde(default)]
    pub calcpoint_classes: HashMap<String, CalcpointClassVersion>,
    #[serde(skip)]
    pub config_sha256: String,
}

impl GameDataProfilesConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path)?;
        let digest = sha256_hex(&raw);
        let mut cfg: Self = serde_json::from_slice(&raw)?;
        if cfg.schema_version != 1
            || cfg.legacy_without_marker != "preserve-existing-policy"
            || cfg.versioned_rule_ids.is_empty()
        {
            bail!("invalid_game_data_profiles");
        }
        for (hash, p) in &cfg.profiles {
            if !is_sha256_hex(hash) || p.id.is_empty() {
                bail!("invalid_game_data_profile: {hash}");
            }
            for id in &cfg.versioned_rule_ids {
                let r = p
                    .rule_overrides
                    .get(id)
                    .ok_or_else(|| anyhow!("missing rule override {id} in {hash}"))?;
                if !r.defense_per_stack.is_finite()
                    || r.defense_per_stack <= 0.0
                    || r.defense_per_stack >= 1.0
                {
                    bail!("invalid defensePerStack for {id} in {hash}");
                }
            }
        }
        cfg.config_sha256 = digest;
        Ok(cfg)
    }

    pub fn resolve_calcpoint_class(
        &self,
        calcpoint_id: i64,
        preset: Option<u32>,
        game_data_manifest: Option<&Option<String>>,
        original: Option<i64>,
    ) -> Option<i64> {
        let key = calcpoint_id.to_string();
        let Some(row) = self.calcpoint_classes.get(&key) else {
            return original;
        };
        let Some(manifest_opt) = game_data_manifest else {
            return original;
        };
        if preset != Some(row.preset) {
            return None;
        }
        let hash = manifest_opt.as_deref()?;
        row.by_manifest.get(hash).copied()
    }
}

pub fn load_build_labels(path: &Path) -> Result<HashMap<String, String>> {
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let raw = std::fs::read(path)?;
    Ok(serde_json::from_slice(&raw)?)
}

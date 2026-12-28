use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::crypto::{is_sha256_hex, sha256_hex};

pub const LEGACY_INDEX_SHA: &str =
    "b274d7be7fecfdd1fa94532d818c07ccdba1d56d35f2e6bd9845a41fa9f052d6";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaProfileEntry {
    pub count: u32,
    pub file: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaProfilesCatalog {
    pub schema_version: u32,
    pub legacy_replay_profile_id: String,
    #[serde(default)]
    pub by_client_sha256: HashMap<String, String>,
    pub profiles: HashMap<String, SchemaProfileEntry>,
    #[serde(default)]
    pub by_game_data_sha256: HashMap<String, HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaIndexRow {
    pub index: u32,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaIndexFile {
    pub rows: Vec<SchemaIndexRow>,
}

#[derive(Debug, Clone)]
pub struct RemoteVerifiedSchema {
    pub client_build_sha256: String,
    pub id: String,
    pub count: u32,
    pub sha256: String,
    pub dictionary_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaSelectionSource {
    LegacyReplay,
    ExactPair,
    RemoteSigned,
    ManifestUnique,
    ClientDefault,
}

impl SchemaSelectionSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LegacyReplay => "legacy-replay",
            Self::ExactPair => "exact-pair",
            Self::RemoteSigned => "remote-signed",
            Self::ManifestUnique => "manifest-unique",
            Self::ClientDefault => "client-default",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SchemaAvailability {
    pub ok: bool,
    pub id: Option<String>,
    pub source: Option<SchemaSelectionSource>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedSchemaDictionary {
    pub id: String,
    pub count: u32,
    pub file: String,
    pub sha256: String,
    pub selection_source: SchemaSelectionSource,
    pub client_build_sha256: Option<String>,
    pub game_data_sha256: Option<String>,
    pub legacy_replay_fallback: bool,
    pub by_index: HashMap<u32, String>,
    pub by_name_counts: HashMap<String, Vec<u32>>,
}

impl LoadedSchemaDictionary {
    pub fn name_of(&self, index: u32) -> Option<&str> {
        self.by_index.get(&index).map(|s| s.as_str())
    }

    pub fn unique_index(&self, name: &str) -> Result<u32> {
        match self.by_name_counts.get(name) {
            Some(ids) if ids.len() == 1 => Ok(ids[0]),
            _ => bail!("Missing or ambiguous property schema name: {name}"),
        }
    }

    pub fn is_legacy_10012(&self) -> bool {
        self.sha256 == LEGACY_INDEX_SHA
    }
}

impl SchemaProfilesCatalog {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read(path)?;
        let cat: Self = serde_json::from_slice(&raw)?;
        if cat.schema_version != 1 {
            bail!("unsupported schema-profiles.json schemaVersion");
        }
        Ok(cat)
    }

    pub fn valid_presets(&self) -> HashSet<u32> {
        self.profiles.values().map(|p| p.count).collect()
    }

    /// Exact port of `resolveSchemaAvailability` in `local-adapted-profiles.cjs`.
    pub fn resolve_availability(
        &self,
        image_sha256: &str,
        game_data_sha256: Option<&str>,
        remote_schema_id: Option<&str>,
    ) -> SchemaAvailability {
        if !is_sha256_hex(image_sha256) {
            return SchemaAvailability {
                ok: false,
                id: None,
                source: None,
                reason: Some("客户端指纹无效".into()),
            };
        }
        let gd = game_data_sha256.filter(|s| is_sha256_hex(s));
        let gd_map = gd.and_then(|h| self.by_game_data_sha256.get(h));
        if let Some(map) = gd_map {
            if let Some(id) = map.get(image_sha256) {
                return SchemaAvailability {
                    ok: true,
                    id: Some(id.clone()),
                    source: Some(SchemaSelectionSource::ExactPair),
                    reason: None,
                };
            }
        }
        if let Some(rid) = remote_schema_id {
            return SchemaAvailability {
                ok: true,
                id: Some(rid.to_string()),
                source: Some(SchemaSelectionSource::RemoteSigned),
                reason: None,
            };
        }
        if let Some(map) = gd_map {
            if !map.is_empty() {
                let unique: HashSet<&String> = map.values().collect();
                if unique.len() == 1 {
                    let id = (*unique.iter().next().unwrap()).clone();
                    return SchemaAvailability {
                        ok: true,
                        id: Some(id),
                        source: Some(SchemaSelectionSource::ManifestUnique),
                        reason: None,
                    };
                }
                return SchemaAvailability {
                    ok: false,
                    id: None,
                    source: None,
                    reason: Some("当前游戏数据清单 HD 对应多份字段字典，缺少明确配对".into()),
                };
            }
        }
        if let Some(id) = self.by_client_sha256.get(image_sha256) {
            return SchemaAvailability {
                ok: true,
                id: Some(id.clone()),
                source: Some(SchemaSelectionSource::ClientDefault),
                reason: None,
            };
        }
        SchemaAvailability {
            ok: false,
            id: None,
            source: None,
            reason: Some(if gd.is_some() {
                "当前游戏数据清单 HD 尚无匹配的属性字段字典，等待官方配置更新".into()
            } else {
                "无法读取游戏 HD 数据清单，且尚无匹配的属性字段字典".into()
            }),
        }
    }

    /// Exact port of `p1_schema_profile.py::_select_profile` + dictionary loading & SHA-256 verification.
    pub fn load_dictionary(
        &self,
        resources_root: &Path,
        client_build_sha256: Option<&str>,
        game_data_sha256: Option<&str>,
        remote_verified: Option<&RemoteVerifiedSchema>,
    ) -> Result<LoadedSchemaDictionary> {
        let build_sha = client_build_sha256
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let data_sha = game_data_sha256
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let (profile_id, source, bytes, count, file_label, expected_sha) = match build_sha.as_deref()
        {
            None => {
                let pid = self.legacy_replay_profile_id.clone();
                let entry = self
                    .profiles
                    .get(&pid)
                    .ok_or_else(|| anyhow!("missing legacy schema profile {pid}"))?;
                let bytes = std::fs::read(resources_root.join(&entry.file))?;
                (
                    pid,
                    SchemaSelectionSource::LegacyReplay,
                    bytes,
                    entry.count,
                    entry.file.clone(),
                    entry.sha256.clone(),
                )
            }
            Some(bsha) => {
                if let Some(dsha) = data_sha.as_deref() {
                    if let Some(gd_map) = self.by_game_data_sha256.get(dsha) {
                        if let Some(pid) = gd_map.get(bsha) {
                            let entry = self
                                .profiles
                                .get(pid)
                                .ok_or_else(|| anyhow!("missing schema profile {pid}"))?;
                            let bytes = std::fs::read(resources_root.join(&entry.file))?;
                            (
                                pid.clone(),
                                SchemaSelectionSource::ExactPair,
                                bytes,
                                entry.count,
                                entry.file.clone(),
                                entry.sha256.clone(),
                            )
                        } else if let Some(ext) = remote_verified {
                            if ext.client_build_sha256 != bsha {
                                bail!("Verified schema client mismatch");
                            }
                            (
                                ext.id.clone(),
                                SchemaSelectionSource::RemoteSigned,
                                ext.dictionary_bytes.clone(),
                                ext.count,
                                format!("remote:{}", ext.id),
                                ext.sha256.clone(),
                            )
                        } else {
                            let unique: HashSet<&String> = gd_map.values().collect();
                            if unique.len() == 1 {
                                let pid = (*unique.iter().next().unwrap()).clone();
                                let entry = self
                                    .profiles
                                    .get(&pid)
                                    .ok_or_else(|| anyhow!("missing schema profile {pid}"))?;
                                let bytes = std::fs::read(resources_root.join(&entry.file))?;
                                (
                                    pid,
                                    SchemaSelectionSource::ManifestUnique,
                                    bytes,
                                    entry.count,
                                    entry.file.clone(),
                                    entry.sha256.clone(),
                                )
                            } else {
                                bail!("Unsupported client/data pair for property schema");
                            }
                        }
                    } else if let Some(ext) = remote_verified {
                        if ext.client_build_sha256 != bsha {
                            bail!("Verified schema client mismatch");
                        }
                        (
                            ext.id.clone(),
                            SchemaSelectionSource::RemoteSigned,
                            ext.dictionary_bytes.clone(),
                            ext.count,
                            format!("remote:{}", ext.id),
                            ext.sha256.clone(),
                        )
                    } else if let Some(pid) = self.by_client_sha256.get(bsha) {
                        let entry = self
                            .profiles
                            .get(pid)
                            .ok_or_else(|| anyhow!("missing schema profile {pid}"))?;
                        let bytes = std::fs::read(resources_root.join(&entry.file))?;
                        (
                            pid.clone(),
                            SchemaSelectionSource::ClientDefault,
                            bytes,
                            entry.count,
                            entry.file.clone(),
                            entry.sha256.clone(),
                        )
                    } else {
                        bail!("Unsupported client/data pair for property schema");
                    }
                } else if let Some(pid) = self.by_client_sha256.get(bsha) {
                    let entry = self
                        .profiles
                        .get(pid)
                        .ok_or_else(|| anyhow!("missing schema profile {pid}"))?;
                    let bytes = std::fs::read(resources_root.join(&entry.file))?;
                    (
                        pid.clone(),
                        SchemaSelectionSource::ClientDefault,
                        bytes,
                        entry.count,
                        entry.file.clone(),
                        entry.sha256.clone(),
                    )
                } else if let Some(ext) = remote_verified {
                    if ext.client_build_sha256 != bsha {
                        bail!("Verified schema client mismatch");
                    }
                    (
                        ext.id.clone(),
                        SchemaSelectionSource::RemoteSigned,
                        ext.dictionary_bytes.clone(),
                        ext.count,
                        format!("remote:{}", ext.id),
                        ext.sha256.clone(),
                    )
                } else {
                    bail!("Unsupported client hash for property schema");
                }
            }
        };

        let actual_sha = sha256_hex(&bytes);
        if actual_sha != expected_sha {
            bail!(
                "Property schema dictionary hash mismatch for {profile_id}: expected {expected_sha}, got {actual_sha}"
            );
        }
        let parsed: SchemaIndexFile = serde_json::from_slice(&bytes)?;
        let mut by_index = HashMap::with_capacity(parsed.rows.len());
        let mut by_name_counts: HashMap<String, Vec<u32>> = HashMap::with_capacity(parsed.rows.len());
        for row in parsed.rows {
            if row.index >= count {
                bail!("Property schema index {} out of bounds (< {count})", row.index);
            }
            if by_index.insert(row.index, row.name.clone()).is_some() {
                bail!("Duplicate property schema index {}", row.index);
            }
            by_name_counts.entry(row.name).or_default().push(row.index);
        }

        Ok(LoadedSchemaDictionary {
            id: profile_id,
            count,
            file: file_label,
            sha256: expected_sha,
            legacy_replay_fallback: build_sha.is_none(),
            selection_source: source,
            client_build_sha256: build_sha,
            game_data_sha256: data_sha,
            by_index,
            by_name_counts,
        })
    }
}

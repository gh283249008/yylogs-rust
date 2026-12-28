//! Scoped encounter identity & version-bound display-name resolution matching:
//! - `modules/domain/encounter-catalog.cjs`
//! - `modules/domain/encounter-display-name.cjs`

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::HashSet;
use yysls_config::encounters::{EncounterDisplayNamesConfig, ScopedCatalog};
use yysls_config::schema_profiles::SchemaProfilesCatalog;

use crate::attribution_stream::{difficulty_name, DifficultyBadge};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedEncounterIdentity {
    pub boss_name: String,
    pub dungeon_name: Option<String>,
    pub boss_actor_hash: Option<String>,
    pub display_actor_hash: Option<String>,
    pub display_only: bool,
    pub difficulty: Option<DifficultyBadge>,
    pub name_source: Option<String>,
    pub name_source_label: String,
}

fn npc_tuple_matches(
    npc: &JsonValue,
    tpl: i64,
    custom_val: Option<i64>,
    serial: i64,
    dungeon_serial: i64,
) -> bool {
    let n_tpl = npc.get("npcTemplateNo").and_then(|v| v.as_i64());
    let n_ser = npc.get("serialId").and_then(|v| v.as_i64());
    let n_dser = npc.get("dungeonSerialId").and_then(|v| v.as_i64());
    if n_tpl != Some(tpl) || n_ser != Some(serial) || n_dser != Some(dungeon_serial) {
        return false;
    }
    match custom_val {
        None => npc.get("customValueId").is_none(),
        Some(cv) => npc.get("customValueId").and_then(|v| v.as_i64()) == Some(cv),
    }
}

/// Exact port of `encounter-catalog.cjs::resolveEncounterIdentity` (authoritative `targetBoss` tuple).
pub fn resolve_scoped_identity(
    scoped: &ScopedCatalog,
    valid_presets: &HashSet<u32>,
    context: &JsonValue,
    statistic_npc_no: i64,
) -> Option<ResolvedEncounterIdentity> {
    let preset = context.get("preset").and_then(|v| v.as_u64())? as u32;
    if !valid_presets.contains(&preset) {
        return None;
    }
    let npcs = context.get("npcs").and_then(|v| v.as_array())?;
    let dsid = context.get("dungeonSid").and_then(|v| v.as_i64());
    let dgid = context.get("dungeonGameId").and_then(|v| v.as_i64());

    let mut matches = Vec::new();
    for entry in &scoped.entries {
        let m = &entry.match_tuple;
        if dsid != Some(m.dungeon_sid)
            || dgid != Some(m.dungeon_game_id)
            || statistic_npc_no != m.statistic_npc_no
        {
            continue;
        }
        for npc in npcs {
            if npc_tuple_matches(
                npc,
                m.npc_template_no,
                m.custom_value_id,
                m.serial_id,
                m.dungeon_serial_id,
            ) {
                if let Some(ah) = npc.get("actorHash").and_then(|v| v.as_str()) {
                    matches.push(ResolvedEncounterIdentity {
                        boss_name: entry.boss_name.clone(),
                        dungeon_name: entry.dungeon_name.clone(),
                        boss_actor_hash: Some(ah.to_string()),
                        display_actor_hash: None,
                        display_only: false,
                        difficulty: None,
                        name_source: entry.name_source.clone(),
                        name_source_label: "Boss名称来自已验证样本映射".into(),
                    });
                }
            }
        }
    }
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

/// Exact port of `encounter-display-name.cjs::resolveEncounterDisplayIdentity` (presentation-only).
pub fn resolve_encounter_display_identity(
    scoped: &ScopedCatalog,
    display_cfg: &EncounterDisplayNamesConfig,
    schemas: &SchemaProfilesCatalog,
    context: &JsonValue,
    statistic_npc_no: i64,
    game_data_manifest_sha: Option<&str>,
) -> Option<ResolvedEncounterIdentity> {
    let valid_presets = schemas.valid_presets();
    if let Some(existing) = resolve_scoped_identity(scoped, &valid_presets, context, statistic_npc_no)
    {
        return Some(existing);
    }
    let hash = game_data_manifest_sha?;
    let profile = display_cfg.profiles.get(hash)?;
    let preset = context.get("preset").and_then(|v| v.as_u64())? as u32;
    let preset_ok = profile
        .schema_profile_ids
        .iter()
        .any(|id| schemas.profiles.get(id).is_some_and(|p| p.count == preset));
    if !preset_ok {
        return None;
    }
    let npcs = context.get("npcs").and_then(|v| v.as_array())?;
    let dsid = context.get("dungeonSid").and_then(|v| v.as_i64());
    let dgid = context.get("dungeonGameId").and_then(|v| v.as_i64());

    let mut matches = Vec::new();
    for e in &profile.entries {
        let m = &e.match_tuple;
        if dsid != Some(m.dungeon_sid)
            || dgid != Some(m.dungeon_game_id)
            || statistic_npc_no != m.statistic_npc_no
        {
            continue;
        }
        for npc in npcs {
            if npc_tuple_matches(
                npc,
                m.npc_template_no,
                m.custom_value_id,
                m.serial_id,
                m.dungeon_serial_id,
            ) {
                if let Some(ah) = npc.get("actorHash").and_then(|v| v.as_str()) {
                    let diff = e.difficulty.as_ref().map(|d| DifficultyBadge {
                        mode: d.mode.clone(),
                        basis: d.basis.clone(),
                        buff_no: d.buff_no,
                    });
                    let formatted = match &diff {
                        Some(d) => difficulty_name(Some(&e.boss_name), d),
                        None => e.boss_name.clone(),
                    };
                    let table = e
                        .evidence
                        .as_ref()
                        .and_then(|ev| ev.get("table"))
                        .and_then(|v| v.as_str());
                    matches.push(ResolvedEncounterIdentity {
                        boss_name: formatted,
                        dungeon_name: e.dungeon_name.clone(),
                        boss_actor_hash: None,
                        display_actor_hash: Some(ah.to_string()),
                        display_only: true,
                        difficulty: diff,
                        name_source: Some(if table == Some("fuben_boss_tips") {
                            "version-bound-client-boss-tips".into()
                        } else {
                            "version-bound-client-billboard-locale".into()
                        }),
                        name_source_label: "Boss名称来自对应版本客户端名称表".into(),
                    });
                }
            }
        }
    }
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

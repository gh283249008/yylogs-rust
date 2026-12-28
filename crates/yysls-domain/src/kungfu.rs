//! Kungfu channel & fixed encounter school resolution matching both legacy
//! `modules/domain/kungfu-channel.cjs` and `modules/rdps-20261225/kungfu-channel.cjs`,
//! plus presentation-only school display resolution (`rdps-versions.cjs::displaySchool`).

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use yysls_config::overlay::{OverlaySchoolEntry, OverlaySchoolsConfig};
use yysls_config::rdps_policy::{KungfuAttributeChannelsConfig, RdpsDisplayConfig};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedKungfuChannel {
    pub channel: Option<String>,
    pub attribute_name: Option<String>,
    pub basis: String,
    pub kungfu_ids: Vec<i64>,
    pub raw_skill_id: Option<i64>,
    pub raw_calcpoint_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncounterSchool {
    pub liupai_id: i64,
    pub liupai_name: String,
    pub channel: String,
    pub attribute_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute_no: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_sha256: Option<String>,
    pub basis: String,
    pub kungfu_ids: Vec<i64>,
}

fn valid_id(id: Option<i64>) -> Option<i64> {
    id.filter(|&v| v > 0)
}

fn is_valid_channel(c: &str) -> bool {
    matches!(c, "A" | "B" | "C" | "D" | "E")
}

pub fn resolve_kungfu_channel(
    cfg: &KungfuAttributeChannelsConfig,
    is_current_v49: bool,
    raw_skill_id: Option<i64>,
    raw_calcpoint_id: Option<i64>,
    current_kungfu: Option<i64>,
) -> ResolvedKungfuChannel {
    let mut candidates: Vec<&Vec<i64>> = Vec::new();
    if let Some(sid) = valid_id(raw_skill_id) {
        if let Some(entry) = cfg.by_skill.get(&sid.to_string()) {
            candidates.push(&entry.kungfu_ids);
        }
    }
    if let Some(cid) = valid_id(raw_calcpoint_id) {
        if let Some(entry) = cfg.by_calcpoint.get(&cid.to_string()) {
            candidates.push(&entry.kungfu_ids);
        }
    }

    if !candidates.is_empty() {
        let mut seen = HashSet::new();
        let mut ids: Vec<i64> = Vec::new();
        for c in &candidates {
            for &id in *c {
                if !cfg.placeholder_kungfu_ids.contains(&id) && seen.insert(id) {
                    ids.push(id);
                }
            }
        }
        // v49 (2026-12-25) shared-weapon tiebreak for new school (裂石·霄 etc.)
        if is_current_v49 && ids.len() > 1 {
            if let Some(new_school_id) = cfg.new_school_id {
                let involves_new = ids.iter().any(|id| {
                    cfg.by_kungfu
                        .get(&id.to_string())
                        .is_some_and(|r| r.liupai_id == new_school_id)
                });
                if involves_new {
                    let common: Vec<i64> = ids
                        .iter()
                        .copied()
                        .filter(|id| candidates.iter().all(|c| c.contains(id)))
                        .collect();
                    if common.len() == 1 {
                        ids = vec![common[0]];
                    } else if let Some(ck) = valid_id(current_kungfu) {
                        if common.contains(&ck) {
                            ids = vec![ck];
                        } else {
                            return ResolvedKungfuChannel {
                                channel: None,
                                attribute_name: None,
                                basis: "ambiguous-skill-school".into(),
                                kungfu_ids: ids,
                                raw_skill_id,
                                raw_calcpoint_id,
                            };
                        }
                    } else {
                        return ResolvedKungfuChannel {
                            channel: None,
                            attribute_name: None,
                            basis: "ambiguous-skill-school".into(),
                            kungfu_ids: ids,
                            raw_skill_id,
                            raw_calcpoint_id,
                        };
                    }
                }
            }
        }

        let mut channels = HashSet::new();
        let mut first_row = None;
        let mut all_valid = !ids.is_empty();
        for &id in &ids {
            if let Some(r) = cfg.by_kungfu.get(&id.to_string()) {
                if is_valid_channel(&r.channel) {
                    channels.insert(r.channel.as_str());
                    if first_row.is_none() {
                        first_row = Some(r);
                    }
                } else {
                    all_valid = false;
                }
            } else {
                all_valid = false;
            }
        }
        if all_valid && channels.len() == 1 {
            let r = first_row.unwrap();
            return ResolvedKungfuChannel {
                channel: Some(r.channel.clone()),
                attribute_name: Some(r.attribute_name.clone()),
                basis: "captured-skill-school".into(),
                kungfu_ids: ids,
                raw_skill_id,
                raw_calcpoint_id,
            };
        }
        return ResolvedKungfuChannel {
            channel: None,
            attribute_name: None,
            basis: "ambiguous-skill-school".into(),
            kungfu_ids: ids,
            raw_skill_id,
            raw_calcpoint_id,
        };
    }

    if let Some(ck) = valid_id(current_kungfu) {
        if let Some(r) = cfg.by_kungfu.get(&ck.to_string()) {
            if is_valid_channel(&r.channel) {
                return ResolvedKungfuChannel {
                    channel: Some(r.channel.clone()),
                    attribute_name: Some(r.attribute_name.clone()),
                    basis: "observed-current-kungfu".into(),
                    kungfu_ids: vec![ck],
                    raw_skill_id: None,
                    raw_calcpoint_id: None,
                };
            }
        }
    }

    ResolvedKungfuChannel {
        channel: None,
        attribute_name: None,
        basis: "unknown-school".into(),
        kungfu_ids: Vec::new(),
        raw_skill_id: None,
        raw_calcpoint_id: None,
    }
}

pub fn resolve_encounter_school(
    cfg: &KungfuAttributeChannelsConfig,
    is_current_v49: bool,
    raw_skill_id: Option<i64>,
    raw_calcpoint_id: Option<i64>,
    current_kungfu: Option<i64>,
) -> Option<EncounterSchool> {
    let ch = resolve_kungfu_channel(
        cfg,
        is_current_v49,
        raw_skill_id,
        raw_calcpoint_id,
        current_kungfu,
    );
    ch.channel.as_ref()?;
    let mut liupai_ids = HashSet::new();
    for &id in &ch.kungfu_ids {
        let lp = cfg.by_kungfu.get(&id.to_string())?.liupai_id;
        liupai_ids.insert(lp);
    }
    if liupai_ids.len() != 1 {
        return None;
    }
    let lp_id = *liupai_ids.iter().next().unwrap();
    let entry = cfg.by_liupai.get(&lp_id.to_string())?;
    Some(EncounterSchool {
        liupai_id: entry.liupai_id,
        liupai_name: entry.liupai_name.clone(),
        channel: entry.channel.clone(),
        attribute_name: entry.attribute_name.clone().unwrap_or_default(),
        attribute_no: entry.attribute_no,
        row_sha256: entry.row_sha256.clone(),
        basis: "fixed-encounter-school".into(),
        kungfu_ids: ch.kungfu_ids,
    })
}

/// Display-only school resolver matching `app/school-display-feed.cjs` + `rdps-versions.cjs::displaySchool`.
pub fn resolve_display_school(
    is_current_v49: bool,
    v49_display: Option<&RdpsDisplayConfig>,
    overlay_schools: &OverlaySchoolsConfig,
    raw_skill_id: Option<i64>,
    raw_calcpoint_id: Option<i64>,
    current_kungfu: Option<i64>,
) -> Option<OverlaySchoolEntry> {
    let delegate_legacy = true;
    if is_current_v49 {
        if let Some(disp) = v49_display {
            let s = raw_skill_id.and_then(|id| disp.skills.get(&id.to_string()));
            let c = raw_calcpoint_id.and_then(|id| disp.calcpoints.get(&id.to_string()));
            if s.is_none() && c.is_none() {
                if let Some(ck) = current_kungfu {
                    if let Some(k) = disp.kungfu.get(&ck.to_string()) {
                        return Some(OverlaySchoolEntry {
                            id: k.id,
                            name: k.name.clone(),
                            color: k.color.clone(),
                            placeholder: false,
                        });
                    }
                }
                if let Some(cp) = raw_calcpoint_id {
                    let prefix = (cp / 100).to_string();
                    if disp.skills.contains_key(&prefix) {
                        return None;
                    }
                }
            } else {
                let ids: Vec<i64> = match (s, c) {
                    (Some(sv), Some(cv)) => sv
                        .kungfu_ids
                        .iter()
                        .copied()
                        .filter(|id| cv.kungfu_ids.contains(id))
                        .collect(),
                    (Some(sv), None) => sv.kungfu_ids.clone(),
                    (None, Some(cv)) => cv.kungfu_ids.clone(),
                    (None, None) => Vec::new(),
                };
                let key = if ids.len() == 1 {
                    Some(ids[0])
                } else if let Some(ck) = current_kungfu {
                    if ids.contains(&ck) {
                        Some(ck)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let kid = key?;
                if let Some(k) = disp.kungfu.get(&kid.to_string()) {
                    return Some(OverlaySchoolEntry {
                        id: k.id,
                        name: k.name.clone(),
                        color: k.color.clone(),
                        placeholder: false,
                    });
                }
                if let Some(meta) = overlay_schools.schools.get(&kid.to_string()) {
                    return if meta.placeholder {
                        None
                    } else {
                        Some(meta.clone())
                    };
                }
                return None;
            }
        }
    }

    if delegate_legacy {
        let mut candidates = Vec::new();
        if let Some(sid) = raw_skill_id {
            candidates.push(sid.to_string());
        }
        if let Some(cp) = raw_calcpoint_id {
            candidates.push((cp / 100).to_string());
        }
        for key in candidates {
            if let Some(school_id) = overlay_schools.skills.get(&key) {
                if let Some(meta) = overlay_schools.schools.get(&school_id.to_string()) {
                    if !meta.placeholder {
                        return Some(meta.clone());
                    }
                }
            }
        }
    }
    None
}

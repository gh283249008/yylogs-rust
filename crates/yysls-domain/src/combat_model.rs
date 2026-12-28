//! CombatModel, SchoolDisplayTracker, and Kagerou-compatible overlay view projection
//! matching `modules/domain/combat-model.cjs`, `app/school-display-feed.cjs`,
//! `app/simple-attribution-feed.cjs`, and `app/attribution-feed.cjs`.

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use yysls_config::encounters::{EncounterDisplayNamesConfig, ScopedCatalog};
use yysls_config::overlay::{OverlaySchoolEntry, OverlaySchoolsConfig};
use yysls_config::rdps_policy::{RdpsDisplayConfig, RdpsRuleBundle};
use yysls_config::schema_profiles::SchemaProfilesCatalog;

use crate::attribution_stream::{
    difficulty_name, normal_difficulty, parse_rfc3339_ms, AttributionEstimateSnapshot,
    CumulativeCounterActor, DifficultyBadge,
};
use crate::encounter_meta::resolve_encounter_display_identity;
use crate::kungfu::resolve_display_school;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncounterClock {
    pub session_id: String,
    pub space_hash: String,
    pub start_observed_at: String,
    pub end_observed_at: Option<String>,
    pub npc_no: Option<i64>,
    pub identity_context: Option<JsonValue>,
}

#[derive(Debug, Clone)]
pub struct CombatActorState {
    pub id_hash: String,
    pub name: Option<String>,
    pub damage: f64,
    pub heal: f64,
    pub absorb_dmg: f64,
}

#[derive(Debug, Clone)]
pub struct CombatEncounter {
    pub id: String,
    pub session_id: String,
    pub mode: String,
    pub npc_no: i64,
    pub actors: HashMap<String, CombatActorState>,
    pub first_observed_at: String,
    pub last_observed_at: String,
    pub end_observed_at: Option<String>,
    pub estimated_start_at: Option<String>,
    pub estimated_clock_end_ms: Option<f64>,
    pub authoritative_seconds: Option<f64>,
    pub finalized: bool,
    pub encounter_clock: Option<EncounterClock>,
    pub display_game_data_sha: Option<String>,
    pub qi_values: HashMap<String, f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayActorRow {
    pub id: String,
    pub name: String,
    pub school_name: Option<String>,
    pub school_color: String,
    pub is_mechanic: bool,
    pub damage: f64,
    pub dps: Option<f64>,
    pub damage_percent: Option<f64>,
    pub heal: f64,
    pub absorb_dmg: f64,
    pub rdps: Option<f64>,
    pub dps_given: Option<f64>,
    pub dps_taken: Option<f64>,
    pub mechanic_damage: f64,
    pub qi_damage: Option<f64>,
    pub qi_dps: Option<f64>,
    pub coverage_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayEncounterView {
    pub encounter_id: String,
    pub title: String,
    pub zone_name: String,
    pub active: bool,
    pub duration_seconds: Option<f64>,
    pub duration_text: String,
    pub total_damage: f64,
    pub total_dps: Option<f64>,
    pub attribution_status: String,
    pub retained: bool,
    pub qi_status: String,
    pub qi_damage: Option<f64>,
    pub qi_dps: Option<f64>,
    pub qi_reason: Option<String>,
    pub actors: Vec<OverlayActorRow>,
}

#[derive(Default)]
pub struct SchoolDisplayTracker {
    encounter_key: Option<String>,
    totals: HashMap<String, HashMap<i64, (OverlaySchoolEntry, f64, usize)>>,
}

impl SchoolDisplayTracker {
    pub fn reset(&mut self) {
        self.encounter_key = None;
        self.totals.clear();
    }

    pub fn ensure_encounter(&mut self, key: &str) {
        if self.encounter_key.as_deref() != Some(key) {
            self.encounter_key = Some(key.to_string());
            self.totals.clear();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_hit(
        &mut self,
        source_actor_hash: &str,
        target_actor_hash: &str,
        amount: f64,
        raw_skill_id: Option<i64>,
        raw_calcpoint_id: Option<i64>,
        current_kungfu: Option<i64>,
        is_current_v49: bool,
        v49_display: Option<&RdpsDisplayConfig>,
        overlay_schools: &OverlaySchoolsConfig,
    ) {
        if source_actor_hash == target_actor_hash || !amount.is_finite() || amount < 0.0 {
            return;
        }
        let Some(info) = resolve_display_school(
            is_current_v49,
            v49_display,
            overlay_schools,
            raw_skill_id,
            raw_calcpoint_id,
            current_kungfu,
        ) else {
            return;
        };
        let entry = self
            .totals
            .entry(source_actor_hash.to_string())
            .or_default()
            .entry(info.id)
            .or_insert_with(|| (info, 0.0, 0));
        entry.1 += amount;
        entry.2 += 1;
    }

    pub fn primary_for(&self, actor_id: &str) -> Option<&OverlaySchoolEntry> {
        let map = self.totals.get(actor_id)?;
        map.values()
            .max_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.2.cmp(&b.2))
            })
            .map(|(info, _, _)| info)
    }

    pub fn export_primary_map(&self) -> HashMap<String, OverlaySchoolEntry> {
        let mut out = HashMap::new();
        for actor_id in self.totals.keys() {
            if let Some(primary) = self.primary_for(actor_id) {
                out.insert(actor_id.clone(), primary.clone());
            }
        }
        out
    }

    pub fn load_primary_map(&mut self, map: HashMap<String, OverlaySchoolEntry>) {
        self.totals.clear();
        for (actor_id, entry) in map {
            let sid = entry.id;
            self.totals
                .entry(actor_id)
                .or_default()
                .insert(sid, (entry, 1.0, 1));
        }
    }
}

#[derive(Default)]
pub struct CombatModel {
    pub session: Option<String>,
    pub current: Option<CombatEncounter>,
    pub history: Vec<CombatEncounter>,
    next_ordinal: u64,
    last_zero: Option<(i64, String)>,
}

impl CombatModel {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ingest_statistic(
        &mut self,
        session_id: &str,
        mode: &str,
        observed_at: &str,
        npc_no: i64,
        time_cost_seconds: f64,
        actors: &[CumulativeCounterActor],
        identities: &HashMap<String, String>,
        clock: Option<&EncounterClock>,
        game_data_sha: Option<&str>,
    ) {
        if self.session.as_deref() != Some(session_id) {
            self.archive();
            self.session = Some(session_id.to_string());
            self.last_zero = None;
        }
        let total: f64 = actors.iter().map(|a| a.damage).sum();
        let should_archive = self.current.as_ref().is_some_and(|c| {
            c.npc_no != npc_no
                || actors.iter().any(|a| {
                    c.actors
                        .get(&a.id_hash)
                        .is_some_and(|old| a.damage < old.damage)
                })
        });
        if should_archive {
            self.archive();
        }
        if total <= 0.0 || npc_no <= 0 {
            self.last_zero = if npc_no > 0 {
                Some((npc_no, observed_at.to_string()))
            } else {
                None
            };
            return;
        }

        if self.current.is_none() {
            let estimated_start = self.last_zero.as_ref().and_then(|(zn, zat)| {
                if *zn != npc_no {
                    return None;
                }
                let t0 = parse_rfc3339_ms(zat)?;
                let t1 = parse_rfc3339_ms(observed_at)?;
                let delta = t1 - t0;
                if delta > 0.0 && delta <= 2500.0 {
                    let mid = ((t0 + t1) / 2.0) as i64;
                    chrono::DateTime::from_timestamp_millis(mid)
                        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
                } else {
                    None
                }
            });
            self.next_ordinal += 1;
            self.current = Some(CombatEncounter {
                id: format!("{session_id}:{}", self.next_ordinal),
                session_id: session_id.to_string(),
                mode: mode.to_string(),
                npc_no,
                actors: HashMap::new(),
                first_observed_at: observed_at.to_string(),
                last_observed_at: observed_at.to_string(),
                end_observed_at: None,
                estimated_start_at: estimated_start,
                estimated_clock_end_ms: None,
                authoritative_seconds: None,
                finalized: false,
                encounter_clock: None,
                display_game_data_sha: game_data_sha.map(|s| s.to_string()),
                qi_values: HashMap::new(),
            });
            self.last_zero = None;
        }

        let fight = self.current.as_mut().unwrap();
        let any_growth = actors.iter().any(|a| {
            let prev = fight.actors.get(&a.id_hash).map(|x| x.damage).unwrap_or(0.0);
            a.damage > prev
        });
        if any_growth && fight.finalized {
            fight.authoritative_seconds = None;
            fight.finalized = false;
        }
        for a in actors {
            fight.actors.insert(
                a.id_hash.clone(),
                CombatActorState {
                    id_hash: a.id_hash.clone(),
                    name: identities.get(&a.id_hash).cloned(),
                    damage: a.damage,
                    heal: a.heal,
                    absorb_dmg: a.absorb_dmg,
                },
            );
        }
        fight.last_observed_at = observed_at.to_string();
        if let Some(clk) = clock {
            if clk.session_id == fight.session_id && clk.npc_no == Some(fight.npc_no) {
                if let (Some(st), Some(ft)) = (
                    parse_rfc3339_ms(&clk.start_observed_at),
                    parse_rfc3339_ms(&fight.first_observed_at),
                ) {
                    let end_ok = match clk.end_observed_at.as_deref() {
                        None => true,
                        Some(es) => parse_rfc3339_ms(es)
                            .is_some_and(|et| et >= st && ft <= et + 2500.0),
                    };
                    if ft >= st - 1000.0 && end_ok {
                        fight.encounter_clock = Some(clk.clone());
                    }
                }
            }
        }
        if time_cost_seconds > 0.0 {
            fight.authoritative_seconds = Some(time_cost_seconds);
            fight.finalized = true;
            fight.end_observed_at = Some(observed_at.to_string());
        }
    }

    pub fn archive(&mut self) {
        if let Some(c) = self.current.take() {
            self.history.push(c);
            if self.history.len() > 50 {
                let trim = self.history.len() - 50;
                self.history.drain(0..trim);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_overlay_view(
        &mut self,
        now_ms: f64,
        is_live_healthy: bool,
        identities: &HashMap<String, String>,
        schools: &SchoolDisplayTracker,
        estimate: Option<&AttributionEstimateSnapshot>,
        bundle: &RdpsRuleBundle,
        scoped: &ScopedCatalog,
        display_cfg: &EncounterDisplayNamesConfig,
        schemas: &SchemaProfilesCatalog,
    ) -> Option<OverlayEncounterView> {
        let is_current = self.current.is_some();
        let c = if let Some(ref mut cur) = self.current {
            cur
        } else {
            self.history.last_mut()?
        };

        let mut seconds = c.authoritative_seconds;
        if seconds.is_none() {
            let start_str = c
                .encounter_clock
                .as_ref()
                .map(|clk| clk.start_observed_at.as_str())
                .or(c.estimated_start_at.as_deref());
            if let (Some(st_s), Some(mut end_ms)) = (
                start_str.and_then(parse_rfc3339_ms),
                parse_rfc3339_ms(&c.last_observed_at),
            ) {
                if c.mode == "live" && is_current && is_live_healthy && now_ms >= end_ms && now_ms - end_ms <= 3500.0 {
                    end_ms = now_ms;
                }
                if c.mode == "live" {
                    let prev_end = c.estimated_clock_end_ms.unwrap_or(end_ms);
                    end_ms = end_ms.max(prev_end);
                    c.estimated_clock_end_ms = Some(end_ms);
                }
                if let Some(end_s) = c
                    .encounter_clock
                    .as_ref()
                    .and_then(|clk| clk.end_observed_at.as_deref())
                    .and_then(parse_rfc3339_ms)
                {
                    end_ms = end_s;
                }
                let dur = ((end_ms - st_s) / 1000.0).max(0.0);
                if dur > 0.0 {
                    seconds = Some(dur);
                }
            }
        }

        let identity = c
            .encounter_clock
            .as_ref()
            .and_then(|clk| clk.identity_context.as_ref())
            .and_then(|ctx| {
                resolve_encounter_display_identity(
                    scoped,
                    display_cfg,
                    schemas,
                    ctx,
                    c.npc_no,
                    c.display_game_data_sha.as_deref(),
                )
            });

        let total_damage: f64 = c.actors.values().map(|a| a.damage).sum();
        let dur_valid = seconds.filter(|&s| s.is_finite() && s > 0.0);
        let total_dps = dur_valid.map(|s| total_damage / s);

        // Validate & bind rDPS estimate if matching this exact encounter & snapshot
        let valid_est = estimate.filter(|e| {
            e.status == "estimated"
                && e.session_id == c.session_id
                && e.npc_no == Some(c.npc_no)
                && e.encounter_anchor.as_deref()
                    == c.encounter_clock
                        .as_ref()
                        .map(|clk| clk.start_observed_at.as_str())
                && e.through_observed_at.as_deref() == Some(c.last_observed_at.as_str())
                && dur_valid.is_some()
                && e.actors.len() == c.actors.len()
        });

        let mut mechanic_taken: HashMap<String, f64> = HashMap::new();
        if let Some(e) = valid_est {
            let mech_ids: std::collections::HashSet<&str> =
                e.mechanics.iter().map(|m| m.id.as_str()).collect();
            for t in &e.transfers {
                if mech_ids.contains(t.provider_id.as_str()) {
                    *mechanic_taken.entry(t.beneficiary_id.clone()).or_insert(0.0) +=
                        t.credited_damage;
                }
            }
        }

        let mut rows: Vec<OverlayActorRow> = Vec::new();
        for a in c.actors.values() {
            let display_name = identities
                .get(&a.id_hash)
                .or(a.name.as_ref())
                .cloned()
                .unwrap_or_else(|| format!("玩家 {}", &a.id_hash[..a.id_hash.len().min(6)]));
            let sc = schools.primary_for(&a.id_hash);
            let (rdps, dps_given, dps_taken, mech_dmg) = if let (Some(e), Some(dur)) = (valid_est, dur_valid) {
                if let Some(r) = e.actors.iter().find(|x| x.id == a.id_hash) {
                    (
                        Some((a.damage - r.external_gain + r.external_given) / dur),
                        Some(r.external_given / dur),
                        Some(r.external_gain / dur),
                        mechanic_taken.get(&a.id_hash).copied().unwrap_or(0.0),
                    )
                } else {
                    (None, None, None, 0.0)
                }
            } else {
                (None, None, None, 0.0)
            };
            let qi_dmg = c.qi_values.get(&a.id_hash).copied();
            rows.push(OverlayActorRow {
                id: a.id_hash.clone(),
                name: display_name,
                school_name: sc.map(|s| s.name.clone()),
                school_color: sc
                    .and_then(|s| s.color.clone())
                    .unwrap_or_else(|| "#9aa3ad".into()),
                is_mechanic: false,
                damage: a.damage,
                dps: dur_valid.map(|s| a.damage / s),
                damage_percent: if total_damage > 0.0 {
                    Some(a.damage / total_damage * 100.0)
                } else {
                    None
                },
                heal: a.heal,
                absorb_dmg: a.absorb_dmg,
                rdps,
                dps_given,
                dps_taken,
                mechanic_damage: mech_dmg,
                qi_damage: qi_dmg,
                qi_dps: qi_dmg.and_then(|q| dur_valid.map(|s| q / s)),
                coverage_label: if valid_est.is_some() {
                    "简化估算".into()
                } else {
                    "已观测".into()
                },
            });
        }

        if let (Some(e), Some(dur)) = (valid_est, dur_valid) {
            for m in &e.mechanics {
                let name = bundle
                    .policy
                    .mechanic_providers
                    .get(&m.id)
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| m.name.clone());
                let m_rdps = if m.partial && m.external_given == 0.0 {
                    None
                } else {
                    Some(m.external_given / dur)
                };
                rows.push(OverlayActorRow {
                    id: m.id.clone(),
                    name,
                    school_name: None,
                    school_color: "#bd5a76".into(),
                    is_mechanic: true,
                    damage: 0.0,
                    dps: Some(0.0),
                    damage_percent: Some(0.0),
                    heal: 0.0,
                    absorb_dmg: 0.0,
                    rdps: m_rdps,
                    dps_given: Some(m.external_given / dur),
                    dps_taken: None,
                    mechanic_damage: 0.0,
                    qi_damage: None,
                    qi_dps: None,
                    coverage_label: if m.partial {
                        "部分状态未知".into()
                    } else {
                        "机制增伤估算".into()
                    },
                });
            }
        }

        let diff: DifficultyBadge = valid_est
            .map(|e| e.difficulty.clone())
            .or_else(|| identity.as_ref().and_then(|i| i.difficulty.clone()))
            .unwrap_or_else(normal_difficulty);
        let fallback_boss = format!("目标 {}（名称待确认）", c.npc_no);
        let raw_title = identity
            .as_ref()
            .map(|i| i.boss_name.as_str())
            .unwrap_or(fallback_boss.as_str());
        let title = difficulty_name(Some(raw_title), &diff);
        let zone_name = identity
            .as_ref()
            .and_then(|i| i.dungeon_name.clone())
            .unwrap_or_else(|| "燕云十六声 · 已观测角色".into());

        let duration_text = match dur_valid {
            Some(s) => {
                let mins = (s / 60.0).floor() as u64;
                let secs = s % 60.0;
                format!("{mins:02}:{secs:05.2}")
            }
            None => "时长待结算".into(),
        };

        let qi_damage = if c.qi_values.is_empty() {
            None
        } else {
            Some(c.qi_values.values().sum::<f64>())
        };

        Some(OverlayEncounterView {
            encounter_id: c.id.clone(),
            title,
            zone_name,
            active: !(c.finalized
                || c.encounter_clock
                    .as_ref()
                    .is_some_and(|clk| clk.end_observed_at.is_some())),
            duration_seconds: dur_valid,
            duration_text,
            total_damage,
            total_dps,
            attribution_status: if valid_est.is_some() {
                "estimated".into()
            } else {
                "unavailable".into()
            },
            retained: !is_current,
            qi_status: if qi_damage.is_some() {
                "validated-counter".into()
            } else {
                "unavailable".into()
            },
            qi_damage,
            qi_dps: qi_damage.and_then(|q| dur_valid.map(|s| q / s)),
            qi_reason: if qi_damage.is_none() {
                Some("尚无已验证的逐来源真气输出数据；不使用 hurt 或目标真气条变化代替。".into())
            } else {
                None
            },
            actors: rows,
        })
    }
}

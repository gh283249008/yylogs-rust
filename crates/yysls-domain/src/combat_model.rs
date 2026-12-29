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
    ActorAttributionRow, CumulativeCounterActor, DifficultyBadge, MechanicAttributionRow, TransferRow,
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

impl EncounterClock {
    /// 0.5.x stored only source.sessionId. A conflicting native key cannot override it.
    pub fn from_record(value: &JsonValue, session_id: &str) -> Option<Self> {
        let nested = value.pointer("/source/sessionId").and_then(JsonValue::as_str);
        let direct = value.get("sessionId").and_then(JsonValue::as_str);
        // Some pre-native rows only carry the session on the enclosing snapshot.
        // Reject an explicit mismatch, malformed identifier or unbound parent.
        if session_id.is_empty() || !value.is_object()
            || (value.get("sessionId").is_some() && direct != Some(session_id))
            || (value.pointer("/source/sessionId").is_some() && nested != Some(session_id))
        {
            return None;
        }
        let mut native = value.clone();
        native["sessionId"] = JsonValue::String(session_id.into());
        let clock: Self = serde_json::from_value(native).ok()?;
        let start = parse_rfc3339_ms(&clock.start_observed_at)?;
        if clock.space_hash.is_empty() || clock.end_observed_at.as_deref()
            .is_some_and(|end| parse_rfc3339_ms(end).is_none_or(|t| t < start))
        {
            return None;
        }
        Some(clock)
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.session_id == other.session_id && self.space_hash == other.space_hash
            && self.start_observed_at == other.start_observed_at
    }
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

impl CombatEncounter {
    pub fn repeats_damage(&self, actors: &[CumulativeCounterActor]) -> bool {
        !actors.is_empty() && actors.iter().all(|a| {
            self.actors.get(&a.id_hash).is_some_and(|p| p.damage == a.damage)
        })
    }

    pub fn ended(&self) -> bool {
        self.finalized || self.encounter_clock.as_ref().is_some_and(|c| c.end_observed_at.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// The overlay only needs these fields. Old, already-computed estimates do not
/// need a synthetic policy, difficulty or gap history to become readable.
#[derive(Clone, Copy)]
pub struct OverlayEstimate<'a> {
    pub status: &'a str,
    pub session_id: &'a str,
    pub manifest: Option<&'a str>,
    pub npc_no: Option<i64>,
    pub anchor: Option<&'a str>,
    pub space: Option<&'a str>,
    pub through: Option<&'a str>,
    pub difficulty: Option<&'a DifficultyBadge>,
    pub actors: &'a [ActorAttributionRow],
    pub mechanics: &'a [MechanicAttributionRow],
    pub transfers: &'a [TransferRow],
}

impl<'a> From<&'a AttributionEstimateSnapshot> for OverlayEstimate<'a> {
    fn from(v: &'a AttributionEstimateSnapshot) -> Self {
        Self {
            status: &v.status, session_id: &v.session_id,
            manifest: v.game_data_manifest_sha.as_ref().and_then(|s| s.as_deref()),
            npc_no: v.npc_no, anchor: v.encounter_anchor.as_deref(),
            space: v.space_hash.as_deref(), through: v.through_observed_at.as_deref(),
            difficulty: Some(&v.difficulty), actors: &v.actors,
            mechanics: &v.mechanics, transfers: &v.transfers,
        }
    }
}

fn duration_label(seconds: f64) -> String {
    let ticks = (seconds * 100.0).round() as u64;
    format!("{:02}:{:02}.{:02}", ticks / 6000, ticks / 100 % 60, ticks % 100)
}

fn same_amount(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-6 + 1e-9 * a.abs().max(b.abs())
}

impl OverlayEstimate<'_> {
    pub fn matches(&self, c: &CombatEncounter) -> bool {
        let Some(clock) = &c.encounter_clock else { return false };
        if self.status != "estimated" || self.session_id != c.session_id
            || self.manifest != c.display_game_data_sha.as_deref()
            || self.npc_no != Some(c.npc_no) || self.actors.len() != c.actors.len()
            || self.anchor != Some(&clock.start_observed_at)
            || self.space.is_some_and(|s| s != clock.space_hash)
            || self.through != Some(&c.last_observed_at)
        {
            return false;
        }
        let mut ids = std::collections::HashSet::new();
        let mut given = 0.0;
        let mut taken = 0.0;
        for a in self.actors {
            if !ids.insert(a.id.as_str()) || a.external_given < 0.0 || a.external_gain < 0.0
                || !c.actors.get(&a.id).is_some_and(|v| same_amount(a.damage, v.damage))
            {
                return false;
            }
            given += a.external_given;
            taken += a.external_gain;
        }
        for m in self.mechanics {
            if !ids.insert(m.id.as_str()) || m.external_given < 0.0 {
                return false;
            }
            given += m.external_given;
        }
        same_amount(given, taken) && self.transfers.iter().all(|t| {
            ids.contains(t.provider_id.as_str()) && c.actors.contains_key(&t.beneficiary_id)
                && t.credited_damage.is_finite() && t.credited_damage >= 0.0
        })
    }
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
        // Hits often precede the first cumulative row. Bind those observations
        // to their first encounter and only clear an already-bound different one.
        if self.encounter_key.as_deref().is_some_and(|old| old != key) {
            self.totals.clear();
        }
        if self.encounter_key.as_deref() != Some(key) {
            self.encounter_key = Some(key.to_string());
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
                    .then_with(|| b.0.id.cmp(&a.0.id))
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
    ) -> bool {
        if self.session.as_deref() != Some(session_id) {
            self.archive();
            self.session = Some(session_id.to_string());
            self.last_zero = None;
        }
        let total: f64 = actors.iter().map(|a| a.damage).sum();
        let clock = clock.filter(|v| v.session_id == session_id && v.npc_no == Some(npc_no));
        if let Some(cur) = &self.current {
            if parse_rfc3339_ms(observed_at).zip(parse_rfc3339_ms(&cur.last_observed_at))
                .is_some_and(|(new, last)| new < last)
            {
                return false;
            }
            // A stale copy after a map switch may use the *next* target's number.
            // A late official duration for the original target is still meaningful.
            if cur.ended() && cur.repeats_damage(actors)
                && !(npc_no == cur.npc_no && time_cost_seconds > 0.0
                    && cur.authoritative_seconds.is_none()
                    && !clock.zip(cur.encounter_clock.as_ref()).is_some_and(|(a, b)| !a.matches(b)))
            {
                return false;
            }
        }
        let outside_ended_clock = self.current.as_ref().is_some_and(|c| {
            clock.is_none() && c.encounter_clock.as_ref().and_then(|v| v.end_observed_at.as_deref())
                .and_then(parse_rfc3339_ms).zip(parse_rfc3339_ms(observed_at))
                .is_some_and(|(end, now)| now > end + 2500.0)
        });
        let should_archive = self.current.as_ref().is_some_and(|c| {
            let new_pull = clock.is_some_and(|clk| match &c.encounter_clock {
                Some(prev) => !clk.matches(prev),
                None => parse_rfc3339_ms(&clk.start_observed_at)
                    .zip(parse_rfc3339_ms(&c.first_observed_at))
                    .is_some_and(|(s, first)| s > first + 1000.0),
            });
            outside_ended_clock || new_pull || c.npc_no != npc_no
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
            return false;
        }

        if self.current.is_none() {
            if self.history.last().is_some_and(|old| old.session_id == session_id
                && old.ended() && old.repeats_damage(actors))
            {
                return false;
            }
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
            fight.end_observed_at = None;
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
        true
    }

    pub fn refresh_clock(&mut self, clock: &EncounterClock) {
        if let Some(c) = self.current.as_mut() {
            if c.encounter_clock.as_ref().is_some_and(|old| clock.matches(old))
                && clock.npc_no == Some(c.npc_no)
            {
                c.encounter_clock = Some(clock.clone());
            }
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
        estimate: Option<OverlayEstimate<'_>>,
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

        let dur_valid = seconds.filter(|&s| s.is_finite() && s > 0.0);

        // Validate & bind rDPS estimate if matching this exact encounter & snapshot
        let valid_est = estimate.filter(|e| dur_valid.is_some() && e.matches(c));

        let mut mechanic_taken: HashMap<String, f64> = HashMap::new();
        if let Some(e) = valid_est {
            let mech_ids: std::collections::HashSet<&str> =
                e.mechanics.iter().map(|m| m.id.as_str()).collect();
            for t in e.transfers {
                if mech_ids.contains(t.provider_id.as_str()) {
                    *mechanic_taken.entry(t.beneficiary_id.clone()).or_insert(0.0) +=
                        t.credited_damage;
                }
            }
        }

        let player_count = c.actors.len();
        let mut rows = Vec::with_capacity(player_count + valid_est.map_or(0, |e| e.mechanics.len()));
        for a in c.actors.values() {
            let display_name = identities
                .get(&a.id_hash)
                .or(a.name.as_ref())
                .cloned()
                .unwrap_or_else(|| format!("玩家 {}", a.id_hash.chars().take(6).collect::<String>()));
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
                damage_percent: None,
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
            for m in e.mechanics {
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

        rows.sort_by(|a, b| a.is_mechanic.cmp(&b.is_mechanic)
            .then_with(|| b.damage.total_cmp(&a.damage)).then_with(|| a.id.cmp(&b.id)));

        // Reuse the display order. Summing small values first avoids a random
        // HashMap order changing the last bit of totals, rates and percentages.
        // Mechanic rows follow the players and keep their own zero share.
        let players = &mut rows[..player_count];
        let total_damage: f64 = players.iter().rev().map(|a| a.damage).sum();
        let total_dps = dur_valid.map(|s| total_damage / s);
        if total_damage > 0.0 {
            for row in players {
                row.damage_percent = Some(row.damage / total_damage * 100.0);
            }
        }

        let diff: DifficultyBadge = valid_est
            .and_then(|e| e.difficulty.cloned())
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

        let duration_text = dur_valid.map(duration_label).unwrap_or_else(|| "时长待结算".into());

        let qi_damage = if c.qi_values.is_empty() {
            None
        } else {
            // The validated qi counter can have different contributors.
            let mut values: Vec<_> = c.qi_values.values().copied().collect();
            values.sort_unstable_by(f64::total_cmp);
            Some(values.into_iter().sum::<f64>())
        };

        Some(OverlayEncounterView {
            encounter_id: c.id.clone(),
            title,
            zone_name,
            active: is_live_healthy && is_current && c.mode == "live" && !(c.finalized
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn clock(t: &str) -> EncounterClock {
        EncounterClock {
            session_id: "s".into(), space_hash: "a".into(), start_observed_at: t.into(),
            end_observed_at: None, npc_no: Some(1), identity_context: None,
        }
    }

    fn ingest(model: &mut CombatModel, t: &str, value: f64, tc: f64, c: &EncounterClock) -> bool {
        model.ingest_statistic(
            "s", "live", t, 1, tc,
            &[CumulativeCounterActor {id_hash: "actor".into(), damage: value, heal: 0.0, absorb_dmg: 0.0}],
            &HashMap::new(), Some(c), None,
        )
    }

    #[test]
    fn overlay_totals_do_not_depend_on_actor_hash_order() {
        let root = crate::tests::resolve_test_resources().expect("offline resources");
        let cfg = yysls_config::AppConfigBundle::load(&root).unwrap();
        let render = |model: &mut CombatModel| {
            model.build_overlay_view(
                0.0, false, &HashMap::new(), &SchoolDisplayTracker::default(), None,
                &cfg.rdps_legacy, &cfg.scoped_catalog, &cfg.encounter_display_names, &cfg.schema_profiles,
            ).unwrap()
        };
        // Each small term carries half a unit in the last place of the largest.
        // Adding the largest first loses both fractions. Choose its hash slot
        // explicitly, so the regression never relies on the random map seed.
        let big = 67_108_864.0;
        let small = 1.0 + 1.0 / 134_217_728.0;
        let exact = big + (small + small);
        for first in 0..3 {
            let mut model = CombatModel::new();
            let players = ["b", "c", "a"].map(|id| CumulativeCounterActor {
                id_hash: id.to_string(), damage: small, heal: 0.0, absorb_dmg: 0.0,
            });
            assert!(model.ingest_statistic("s", "live", "2020-01-01T00:00:02Z", 1, 2.0,
                &players, &HashMap::new(), Some(&clock("2020-01-01T00:00:00Z")), None));
            let encounter = model.current.as_mut().unwrap();
            encounter.actors.values_mut().nth(first).unwrap().damage = big;
            let view = render(&mut model);
            assert_eq!(view.total_damage, exact);
            assert_eq!(view.total_dps, Some(exact / 2.0));
            assert_eq!(view.qi_damage, None);
            assert_eq!(view.actors[0].damage, big);
            assert!(view.actors[1].id < view.actors[2].id);
            for row in &view.actors {
                assert_eq!(row.damage_percent, Some(row.damage / exact * 100.0));
            }
            let encounter = model.current.as_mut().unwrap();
            encounter.qi_values = ["b", "a", "c"].map(|key| (key.to_string(), small)).into();
            *encounter.qi_values.values_mut().nth(first).unwrap() = big;
            let view = render(&mut model);
            assert_eq!(view.qi_damage, Some(exact));
            assert_eq!(view.qi_dps, Some(exact / 2.0));
            for a in model.current.as_mut().unwrap().actors.values_mut() {
                a.damage = 0.0;
            }
            let zero = render(&mut model);
            assert_eq!(zero.total_damage, 0.0);
            assert!(zero.actors.iter().all(|a| a.damage_percent.is_none()));
        }
    }

    #[test]
    fn displayed_time_carries_at_sixty_without_rounding_the_rate_input() {
        for (seconds, text) in [(22.1854248046875, "00:22.19"), (59.994, "00:59.99"),
            (59.999, "01:00.00"), (3599.999, "60:00.00"), (6000.01, "100:00.01")] {
            assert_eq!(duration_label(seconds), text);
        }
    }

    #[test]
    fn nested_clock_is_bound_to_session_and_ordered() {
        let mut old = json!({"source":{"sessionId":"s"}, "spaceHash":"space", "npcNo":1,
            "startObservedAt":"2020-01-01T00:00:00Z"});
        assert!(EncounterClock::from_record(&old, "s").is_some());
        assert!(EncounterClock::from_record(&JsonValue::Null, "s").is_none());
        assert!(EncounterClock::from_record(&old, "other").is_none());
        old["sessionId"] = json!("other");
        assert!(EncounterClock::from_record(&old, "other").is_none());
        old["sessionId"] = json!("s");
        old["endObservedAt"] = json!("2019-01-01T00:00:00Z");
        assert!(EncounterClock::from_record(&old, "s").is_none());
    }

    #[test]
    fn stale_counters_do_not_extend_an_ended_fight_and_new_clock_separates_same_npc() {
        let mut model = CombatModel::new();
        let mut a = clock("2020-01-01T00:00:00Z");
        assert!(ingest(&mut model, "2020-01-01T00:00:01Z", 12.0, 0.0, &a));
        a.end_observed_at = Some("2020-01-01T00:00:02Z".into());
        model.refresh_clock(&a);
        assert!(model.current.as_ref().unwrap().ended());
        assert!(ingest(&mut model, "2020-01-01T00:00:03Z", 12.0, 2.0, &a));
        let b = clock("2020-01-01T00:00:04Z");
        assert!(!ingest(&mut model, "2020-01-01T00:00:05Z", 12.0, 0.0, &b));
        assert!(ingest(&mut model, "2020-01-01T00:00:06Z", 15.0, 0.0, &b));
        assert_eq!(model.history.len(), 1);
        assert_eq!(model.history[0].authoritative_seconds, Some(2.0));
        assert_eq!(model.history[0].last_observed_at, "2020-01-01T00:00:03Z");
        assert!(model.current.as_ref().unwrap().encounter_clock.as_ref().unwrap().matches(&b));
    }
}
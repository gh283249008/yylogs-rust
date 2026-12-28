//! Boss HP bar feed, 愁铃客 dual split HP (left-real / right-fake), Boss Qi + 气竭 countdown
//! extension, and 0.1%-precision draggable phase markers matching:
//! - `app/boss-hp-feed.cjs`
//! - `app/boss-hp-split.cjs`
//! - `app/boss-qi.cjs`
//! - `app/boss-hp-markers.cjs`

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use yysls_config::encounters::{BossQiConfig, EncounterDisplayNamesConfig, ScopedCatalog};
use yysls_config::schema_profiles::SchemaProfilesCatalog;

use crate::attribution_stream::{difficulty_name, parse_rfc3339_ms, DifficultyBadge};
use crate::encounter_meta::{resolve_encounter_display_identity, resolve_scoped_identity};

pub const MAX_MARKERS: usize = 16;
pub const MIN_MARKER_PERCENT: f64 = 0.1;
pub const MAX_MARKER_PERCENT: f64 = 99.9;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BossHpMarker {
    pub id: String,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarkersDoc {
    schema_version: u32,
    markers: Vec<BossHpMarker>,
}

pub fn round_marker_percent(v: f64) -> Result<f64> {
    if !v.is_finite() {
        bail!("标记百分比必须是有效数字");
    }
    let clamped = v.clamp(MIN_MARKER_PERCENT, MAX_MARKER_PERCENT);
    Ok((clamped * 10.0).round() / 10.0)
}

pub fn normalize_markers(input: Vec<BossHpMarker>) -> Result<Vec<BossHpMarker>> {
    if input.len() > MAX_MARKERS {
        bail!("最多可添加 {MAX_MARKERS} 个压机制标记");
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(input.len());
    for m in input {
        if !seen.insert(m.id.clone()) {
            bail!("存在重复的标记 ID");
        }
        out.push(BossHpMarker {
            id: m.id,
            percent: round_marker_percent(m.percent)?,
        });
    }
    out.sort_by(|a, b| {
        b.percent
            .partial_cmp(&a.percent)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(out)
}

pub fn read_boss_hp_markers(data_dir: &Path) -> Vec<BossHpMarker> {
    let file = data_dir.join("boss-hp-markers.json");
    let Ok(raw) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<MarkersDoc>(raw.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    if doc.schema_version != 1 {
        return Vec::new();
    }
    normalize_markers(doc.markers).unwrap_or_default()
}

pub fn save_boss_hp_markers(data_dir: &Path, markers: Vec<BossHpMarker>) -> Result<Vec<BossHpMarker>> {
    let norm = normalize_markers(markers)?;
    std::fs::create_dir_all(data_dir)?;
    let file = data_dir.join("boss-hp-markers.json");
    let tmp = data_dir.join("boss-hp-markers.json.tmp");
    let doc = MarkersDoc {
        schema_version: 1,
        markers: norm.clone(),
    };
    std::fs::write(&tmp, serde_json::to_string_pretty(&doc)? + "\n")?;
    std::fs::rename(&tmp, &file)?;
    Ok(norm)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BossQiReading {
    pub current: f64,
    pub weak: bool,
    pub extra_ms: Option<i64>,
    pub remaining_tenths: Option<i64>,
}

#[derive(Debug, Clone)]
struct QiValState {
    current: f64,
    ordinal: u64,
    weak: bool,
    start_ms: Option<f64>,
}

#[derive(Debug, Clone)]
struct QiMarkInstance {
    at_ms: f64,
    stacks: Option<i64>,
}

#[derive(Debug, Clone)]
struct QiMarkActor {
    ordinal: u64,
    instances: HashMap<String, QiMarkInstance>,
}

pub struct BossQiTracker {
    cfg: BossQiConfig,
    values: HashMap<String, QiValState>,
    marks: HashMap<String, QiMarkActor>,
}

impl BossQiTracker {
    pub fn new(cfg: BossQiConfig) -> Self {
        Self {
            cfg,
            values: HashMap::new(),
            marks: HashMap::new(),
        }
    }

    pub fn invalidate(&mut self, actor: Option<&str>, ordinal: Option<u64>) {
        if actor.is_none() && ordinal.is_none_or(|o| o == 0) {
            self.values.clear();
            self.marks.clear();
            return;
        }
        let ord = ordinal.unwrap_or(0);
        match actor {
            Some(a) => {
                if self.values.get(a).is_some_and(|v| v.ordinal <= ord) {
                    self.values.remove(a);
                }
                if self.marks.get(a).is_some_and(|m| m.ordinal <= ord) {
                    self.marks.remove(a);
                }
            }
            None => {
                self.values.retain(|_, v| v.ordinal > ord);
                self.marks.retain(|_, m| m.ordinal > ord);
            }
        }
    }

    pub fn consume_resource(&mut self, event: &JsonValue) {
        let Some(actor) = event.get("targetActorHash").and_then(|v| v.as_str()) else {
            return;
        };
        let ord = event
            .get("transportRecordOrdinal")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if self.values.get(actor).is_some_and(|old| old.ordinal > ord) {
            return;
        }
        let current = event.get("currentQi").and_then(|v| v.as_f64());
        let Some(cur) = current.filter(|&v| v.is_finite() && v >= 0.0) else {
            self.invalidate(Some(actor), Some(ord));
            return;
        };
        let initial = event.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);
        let weak = cur == 0.0
            && event.get("weak").and_then(|v| v.as_bool()) == Some(true)
            && !initial;
        let old = self.values.get(actor);
        let start_ms = if weak && old.is_some_and(|o| o.weak) {
            old.and_then(|o| o.start_ms)
        } else {
            event
                .get("observedAt")
                .and_then(|v| v.as_str())
                .and_then(parse_rfc3339_ms)
        };
        self.values.insert(
            actor.to_string(),
            QiValState {
                current: cur,
                ordinal: ord,
                weak,
                start_ms,
            },
        );
    }

    pub fn consume_monitor(&mut self, event: &JsonValue) {
        let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let actor = event.get("targetActorHash").and_then(|v| v.as_str());
        let ord = event.get("transportRecordOrdinal").and_then(|v| v.as_u64());
        let bag = event.get("bag").and_then(|v| v.as_str());

        if kind == "monitor_invalidate" {
            if bag.is_some() && bag != Some("ac_buffs") {
                return;
            }
            if event.get("reason").and_then(|v| v.as_str()) == Some("bag_snapshot") {
                if let Some(a) = actor {
                    self.marks.remove(a);
                }
            } else {
                self.invalidate(actor, ord);
            }
            return;
        }

        let (Some(actor), Some(inst_id)) = (
            actor,
            event.get("buffInstanceHash").and_then(|v| v.as_str()),
        ) else {
            return;
        };
        if bag != Some("ac_buffs")
            || event.get("targetClass").and_then(|v| v.as_str()) != Some("Npc")
        {
            return;
        }
        let Some(buff_no) = event.get("buffNo").and_then(|v| v.as_i64()) else {
            return;
        };
        let Some(&max_stacks) = self.cfg.max_stacks_by_buff.get(&buff_no.to_string()) else {
            return;
        };
        let ord_val = ord.unwrap_or(0);
        if self
            .marks
            .get(actor)
            .is_some_and(|prev| prev.ordinal > ord_val)
        {
            return;
        }
        let entry = self
            .marks
            .entry(actor.to_string())
            .or_insert_with(|| QiMarkActor {
                ordinal: ord_val,
                instances: HashMap::new(),
            });
        entry.ordinal = ord_val;
        if kind == "remove_candidate" {
            entry.instances.remove(inst_id);
        } else if matches!(
            kind,
            "apply_candidate" | "snapshot" | "update" | "field_patch"
        ) {
            if kind == "field_patch"
                && event
                    .get("changes")
                    .and_then(|c| c.get("charge_level"))
                    .is_none()
            {
                return;
            }
            let stacks = event
                .get("charge_level")
                .and_then(|v| v.as_i64())
                .filter(|&s| s >= 0 && s <= max_stacks);
            let at_ms = event
                .get("observedAt")
                .and_then(|v| v.as_str())
                .and_then(parse_rfc3339_ms)
                .unwrap_or(0.0);
            entry
                .instances
                .insert(inst_id.to_string(), QiMarkInstance { at_ms, stacks });
        }
        if entry.instances.is_empty() {
            self.marks.remove(actor);
        }
    }

    pub fn read(&self, actor: &str, in_battle: bool, now_ms: f64) -> Option<BossQiReading> {
        let val = self.values.get(actor)?;
        if val.current > 0.0 {
            return Some(BossQiReading {
                current: val.current,
                weak: false,
                extra_ms: None,
                remaining_tenths: None,
            });
        }
        if !in_battle || !val.weak {
            return None;
        }
        let weak_plain = BossQiReading {
            current: 0.0,
            weak: true,
            extra_ms: None,
            remaining_tenths: None,
        };
        let Some(start) = val.start_ms.filter(|&s| s.is_finite() && now_ms >= s) else {
            return Some(weak_plain);
        };
        let marks: Vec<&QiMarkInstance> = self
            .marks
            .get(actor)
            .map(|m| {
                m.instances
                    .values()
                    .filter(|inst| inst.at_ms >= start && inst.at_ms <= now_ms)
                    .collect()
            })
            .unwrap_or_default();
        if marks.len() > 1 || marks.first().is_some_and(|m| m.stacks.is_none()) {
            return Some(weak_plain);
        }
        let extra_ms = marks.first().and_then(|m| m.stacks).unwrap_or(0)
            * self.cfg.extension_ms_per_stack;
        let remaining = (self.cfg.base_ms + extra_ms) as f64 - (now_ms - start);
        if remaining <= 0.0 {
            return Some(weak_plain);
        }
        Some(BossQiReading {
            current: 0.0,
            weak: true,
            extra_ms: Some(extra_ms),
            remaining_tenths: Some((remaining / 100.0).ceil() as i64),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HpBarReading {
    pub boss_actor_hash: String,
    pub hp: f64,
    pub hp_max: f64,
    pub percent: f64,
    pub observed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SplitHpReading {
    pub real: Option<HpBarReading>,
    pub fake: Option<HpBarReading>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BossHpSnapshot {
    pub active: bool,
    pub status: String, // "in-battle" | "standby" | "waiting-boss" | "interrupted"
    pub boss_actor_hash: Option<String>,
    pub boss_name: Option<String>,
    pub hp: Option<f64>,
    pub hp_max: Option<f64>,
    pub percent: Option<f64>,
    pub split: Option<SplitHpReading>,
    pub qi: Option<BossQiReading>,
}

#[derive(Debug, Clone)]
struct SpaceHpState {
    space_hash: String,
    dungeon_sid: Option<i64>,
    dungeon_game_id: Option<i64>,
    npcs: Vec<JsonValue>,
    preset: Option<u32>,
    boss_battle_seen: bool,
    battle_active: bool,
    dungeon_completed: bool,
    last_ordinal: u64,
}

impl SpaceHpState {
    fn to_context_json(&self) -> JsonValue {
        json!({
            "kind": "encounter-identity",
            "spaceHash": self.space_hash,
            "dungeonSid": self.dungeon_sid,
            "dungeonGameId": self.dungeon_game_id,
            "npcs": self.npcs,
            "preset": self.preset
        })
    }
}

#[derive(Debug, Clone)]
struct ActorHpState {
    hp: Option<f64>,
    hp_max: Option<f64>,
    in_aoi: bool,
    last_ordinal: u64,
    observed_at: Option<String>,
}

pub struct BossHpFeed {
    session_id: Option<String>,
    spaces: HashMap<String, SpaceHpState>,
    current_space_hash: Option<String>,
    actors: HashMap<String, ActorHpState>,
    qi: BossQiTracker,
    interrupted: bool,
}

impl BossHpFeed {
    pub fn new(qi_cfg: BossQiConfig) -> Self {
        Self {
            session_id: None,
            spaces: HashMap::new(),
            current_space_hash: None,
            actors: HashMap::new(),
            qi: BossQiTracker::new(qi_cfg),
            interrupted: false,
        }
    }

    pub fn reset(&mut self) {
        self.session_id = None;
        self.spaces.clear();
        self.current_space_hash = None;
        self.actors.clear();
        self.qi.invalidate(None, None);
        self.interrupted = false;
    }

    fn accept_session(&mut self, sid: Option<&str>) {
        if let Some(s) = sid {
            if self.session_id.as_deref().is_some_and(|cur| cur != s) {
                self.reset();
            }
            self.session_id = Some(s.to_string());
        }
    }

    fn ensure_space(&mut self, sh: &str) -> &mut SpaceHpState {
        self.spaces
            .entry(sh.to_string())
            .or_insert_with(|| SpaceHpState {
                space_hash: sh.to_string(),
                dungeon_sid: None,
                dungeon_game_id: None,
                npcs: Vec::new(),
                preset: None,
                boss_battle_seen: false,
                battle_active: false,
                dungeon_completed: false,
                last_ordinal: 0,
            })
    }

    fn apply_ctx(sp: &mut SpaceHpState, ctx: &JsonValue, ord: Option<u64>) {
        if let Some(v) = ctx.get("dungeonSid").and_then(|x| x.as_i64()) {
            sp.dungeon_sid = Some(v);
        }
        if let Some(v) = ctx.get("dungeonGameId").and_then(|x| x.as_i64()) {
            sp.dungeon_game_id = Some(v);
        }
        if let Some(arr) = ctx.get("npcs").and_then(|x| x.as_array()) {
            sp.npcs = arr.clone();
        }
        if let Some(p) = ctx.get("preset").and_then(|x| x.as_u64()) {
            sp.preset = Some(p as u32);
        }
        if let Some(o) = ord {
            if o > sp.last_ordinal {
                sp.last_ordinal = o;
            }
        }
    }

    pub fn consume_encounter(&mut self, event: &JsonValue, session_id: Option<&str>) {
        self.accept_session(session_id);
        let ord = event.get("transportRecordOrdinal").and_then(|v| v.as_u64());
        let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if kind == "target-qi-state" {
            self.qi.consume_resource(event);
            return;
        }
        let Some(sh) = event.get("spaceHash").and_then(|v| v.as_str()) else {
            return;
        };
        if kind == "encounter-identity" {
            let sp = self.ensure_space(sh);
            Self::apply_ctx(sp, event, ord);
        } else if kind == "boss-battle-state" {
            let active = event.get("active").and_then(|v| v.as_bool()).unwrap_or(false);
            let old_npcs_to_inv: Vec<String> = self
                .spaces
                .get(sh)
                .filter(|sp| !active && sp.battle_active)
                .map(|sp| {
                    sp.npcs
                        .iter()
                        .filter_map(|n| n.get("actorHash").and_then(|v| v.as_str()).map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            for ah in old_npcs_to_inv {
                self.qi.invalidate(Some(&ah), ord);
            }
            let sp = self.ensure_space(sh);
            sp.boss_battle_seen = true;
            sp.battle_active = active;
            if active {
                sp.dungeon_completed = false;
            }
            if let Some(ctx) = event.get("identityContext") {
                Self::apply_ctx(sp, ctx, ord);
            } else if let Some(o) = ord {
                sp.last_ordinal = sp.last_ordinal.max(o);
            }
            self.current_space_hash = Some(sh.to_string());
            self.interrupted = false;
        } else if kind == "dungeon-completed" {
            let sp = self.ensure_space(sh);
            sp.dungeon_completed = true;
            if let Some(ctx) = event.get("identityContext") {
                Self::apply_ctx(sp, ctx, ord);
            }
        }
    }

    pub fn consume_attribute(&mut self, event: &JsonValue, session_id: Option<&str>) {
        self.accept_session(session_id);
        let status = event.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let target = event.get("targetActorHash").and_then(|v| v.as_str());
        let ord = event.get("transportRecordOrdinal").and_then(|v| v.as_u64());
        if status == "invalidated" {
            let reason = event.get("reason").and_then(|v| v.as_str()).unwrap_or("");
            if reason == "transport_gap"
                || reason == "guid_rebound"
                || reason.starts_with("observed_aoi_")
            {
                self.qi.invalidate(target, ord);
            }
            let Some(actor) = target else {
                self.actors.clear();
                if reason == "transport_gap" {
                    if let Some(go) = ord {
                        self.spaces.retain(|_, sp| sp.last_ordinal > go);
                        if self
                            .current_space_hash
                            .as_ref()
                            .is_some_and(|sh| !self.spaces.contains_key(sh))
                        {
                            self.current_space_hash = None;
                        }
                    } else {
                        self.spaces.clear();
                        self.current_space_hash = None;
                    }
                    self.interrupted = true;
                }
                return;
            };
            if let Some(st) = self.actors.get_mut(actor) {
                st.hp = None;
                st.hp_max = None;
                if reason.starts_with("observed_aoi_") || reason == "guid_rebound" {
                    st.in_aoi = false;
                }
            }
            return;
        }

        let attr = event.get("attribute").and_then(|v| v.as_str()).unwrap_or("");
        if attr != "HP" && attr != "HP_MAX" {
            return;
        }
        let Some(actor) = target else {
            return;
        };
        if let Some(tc) = event.get("targetClass").and_then(|v| v.as_str()) {
            if tc != "Npc" {
                return;
            }
        }
        let st = self
            .actors
            .entry(actor.to_string())
            .or_insert_with(|| ActorHpState {
                hp: None,
                hp_max: None,
                in_aoi: true,
                last_ordinal: 0,
                observed_at: None,
            });
        if status == "decoded-observation" {
            if let Some(val) = event
                .get("value")
                .and_then(|v| v.as_f64())
                .filter(|&v| v.is_finite() && v >= 0.0)
            {
                st.in_aoi = true;
                if attr == "HP" {
                    st.hp = Some(val);
                } else {
                    st.hp_max = Some(val);
                }
                if let Some(o) = ord {
                    st.last_ordinal = o;
                }
                if let Some(obs) = event.get("observedAt").and_then(|v| v.as_str()) {
                    st.observed_at = Some(obs.to_string());
                }
                self.interrupted = false;
                return;
            }
        }
        if attr == "HP" {
            st.hp = None;
        } else {
            st.hp_max = None;
        }
    }

    pub fn consume_monitor(&mut self, event: &JsonValue, session_id: Option<&str>) {
        self.accept_session(session_id);
        self.qi.consume_monitor(event);
        if event.get("kind").and_then(|v| v.as_str()) == Some("monitor_invalidate")
            && event.get("targetActorHash").is_none_or(|v| v.is_null())
        {
            let reason = event.get("reason").and_then(|v| v.as_str()).unwrap_or("");
            if reason == "session_end" {
                self.actors.clear();
                self.spaces.clear();
                self.current_space_hash = None;
                self.interrupted = true;
            }
        }
    }

    fn pick_best_actor(&self, actor_hashes: &[String]) -> Option<HpBarReading> {
        let mut best: Option<(&str, &ActorHpState)> = None;
        for h in actor_hashes {
            let Some(st) = self.actors.get(h) else {
                continue;
            };
            let (Some(hp), Some(hp_max)) = (st.hp, st.hp_max) else {
                continue;
            };
            if !st.in_aoi || hp_max <= 0.0 {
                continue;
            }
            let take = match best {
                None => true,
                Some((_, bst)) => {
                    let cur_alive = hp > 0.0;
                    let best_alive = bst.hp.unwrap_or(0.0) > 0.0;
                    if cur_alive != best_alive {
                        cur_alive
                    } else {
                        st.last_ordinal >= bst.last_ordinal
                    }
                }
            };
            if take {
                best = Some((h.as_str(), st));
            }
        }
        best.map(|(h, st)| {
            let hp_max = st.hp_max.unwrap();
            let val = st.hp.unwrap().clamp(0.0, hp_max);
            HpBarReading {
                boss_actor_hash: h.to_string(),
                hp: val,
                hp_max,
                percent: val / hp_max * 100.0,
                observed_at: st.observed_at.clone(),
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn poll(
        &mut self,
        disconnected: bool,
        stat_npc_no: Option<i64>,
        game_data_manifest_sha: Option<&str>,
        scoped: &ScopedCatalog,
        display_cfg: &EncounterDisplayNamesConfig,
        schemas: &SchemaProfilesCatalog,
        now_ms: f64,
    ) -> BossHpSnapshot {
        let inactive = |status: &str| BossHpSnapshot {
            active: false,
            status: status.into(),
            boss_actor_hash: None,
            boss_name: None,
            hp: None,
            hp_max: None,
            percent: None,
            split: None,
            qi: None,
        };
        if disconnected {
            self.qi.invalidate(None, None);
            self.interrupted = true;
            return inactive("interrupted");
        }
        let Some(ref sh) = self.current_space_hash else {
            return inactive(if self.interrupted {
                "interrupted"
            } else {
                "waiting-boss"
            });
        };
        let Some(space) = self.spaces.get(sh) else {
            return inactive(if self.interrupted {
                "interrupted"
            } else {
                "waiting-boss"
            });
        };
        if !space.boss_battle_seen || space.dungeon_completed {
            return inactive(if self.interrupted {
                "interrupted"
            } else {
                "waiting-boss"
            });
        }

        let ctx_json = space.to_context_json();
        let valid_presets = schemas.valid_presets();

        // Check 愁铃客 dual split-HP rule first (scoped + version-bound display)
        let split_pair: Option<(String, String, Option<HpBarReading>, Option<HpBarReading>)> = (|| {
            if let Some(rule) = display_cfg.split_hp.iter().find(|r| {
                space.dungeon_sid == Some(r.dungeon_sid)
                    && space.dungeon_game_id == Some(r.dungeon_game_id)
                    && stat_npc_no.is_none_or(|n| n == r.statistic_npc_no)
            }) {
                let id = resolve_scoped_identity(
                    scoped,
                    &valid_presets,
                    &ctx_json,
                    rule.statistic_npc_no,
                )?;
                let main = id.boss_actor_hash?;
                let peers: Vec<String> = space
                    .npcs
                    .iter()
                    .filter_map(|n| {
                        let ah = n.get("actorHash")?.as_str()?;
                        if ah == main {
                            return None;
                        }
                        let ok = n.get("npcTemplateNo").and_then(|v| v.as_i64())
                            == Some(rule.fake.npc_template_no)
                            && n.get("customValueId").and_then(|v| v.as_i64())
                                == Some(rule.fake.custom_value_id)
                            && n.get("serialId").and_then(|v| v.as_i64())
                                == Some(rule.fake.serial_id)
                            && n.get("dungeonSerialId").and_then(|v| v.as_i64())
                                == Some(rule.fake.dungeon_serial_id);
                        ok.then(|| ah.to_string())
                    })
                    .collect();
                let real = self.pick_best_actor(std::slice::from_ref(&main));
                let fake = if space.battle_active && peers.len() == 1 {
                    self.pick_best_actor(&peers)
                } else {
                    None
                };
                return Some((id.boss_name, main, real, fake));
            }

            // Version-bound display splitPeer check
            let hash = game_data_manifest_sha?;
            let prof = display_cfg.profiles.get(hash)?;
            let rows: Vec<_> = prof
                .entries
                .iter()
                .filter(|e| {
                    e.split_peer.is_some()
                        && space.dungeon_sid == Some(e.match_tuple.dungeon_sid)
                        && space.dungeon_game_id == Some(e.match_tuple.dungeon_game_id)
                        && stat_npc_no.is_none_or(|n| n == e.match_tuple.statistic_npc_no)
                })
                .collect();
            if rows.len() != 1 {
                return None;
            }
            let e = rows[0];
            let peer = e.split_peer.as_ref()?;
            let disp = resolve_encounter_display_identity(
                scoped,
                display_cfg,
                schemas,
                &ctx_json,
                e.match_tuple.statistic_npc_no,
                Some(hash),
            )?;
            let main = disp.display_actor_hash?;
            let peers: Vec<String> = space
                .npcs
                .iter()
                .filter_map(|n| {
                    let ah = n.get("actorHash")?.as_str()?;
                    if ah == main {
                        return None;
                    }
                    let ok = n.get("npcTemplateNo").and_then(|v| v.as_i64())
                        == Some(peer.npc_template_no)
                        && n.get("customValueId").and_then(|v| v.as_i64())
                            == Some(peer.custom_value_id)
                        && n.get("serialId").and_then(|v| v.as_i64()) == Some(peer.serial_id)
                        && n.get("dungeonSerialId").and_then(|v| v.as_i64())
                            == Some(peer.dungeon_serial_id);
                    ok.then(|| ah.to_string())
                })
                .collect();
            let real = self.pick_best_actor(std::slice::from_ref(&main));
            let fake = if space.battle_active && peers.len() == 1 {
                self.pick_best_actor(&peers)
            } else {
                None
            };
            Some((disp.boss_name, main, real, fake))
        })();

        if let Some((bname, main_hash, real, fake)) = split_pair {
            if real.is_none() && fake.is_none() {
                return inactive("waiting-boss");
            }
            let primary_hp = real.as_ref().map(|r| r.hp);
            if !space.battle_active && !primary_hp.is_some_and(|h| h > 0.0) {
                return inactive("waiting-boss");
            }
            let qi = if primary_hp.is_some_and(|h| h > 0.0) {
                self.qi.read(&main_hash, space.battle_active, now_ms)
            } else {
                None
            };
            return BossHpSnapshot {
                active: true,
                status: if space.battle_active {
                    "in-battle".into()
                } else {
                    "standby".into()
                },
                boss_actor_hash: Some(main_hash),
                boss_name: Some(bname),
                hp: real.as_ref().map(|r| r.hp),
                hp_max: real.as_ref().map(|r| r.hp_max),
                percent: real.as_ref().map(|r| r.percent),
                split: Some(SplitHpReading { real, fake }),
                qi,
            };
        }

        // Standard single-Boss selection (exact statistic match -> pre-pull catalog -> max-HP NPC fallback)
        let mut selected: Option<HpBarReading> = None;
        let mut boss_name: Option<String> = None;

        if let Some(snpc) = stat_npc_no {
            if let Some(exact) = resolve_encounter_display_identity(
                scoped,
                display_cfg,
                schemas,
                &ctx_json,
                snpc,
                game_data_manifest_sha,
            ) {
                if let Some(ah) = exact.boss_actor_hash.or(exact.display_actor_hash) {
                    if let Some(bar) = self.pick_best_actor(&[ah]) {
                        selected = Some(bar);
                        boss_name = Some(exact.boss_name);
                    }
                }
            }
        }

        if selected.is_none() && space.preset.is_some_and(|p| valid_presets.contains(&p)) {
            let mut matched_actors = Vec::new();
            let mut matched_names = HashSet::new();
            for entry in &scoped.entries {
                let m = &entry.match_tuple;
                if space.dungeon_sid != Some(m.dungeon_sid)
                    || space.dungeon_game_id != Some(m.dungeon_game_id)
                {
                    continue;
                }
                for npc in &space.npcs {
                    let ok = npc.get("npcTemplateNo").and_then(|v| v.as_i64())
                        == Some(m.npc_template_no)
                        && npc.get("customValueId").and_then(|v| v.as_i64()) == m.custom_value_id
                        && npc.get("serialId").and_then(|v| v.as_i64()) == Some(m.serial_id)
                        && npc.get("dungeonSerialId").and_then(|v| v.as_i64())
                            == Some(m.dungeon_serial_id);
                    if ok {
                        if let Some(ah) = npc.get("actorHash").and_then(|v| v.as_str()) {
                            matched_actors.push(ah.to_string());
                            matched_names.insert(entry.boss_name.clone());
                        }
                    }
                }
            }
            if matched_actors.is_empty() {
                if let Some(prof) = game_data_manifest_sha.and_then(|h| display_cfg.profiles.get(h))
                {
                    for entry in &prof.entries {
                        let m = &entry.match_tuple;
                        if space.dungeon_sid != Some(m.dungeon_sid)
                            || space.dungeon_game_id != Some(m.dungeon_game_id)
                        {
                            continue;
                        }
                        for npc in &space.npcs {
                            let cv_ok = match m.custom_value_id {
                                None => npc.get("customValueId").is_none(),
                                Some(cv) => {
                                    npc.get("customValueId").and_then(|v| v.as_i64()) == Some(cv)
                                }
                            };
                            let ok = cv_ok
                                && npc.get("npcTemplateNo").and_then(|v| v.as_i64())
                                    == Some(m.npc_template_no)
                                && npc.get("serialId").and_then(|v| v.as_i64())
                                    == Some(m.serial_id)
                                && npc.get("dungeonSerialId").and_then(|v| v.as_i64())
                                    == Some(m.dungeon_serial_id);
                            if ok {
                                if let Some(ah) = npc.get("actorHash").and_then(|v| v.as_str()) {
                                    matched_actors.push(ah.to_string());
                                    let bname = match &entry.difficulty {
                                        Some(d) => difficulty_name(
                                            Some(&entry.boss_name),
                                            &DifficultyBadge {
                                                mode: d.mode.clone(),
                                                basis: d.basis.clone(),
                                                buff_no: d.buff_no,
                                            },
                                        ),
                                        None => entry.boss_name.clone(),
                                    };
                                    matched_names.insert(bname);
                                }
                            }
                        }
                    }
                }
            }
            if !matched_actors.is_empty() && matched_names.len() == 1 {
                if let Some(bar) = self.pick_best_actor(&matched_actors) {
                    selected = Some(bar);
                    boss_name = matched_names.into_iter().next();
                }
            }
        }

        if selected.is_none() && space.dungeon_sid.is_some_and(|d| d > 0) {
            let mut cands: Vec<(&str, &ActorHpState, i64)> = Vec::new();
            for npc in &space.npcs {
                let Some(dser) = npc
                    .get("dungeonSerialId")
                    .and_then(|v| v.as_i64())
                    .filter(|&v| v > 0)
                else {
                    continue;
                };
                let Some(ah) = npc.get("actorHash").and_then(|v| v.as_str()) else {
                    continue;
                };
                if let Some(st) = self.actors.get(ah) {
                    if st.in_aoi
                        && st.hp.is_some()
                        && st.hp_max.is_some_and(|m| m > 100.0)
                    {
                        cands.push((ah, st, dser));
                    }
                }
            }
            cands.sort_by(|a, b| {
                let aa = a.1.hp.unwrap_or(0.0) > 0.0;
                let ba = b.1.hp.unwrap_or(0.0) > 0.0;
                ba.cmp(&aa)
                    .then_with(|| {
                        b.1.hp_max
                            .unwrap_or(0.0)
                            .partial_cmp(&a.1.hp_max.unwrap_or(0.0))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| b.1.last_ordinal.cmp(&a.1.last_ordinal))
            });
            if let Some((ah, _, _)) = cands.first() {
                selected = self.pick_best_actor(&[(*ah).to_string()]);
            }
        }

        let Some(bar) = selected else {
            return inactive("waiting-boss");
        };
        if bar.hp <= 0.0 && !space.battle_active {
            return inactive("waiting-boss");
        }
        let qi = if bar.hp > 0.0 {
            self.qi.read(&bar.boss_actor_hash, space.battle_active, now_ms)
        } else {
            None
        };
        BossHpSnapshot {
            active: true,
            status: if space.battle_active {
                "in-battle".into()
            } else {
                "standby".into()
            },
            boss_actor_hash: Some(bar.boss_actor_hash),
            boss_name,
            hp: Some(bar.hp),
            hp_max: Some(bar.hp_max),
            percent: Some(bar.percent),
            split: None,
            qi,
        }
    }
}

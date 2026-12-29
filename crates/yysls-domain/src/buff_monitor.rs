//! Buff Monitor state feed, 四时无常 30s cooldown estimates, and `monitor-targets.json`
//! / `monitor-list.json` / `monitor-buffs.json` selection persistence matching:
//! - `app/buff-monitor-feed.cjs`
//! - `app/buff-cooldown-estimates.cjs`
//! - `app/buff-selection.cjs`

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use yysls_config::overlay::{CooldownEstimateRule, MonitorBuffNamesConfig, OverlayBuffsConfig};
use yysls_config::rdps_policy::RdpsDisplayConfig;

use crate::attribution_stream::parse_rfc3339_ms;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorSelectionItem {
    pub key: String,
    #[serde(default = "default_target_self")]
    pub target: String, // "self" | "boss"
}

fn default_target_self() -> String {
    "self".into()
}

#[derive(Debug, Clone)]
pub struct ResolvedMonitorSpec {
    pub monitor_key: String,
    pub slot: String,
    pub name: String,
    pub variant: String,
    pub max_stacks: Option<i64>,
    pub requires_resource_success: bool,
    pub order: usize,
    pub target: String,
}

/// Builds the active buff-ID -> monitor specs dictionary matching `app/buff-selection.cjs`.
pub fn build_monitor_definitions(
    selection: &[MonitorSelectionItem],
    overlay_buffs: &OverlayBuffsConfig,
    buff_names: &MonitorBuffNamesConfig,
    v49_display: Option<&RdpsDisplayConfig>,
    is_current_v49: bool,
) -> Result<HashMap<i64, Vec<ResolvedMonitorSpec>>> {
    let mut group_slots: HashMap<String, String> = HashMap::new();
    for slot in &overlay_buffs.slots {
        if let Some(spec) = overlay_buffs.buffs.values().find(|s| &s.slot == slot) {
            group_slots.insert(format!("group:{slot}"), spec.name.clone());
        }
    }

    // Active specs merge base overlay-buffs + v49 monitorExtras
    struct BaseSpec {
        slot: String,
        name: String,
        variant: String,
        max_stacks: Option<i64>,
        requires_resource_success: bool,
    }
    let mut active: HashMap<String, BaseSpec> = HashMap::new();
    for (id, s) in &overlay_buffs.buffs {
        active.insert(
            id.clone(),
            BaseSpec {
                slot: s.slot.clone(),
                name: s.name.clone(),
                variant: s.variant.clone(),
                max_stacks: s.max_stacks,
                requires_resource_success: s.requires_resource_success.unwrap_or(false),
            },
        );
    }
    if is_current_v49 {
        if let Some(disp) = v49_display {
            for (id, s) in &disp.monitor_extras {
                active.insert(
                    id.clone(),
                    BaseSpec {
                        slot: s.slot.clone(),
                        name: s.name.clone(),
                        variant: s.variant.clone(),
                        max_stacks: s.max_stacks,
                        requires_resource_success: s.requires_resource_success.unwrap_or(false),
                    },
                );
            }
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut result: HashMap<i64, Vec<ResolvedMonitorSpec>> = HashMap::new();

    let put = |map: &mut HashMap<i64, Vec<ResolvedMonitorSpec>>, id: i64, spec: ResolvedMonitorSpec| {
        let entry = map.entry(id).or_default();
        entry.retain(|r| r.target != spec.target);
        entry.push(spec);
    };

    for (order, item) in selection.iter().enumerate() {
        if item.target != "self" && item.target != "boss" {
            bail!("请选择自身 Buff 或 Boss Debuff");
        }
        let is_group = group_slots.contains_key(&item.key);
        let is_numeric_id = !item.key.is_empty()
            && item.key.len() <= 10
            && !item.key.starts_with('0')
            && item.key.bytes().all(|b| b.is_ascii_digit());
        if !is_group && !is_numeric_id {
            bail!("请输入有效状态 ID");
        }
        let monitor_key = if item.target == "boss" {
            format!("boss:{}", item.key)
        } else {
            item.key.clone()
        };
        if !seen.insert(monitor_key.clone()) {
            bail!("同一对象的状态只能添加一次");
        }
        if is_group {
            for (id_str, spec) in &active {
                if format!("group:{}", spec.slot) == item.key {
                    if let Ok(id) = id_str.parse::<i64>() {
                        put(
                            &mut result,
                            id,
                            ResolvedMonitorSpec {
                                monitor_key: monitor_key.clone(),
                                slot: spec.slot.clone(),
                                name: spec.name.clone(),
                                variant: spec.variant.clone(),
                                max_stacks: spec.max_stacks,
                                requires_resource_success: spec.requires_resource_success,
                                order,
                                target: item.target.clone(),
                            },
                        );
                    }
                }
            }
        }
    }

    for (order, item) in selection.iter().enumerate() {
        if group_slots.contains_key(&item.key) {
            continue;
        }
        let id: i64 = item.key.parse()?;
        let monitor_key = if item.target == "boss" {
            format!("boss:{}", item.key)
        } else {
            item.key.clone()
        };
        let spec = if let Some(s) = active.get(&item.key) {
            ResolvedMonitorSpec {
                monitor_key,
                slot: s.slot.clone(),
                name: s.name.clone(),
                variant: s.variant.clone(),
                max_stacks: s.max_stacks,
                requires_resource_success: s.requires_resource_success,
                order,
                target: item.target.clone(),
            }
        } else {
            let label = if is_current_v49 {
                v49_display.and_then(|d| d.buff_names.get(&item.key).cloned())
            } else {
                None
            }
            .or_else(|| buff_names.names.get(&item.key).cloned())
            .unwrap_or_else(|| format!("ID {}", item.key));
            ResolvedMonitorSpec {
                monitor_key,
                slot: "custom".into(),
                name: label,
                variant: String::new(),
                max_stacks: None,
                requires_resource_success: false,
                order,
                target: item.target.clone(),
            }
        };
        put(&mut result, id, spec);
    }

    Ok(result)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuffGroupEntry {
    pub key: String,
    pub name: String,
    pub ids: Vec<String>,
}

/// Builds display-name folded buff groups matching `0.5.12/resources/app/buff-groups.cjs`:
/// - Built-in slots (`group:shuogu`, `group:lin`, `group:bengjie`, `group:xueji`) keep their canonical group keys.
/// - All buff IDs sharing the same display name (including v49 `monitorExtras` & `buffNames`) are folded under one group.
pub fn build_buff_groups(
    overlay_buffs: &OverlayBuffsConfig,
    buff_names: &MonitorBuffNamesConfig,
    v49_display: Option<&RdpsDisplayConfig>,
    is_current_v49: bool,
) -> Vec<BuffGroupEntry> {
    let mut by_name: HashMap<String, BuffGroupEntry> = HashMap::new();
    for slot in &overlay_buffs.slots {
        if let Some(spec) = overlay_buffs.buffs.values().find(|s| &s.slot == slot) {
            by_name.entry(spec.name.clone()).or_insert_with(|| BuffGroupEntry {
                key: format!("group:{slot}"),
                name: spec.name.clone(),
                ids: Vec::new(),
            });
        }
    }

    let mut merged_names: HashMap<String, String> = buff_names.names.clone();
    if is_current_v49 {
        if let Some(disp) = v49_display {
            for (id, name) in &disp.buff_names {
                merged_names.insert(id.clone(), name.clone());
            }
        }
    }

    let mut buff_label: HashMap<String, String> = HashMap::new();
    for (id, spec) in &overlay_buffs.buffs {
        buff_label.insert(id.clone(), spec.name.clone());
    }
    if is_current_v49 {
        if let Some(disp) = v49_display {
            for (id, spec) in &disp.monitor_extras {
                buff_label.insert(id.clone(), spec.name.clone());
            }
        }
    }

    let mut all_ids: Vec<String> = merged_names
        .keys()
        .chain(buff_label.keys())
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    all_ids.sort();

    for id in all_ids {
        let Some(name) = buff_label.get(&id).or_else(|| merged_names.get(&id)) else {
            continue;
        };
        if name.trim().is_empty() {
            continue;
        }
        let entry = by_name
            .entry(name.clone())
            .or_insert_with(|| BuffGroupEntry {
                key: id.clone(),
                name: name.clone(),
                ids: Vec::new(),
            });
        if !entry.ids.contains(&id) {
            entry.ids.push(id);
        }
    }

    let mut list: Vec<BuffGroupEntry> = by_name.into_values().collect();
    for g in &mut list {
        g.ids.sort();
    }
    list.sort_by(|a, b| a.name.cmp(&b.name));
    list
}

/// Compacts a user selection to canonical group keys (e.g. `200216` -> `group:shuogu`) and
/// deduplicates per `(target, canonical_key)` matching `buff-groups.cjs::compact`.
pub fn compact_monitor_selection(
    selection: &[MonitorSelectionItem],
    groups: &[BuffGroupEntry],
) -> Vec<MonitorSelectionItem> {
    let mut by_key: HashMap<&str, &str> = HashMap::new();
    for g in groups {
        by_key.insert(g.key.as_str(), g.key.as_str());
        for id in &g.ids {
            by_key.insert(id.as_str(), g.key.as_str());
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for item in selection {
        let canonical_key = by_key
            .get(item.key.as_str())
            .copied()
            .unwrap_or(item.key.as_str())
            .to_string();
        let target = if item.target == "boss" { "boss" } else { "self" }.to_string();
        let encoded = if target == "boss" {
            format!("boss:{canonical_key}")
        } else {
            canonical_key.clone()
        };
        if seen.insert(encoded) {
            out.push(MonitorSelectionItem {
                key: canonical_key,
                target,
            });
        }
    }
    out
}

/// Expands display-name grouped selections to all member buff IDs while preserving a single shared
/// `monitor_key` and `order` per selected group, matching `0.5.12/resources/app/buff-groups.cjs::definitions`.
pub fn build_grouped_monitor_definitions(
    selection: &[MonitorSelectionItem],
    overlay_buffs: &OverlayBuffsConfig,
    buff_names: &MonitorBuffNamesConfig,
    v49_display: Option<&RdpsDisplayConfig>,
    is_current_v49: bool,
) -> Result<HashMap<i64, Vec<ResolvedMonitorSpec>>> {
    let groups = build_buff_groups(overlay_buffs, buff_names, v49_display, is_current_v49);
    let mut by_key: HashMap<&str, &BuffGroupEntry> = HashMap::new();
    for g in &groups {
        by_key.insert(g.key.as_str(), g);
        for id in &g.ids {
            by_key.insert(id.as_str(), g);
        }
    }
    let compacted = compact_monitor_selection(selection, &groups);
    let mut expanded: Vec<MonitorSelectionItem> = Vec::new();
    let mut display_map: HashMap<String, (String, usize)> = HashMap::new();
    let mut seen_expanded: HashSet<String> = HashSet::new();

    for (order, item) in compacted.iter().enumerate() {
        let monitor_key = if item.target == "boss" {
            format!("boss:{}", item.key)
        } else {
            item.key.clone()
        };
        let member_ids: Vec<String> = by_key
            .get(item.key.as_str())
            .map(|g| g.ids.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![item.key.clone()]);
        for id in member_ids {
            let exact_mk = if item.target == "boss" {
                format!("boss:{id}")
            } else {
                id.clone()
            };
            if seen_expanded.insert(exact_mk.clone()) {
                expanded.push(MonitorSelectionItem {
                    key: id,
                    target: item.target.clone(),
                });
                display_map.insert(exact_mk, (monitor_key.clone(), order));
            }
        }
    }

    let mut result = build_monitor_definitions(
        &expanded,
        overlay_buffs,
        buff_names,
        v49_display,
        is_current_v49,
    )?;
    for specs in result.values_mut() {
        for spec in specs.iter_mut() {
            if let Some((mk, ord)) = display_map.get(&spec.monitor_key) {
                spec.monitor_key = mk.clone();
                spec.order = *ord;
            }
        }
    }
    Ok(result)
}

/// Reads user's persisted buff monitor selection (supports schema v1/v2/v3 identically to 0.5.12).
pub fn read_monitor_selection(
    data_dir: &Path,
    overlay_buffs: &OverlayBuffsConfig,
) -> Vec<MonitorSelectionItem> {
    let scoped = data_dir.join("monitor-targets.json");
    let list = data_dir.join("monitor-list.json");
    let legacy = data_dir.join("monitor-buffs.json");
    let path = if scoped.exists() {
        scoped
    } else if list.exists() {
        list
    } else if legacy.exists() {
        legacy
    } else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<JsonValue>(raw.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let sv = val.get("schemaVersion").and_then(|v| v.as_u64()).unwrap_or(0);
    if sv == 1 {
        if let Some(slots) = val.get("slots").and_then(|v| v.as_array()) {
            if slots.len() == overlay_buffs.slots.len() {
                return slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v)| {
                        let s = v.as_str()?;
                        if s.is_empty() {
                            return None;
                        }
                        let key = if s == "default" {
                            format!("group:{}", overlay_buffs.slots[i])
                        } else {
                            s.to_string()
                        };
                        Some(MonitorSelectionItem {
                            key,
                            target: "self".into(),
                        })
                    })
                    .collect();
            }
        }
    } else if sv == 2 || sv == 3 {
        if let Some(arr) = val.get("selection").and_then(|v| v.as_array()) {
            return arr
                .iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        Some(MonitorSelectionItem {
                            key: s.to_string(),
                            target: "self".into(),
                        })
                    } else if let Some(obj) = item.as_object() {
                        let key = obj.get("key")?.as_str()?.to_string();
                        let target = obj
                            .get("target")
                            .and_then(|v| v.as_str())
                            .unwrap_or("self")
                            .to_string();
                        Some(MonitorSelectionItem { key, target })
                    } else {
                        None
                    }
                })
                .collect();
        }
    }
    Vec::new()
}

pub fn save_monitor_selection(data_dir: &Path, selection: &[MonitorSelectionItem]) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let file = data_dir.join("monitor-targets.json");
    let tmp = data_dir.join("monitor-targets.json.tmp");
    let doc = serde_json::json!({
        "schemaVersion": 3,
        "selection": selection
    });
    std::fs::write(&tmp, serde_json::to_string_pretty(&doc)?)?;
    std::fs::rename(&tmp, &file)?;
    Ok(())
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct CooldownState {
    actor: String,
    rule: CooldownEstimateRule,
    at_sec: f64,
    expires_sec: f64,
    trigger_buff_id: i64,
}

#[derive(Default)]
struct BuffCooldownEstimator {
    rules: Vec<CooldownEstimateRule>,
    states: HashMap<String, CooldownState>,
    seen: HashMap<String, (String, String, f64)>,
}

impl BuffCooldownEstimator {
    fn new(rules: Vec<CooldownEstimateRule>) -> Self {
        Self {
            rules,
            states: HashMap::new(),
            seen: HashMap::new(),
        }
    }

    fn clear(&mut self) {
        self.states.clear();
        self.seen.clear();
    }

    fn suppress(&mut self, id: i64, actor: &str, until_sec: f64) {
        let key = format!("{actor}:{id}");
        if self.states.get(&key).is_some_and(|r| r.at_sec <= until_sec) {
            self.states.remove(&key);
        }
    }

    fn invalidate(&mut self, actor: Option<&str>) {
        match actor {
            None => self.clear(),
            Some(a) => {
                self.states.retain(|_, r| r.actor != a);
                self.seen.retain(|_, r| r.0 != a);
            }
        }
    }

    fn consume(
        &mut self,
        event: &JsonValue,
        actor: Option<&str>,
        defs: &HashMap<i64, Vec<ResolvedMonitorSpec>>,
    ) {
        let Some(actor) = actor else {
            return;
        };
        if event.get("targetActorHash").and_then(|v| v.as_str()) != Some(actor) {
            return;
        }
        let bag = event.get("bag").and_then(|v| v.as_str()).unwrap_or("");
        if bag != "ac_buffs" && bag != "oc_buffs" {
            return;
        }
        let Some(at_sec) = event
            .get("observedAt")
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_ms)
            .map(|ms| ms / 1000.0)
        else {
            return;
        };
        let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let buff_no = event.get("buffNo").and_then(|v| v.as_i64()).unwrap_or(-1);

        for rule in &self.rules {
            let Some(specs) = defs.get(&rule.id) else {
                continue;
            };
            if specs.iter().all(|s| s.target == "boss") {
                continue;
            }
            let key = format!("{actor}:{}", rule.id);
            if kind == "remove_candidate"
                && (buff_no == rule.id || rule.parent_buff_ids.contains(&buff_no))
            {
                self.states.remove(&key);
                continue;
            }
            let initial = event.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);
            if !rule.trigger_buff_ids.contains(&buff_no)
                || initial
                || (kind != "apply_candidate" && kind != "update")
            {
                continue;
            }
            if kind == "update"
                && event
                    .get("changes")
                    .and_then(|c| c.get("start_ts"))
                    .is_none()
            {
                continue;
            }
            let Some(raw_start) = event.get("rawStartTimestamp").and_then(|v| v.as_f64()) else {
                continue;
            };
            let Some(dur) = event
                .get("durationSeconds")
                .and_then(|v| v.as_f64())
                .filter(|&d| d.is_finite() && d > 0.0)
            else {
                continue;
            };
            let _ = dur;
            if let Some(src) = event.get("sourceActorHash").and_then(|v| v.as_str()) {
                if src != actor {
                    continue;
                }
            }
            let sig = raw_start.to_string();
            if let Some((_, prev_sig, prev_at)) = self.seen.get(&key) {
                if prev_sig == &sig || at_sec <= *prev_at {
                    continue;
                }
            }
            self.seen.insert(key.clone(), (actor.to_string(), sig, at_sec));
            self.states.insert(
                key,
                CooldownState {
                    actor: actor.to_string(),
                    rule: rule.clone(),
                    at_sec,
                    expires_sec: at_sec + rule.cooldown_seconds,
                    trigger_buff_id: buff_no,
                },
            );
        }
    }

    fn project(
        &mut self,
        actor: Option<&str>,
        defs: &HashMap<i64, Vec<ResolvedMonitorSpec>>,
        now_sec: f64,
    ) -> Vec<MonitorBuffItem> {
        self.states.retain(|_, r| r.expires_sec > now_sec);
        let Some(actor) = actor else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for row in self.states.values() {
            if row.actor != actor || row.at_sec > now_sec {
                continue;
            }
            let Some(specs) = defs.get(&row.rule.id) else {
                continue;
            };
            for spec in specs {
                if spec.target == "boss" {
                    continue;
                }
                out.push(MonitorBuffItem {
                    key: spec.monitor_key.clone(),
                    style: spec.slot.clone(),
                    order: spec.order,
                    target: "self".into(),
                    target_name: None,
                    id: row.rule.id.to_string(),
                    name: spec.name.clone(),
                    variant: row.rule.label.clone(),
                    duration_seconds: Some(row.rule.cooldown_seconds),
                    remaining_seconds: Some((row.expires_sec - now_sec).max(0.0)),
                    stacks: None,
                    phase: None,
                    estimated: true,
                    uncertain: true,
                });
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorBuffItem {
    pub key: String,
    pub style: String,
    pub order: usize,
    pub target: String, // "self" | "boss"
    pub target_name: Option<String>,
    pub id: String,
    pub name: String,
    pub variant: String,
    pub duration_seconds: Option<f64>,
    pub remaining_seconds: Option<f64>,
    pub stacks: Option<i64>,
    pub phase: Option<String>,
    pub estimated: bool,
    pub uncertain: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuffMonitorSnapshot {
    pub status: String,
    pub subject: Option<String>,
    pub manual_subject: bool,
    pub boss_name: Option<String>,
    pub buffs: Vec<MonitorBuffItem>,
}

#[derive(Debug, Clone)]
struct LiveMonitorEntry {
    buff_no: i64,
    bag: String,
    target_actor_hash: Option<String>,
    charge_level: Option<i64>,
    duration_seconds: Option<f64>,
    raw_start_timestamp: Option<f64>,
    local_expiry_seconds: Option<f64>,
    observed_at_ms: f64,
    resource_change_success: Option<bool>,
    complete_fields: bool,
}

#[derive(Debug, Clone)]
struct ActiveBossTarget {
    actor: String,
    name: String,
    start_ms: f64,
    key: String,
}

pub struct BuffMonitorFeed {
    cooldowns: BuffCooldownEstimator,
    pub definitions: HashMap<i64, Vec<ResolvedMonitorSpec>>,
    pub versioned: bool,
    states: HashMap<String, LiveMonitorEntry>,
    pub seen_actors: HashSet<String>,
    pub session_id: Option<String>,
    pub self_actor: Option<String>,
    pub manual_subject: Option<(String, String)>,
    pub identity_conflict: bool,
    pub interrupted: bool,
    boss: Option<ActiveBossTarget>,
}

impl BuffMonitorFeed {
    pub fn new(
        definitions: HashMap<i64, Vec<ResolvedMonitorSpec>>,
        cooldown_rules: Vec<CooldownEstimateRule>,
    ) -> Self {
        Self {
            cooldowns: BuffCooldownEstimator::new(cooldown_rules),
            definitions,
            versioned: false,
            states: HashMap::new(),
            seen_actors: HashSet::new(),
            session_id: None,
            self_actor: None,
            manual_subject: None,
            identity_conflict: false,
            interrupted: false,
            boss: None,
        }
    }

    pub fn set_definitions(
        &mut self,
        definitions: HashMap<i64, Vec<ResolvedMonitorSpec>>,
        versioned: bool,
    ) {
        self.definitions = definitions;
        self.versioned = versioned;
    }

    pub fn reset(&mut self) {
        self.cooldowns.clear();
        self.states.clear();
        self.seen_actors.clear();
        self.session_id = None;
        self.self_actor = None;
        self.identity_conflict = false;
        self.interrupted = false;
        self.boss = None;
    }

    pub fn selected_actor(&self) -> Option<&str> {
        let (actor, sid) = self.manual_subject.as_ref()?;
        if self.session_id.as_deref() == Some(sid.as_str()) {
            Some(actor.as_str())
        } else {
            None
        }
    }

    pub fn set_manual_subject(&mut self, actor: Option<String>) {
        self.cooldowns.clear();
        self.manual_subject = match (actor, self.session_id.clone()) {
            (Some(a), Some(sid)) => Some((a, sid)),
            _ => None,
        };
    }

    pub fn set_boss(&mut self, actor: Option<(String, String, f64, String)>) {
        let next = actor.map(|(a, name, start_ms, key)| ActiveBossTarget {
            actor: a,
            name,
            start_ms,
            key,
        });
        if let Some(ref old) = self.boss {
            if next.as_ref().map(|n| n.key.as_str()) != Some(old.key.as_str()) {
                let next_start = next.as_ref().map(|n| n.start_ms);
                self.states.retain(|_, ev| {
                    if ev.target_actor_hash.as_deref() != Some(old.actor.as_str()) {
                        return true;
                    }
                    match next_start {
                        None => false,
                        Some(ns) => ev.observed_at_ms >= ns,
                    }
                });
            }
        }
        self.boss = next;
    }

    fn bind_self(&mut self, actor: &str) {
        if let Some(ref prev) = self.self_actor {
            if prev != actor {
                self.identity_conflict = true;
                self.cooldowns.clear();
            }
        } else {
            self.self_actor = Some(actor.to_string());
        }
    }

    pub fn consume(&mut self, event: &JsonValue, session_id: Option<&str>, now_ms: f64) {
        if let Some(sid) = session_id {
            if self.session_id.as_deref().is_some_and(|cur| cur != sid) {
                self.reset();
                self.manual_subject = None;
            }
            if self.session_id.as_deref() != Some(sid) {
                self.session_id = Some(sid.to_string());
            }
        }

        let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let target = event.get("targetActorHash").and_then(|v| v.as_str());
        let bag = event.get("bag").and_then(|v| v.as_str());

        if kind == "monitor_invalidate" {
            self.cooldowns.invalidate(target);
            self.states.retain(|_, st| {
                let target_match = target.is_none() || st.target_actor_hash.as_deref() == target;
                let bag_match = bag.is_none() || bag == Some(st.bag.as_str());
                !(target_match && bag_match)
            });
            if bag.is_none() && (target.is_none() || target == self.self_actor.as_deref()) {
                self.self_actor = None;
                self.identity_conflict = false;
            }
            if target.is_none() {
                self.interrupted = true;
                if event.get("reason").and_then(|v| v.as_str()) == Some("session_end") {
                    self.manual_subject = None;
                }
            }
            return;
        }

        if kind == "monitor_identity" {
            let basis = event
                .get("identityBasis")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if matches!(
                basis,
                "buffs_data.oc_buffs" | "buffs_data.oc_flags" | "buffs_data.oc_flags_src"
            ) {
                if let Some(act) = target {
                    self.bind_self(act);
                }
            }
            return;
        }

        if bag == Some("oc_buffs") {
            if let Some(act) = target {
                self.bind_self(act);
            }
        }
        let Some(bag_s @ ("oc_buffs" | "ac_buffs")) = bag else {
            return;
        };
        if let Some(act) = target.filter(|act| !self.seen_actors.contains(*act)) {
            self.seen_actors.insert(act.to_owned());
        }

        if self.states.is_empty() && self.definitions.is_empty() {
            return;
        }
        let manual = self.manual_subject.as_ref()
            .filter(|(_, sid)| self.session_id.as_ref() == Some(sid))
            .map(|(actor, _)| actor.as_str());
        let subject = manual.or_else(|| self.self_actor.as_deref().filter(|_| !self.identity_conflict));
        self.cooldowns.consume(event, subject, &self.definitions);

        let actor = target.unwrap_or("self");
        let key = if let Some(inst) = event.get("buffInstanceHash").and_then(|v| v.as_str()) {
            format!("{bag_s}:{actor}:{inst}")
        } else if let Some(no) = event.get("buffNo").and_then(|v| v.as_i64()) {
            format!("{bag_s}:{actor}:{no}")
        } else {
            format!("{bag_s}:{actor}:")
        };
        if kind == "remove_candidate" {
            self.states.remove(&key);
            return;
        }
        if !matches!(
            kind,
            "apply_candidate" | "update" | "snapshot" | "field_patch"
        ) {
            return;
        }

        let Some(buff_no) = event.get("buffNo").and_then(|v| v.as_i64()) else {
            return;
        };
        if !self.definitions.contains_key(&buff_no) {
            self.states.remove(&key);
            return;
        }

        let mut prior = self.states.get(&key).cloned();
        if prior.as_ref().is_some_and(|p| p.buff_no != buff_no) {
            self.states.remove(&key);
            prior = None;
        }

        let obs_ms = event
            .get("observedAt")
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_ms)
            .unwrap_or(now_ms);
        let obs_sec = obs_ms / 1000.0;
        let raw_start = event.get("rawStartTimestamp").and_then(|v| v.as_f64());
        let dur_sec = event.get("durationSeconds").and_then(|v| v.as_f64());
        let initial = event.get("initial").and_then(|v| v.as_bool()).unwrap_or(false);

        let same_clock = self.versioned
            && prior
                .as_ref()
                .is_some_and(|p| raw_start.is_some() && raw_start == p.raw_start_timestamp);
        let duration_patch = same_clock
            && matches!(kind, "field_patch" | "update")
            && prior
                .as_ref()
                .and_then(|p| p.duration_seconds)
                .is_some_and(|d| d > 0.0)
            && dur_sec.is_some_and(|d| d > 0.0);

        if duration_patch {
            if let Some(prev_exp) = prior.as_ref().and_then(|p| p.local_expiry_seconds) {
                if obs_sec >= prev_exp {
                    self.states.remove(&key);
                    return;
                }
            }
        }

        let refresh = !duration_patch
            && !initial
            && kind != "snapshot"
            && (kind == "apply_candidate"
                || (kind == "update"
                    && event
                        .get("changes")
                        .and_then(|c| c.get("start_ts"))
                        .is_some())
                || prior
                    .as_ref()
                    .is_some_and(|p| raw_start.is_some() && raw_start != p.raw_start_timestamp));

        if prior.is_none()
            && !refresh
            && kind != "snapshot"
            && !(initial && kind == "apply_candidate")
        {
            return;
        }
        self.interrupted = false;

        let local_expiry_seconds = if duration_patch {
            prior
                .as_ref()
                .and_then(|p| p.local_expiry_seconds)
                .map(|pe| pe + dur_sec.unwrap() - prior.as_ref().unwrap().duration_seconds.unwrap())
        } else if refresh {
            dur_sec
                .filter(|&d| d.is_finite() && d > 0.0)
                .map(|d| obs_sec + d)
        } else if kind == "snapshot" {
            None
        } else {
            prior.as_ref().and_then(|p| p.local_expiry_seconds)
        };

        self.states.insert(
            key,
            LiveMonitorEntry {
                buff_no,
                bag: bag_s.to_string(),
                target_actor_hash: target.map(|s| s.to_string()),
                charge_level: event
                    .get("charge_level")
                    .and_then(|v| v.as_i64())
                    .or_else(|| prior.as_ref().and_then(|p| p.charge_level)),
                duration_seconds: dur_sec.or_else(|| prior.as_ref().and_then(|p| p.duration_seconds)),
                raw_start_timestamp: raw_start
                    .or_else(|| prior.as_ref().and_then(|p| p.raw_start_timestamp)),
                local_expiry_seconds,
                observed_at_ms: obs_ms,
                resource_change_success: event
                    .get("resourceChangeSuccess")
                    .and_then(|v| v.as_bool())
                    .or_else(|| prior.as_ref().and_then(|p| p.resource_change_success)),
                complete_fields: event
                    .get("completeFields")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            },
        );
    }

    pub fn poll(&mut self, disconnected: bool, now_ms: f64) -> BuffMonitorSnapshot {
        if disconnected {
            self.cooldowns.clear();
            self.states.clear();
            self.interrupted = true;
        }
        let now_sec = now_ms / 1000.0;
        let mut chosen: HashMap<String, MonitorBuffItem> = HashMap::new();
        let mut expired_keys = Vec::new();
        let selected_self = self
            .selected_actor()
            .or_else(|| (!self.identity_conflict).then(|| self.self_actor.as_deref()).flatten())
            .map(|s| s.to_string());

        for (key, ev) in &self.states {
            let Some(specs) = self.definitions.get(&ev.buff_no) else {
                continue;
            };
            if let Some(exp) = ev.local_expiry_seconds {
                if let Some(ref tgt) = ev.target_actor_hash {
                    self.cooldowns.suppress(ev.buff_no, tgt, exp);
                }
                if exp <= now_sec {
                    expired_keys.push(key.clone());
                    continue;
                }
            }
            if disconnected {
                continue;
            }
            for spec in specs {
                let is_boss = spec.target == "boss";
                let actor = if is_boss {
                    self.boss.as_ref().map(|b| b.actor.as_str())
                } else {
                    selected_self.as_deref()
                };
                if !is_boss && self.selected_actor().is_none() && self.identity_conflict {
                    continue;
                }
                if is_boss {
                    let Some(ref boss) = self.boss else {
                        continue;
                    };
                    if ev.bag != "ac_buffs" || ev.observed_at_ms < boss.start_ms {
                        continue;
                    }
                }
                if let Some(ref ev_tgt) = ev.target_actor_hash {
                    if Some(ev_tgt.as_str()) != actor {
                        continue;
                    }
                } else if is_boss || ev.bag != "oc_buffs" {
                    continue;
                }

                let stacks = ev
                    .charge_level
                    .filter(|&cl| cl >= 1 && spec.max_stacks.is_none_or(|ms| cl <= ms));
                let phase = if spec.requires_resource_success {
                    Some(match ev.resource_change_success {
                        Some(true) => "active".into(),
                        Some(false) => "pending".into(),
                        None => "unknown".into(),
                    })
                } else {
                    None
                };
                let variant = if spec.requires_resource_success {
                    match ev.resource_change_success {
                        Some(true) => spec.variant.clone(),
                        Some(false) => "待治疗达标".into(),
                        None => "增伤状态未知".into(),
                    }
                } else if spec.slot == "bengjie" {
                    match stacks {
                        Some(s) => format!("{s} 层"),
                        None => "层数未知".into(),
                    }
                } else {
                    spec.variant.clone()
                };
                let rem = ev
                    .local_expiry_seconds
                    .map(|exp| (exp - now_sec).max(0.0));
                let item = MonitorBuffItem {
                    key: spec.monitor_key.clone(),
                    style: spec.slot.clone(),
                    order: spec.order,
                    target: if is_boss { "boss".into() } else { "self".into() },
                    target_name: if is_boss {
                        self.boss.as_ref().map(|b| b.name.clone())
                    } else {
                        None
                    },
                    id: ev.buff_no.to_string(),
                    name: spec.name.clone(),
                    variant,
                    duration_seconds: ev.duration_seconds.filter(|&d| d > 0.0),
                    remaining_seconds: rem,
                    stacks,
                    phase,
                    estimated: false,
                    uncertain: !ev.complete_fields,
                };
                let replace = chosen.get(&spec.monitor_key).is_none_or(|prev| {
                    item.remaining_seconds.unwrap_or(-1.0) > prev.remaining_seconds.unwrap_or(-1.0)
                });
                if replace {
                    chosen.insert(spec.monitor_key.clone(), item);
                }
            }
        }
        for k in expired_keys {
            self.states.remove(&k);
        }

        if !disconnected {
            for row in self
                .cooldowns
                .project(selected_self.as_deref(), &self.definitions, now_sec)
            {
                let should_use = chosen
                    .get(&row.key)
                    .is_none_or(|actual| actual.remaining_seconds.is_none());
                if should_use {
                    chosen.insert(row.key.clone(), row);
                }
            }
        }

        let mut buffs: Vec<MonitorBuffItem> = chosen.into_values().collect();
        buffs.sort_by_key(|b| b.order);

        let needs_self = self
            .definitions
            .values()
            .flatten()
            .any(|s| s.target != "boss");
        let needs_boss = self
            .definitions
            .values()
            .flatten()
            .any(|s| s.target == "boss");

        let status = if self.interrupted {
            "interrupted"
        } else if needs_self && self.identity_conflict && self.selected_actor().is_none() {
            "identity-conflict"
        } else if needs_self
            && self.self_actor.is_none()
            && self.selected_actor().is_none()
            && !buffs.iter().any(|b| b.target == "self")
        {
            "waiting-identity"
        } else if needs_boss && self.boss.is_none() {
            "waiting-boss"
        } else {
            "observing"
        };

        BuffMonitorSnapshot {
            status: status.into(),
            subject: self
                .selected_actor()
                .map(|s| s.to_string())
                .or_else(|| self.self_actor.clone()),
            manual_subject: self.selected_actor().is_some(),
            boss_name: self.boss.as_ref().map(|b| b.name.clone()),
            buffs,
        }
    }
}

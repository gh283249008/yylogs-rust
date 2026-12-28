//! Buff prerequisites and generation markers. Keep only policy-selected
//! events. These events identify the origin, never the time of a future hit.
use super::*;
use crate::attribution_stream::{parse_rfc3339_ms, ActivePull};
use serde_json::{json, Value};
use yysls_config::rdps_policy::RecordedSeriesModelRule;

#[derive(Debug, Clone)]
pub(super) struct Event {
    pub target: String,
    pub source: Option<String>,
    pub bag: String,
    pub instance: String,
    pub id: i64,
    pub kind: String,
    pub initial: bool,
    pub changed: bool,
    refreshed: bool,
    pub duration: Option<f64>,
    pub seconds: Option<f64>,
    pub raw_start: Option<f64>,
    pub time: f64,
    pub record: u64,
    sequence: Option<u64>,
    charge: Option<i64>,
}

fn cleared(kind: &str) -> bool {
    ["clear", "leave", "aoi", "gap"].iter().any(|word| kind.contains(word))
}

fn allowed(kind: &str) -> bool {
    matches!(kind, "apply_candidate" | "snapshot" | "update" | "field_patch")
}

impl Event {
    fn parse(b: &Value, id: i64, kind: &str) -> Option<Self> {
        let raw_start = b["rawStartTimestamp"].as_f64();
        let refreshed = kind == "update" && b["completeFields"] == true
            && b["sourceIdPresent"] == true && b.pointer("/changes/fromid")
                .is_some_and(|v| !v.is_null() && v != false && v != 0 && v != "")
            && raw_start.is_some() && b["changes"]["start_ts"].as_f64() == raw_start;
        Some(Self {
            target: b["targetActorHash"].as_str().or_else(|| b["actorHash"].as_str())
                .unwrap_or_default().to_string(),
            source: b["sourceActorHash"].as_str().filter(|s| !s.is_empty()).map(str::to_owned),
            bag: b["bag"].as_str().unwrap_or_default().to_string(),
            instance: b["buffInstanceHash"].as_str().unwrap_or_default().to_string(),
            id, kind: kind.into(), initial: b["initial"] == true,
            changed: b["sourceChanged"] == true, refreshed,
            duration: b["duration"].as_f64(), seconds: b["durationSeconds"].as_f64(),
            raw_start, time: parse_rfc3339_ms(b["observedAt"].as_str()?)?,
            record: ordinal(b["transportRecordOrdinal"].as_u64())?,
            sequence: ordinal(b["sequence"].as_u64()),
            charge: b["charge_level"].as_i64().or_else(|| b["chargeLevel"].as_i64()),
        })
    }

    fn instance(&self) -> (&str, &str) {
        (&self.bag, &self.instance)
    }

    pub fn is_clear(&self) -> bool {
        cleared(&self.kind)
    }

    fn applies_to(&self, target: &str) -> bool {
        self.target.is_empty() || self.target == target
    }
}

#[derive(Default)]
struct Timeline {
    ids: HashSet<i64>,
    events: Vec<Event>,
    overflow: bool,
}

impl Timeline {
    fn observe(&mut self, event: Option<&Event>, limit: usize, ordered: bool) {
        if self.overflow {
            return;
        }
        let Some(event) = event else {
            self.overflow = true;
            return;
        };
        if self.events.len() >= limit
            || (ordered && self.events.last().is_some_and(|e| e.record > event.record))
        {
            self.overflow = true;
            return;
        }
        self.events.push(event.clone());
    }
}

#[derive(Default)]
pub(super) struct Context {
    windows: Timeline,
    series: Timeline,
    recorders: HashSet<i64>,
}

impl Context {
    pub fn new(policy: Option<&RecordedDamagePolicy>) -> Self {
        let mut ctx = Self::default();
        let Some(p) = policy.filter(|p| p.enabled) else { return ctx };
        ctx.recorders.extend([p.buff_no, p.prerequisite_buff_no]);
        for (id, rule) in &p.models {
            let Ok(no) = id.parse::<i64>() else { continue };
            ctx.recorders.insert(no);
            ctx.windows.ids.extend(rule.required_source_buffs.iter().flatten().copied());
            for start in rule.starts.iter().flatten() {
                ctx.windows.ids.insert(start.buff_no);
                if start.require_parent_removal == Some(true) {
                    ctx.windows.ids.insert(no);
                }
            }
        }
        if !p.series_models.is_empty() {
            ctx.series.ids.extend([p.buff_no, p.prerequisite_buff_no]);
            for (id, rule) in &p.series_models {
                if let Ok(no) = id.parse::<i64>() {
                    ctx.series.ids.extend([no, rule.marker_buff_no]);
                }
            }
        }
        ctx
    }

    pub fn observe(&mut self, b: &Value, limit: usize, tracked: bool) -> Option<Event> {
        let id = b["buffNo"].as_i64().unwrap_or(-1);
        let kind = b["kind"].as_str().unwrap_or_default();
        let clear = cleared(kind);
        let for_windows = self.windows.ids.contains(&id) || clear;
        let for_series = !self.series.ids.is_empty() && (self.series.ids.contains(&id) || clear);
        if !tracked && !for_windows && !for_series && !self.recorders.contains(&id) {
            return None;
        }
        let event = Event::parse(b, id, kind);
        if for_windows {
            self.windows.observe(event.as_ref(), limit, false);
        }
        if for_series {
            self.series.observe(event.as_ref(), limit, true);
        }
        event
    }

    fn prerequisites(&self, apply: &Event, remove: &Event, required: &[i64]) -> bool {
        if required.is_empty() {
            return true;
        }
        let Some(src) = apply.source.as_deref() else { return false };
        let mut active: HashMap<(&str, &str), (&Event, f64)> = HashMap::new();
        let present = |state: &HashMap<(&str, &str), (&Event, f64)>, t: f64| {
            required.iter().all(|no| state.values().any(|(e, expiry)| e.id == *no && *expiry > t))
        };
        let mut began = false;
        for e in self.windows.events.iter().filter(|e| e.record <= remove.record
            && ((e.is_clear() && e.applies_to(src)) || (e.target == src && required.contains(&e.id))))
        {
            if !began && e.record >= apply.record {
                if !present(&active, apply.time) {
                    return false;
                }
                began = true;
            }
            if e.is_clear() || e.instance.is_empty() {
                active.clear();
            } else if !allowed(&e.kind) || !e.seconds.is_some_and(|d| d == -1.0 || d > 0.0) {
                active.remove(&e.instance());
            } else {
                let expiry = if e.seconds == Some(-1.0) {
                    f64::INFINITY
                } else {
                    active.get(&e.instance())
                        .filter(|(old, _)| old.raw_start == e.raw_start && old.seconds == e.seconds)
                        .map_or_else(|| e.time + e.seconds.unwrap_or_default() * 1000.0, |(_, t)| *t)
                };
                active.insert(e.instance(), (e, expiry));
            }
            if began && !present(&active, e.time) {
                return false;
            }
        }
        (began || present(&active, apply.time)) && present(&active, remove.time)
    }

    pub fn bounds(&self, window: &RecordedWindow, rule: &RecordedModelRule) -> Option<Value> {
        let (apply, remove) = (&window.apply, &window.remove);
        if self.windows.overflow || !self.prerequisites(
            apply, remove, rule.required_source_buffs.as_deref().unwrap_or_default(),
        ) {
            return None;
        }
        let include_remove = rule.include_remove.unwrap_or(false);
        let Some(starts) = &rule.starts else {
            return Some(json!({"cause":"direct-window", "includeApply":false, "includeRemove":include_remove}));
        };
        let seq = apply.sequence?;
        let same = |e: &Event| e.target == apply.target && e.source == apply.source;
        let events = &self.windows.events;
        let mut found = None;
        for start in starts {
            for end in events.iter().filter(|e| e.id == start.buff_no && e.kind == "remove_candidate"
                && same(e) && e.record == apply.record
                && e.sequence.is_some_and(|s| match start.order.as_str() {
                    "before" => s < seq, "after" => s > seq, _ => false,
                })
                && start.removal_stacks.is_none_or(|n| e.charge == Some(n)))
            {
                let end_seq = end.sequence?;
                let Some(begin) = events.iter().rev().find(|e| e.id == start.buff_no && same(e)
                    && e.instance() == end.instance() && e.kind == "apply_candidate" && !e.initial
                    && e.sequence.is_some_and(|v| v < end_seq)) else { continue };
                let begin_seq = begin.sequence?;
                if begin.record > end.record || begin.time > end.time
                    || start.duration_seconds.is_some_and(|d| begin.seconds != Some(d))
                {
                    continue;
                }
                let interrupted = events.iter().any(|e| e.sequence.is_some_and(|s| s > begin_seq && s < end_seq)
                    && ((e.is_clear() && e.applies_to(&apply.target))
                        || (e.target == apply.target && e.instance() == begin.instance()
                            && (e.changed || e.source != begin.source || !allowed(&e.kind) || e.kind == "snapshot"))));
                if interrupted {
                    continue;
                }
                if start.require_parent_removal == Some(true) {
                    let prior = events.iter().rev().find(|e| e.id == apply.id && same(e)
                        && matches!(e.kind.as_str(), "apply_candidate" | "snapshot" | "remove_candidate")
                        && e.sequence.is_some_and(|s| s < begin_seq));
                    if !prior.is_some_and(|e| e.kind == "remove_candidate" && e.instance() == apply.instance()) {
                        continue;
                    }
                }
                if found.is_some() {
                    return None;
                }
                found = Some(json!({
                    "cause":start.cause, "includeApply":start.include_apply, "includeRemove":include_remove,
                    "predecessorBuff":start.buff_no, "predecessorApplyRecord":begin.record,
                    "predecessorRemoveRecord":end.record,
                }));
            }
        }
        found
    }

    fn state<'a>(&'a self, p: &RecordedDamagePolicy, target: &str, record: u64, at: f64) -> Vec<&'a Event> {
        let mut active: BTreeMap<(&str, &str), (&Event, f64)> = BTreeMap::new();
        for e in self.series.events.iter().take_while(|e| e.record <= record) {
            if e.is_clear() {
                if e.applies_to(target) {
                    active.clear();
                }
                continue;
            }
            if e.target != target {
                continue;
            }
            let refresh = (e.id == p.buff_no || e.id == p.prerequisite_buff_no)
                && e.refreshed && e.source.is_some();
            if e.instance.is_empty() || (e.changed && !refresh)
                || !allowed(&e.kind) || !e.seconds.is_some_and(|d| d > 0.0)
            {
                active.remove(&e.instance());
                continue;
            }
            let expiry = active.get(&e.instance())
                .filter(|(old, _)| old.raw_start == e.raw_start && old.duration == e.duration)
                .map_or_else(|| e.time + e.seconds.unwrap_or_default() * 1000.0, |(_, t)| *t);
            active.insert(e.instance(), (e, expiry));
        }
        active.into_values().filter_map(|(e, t)| (t > at).then_some(e)).collect()
    }

    pub fn add_series<'a>(
        &'a self,
        pull: &'a ActivePull,
        p: &'a RecordedDamagePolicy,
        bundle: &RdpsRuleBundle,
        engine: &PersonalBuffEngine,
        groups: &mut Groups<'a>,
    ) {
        if self.series.overflow {
            return;
        }
        let mut rules: Vec<_> = p.series_models.iter().collect();
        rules.sort_by_key(|(id, _)| id.parse::<i64>().unwrap_or_default());
        for (id, rule) in rules {
            let Ok(id) = id.parse::<i64>() else { continue };
            for marker in self.series.events.iter().filter(|e| {
                e.id == rule.marker_buff_no && e.kind == "apply_candidate" && !e.initial
                    && !e.target.is_empty() && e.time >= pull.start_ms
                    && pull.end_ms.is_some_and(|end| e.time <= end)
            }) {
                let Some(tgt) = &marker.source else { continue };
                let group = groups.get(&marker.target, tgt, &rule.skill_id, None);
                let output = self.generation(pull, p, bundle, engine, id, rule, marker, tgt);
                if let Some(o) = output {
                    if !group.outputs.iter().any(|old| {
                        old.origins.iter().any(|h| std::ptr::eq(*h, o.origins[0]))
                    }) {
                        group.outputs.push(o);
                        continue;
                    }
                }
                group.unknown = true;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn generation<'a>(
        &'a self,
        pull: &'a ActivePull,
        p: &RecordedDamagePolicy,
        bundle: &RdpsRuleBundle,
        engine: &PersonalBuffEngine,
        id: i64,
        rule: &RecordedSeriesModelRule,
        marker: &Event,
        tgt: &str,
    ) -> Option<Output<'a>> {
        if marker.seconds != Some(rule.marker_duration_seconds) || rule.ticks == 0 {
            return None;
        }
        let src = marker.target.as_str();
        let distance = u64::try_from(rule.max_record_distance).ok()?;
        let mut hit = None;
        for h in pull.hits.iter().filter(|h| h.source_actor_hash == src && h.target_actor_hash == tgt
            && h.timestamp_ms == marker.time
            && ordinal(h.transport_record_ordinal).is_some_and(|o| o.abs_diff(marker.record) <= distance))
        {
            let raw = &h.hit_input;
            let (cp, preset) = (h.raw_calcpoint_id, raw.schema_preset);
            let normal = engine.normal_damage_eligible(cp, preset)?;
            let class = engine.calcpoint_class(cp, preset, &bundle.game_data_profiles,
                raw.game_data_manifest_sha.as_ref().map(|m| m.as_deref()))?;
            let excluded = engine.calcpoint_has_tag(cp, rule.excluded_calcpoint_tag, preset)?;
            if normal && class == rule.calcpoint_class && !excluded && hit.replace(h.as_ref()).is_some() {
                return None;
            }
        }
        let h = hit?;
        let ord = h.transport_record_ordinal?;
        let (lo, hi) = (ord.min(marker.record), ord.max(marker.record));
        if self.series.events.iter().any(|e| (lo..=hi).contains(&e.record) && e.is_clear()
            && (e.applies_to(src) || e.applies_to(tgt)))
        {
            return None;
        }
        let before = self.state(p, tgt, lo, h.timestamp_ms);
        let after = self.state(p, tgt, hi, h.timestamp_ms);
        if !same_generation(&before, &after)
            || before.iter().filter(|e| e.id == id && e.source.as_deref() == Some(src)).count() != 1
        {
            return None;
        }
        let mut stage = before.iter().copied().filter(|e| e.id == p.buff_no);
        let provider = match stage.next() {
            Some(e) => Some(e.source.as_deref()?),
            None => None,
        };
        let prerequisites = before.iter().filter(|e| e.id == p.prerequisite_buff_no).count();
        if stage.next().is_some() || prerequisites > 1 {
            return None;
        }
        let provider = provider.filter(|_| prerequisites == 1);
        let ratio = rule.ratio / rule.ticks as f64;
        let amount = h.amount * ratio * if provider.is_some() { 1.0 + p.rate } else { 1.0 };
        Some(Output {
            origins: vec![h], amount, ratio, provider, count: rule.ticks, at: h.timestamp_ms,
            max_delay: rule.tick_interval_ms as f64 * rule.ticks as f64 + p.max_gap_delay_ms as f64,
            generation: Some(ord), remove: None,
            bounds: json!({"cause":"generation-marker-snapshot", "markerRecord":marker.record,
                "originRecord":ord, "ticks":rule.ticks, "tickIntervalMs":rule.tick_interval_ms}),
        })
    }
}

fn same_generation(before: &[&Event], after: &[&Event]) -> bool {
    before.len() == after.len() && before.iter().zip(after).all(|(a, b)| {
        a.instance() == b.instance() && a.id == b.id && a.source == b.source
            && a.raw_start == b.raw_start && a.duration == b.duration
    })
}

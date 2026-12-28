//! Saved history and offline replay share this reader. Do not reassign a credit
//! estimate, name table or clock to a different session, target or snapshot.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

use crossbeam_channel::{bounded, Receiver, TryRecvError};
use yysls_storage::session_scan::{is_recording_directory, is_recording_file};
use yysls_storage::{SourceReader, UploadFormatLimits};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use yysls_overlay::MainOverlayState;
use yysls_config::AppConfigBundle;
use yysls_domain::attribution_stream::{
    parse_rfc3339_ms, ActorAttributionRow, CumulativeCounterActor, DifficultyBadge,
    MechanicAttributionRow, TransferRow,
};
use yysls_domain::combat_model::{
    CombatModel, EncounterClock, OverlayEncounterView, OverlayEstimate, SchoolDisplayTracker,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedEstimate {
    status: String,
    npc_no: i64,
    encounter_anchor: String,
    space_hash: Option<String>,
    through_observed_at: String,
    difficulty: Option<DifficultyBadge>,
    actors: Vec<ActorAttributionRow>,
    #[serde(default)]
    mechanics: Vec<MechanicAttributionRow>,
    transfers: Vec<TransferRow>,
}

impl SavedEstimate {
    fn display<'a>(&'a self, record: &'a Value) -> Option<OverlayEstimate<'a>> {
        let sid = record.pointer("/source/sessionId").and_then(Value::as_str);
        let native = record.get("sessionId").and_then(Value::as_str);
        let manifest = record.pointer("/source/gameData/manifestSha256");
        let native_manifest = record.get("gameDataManifestSha");
        if sid.zip(native).is_some_and(|(a, b)| a != b)
            || manifest.zip(native_manifest).is_some_and(|(a, b)| a != b)
        {
            return None;
        }
        Some(OverlayEstimate {
            status: &self.status, session_id: sid.or(native)?,
            manifest: manifest.or(native_manifest).and_then(Value::as_str),
            npc_no: Some(self.npc_no), anchor: Some(&self.encounter_anchor),
            space: self.space_hash.as_deref(), through: Some(&self.through_observed_at),
            difficulty: self.difficulty.as_ref(), actors: &self.actors,
            mechanics: &self.mechanics, transfers: &self.transfers,
        })
    }
}

fn read_optional(path: &Path) -> Option<Value> {
    if !is_recording_file(path) { return None; }
    serde_json::from_reader(fs::File::open(path).ok()?).ok()
}

#[derive(Default)]
struct HistoryReader {
    model: CombatModel,
    schools: SchoolDisplayTracker,
    names: HashMap<String, String>,
    identity_file: Option<Value>,
    interrupted_clock: bool,
}

impl HistoryReader {
    fn new(dir: &Path) -> Self {
        let mut reader = Self {
            identity_file: read_optional(&dir.join("identities.json")).or_else(|| {
                let parent = dir.parent()?;
                if parent.file_name()? != "battles" { return None; }
                read_optional(&parent.parent()?.join("identities.json"))
            }),
            ..Self::default()
        };
        if let Some(map) = read_optional(&dir.join("schools.json"))
            .and_then(|v| serde_json::from_value(v).ok())
        {
            reader.schools.load_primary_map(map);
        }
        reader
    }

    fn ingest(&mut self, row: &Value) -> Result<()> {
        if row.pointer("/health/session").and_then(Value::as_str) == Some("invalid")
            || row.pointer("/health/status").and_then(Value::as_str) == Some("invalid")
            || row.pointer("/health/gap").and_then(Value::as_bool) == Some(true)
        {
            return Ok(());
        }
        let sid = row.pointer("/source/sessionId").and_then(Value::as_str)
            .filter(|s| !s.is_empty()).context("missing sessionId")?;
        let obs = row.get("observedAt").and_then(Value::as_str)
            .filter(|s| parse_rfc3339_ms(s).is_some()).context("invalid observedAt")?;
        let npc = row.get("npcNo").and_then(Value::as_i64).unwrap_or(0);
        let tc = row.get("timeCostSeconds").and_then(Value::as_f64).unwrap_or(0.0);
        let gd = row.pointer("/source/gameData/manifestSha256").and_then(Value::as_str);
        let clock = row.get("encounterClock").and_then(|v| EncounterClock::from_record(v, sid));
        if self.model.session.as_deref() != Some(sid) {
            self.names.clear();
            if let Some(data) = &self.identity_file {
                if data.pointer("/source/sessionId").and_then(Value::as_str) == Some(sid) {
                    for n in data.get("names").and_then(Value::as_array).into_iter().flatten() {
                        if let (Some(id), Some(name)) = (
                            n.get("idHash").and_then(Value::as_str),
                            n.get("name").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
                        ) {
                            self.names.insert(id.into(), name.into());
                        }
                    }
                }
            }
        }
        let mut actors = Vec::new();
        let mut ids = HashSet::new();
        for a in row.get("actors").and_then(Value::as_array).context("missing actors")? {
            let id = a.get("idHash").and_then(Value::as_str).filter(|s| !s.is_empty())
                .context("missing actor id")?;
            ensure!(ids.insert(id), "duplicate actor");
            let damage = a.get("damage").and_then(Value::as_f64).context("missing damage")?;
            ensure!(damage >= 0.0 && damage.is_finite(), "invalid damage");
            if let Some(name) = a.get("name").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                self.names.insert(id.to_string(), name.into());
            }
            actors.push(CumulativeCounterActor {
                id_hash: id.to_string(), damage,
                heal: a.get("heal").and_then(Value::as_f64).unwrap_or(0.0),
                absorb_dmg: a.get("absorbDmg").and_then(Value::as_f64).unwrap_or(0.0),
            });
        }
        if self.model.ingest_statistic(
            sid, "replay", obs, npc, tc, &actors, &self.names, clock.as_ref(), gd,
        ) {
            self.interrupted_clock = tc == 0.0
                && clock.as_ref().is_some_and(|c| c.end_observed_at.is_none())
                && row.pointer("/encounterClock/transportGaps").and_then(Value::as_u64)
                    .is_some_and(|n| n > 0);
        }
        Ok(())
    }

    // Older battle folders have no schools.json. Infer display colours only
    // from events visible at this snapshot, never as rDPS input.
    fn restore_schools(
        &mut self, bundle: &AppConfigBundle, dir: &Path, row: &Value, cancelled: &AtomicBool,
    ) -> Result<()> {
        let Some(fight) = self.model.current.as_ref() else { return Ok(()) };
        if fight.actors.keys().all(|id| self.schools.primary_for(id).is_some()) { return Ok(()); }
        let Some(clock) = fight.encounter_clock.as_ref() else { return Ok(()) };
        let Some(from) = parse_rfc3339_ms(&clock.start_observed_at) else { return Ok(()) };
        let Some(through) = parse_rfc3339_ms(&fight.last_observed_at) else { return Ok(()) };
        let until = clock.end_observed_at.as_deref().and_then(parse_rfc3339_ms)
            .unwrap_or(through).min(through);
        let ordinal = row.pointer("/transport/recordOrdinal").or_else(|| row.get("transportRecordOrdinal"))
            .and_then(Value::as_u64);
        let mut source = dir;
        if !dir.join("damage-events.jsonl").is_file() && !dir.join("damage-events.jsonl.gz").is_file() {
            let Some(parent) = dir.parent().filter(|p| p.file_name().is_some_and(|s| s == "battles"))
                .and_then(Path::parent) else { return Ok(()) };
            source = parent;
        }
        let mut reader = SourceReader::open(source, true, UploadFormatLimits::from(&bundle.upload_format))?;
        let version = fight.display_game_data_sha.as_deref();
        let current = bundle.is_current_v49(version);
        let mut restored = SchoolDisplayTracker::default();
        reader.each_jsonl("damage-events.jsonl", None, |event| {
            if cancelled.load(Ordering::Relaxed) { return Ok(false); }
            if event.pointer("/source/sessionId").and_then(Value::as_str) != Some(fight.session_id.as_str()) {
                return Ok(true);
            }
            let at = event.get("observedAt").and_then(Value::as_str).and_then(parse_rfc3339_ms);
            if at.is_some_and(|t| t > through)
                || ordinal.zip(event.get("transportRecordOrdinal").and_then(Value::as_u64))
                    .is_some_and(|(cut, hit)| hit > cut)
            { return Ok(false); }
            if !at.is_some_and(|t| t >= from && t <= until) { return Ok(true); }
            if let Some(marker) = event.pointer("/source/gameData/manifestSha256") {
                if marker.as_str().is_none() || marker.as_str() != version { return Ok(true); }
            }
            let Some(actor) = event.get("sourceActorHash").and_then(Value::as_str)
                .filter(|id| fight.actors.contains_key(*id)) else { return Ok(true) };
            let Some(amount) = event.get("amount").and_then(Value::as_f64) else { return Ok(true) };
            let number = |key: &str| event.get(key).and_then(|v| v.as_i64().or_else(|| {
                let s = v.as_str()?;
                let n = s.parse::<i64>().ok()?;
                (n.to_string() == s).then_some(n)
            }));
            restored.observe_hit(
                actor, event.get("targetActorHash").and_then(Value::as_str).unwrap_or(""),
                amount, number("rawSkillId"), number("rawCalcpointId"), number("currentKungfu"),
                current, Some(&bundle.rdps_v49_display), &bundle.overlay_schools,
            );
            Ok(true)
        })?;
        if !cancelled.load(Ordering::Relaxed) {
            let mut combined = restored.export_primary_map();
            combined.extend(self.schools.export_primary_map());
            self.schools.load_primary_map(combined);
        }
        Ok(())
    }

    fn view(&mut self, bundle: &AppConfigBundle, credit: Option<OverlayEstimate<'_>>) -> Option<OverlayEncounterView> {
        let last = self.model.current.as_ref().or_else(|| self.model.history.last())?;
        let policy = bundle.bundle_for_game_data(last.display_game_data_sha.as_deref());
        let mut view = self.model.build_overlay_view(
            0.0, false, &self.names, &self.schools, credit, policy,
            &bundle.scoped_catalog, &bundle.encounter_display_names, &bundle.schema_profiles,
        )?;
        // Keep the recorded reception interval for 0.5.x compatibility. A
        // missing end after a gap is not a confirmed server duration.
        if self.interrupted_clock && view.duration_seconds.is_some() {
            view.duration_text.insert(0, '约');
        }
        Some(view)
    }
}

/// Keep at most one live frame while a saved encounter is on screen. Switching
/// back must also restore an empty frame if the live encounter disappeared.
#[derive(Default)]
pub struct LiveDuringReplay(Option<OverlayEncounterView>);

impl LiveDuringReplay {
    pub fn select(&mut self, state: &mut MainOverlayState, view: OverlayEncounterView) {
        if state.mode == "live" {
            self.0 = state.view.take();
        }
        state.mode = "replay".into();
        state.scroll_offset = 0;
        state.view = Some(view);
    }

    pub fn update(&mut self, state: &mut MainOverlayState, view: Option<OverlayEncounterView>) -> bool {
        if state.mode == "live" {
            if state.view == view { return false; }
            state.view = view;
            true
        } else {
            self.0 = view;
            false
        }
    }

    pub fn resume(&mut self, state: &mut MainOverlayState) {
        if state.mode != "live" {
            state.view = self.0.take();
            state.scroll_offset = 0;
            state.mode = "live".into();
        }
    }
}

pub fn saved_file(dir: &Path) -> Option<std::path::PathBuf> {
    ["latest.json", "battle.json"].into_iter().map(|name| dir.join(name)).find(|path| {
        is_recording_file(path)
    })
}

// Recovered 0.5.x settlements have an explicit timing basis but no space
// hash. They can provide counters and server duration only. Do not create
// a synthetic bound clock, or borrow an estimate from another battle.
fn counters_only(clock: &Value, row: &Value) -> bool {
    let Some(seconds) = row["timeCostSeconds"].as_f64().filter(|s| *s > 0.0 && s.is_finite())
        else { return false };
    if clock["timingBasis"] != "estimated-from-settled-statistics"
        || clock.get("spaceHash").is_some() || !clock["endObservedAt"].is_null()
        || clock.get("sessionId").is_some() || clock.get("source").is_some()
        || clock.get("identityContext").is_some()
        || clock["npcNo"] != row["npcNo"]
        || !row["npcNo"].as_i64().is_some_and(|v| v > 0)
    {
        return false;
    }
    let start = clock["startObservedAt"].as_str().and_then(parse_rfc3339_ms);
    let end = row["observedAt"].as_str().and_then(parse_rfc3339_ms);
    start.zip(end).is_some_and(|(a, b)| b - a + 1.0 >= seconds * 1000.0)
}

// Some saved and exported archives only have a battle document. Its counters
// inherit the enclosing session and clock, but conflicting fields are invalid.
fn battle_snapshot(battle: &Value) -> Result<Value> {
    let sid = battle.pointer("/source/sessionId").and_then(Value::as_str)
        .filter(|s| !s.is_empty()).context("missing battle session")?;
    let clock = EncounterClock::from_record(&battle["clock"], sid);
    let mut row = battle.get("statistics").filter(|s| s.is_object())
        .context("missing battle statistics")?.clone();
    match &clock {
        Some(c) => ensure!(c.npc_no == row.get("npcNo").and_then(Value::as_i64), "battle target mismatch"),
        None => ensure!(battle["status"] == "interrupted" && counters_only(&battle["clock"], &row),
            "invalid battle clock"),
    }
    for source in [battle.pointer("/clock/source"), row.get("source")].into_iter().flatten() {
        ensure!(source.get("sessionId").and_then(Value::as_str) == Some(sid), "battle session mismatch");
        if let Some(gd) = source.get("gameData") {
            ensure!(Some(gd) == battle.pointer("/source/gameData"), "battle version mismatch");
        }
    }
    if let Some(nested) = row.get("encounterClock") {
        ensure!(EncounterClock::from_record(nested, sid).zip(clock.as_ref()).is_some_and(|(c, b)| b.matches(&c)),
            "battle clock mismatch");
    }
    row["source"] = battle["source"].clone();
    row["encounterClock"] = battle["clock"].clone();
    Ok(row)
}

pub fn load_saved_view(bundle: &AppConfigBundle, file: &Path) -> Result<Option<OverlayEncounterView>> {
    load_snapshot(bundle, file, &AtomicBool::new(false))
}

fn load_snapshot(bundle: &AppConfigBundle, file: &Path, cancelled: &AtomicBool) -> Result<Option<OverlayEncounterView>> {
    let dir = file.parent().context("missing capture directory")?;
    ensure!(is_recording_directory(dir) && is_recording_file(file), "记录文件不存在或已移动");
    let mut reader = HistoryReader::new(dir);
    let document: Value = serde_json::from_reader(fs::File::open(file)?)?;
    let is_battle = file.file_name().is_some_and(|name| name == "battle.json");
    let (mut row, mut battle) = if is_battle {
        (battle_snapshot(&document)?, Some(document))
    } else {
        (document, None)
    };
    let old_sequence = row["sequence"].as_u64();
    let mut witnessed = false;
    if row["timeCostSeconds"].as_f64().is_some_and(|d| d > 0.0)
        && row["encounterClock"]["endObservedAt"].is_string()
    {
        if battle.is_none() { battle = read_optional(&dir.join("battle.json")); }
        if let Some(doc) = &battle {
            let mut source = SourceReader::open(dir, false, UploadFormatLimits::from(&bundle.upload_format))?;
            // A missing or broken optional stream must not hide the original.
            witnessed = yysls_storage::preparser::restore_history_settlement(
                &mut source, doc, &mut row, cancelled,
            ).unwrap_or(false);
        }
    }
    if cancelled.load(Ordering::Relaxed) { return Ok(None); }
    let restored = witnessed && old_sequence != row["sequence"].as_u64();
    reader.ingest(&row)?;
    if reader.model.current.is_none() {
        return Ok(None);
    }

    // A single archived snapshot may be well past the live grace period.
    // Bind only the clock verified against this battle and final roster.
    if let Some(cur) = reader.model.current.as_mut().filter(|c| witnessed && c.encounter_clock.is_none()) {
        cur.encounter_clock = EncounterClock::from_record(&row["encounterClock"], &cur.session_id);
    }
    // The display feed is optional. A bad sidecar must not hide verified counters.
    let _ = reader.restore_schools(bundle, dir, &row, cancelled);
    if cancelled.load(Ordering::Relaxed) { return Ok(None); }

    // Prefer the atomic snapshot. Reading a sibling is only a fallback, and all
    // candidates have to match the actual observed counters.
    // A recovered row must never borrow a later estimate from a sibling file.
    let candidates = if restored { 1 } else { 3 };
    for candidate in 0..candidates {
        let record = match candidate {
            0 => row.get("attributionEstimate").cloned(),
            1 => read_optional(&dir.join("attribution-estimate.json")),
            _ => battle.take().or_else(|| read_optional(&dir.join("battle.json")))
                .and_then(|mut b| b.get_mut("attribution").map(Value::take)),
        };
        let Some(record) = record.filter(|v| v.is_object()) else { continue };
        let Ok(saved) = SavedEstimate::deserialize(&record) else { continue };
        let Some(estimate) = saved.display(&record) else { continue };
        if reader.model.current.as_ref().is_some_and(|c| estimate.matches(c)) {
            return Ok(reader.view(bundle, Some(estimate)));
        }
    }
    Ok(reader.view(bundle, None))
}

/// Loading a long session on the event thread would freeze live overlays.
/// Dropping the pending job cancels scanning and disconnects stale results.
pub struct HistoryJob {
    cancelled: Arc<AtomicBool>,
    rx: Receiver<Result<Option<OverlayEncounterView>>>,
}

impl HistoryJob {
    pub fn start(bundle: Arc<AppConfigBundle>, path: PathBuf) -> Result<Self> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let (tx, rx) = bounded(1);
        std::thread::Builder::new().name("history-view".into()).spawn(move || {
            let _ = tx.send(load_snapshot(&bundle, &path, &stop));
        })?;
        Ok(Self { cancelled, rx })
    }

    pub fn poll(&self) -> Option<Result<Option<OverlayEncounterView>>> {
        match self.rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("读取记录中断"))),
        }
    }
}

impl Drop for HistoryJob {
    fn drop(&mut self) { self.cancelled.store(true, Ordering::Relaxed); }
}

pub fn replay_statistics(bundle: &AppConfigBundle, dir: &Path) -> Result<(usize, Option<OverlayEncounterView>)> {
    let path = dir.join("statistics.jsonl");
    if !path.is_file() {
        return Ok((0, None));
    }
    let mut reader = HistoryReader::new(dir);
    let mut count = 0;
    for (i, line) in BufReader::new(fs::File::open(path)?).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() { continue; }
        let row = serde_json::from_str(&line).with_context(|| format!("statistics.jsonl line {}", i + 1))?;
        reader.ingest(&row).with_context(|| format!("invalid statistic at line {}", i + 1))?;
        count += 1;
    }
    Ok((count, reader.view(bundle, None)))
}

/// Metadata for the tray and offline verification. Keep the actual snapshot on
/// disk and load the larger attribution/skill sidecars only on selection.
pub struct SavedEntry {
    pub file: PathBuf,
    pub info: Option<HistoryInfo>,
}

pub struct HistoryInfo {
    pub clock: Option<EncounterClock>,
    pub start: String,
    pub npc: i64,
    game_data: Option<Value>,
    observed_ms: f64,
    time_cost: Option<f64>,
    sequence: Option<u64>,
    counters: HashMap<String, (f64, f64, f64)>,
    zero_hits: bool,
}

impl HistoryInfo {
    pub fn manifest(&self) -> Option<&str> {
        self.game_data.as_ref()?.get("manifestSha256")?.as_str()
    }

    fn from_row(row: &Value, attr: &Value) -> Option<Self> {
        let sid = row.pointer("/source/sessionId")?.as_str()?;
        let raw = &row["encounterClock"];
        let clock = EncounterClock::from_record(raw, sid);
        let npc = row["npcNo"].as_i64()?;
        let observed_ms = parse_rfc3339_ms(row["observedAt"].as_str()?)?;
        let start = raw["startObservedAt"].as_str()?.to_string();
        if npc <= 0 || observed_ms < parse_rfc3339_ms(&start)?
            || !clock.as_ref().map_or_else(|| counters_only(raw, row), |c| c.npc_no == Some(npc))
        {
            return None;
        }
        let mut counters = HashMap::new();
        for actor in row["actors"].as_array()? {
            let id = actor["idHash"].as_str().filter(|v| !v.is_empty())?;
            let amounts = (actor["damage"].as_f64()?, actor["heal"].as_f64().unwrap_or_default(),
                actor["absorbDmg"].as_f64().unwrap_or_default());
            if amounts.0 < 0.0 || counters.insert(id.to_string(), amounts).is_some() {
                return None;
            }
        }
        if !counters.values().any(|v| v.0 > 0.0) { return None; }
        let zero_hits = clock.is_some() && attr["coverage"]["hits"].as_u64() == Some(0)
            && attr["coverage"]["deferredHits"].as_u64() == Some(0)
            && attr["coverage"]["transportGaps"].as_u64() == Some(0)
            && attr["source"]["sessionId"].as_str() == Some(sid)
            && attr["source"].get("gameData") == row["source"].get("gameData")
            && attr["throughObservedAt"] == row["observedAt"]
            && attr["npcNo"] == npc
            && attr["spaceHash"] == raw["spaceHash"]
            && attr["encounterAnchor"].as_str() == Some(start.as_str());
        Some(Self {
            clock, start, npc, game_data: row["source"].get("gameData").cloned(), observed_ms,
            time_cost: row["timeCostSeconds"].as_f64(), sequence: row["sequence"].as_u64(),
            counters, zero_hits,
        })
    }

    fn read(file: &Path) -> Option<Self> {
        let doc = read_optional(file)?;
        if file.file_name()? == "battle.json" {
            Self::from_row(&battle_snapshot(&doc).ok()?, &doc["attribution"])
        } else {
            Self::from_row(&doc, &doc["attributionEstimate"])
        }
    }

    // An old recorder could persist the previous settlement once more under
    // the next clock. Require positive evidence of a zero-hit copy. A missing
    // estimate, any new hit or a nonadjacent sequence is not proof.
    fn carried_from(&self, prev: &Self) -> bool {
        let Some((clock, old)) = self.clock.as_ref().zip(prev.clock.as_ref()) else { return false };
        let Some(end) = old.end_observed_at.as_deref().and_then(parse_rfc3339_ms)
            else { return false };
        self.zero_hits && clock.end_observed_at.is_none()
            && self.time_cost == Some(0.0) && prev.time_cost.is_some_and(|t| t > 0.0)
            && self.npc == prev.npc && self.game_data == prev.game_data
            && clock.session_id == old.session_id
            && clock.space_hash == old.space_hash
            && self.sequence.zip(prev.sequence).is_some_and(|(new, old)| old.checked_add(1) == Some(new))
            && parse_rfc3339_ms(&self.start).is_some_and(|start| start >= end)
            && self.observed_ms >= prev.observed_ms && self.observed_ms <= end + 2500.0
            && self.counters == prev.counters
    }
}

pub fn saved_entries(battles: &Path) -> std::io::Result<Vec<SavedEntry>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(battles)? {
        let entry = entry?;
        if !is_recording_directory(&entry.path()) { continue; }
        if let Some(file) = saved_file(&entry.path()) {
            entries.push(SavedEntry { info: HistoryInfo::read(&file), file });
        }
    }
    let key = |e: &SavedEntry| e.info.as_ref().map(|v| v.observed_ms as i64);
    entries.sort_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.file.cmp(&b.file)));
    let mut visible: Vec<SavedEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.info.as_ref().zip(visible.last().and_then(|prev| prev.info.as_ref()))
            .is_some_and(|(next, prev)| next.carried_from(prev))
        {
            continue;
        }
        visible.push(entry);
    }
    Ok(visible)
}

pub fn saved_fights(bundle: &AppConfigBundle, dir: &Path) -> Result<Vec<OverlayEncounterView>> {
    let battles = dir.join("battles");
    if !battles.is_dir() { return Ok(Vec::new()); }
    let mut views = Vec::new();
    for entry in saved_entries(&battles)? {
        if let Some(v) = load_saved_view(bundle, &entry.file)? {
            let sum = v.actors.iter().filter(|a| !a.is_mechanic).map(|a| a.damage).sum::<f64>();
            ensure!(v.total_damage.is_finite() && (sum - v.total_damage).abs() < 1e-6, "damage mismatch");
            views.push(v);
        }
    }
    Ok(views)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_explicit_positive_settlements_can_omit_the_space_hash() {
        let mut b = json!({"status":"interrupted","source":{"sessionId":"s"},
            "clock":{"timingBasis":"estimated-from-settled-statistics","npcNo":1,"endObservedAt":null,
                "startObservedAt":"2026-01-01T00:00:00Z"},
            "statistics":{"observedAt":"2026-01-01T00:00:10Z","npcNo":1,"timeCostSeconds":10,
                "actors":[{"idHash":"actor","damage":100}]}});
        let row = battle_snapshot(&b).unwrap();
        let info = HistoryInfo::from_row(&row, &Value::Null).unwrap();
        assert!(info.clock.is_none());
        assert_eq!(info.start, "2026-01-01T00:00:00Z");
        for (key, value) in [
            ("/status", json!("active")), ("/statistics/timeCostSeconds", json!(0)),
            ("/statistics/timeCostSeconds", json!(15)), ("/clock/timingBasis", json!("observed")),
            ("/clock/npcNo", json!(2)), ("/clock/endObservedAt", json!("2026-01-01T00:00:09Z")),
        ] {
            let mut changed = b.clone();
            *changed.pointer_mut(key).unwrap() = value;
            assert!(battle_snapshot(&changed).is_err());
        }
        b["clock"]["sessionId"] = json!("wrong");
        assert!(battle_snapshot(&b).is_err());
    }

    #[test]
    fn only_a_confirmed_copy_after_an_ended_battle_is_hidden() {
        let row = json!({"source":{"sessionId":"s"}, "npcNo":1, "sequence":12,
            "observedAt":"2026-01-01T00:00:11.100Z", "timeCostSeconds":0.0,
            "encounterClock":{"spaceHash":"space","npcNo":1,"startObservedAt":"2026-01-01T00:00:11Z"},
            "actors":[{"idHash":"actor","damage":100,"absorbDmg":10}]});
        let attr = json!({"source":{"sessionId":"s"},"npcNo":1,"throughObservedAt":row["observedAt"],
            "encounterAnchor":row["encounterClock"]["startObservedAt"],"spaceHash":"space",
            "coverage":{"hits":0,"deferredHits":0,"transportGaps":0}});
        let mut prev = row.clone();
        prev["observedAt"] = json!("2026-01-01T00:00:10.100Z");
        prev["sequence"] = json!(11);
        prev["timeCostSeconds"] = json!(10);
        prev["encounterClock"]["startObservedAt"] = json!("2026-01-01T00:00:00Z");
        prev["encounterClock"]["endObservedAt"] = json!("2026-01-01T00:00:10Z");
        let previous = HistoryInfo::from_row(&prev, &Value::Null).unwrap();
        let copied = |r: &Value, a: &Value|
            HistoryInfo::from_row(r, a).unwrap().carried_from(&previous);
        assert!(copied(&row, &attr));
        assert!(!copied(&row, &Value::Null));
        for (key, value) in [
            ("/timeCostSeconds", json!(1)), ("/sequence", json!(13)),
            ("/actors/0/idHash", json!("other")), ("/actors/0/damage", json!(101)),
            ("/actors/0/absorbDmg", json!(11)), ("/source/sessionId", json!("other")),
            ("/encounterClock/spaceHash", json!("other")),
        ] {
            let mut changed = row.clone();
            *changed.pointer_mut(key).unwrap() = value;
            assert!(!copied(&changed, &attr));
        }
        for key in ["hits", "deferredHits", "transportGaps"] {
            let mut changed = attr.clone();
            changed["coverage"][key] = json!(1);
            assert!(!copied(&row, &changed));
        }
        let mut ended = row.clone();
        ended["encounterClock"]["endObservedAt"] = row["observedAt"].clone();
        assert!(!copied(&ended, &attr));
    }

    #[test]
    fn old_school_display_obeys_clock_session_ordinal_and_placeholder() {
        use std::io::Write;
        let cfg = Arc::new(AppConfigBundle::load(&crate::collector_engine::resolve_resources_root()).unwrap());
        let dir = std::env::temp_dir().join(format!("rust-school-history-{}", std::process::id()));
        let battle = dir.join("battles/one");
        fs::create_dir_all(&battle).unwrap();
        let snapshot = battle.join("latest.json");
        let sid = "legacy";
        let start = "2026-01-01T00:00:05Z";
        let end = "2026-01-01T00:00:09Z";
        let time = "2026-01-01T00:00:10Z";
        let row = json!({
            "source":{"sessionId":sid}, "npcNo":1, "observedAt":time, "timeCostSeconds":4.0,
            "transport":{"recordOrdinal":6},
            "encounterClock":{"spaceHash":"map","npcNo":1,"startObservedAt":start,"endObservedAt":end},
            "actors":[{"idHash":"a","damage":100.0},{"idHash":"b","damage":50.0}]
        });
        fs::write(&snapshot, row.to_string()).unwrap();
        let file = dir.join("damage-events.jsonl");
        let mut writer = fs::File::create(&file).unwrap();
        for (seq,session,actor,at,skill,amount) in [
            (1,sid,"a","2026-01-01T00:00:04Z",20301120,999),
            (2,"other","a",start,20301120,999), (3,sid,"a",start,20601113,10),
            (4,sid,"b",start,20601001,50), (5,sid,"a",end,20301120,2),
            (6,sid,"a",time,20301120,999), (7,sid,"a",end,20301120,999)
        ] {
            writeln!(writer, "{}", json!({"source":{"sessionId":session},"observedAt":at,
                "sourceActorHash":actor,"targetActorHash":"npc","amount":amount,
                "rawSkillId":skill,"rawCalcpointId":2060111201,"transportRecordOrdinal":seq})).unwrap();
        }
        drop(writer);
        let job = HistoryJob::start(cfg, snapshot.clone()).unwrap();
        let result = job.rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap().unwrap().unwrap();
        let actor = |id: &str| result.actors.iter().find(|a| a.id == id).unwrap();
        assert_eq!(actor("a").school_name.as_deref(), Some("九重春色"));
        assert!(actor("b").school_name.is_none());
        assert!(actor("a").rdps.is_none());
        assert_eq!(result.total_damage, 150.0);
        assert!(result.qi_damage.is_none());
        let cancelled = Arc::clone(&job.cancelled);
        drop(job);
        assert!(cancelled.load(Ordering::Relaxed));
        fs::remove_file(snapshot).unwrap();
        fs::remove_file(file).unwrap();
        fs::remove_dir(&battle).unwrap();
        fs::remove_dir(dir.join("battles")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn history_accepts_only_the_enclosing_battle_and_resumes_the_last_live_frame() {
        let mut battle = json!({
            "source":{"sessionId":"s"},
            "clock":{"spaceHash":"space","npcNo":1,"startObservedAt":"2026-01-01T00:00:00Z"},
            "statistics":{"observedAt":"2026-01-01T00:00:10Z","npcNo":1,"timeCostSeconds":10.0,
                "actors":[{"idHash":"a","damage":250}]}
        });
        let cfg = AppConfigBundle::load(&crate::collector_engine::resolve_resources_root()).unwrap();
        let mut reader = HistoryReader::default();
        reader.ingest(&battle_snapshot(&battle).unwrap()).unwrap();
        let saved = reader.view(&cfg, None).unwrap();
        assert_eq!(saved.total_damage, 250.0);
        assert_eq!(saved.total_dps, Some(25.0));
        battle["statistics"]["source"] = json!({"sessionId":"elsewhere"});
        assert!(battle_snapshot(&battle).is_err());
        battle["statistics"]["source"] = json!({"sessionId":"s","gameData":null});
        assert!(battle_snapshot(&battle).is_err());

        let mut cache = LiveDuringReplay::default();
        let mut state = MainOverlayState::default();
        let mut live = saved.clone();
        live.encounter_id = "live".into();
        assert!(!cache.update(&mut state, None));
        assert!(cache.update(&mut state, Some(live.clone())));
        // A repeated heartbeat does not cause another Direct2D paint.
        for _ in 0..500 { assert!(!cache.update(&mut state, Some(live.clone()))); }
        live.actors[0].name = "新名字".into();
        assert!(cache.update(&mut state, Some(live.clone())));
        cache.select(&mut state, saved.clone());
        cache.select(&mut state, saved.clone());
        cache.resume(&mut state);
        assert_eq!(state.view.as_ref().unwrap().encounter_id, "live");
        cache.select(&mut state, saved.clone());
        live.encounter_id = "new".into();
        assert!(!cache.update(&mut state, Some(live)));
        assert_eq!(state.view.as_ref().unwrap().encounter_id, saved.encounter_id);
        cache.resume(&mut state);
        assert_eq!(state.view.as_ref().unwrap().encounter_id, "new");
        cache.select(&mut state, saved);
        assert!(!cache.update(&mut state, None));
        cache.resume(&mut state);
        assert!(state.view.is_none());
    }

    #[test]
    fn legacy_overlay_credit_needs_the_same_actors_snapshot_and_balanced_transfers() {
        let mut reader = HistoryReader::default();
        let start = "2020-01-01T00:00:00Z";
        let at = "2020-01-01T00:00:10Z";
        let row = json!({
            "source":{"sessionId":"s"}, "npcNo":1, "observedAt":at, "timeCostSeconds":10.0,
            "encounterClock":{"source":{"sessionId":"s"},"spaceHash":"space","npcNo":1,"startObservedAt":start},
            "actors":[{"idHash":"a","name":"示例","damage":100.0},{"idHash":"b","damage":20.0}]
        });
        reader.ingest(&row).unwrap();
        assert_eq!(reader.names["a"], "示例");
        let current = reader.model.current.as_ref().unwrap();
        let actor = |id: &str, damage: f64, given: f64, gain: f64| json!({
            "id":id,"damage":damage,"externalGain":gain,"externalGiven":given,
            "observedDamage":damage,"reconstructedDamage":0.0,"reconstructedGiven":0.0,
            "reconstructedGain":0.0,"unreconstructedDamage":0.0
        });
        let value = json!({
            "source":{"sessionId":"s"},"status":"estimated","npcNo":1,"spaceHash":"space",
            "encounterAnchor":start,"throughObservedAt":at,
            "actors":[actor("a",100.0,0.0,5.0),actor("b",20.0,5.0,0.0)],
            "transfers":[{"providerId":"b","beneficiaryId":"a","creditedDamage":5.0,"name":"test","ruleId":"r"}]
        });
        let valid = |v: &Value| SavedEstimate::deserialize(v).unwrap().display(v)
            .is_some_and(|e| e.matches(current));
        assert!(valid(&value));
        for (path, wrong) in [
            ("/actors/1/id",json!("a")), ("/actors/1/damage",json!(21)),
            ("/actors/0/externalGain",json!(6)), ("/source/sessionId",json!("other")),
            ("/spaceHash",json!("other")), ("/throughObservedAt",json!(start)),
            ("/transfers/0/providerId",json!("unknown"))
        ] {
            let mut bad = value.clone();
            *bad.pointer_mut(path).unwrap() = wrong;
            assert!(!valid(&bad));
        }
    }
}
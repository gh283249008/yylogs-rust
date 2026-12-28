//! Saved history and offline replay share this reader. Do not reassign a credit
//! estimate, name table or clock to a different session, target or snapshot.
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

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
    serde_json::from_reader(fs::File::open(path).ok()?).ok()
}

#[derive(Default)]
struct HistoryReader {
    model: CombatModel,
    schools: SchoolDisplayTracker,
    names: HashMap<String, String>,
    identity_file: Option<Value>,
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
        self.model.ingest_statistic(
            sid, "replay", obs, npc, tc, &actors, &self.names, clock.as_ref(), gd,
        );
        Ok(())
    }

    fn view(&mut self, bundle: &AppConfigBundle, credit: Option<OverlayEstimate<'_>>) -> Option<OverlayEncounterView> {
        let last = self.model.current.as_ref().or_else(|| self.model.history.last())?;
        let policy = bundle.bundle_for_game_data(last.display_game_data_sha.as_deref());
        self.model.build_overlay_view(
            0.0, false, &self.names, &self.schools, credit, policy,
            &bundle.scoped_catalog, &bundle.encounter_display_names, &bundle.schema_profiles,
        )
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
        fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
    })
}

// Some saved and exported archives only have a battle document. Its counters
// inherit the enclosing session and clock, but conflicting fields are invalid.
fn battle_snapshot(battle: &Value) -> Result<Value> {
    let sid = battle.pointer("/source/sessionId").and_then(Value::as_str)
        .filter(|s| !s.is_empty()).context("missing battle session")?;
    let clock = EncounterClock::from_record(&battle["clock"], sid).context("invalid battle clock")?;
    let mut row = battle.get("statistics").filter(|s| s.is_object())
        .context("missing battle statistics")?.clone();
    ensure!(clock.npc_no == row.get("npcNo").and_then(Value::as_i64), "battle target mismatch");
    for source in [battle.pointer("/clock/source"), row.get("source")].into_iter().flatten() {
        ensure!(source.get("sessionId").and_then(Value::as_str) == Some(sid), "battle session mismatch");
        if let Some(gd) = source.get("gameData") {
            ensure!(Some(gd) == battle.pointer("/source/gameData"), "battle version mismatch");
        }
    }
    if let Some(nested) = row.get("encounterClock") {
        ensure!(EncounterClock::from_record(nested, sid).is_some_and(|c| clock.matches(&c)),
            "battle clock mismatch");
    }
    row["source"] = battle["source"].clone();
    row["encounterClock"] = battle["clock"].clone();
    Ok(row)
}

pub fn load_saved_view(bundle: &AppConfigBundle, file: &Path) -> Result<Option<OverlayEncounterView>> {
    let dir = file.parent().context("missing capture directory")?;
    let mut reader = HistoryReader::new(dir);
    let document: Value = serde_json::from_reader(fs::File::open(file)?)?;
    let is_battle = file.file_name().is_some_and(|name| name == "battle.json");
    let row = if is_battle { battle_snapshot(&document)? } else { document };
    reader.ingest(&row)?;
    if reader.model.current.is_none() {
        return Ok(None);
    }

    // Prefer the atomic snapshot. Reading a sibling is only a fallback, and all
    // candidates have to match the actual observed counters.
    for candidate in 0..3 {
        let record = match candidate {
            0 => row.get("attributionEstimate").cloned(),
            1 => read_optional(&dir.join("attribution-estimate.json")),
            _ => read_optional(&dir.join("battle.json")).and_then(|mut b| b.get_mut("attribution").map(Value::take)),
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

pub fn saved_fights(bundle: &AppConfigBundle, dir: &Path) -> Result<Vec<OverlayEncounterView>> {
    let battles = dir.join("battles");
    if !battles.is_dir() { return Ok(Vec::new()); }
    let mut entries = Vec::new();
    for entry in fs::read_dir(battles)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        if let Some(snapshot) = saved_file(&entry.path()) { entries.push(snapshot); }
    }
    entries.sort();
    let mut views = Vec::new();
    for file in entries {
        if let Some(v) = load_saved_view(bundle, &file)? {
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
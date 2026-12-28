use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use yysls_config::{
    EncounterDisplayNamesConfig, RdpsRuleBundle, SchemaProfilesCatalog, ScopedCatalog,
};
use yysls_domain::attribution_stream::BuffIntervalRecord;
use yysls_domain::encounter_meta::resolve_encounter_display_identity;

use crate::yylogs_pkg::{SourceReader, UploadFormatLimits};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannedSession {
    pub id: String,
    pub session_dir: PathBuf,
    pub date: String,
    pub time: String,
    pub capture: PathBuf,
    pub original_capture: PathBuf,
    pub statistics_only: bool,
    pub needs_recovery: bool,
    pub interrupted: bool,
    pub raw_bytes: u64,
    pub battle_count: Option<usize>,
    pub requires_schema_repair: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BattleDifficulty {
    pub mode: String,
    pub basis: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buff_no: Option<i64>,
}

impl BattleDifficulty {
    pub fn normal_default() -> Self {
        Self {
            mode: "normal".to_string(),
            basis: "user-default-without-blood-sacrifice".to_string(),
            buff_no: None,
        }
    }
}

pub fn challenge_buff_ids(policy: &RdpsRuleBundle) -> HashSet<i64> {
    policy
        .policy
        .rules
        .iter()
        .filter(|(_, r)| r.family == "xueji")
        .filter_map(|(k, _)| k.parse::<i64>().ok())
        .collect()
}

pub fn observed_difficulty(
    intervals: &[BuffIntervalRecord],
    start_ms: f64,
    end_ms: f64,
    players: &[String],
    challenge_ids: &HashSet<i64>,
) -> BattleDifficulty {
    if !start_ms.is_finite() || !end_ms.is_finite() || end_ms < start_ms {
        return BattleDifficulty::normal_default();
    }
    let roster: HashSet<&str> = players.iter().map(String::as_str).collect();
    if let Some(found) = intervals.iter().find(|iv| {
        challenge_ids.contains(&iv.buff_no)
            && roster.contains(iv.target_actor_hash.as_str())
            && iv.start_ms.is_finite()
            && iv.start_ms <= end_ms
            && iv.end_ms > start_ms
    }) {
        BattleDifficulty {
            mode: "challenge".to_string(),
            basis: "observed-blood-sacrifice".to_string(),
            buff_no: Some(found.buff_no),
        }
    } else {
        BattleDifficulty::normal_default()
    }
}

pub fn identity_difficulty(
    identity_name: Option<&str>,
    identity_diff: Option<&BattleDifficulty>,
) -> BattleDifficulty {
    if let Some(d) = identity_diff {
        if d.mode == "normal" || d.mode == "challenge" {
            return d.clone();
        }
    }
    if identity_name.is_some_and(|n| n.ends_with("（挑战模式）")) {
        return BattleDifficulty {
            mode: "challenge".to_string(),
            basis: "confirmed-identity".to_string(),
            buff_no: None,
        };
    }
    BattleDifficulty::normal_default()
}

pub fn battle_difficulty(
    battle: &Value,
    identity_name: Option<&str>,
    identity_diff: Option<&BattleDifficulty>,
    challenge_ids: &HashSet<i64>,
) -> BattleDifficulty {
    let a = battle.get("attribution");
    let c = battle.get("clock");
    let start = c
        .and_then(|v| v.get("startObservedAt"))
        .and_then(Value::as_str)
        .and_then(parse_ms);
    let cutoff = a
        .and_then(|v| v.get("throughObservedAt"))
        .and_then(Value::as_str)
        .and_then(parse_ms);
    let stats_cutoff = battle
        .get("statistics")
        .and_then(|v| v.get("observedAt"))
        .and_then(Value::as_str)
        .and_then(parse_ms);

    let battle_sid = battle
        .get("source")
        .and_then(|s| s.get("sessionId"))
        .and_then(Value::as_str);
    let attr_sid = a
        .and_then(|v| v.get("source"))
        .and_then(|s| s.get("sessionId"))
        .and_then(Value::as_str);

    if let (Some(a), Some(start), Some(cutoff)) = (a, start, cutoff) {
        if attr_sid.is_some()
            && attr_sid == battle_sid
            && a.get("encounterAnchor") == c.and_then(|v| v.get("startObservedAt"))
            && a.get("npcNo") == c.and_then(|v| v.get("npcNo"))
            && cutoff >= start
            && stats_cutoff.map(|sc| cutoff <= sc).unwrap_or(true)
        {
            if let Some(d) = a.get("difficulty") {
                let mode = d.get("mode").and_then(Value::as_str);
                let basis = d.get("basis").and_then(Value::as_str);
                let buff_no = d.get("buffNo").and_then(Value::as_i64);
                if mode == Some("challenge")
                    && basis == Some("observed-blood-sacrifice")
                    && buff_no.is_some_and(|n| challenge_ids.contains(&n))
                {
                    return BattleDifficulty {
                        mode: "challenge".to_string(),
                        basis: "observed-blood-sacrifice".to_string(),
                        buff_no,
                    };
                }
            }
            if let Some(transfers) = a.get("transfers").and_then(Value::as_array) {
                let has_xueji = transfers.iter().any(|t| {
                    let rule_id = t
                        .get("ruleId")
                        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
                    rule_id.is_some_and(|id| challenge_ids.contains(&id))
                        && t.get("providerId").and_then(Value::as_str) == Some("mechanic:xueji")
                        && t.get("creditedDamage").and_then(Value::as_f64).unwrap_or(0.0) > 0.0
                });
                if has_xueji {
                    return BattleDifficulty {
                        mode: "challenge".to_string(),
                        basis: "observed-blood-sacrifice-transfer".to_string(),
                        buff_no: None,
                    };
                }
            }
        }
    }
    identity_difficulty(identity_name, identity_diff)
}

pub fn difficulty_name(name: &str, diff: &BattleDifficulty) -> String {
    let base = if name.is_empty() { "未命名首领" } else { name };
    let stripped = base
        .strip_suffix("（普通模式）")
        .or_else(|| base.strip_suffix("（挑战模式）"))
        .or_else(|| base.strip_suffix("（普通竞速）"))
        .unwrap_or(base);
    if diff.mode == "challenge" {
        format!("{stripped}（挑战模式）")
    } else {
        format!("{stripped}（普通模式）")
    }
}

pub fn resolve_battle_name(
    battle: &Value,
    schemas: &SchemaProfilesCatalog,
    scoped: &ScopedCatalog,
    display_names: &EncounterDisplayNamesConfig,
    challenge_ids: &HashSet<i64>,
) -> (String, BattleDifficulty) {
    let _valid_presets: HashSet<u32> = schemas.profiles.values().map(|p| p.count).collect();
    let ctx = battle.get("clock").and_then(|c| c.get("identityContext"));
    let npc_no = battle
        .get("clock")
        .and_then(|c| c.get("npcNo"))
        .or_else(|| battle.get("statistics").and_then(|s| s.get("npcNo")))
        .and_then(Value::as_i64);
    let game_data_sha = battle
        .get("source")
        .and_then(|s| s.get("gameData"))
        .and_then(|g| g.get("manifestSha256"))
        .and_then(Value::as_str);

    let mut identity_name: Option<String> = None;
    let mut identity_diff: Option<BattleDifficulty> = None;

    if let (Some(ctx_val), Some(npc)) = (ctx, npc_no) {
        if let Some(disp) = resolve_encounter_display_identity(
            scoped,
            display_names,
            schemas,
            ctx_val,
            npc,
            game_data_sha,
        ) {
            if let Some(d) = disp.difficulty {
                identity_diff = Some(BattleDifficulty {
                    mode: d.mode,
                    basis: d.basis,
                    buff_no: d.buff_no,
                });
            }
            identity_name = Some(disp.boss_name);
        }
    }

    let diff = battle_difficulty(
        battle,
        identity_name.as_deref(),
        identity_diff.as_ref(),
        challenge_ids,
    );
    let fallback = match npc_no {
        Some(n) => format!("未命名首领 · npcNo {n}"),
        None => "未命名首领".to_string(),
    };
    let name = difficulty_name(identity_name.as_deref().unwrap_or(&fallback), &diff);
    (name, diff)
}

#[derive(Debug, Clone)]
pub struct LoadedBattle {
    pub entry: Value,
    pub path_key: String,
    pub battle: Value,
}

#[derive(Debug, Clone)]
pub struct BattleOutcomeInfo {
    pub outcome: Value,
    pub completion_event: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BattleSummary {
    pub index: usize,
    pub id: String,
    pub path: String,
    pub name: String,
    pub difficulty_mode: String,
    pub result: String,
    pub start_observed_at: Option<String>,
    pub duration_sec: f64,
    pub player_count: usize,
    pub total_damage: f64,
    pub status: String,
}

pub struct InspectedBattles {
    pub summaries: Vec<BattleSummary>,
    pub loaded: Vec<LoadedBattle>,
    pub outcomes: HashMap<String, BattleOutcomeInfo>,
}

pub fn compute_outcomes(
    battles: &[Value],
    outcome_events: &[Value],
) -> HashMap<String, BattleOutcomeInfo> {
    let mut map = HashMap::new();
    for battle in battles {
        let Some(bid) = battle.get("id").and_then(Value::as_str) else {
            continue;
        };
        let ctx = battle.get("clock").and_then(|c| c.get("identityContext"));
        let space = battle
            .get("clock")
            .and_then(|c| c.get("spaceHash"))
            .and_then(Value::as_str);
        let start = battle
            .get("clock")
            .and_then(|c| c.get("startObservedAt"))
            .and_then(Value::as_str)
            .and_then(parse_ms)
            .unwrap_or(f64::NAN);

        let next = battles
            .iter()
            .filter(|b| {
                b.get("clock").and_then(|c| c.get("spaceHash")).and_then(Value::as_str) == space
            })
            .filter_map(|b| {
                b.get("clock")
                    .and_then(|c| c.get("startObservedAt"))
                    .and_then(Value::as_str)
                    .and_then(parse_ms)
            })
            .filter(|&t| t > start)
            .fold(f64::INFINITY, f64::min);

        let battle_sid = battle
            .get("source")
            .and_then(|s| s.get("sessionId"))
            .and_then(Value::as_str);
        let d_sid = ctx.and_then(|c| c.get("dungeonSid"));
        let d_gid = ctx.and_then(|c| c.get("dungeonGameId"));

        let completion = outcome_events.iter().find(|e| {
            let e_sid = e
                .get("source")
                .and_then(|s| s.get("sessionId"))
                .and_then(Value::as_str);
            let e_space = e.get("spaceHash").and_then(Value::as_str);
            let e_ctx = e.get("identityContext");
            let e_ms = e
                .get("observedAt")
                .and_then(Value::as_str)
                .and_then(parse_ms)
                .unwrap_or(f64::NAN);
            e_sid == battle_sid
                && e_space == space
                && e_ctx.and_then(|c| c.get("dungeonSid")) == d_sid
                && e_ctx.and_then(|c| c.get("dungeonGameId")) == d_gid
                && e_ms >= start
                && e_ms < next
        });

        if let Some(ev) = completion {
            map.insert(
                bid.to_string(),
                BattleOutcomeInfo {
                    outcome: json!({
                        "result": "kill",
                        "basis": "server-dungeon-completed",
                        "observedAt": ev.get("observedAt").cloned().unwrap_or(Value::Null),
                        "transportRecordOrdinal": ev.get("transportRecordOrdinal").cloned().unwrap_or(Value::Null),
                    }),
                    completion_event: Some(ev.clone()),
                },
            );
        } else {
            map.insert(
                bid.to_string(),
                BattleOutcomeInfo {
                    outcome: json!({
                        "result": "wipe",
                        "basis": "no-kill-evidence-binary-policy",
                    }),
                    completion_event: None,
                },
            );
        }
    }
    map
}

pub(crate) fn load_battle_index(
    reader: &mut SourceReader,
) -> Result<(Vec<LoadedBattle>, HashMap<String, BattleOutcomeInfo>)> {
    let mut index_rows = Vec::new();
    let mut seen_paths = HashSet::new();
    reader.each_jsonl("battles/index.jsonl", None, |row| {
        if let Some(p) = row.get("path").and_then(Value::as_str).map(str::to_string) {
            anyhow::ensure!(crate::yylogs_pkg::is_valid_battle_key(&p), "无效的战斗索引路径");
            if seen_paths.insert(p.clone()) {
                index_rows.push((row, p));
            }
        }
        Ok(true)
    })?;

    let mut loaded = Vec::new();
    for (entry, path_key) in index_rows {
        let rel = format!("battles/{path_key}/battle.json");
        if let Some(battle) = reader.read_json(&rel)? {
            loaded.push(LoadedBattle {
                entry,
                path_key,
                battle,
            });
        }
    }

    let mut outcome_events = Vec::new();
    for source in ["fight-outcome-events.jsonl", "encounter-events.jsonl"] {
        if !reader.has(source) { continue; }
        reader.each_jsonl(
            source,
            Some("dungeon-completed"),
            |row| {
                if row.get("kind").and_then(Value::as_str) == Some("dungeon-completed")
                    && row.get("initial").and_then(Value::as_bool) == Some(false)
                    && row.get("spaceHash").and_then(Value::as_str).is_some_and(|v| !v.is_empty())
                    && row.get("observedAt").and_then(Value::as_str).and_then(parse_ms).is_some()
                {
                    outcome_events.push(row);
                }
                Ok(true)
            },
        )?;
    }

    let raw_battles: Vec<Value> = loaded.iter().map(|x| x.battle.clone()).collect();
    let outcomes = compute_outcomes(&raw_battles, &outcome_events);

    Ok((loaded, outcomes))
}

pub fn inspect_reader_battles(
    reader: &mut SourceReader,
    schemas: &SchemaProfilesCatalog,
    scoped: &ScopedCatalog,
    display_names: &EncounterDisplayNamesConfig,
    challenge_ids: &HashSet<i64>,
) -> Result<InspectedBattles> {
    let (loaded, outcomes) = load_battle_index(reader)?;
    let mut summaries = Vec::with_capacity(loaded.len());
    for (idx, item) in loaded.iter().enumerate() {
        let b = &item.battle;
        let bid = b
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&item.path_key)
            .to_string();
        let (name, diff) = resolve_battle_name(b, schemas, scoped, display_names, challenge_ids);
        let start_iso = b
            .get("clock")
            .and_then(|c| c.get("startObservedAt"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let start_ms = start_iso.as_deref().and_then(parse_ms).unwrap_or(f64::NAN);
        let end_ms = b
            .get("clock")
            .and_then(|c| c.get("endObservedAt")).filter(|v| v.is_string())
            .or_else(|| b.get("statistics").and_then(|s| s.get("observedAt")))
            .and_then(Value::as_str)
            .and_then(parse_ms)
            .unwrap_or(f64::NAN);
        let server_sec = b
            .get("statistics")
            .and_then(|s| s.get("timeCostSeconds"))
            .and_then(Value::as_f64)
            .filter(|&v| v > 0.0);
        let reception_sec = if start_ms.is_finite() && end_ms.is_finite() && end_ms >= start_ms {
            (end_ms - start_ms) / 1000.0
        } else {
            0.0
        };
        let actors = b
            .get("statistics")
            .and_then(|s| s.get("actors"))
            .and_then(Value::as_array);
        let player_count = actors.map(|a| a.len()).unwrap_or(0);
        let total_damage: f64 = actors
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.get("damage").and_then(Value::as_f64))
                    .sum()
            })
            .unwrap_or(0.0);
        let result = outcomes
            .get(&bid)
            .and_then(|o| o.outcome.get("result"))
            .and_then(Value::as_str)
            .unwrap_or("wipe")
            .to_string();
        let status = b
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("active")
            .to_string();

        summaries.push(BattleSummary {
            index: idx + 1,
            id: bid,
            path: item.path_key.clone(),
            name,
            difficulty_mode: diff.mode,
            result,
            start_observed_at: start_iso,
            duration_sec: server_sec.unwrap_or(reception_sec),
            player_count,
            total_damage,
            status,
        });
    }

    Ok(InspectedBattles {
        summaries,
        loaded,
        outcomes,
    })
}

pub fn requires_schema_repair(capture_dir: &Path, schemas: &SchemaProfilesCatalog) -> bool {
    let manifest_path = capture_dir.join("manifest.json");
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let Some(recorded) = manifest.get("propertySchemaProfile") else {
        return false;
    };
    let Some(gd_sha) = manifest
        .get("gameData")
        .and_then(|g| g.get("manifestSha256"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let Some(build_sha) = recorded.get("clientBuildSha256").and_then(Value::as_str) else {
        return false;
    };
    let Some(recorded_count) = recorded.get("count").and_then(Value::as_u64) else {
        return false;
    };
    if let Some(by_build) = schemas.by_game_data_sha256.get(gd_sha) {
        if let Some(pid) = by_build.get(build_sha) {
            if let Some(prof) = schemas.profiles.get(pid) {
                return prof.count as u64 != recorded_count;
            }
        }
    }
    false
}

pub fn is_recording_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !crate::yylogs_pkg::is_link(&m))
}

pub fn is_recording_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !crate::yylogs_pkg::is_link(&m))
}

pub fn find_battle_capture(original_capture: &Path) -> Option<PathBuf> {
    if !is_recording_directory(original_capture) { return None; }
    let mut options = vec![original_capture.to_owned(), original_capture.join("statistics-only")];
    if let Some(dir) = original_capture.parent() { options.push(dir.join("recovered-capture")); }
    options.into_iter().find(|dir| {
        is_recording_directory(dir) && is_recording_directory(&dir.join("battles"))
            && is_recording_file(&dir.join("battles/index.jsonl"))
    })
}

pub fn can_recover_statistics_only(original_capture: &Path) -> bool {
    original_capture.join("completion.json").is_file() && (
        original_capture.join("statistics.jsonl").is_file()
        || original_capture.join("latest.json").is_file()
    )
}

fn estimate_capture_bytes(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".jsonl") || name.ends_with(".json") {
            if let Ok(m) = entry.metadata() {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

fn count_index_lines(capture: &Path) -> Option<usize> {
    let f = File::open(capture.join("battles/index.jsonl")).ok()?;
    let rdr = BufReader::new(f);
    let count = rdr
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .count();
    Some(count)
}

fn parse_session_dir_timestamp(name: &str) -> Option<DateTime<Utc>> {
    // Format: YYYY-MM-DDTHH-MM-SS-MMMZ...
    if name.len() < 24 || !name.as_bytes()[..24].is_ascii() {
        return None;
    }
    let b = name.as_bytes();
    if b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b'-'
        && b[16] == b'-'
        && b[19] == b'-'
        && b[23] == b'Z'
    {
        let iso = format!(
            "{}T{}:{}:{}.{}Z",
            &name[0..10],
            &name[11..13],
            &name[14..16],
            &name[17..19],
            &name[20..23]
        );
        return DateTime::parse_from_rfc3339(&iso)
            .ok()
            .map(|d| d.with_timezone(&Utc));
    }
    None
}

pub(crate) fn interrupted_session(capture: &Path) -> bool {
    let Some(completion) = File::open(capture.join("completion.json")).ok()
        .and_then(|file| serde_json::from_reader::<_, Value>(file).ok())
        .filter(Value::is_object) else { return true };
    // Legacy completion records include failed, but no drainComplete.
    let failed = completion.get("failed");
    let drained = completion.get("drainComplete");
    (failed.is_none() && drained.is_none())
        || failed.is_some_and(|v| v.as_bool() != Some(false))
        || drained.is_some_and(|v| v.as_bool() != Some(true))
}

pub fn scan_sessions(root: &Path, schemas: &SchemaProfilesCatalog) -> Vec<ScannedSession> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_dir() || crate::yylogs_pkg::is_link(&meta) {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let session_dir = entry.path();
        let original = session_dir.join("capture");
        if !is_recording_directory(&original) {
            continue;
        }
        let indexed = find_battle_capture(&original);
        if indexed.is_none() && !can_recover_statistics_only(&original) {
            continue;
        }
        let statistics_only = indexed.as_deref() != Some(original.as_path());
        let needs_recovery = indexed.is_none();
        let capture = indexed.clone().unwrap_or_else(|| original.clone());

        let dt_utc = parse_session_dir_timestamp(&id).unwrap_or_else(|| {
            fs::metadata(&capture)
                .and_then(|m| m.modified())
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| DateTime::<Utc>::from(std::time::SystemTime::now()))
        });
        let local_dt = local_wall_time(dt_utc);
        let date = local_dt.format("%Y-%m-%d").to_string();
        let time = local_dt.format("%H:%M:%S").to_string();
        let raw_bytes = estimate_capture_bytes(&original);
        let battle_count = indexed.as_deref().and_then(count_index_lines);
        let interrupted = interrupted_session(&original);
        let repair = requires_schema_repair(&original, schemas);

        out.push(ScannedSession {
            id,
            session_dir,
            date,
            time,
            capture,
            original_capture: original,
            statistics_only,
            needs_recovery,
            interrupted,
            raw_bytes,
            battle_count,
            requires_schema_repair: repair,
        });
    }
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out
}

pub fn inspect_source_battles(
    source: &Path,
    recover_tail: bool,
    limits: &UploadFormatLimits,
    schemas: &SchemaProfilesCatalog,
    scoped: &ScopedCatalog,
    display_names: &EncounterDisplayNamesConfig,
    challenge_ids: &HashSet<i64>,
) -> Result<InspectedBattles> {
    let mut reader = SourceReader::open(source, recover_tail, limits.clone())?;
    inspect_reader_battles(&mut reader, schemas, scoped, display_names, challenge_ids)
}

pub fn parse_ms(iso: &str) -> Option<f64> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.timestamp_millis() as f64)
}

// The tray and uploader must use the same local date, including the time
// zone rules that applied on the day of a saved fight.
fn local_wall_time(utc: DateTime<Utc>) -> NaiveDateTime {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTimeEx;
    let source = SYSTEMTIME {
        wYear: utc.year() as u16, wMonth: utc.month() as u16, wDay: utc.day() as u16,
        wHour: utc.hour() as u16, wMinute: utc.minute() as u16, wSecond: utc.second() as u16,
        wMilliseconds: utc.timestamp_subsec_millis() as u16, ..Default::default()
    };
    let mut dest = SYSTEMTIME::default();
    if unsafe { SystemTimeToTzSpecificLocalTimeEx(None, &source, &mut dest) }.is_ok() {
        if let Some(dt) = NaiveDate::from_ymd_opt(dest.wYear.into(), dest.wMonth.into(), dest.wDay.into())
            .and_then(|date| date.and_hms_milli_opt(dest.wHour.into(), dest.wMinute.into(),
                dest.wSecond.into(), dest.wMilliseconds.into()))
        {
            return dt;
        }
    }
    utc.naive_utc()
}

pub fn local_fight_time(iso: &str) -> Option<String> {
    let utc = DateTime::parse_from_rfc3339(iso).ok()?.with_timezone(&Utc);
    Some(local_wall_time(utc).format("%Y-%m-%d %H:%M:%S").to_string())
}

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn tray_and_session_list_show_the_same_local_instant_across_midnight() {
        let ts = parse_session_dir_timestamp("2026-12-28T19-10-32-120Z-test").unwrap();
        let label = local_wall_time(ts).format("%Y-%m-%d %H:%M:%S").to_string();
        assert_eq!(local_fight_time("2026-12-28T19:10:32.120Z"), Some(label.clone()));
        assert_eq!(local_fight_time("2026-12-29T03:10:32.120+08:00"), Some(label));
        assert!(local_fight_time("invalid").is_none());
    }
}

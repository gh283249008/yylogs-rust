use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use yysls_config::{
    ActivityLeadInRule, ActivityLeadInsConfig, ActiveBaselineProfile, EncounterDisplayNamesConfig,
    RdpsRuleBundle, SchemaProfilesCatalog, ScopedCatalog,
};
use yysls_domain::attribution_stream::{
    CumulativeCounterActor, CumulativeCounterSnapshot, SimpleRdpsStream,
};
use yysls_domain::personal_buffs::PersonalBuffEngine;
use yysls_domain::recorded::RecordedDamageTracker;

use crate::session_scan::{
    battle_difficulty, challenge_buff_ids, difficulty_name, inspect_reader_battles,
    observed_difficulty, parse_ms, resolve_battle_name, LoadedBattle,
};
use crate::yylogs_pkg::{
    assemble_yylogs_file, GzipMemberWriter, PackageBuildResult, PackageManifest, ProgressEvent,
    SourceReader, UploadFormatLimits, PARSED_META_FILE, PARSED_MODE,
};

#[cfg(test)]
#[path = "saved_counter_tests.rs"]
mod saved_counter_tests;

#[path = "history_settlement.rs"]
mod history_settlement;
pub use history_settlement::restore_history_settlement;

const REPORT_SCHEMA_VERSION: u32 = 1;
const PRE_START_MS: f64 = 5000.0;
const POST_END_MS: f64 = 1500.0;
const SPILL_FIELDS: [&str; 8] = [
    "series",
    "attributionSeries",
    "hits",
    "heals",
    "buffRows",
    "qi",
    "resources",
    "attributes",
];
const SECTION_CHUNK_SIZE: usize = 256;
const MAX_SECTION_LINE_BYTES: usize = 256 * 1024;
const SPILL_FIELD_BYTES: usize = 128 * 1024;
const SPILL_PENDING_BYTES: usize = 4 * 1024 * 1024;

pub struct PreparserContext<'a> {
    /// One real preparation timestamp per package. A pending upload reuses it
    /// when rebuilding this package, without changing any in-game clocks.
    pub published_at: String,
    pub schemas: &'a SchemaProfilesCatalog,
    pub scoped: &'a ScopedCatalog,
    pub display_names: &'a EncounterDisplayNamesConfig,
    pub activity_lead_ins: &'a ActivityLeadInsConfig,
    pub rdps_legacy: &'a RdpsRuleBundle,
    pub rdps_v49: &'a RdpsRuleBundle,
    pub baseline: &'a ActiveBaselineProfile,
    pub limits: UploadFormatLimits,
}

impl<'a> PreparserContext<'a> {
    fn bundle_for_game_data(&self, game_data: Option<&Value>) -> (&'a RdpsRuleBundle, bool) {
        if let Some(Some(sha)) = manifest_marker(game_data) {
            if self.rdps_v49.policy.manifest_sha256.as_deref() == Some(sha) {
                return (self.rdps_v49, true);
            }
        }
        (self.rdps_legacy, false)
    }
}

// Unversioned archives and an explicit unknown HD have different historical rules.
fn manifest_marker(game_data: Option<&Value>) -> Option<Option<&str>> {
    game_data.map(|v| {
        v.as_object()
            .filter(|m| m.len() == 1)
            .and_then(|m| m.get("manifestSha256"))
            .and_then(Value::as_str)
            .filter(|s| yysls_config::crypto::is_sha256_hex(s))
    })
}

// The original recorder wrote flags as base-10 strings. Never round an ID via f64.
fn integer_field(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn damage_flags(row: &Value) -> Option<i64> {
    let field = row.get("damageFlags")?;
    let flags = integer_field(field)?;
    if field.as_str().is_some_and(|s| s != flags.to_string()) {
        return None;
    }
    (0..=9_007_199_254_740_991).contains(&flags).then_some(flags)
}

fn hit_type(flags: Option<i64>) -> &'static str {
    let Some(f) = flags else {
        return "unknown";
    };
    if f < 0 {
        return "unknown";
    }
    match f / 16_777_216 {
        0 => "normal",
        1 => "abrasion",
        2 => "bash",
        4 => "crit",
        8 => "critHeal",
        16 => "evade",
        _ => "unknown",
    }
}

fn ordinal_of(r: &Value) -> Option<u64> {
    r.get("transportRecordOrdinal")
        .or_else(|| r.get("transport").and_then(|t| t.get("recordOrdinal")))
        .and_then(Value::as_u64)
}

fn known_gap(r: &Value) -> bool {
    if let Some(h) = r.get("health") {
        if h.get("gap").and_then(Value::as_bool).unwrap_or(false)
            || h.get("lastGap").map(|v| !v.is_null()).unwrap_or(false)
            || h.get("recoveredGaps").and_then(Value::as_u64).unwrap_or(0) > 0
        {
            return true;
        }
    }
    if r.get("clock")
        .and_then(|c| c.get("transportGaps"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
    {
        return true;
    }
    if r.get("encounterClock")
        .and_then(|c| c.get("transportGaps"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
    {
        return true;
    }
    if let Some(attr) = r.get("attribution") {
        if attr
            .get("coverage")
            .and_then(|c| c.get("transportGaps"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
        {
            return true;
        }
        if attr
            .get("reasons")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|x| {
                    x.as_str()
                        .is_some_and(|s| s.contains("buff_state_unknown_after_transport_gap"))
                })
            })
        {
            return true;
        }
    }
    false
}

struct OpenActivity {
    buff_no: i64,
    skill_id: String,
    target_actor_hash: String,
    source_actor_hash: String,
    observed_at_ms: f64,
    ordinal: u64,
    start_timestamp_seconds: f64,
    duration_seconds: f64,
    rule_id: String,
    hit_skill_ids: Vec<i64>,
}

struct ActivityPair {
    actor: String,
    rule_id: String,
    skill_id: String,
    hit_skill_ids: Vec<i64>,
    start: f64,
    end: f64,
    start_ordinal: u64,
    end_ordinal: u64,
    duration_seconds: f64,
}

struct ActivityTracker<'a> {
    index: HashMap<(i64, String), &'a ActivityLeadInRule>,
    open: HashMap<String, OpenActivity>,
    pairs: Vec<ActivityPair>,
}

impl<'a> ActivityTracker<'a> {
    fn new(cfg: &'a ActivityLeadInsConfig) -> Self {
        let mut index = HashMap::new();
        for rule in &cfg.rules {
            index.insert((rule.buff_no, rule.source_skill_id.to_string()), rule);
        }
        Self {
            index,
            open: HashMap::new(),
            pairs: Vec::new(),
        }
    }

    fn observe(&mut self, r: &Value) {
        let kind = r.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind.contains("clear")
            || kind.contains("aoi")
            || kind.contains("leave")
            || kind.contains("gap")
        {
            let actor = r
                .get("targetActorHash")
                .or_else(|| r.get("actorHash"))
                .and_then(Value::as_str);
            if let Some(act) = actor {
                self.open.retain(|_, v| v.target_actor_hash != act);
            } else {
                self.open.clear();
            }
            return;
        }

        let target = r.get("targetActorHash").and_then(Value::as_str).unwrap_or("");
        let bag = r.get("bag").and_then(Value::as_str).unwrap_or("");
        let inst = r.get("buffInstanceHash").and_then(Value::as_str).unwrap_or("");
        let key = format!("{target}:{bag}:{inst}");
        let buff_no = r.get("buffNo").and_then(Value::as_i64);
        let skill_id_str = r.get("skill_id").and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let source = r.get("sourceActorHash").and_then(Value::as_str);

        if kind == "apply_candidate" {
            self.open.remove(&key);
            let (Some(bno), Some(sk)) = (buff_no, skill_id_str) else {
                return;
            };
            let Some(&rule) = self.index.get(&(bno, sk.clone())) else {
                return;
            };
            let initial = r.get("initial").and_then(Value::as_bool).unwrap_or(false);
            let complete = r
                .get("completeFields")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let obs_ms = r
                .get("observedAt")
                .and_then(Value::as_str)
                .and_then(parse_ms);
            let ord = r.get("transportRecordOrdinal").and_then(Value::as_u64);
            let st = r.get("startTimestampSeconds").and_then(Value::as_f64);
            let dur = r.get("durationSeconds").and_then(Value::as_f64);
            if initial
                || !complete
                || target.is_empty()
                || inst.is_empty()
                || source != Some(target)
                || !matches!(bag, "ac_buffs" | "oc_buffs")
            {
                return;
            }
            let (Some(obs_ms), Some(ord), Some(st), Some(dur)) = (obs_ms, ord, st, dur) else {
                return;
            };
            if !obs_ms.is_finite() || !st.is_finite() || !dur.is_finite() {
                return;
            }
            self.open.insert(
                key,
                OpenActivity {
                    buff_no: bno,
                    skill_id: sk,
                    target_actor_hash: target.to_string(),
                    source_actor_hash: target.to_string(),
                    observed_at_ms: obs_ms,
                    ordinal: ord,
                    start_timestamp_seconds: st,
                    duration_seconds: dur,
                    rule_id: rule.id.clone(),
                    hit_skill_ids: rule.hit_skill_ids.clone(),
                },
            );
            return;
        }

        let Some(before) = self.open.get(&key) else {
            return;
        };
        let same_state = buff_no == Some(before.buff_no)
            && skill_id_str.as_deref() == Some(before.skill_id.as_str())
            && target == before.target_actor_hash
            && source == Some(before.source_actor_hash.as_str());
        let source_changed = r
            .get("sourceChanged")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let st_mismatch = kind != "remove_candidate"
            && r.get("startTimestampSeconds").and_then(Value::as_f64)
                != Some(before.start_timestamp_seconds);
        if kind == "snapshot"
            || !same_state
            || source_changed
            || st_mismatch
            || !matches!(kind, "update" | "field_patch" | "remove_candidate")
        {
            self.open.remove(&key);
            return;
        }
        if kind != "remove_candidate" {
            return;
        }
        let Some(before) = self.open.remove(&key) else {
            return;
        };
        let Some(end_ms) = r
            .get("observedAt")
            .and_then(Value::as_str)
            .and_then(parse_ms)
        else {
            return;
        };
        let Some(end_ord) = r.get("transportRecordOrdinal").and_then(Value::as_u64) else {
            return;
        };
        if !(end_ms > before.observed_at_ms) || end_ord < before.ordinal {
            return;
        }
        self.pairs.push(ActivityPair {
            actor: before.target_actor_hash,
            rule_id: before.rule_id,
            skill_id: before.skill_id,
            hit_skill_ids: before.hit_skill_ids,
            start: before.observed_at_ms,
            end: end_ms,
            start_ordinal: before.ordinal,
            end_ordinal: end_ord,
            duration_seconds: before.duration_seconds,
        });
    }
}

fn settled_candidate(battle: &Value, row: &Value) -> Option<Value> {
    let a = battle.get("attribution")?;
    let end = battle
        .get("clock")
        .and_then(|c| c.get("endObservedAt"))
        .and_then(Value::as_str)
        .and_then(parse_ms)?;
    let at = row.get("observedAt").and_then(Value::as_str).and_then(parse_ms)?;
    let stat_at = battle
        .get("statistics")
        .and_then(|s| s.get("observedAt"))
        .and_then(Value::as_str)
        .and_then(parse_ms)?;
    let through = a
        .get("throughObservedAt")
        .and_then(Value::as_str)
        .and_then(parse_ms)?;
    if at < end
        || at > stat_at
        || at > through
        || a.get("status").and_then(Value::as_str) != Some("estimated")
        || a.get("encounterAnchor") != battle.get("clock").and_then(|c| c.get("startObservedAt"))
        || a.get("npcNo") != battle.get("clock").and_then(|c| c.get("npcNo"))
        || a.get("source").and_then(|s| s.get("sessionId"))
            != battle.get("source").and_then(|s| s.get("sessionId"))
        || row.get("npcNo") != battle.get("clock").and_then(|c| c.get("npcNo"))
    {
        return None;
    }
    let tc = row.get("timeCostSeconds").and_then(Value::as_f64)?;
    let btc = battle
        .get("statistics")
        .and_then(|s| s.get("timeCostSeconds"))
        .and_then(Value::as_f64)?;
    if !(tc > 0.0) || tc != btc {
        return None;
    }
    let exp_actors = a.get("actors").and_then(Value::as_array)?;
    let row_actors = row.get("actors").and_then(Value::as_array)?;
    if exp_actors.is_empty() || row_actors.len() != exp_actors.len() {
        return None;
    }
    let expected: HashMap<&str, f64> = exp_actors
        .iter()
        .filter_map(|x| Some((x.get("id")?.as_str()?, x.get("damage")?.as_f64()?)))
        .collect();
    if expected.len() != exp_actors.len() {
        return None;
    }
    let mut seen = HashSet::new();
    for x in row_actors {
        let id = x.get("idHash").and_then(Value::as_str)?;
        let dmg = x.get("damage").and_then(Value::as_f64)?;
        if !seen.insert(id) || expected.get(id) != Some(&dmg) {
            return None;
        }
    }
    Some(json!({
        "observedAt": row.get("observedAt").cloned().unwrap_or(Value::Null),
        "npcNo": row.get("npcNo").cloned().unwrap_or(Value::Null),
        "timeCostSeconds": row.get("timeCostSeconds").cloned().unwrap_or(Value::Null),
        "actors": row.get("actors").cloned().unwrap_or_else(|| json!([])),
        "sequence": row.get("sequence").cloned().unwrap_or(Value::Null),
    }))
}

fn observed_settlement_candidate(
    battle: &Value,
    row: &Value,
    schemas: &SchemaProfilesCatalog,
) -> Option<Value> {
    let original = battle.get("statistics")?;
    if original.get("timeCostSeconds").and_then(Value::as_f64) != Some(0.0) {
        return None;
    }
    let clock = row.get("encounterClock")?;
    let at = row.get("observedAt").and_then(Value::as_str).and_then(parse_ms)?;
    let last = original
        .get("observedAt")
        .and_then(Value::as_str)
        .and_then(parse_ms)?;
    let start = battle
        .get("clock")
        .and_then(|c| c.get("startObservedAt"))
        .and_then(Value::as_str)
        .and_then(parse_ms)?;
    let b_space = battle
        .get("clock")
        .and_then(|c| c.get("spaceHash"))
        .and_then(Value::as_str)?;
    if at < start
        || at > last
        || clock.get("spaceHash").and_then(Value::as_str) != Some(b_space)
    {
        return None;
    }
    let data = battle
        .get("source")
        .and_then(|s| s.get("gameData"))
        .and_then(|g| g.get("manifestSha256"))
        .and_then(Value::as_str)?;
    let presets: HashSet<u32> = schemas
        .by_game_data_sha256
        .get(data)
        .map(|m| {
            m.values()
                .filter_map(|id| schemas.profiles.get(id).map(|p| p.count))
                .collect()
        })
        .unwrap_or_default();
    let b_preset = battle
        .get("clock")
        .and_then(|c| c.get("identityContext"))
        .and_then(|i| i.get("preset"))
        .and_then(Value::as_u64)? as u32;
    if !presets.contains(&b_preset)
        || row
            .get("source")
            .and_then(|s| s.get("gameData"))
            .and_then(|g| g.get("manifestSha256"))
            .and_then(Value::as_str)
            != Some(data)
    {
        return None;
    }
    if !(row.get("timeCostSeconds").and_then(Value::as_f64).unwrap_or(0.0) > 0.0)
        || row.get("npcNo") != battle.get("clock").and_then(|c| c.get("npcNo"))
        || clock.get("startObservedAt") != battle.get("clock").and_then(|c| c.get("startObservedAt"))
        || clock.get("source").and_then(|s| s.get("sessionId"))
            != battle.get("source").and_then(|s| s.get("sessionId"))
        || row.get("source").and_then(|s| s.get("sessionId"))
            != battle.get("source").and_then(|s| s.get("sessionId"))
    {
        return None;
    }
    let orig_actors = original.get("actors").and_then(Value::as_array)?;
    let row_actors = row.get("actors").and_then(Value::as_array)?;
    if orig_actors.is_empty() || row_actors.len() != orig_actors.len() {
        return None;
    }
    let expected: HashMap<&str, (f64, f64)> = orig_actors
        .iter()
        .filter_map(|a| {
            Some((
                a.get("idHash")?.as_str()?,
                (
                    a.get("damage").and_then(Value::as_f64).unwrap_or(0.0),
                    a.get("heal").and_then(Value::as_f64).unwrap_or(0.0),
                ),
            ))
        })
        .collect();
    let mut seen = HashSet::new();
    for a in row_actors {
        let id = a.get("idHash").and_then(Value::as_str)?;
        let dmg = a.get("damage").and_then(Value::as_f64).unwrap_or(0.0);
        let heal = a.get("heal").and_then(Value::as_f64).unwrap_or(0.0);
        if !seen.insert(id) || expected.get(id) != Some(&(dmg, heal)) {
            return None;
        }
    }
    Some(json!({
        "observedAt": row.get("observedAt").cloned().unwrap_or(Value::Null),
        "npcNo": row.get("npcNo").cloned().unwrap_or(Value::Null),
        "timeCostSeconds": row.get("timeCostSeconds").cloned().unwrap_or(Value::Null),
        "actors": row.get("actors").cloned().unwrap_or_else(|| json!([])),
        "sequence": row.get("sequence").cloned().unwrap_or(Value::Null),
    }))
}

fn select_settled_statistics(
    battle: &Value,
    candidate: Option<Value>,
    observed_settlement: Option<Value>,
) -> (Value, Option<Value>) {
    let original = battle
        .get("statistics")
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(obs) = observed_settlement {
        if original.get("timeCostSeconds").and_then(Value::as_f64) == Some(0.0) {
            let rec = json!({
                "kind": "observed-server-settlement",
                "selectedAt": obs.get("observedAt").cloned().unwrap_or(Value::Null),
                "counterBasis": "single-received-snapshot",
            });
            return (obs, Some(rec));
        }
    }
    let Some(cand) = candidate else {
        return (original, None);
    };
    let cand_ms = cand
        .get("observedAt")
        .and_then(Value::as_str)
        .and_then(parse_ms)
        .unwrap_or(f64::INFINITY);
    let orig_ms = original
        .get("observedAt")
        .and_then(Value::as_str)
        .and_then(parse_ms)
        .unwrap_or(f64::NEG_INFINITY);
    if cand_ms >= orig_ms {
        return (original, None);
    }
    let Some(cand_actors) = cand.get("actors").and_then(Value::as_array) else {
        return (original, None);
    };
    let Some(orig_actors) = original.get("actors").and_then(Value::as_array) else {
        return (original, None);
    };
    if orig_actors.is_empty() {
        return (original, None);
    }
    let prev: HashMap<&str, (f64, f64, f64)> = cand_actors
        .iter()
        .filter_map(|x| {
            Some((
                x.get("idHash")?.as_str()?,
                (
                    x.get("damage").and_then(Value::as_f64).unwrap_or(0.0),
                    x.get("heal").and_then(Value::as_f64).unwrap_or(0.0),
                    x.get("absorbDmg").and_then(Value::as_f64).unwrap_or(0.0),
                ),
            ))
        })
        .collect();
    let mut reset = orig_actors.len() < cand_actors.len();
    for x in orig_actors {
        let Some(id) = x.get("idHash").and_then(Value::as_str) else {
            return (original, None);
        };
        let Some(&(pd, ph, pa)) = prev.get(id) else {
            return (original, None);
        };
        let d = x.get("damage").and_then(Value::as_f64).unwrap_or(0.0);
        let h = x.get("heal").and_then(Value::as_f64).unwrap_or(0.0);
        let a = x.get("absorbDmg").and_then(Value::as_f64).unwrap_or(0.0);
        if d > pd || h > ph || a > pa {
            return (original, None);
        }
        if d < pd || h < ph || a < pa {
            reset = true;
        }
    }
    if reset {
        let rec = json!({
            "kind": "post-fight-statistics-reset",
            "selectedAt": cand.get("observedAt").cloned().unwrap_or(Value::Null),
            "discardedAt": original.get("observedAt").cloned().unwrap_or(Value::Null),
        });
        (cand, Some(rec))
    } else {
        (original, None)
    }
}

// 0.5.x already persisted estimates under several policy IDs. A replay may
// upgrade them, but a known transport gap must keep the recorded legacy
// estimate under its original model. Never relabel it or let HD cross over.
fn attribution_compatible(
    bundle: &RdpsRuleBundle,
    hd: &RdpsRuleBundle,
    attr: Option<&Value>,
) -> bool {
    let Some(a) = attr else { return false };
    let Some(manifest) = hd.policy.manifest_sha256.as_deref() else { return false };
    snapshot_policy_matches(
        bundle.is_current_v49, a, &hd.policy.id, &hd.policy.policy_sha256, manifest,
    )
}

fn snapshot_policy_matches(current: bool, a: &Value, id: &str, sha: &str, manifest: &str) -> bool {
    let Some(model) = a.get("model").and_then(Value::as_str).filter(|v| !v.is_empty())
        else { return false };
    let policy = a.get("policySha256").and_then(Value::as_str);
    let nested = manifest_marker(a.pointer("/source/gameData"));
    let native = a.get("gameDataManifestSha").map(Value::as_str);
    if nested.zip(native).is_some_and(|(x, y)| x != y) {
        return false;
    }
    let marker = nested.or(native).flatten();
    if current {
        model == id && policy == Some(sha) && marker == Some(manifest)
    } else {
        model != id && policy != Some(sha) && marker != Some(manifest)
            && (model.starts_with("yysls-cn-simple-rdps-") || model.starts_with("rdps-simple"))
    }
}

fn valid_attribution_snapshot(
    snapshot: &Value,
    originals: &HashMap<String, f64>,
    exact: bool,
    bundle: &RdpsRuleBundle,
) -> bool {
    let Some(actors) = snapshot.get("actors").and_then(Value::as_array) else {
        return false;
    };
    if actors.len() != originals.len() {
        return false;
    }
    let mut seen = HashSet::new();
    let mut given = 0.0f64;
    let mut taken = 0.0f64;
    for row in actors {
        let Some(id) = row.get("id").and_then(Value::as_str) else {
            return false;
        };
        let Some(&orig_dmg) = originals.get(id) else {
            return false;
        };
        if !seen.insert(id) {
            return false;
        }
        let dmg = row.get("damage").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let gain = row
            .get("externalGain")
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN);
        let ext_given = row
            .get("externalGiven")
            .and_then(Value::as_f64)
            .unwrap_or(f64::NAN);
        if !dmg.is_finite()
            || dmg < 0.0
            || !gain.is_finite()
            || gain < 0.0
            || !ext_given.is_finite()
            || ext_given < 0.0
        {
            return false;
        }
        if gain > dmg + 0.01 || (exact && dmg != orig_dmg) {
            return false;
        }
        given += ext_given;
        taken += gain;
    }
    if let Some(mechs) = snapshot.get("mechanics").and_then(Value::as_array) {
        let mut seen_m = HashSet::new();
        for m in mechs {
            let Some(mid) = m.get("id").and_then(Value::as_str) else {
                return false;
            };
            if !bundle.policy.mechanic_providers.contains_key(mid) || !seen_m.insert(mid) {
                return false;
            }
            let eg = m
                .get("externalGiven")
                .and_then(Value::as_f64)
                .unwrap_or(f64::NAN);
            if !eg.is_finite() || eg < 0.0 {
                return false;
            }
            given += eg;
        }
    }
    (given - taken).abs() <= 1e-6 * given.max(taken).max(1.0)
}

/// A legacy revision hashes JSON.stringify(battle), preserving the writer's
/// original key order. serde_json::Value normally sorts keys. Accept the original
/// representation only after checking the whole document against the parsed object.
fn saved_object_digest(bytes: &[u8], battle: &Value) -> Option<String> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if &serde_json::from_slice::<Value>(bytes).ok()? != battle {
        return None;
    }
    let mut hash = Sha256::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (index, &ch) in bytes.iter().enumerate() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                quoted = false;
            }
        } else if ch == b'"' {
            quoted = true;
        } else if ch.is_ascii_whitespace() {
            if start < index { hash.update(&bytes[start..index]); }
            start = index + 1;
        }
    }
    hash.update(&bytes[start..]);
    Some(hex::encode(hash.finalize()))
}

fn validate_revision<'a>(
    battle: &Value,
    revisions_doc: Option<&'a Value>,
    saved_digest: Option<&str>,
    final_stats: &Value,
    bundle: &RdpsRuleBundle,
    hd: &RdpsRuleBundle,
) -> Option<&'a Value> {
    let doc = revisions_doc?;
    if doc.get("schemaVersion").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let bid = battle.get("id").and_then(Value::as_str)?;
    let rev = doc.get("revisions")?.get(bid)?;
    if rev.get("kind").and_then(Value::as_str) != Some("saved-decoded-record-replay") {
        return None;
    }
    let expected_digest = hex::encode(Sha256::digest(serde_json::to_vec(battle).ok()?));
    let signed_object = rev.get("battleObjectSha256")?.as_str()?;
    if signed_object != expected_digest && Some(signed_object) != saved_digest {
        return None;
    }
    let a = rev.get("result")?;
    if !attribution_compatible(bundle, hd, Some(a)) {
        return None;
    }
    let session_id = a.pointer("/source/sessionId").or_else(|| a.get("sessionId"))?.as_str()?;
    if a.get("status").and_then(Value::as_str) != Some("estimated")
        || session_id != battle.pointer("/source/sessionId")?.as_str()?
        || (a.get("source").is_some()
            && manifest_marker(a.pointer("/source/gameData")) != manifest_marker(battle.pointer("/source/gameData")))
        || a.get("policySha256")?.as_str()?.is_empty()
        || a.get("encounterAnchor") != battle.get("clock").and_then(|c| c.get("startObservedAt"))
        || a.get("throughObservedAt") != final_stats.get("observedAt")
        || a.get("npcNo") != battle.get("clock").and_then(|c| c.get("npcNo"))
    {
        return None;
    }
    let series = rev.get("series").and_then(Value::as_array)?;
    let originals: HashMap<String, f64> = final_stats
        .get("actors")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|x| {
            Some((
                x.get("idHash")?.as_str()?.to_string(),
                x.get("damage")?.as_f64()?,
            ))
        })
        .collect();
    if !valid_attribution_snapshot(a, &originals, true, bundle) {
        return None;
    }
    let mut previous = parse_ms(a.get("encounterAnchor")?.as_str()?)?;
    let end = parse_ms(a.get("throughObservedAt")?.as_str()?)?;
    for row in series {
        let at = parse_ms(row.get("observedAt")?.as_str()?)?;
        if at < previous || at > end || row.get("model") != a.get("model")
            || row.get("policySha256") != a.get("policySha256")
            || !valid_attribution_snapshot(row, &originals, false, bundle)
        {
            return None;
        }
        previous = at;
    }
    if series.last().and_then(|x| x.get("observedAt")) != a.get("throughObservedAt") {
        return None;
    }
    Some(rev)
}

struct HistoricalAttributionOutput {
    status: String,
    message: Option<String>,
    recovered: usize,
    revisions: Value,
}

// Legacy rows may omit gameData. Never assign a hit, buff, resource or
// counter explicitly marked with another HD to the selected session.
#[derive(Clone)]
struct ProjectionSource {
    session_id: String,
    manifest: Option<Option<String>>,
}

impl ProjectionSource {
    fn new(session_id: &str, game_data: Option<&Value>) -> Self {
        Self {
            session_id: session_id.to_owned(),
            manifest: manifest_marker(game_data).map(|v| v.map(str::to_owned)),
        }
    }

    fn check(&self, row: &Value) -> Result<()> {
        if row.pointer("/source/sessionId").and_then(Value::as_str) != Some(self.session_id.as_str()) {
            bail!("invalid-projection-session");
        }
        let observed = manifest_marker(row.pointer("/source/gameData"));
        if observed.is_some() && observed != self.manifest.as_ref().map(|v| v.as_deref()) {
            bail!("invalid-projection-game-data");
        }
        Ok(())
    }
}

fn selected_counter_clock<'a>(
    row: &'a Value,
    battle: &Value,
    selected: &Value,
) -> Option<&'a Value> {
    let clock = row.get("encounterClock")?;
    let saved = battle.get("clock")?;
    let session = battle.pointer("/source/sessionId")?.as_str()?;
    if session.is_empty()
        || row.pointer("/source/sessionId")?.as_str()? != session
        || clock.pointer("/source/sessionId")?.as_str()? != session
        || saved.pointer("/source/sessionId")?.as_str()? != session
        || row["npcNo"].as_i64()? != clock["npcNo"].as_i64()?
        || row["npcNo"].as_i64()? != selected["npcNo"].as_i64()?
        || ["startObservedAt", "endObservedAt", "spaceHash", "npcNo"]
            .iter().any(|k| clock.get(*k) != saved.get(*k))
    {
        return None;
    }
    let start = parse_ms(clock["startObservedAt"].as_str()?)?;
    let end = parse_ms(clock["endObservedAt"].as_str()?)?;
    let observed = parse_ms(row["observedAt"].as_str()?)?;
    let cutoff = parse_ms(selected["observedAt"].as_str()?)?;
    (start <= end && end <= observed && observed <= cutoff).then_some(clock)
}

/// Streaming sidecar cursor over an open `BufRead` yielding JSONL records with ordinal ordering.
struct SidecarCursor {
    reader: Box<dyn BufRead>,
    max_line: u64,
    rank: u8,
    dedup_qi: bool,
    last_weak: HashMap<String, bool>,
    prev_ord: Option<u64>,
    projection: ProjectionSource,
    next_item: Option<(u64, Value)>,
    line: String,
}

impl SidecarCursor {
    fn open(
        source: &mut SourceReader,
        rel: &str,
        rank: u8,
        dedup_qi: bool,
        projection: &ProjectionSource,
    ) -> Result<Option<Self>> {
        let Some(reader) = source.open_line_reader(rel)? else {
            return Ok(None);
        };
        let max_line = match source {
            SourceReader::Capture { limits, .. } | SourceReader::Package { limits, .. } => limits.jsonl_line_bytes,
        };
        let mut cursor = Self {
            reader,
            max_line,
            rank,
            dedup_qi,
            last_weak: HashMap::new(),
            prev_ord: None,
            projection: projection.clone(),
            next_item: None,
            line: String::new(),
        };
        cursor.advance()?;
        Ok(Some(cursor))
    }

    fn advance(&mut self) -> Result<()> {
        let buf = &mut self.line;
        loop {
            buf.clear();
            let n = (&mut self.reader).take(self.max_line + 3).read_line(buf)?;
            if buf.trim_end_matches(['\r', '\n']).len() as u64 > self.max_line {
                bail!("记录单行过大");
            }
            if n == 0 {
                self.next_item = None;
                return Ok(());
            }
            let line = buf.trim();
            if line.is_empty() {
                continue;
            }
            let mut row: Value = serde_json::from_str(line)?;
            let ord = ordinal_of(&row).ok_or_else(|| anyhow!("missing_ordinal"))?;
            if let Some(prev) = self.prev_ord {
                if ord < prev {
                    bail!("invalid-projection-order");
                }
            }
            self.projection.check(&row)?;
            self.prev_ord = Some(ord);
            if let Some(o) = row.as_object_mut() {
                o.insert("transportRecordOrdinal".into(), json!(ord));
            }
            if self.dedup_qi {
                if row.get("kind").and_then(Value::as_str) == Some("target-qi-state") {
                    if let (Some(tgt), Some(weak)) = (
                        row.get("targetActorHash").and_then(Value::as_str),
                        row.get("weak").and_then(Value::as_bool),
                    ) {
                        if self.last_weak.get(tgt) == Some(&weak) {
                            continue;
                        }
                        self.last_weak.insert(tgt.to_string(), weak);
                    }
                } else {
                    self.last_weak.clear();
                }
            }
            self.next_item = Some((ord, row));
            return Ok(());
        }
    }
}

// Read selected top-level members only. The values we keep are complete
// serde_json values, including old and current clock/actor representations.
struct Projected<const BUFF_SCAN: bool>(Value);

impl<'de, const BUFF_SCAN: bool> serde::Deserialize<'de> for Projected<BUFF_SCAN> {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Fields<const BUFF: bool>;
        impl<'de, const BUFF: bool> serde::de::Visitor<'de> for Fields<BUFF> {
            type Value = Projected<BUFF>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a saved record object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
                let mut out = Map::new();
                while let Some(key) = fields.next_key::<String>()? {
                    let keep = if BUFF {
                        matches!(key.as_str(), "buffNo" | "resourceChangeSuccess" | "kind" | "observedAt" | "durationSeconds")
                    } else {
                        key != "attributionEstimate"
                    };
                    if keep {
                        out.insert(key, fields.next_value()?);
                    } else {
                        fields.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(Projected(Value::Object(out)))
            }
        }
        de.deserialize_map(Fields::<BUFF_SCAN>)
    }
}

// Keep only the typed counters between the package pass and the event merge.
// Identity evidence and previous estimates can be much larger than the roster.
fn replay_counter(row: &Value, ord: u64) -> CumulativeCounterSnapshot {
    let actors = row["actors"].as_array().into_iter().flatten().filter_map(|actor| {
        Some(CumulativeCounterActor {
            id_hash: actor["idHash"].as_str()?.to_owned(),
            damage: actor["damage"].as_f64().unwrap_or(0.0),
            heal: actor["heal"].as_f64().unwrap_or(0.0),
            absorb_dmg: actor["absorbDmg"].as_f64().unwrap_or(0.0),
        })
    }).collect();
    CumulativeCounterSnapshot {
        observed_at: row["observedAt"].as_str().unwrap_or_default().to_owned(),
        transport_record_ordinal: Some(ord),
        npc_no: row["npcNo"].as_i64().unwrap_or(0),
        time_cost_seconds: row["timeCostSeconds"].as_f64().unwrap_or(0.0),
        actors,
    }
}

fn compute_historical_attribution(
    reader: &mut SourceReader,
    chosen: &[LoadedBattle],
    ctx: &PreparserContext<'_>,
) -> HistoricalAttributionOutput {
    let not_needed = || HistoricalAttributionOutput {
        status: "not-needed".to_string(),
        message: None,
        recovered: 0,
        revisions: json!({ "schemaVersion": 1, "revisions": {} }),
    };
    if chosen.is_empty() {
        return not_needed();
    }
    let first_source = chosen[0].battle.get("source");
    let first_gd = first_source.and_then(|s| s.get("gameData"));
    let (bundle, _is_v49) = ctx.bundle_for_game_data(first_gd);
    let personal_engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
    let policy_sha = bundle.policy.policy_sha256.as_str();

    let mut candidates: Vec<(usize, f64, f64)> = Vec::new();
    for (idx, lb) in chosen.iter().enumerate() {
        let attr = lb.battle.get("attribution");
        let compat = attribution_compatible(bundle, ctx.rdps_v49, attr);
        let same_policy = attr
            .and_then(|a| a.get("policySha256"))
            .and_then(Value::as_str)
            == Some(policy_sha);
        if !compat || !same_policy {
            let s = lb
                .battle
                .get("clock")
                .and_then(|c| c.get("startObservedAt"))
                .and_then(Value::as_str)
                .and_then(parse_ms)
                .unwrap_or(f64::NAN);
            let e = lb
                .battle
                .get("statistics")
                .and_then(|st| st.get("observedAt"))
                .and_then(Value::as_str)
                .and_then(parse_ms)
                .unwrap_or(f64::NAN);
            candidates.push((idx, s, e));
        }
    }
    if candidates.is_empty() {
        return not_needed();
    }

    let mut unmatched: HashSet<usize> = candidates.iter().map(|(i, _, _)| *i).collect();
    let mut any_observed = false;
    let mut mechanic_observed = false;
    let mut legacy_blood = false;

    if reader.has("buff-events.jsonl") {
        let scan = reader.each_jsonl_as("buff-events.jsonl", None, |Projected(r): Projected<true>| {
            if let Some(bno) = r.get("buffNo").and_then(Value::as_i64) {
                let bno_str = bno.to_string();
                if bundle
                    .policy
                    .rules
                    .get(&bno_str)
                    .and_then(|rule| rule.credit_provider_id.as_ref())
                    .is_some()
                {
                    mechanic_observed = true;
                }
                if bno == 1870156 && r.get("resourceChangeSuccess").is_none() {
                    legacy_blood = true;
                }
                let is_personal = personal_engine.has_personal_rule(bno);
                let is_rule = bundle.policy.rules.contains_key(&bno_str);
                let is_recorded = bundle.policy.recorded_damage.as_ref().is_some_and(|rd| {
                    rd.enabled && (rd.buff_no == bno || rd.series_models.contains_key(&bno_str))
                });
                if (is_personal || is_rule || is_recorded)
                    && r.get("kind").and_then(Value::as_str) != Some("remove_candidate")
                {
                    let start = r.get("observedAt").and_then(Value::as_str).and_then(parse_ms);
                    let dur = r.get("durationSeconds").and_then(Value::as_f64);
                    if let (Some(st), Some(d)) = (start, dur) {
                        if st.is_finite() && (d > 0.0 || (d == -1.0 && is_personal)) {
                            any_observed = true;
                            let end = if d == -1.0 {
                                f64::INFINITY
                            } else {
                                st + d * 1000.0
                            };
                            for &(idx, bs, be) in &candidates {
                                if st <= be && end >= bs {
                                    unmatched.remove(&idx);
                                }
                            }
                        }
                    }
                }
            }
            Ok(!unmatched.is_empty())
        });
        if scan.is_err() {
            return HistoricalAttributionOutput {
                status: "unavailable".to_owned(),
                message: Some("历史效果记录不完整，保留原伤害。".to_owned()),
                recovered: 0,
                revisions: json!({ "schemaVersion": 1, "revisions": {} }),
            };
        }
    }

    if !any_observed {
        if !mechanic_observed {
            return not_needed();
        }
        if !legacy_blood {
            let all_current = chosen.iter().all(|lb| {
                let h = lb
                    .battle
                    .get("attribution")
                    .and_then(|a| a.get("policySha256"))
                    .and_then(Value::as_str);
                h == Some(policy_sha)
            });
            if all_current {
                return not_needed();
            }
        }
        return HistoricalAttributionOutput {
            status: "unavailable".to_string(),
            message: Some("历史血祭缺少原始记录，无法恢复触发状态与独立伤害。".to_string()),
            recovered: 0,
            revisions: json!({ "schemaVersion": 1, "revisions": {} }),
        };
    }

    let affected_indices: Vec<usize> = candidates
        .iter()
        .map(|(i, _, _)| *i)
        .filter(|i| !unmatched.contains(i))
        .collect();
    if affected_indices.is_empty() {
        return not_needed();
    }

    // Attempt full streaming k-way replay
    let replay_res = (|| -> Result<HistoricalAttributionOutput> {
        let session_id = first_source
            .and_then(|s| s.get("sessionId"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing sessionId"))?
            .to_string();
        for lb in chosen {
            if lb
                .battle
                .get("source")
                .and_then(|s| s.get("sessionId"))
                .and_then(Value::as_str)
                != Some(session_id.as_str())
                || known_gap(&lb.battle)
            {
                bail!("incomplete-projection");
            }
        }

        let projection = ProjectionSource::new(&session_id, first_gd);
        // Read each battle's statistics once for both settlement and replay.
        let mut final_stats = HashMap::new();
        let mut sorted_chosen: Vec<_> = chosen.iter().collect();
        sorted_chosen.sort_by_cached_key(|b| {
            b.battle["clock"]["startObservedAt"].as_str().and_then(parse_ms).unwrap_or(0.0) as i64
        });
        let mut stats_queue = Vec::new();
        let mut prev_stat_ord = 0u64;
        for lb in sorted_chosen {
            let id = lb.battle["id"].as_str().unwrap_or(&lb.path_key);
            let original = &lb.battle["statistics"];
            let rel = format!("battles/{}/statistics.jsonl", lb.path_key);
            let mut cand = None;
            let from = stats_queue.len();
            reader.each_jsonl_as(&rel, None, |Projected(row): Projected<false>| {
                projection.check(&row)?;
                let ord = ordinal_of(&row).ok_or_else(|| anyhow!("missing_stat_ordinal"))?;
                if ord < prev_stat_ord {
                    bail!("overlapping-battle-statistics");
                }
                prev_stat_ord = ord;
                if known_gap(&row) {
                    bail!("incomplete-projection");
                }
                if let Some(next) = settled_candidate(&lb.battle, &row) {
                    cand = Some(next);
                }
                // The selected clock fields have already been checked against
                // the saved battle. Keep a reference, not a copy per second.
                let clock = selected_counter_clock(&row, &lb.battle, original)
                    .map(|_| &lb.battle["clock"]);
                stats_queue.push((ord, replay_counter(&row, ord), id, clock));
                Ok(true)
            })?;
            let selected = select_settled_statistics(&lb.battle, cand, None);
            if selected.1.is_some() {
                let cutoff = selected.0["observedAt"].as_str().and_then(parse_ms);
                for (_, snap, _, clock) in &mut stats_queue[from..] {
                    if parse_ms(&snap.observed_at).zip(cutoff).is_none_or(|(t, end)| t > end) {
                        *clock = None;
                    }
                }
            }
            final_stats.insert(id.to_owned(), selected);
        }
        let mut stats_queue = stats_queue.into_iter().peekable();

        let mut cursors: Vec<SidecarCursor> = Vec::new();
        for (rel, rank, dedup) in [
            ("attribute-events.jsonl", 0u8, false),
            ("buff-events.jsonl", 1u8, false),
            ("damage-events.jsonl", 2u8, false),
            ("encounter-events.jsonl", 3u8, true),
            ("settlement-details.jsonl", 4u8, false),
        ] {
            if let Some(c) = SidecarCursor::open(reader, rel, rank, dedup, &projection)? {
                cursors.push(c);
            }
        }

        let gd_sha = manifest_marker(first_gd).map(|h| h.map(str::to_string));
        let mut stream = SimpleRdpsStream::new(
            "replay".to_string(),
            session_id.clone(),
            gd_sha,
            bundle,
        );
        let mut recorded = RecordedDamageTracker::new(bundle.policy.recorded_damage.clone());
        let valid_presets = ctx.schemas.valid_presets();

        let mut target_by_anchor: HashMap<String, String> = HashMap::new();
        for &idx in &affected_indices {
            if let (Some(anchor), Some(bid)) = (
                chosen[idx]
                    .battle
                    .get("clock")
                    .and_then(|c| c.get("startObservedAt"))
                    .and_then(Value::as_str),
                chosen[idx].battle.get("id").and_then(Value::as_str),
            ) {
                target_by_anchor.insert(anchor.to_string(), bid.to_string());
            }
        }

        let mut results: HashMap<String, Value> = HashMap::new();
        let mut series_map: HashMap<String, Vec<Value>> = HashMap::new();

        loop {
            let mut best_cursor: Option<usize> = None;
            let mut best_key: Option<(u64, u8)> = None;
            for (i, c) in cursors.iter().enumerate() {
                if let Some((ord, _)) = &c.next_item {
                    let key = (*ord, c.rank);
                    if best_key.is_none_or(|bk| key < bk) {
                        best_key = Some(key);
                        best_cursor = Some(i);
                    }
                }
            }
            let use_stat = stats_queue.peek().is_some_and(|s| {
                best_key.is_none_or(|other| (s.0, 5u8) < other)
            });

            if !use_stat && best_cursor.is_none() {
                break;
            }

            if use_stat {
                let (_, snap, origin, clock) = stats_queue.next().unwrap();
                if !stream.observe_archived_statistic(&snap, ctx.scoped, &valid_presets, clock) {
                    continue;
                }

                #[cfg(test)]
                saved_counter_tests::inspect(&mut stream, bundle, ctx.baseline, &personal_engine);

                if let Some(anchor) = stream.current.as_ref().map(|c| c.start_observed_at.clone()) {
                    if let Some(bid) = target_by_anchor.get(&anchor) {
                        if bid != origin {
                            continue;
                        }
                        if let Some((final_st, _)) = final_stats.get(bid) {
                            let row_ms = parse_ms(&snap.observed_at).unwrap_or(f64::INFINITY);
                            let fin_ms = final_st
                                .get("observedAt")
                                .and_then(Value::as_str)
                                .and_then(parse_ms)
                                .unwrap_or(f64::NEG_INFINITY);
                            if row_ms <= fin_ms {
                                let is_final = final_st.get("observedAt").and_then(Value::as_str)
                                    == Some(snap.observed_at.as_str());
                                let ended = stream.current.as_ref().is_some_and(|c| c.end_ms.is_some());
                                if ended || is_final {
                                    let raw_s = stream.snapshot(bundle, ctx.baseline, &personal_engine);
                                    let mut applied = recorded.apply(
                                        &mut stream,
                                        raw_s,
                                        bundle,
                                        ctx.baseline,
                                        &personal_engine,
                                    );
                                    if applied.status == "estimated" {
                                        let pt = json!({
                                            "observedAt": applied.through_observed_at,
                                            "status": applied.status,
                                            "actors": applied.actors,
                                            "mechanics": applied.mechanics,
                                            "transfers": applied.transfers,
                                            "model": applied.model,
                                            "policySha256": applied.policy_sha256,
                                        });
                                        series_map.entry(bid.clone()).or_default().push(pt);
                                        if is_final {
                                            // Keep the original capture mode as source metadata.
                                            // The enclosing revision still identifies saved replay.
                                            if let Some(mode) = first_source.and_then(|s| s["mode"].as_str())
                                                .filter(|m| matches!(*m, "live" | "replay"))
                                            {
                                                applied.mode = mode.to_owned();
                                            }
                                            let v = applied.to_record(
                                                bundle, ctx.baseline, &ctx.published_at,
                                                stream.current.as_ref().map(|f| f.transport_gaps),
                                            )?;
                                            results.insert(bid.clone(), v);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else if let Some(ci) = best_cursor {
                let rank = cursors[ci].rank;
                let (ord, row) = cursors[ci].next_item.take().unwrap();
                cursors[ci].advance()?;
                match rank {
                    0 => stream.observe_attribute(&row),
                    1 => {
                        recorded.observe_buff(&row);
                        stream.observe_buff(&row, bundle, &personal_engine);
                    }
                    2 => {
                        let src = row.get("sourceActorHash").and_then(Value::as_str).unwrap_or("");
                        let dst = row.get("targetActorHash").and_then(Value::as_str).unwrap_or("");
                        let amt = row.get("amount").and_then(Value::as_f64).unwrap_or(f64::NAN);
                        let sk = row.get("rawSkillId").and_then(integer_field);
                        let cp = row.get("rawCalcpointId").and_then(integer_field);
                        let flags = damage_flags(&row);
                        let obs = row.get("observedAt").and_then(Value::as_str).unwrap_or("");
                        let tp = row.get("transportPath").and_then(Value::as_str).unwrap_or("");
                        let sidx = row.get("syncSubIndex").and_then(Value::as_u64).map(|u| u as usize);
                        let seq = row.get("sequence").and_then(Value::as_u64);
                        let previous_hits = stream.current.as_ref().map_or(0, |c| c.hits.len());
                        stream.observe_damage(
                            src,
                            dst,
                            amt,
                            sk,
                            cp,
                            flags,
                            row.get("currentKungfu").and_then(integer_field).filter(|n| *n > 0),
                            obs,
                            Some(ord),
                            tp,
                            sidx,
                            seq,
                            bundle,
                            ctx.baseline,
                            &personal_engine,
                        );
                        recorded.observe_damage(
                            &stream, previous_hits, src, dst, amt, cp, obs, Some(ord), seq, &personal_engine,
                        );
                    }
                    3 => stream.observe_encounter(&row),
                    4 => recorded.observe_settlement(row),
                    _ => {}
                }
            }
        }

        let mut rev_map = Map::new();
        let mut rejected = Vec::new();
        for &idx in &affected_indices {
            let b = &chosen[idx].battle;
            let bid = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let b_sha = hex::encode(Sha256::digest(serde_json::to_vec(b)?));
            if let Some(res) = results.remove(&bid) {
                let series = series_map.remove(&bid).unwrap_or_default();
                let rec_meta = final_stats
                    .get(&bid)
                    .and_then(|(_, r)| r.clone())
                    .unwrap_or(Value::Null);
                let mut rev_val = json!({
                    "kind": "saved-decoded-record-replay",
                    "battleObjectSha256": b_sha,
                    "result": null,
                    "series": [],
                    "statisticsRecovery": rec_meta,
                });
                rev_val["result"] = res;
                rev_val["series"] = Value::Array(series);
                let mut candidate_doc = json!({ "schemaVersion": 1, "revisions": {} });
                candidate_doc["revisions"][&bid] = rev_val;
                let fin_st = final_stats
                    .get(&bid)
                    .map(|(s, _)| s)
                    .unwrap_or(&Value::Null);
                if validate_revision(b, Some(&candidate_doc), None, fin_st, bundle, ctx.rdps_v49).is_some() {
                    let val = candidate_doc["revisions"][&bid].take();
                    rev_map.insert(bid, val);
                } else {
                    rejected.push(bid);
                }
            } else {
                rejected.push(bid);
            }
        }

        let recovered = rev_map.len();
        let mut revisions = json!({ "schemaVersion": 1 });
        revisions["revisions"] = Value::Object(rev_map);
        Ok(HistoricalAttributionOutput {
            status: if rejected.is_empty() {
                "recovered".to_string()
            } else {
                "partial".to_string()
            },
            message: if rejected.is_empty() {
                None
            } else {
                Some("部分场次缺少完整归因截止证据，保留原记录。".to_string())
            },
            recovered,
            revisions,
        })
    })();

    match replay_res {
        Ok(out) => out,
        Err(_) => HistoricalAttributionOutput {
            status: "unavailable".to_string(),
            message: Some("破核解算缺少完整、有序的保存记录，保留原伤害；未补造机制贡献。".to_string()),
            recovered: 0,
            revisions: json!({ "schemaVersion": 1, "revisions": {} }),
        },
    }
}

/// Bounded-memory spill store for per-fight JSON items (serialized JSON lines in `fights.spill`).
struct SpillStore {
    file: File,
    offset: u64,
    buffers: HashMap<(usize, &'static str), Vec<u8>>,
    pending: usize,
    chunks: HashMap<(usize, &'static str), Vec<(u64, u64)>>,
}

impl SpillStore {
    fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            file,
            offset: 0,
            buffers: HashMap::new(),
            pending: 0,
            chunks: HashMap::new(),
        })
    }

    fn init_fight(&mut self, fight_id: usize) {
        for field in SPILL_FIELDS {
            self.buffers.insert((fight_id, field), Vec::new());
            self.chunks.insert((fight_id, field), Vec::new());
        }
    }

    fn push(&mut self, fight_id: usize, field: &'static str, item: &Value) -> Result<()> {
        let buf = self.buffers.entry((fight_id, field)).or_default();
        let start = buf.len();
        buf.extend_from_slice(&[0; 4]);
        serde_json::to_writer(&mut *buf, item)?;
        let size = u32::try_from(buf.len() - start - 4)?;
        buf[start..start + 4].copy_from_slice(&size.to_le_bytes());
        self.pending += buf.len() - start;
        if buf.len() >= SPILL_FIELD_BYTES {
            self.flush_field(fight_id, field)?;
        }
        if self.pending >= SPILL_PENDING_BYTES {
            let keys: Vec<_> = self.buffers.keys().copied().collect();
            for (id, key) in keys {
                self.flush_field(id, key)?;
            }
        }
        Ok(())
    }

    fn flush_field(&mut self, fight_id: usize, field: &'static str) -> Result<()> {
        let Some(buf) = self.buffers.remove(&(fight_id, field)) else {
            return Ok(());
        };
        if buf.is_empty() {
            return Ok(());
        }
        self.file.seek(SeekFrom::Start(self.offset))?;
        self.file.write_all(&buf)?;
        self.chunks.entry((fight_id, field)).or_default().push((self.offset, buf.len() as u64));
        self.offset += buf.len() as u64;
        self.pending -= buf.len();
        Ok(())
    }

    fn flush_all(&mut self, fight_count: usize) -> Result<()> {
        for fid in 1..=fight_count {
            for field in SPILL_FIELDS {
                self.flush_field(fid, field)?;
            }
        }
        self.file.flush()?;
        Ok(())
    }

    fn write_section_lines(
        &mut self,
        fight_id: usize,
        field: &'static str,
        writer: &mut GzipMemberWriter,
        line_limit: u64,
    ) -> Result<()> {
        self.flush_field(fight_id, field)?;
        let Some(spans) = self.chunks.remove(&(fight_id, field)) else {
            return Ok(());
        };
        let prefix = format!("{{\"section\":{},\"items\":[", serde_json::to_string(field)?);
        let mut batch = prefix.as_bytes().to_vec();
        let mut count = 0;
        let mut raw = Vec::new();
        let flush = |buf: &mut Vec<u8>, writer: &mut GzipMemberWriter| -> Result<()> {
            buf.extend_from_slice(b"]}\n");
            writer.write_chunk(buf)?;
            buf.truncate(prefix.len());
            Ok(())
        };
        for (at, len) in spans {
            raw.resize(usize::try_from(len)?, 0);
            self.file.seek(SeekFrom::Start(at))?;
            self.file.read_exact(&mut raw)?;
            let mut rest = raw.as_slice();
            while !rest.is_empty() {
                let Some((size, tail)) = rest.split_first_chunk::<4>() else {
                    bail!("预解析临时数据不完整");
                };
                let n = u32::from_le_bytes(*size) as usize;
                anyhow::ensure!(n <= tail.len(), "预解析临时数据不完整");
                anyhow::ensure!((prefix.len() + n + 3) as u64 <= line_limit,
                    "单条 {field} 数据已超过报告单行上限");
                let next_size = batch.len() + usize::from(count > 0) + n + 3;
                if count > 0 && (count >= SECTION_CHUNK_SIZE
                    || next_size > MAX_SECTION_LINE_BYTES || next_size as u64 > line_limit)
                {
                    flush(&mut batch, writer)?;
                    count = 0;
                }
                if count > 0 {
                    batch.push(b',');
                }
                // The sole writer serializes UTF-8 JSON. Reuse the bytes
                // directly instead of allocating another String per item.
                batch.extend_from_slice(&tail[..n]);
                count += 1;
                rest = &tail[n..];
            }
        }
        if count > 0 {
            flush(&mut batch, writer)?;
        }
        Ok(())
    }
}

/// Exact Rust port of `modules/parsing/local-report-preparser.cjs` (`buildParsedPackageFromReader`).
pub fn build_parsed_package_from_reader<F>(
    reader: &mut SourceReader,
    destination: &Path,
    selected_paths: Option<&[String]>,
    ctx: &PreparserContext<'_>,
    mut on_progress: F,
) -> Result<PackageBuildResult>
where
    F: FnMut(ProgressEvent),
{
    if reader.is_parsed() {
        bail!("所选文件已经是预解析报告包，可直接上传。");
    }
    reader.check_destination(destination)?;
    if destination.exists() {
        bail!("Destination already exists");
    }

    on_progress(ProgressEvent {
        done: 1,
        total: 10,
        file: "正在读取战斗索引与首领结果…".to_string(),
    });
    let mut challenge_ids = challenge_buff_ids(ctx.rdps_legacy);
    challenge_ids.extend(challenge_buff_ids(ctx.rdps_v49));
    let inspected = inspect_reader_battles(
        reader,
        ctx.schemas,
        ctx.scoped,
        ctx.display_names,
        &challenge_ids,
    )?;
    if inspected.loaded.is_empty() {
        bail!("没有找到可解析的战斗场次");
    }
    let chosen: Vec<LoadedBattle> = if let Some(sel) = selected_paths {
        if sel.is_empty() {
            bail!("请至少勾选一场战斗");
        } else {
            let set: HashSet<&str> = sel.iter().map(String::as_str).collect();
            let filtered: Vec<LoadedBattle> = inspected
                .loaded
                .into_iter()
                .filter(|x| set.contains(x.path_key.as_str()))
                .collect();
            if filtered.is_empty() {
                bail!("请至少勾选一场战斗");
            }
            if filtered.len() != set.len() {
                bail!("部分所选战斗不存在，请刷新场次列表");
            }
            filtered
        }
    } else {
        inspected.loaded
    };

    // Do not combine different game versions under the first selected fight's rules.
    let version = |b: &LoadedBattle| {
        manifest_marker(b.battle.pointer("/source/gameData")).map(|s| s.map(str::to_string))
    };
    let first_version = version(&chosen[0]);
    if chosen.iter().skip(1).any(|b| version(b) != first_version) {
        bail!("所选战斗的游戏数据版本不一致，请按版本分别打包");
    }

    let starts: Vec<f64> = chosen
        .iter()
        .filter_map(|x| {
            x.battle
                .get("clock")
                .and_then(|c| c.get("startObservedAt"))
                .and_then(Value::as_str)
                .and_then(parse_ms)
        })
        .filter(|v| v.is_finite())
        .collect();
    if starts.is_empty() {
        bail!("战斗缺少有效开始时间");
    }
    let t0 = starts.iter().copied().fold(f64::INFINITY, f64::min);
    let end_time_report = chosen
        .iter()
        .filter_map(|x| {
            x.battle
                .get("clock")
                .and_then(|c| c.get("endObservedAt"))
                .and_then(Value::as_str)
                .or_else(|| {
                    x.battle
                        .get("statistics")
                        .and_then(|s| s.get("observedAt"))
                        .and_then(Value::as_str)
                })
                .and_then(parse_ms)
        })
        .chain(starts.iter().copied())
        .fold(t0, f64::max);
    let rel_t = |iso: Option<&str>| -> f64 { iso.and_then(parse_ms).map(|m| m - t0).unwrap_or(0.0) };

    on_progress(ProgressEvent {
        done: 2,
        total: 10,
        file: "正在本地核算团辅与破核归因…".to_string(),
    });
    let recovered = compute_historical_attribution(reader, &chosen, ctx);
    let historical_meta = match recovered.status.as_str() {
        "not-needed" => json!({"status": recovered.status}),
        "unavailable" => json!({"status": recovered.status, "message": recovered.message}),
        _ => json!({
            "status": recovered.status,
            "message": recovered.message,
            "recovered": recovered.recovered,
        }),
    };
    let saved_revisions = reader.read_json("attribution-revisions.json")?;

    // The rebuilt revision has priority. Both sources remain borrowed until
    // their selected rows have been written to the report, without a deep merge.
    let work_dir = crate::yylogs_pkg::package_workspace(destination, "parse")?;

    let res = (|| -> Result<PackageBuildResult> {
        let mut spill = SpillStore::create(&work_dir.join("fights.spill"))?;

        on_progress(ProgressEvent {
            done: 3,
            total: 10,
            file: format!("正在解析 {} 场战斗统计曲线…", chosen.len()),
        });

        let first_gd = chosen[0].battle.get("source").and_then(|s| s.get("gameData"));
        let (bundle, current_hd) = ctx.bundle_for_game_data(first_gd);
        let personal_engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
        let session_id = chosen[0]
            .battle
            .get("source")
            .and_then(|s| s.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_string);

        struct FightMeta {
            id: usize,
            battle_path: String,
            battle_id: String,
            status: Value,
            outcome: Value,
            npc_no: Value,
            dungeon_sid: Value,
            dungeon_game_id: Value,
            difficulty: crate::session_scan::BattleDifficulty,
            name: String,
            start_time: f64,
            end_time: f64,
            server_duration_sec: Option<f64>,
            timing_basis: Option<Value>,
            ended: bool,
            start_iso: String,
            npcs: Vec<Value>,
            players: Vec<String>,
            final_statistics: Value,
            statistics_recovery: Value,
            final_attribution: Value,
            settlement: Value,
            activity_states: Vec<Value>,
            rdps_buff_intervals: Vec<Value>,
            pre_start_hits: usize,
        }

        let mut fights: Vec<FightMeta> = Vec::with_capacity(chosen.len());
        let mut chosen_completion_events: Vec<Value> = Vec::new();

        for item in &chosen {
            let b = &item.battle;
            let bid = b
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(&item.path_key)
                .to_string();
            if let Some(info) = inspected.outcomes.get(&bid) {
                if let Some(ev) = &info.completion_event {
                    chosen_completion_events.push(ev.clone());
                }
            }
            let fight_id = fights.len() + 1;
            spill.init_fight(fight_id);

            let mut sealed_cand: Option<Value> = None;
            let mut obs_settlement: Option<Value> = None;
            let mut obs_durations: HashSet<u64> = HashSet::new();
            let mut last_series_t: Option<f64> = None;

            let stat_rel = format!("battles/{}/statistics.jsonl", item.path_key);
            reader.each_jsonl_as(&stat_rel, None, |Projected(r): Projected<false>| {
                if let Some(c) = settled_candidate(b, &r) {
                    sealed_cand = Some(c);
                }
                if let Some(d) = observed_settlement_candidate(b, &r, ctx.schemas) {
                    if let Some(tc) = d.get("timeCostSeconds").and_then(Value::as_f64) {
                        obs_durations.insert(tc.to_bits());
                    }
                    obs_settlement = Some(d);
                }
                let t = rel_t(r.get("observedAt").and_then(Value::as_str));
                last_series_t = Some(t);
                let lat = r.get("lastAuthoritativeTimeCost").and_then(|l| {
                    if l.get("npcNo") == r.get("npcNo") {
                        l.get("seconds").cloned()
                    } else {
                        None
                    }
                });
                let mut actors_obj = Map::new();
                if let Some(arr) = r.get("actors").and_then(Value::as_array) {
                    for a in arr {
                        if let Some(id) = a.get("idHash").and_then(Value::as_str) {
                            actors_obj.insert(
                                id.to_string(),
                                json!([
                                    a.get("damage").and_then(Value::as_f64).unwrap_or(0.0),
                                    a.get("heal").and_then(Value::as_f64).unwrap_or(0.0),
                                    a.get("absorbDmg").and_then(Value::as_f64).unwrap_or(0.0),
                                ]),
                            );
                        }
                    }
                }
                spill.push(
                    fight_id,
                    "series",
                    &json!({
                        "t": t,
                        "timeCost": r.get("timeCostSeconds").cloned().unwrap_or(Value::Null),
                        "authoritativeTimeCost": lat.unwrap_or(Value::Null),
                        "actors": actors_obj,
                    }),
                )?;
                Ok(true)
            })?;
            spill.flush_field(fight_id, "series")?;

            let (final_stats, stats_recovery) = select_settled_statistics(
                b,
                sealed_cand,
                if obs_durations.len() == 1 {
                    obs_settlement
                } else {
                    None
                },
            );
            let rebuilt = recovered.revisions["revisions"].get(&bid).is_some();
            let saved = saved_revisions.as_ref().filter(|v| v["revisions"].get(&bid).is_some());
            let saved_digest = if !rebuilt && saved.is_some() {
                let rel = format!("battles/{}/battle.json", item.path_key);
                reader.read_json_bytes(&rel)?.as_deref().and_then(|raw| saved_object_digest(raw, b))
            } else {
                None
            };
            let doc = if rebuilt { Some(&recovered.revisions) } else { saved };
            let rev = validate_revision(b, doc, saved_digest.as_deref(), &final_stats, bundle, ctx.rdps_v49);
            if let Some(rdoc) = rev {
                if let Some(arr) = rdoc.get("series").and_then(Value::as_array) {
                    for row in arr {
                        let mut pt = row.clone();
                        let t = rel_t(row.get("observedAt").and_then(Value::as_str));
                        if let Some(o) = pt.as_object_mut() {
                            o.insert("t".into(), json!(t));
                        }
                        spill.push(fight_id, "attributionSeries", &pt)?;
                    }
                }
            } else {
                let snap_rel = format!("battles/{}/snapshots.jsonl", item.path_key);
                if reader.has(&snap_rel) {
                    reader.each_jsonl(&snap_rel, None, |r| {
                        let a = r.get("attribution");
                        if attribution_compatible(bundle, ctx.rdps_v49, a) {
                            let a = a.unwrap();
                            let t = rel_t(
                                r.get("statistics")
                                    .and_then(|s| s.get("observedAt"))
                                    .or_else(|| a.get("publishedAt"))
                                    .and_then(Value::as_str),
                            );
                            spill.push(
                                fight_id,
                                "attributionSeries",
                                &json!({
                                    "t": t,
                                    "status": a.get("status").cloned().unwrap_or(Value::Null),
                                    "reasons": a.get("reasons").cloned().unwrap_or_else(|| json!([])),
                                    "actors": a.get("actors").cloned().unwrap_or(Value::Null),
                                    "transfers": a.get("transfers").cloned().unwrap_or(Value::Null),
                                    "mechanics": a.get("mechanics").cloned().unwrap_or_else(|| json!([])),
                                }),
                            )?;
                        }
                        Ok(true)
                    })?;
                }
            }
            spill.flush_field(fight_id, "attributionSeries")?;

            let ctx_val = b.get("clock").and_then(|c| c.get("identityContext"));
            let start_iso = b
                .get("clock")
                .and_then(|c| c.get("startObservedAt"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let start_time = rel_t(Some(&start_iso));
            let last_seen = last_series_t.unwrap_or(start_time);
            let end_iso = b
                .get("clock")
                .and_then(|c| c.get("endObservedAt"))
                .and_then(Value::as_str);
            let end_time = end_iso.map(|s| rel_t(Some(s))).unwrap_or(last_seen);
            let (preview_name, _) = resolve_battle_name(
                b,
                ctx.schemas,
                ctx.scoped,
                ctx.display_names,
                &challenge_ids,
            );
            let diff = battle_difficulty(b, None, None, &challenge_ids);
            let npcs: Vec<Value> = ctx_val
                .and_then(|c| c.get("npcs"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|n| {
                            json!({
                                "hash": n.get("actorHash").cloned().unwrap_or(Value::Null),
                                "npcTemplateNo": n.get("npcTemplateNo").cloned().unwrap_or(Value::Null),
                                "serialId": n.get("serialId").or_else(|| n.get("dungeonSerialId")).cloned().unwrap_or(Value::Null),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let players: Vec<String> = final_stats
                .get("actors")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("idHash").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let server_dur = final_stats
                .get("timeCostSeconds")
                .and_then(Value::as_f64)
                .filter(|&v| v > 0.0);
            let final_attr = rev
                .and_then(|r| r.get("result"))
                .cloned()
                .or_else(|| {
                    let a = b.get("attribution");
                    if attribution_compatible(bundle, ctx.rdps_v49, a) {
                        a.cloned()
                    } else {
                        None
                    }
                })
                .unwrap_or(Value::Null);
            let outcome = inspected
                .outcomes
                .get(&bid)
                .map(|o| o.outcome.clone())
                .unwrap_or_else(|| {
                    json!({ "result": "wipe", "basis": "no-kill-evidence-binary-policy" })
                });

            fights.push(FightMeta {
                id: fight_id,
                battle_path: item.path_key.clone(),
                battle_id: bid,
                status: b.get("status").cloned().unwrap_or(json!("active")),
                outcome,
                npc_no: b
                    .get("clock")
                    .and_then(|c| c.get("npcNo"))
                    .cloned()
                    .unwrap_or(Value::Null),
                dungeon_sid: ctx_val
                    .and_then(|c| c.get("dungeonSid"))
                    .cloned()
                    .unwrap_or(Value::Null),
                dungeon_game_id: ctx_val
                    .and_then(|c| c.get("dungeonGameId"))
                    .cloned()
                    .unwrap_or(Value::Null),
                difficulty: diff,
                name: preview_name,
                start_time,
                end_time,
                server_duration_sec: server_dur,
                timing_basis: b
                    .get("clock")
                    .and_then(|c| c.get("timingBasis"))
                    .cloned(),
                ended: end_iso.is_some(),
                start_iso,
                npcs,
                players,
                final_statistics: final_stats,
                statistics_recovery: stats_recovery.unwrap_or(Value::Null),
                final_attribution: final_attr,
                settlement: Value::Null,
                activity_states: Vec::new(),
                rdps_buff_intervals: Vec::new(),
                pre_start_hits: 0,
            });
        }

        let find_fight_idx = |fights: &[FightMeta], t: f64, pre: f64| -> Option<usize> {
            fights
                .iter()
                .position(|f| t >= f.start_time - pre && t <= f.end_time + POST_END_MS)
        };

        if reader.has("settlement-details.jsonl") {
            reader.each_jsonl("settlement-details.jsonl", None, |r| {
                if r.get("kind").and_then(Value::as_str) != Some("server-detailed-settlement") {
                    return Ok(true);
                }
                let anchor = r
                    .get("encounterContext")
                    .and_then(|c| c.get("startObservedAt"))
                    .and_then(Value::as_str);
                let npc = r.get("encounterContext").and_then(|c| c.get("npcNo"));
                if let Some(f) = fights
                    .iter_mut()
                    .find(|x| Some(x.start_iso.as_str()) == anchor && Some(&x.npc_no) == npc)
                {
                    f.settlement = json!({
                        "observedAt": rel_t(r.get("observedAt").and_then(Value::as_str)),
                        "timeCostSeconds": r.get("timeCostSeconds").cloned().unwrap_or(Value::Null),
                        "actors": r.get("actors").cloned().unwrap_or(Value::Null),
                        "limits": r.get("limits").cloned().unwrap_or(Value::Null),
                        "association": r.get("encounterContext").and_then(|c| c.get("association")).cloned().unwrap_or(Value::Null),
                        "payloadSha256": r.get("payloadSha256").cloned().unwrap_or(Value::Null),
                    });
                }
                Ok(true)
            })?;
        }

        on_progress(ProgressEvent {
            done: 5,
            total: 10,
            file: "正在本地聚合逐击伤害与治疗事件…".to_string(),
        });
        if reader.has("damage-events.jsonl") {
            reader.each_jsonl("damage-events.jsonl", None, |r| {
                let t = rel_t(r.get("observedAt").and_then(Value::as_str));
                let Some(fi) = find_fight_idx(&fights, t, PRE_START_MS) else {
                    return Ok(true);
                };
                let f = &mut fights[fi];
                if t < f.start_time {
                    f.pre_start_hits += 1;
                    let tgt = r.get("targetActorHash");
                    let src = r.get("sourceActorHash");
                    let own = f
                        .npcs
                        .iter()
                        .any(|n| n.get("hash") == tgt || n.get("hash") == src);
                    if !own {
                        return Ok(true);
                    }
                }
                let flags = damage_flags(&r);
                let buff_dmg = flags.map(|fl| (fl & 524_288) != 0);
                let mut item = json!({
                    "t": t,
                    "s": r.get("sourceActorHash").cloned().unwrap_or(Value::Null),
                    "d": r.get("targetActorHash").cloned().unwrap_or(Value::Null),
                    "a": r.get("rawSkillId").and_then(integer_field),
                    "cp": r.get("rawCalcpointId").and_then(integer_field),
                    "amt": r.get("amount").cloned().unwrap_or(Value::Null),
                    "hurt": r.get("hurt").cloned().unwrap_or(Value::Null),
                    "ht": hit_type(flags),
                    "buffDmg": buff_dmg,
                    "seq": r.get("sequence").cloned().unwrap_or(Value::Null),
                    "ord": r.get("transportRecordOrdinal").cloned().unwrap_or(Value::Null),
                });
                for (field, key) in [("hurt", "hurt"), ("sequence", "seq"), ("transportRecordOrdinal", "ord")] {
                    if r.get(field).is_none() {
                        item.as_object_mut().unwrap().remove(key);
                    }
                }
                if current_hd {
                    if let Some(ck) = r.get("currentKungfu").and_then(Value::as_i64) {
                        item.as_object_mut()
                            .unwrap()
                            .insert("currentKungfu".into(), json!(ck));
                    }
                }
                spill.push(f.id, "hits", &item)?;
                Ok(true)
            })?;
        }

        if reader.has("auxiliary-number-tips.jsonl") {
            reader.each_jsonl("auxiliary-number-tips.jsonl", Some("heal"), |r| {
                if r.get("resource").and_then(Value::as_str) != Some("hp") {
                    return Ok(true);
                }
                let kind = r.get("kind").and_then(Value::as_str).unwrap_or("");
                if !kind.contains("heal") {
                    return Ok(true);
                }
                let t = rel_t(r.get("observedAt").and_then(Value::as_str));
                if let Some(fi) = find_fight_idx(&fights, t, 0.0) {
                    spill.push(
                        fights[fi].id,
                        "heals",
                        &json!({
                            "t": t,
                            "s": r.get("sourceActorHash").cloned().unwrap_or(Value::Null),
                            "d": r.get("targetActorHash").cloned().unwrap_or(Value::Null),
                            "a": r.get("rawSkillId").and_then(integer_field),
                            "amt": r.get("amount").cloned().unwrap_or(Value::Null),
                        }),
                    )?;
                }
                Ok(true)
            })?;
        }

        on_progress(ProgressEvent {
            done: 7,
            total: 10,
            file: "正在本地计算增益覆盖与活跃区间…".to_string(),
        });
        let gd_sha = manifest_marker(first_gd).map(|h| h.map(str::to_string));
        let mut rdps_timeline = SimpleRdpsStream::new(
            "replay".to_string(),
            session_id.clone().unwrap_or_default(),
            gd_sha,
            bundle,
        );
        let mut activity_tracker = ActivityTracker::new(ctx.activity_lead_ins);
        let mut last_target: HashMap<String, String> = HashMap::new();

        if reader.has("buff-events.jsonl") {
            reader.each_jsonl("buff-events.jsonl", None, |r| {
                activity_tracker.observe(&r);
                let kind = r.get("kind").and_then(Value::as_str).unwrap_or("");
                let bno_str = r
                    .get("buffNo")
                    .and_then(Value::as_i64)
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                if bundle.policy.rules.contains_key(&bno_str)
                    || kind == "remove_candidate"
                    || kind.contains("clear")
                    || kind.contains("aoi")
                    || kind.contains("leave")
                {
                    rdps_timeline.observe_buff(&r, bundle, &personal_engine);
                }
                let inst = r
                    .get("buffInstanceHash")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let target = if let Some(tgt) = r.get("targetActorHash").and_then(Value::as_str) {
                    if !inst.is_empty() {
                        last_target.insert(inst.to_string(), tgt.to_string());
                    }
                    Some(tgt.to_string())
                } else {
                    last_target.get(inst).cloned()
                };
                let t = rel_t(r.get("observedAt").and_then(Value::as_str));
                if let (Some(tgt), Some(fi)) = (target, find_fight_idx(&fights, t, 60_000.0)) {
                    let mut row = json!({
                        "t": t,
                        "k": r.get("kind").cloned().unwrap_or(Value::Null),
                        "i": r.get("buffInstanceHash").cloned().unwrap_or(Value::Null),
                        "d": tgt,
                        "dc": r.get("targetClass").cloned().unwrap_or(Value::Null),
                        "n": r.get("buffNo").cloned().unwrap_or(Value::Null),
                        "lv": r.get("level").cloned().unwrap_or(Value::Null),
                        "s": r.get("sourceActorHash").cloned().unwrap_or(Value::Null),
                        "dur": r.get("durationSeconds").cloned().unwrap_or(Value::Null),
                        "st": r.get("startTimestampSeconds").cloned().unwrap_or(Value::Null),
                        "ord": r.get("transportRecordOrdinal").cloned().unwrap_or(Value::Null),
                        "sk": r.get("skill_id").cloned().unwrap_or(Value::Null),
                    });
                    for (field, key) in [
                        ("kind","k"), ("buffInstanceHash","i"), ("targetClass","dc"),
                        ("buffNo","n"), ("level","lv"), ("sourceActorHash","s"),
                        ("durationSeconds","dur"), ("startTimestampSeconds","st"),
                        ("transportRecordOrdinal","ord"), ("skill_id","sk"),
                    ] {
                        if r.get(field).is_none() {
                            row.as_object_mut().unwrap().remove(key);
                        }
                    }
                    if current_hd {
                        if let Some(cl) = r.get("charge_level").and_then(Value::as_i64) {
                            if cl > 0 {
                                row.as_object_mut()
                                    .unwrap()
                                    .insert("stacks".into(), json!(cl));
                            }
                        }
                    }
                    spill.push(fights[fi].id, "buffRows", &row)?;
                }
                Ok(true)
            })?;
        }

        for f in &mut fights {
            spill.flush_field(f.id, "buffRows")?;
            let obs_diff = observed_difficulty(
                &rdps_timeline.buff_history,
                t0 + f.start_time,
                t0 + f.end_time,
                &f.players,
                &challenge_ids,
            );
            if obs_diff.mode == "challenge" {
                f.difficulty = obs_diff;
            }
            f.name = difficulty_name(&f.name, &f.difficulty);
            f.activity_states = activity_tracker
                .pairs
                .iter()
                .filter(|p| p.start >= t0 + f.start_time && p.end <= t0 + f.end_time)
                .map(|p| {
                    json!({
                        "actor": p.actor,
                        "ruleId": p.rule_id,
                        "skillId": p.skill_id.parse::<i64>().ok(),
                        "hitSkillIds": p.hit_skill_ids,
                        "start": p.start - t0,
                        "end": p.end - t0,
                        "startOrdinal": p.start_ordinal,
                        "endOrdinal": p.end_ordinal,
                        "durationSeconds": p.duration_seconds,
                    })
                })
                .collect();
            f.rdps_buff_intervals = rdps_timeline
                .buff_history
                .iter()
                .filter(|iv| iv.start_ms < t0 + f.end_time && iv.end_ms > t0 + f.start_time)
                .map(|iv| {
                    let mut v = serde_json::to_value(iv).unwrap_or(Value::Null);
                    if let Some(o) = v.as_object_mut() {
                        o.insert("start".into(), json!((iv.start_ms - t0).max(f.start_time)));
                        o.insert("end".into(), json!((iv.end_ms - t0).min(f.end_time)));
                    }
                    v
                })
                .collect();
        }

        on_progress(ProgressEvent {
            done: 8,
            total: 10,
            file: "正在本地聚合真气、精元与属性状态…".to_string(),
        });
        if reader.has("resource-states.jsonl") {
            reader.each_jsonl(
                "resource-states.jsonl",
                Some("observed-resource-state"),
                |mut row| {
                    if row.get("kind").and_then(Value::as_str) != Some("observed-resource-state") {
                        return Ok(true);
                    }
                    let rid = row.get("resourceId").and_then(Value::as_i64).unwrap_or(-1);
                    let val = row.get("value").and_then(Value::as_f64).unwrap_or(-1.0);
                    let ms = row
                        .get("mappingStatus")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !matches!(rid, 2 | 16)
                        || !val.is_finite()
                        || val < 0.0
                        || !matches!(ms, "confirmed" | "candidate")
                    {
                        return Ok(true);
                    }
                    let t = rel_t(row.get("observedAt").and_then(Value::as_str));
                    if let Some(f) = fights.iter().find(|x| t >= x.start_time && t <= x.end_time) {
                        if let Some(o) = row.as_object_mut() {
                            o.insert("t".into(), json!(t));
                        }
                        spill.push(f.id, "resources", &row)?;
                    }
                    Ok(true)
                },
            )?;
        }

        if reader.has("encounter-events.jsonl") {
            reader.each_jsonl("encounter-events.jsonl", Some("target-qi-state"), |r| {
                if r.get("kind").and_then(Value::as_str) != Some("target-qi-state") {
                    return Ok(true);
                }
                let t = rel_t(r.get("observedAt").and_then(Value::as_str));
                if let Some(fi) = find_fight_idx(&fights, t, 0.0) {
                    let mut item = json!({
                        "t": t,
                        "d": r.get("targetActorHash"),
                        "weak": r.get("weak").and_then(Value::as_bool).unwrap_or(false),
                    });
                    if let Some(qi) = r.get("currentQi") {
                        item["qi"] = qi.clone();
                    }
                    spill.push(fights[fi].id, "qi", &item)?;
                }
                Ok(true)
            })?;
        }

        if reader.has("attribute-events.jsonl") {
            reader.each_jsonl(
                "attribute-events.jsonl",
                Some("decoded-observation"),
                |r| {
                    if r.get("status").and_then(Value::as_str) != Some("decoded-observation") {
                        return Ok(true);
                    }
                    let t = rel_t(r.get("observedAt").and_then(Value::as_str));
                    if let Some(fi) = find_fight_idx(&fights, t, 0.0) {
                        spill.push(
                            fights[fi].id,
                            "attributes",
                            &json!({
                                "t": t,
                                "d": r.get("targetActorHash").cloned().unwrap_or(Value::Null),
                                "attr": r.get("attribute").cloned().unwrap_or(Value::Null),
                                "v": r.get("value").cloned().unwrap_or(Value::Null),
                                "initial": r.get("initial").and_then(Value::as_bool).unwrap_or(false),
                            }),
                        )?;
                    }
                    Ok(true)
                },
            )?;
        }

        spill.flush_all(fights.len())?;

        on_progress(ProgressEvent {
            done: 9,
            total: 10,
            file: "正在封装轻量预解析报告包…".to_string(),
        });

        let payload_path = work_dir.join("payload.bin");
        let mut payload_file = File::create(&payload_path)?;
        let mut manifest = PackageManifest {
            format: "yysls-upload".to_string(),
            version: 1,
            mode: Some(PARSED_MODE.to_string()),
            parser_version: Some(1),
            files: Vec::new(),
        };

        let mut plan: Vec<String> = vec!["battles/index.jsonl".to_string()];
        for x in &chosen {
            plan.push(format!("battles/{}/battle.json", x.path_key));
        }
        if reader.has("identities.json") {
            plan.push("identities.json".to_string());
        }
        if !chosen_completion_events.is_empty() {
            plan.push("fight-outcome-events.jsonl".to_string());
        }
        plan.push(PARSED_META_FILE.to_string());
        for f in &fights {
            plan.push(format!("parsed/fights/{}.jsonl", f.id));
        }
        plan.sort();

        for member_rel in &plan {
            let mut w = GzipMemberWriter::create(&work_dir, member_rel)?;
            if member_rel == "battles/index.jsonl" {
                for x in &chosen {
                    let s = serde_json::to_string(&x.entry)?;
                    w.write_chunk(s.as_bytes())?;
                    w.write_chunk(b"\n")?;
                }
            } else if member_rel.starts_with("battles/") && member_rel.ends_with("/battle.json") {
                if let Some(obj) = reader.read_json(member_rel)? {
                    let s = serde_json::to_string(&obj)?;
                    w.write_chunk(s.as_bytes())?;
                }
            } else if member_rel == "identities.json" {
                let obj = reader
                    .read_json("identities.json")?
                    .unwrap_or_else(|| json!({ "names": [] }));
                let s = serde_json::to_string(&obj)?;
                w.write_chunk(s.as_bytes())?;
            } else if member_rel == "fight-outcome-events.jsonl" {
                let mut sorted = chosen_completion_events.clone();
                sorted.sort_by(|a, b| {
                    let oa = a.get("transportRecordOrdinal").and_then(Value::as_u64).unwrap_or(0);
                    let ob = b.get("transportRecordOrdinal").and_then(Value::as_u64).unwrap_or(0);
                    oa.cmp(&ob)
                });
                for ev in &sorted {
                    let s = serde_json::to_string(ev)?;
                    w.write_chunk(s.as_bytes())?;
                    w.write_chunk(b"\n")?;
                }
            } else if member_rel == PARSED_META_FILE {
                let fight_summaries: Vec<Value> = fights
                    .iter()
                    .map(|f| {
                        json!({
                            "id": f.id,
                            "battlePath": f.battle_path,
                            "battleId": f.battle_id,
                            "name": f.name,
                            "difficulty": f.difficulty,
                            "outcome": f.outcome,
                            "npcNo": f.npc_no,
                            "dungeonSid": f.dungeon_sid,
                            "dungeonGameId": f.dungeon_game_id,
                            "startTime": f.start_time,
                            "endTime": f.end_time,
                            "serverDurationSec": f.server_duration_sec,
                            "ended": f.ended,
                            "startIso": f.start_iso,
                            "players": f.players,
                        })
                    })
                    .collect();
                let doc = json!({
                    "schemaVersion": REPORT_SCHEMA_VERSION,
                    "parserVersion": 1,
                    "sessionId": session_id,
                    "startTime": t0,
                    "endTime": end_time_report,
                    "fightCount": fights.len(),
                    "historicalAttribution": historical_meta,
                    "fights": fight_summaries,
                });
                let s = serde_json::to_string(&doc)?;
                w.write_chunk(s.as_bytes())?;
            } else if let Some(rest) = member_rel.strip_prefix("parsed/fights/") {
                if let Some(num) = rest.strip_suffix(".jsonl") {
                    if let Ok(fid) = num.parse::<usize>() {
                        if let Some(f) = fights.get(fid.saturating_sub(1)) {
                            let mut head = json!({
                                "section": "head",
                                "fight": {
                                    "id": f.id,
                                    "battleId": f.battle_id,
                                    "status": f.status,
                                    "outcome": f.outcome,
                                    "npcNo": f.npc_no,
                                    "dungeonSid": f.dungeon_sid,
                                    "dungeonGameId": f.dungeon_game_id,
                                    "difficulty": f.difficulty,
                                    "name": f.name,
                                    "startTime": f.start_time,
                                    "endTime": f.end_time,
                                    "receptionDurationMs": f.end_time - f.start_time,
                                    "serverDurationSec": f.server_duration_sec,
                                    "timingBasis": f.timing_basis,
                                    "ended": f.ended,
                                    "startIso": f.start_iso,
                                    "npcs": f.npcs,
                                    "players": f.players,
                                    "finalStatistics": f.final_statistics,
                                    "statisticsRecovery": f.statistics_recovery,
                                    "finalAttribution": f.final_attribution,
                                    "settlement": f.settlement,
                                    "activityStates": f.activity_states,
                                    "rdpsBuffIntervals": f.rdps_buff_intervals,
                                    "preStartHits": f.pre_start_hits,
                                }
                            });
                            if f.timing_basis.is_none() {
                                head["fight"].as_object_mut().unwrap().remove("timingBasis");
                            }
                            let s = serde_json::to_string(&head)?;
                            let line_limit = ctx.limits.line_limit(&member_rel);
                            anyhow::ensure!(s.len() as u64 <= line_limit,
                                "第 {fid} 场报告头已超过单行上限，请选择原始包");
                            w.write_chunk(s.as_bytes())?;
                            w.write_chunk(b"\n")?;
                            for field in SPILL_FIELDS {
                                spill.write_section_lines(fid, field, &mut w, line_limit)?;
                            }
                        }
                    }
                }
            }
            let member = w.finish_append_to(&mut payload_file)?;
            manifest.files.push(member);
        }

        reader.assert_unchanged()?;
        payload_file.flush()?;
        drop(payload_file);
        drop(spill);

        let bytes = assemble_yylogs_file(
            &work_dir,
            &payload_path,
            &manifest,
            &ctx.limits,
            destination,
        )?;
        let raw_bytes: u64 = manifest.files.iter().map(|m| m.raw_size).sum();
        on_progress(ProgressEvent {
            done: 10,
            total: 10,
            file: "本地预解析完成".to_string(),
        });
        Ok(PackageBuildResult {
            path: destination.to_path_buf(),
            mode: Some(PARSED_MODE.to_string()),
            files: manifest.files.len(),
            raw_bytes,
            bytes,
            manifest,
            warnings: reader.warnings().to_vec(),
        })
    })();

    let _ = fs::remove_dir_all(&work_dir);
    res
}

pub fn create_parsed_from_source<F>(
    source: &Path,
    destination: &Path,
    selected_paths: Option<&[String]>,
    recover_tail: bool,
    ctx: &PreparserContext<'_>,
    on_progress: F,
) -> Result<PackageBuildResult>
where
    F: FnMut(ProgressEvent),
{
    let mut reader = SourceReader::open(source, recover_tail, ctx.limits.clone())?;
    build_parsed_package_from_reader(&mut reader, destination, selected_paths, ctx, on_progress)
}

#[cfg(test)]
mod replay_contract_tests {
    use super::*;

    #[test]
    fn replay_projection_discards_only_unused_evidence() {
        let event = json!({
            "source":{"sessionId":"a"}, "health":{"gap":true}, "transport":{"recordOrdinal":7},
            "encounterClock":{"transportGaps":1}, "identityCoverage":{"unknown":3},
            "actors":[{"idHash":"a","damage":12,"heal":2,"absorbDmg":3,"label":"名"}],
            "attributionEstimate":{"actors":[{"damage":99}]},
            "attribution":{"reasons":["buff_state_unknown_after_transport_gap"]},
            "buffNo":1870156, "resourceChangeSuccess":null, "kind":"apply", "durationSeconds":2.5,
            "observedAt":"2026-01-01T00:00:00Z"
        });
        let bytes = serde_json::to_vec(&event).unwrap();
        let Projected(stats) = serde_json::from_slice::<Projected<false>>(&bytes).unwrap();
        let Projected(buff) = serde_json::from_slice::<Projected<true>>(&bytes).unwrap();
        let mut expected = event;
        expected.as_object_mut().unwrap().remove("attributionEstimate");
        assert_eq!(stats, expected);
        assert!(known_gap(&stats));
        assert_eq!(ordinal_of(&stats), Some(7));
        let snap = replay_counter(&stats, 7);
        assert_eq!(snap.actors[0].damage, 12.0);
        assert_eq!(snap.actors[0].heal, 2.0);
        assert_eq!(snap.actors[0].absorb_dmg, 3.0);
        assert_eq!(buff.get("resourceChangeSuccess"), Some(&Value::Null));
        assert!(buff.get("actors").is_none());
        assert_eq!(buff["durationSeconds"], 2.5);
        assert!(serde_json::from_slice::<Projected<false>>(br#"{"attributionEstimate":[}"#).is_err());
    }

    #[test]
    fn spill_preserves_order_boundaries_and_utf8_across_flushes() -> Result<()> {
        let dir = crate::yylogs_pkg::package_workspace(&std::env::temp_dir().join("spill.yylogs"), "test")?;
        {
            let mut store = SpillStore::create(&dir.join("test.spill"))?;
            store.init_fight(1);
            store.init_fight(2);
            let text = "名".repeat(300);
            for i in 0..600 {
                store.push(1, "hits", &json!({"i":i, "s":text}))?;
                store.push(2, "series", &json!(i))?;
                assert!(store.pending < SPILL_PENDING_BYTES);
            }
            store.flush_all(2)?;
            assert_eq!(store.pending, 0);
            assert!(store.chunks[&(1, "hits")].len() > 1);
            let mut writer = GzipMemberWriter::create(&dir, "payload")?;
            store.write_section_lines(1, "hits", &mut writer, 3600)?;
            store.write_section_lines(2, "series", &mut writer, 3600)?;
            let payload = dir.join("payload.gz");
            writer.finish_append_to(&mut File::create(&payload)?)?;
            let mut data = String::new();
            flate2::read::GzDecoder::new(File::open(payload)?).read_to_string(&mut data)?;
            let mut next_hit = 0;
            let mut next_series = 0;
            for line in data.lines() {
                assert!(line.len() + 1 <= 3600);
                let obj: Value = serde_json::from_str(line)?;
                let items = obj["items"].as_array().unwrap();
                assert!((1..=SECTION_CHUNK_SIZE).contains(&items.len()));
                for item in items {
                    if obj["section"] == "hits" {
                        assert_eq!(item["i"], next_hit);
                        assert_eq!(item["s"], text);
                        next_hit += 1;
                    } else {
                        assert_eq!(obj["section"], "series");
                        assert_eq!(*item, next_series);
                        next_series += 1;
                    }
                }
            }
            assert_eq!((next_hit, next_series), (600, 600));
            let mut writer = GzipMemberWriter::create(&dir, "tiny")?;
            store.push(1, "heals", &json!(text))?;
            assert!(store.write_section_lines(1, "heals", &mut writer, 100).is_err());
        }
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn replay_clock_must_match_both_saved_battle_and_cutoff() {
        let clock = json!({
            "source":{"sessionId":"one"}, "npcNo":6, "spaceHash":"a",
            "startObservedAt":"2026-01-01T00:00:01Z", "endObservedAt":"2026-01-01T00:00:20Z"
        });
        let battle = json!({"source":{"sessionId":"one"}, "clock":clock});
        let selected = json!({"npcNo":6, "observedAt":"2026-01-01T00:00:45Z"});
        let original = json!({
            "source":{"sessionId":"one"}, "encounterClock":clock,
            "npcNo":6, "observedAt":selected["observedAt"]
        });
        assert_eq!(selected_counter_clock(&original, &battle, &selected), Some(&clock));
        for path in [
            "/source/sessionId", "/encounterClock/source/sessionId",
            "/encounterClock/startObservedAt", "/encounterClock/endObservedAt",
            "/encounterClock/spaceHash", "/encounterClock/npcNo", "/npcNo",
        ] {
            let mut invalid = original.clone();
            *invalid.pointer_mut(path).unwrap() = json!("different");
            assert!(selected_counter_clock(&invalid, &battle, &selected).is_none(), "{path}");
        }
        for time in ["2026-01-01T00:00:19Z", "2026-01-01T00:00:46Z", "bad"] {
            let mut invalid = original.clone();
            invalid["observedAt"] = json!(time);
            assert!(selected_counter_clock(&invalid, &battle, &selected).is_none());
        }
    }

    #[test]
    fn legacy_revision_digest_preserves_order_and_string_content() {
        let compact = br#"{"z":{"text":"a b \"test\""},"a":1.5}"#;
        let pretty = br#"{
            "z": { "text": "a b \"test\"" }, "a": 1.5
        }"#;
        let value: Value = serde_json::from_slice(compact).unwrap();
        let digest = hex::encode(Sha256::digest(compact));
        assert_eq!(saved_object_digest(pretty, &value).as_deref(), Some(digest.as_str()));
        assert_ne!(digest, hex::encode(Sha256::digest(serde_json::to_vec(&value).unwrap())));
        assert!(saved_object_digest(pretty, &json!({"z":"other","a":1.5})).is_none());
    }

    #[test]
    fn saved_decimal_and_numeric_flags_have_identical_hit_types() {
        for (n, expected) in [(0, "normal"), (1, "abrasion"), (2, "bash"),
                              (4, "crit"), (8, "critHeal"), (16, "evade"), (32, "unknown")] {
            for bit in [0, 524_288] {
                let bits = (n << 24) + bit;
                for input in [json!(bits.to_string()), json!(bits)] {
                    let flags = damage_flags(&json!({"damageFlags": input}));
                    assert_eq!(hit_type(flags), expected);
                    assert_eq!(flags.map(|f| f & 524_288 != 0), Some(bit != 0));
                }
            }
        }
        for bad in [json!(null), json!(-1), json!(""), json!("1.2"), json!(true),
                    json!("9007199254740992"), json!("0001"), json!("+1"), json!("not recorded")] {
            assert_eq!(damage_flags(&json!({"damageFlags": bad})), None);
        }
        assert_eq!(integer_field(&json!("233000040104")), Some(233000040104));
        assert_eq!(integer_field(&json!("9007199254740993")), Some(9007199254740993));
    }

    #[test]
    fn replay_rejects_cross_session_and_cross_version_events() {
        let game = json!({"manifestSha256":"a".repeat(64)});
        let source = ProjectionSource::new("s", Some(&game));
        assert!(source.check(&json!({"source":{"sessionId":"s","gameData":game}})).is_ok());
        assert!(source.check(&json!({"source":{"sessionId":"s"}})).is_ok());
        assert!(source.check(&json!({"source":{"sessionId":"different","gameData":game}})).is_err());
        assert!(source.check(&json!({"source":{"sessionId":"s","gameData":{"manifestSha256":"b".repeat(64)}}})).is_err());
        assert!(source.check(&json!({"source":{"sessionId":"s","gameData":null}})).is_err());
        assert!(ProjectionSource::new("s", None)
            .check(&json!({"source":{"sessionId":"s","gameData":game}})).is_err());
    }

    #[test]
    fn a_gap_keeps_legacy_estimates_without_crossing_the_hd_boundary() {
        let manifest = "b".repeat(64);
        let matches = |current, a: &Value| snapshot_policy_matches(
            current, a, "yysls-cn-simple-rdps-hd", "hd-hash", &manifest,
        );
        let old = json!({"model":"yysls-cn-simple-rdps-20261103-v38","policySha256":"old",
            "coverage":{"transportGaps":1}});
        assert!(matches(false, &old));
        assert!(!matches(true, &old));
        let hd = json!({"model":"yysls-cn-simple-rdps-hd","policySha256":"hd-hash",
            "source":{"gameData":{"manifestSha256":manifest}}});
        assert!(matches(true, &hd));
        assert!(!matches(false, &hd));
        for key in ["model", "policySha256", "source"] {
            let mut mixed = old.clone();
            mixed[key] = hd[key].clone();
            assert!(!matches(false, &mixed));
            assert!(!matches(true, &mixed));
        }
        let mut conflict = hd.clone();
        conflict["gameDataManifestSha"] = json!("d".repeat(64));
        assert!(!matches(true, &conflict));
        assert!(!matches(false, &conflict));
        assert!(!matches(false, &json!({"model":"other"})));
    }

    #[test]
    fn legacy_and_unidentified_game_data_remain_distinct() {
        assert_eq!(manifest_marker(None), None);
        for val in [json!(null), json!({}), json!({"manifestSha256": "short"}),
                    json!({"manifestSha256": "a".repeat(64), "extra": true})] {
            assert_eq!(manifest_marker(Some(&val)), Some(None));
        }
        let h = "d".repeat(64);
        assert_eq!(manifest_marker(Some(&json!({"manifestSha256": h}))), Some(Some(h.as_str())));
    }
}

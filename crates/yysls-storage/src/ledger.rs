use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub fn now_iso() -> String {
    DateTime::<Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path)?;
    }
    Ok(())
}

pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T, pretty: bool) -> Result<()> {
    let mut s = if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    if pretty {
        s.push('\n');
    }
    atomic_write_bytes(path, s.as_bytes())
}

pub fn read_json_value(path: &Path) -> Result<Value> {
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let trimmed = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    Ok(serde_json::from_str(trimmed)?)
}

/// Buffered JSONL append writer.
pub struct JsonlWriter {
    path: PathBuf,
    writer: BufWriter<File>,
    pending_lines: usize,
    flush_every: usize,
}

impl JsonlWriter {
    pub fn open_append(path: impl AsRef<Path>, flush_every: usize) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            writer: BufWriter::with_capacity(64 * 1024, file),
            pending_lines: 0,
            flush_every: flush_every.max(1),
        })
    }

    pub fn write_value(&mut self, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.writer, value)?;
        self.writer.write_all(b"\n")?;
        self.pending_lines += 1;
        if self.pending_lines >= self.flush_every {
            self.flush()?;
        }
        Ok(())
    }

    pub fn write_raw_line(&mut self, line: &str) -> Result<()> {
        self.writer.write_all(line.as_bytes())?;
        if !line.ends_with('\n') {
            self.writer.write_all(b"\n")?;
        }
        self.pending_lines += 1;
        if self.pending_lines >= self.flush_every {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        self.pending_lines = 0;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for JsonlWriter {
    fn drop(&mut self) {
        let _ = self.writer.flush();
    }
}

/// Exact port of `tools/p1-battle-archive.cjs` (`BattleArchive`).
pub struct BattleArchive {
    pub session_dir: PathBuf,
    pub source: Value,
    pub battles_dir: PathBuf,
    pub current: Option<String>,
    previous_stat_key: Option<String>,
    client_build_sha256: Option<String>,
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn recorded_build(directory: &Path, source: &Value) -> Option<String> {
    let manifest = read_json_value(&directory.join("manifest.json")).ok()?;
    let profile = manifest.get("propertySchemaProfile")?;
    let hd = source
        .get("gameData")
        .and_then(|g| g.get("manifestSha256"))
        .and_then(Value::as_str)?;
    let session_id = source.get("sessionId").and_then(Value::as_str)?;
    if manifest.get("sessionId").and_then(Value::as_str) != Some(session_id) {
        return None;
    }
    if profile.get("legacyReplayFallback").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    if !is_sha256_hex(hd)
        || manifest
            .get("gameData")
            .and_then(|g| g.get("manifestSha256"))
            .and_then(Value::as_str)
            != Some(hd)
        || profile.get("gameDataSha256").and_then(Value::as_str) != Some(hd)
    {
        return None;
    }
    let build = profile.get("clientBuildSha256").and_then(Value::as_str)?;
    if is_sha256_hex(build) {
        Some(build.to_string())
    } else {
        None
    }
}

pub fn compute_battle_id(session_id: &str, start_observed_at: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update(b":");
    hasher.update(start_observed_at.as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    hex_str[..20].to_string()
}

impl BattleArchive {
    pub fn new(session_dir: impl AsRef<Path>, source: Value) -> Result<Self> {
        let session_dir = session_dir.as_ref().to_path_buf();
        let battles_dir = session_dir.join("battles");
        fs::create_dir_all(&battles_dir)?;
        Ok(Self {
            session_dir,
            source,
            battles_dir,
            current: None,
            previous_stat_key: None,
            client_build_sha256: None,
        })
    }

    pub fn update(
        &mut self,
        snapshot: &Value,
        estimate: Option<&Value>,
        identities: &[Value],
    ) -> Result<()> {
        let Some(clock) = snapshot.get("encounterClock") else {
            return Ok(());
        };
        let Some(start_observed_at) = clock.get("startObservedAt").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(snap_session_id) = snapshot
            .get("source")
            .and_then(|s| s.get("sessionId"))
            .and_then(Value::as_str)
        else {
            return Ok(());
        };
        let Some(observed_at) = snapshot.get("observedAt").and_then(Value::as_str) else {
            return Ok(());
        };
        let obs_dt = DateTime::parse_from_rfc3339(observed_at).ok();
        let start_dt = DateTime::parse_from_rfc3339(start_observed_at).ok();
        if let (Some(o), Some(s)) = (obs_dt, start_dt) {
            if o < s {
                return Ok(());
            }
        }

        let id = compute_battle_id(snap_session_id, start_observed_at);
        let dir = self.battles_dir.join(&id);
        fs::create_dir_all(&dir)?;

        let stats = json!({
            "observedAt": snapshot.get("observedAt").cloned().unwrap_or(Value::Null),
            "npcNo": snapshot.get("npcNo").cloned().unwrap_or(Value::Null),
            "timeCostSeconds": snapshot.get("timeCostSeconds").cloned().unwrap_or(Value::Null),
            "actors": snapshot.get("actors").cloned().unwrap_or_else(|| json!([])),
            "sequence": snapshot.get("sequence").cloned().unwrap_or(Value::Null),
        });
        let stat_key = serde_json::to_string(&stats)?;

        if self.current.as_deref() != Some(id.as_str()) {
            let same_source = self.source.get("sessionId").and_then(Value::as_str)
                == Some(snap_session_id)
                && self
                    .source
                    .get("gameData")
                    .and_then(|g| g.get("manifestSha256"))
                    == snapshot
                        .get("source")
                        .and_then(|s| s.get("gameData"))
                        .and_then(|g| g.get("manifestSha256"));
            self.client_build_sha256 = if same_source {
                recorded_build(&self.session_dir, &self.source)
            } else {
                None
            };
            self.current = Some(id.clone());
            self.previous_stat_key = None;
            let mut idx_file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.battles_dir.join("index.jsonl"))?;
            let idx_entry = json!({
                "id": id,
                "source": self.source,
                "startObservedAt": start_observed_at,
                "path": id,
            });
            writeln!(idx_file, "{}", serde_json::to_string(&idx_entry)?)?;
        }

        let mut recorded = snapshot.clone();
        if let Some(obj) = recorded.as_object_mut() {
            let mut src = obj.get("source").cloned().unwrap_or_else(|| json!({}));
            if let Some(so) = src.as_object_mut() {
                so.insert("mode".into(), json!("replay"));
            }
            obj.insert("source".into(), src);
            let mut health = obj.get("health").cloned().unwrap_or_else(|| json!({}));
            if let Some(ho) = health.as_object_mut() {
                ho.insert("status".into(), json!("recorded"));
                ho.insert("session".into(), json!("recorded"));
            }
            obj.insert("health".into(), health);
        }

        let matching_estimate = estimate.filter(|e| {
            e.get("encounterAnchor").and_then(Value::as_str) == Some(start_observed_at)
        });

        if self.previous_stat_key.as_deref() != Some(stat_key.as_str()) {
            let mut snap_f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("snapshots.jsonl"))?;
            let snap_row = json!({
                "statistics": stats,
                "attribution": matching_estimate.cloned().unwrap_or(Value::Null),
            });
            writeln!(snap_f, "{}", serde_json::to_string(&snap_row)?)?;

            let mut stat_f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("statistics.jsonl"))?;
            writeln!(stat_f, "{}", serde_json::to_string(&recorded)?)?;

            self.previous_stat_key = Some(stat_key);
        }

        atomic_write_json(&dir.join("latest.json"), &recorded, false)?;
        atomic_write_json(
            &dir.join("identities.json"),
            &json!({ "source": self.source, "names": identities }),
            false,
        )?;
        if let Some(est) = matching_estimate {
            atomic_write_json(&dir.join("attribution-estimate.json"), est, false)?;
        }

        let health_status = snapshot
            .get("health")
            .and_then(|h| h.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let status = if clock.get("endObservedAt").and_then(Value::as_str).is_some() {
            "ended"
        } else if health_status == "stopped" || health_status == "invalid" {
            "interrupted"
        } else {
            "active"
        };

        let mut data = json!({
            "schemaVersion": 1,
            "id": id,
            "source": self.source,
            "updatedAt": now_iso(),
            "status": status,
            "clock": clock,
            "statistics": stats,
            "identities": identities,
            "attribution": matching_estimate.cloned().unwrap_or(Value::Null),
            "health": snapshot.get("health").cloned().unwrap_or(Value::Null),
            "rawSessionDirectory": "../..",
            "rawFiles": [
                "manifest.json",
                "transport.private.tsv",
                "damage-events.jsonl",
                "buff-events.jsonl",
                "encounter-events.jsonl",
                "attribute-events.jsonl",
                "attribution-hit-estimates.jsonl",
                "settlement-details.jsonl"
            ],
            "scope": "Per-fight snapshots and attribution with shared retained raw session evidence. Reception clock; missing events are not reconstructed."
        });
        if let Some(build) = &self.client_build_sha256 {
            if let Some(o) = data.as_object_mut() {
                o.insert("clientBuildSha256".into(), json!(build));
            }
        }
        atomic_write_json(&dir.join("battle.json"), &data, false)?;
        Ok(())
    }

    pub fn write_schools(&self, schools: &Value) -> Result<()> {
        let Some(ref id) = self.current else {
            return Ok(());
        };
        let dir = self.battles_dir.join(id);
        fs::create_dir_all(&dir)?;
        atomic_write_json(&dir.join("schools.json"), schools, false)
    }
}

/// Persistent identity cache (`%APPDATA%\YyslsLogs\identity-cache.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityCache {
    #[serde(default = "default_schema_v1")]
    pub schema_version: u32,
    #[serde(default)]
    pub names: HashMap<String, IdentityCacheEntry>,
}

fn default_schema_v1() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityCacheEntry {
    pub id_hash: String,
    pub name: String,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

impl IdentityCache {
    pub fn load(path: &Path) -> Self {
        read_json_value(path)
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        atomic_write_json(path, self, true)
    }

    pub fn record(&mut self, id_hash: &str, name: &str, source: Option<&str>) -> bool {
        if id_hash.is_empty() || name.trim().is_empty() {
            return false;
        }
        let changed = self
            .names
            .get(id_hash)
            .map(|e| e.name != name)
            .unwrap_or(true);
        if changed {
            self.names.insert(
                id_hash.to_string(),
                IdentityCacheEntry {
                    id_hash: id_hash.to_string(),
                    name: name.to_string(),
                    updated_at: Some(now_iso()),
                    source: source.map(str::to_string),
                },
            );
        }
        changed
    }
}

/// Capture location preference (`%APPDATA%\YyslsLogs\capture-location.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureLocationConfig {
    #[serde(default = "default_schema_v1")]
    pub schema_version: u32,
    #[serde(default)]
    pub capture_root: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

impl CaptureLocationConfig {
    pub fn load(data_root: &Path) -> Option<PathBuf> {
        let p = data_root.join("capture-location.json");
        let v = read_json_value(&p).ok()?;
        let root = v
            .get("captureRoot")
            .or_else(|| v.get("directory"))
            .or_else(|| v.get("path"))
            .and_then(Value::as_str)?;
        if root.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(root))
        }
    }

    pub fn save(data_root: &Path, capture_root: &Path) -> Result<()> {
        let cfg = Self {
            schema_version: 1,
            capture_root: Some(capture_root.to_string_lossy().into_owned()),
            updated_at: Some(now_iso()),
        };
        atomic_write_json(&data_root.join("capture-location.json"), &cfg, true)
    }
}

/// YyslsCommander-compatible `%APPDATA%\YyslsLogs\service.json` heartbeat schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub pid: u32,
    pub status: String,
    pub capture_active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encounter_events_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buff_events_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute_events_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_events_path: Option<String>,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl ServiceStatus {
    pub fn write(&self, data_root: &Path) -> Result<()> {
        atomic_write_json(&data_root.join("service.json"), self, true)
    }
}

/// Unified session ledger managing all 0.5.12-compatible sidecars + BattleArchive + YyslsCommander files.
pub struct SessionLedger {
    pub session_dir: PathBuf,
    pub capture_dir: PathBuf,
    pub battle_archive: BattleArchive,
    pub damage_writer: JsonlWriter,
    pub buff_writer: JsonlWriter,
    pub encounter_writer: JsonlWriter,
    pub attribute_writer: JsonlWriter,
    pub settlement_writer: JsonlWriter,
    pub tips_writer: JsonlWriter,
    pub resource_writer: JsonlWriter,
    pub outcome_writer: JsonlWriter,
    pub monitor_writer: JsonlWriter,
    pub hit_estimate_writer: JsonlWriter,
    pub diagnostics_writer: JsonlWriter,
}

impl SessionLedger {
    pub fn open(session_dir: impl AsRef<Path>, source: Value) -> Result<Self> {
        let session_dir = session_dir.as_ref().to_path_buf();
        let capture_dir = session_dir.join("capture");
        fs::create_dir_all(&capture_dir)?;
        let battle_archive = BattleArchive::new(&capture_dir, source)?;
        Ok(Self {
            session_dir,
            damage_writer: JsonlWriter::open_append(capture_dir.join("damage-events.jsonl"), 64)?,
            buff_writer: JsonlWriter::open_append(capture_dir.join("buff-events.jsonl"), 32)?,
            encounter_writer: JsonlWriter::open_append(capture_dir.join("encounter-events.jsonl"), 8)?,
            attribute_writer: JsonlWriter::open_append(capture_dir.join("attribute-events.jsonl"), 32)?,
            settlement_writer: JsonlWriter::open_append(capture_dir.join("settlement-details.jsonl"), 1)?,
            tips_writer: JsonlWriter::open_append(capture_dir.join("auxiliary-number-tips.jsonl"), 64)?,
            resource_writer: JsonlWriter::open_append(capture_dir.join("resource-states.jsonl"), 32)?,
            outcome_writer: JsonlWriter::open_append(capture_dir.join("fight-outcome-events.jsonl"), 1)?,
            monitor_writer: JsonlWriter::open_append(capture_dir.join("monitor-events.jsonl"), 1)?,
            hit_estimate_writer: JsonlWriter::open_append(
                capture_dir.join("attribution-hit-estimates.jsonl"),
                64,
            )?,
            diagnostics_writer: JsonlWriter::open_append(
                capture_dir.join("network-diagnostics.jsonl"),
                1,
            )?,
            capture_dir,
            battle_archive,
        })
    }

    pub fn write_manifest(&self, manifest: &Value) -> Result<()> {
        atomic_write_json(&self.capture_dir.join("manifest.json"), manifest, true)
    }

    pub fn write_latest(&self, latest: &Value) -> Result<()> {
        atomic_write_json(&self.capture_dir.join("latest.json"), latest, false)
    }

    pub fn write_identities(&self, identities: &Value) -> Result<()> {
        atomic_write_json(&self.capture_dir.join("identities.json"), identities, false)
    }

    pub fn write_completion(&mut self, completion: &Value) -> Result<()> {
        self.flush_all()?;
        atomic_write_json(&self.capture_dir.join("completion.json"), completion, true)
    }

    pub fn flush_all(&mut self) -> Result<()> {
        self.damage_writer.flush()?;
        self.buff_writer.flush()?;
        self.encounter_writer.flush()?;
        self.attribute_writer.flush()?;
        self.settlement_writer.flush()?;
        self.tips_writer.flush()?;
        self.resource_writer.flush()?;
        self.outcome_writer.flush()?;
        self.monitor_writer.flush()?;
        self.hit_estimate_writer.flush()?;
        self.diagnostics_writer.flush()?;
        Ok(())
    }
}

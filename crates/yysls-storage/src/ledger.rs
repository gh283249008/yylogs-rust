use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::{to_raw_value, RawValue};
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
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let suffix = TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!(
        "{}.{}.{suffix}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
    let result = f.write_all(bytes).and_then(|_| f.flush());
    drop(f);
    // Windows rename replaces an existing file atomically. Never delete the last
    // working snapshot if another process has the destination locked.
    if let Err(error) = result.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(error.into());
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
    previous_stat_key: Option<Box<RawValue>>,
    saved_schools: Option<Value>,
    client_build_sha256: Option<String>,
}

// Only reuse a serialized estimate inside a snapshot when the caller passed
// that exact field. Older call sites can supply an independent estimate.
type EncodedEstimate<'a> = (&'a Value, &'a RawValue);

#[derive(Serialize)]
#[serde(untagged)]
enum SnapshotField<'a> {
    Json(&'a Value),
    Encoded(&'a RawValue),
}

fn snapshot_json(
    snapshot: &Value,
    estimate: Option<EncodedEstimate<'_>>,
    replay: bool,
) -> serde_json::Result<Box<RawValue>> {
    let embedded = estimate.filter(|(value, _)| {
        snapshot.get("attributionEstimate").is_some_and(|v| std::ptr::eq(v, *value))
    });
    if !replay && embedded.is_none() {
        return to_raw_value(snapshot);
    }
    let Some(object) = snapshot.as_object() else { return to_raw_value(snapshot) };
    let (mut source, mut health);
    let mut fields: BTreeMap<_, _> = object.iter()
        .map(|(k, v)| (k.as_str(), SnapshotField::Json(v)))
        .collect();
    if let Some((_, encoded)) = embedded {
        fields.insert("attributionEstimate", SnapshotField::Encoded(encoded));
    }
    if replay {
        // Preserve unknown fields, including any fields inside source and health.
        source = object.get("source").cloned().unwrap_or_else(|| json!({}));
        if let Some(src) = source.as_object_mut() {
            src.insert("mode".into(), json!("replay"));
        }
        health = object.get("health").cloned().unwrap_or_else(|| json!({}));
        if let Some(h) = health.as_object_mut() {
            h.insert("status".into(), json!("recorded"));
            h.insert("session".into(), json!("recorded"));
        }
        fields.insert("source", SnapshotField::Json(&source));
        fields.insert("health", SnapshotField::Json(&health));
    }
    to_raw_value(&fields)
}

// Keep the compact JSON field order produced by serde_json::Value. Passing
// RawValue directly to the writer avoids rebuilding nested object trees.
#[derive(Serialize)]
struct Identities<'a> {
    names: &'a RawValue,
    source: &'a Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BattleStatistics<'a> {
    actors: &'a Value,
    npc_no: &'a Value,
    observed_at: &'a Value,
    sequence: &'a Value,
    time_cost_seconds: &'a Value,
}

#[derive(Serialize)]
struct BattleSnapshot<'a> {
    attribution: Option<&'a RawValue>,
    statistics: &'a RawValue,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BattleRecord<'a> {
    attribution: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_build_sha256: Option<&'a str>,
    clock: &'a Value,
    health: &'a Value,
    id: &'a str,
    identities: &'a RawValue,
    raw_files: &'a [&'a str],
    raw_session_directory: &'a str,
    schema_version: u32,
    scope: &'a str,
    source: &'a Value,
    statistics: &'a RawValue,
    status: &'a str,
    updated_at: String,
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
            saved_schools: None,
            client_build_sha256: None,
        })
    }

    pub fn update(
        &mut self,
        snapshot: &Value,
        estimate: Option<&Value>,
        identities: &[Value],
    ) -> Result<()> {
        let encoded = estimate.map(to_raw_value).transpose()?;
        let names = to_raw_value(&identities)?;
        self.update_encoded(snapshot, estimate.zip(encoded.as_deref()), &names)
    }

    fn update_encoded(
        &mut self,
        snapshot: &Value,
        estimate: Option<EncodedEstimate<'_>>,
        identities: &RawValue,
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
        let Some(npc) = snapshot.get("npcNo").and_then(Value::as_i64).filter(|n| *n > 0) else {
            return Ok(());
        };
        let (Ok(obs), Ok(start)) = (
            DateTime::parse_from_rfc3339(observed_at), DateTime::parse_from_rfc3339(start_observed_at),
        ) else {
            return Ok(());
        };
        if obs < start || clock.get("npcNo").and_then(Value::as_i64) != Some(npc)
            || self.source.get("sessionId").and_then(Value::as_str) != Some(snap_session_id)
            || snapshot.pointer("/source/gameData") != self.source.get("gameData")
            || !snapshot.get("actors").and_then(Value::as_array).is_some_and(|rows|
                rows.iter().any(|a| a.get("damage").and_then(Value::as_f64).is_some_and(|n| n > 0.0)))
            || yysls_domain::combat_model::EncounterClock::from_record(clock, snap_session_id).is_none()
        {
            return Ok(());
        }

        let id = compute_battle_id(snap_session_id, start_observed_at);
        let dir = self.battles_dir.join(&id);
        fs::create_dir_all(&dir)?;

        let stats = to_raw_value(&BattleStatistics {
            actors: &snapshot["actors"],
            npc_no: &snapshot["npcNo"],
            observed_at: &snapshot["observedAt"],
            sequence: &snapshot["sequence"],
            time_cost_seconds: &snapshot["timeCostSeconds"],
        })?;

        if self.current.as_deref() != Some(id.as_str()) {
            self.client_build_sha256 = recorded_build(&self.session_dir, &self.source);
            self.current = Some(id.clone());
            self.previous_stat_key = None;
            self.saved_schools = None;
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

        let recorded = snapshot_json(snapshot, estimate, true)?;
        let matching_estimate = estimate.filter(|(e, _)| {
            e.get("encounterAnchor").and_then(Value::as_str) == Some(start_observed_at)
                && e.get("throughObservedAt").and_then(Value::as_str) == Some(observed_at)
                && e.get("npcNo").and_then(Value::as_i64) == Some(npc)
                && e.pointer("/source/sessionId").or_else(|| e.get("sessionId")).and_then(Value::as_str)
                    == Some(snap_session_id)
                && e.get("spaceHash").is_none_or(|s| Some(s) == clock.get("spaceHash"))
        }).map(|(_, raw)| raw);

        let statistics: &RawValue = if self.previous_stat_key.as_deref().map(RawValue::get) != Some(stats.get()) {
            let mut snap_f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("snapshots.jsonl"))?;
            let snap_row = BattleSnapshot { statistics: &stats, attribution: matching_estimate };
            writeln!(snap_f, "{}", serde_json::to_string(&snap_row)?)?;

            let mut stat_f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("statistics.jsonl"))?;
            writeln!(stat_f, "{}", recorded.get())?;
            self.previous_stat_key.insert(stats)
        } else {
            &stats
        };

        atomic_write_bytes(&dir.join("latest.json"), recorded.get().as_bytes())?;
        atomic_write_json(
            &dir.join("identities.json"),
            &Identities { source: &self.source, names: identities },
            false,
        )?;
        if let Some(est) = matching_estimate {
            atomic_write_bytes(&dir.join("attribution-estimate.json"), est.get().as_bytes())?;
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

        let data = BattleRecord {
            schema_version: 1,
            id: &id,
            source: &self.source,
            updated_at: now_iso(),
            status,
            clock,
            statistics,
            identities,
            attribution: matching_estimate,
            client_build_sha256: self.client_build_sha256.as_deref(),
            health: &snapshot["health"],
            raw_session_directory: "../..",
            raw_files: &[
                "manifest.json",
                "transport.private.tsv",
                "damage-events.jsonl",
                "buff-events.jsonl",
                "encounter-events.jsonl",
                "attribute-events.jsonl",
                "attribution-hit-estimates.jsonl",
                "settlement-details.jsonl"
            ],
            scope: "Per-fight snapshots and attribution with shared retained raw session evidence. Reception clock; missing events are not reconstructed.",
        };
        atomic_write_json(&dir.join("battle.json"), &data, false)?;
        Ok(())
    }

    /// A boss can leave combat without a final cumulative row. Update only the
    /// matching clock, preserving the original through-time and the snapshot count.
    pub fn refresh_clock(&self, clock: &Value) -> Result<()> {
        let (Some(id), Some(sid)) = (&self.current, self.source.get("sessionId").and_then(Value::as_str))
            else { return Ok(()) };
        let Some(c) = yysls_domain::combat_model::EncounterClock::from_record(clock, sid)
            else { return Ok(()) };
        if compute_battle_id(sid, &c.start_observed_at) != *id || c.npc_no.is_none() {
            return Ok(());
        }
        let dir = self.battles_dir.join(id);
        let mut data = read_json_value(&dir.join("battle.json"))?;
        let mut recorded = read_json_value(&dir.join("latest.json"))?;
        let matches = |prev: &Value| {
            yysls_domain::combat_model::EncounterClock::from_record(prev, sid)
                .is_some_and(|old| c.matches(&old) && old.npc_no == c.npc_no
                    && (old.end_observed_at.is_none() || old.end_observed_at == c.end_observed_at))
        };
        if !matches(&data["clock"]) || !matches(&recorded["encounterClock"]) {
            return Ok(());
        }
        data["clock"] = clock.clone();
        data["updatedAt"] = json!(now_iso());
        if c.end_observed_at.is_some() {
            data["status"] = json!("ended");
        }
        recorded["encounterClock"] = clock.clone();
        atomic_write_json(&dir.join("latest.json"), &recorded, false)?;
        atomic_write_json(&dir.join("battle.json"), &data, false)?;
        let file = self.session_dir.join("latest.json");
        if file.is_file() {
            let mut last = read_json_value(&file)?;
            if matches(&last["encounterClock"]) {
                last["encounterClock"] = clock.clone();
                atomic_write_json(&file, &last, false)?;
            }
        }
        Ok(())
    }

    pub fn write_schools(&mut self, schools: &Value) -> Result<()> {
        let Some(ref id) = self.current else {
            return Ok(());
        };
        if self.saved_schools.as_ref() == Some(schools) {
            return Ok(());
        }
        let dir = self.battles_dir.join(id);
        fs::create_dir_all(&dir)?;
        atomic_write_json(&dir.join("schools.json"), schools, false)?;
        self.saved_schools = Some(schools.clone());
        Ok(())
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
    pub roots: Vec<String>,
    #[serde(default)]
    pub capture_root: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

impl CaptureLocationConfig {
    /// Read both the 0.5.x ordered roots and earlier single-folder layouts.
    /// A malformed preference is different from a fresh installation.
    pub fn configured_roots(data_root: &Path) -> Result<Vec<PathBuf>> {
        let file = data_root.join("capture-location.json");
        if !file.try_exists()? {
            return Ok(vec![data_root.join("sessions")]);
        }
        let v = read_json_value(&file).context("记录目录设置无法读取，请在增益设置中重新选择")?;
        anyhow::ensure!(v.get("schemaVersion").is_none_or(|s| s.as_u64() == Some(1)),
            "无法识别记录目录设置版本");
        let mut roots = Vec::<PathBuf>::new();
        let mut add_root = |value: &Value| -> Result<()> {
            let root = value.as_str().map(PathBuf::from).filter(|p| p.is_absolute())
                .context("记录目录须为完整路径，请在增益设置中重新选择")?;
            let root = strip_extended_win_prefix(&root);
            if !roots.iter().any(|p| p.as_os_str().eq_ignore_ascii_case(root.as_os_str())) {
                roots.push(root);
            }
            Ok(())
        };
        match v.get("roots") {
            Some(Value::Array(items)) if !items.is_empty() => {
                for item in items { add_root(item)?; }
            }
            Some(other) if !other.is_array() => anyhow::bail!("记录目录列表无效"),
            _ => {
                let old = v.get("captureRoot").or_else(|| v.get("directory")).or_else(|| v.get("path"))
                    .context("记录目录设置无效，请在增益设置中重新选择")?;
                add_root(old)?;
            }
        }
        Ok(roots)
    }

    pub fn load_roots(data_root: &Path) -> Vec<PathBuf> {
        Self::configured_roots(data_root).unwrap_or_default()
    }

    pub fn primary(data_root: &Path) -> Result<PathBuf> {
        Self::configured_roots(data_root)?.into_iter().next().context("未选择记录目录")
    }

    pub fn load(data_root: &Path) -> Option<PathBuf> {
        let p = data_root.join("capture-location.json");
        if !p.is_file() {
            return None;
        }
        Self::load_roots(data_root).into_iter().next()
    }

    pub fn save(data_root: &Path, capture_root: &Path) -> Result<()> {
        anyhow::ensure!(capture_root.is_absolute() && capture_root.is_dir(), "请选择有效的完整目录");
        let selected = strip_extended_win_prefix(&fs::canonicalize(capture_root)?);
        let selected_str = selected.to_str().context("记录目录名称无法保存")?.to_owned();
        let prev = match Self::configured_roots(data_root) {
            Ok(roots) => roots,
            Err(_) => {
                // A user explicitly reselected a folder. Preserve the old file
                // byte-for-byte even when its schema or JSON is unreadable.
                let raw = fs::read(data_root.join("capture-location.json"))?;
                let saved = data_root.join(format!(
                    "capture-location.json.invalid-{}-{}", std::process::id(), DateTime::<Utc>::from(std::time::SystemTime::now()).timestamp_micros()
                ));
                let mut out = OpenOptions::new().write(true).create_new(true).open(saved)?;
                out.write_all(&raw)?;
                out.sync_all()?;
                vec![data_root.join("sessions")]
            }
        };
        let mut roots = vec![selected_str.clone()];
        for r in prev {
            let s = strip_extended_win_prefix(&r).to_string_lossy().into_owned();
            if !s.eq_ignore_ascii_case(&selected_str) {
                roots.push(s);
            }
        }
        let cfg = Self {
            schema_version: 1,
            roots,
            capture_root: Some(selected_str),
            updated_at: Some(now_iso()),
        };
        atomic_write_json(&data_root.join("capture-location.json"), &cfg, true)
    }
}

/// Strips Windows `\\?\` verbatim path prefix so canonicalized paths match `fs.realpathSync.native`
/// and satisfy `YyslsCommander 0.2.3` `local()` drive-letter regex `/^[a-z]:[\\/]/i`.
pub fn strip_extended_win_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if !rest.starts_with("UNC\\") {
            return PathBuf::from(rest);
        }
    }
    p.to_path_buf()
}

/// Computes the exact 24-hex-char deterministic session ID verified by `YyslsCommander 0.2.3` (`live.cjs:54`):
/// `sha256(JSON.stringify([pid, processStartUtc, flow, serverEncryptedOrigin, initialStateSha256])).slice(0, 24)`.
pub fn compute_commander_session_id(
    pid: u32,
    process_start_utc: &str,
    flow: &Value,
    server_encrypted_origin: u64,
    initial_state_sha256: &str,
) -> Result<String> {
    let arr = json!([
        pid,
        process_start_utc,
        flow,
        server_encrypted_origin,
        initial_state_sha256
    ]);
    let bytes = serde_json::to_vec(&arr)?;
    Ok(hex::encode(Sha256::digest(&bytes))[..24].to_string())
}

/// Input bundle for writing `0.5.12` + `YyslsCommander 0.2.3` compatible session anchor & manifest files.
pub struct CommanderSessionSpec<'a> {
    pub session_dir: &'a Path,
    pub data_root: &'a Path,
    pub resources_root: &'a Path,
    pub pid: u32,
    pub process_start_utc: &'a str,
    pub process_path: &'a Path,
    pub client_build_sha256: &'a str,
    pub game_data_manifest_sha256: Option<&'a str>,
    pub transport: &'a str, // "tcp" | "kcp"
    pub flow: Value,
    pub capture_interface: &'a str,
    pub server_encrypted_origin: u64,
    pub kcp_meta: Option<Value>,
    pub rc4_i: u32,
    pub rc4_j: u32,
    pub rc4_s: &'a [u8],
    pub anchor_records: usize,
    pub buff_schema_evidence: Vec<Value>,
    pub property_schema_profile: Value,
    pub decoder_envelope: Option<Value>,
    pub remote_verified_schema_bytes: Option<&'a [u8]>,
}

#[derive(Debug, Clone)]
pub struct CommanderSessionWritten {
    pub session_id: String,
    pub initial_state_sha256: String,
    pub config_sha256: String,
}

/// Writes `initialization/initial-state.json`, `initialization/cipher-anchor-report.json`,
/// `session.private.json`, and `capture/manifest.json` matching `0.5.12` and `YyslsCommander 0.2.3`.
pub fn write_commander_session_files(spec: &CommanderSessionSpec<'_>) -> Result<CommanderSessionWritten> {
    let session_dir = strip_extended_win_prefix(
        &fs::canonicalize(spec.session_dir).unwrap_or_else(|_| spec.session_dir.to_path_buf()),
    );
    let init_dir = session_dir.join("initialization");
    let capture_dir = session_dir.join("capture");
    fs::create_dir_all(&init_dir)?;
    fs::create_dir_all(&capture_dir)?;

    let res_canon = strip_extended_win_prefix(
        &fs::canonicalize(spec.resources_root).unwrap_or_else(|_| spec.resources_root.to_path_buf()),
    );

    // 1. initialization/initial-state.json
    if spec.rc4_s.len() != 256 {
        anyhow::bail!("RC4 S-box must contain 256 bytes, got {}", spec.rc4_s.len());
    }
    let s_vec: Vec<u32> = spec.rc4_s.iter().map(|&b| b as u32).collect();
    let state_val = json!({
        "i": spec.rc4_i,
        "j": spec.rc4_j,
        "S": s_vec,
    });
    let state_bytes = serde_json::to_vec(&state_val)?;
    let initial_state_file = init_dir.join("initial-state.json");
    atomic_write_bytes(&initial_state_file, &state_bytes)?;
    let initial_state_sha256 = hex::encode(Sha256::digest(&state_bytes));

    // 2. initialization/cipher-anchor-report.json
    let mut meta = json!({
        "pid": spec.pid,
        "gaps": 0,
        "overlapsVerified": true,
        "flow": spec.flow,
        "captureStartTcpSequence": spec.server_encrypted_origin,
        "interface": spec.capture_interface,
    });
    if spec.transport == "kcp" {
        if let (Some(mo), Some(kcp)) = (meta.as_object_mut(), spec.kcp_meta.as_ref()) {
            mo.insert("transport".into(), json!("kcp"));
            if let Some(v) = kcp.get("conversation") {
                mo.insert("kcpConversation".into(), v.clone());
            }
            if let Some(v) = kcp.get("firstSequence") {
                mo.insert("kcpFirstSequence".into(), v.clone());
            }
            if let Some(v) = kcp.get("remoteEndpoint") {
                mo.insert("remoteEndpoint".into(), v.clone());
            }
        }
    }
    let report_val = json!({
        "unique": true,
        "roundTrip": true,
        "validatedCandidates": [{ "schema": { "valid": true } }],
        "anchor": {
            "stateFile": "initial-state.json",
            "stateSha256": initial_state_sha256,
            "captureStartTcpSequence": spec.server_encrypted_origin,
            "records": spec.anchor_records,
        },
        "metadata": meta,
    });
    let report_bytes = serde_json::to_vec(&report_val)?;
    let report_file = init_dir.join("cipher-anchor-report.json");
    atomic_write_bytes(&report_file, &report_bytes)?;
    let report_sha256 = hex::encode(Sha256::digest(&report_bytes));

    // 3. Optional verified-schema.json if using a remote signed decoder profile
    let mut prop_profile = spec.property_schema_profile.clone();
    if let Some(dict_bytes) = spec.remote_verified_schema_bytes {
        let verified_path = capture_dir.join("verified-schema.json");
        atomic_write_bytes(&verified_path, dict_bytes)?;
        if let Some(po) = prop_profile.as_object_mut() {
            po.insert(
                "file".into(),
                json!(verified_path.to_string_lossy().into_owned()),
            );
        }
    }

    // 4. session.private.json (virtual locator paths under resources_root so unmodified
    //    Commander 0.2.3 resolves resources_root cleanly without executing python/tshark!)
    let gd_obj = spec
        .game_data_manifest_sha256
        .map(|h| json!({ "manifestSha256": h }));
    let mut config_val = json!({
        "identityCacheFile": strip_extended_win_prefix(&spec.data_root.join("identity-cache.json")).to_string_lossy().into_owned(),
        "clientBuildSha256": spec.client_build_sha256,
        "pid": spec.pid,
        "processStartUtc": spec.process_start_utc,
        "processPath": strip_extended_win_prefix(spec.process_path).to_string_lossy().into_owned(),
        "transport": spec.transport,
        "flow": spec.flow,
        "captureInterface": spec.capture_interface,
        "python": res_canon.join("runtime").join("python").join("python.exe").to_string_lossy().into_owned(),
        "tshark": res_canon.join("runtime").join("wireshark").join("tshark.exe").to_string_lossy().into_owned(),
        "serverEncryptedOrigin": spec.server_encrypted_origin,
        "initialStateFile": initial_state_file.to_string_lossy().into_owned(),
        "initialStateSha256": initial_state_sha256,
        "cipherStateKind": "validated-midstream",
        "cipherAnchorReport": report_file.to_string_lossy().into_owned(),
        "cipherAnchorReportSha256": report_sha256,
        "gapTimeoutMs": 3000,
    });
    if let Some(co) = config_val.as_object_mut() {
        if let Some(ref gd) = gd_obj {
            co.insert("gameData".into(), gd.clone());
        }
        if let Some(ref kcp) = spec.kcp_meta {
            co.insert("kcp".into(), kcp.clone());
        }
        if let Some(ref env) = spec.decoder_envelope {
            co.insert("decoderEnvelope".into(), env.clone());
        }
    }
    let config_bytes = serde_json::to_vec(&config_val)?;
    let config_file = session_dir.join("session.private.json");
    atomic_write_bytes(&config_file, &config_bytes)?;
    let config_sha256 = hex::encode(Sha256::digest(&config_bytes));

    // 5. Compute exact deterministic sessionId matching Commander 0.2.3 live.cjs:54
    let session_id = compute_commander_session_id(
        spec.pid,
        spec.process_start_utc,
        &spec.flow,
        spec.server_encrypted_origin,
        &initial_state_sha256,
    )?;

    // 6. capture/manifest.json
    let transport_format = if spec.transport == "kcp" {
        let env_str = spec
            .kcp_meta
            .as_ref()
            .and_then(|k| k.get("envelope"))
            .and_then(Value::as_str)
            .unwrap_or("direct");
        json!({
            "version": 3,
            "transport": "kcp",
            "envelope": env_str,
        })
    } else {
        json!({
            "version": 2,
            "transport": "tcp",
        })
    };

    let mut manifest_val = json!({
        "schemaVersion": 1,
        "startedAt": now_iso(),
        "mode": "live",
        "producer": "yysls-logs-rust",
        "sessionId": session_id,
        "configPath": config_file.to_string_lossy().into_owned(),
        "configSha256": config_sha256,
        "pid": spec.pid,
        "processStartUtc": spec.process_start_utc,
        "flow": spec.flow,
        "interface": spec.capture_interface,
        "serverEncryptedOrigin": spec.server_encrypted_origin,
        "initialStateSha256": initial_state_sha256,
        "transportFormat": transport_format,
        "buffSchemaEvidence": spec.buff_schema_evidence,
        "propertySchemaProfile": prop_profile,
    });
    if let (Some(mo), Some(ref gd)) = (manifest_val.as_object_mut(), &gd_obj) {
        mo.insert("gameData".into(), gd.clone());
    }
    atomic_write_json(&capture_dir.join("manifest.json"), &manifest_val, true)?;

    Ok(CommanderSessionWritten {
        session_id,
        initial_state_sha256,
        config_sha256,
    })
}

/// YyslsCommander 0.2.3-compatible `%APPDATA%\YyslsLogs\service.json` heartbeat schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceStatus {
    pub at: String,
    pub pid: u32,
    pub launch_id: String,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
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
    pub statistics_writer: JsonlWriter,
    pub attribution_writer: JsonlWriter,
    write_failure: Option<String>,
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
    pub transport_writer: JsonlWriter,
}

impl SessionLedger {
    pub fn open(session_dir: impl AsRef<Path>, source: Value) -> Result<Self> {
        let session_dir = session_dir.as_ref().to_path_buf();
        let capture_dir = session_dir.join("capture");
        fs::create_dir_all(&capture_dir)?;
        let battle_archive = BattleArchive::new(&capture_dir, source)?;
        Ok(Self {
            session_dir,
            statistics_writer: JsonlWriter::open_append(capture_dir.join("statistics.jsonl"), 1)?,
            attribution_writer: JsonlWriter::open_append(capture_dir.join("attribution-estimates.jsonl"), 1)?,
            write_failure: None,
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
            transport_writer: JsonlWriter::open_append(
                capture_dir.join("transport.private.tsv"),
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

    /// Keep the raw writer running if a derived file fails, but never report a
    /// clean recording after losing an event. Network diagnostics are optional.
    pub fn record(&mut self, write: impl FnOnce(&mut Self) -> Result<()>) {
        let result = write(self);
        let _ = self.record_result(result);
    }

    fn record_result<T, E: std::fmt::Display>(&mut self, result: std::result::Result<T, E>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.write_failure.get_or_insert_with(|| error.to_string());
                None
            }
        }
    }

    pub fn write_failed(&self) -> bool {
        self.write_failure.is_some()
    }

    pub fn record_snapshot(&mut self, snapshot: &Value, estimate: &Value, identities: &[Value]) {
        // Reuse the compact JSON for every destination of this update only.
        // A failed output must not suppress writes to independent destinations.
        let raw = self.record_result(to_raw_value(estimate));
        let estimate = raw.as_deref().map(|json| (estimate, json));
        let current = self.record_result(snapshot_json(snapshot, estimate, false));
        if let Some(row) = &current {
            self.record(|s| s.statistics_writer.write_raw_line(row.get()));
        }
        if let Some((_, row)) = estimate {
            self.record(|s| s.attribution_writer.write_raw_line(row.get()));
            self.record(|s| atomic_write_bytes(
                &s.capture_dir.join("attribution-estimate.json"), row.get().as_bytes(),
            ));
        }
        if let Some(row) = current {
            self.record(|s| atomic_write_bytes(&s.capture_dir.join("latest.json"), row.get().as_bytes()));
        }
        if let Some(names) = self.record_result(to_raw_value(&identities)) {
            let document = Identities { source: &snapshot["source"], names: &names };
            self.record(|s| atomic_write_json(&s.capture_dir.join("identities.json"), &document, false));
            self.record(|s| s.battle_archive.update_encoded(snapshot, estimate, &names));
        }
    }

    pub fn write_completion(&mut self, completion: &Value) -> Result<()> {
        let mut state = completion.clone();
        let result = self.flush_all();
        if let Err(error) = &result {
            state["drainComplete"] = json!(false);
            state["failed"] = json!(true);
            state["writeError"] = json!(error.to_string());
        }
        atomic_write_json(&self.capture_dir.join("completion.json"), &state, true)?;
        result
    }

    pub fn flush_all(&mut self) -> Result<()> {
        for writer in [
            &mut self.transport_writer, &mut self.statistics_writer, &mut self.attribution_writer,
            &mut self.damage_writer, &mut self.buff_writer, &mut self.encounter_writer,
            &mut self.attribute_writer, &mut self.settlement_writer, &mut self.tips_writer,
            &mut self.resource_writer, &mut self.outcome_writer, &mut self.monitor_writer,
            &mut self.hit_estimate_writer,
        ] {
            if let Err(error) = writer.flush() {
                self.write_failure.get_or_insert_with(|| error.to_string());
            }
        }
        let _ = self.diagnostics_writer.flush();
        if let Some(error) = &self.write_failure {
            anyhow::bail!("战斗记录写入失败：{error}");
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "ledger_tests.rs"]
mod ledger_tests;

#[cfg(test)]
mod persistence_tests {
    use super::*;

    #[test]
    fn roots_preserve_priority_legacy_layouts_and_damaged_preferences() {
        let temp = strip_extended_win_prefix(&fs::canonicalize(std::env::temp_dir()).unwrap());
        let tmp = temp.join(format!("yylogs-roots-{}-{}",
            std::process::id(), DateTime::<Utc>::from(std::time::SystemTime::now()).timestamp_micros()));
        let old = tmp.join("sessions");
        let new = tmp.join("archive");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir(&new).unwrap();
        let file = tmp.join("capture-location.json");
        assert_eq!(CaptureLocationConfig::primary(&tmp).unwrap(), old);
        for key in ["captureRoot", "directory", "path"] {
            let mut cfg = json!({});
            cfg[key] = json!(new);
            atomic_write_json(&file, &cfg, false).unwrap();
            assert_eq!(CaptureLocationConfig::primary(&tmp).unwrap(), new);
        }
        atomic_write_json(&file, &json!({"schemaVersion":1,"roots":[old,new,old]}), false).unwrap();
        CaptureLocationConfig::save(&tmp, &new).unwrap();
        assert_eq!(CaptureLocationConfig::load_roots(&tmp), [new.clone(), old.clone()]);
        for bad in [json!({"schemaVersion":2,"roots":[old]}), json!({"roots":[old,"relative"]}),
            json!({"roots":[]}), json!({"roots":[null]})] {
            atomic_write_json(&file, &bad, false).unwrap();
            assert!(CaptureLocationConfig::primary(&tmp).is_err());
        }
        fs::write(&file, b"{broken").unwrap();
        assert!(CaptureLocationConfig::save(&tmp, Path::new("relative")).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{broken");
        CaptureLocationConfig::save(&tmp, &new).unwrap();
        assert_eq!(CaptureLocationConfig::load_roots(&tmp), [new, old]);
        let backups: Vec<_> = fs::read_dir(&tmp).unwrap().flatten().filter(|entry|
            entry.file_name().to_string_lossy().starts_with("capture-location.json.invalid-")).collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(backups[0].path()).unwrap(), b"{broken");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn partial_writes_cannot_be_published_as_clean_or_stop_other_writers() {
        let temp = std::env::temp_dir().join(format!("yysls-ledger-failure-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let source = json!({"mode":"replay","sessionId":"test"});
        let mut ledger = SessionLedger::open(&temp, source.clone()).unwrap();
        fs::create_dir(ledger.capture_dir.join("latest.json")).unwrap();
        ledger.record_snapshot(&json!({"source":source, "sequence":1}), &json!({"status":"unavailable"}), &[]);
        assert!(ledger.write_failed());
        ledger.record(|s| s.damage_writer.write_value(&json!({"amount":42})));
        assert!(ledger.write_completion(&json!({"drainComplete": true,"failed": false})).is_err());
        let completion = read_json_value(&ledger.capture_dir.join("completion.json")).unwrap();
        assert_eq!(completion["drainComplete"], false);
        assert_eq!(completion["failed"], true);
        assert_eq!(read_json_value(&ledger.capture_dir.join("statistics.jsonl")).unwrap()["sequence"], 1);
        assert_eq!(read_json_value(&ledger.capture_dir.join("damage-events.jsonl")).unwrap()["amount"], 42);
        assert!(ledger.capture_dir.join("latest.json").is_dir());
        drop(ledger);
        fs::remove_dir_all(temp).unwrap();
    }
}

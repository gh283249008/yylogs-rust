use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use yysls_config::channels::UpdateChannelConfig;
use yysls_config::crypto::{sha256_hex, verify_ed25519_spki_pem};

use crate::http_win::WinHttpClient;
use crate::ledger::{atomic_write_json, now_iso, read_json_value};
use crate::upload_client::is_pid_alive;

pub const UPDATE_DOMAIN: &str = "yysls-rust-update-v1";
pub const ALLOWED_RUST_CHANNEL: &str = "rust-standard";
const MAX_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

const ALLOWED_TOP_LEVEL_BINARIES: &[&str] = &["燕云 Logs.exe", "yylogs上传器.exe"];
const ALLOWED_TOP_LEVEL_META: &[&str] = &["VERSION.txt", "build-manifest.json"];
const ALLOWED_RESOURCE_DIRS: &[&str] = &["config", "evidence", "sample"];
const ALLOWED_RESOURCE_ROOT_FILES: &[&str] = &["logo.ico"];
const FORBIDDEN_RESOURCE_SUFFIXES: &[&str] = &[
    ".exe", ".dll", ".sys", ".ps1", ".bat", ".cmd", ".vbs", ".js", ".cjs", ".mjs", ".py",
    ".sqlite", ".pcap", ".pcapng", ".yylogs", ".key", ".pem",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateEnvelope {
    pub schema_version: u32,
    pub domain: String,
    pub payload: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateFileSpec {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub gz_bytes: u64,
    pub gz_sha256: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequiredRuntimeFile {
    pub path: String,
    pub min_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateManifest {
    pub schema_version: u32,
    #[serde(default)]
    pub channel: Option<String>,
    pub version: String,
    pub published_at: String,
    pub title: String,
    pub notes: Vec<String>,
    pub files: Vec<UpdateFileSpec>,
    #[serde(default)]
    pub removed_paths: Vec<String>,
    #[serde(default)]
    pub required_runtime_files: Vec<RequiredRuntimeFile>,
    #[serde(default)]
    pub full_download_url: Option<String>,
    #[serde(default)]
    pub file_base_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedUpdate {
    pub version: String,
    pub changed_files: usize,
    pub removed_files: usize,
    pub binaries_updated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingReadyRecord {
    pub target_version: String,
    pub stage_dir: String,
    pub changed_files: usize,
    pub downloaded_bytes: u64,
    pub title: String,
    pub notes: Vec<String>,
    pub published_at: String,
    pub full_download_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub status: String,
    pub current_version: String,
    pub target_version: Option<String>,
    pub changed_files: usize,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub title: String,
    pub notes: Vec<String>,
    pub full_download_url: Option<String>,
    pub error: Option<String>,
}

pub fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let mut parts = v.trim().split('.');
    let a = parts.next()?.parse::<u64>().ok()?;
    let b = parts.next()?.parse::<u64>().ok()?;
    let c = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

pub fn compare_semver(a: &str, b: &str) -> Result<std::cmp::Ordering> {
    let pa = parse_semver(a).ok_or_else(|| anyhow!("无效版本号: {a}"))?;
    let pb = parse_semver(b).ok_or_else(|| anyhow!("无效版本号: {b}"))?;
    Ok(pa.cmp(&pb))
}

pub fn is_rust_binary_path(rel_path: &str) -> bool {
    ALLOWED_TOP_LEVEL_BINARIES.contains(&rel_path)
}

/// Strict Rust-edition incremental update path allowlist:
/// - Product root: ONLY `燕云 Logs.exe`, `yylogs上传器.exe`, `VERSION.txt`, `build-manifest.json`.
/// - `resources/`: ONLY `resources/logo.ico` and non-executable config/evidence/sample data files.
/// - Explicitly rejects Electron `resources/app`, `resources/tools`, `resources/modules`, scripts, DLLs, and secrets.
pub fn is_allowed_update_path(rel_path: &str) -> bool {
    if rel_path.is_empty()
        || rel_path.len() > 240
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
    {
        return false;
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    if parts.iter().any(|p| {
        let lower = p.to_ascii_lowercase();
        p.is_empty() || *p == "." || *p == ".." || p.contains(':')
            || p.ends_with([' ', '.']) || lower.contains(".private.")
            || lower == "commander" || lower.starts_with("commander.")
            || lower.ends_with("-callouts.json") || lower == "tide-forecast.json"
    }) {
        return false;
    }
    let base = parts[parts.len() - 1];
    if base.contains(".private.") {
        return false;
    }
    if parts.len() == 1 {
        return ALLOWED_TOP_LEVEL_BINARIES.contains(&base)
            || ALLOWED_TOP_LEVEL_META.contains(&base);
    }
    if parts[0] != "resources" {
        return false;
    }
    let lower_base = base.to_ascii_lowercase();
    if FORBIDDEN_RESOURCE_SUFFIXES
        .iter()
        .any(|s| lower_base.ends_with(s))
    {
        return false;
    }
    if parts.len() == 2 {
        return ALLOWED_RESOURCE_ROOT_FILES.contains(&lower_base.as_str());
    }
    // Allow ONLY the static 44-byte identity marker `resources/app/package.json` used by YyslsCommander 0.2.3
    if parts.len() == 3 && parts[1] == "app" && lower_base == "package.json" {
        return true;
    }
    if !ALLOWED_RESOURCE_DIRS.contains(&parts[1]) {
        return false;
    }
    if parts
        .iter()
        .any(|p| matches!(*p, "node_modules" | "runtime" | "__pycache__"))
    {
        return false;
    }
    true
}

/// Removes stale `<binary>.old-*` files left behind after a previous live Windows `.exe` self-swap.
pub fn cleanup_stale_old_binaries(product_dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(product_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_old_bin = ALLOWED_TOP_LEVEL_BINARIES
            .iter()
            .any(|b| name.starts_with(&format!("{b}.old-")));
        if is_old_bin && entry.path().is_file() && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub fn safe_resolve_inside(root_dir: &Path, rel_posix: &str) -> Result<PathBuf> {
    if !is_allowed_update_path(rel_posix) {
        bail!("不允许的更新路径: {rel_posix}");
    }
    let mut target = root_dir.to_path_buf();
    for seg in rel_posix.split('/') {
        target.push(seg);
    }
    Ok(target)
}

fn is_sha256_lower(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn verify_update_envelope(
    envelope: &UpdateEnvelope,
    public_key_pem: &str,
) -> Result<UpdateManifest> {
    if envelope.schema_version != 1 || envelope.domain != UPDATE_DOMAIN {
        bail!("更新清单信封格式不受支持");
    }
    if envelope.payload.is_empty() || envelope.payload.len() > MAX_PAYLOAD_BYTES {
        bail!("更新清单大小超出安全上限");
    }
    if envelope.signature.is_empty() {
        bail!("更新清单缺少数字签名");
    }
    let mut msg = Vec::with_capacity(UPDATE_DOMAIN.len() + 1 + envelope.payload.len());
    msg.extend_from_slice(UPDATE_DOMAIN.as_bytes());
    msg.push(b'\n');
    msg.extend_from_slice(envelope.payload.as_bytes());
    verify_ed25519_spki_pem(public_key_pem, &msg, &envelope.signature)
        .map_err(|_| anyhow!("更新清单数字签名校验失败"))?;

    let manifest: UpdateManifest =
        serde_json::from_str(&envelope.payload).map_err(|_| anyhow!("更新清单 JSON 无效"))?;
    if manifest.schema_version != 1 {
        bail!("更新清单版本不支持");
    }
    if let Some(ref ch) = manifest.channel {
        if ch != ALLOWED_RUST_CHANNEL {
            bail!("更新通道不匹配（期望 {ALLOWED_RUST_CHANNEL}，实际 {ch}）");
        }
    }
    if parse_semver(&manifest.version).is_none() {
        bail!("更新清单目标版本号无效");
    }
    if manifest.files.is_empty() || manifest.files.len() > 2000 {
        bail!("更新清单文件列表异常");
    }
    let mut seen = HashSet::new();
    for f in &manifest.files {
        if !is_allowed_update_path(&f.path) || !seen.insert(f.path.clone()) {
            bail!("更新清单包含非法或重复路径: {}", f.path);
        }
        if f.bytes > MAX_FILE_BYTES
            || !is_sha256_lower(&f.sha256)
            || f.gz_bytes == 0
            || f.gz_bytes > MAX_FILE_BYTES
            || !is_sha256_lower(&f.gz_sha256)
        {
            bail!("更新文件元数据无效: {}", f.path);
        }
    }
    if manifest.removed_paths.len() > 500 {
        bail!("清理路径列表无效");
    }
    for rp in &manifest.removed_paths {
        if !is_allowed_update_path(rp) || seen.contains(rp) {
            bail!("清理路径不合法: {rp}");
        }
    }
    Ok(manifest)
}

#[derive(Debug, Clone)]
pub struct InstallContext {
    pub product_dir: PathBuf,
    pub data_root: PathBuf,
    pub install_id: String,
    pub updates_root: PathBuf,
}

impl InstallContext {
    pub fn resolve(product_dir: PathBuf, data_root: PathBuf) -> Self {
        let key = fs::canonicalize(&product_dir)
            .unwrap_or_else(|_| product_dir.clone())
            .to_string_lossy()
            .to_ascii_lowercase();
        let install_id = sha256_hex(key.as_bytes())[..16].to_string();
        let updates_root = data_root.join("updates").join(&install_id);
        Self {
            product_dir,
            data_root,
            install_id,
            updates_root,
        }
    }
}

pub fn register_process_pid(updates_root: &Path, role: &str) {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ = atomic_write_json(
        &updates_root.join(format!("{role}.pid")),
        &json!({
            "role": role,
            "pid": std::process::id(),
            "exe": exe,
            "startedAt": now_iso(),
        }),
        true,
    );
}

pub fn unregister_process_pid(updates_root: &Path, role: &str) {
    let p = updates_root.join(format!("{role}.pid"));
    if let Ok(v) = read_json_value(&p) {
        if v.get("pid").and_then(Value::as_u64) == Some(std::process::id() as u64) {
            let _ = fs::remove_file(&p);
        }
    }
}

pub fn has_active_sibling_or_capture(
    ctx: &InstallContext,
    exclude_pid: u32,
) -> (bool, bool) {
    let mut sibling_alive = false;
    for role in ["collector", "uploader"] {
        if let Ok(v) = read_json_value(&ctx.updates_root.join(format!("{role}.pid"))) {
            if let Some(pid) = v.get("pid").and_then(Value::as_u64) {
                let pid = pid as u32;
                if pid != exclude_pid && is_pid_alive(pid) {
                    sibling_alive = true;
                }
            }
        }
    }
    let mut capture_active = false;
    if let Ok(svc) = read_json_value(&ctx.data_root.join("service.json")) {
        if let Some(pid) = svc.get("pid").and_then(Value::as_u64) {
            let pid = pid as u32;
            if pid != exclude_pid && is_pid_alive(pid) {
                sibling_alive = true;
                capture_active = svc
                    .get("captureActive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
        }
    }
    (sibling_alive, capture_active)
}

pub fn compute_local_diff<'a>(
    product_dir: &Path,
    manifest: &'a UpdateManifest,
) -> Result<(Vec<&'a UpdateFileSpec>, Vec<&'a str>)> {
    let mut changed = Vec::new();
    for f in &manifest.files {
        let local = safe_resolve_inside(product_dir, &f.path)?;
        let matches = fs::read(&local)
            .map(|b| b.len() as u64 == f.bytes && sha256_hex(&b) == f.sha256)
            .unwrap_or(false);
        if !matches {
            changed.push(f);
        }
    }
    let mut removals = Vec::new();
    for rp in &manifest.removed_paths {
        if let Ok(local) = safe_resolve_inside(product_dir, rp) {
            if local.exists() {
                removals.push(rp.as_str());
            }
        }
    }
    Ok((changed, removals))
}

/// Download & verify an incremental update into `updatesRoot/stage-<version>`.
pub fn check_and_stage_update(
    ctx: &InstallContext,
    current_version: &str,
    channel: &UpdateChannelConfig,
) -> Result<UpdateState> {
    if let Some(ref dom) = channel.domain {
        if dom != UPDATE_DOMAIN {
            bail!("更新配置域不匹配（仅允许 Rust 专用通道 {UPDATE_DOMAIN}）");
        }
    }
    if let Some(ref ch) = channel.channel {
        if ch != ALLOWED_RUST_CHANNEL {
            bail!("更新配置通道不匹配（仅允许 {ALLOWED_RUST_CHANNEL}）");
        }
    }
    let http = WinHttpClient::new("YyslsLogs-Rust-Updater/0.6.0", 30_000);
    let resp = http.request("GET", &channel.manifest_url, &[], None, MAX_PAYLOAD_BYTES, None)?;
    if resp.status < 200 || resp.status >= 300 {
        bail!("更新请求返回 HTTP {}", resp.status);
    }
    let envelope: UpdateEnvelope = serde_json::from_slice(&resp.body)?;
    let manifest = verify_update_envelope(&envelope, &channel.public_key)?;
    if compare_semver(&manifest.version, current_version)? != std::cmp::Ordering::Greater {
        return Ok(UpdateState {
            status: "up-to-date".to_string(),
            current_version: current_version.to_string(),
            target_version: None,
            changed_files: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
            title: String::new(),
            notes: Vec::new(),
            full_download_url: manifest.full_download_url,
            error: None,
        });
    }

    let (changed, _) = compute_local_diff(&ctx.product_dir, &manifest)?;
    let total_bytes: u64 = changed.iter().map(|f| f.gz_bytes).sum();
    let stage_dir = ctx.updates_root.join(format!("stage-{}", manifest.version));
    fs::create_dir_all(stage_dir.join("files"))?;
    atomic_write_json(&stage_dir.join("envelope.json"), &envelope, false)?;

    let mut downloaded = 0u64;
    let base_url = manifest
        .file_base_url
        .as_deref()
        .unwrap_or(&channel.blobs_base_url);

    for f in &changed {
        let url = f
            .url
            .clone()
            .unwrap_or_else(|| format!("{}/{}.gz", base_url.trim_end_matches('/'), f.gz_sha256));
        let r = http.request("GET", &url, &[], None, MAX_FILE_BYTES as usize, None)?;
        if r.status < 200 || r.status >= 300 {
            bail!("下载增量文件失败 HTTP {}: {}", r.status, f.path);
        }
        if r.body.len() as u64 != f.gz_bytes || sha256_hex(&r.body) != f.gz_sha256 {
            bail!("增量压缩块校验不匹配: {}", f.path);
        }
        let dec = GzDecoder::new(&r.body[..]);
        let mut raw = Vec::new();
        dec.take(MAX_FILE_BYTES + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 != f.bytes || sha256_hex(&raw) != f.sha256 {
            bail!("增量文件解压校验不匹配: {}", f.path);
        }
        let dest = safe_resolve_inside(&stage_dir.join("files"), &f.path)?;
        if let Some(p) = dest.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&dest, &raw)?;
        downloaded += f.gz_bytes;
    }

    let changed_count = changed.len();
    drop(changed);

    let pending = PendingReadyRecord {
        target_version: manifest.version.clone(),
        stage_dir: stage_dir.to_string_lossy().into_owned(),
        changed_files: changed_count,
        downloaded_bytes: downloaded,
        title: manifest.title.clone(),
        notes: manifest.notes.clone(),
        published_at: manifest.published_at.clone(),
        full_download_url: manifest.full_download_url.clone(),
    };
    atomic_write_json(&ctx.updates_root.join("pending-ready.json"), &pending, true)?;

    Ok(UpdateState {
        status: "ready".to_string(),
        current_version: current_version.to_string(),
        target_version: Some(manifest.version),
        changed_files: changed_count,
        downloaded_bytes: downloaded,
        total_bytes,
        title: manifest.title,
        notes: manifest.notes,
        full_download_url: manifest.full_download_url,
        error: None,
    })
}

/// Apply a verified staged Rust update atomically with safe live-EXE rename-and-swap + full rollback.
pub fn apply_verified_stage(
    ctx: &InstallContext,
    current_version: &str,
    public_key_pem: &str,
) -> Result<Option<AppliedUpdate>> {
    let pending_path = ctx.updates_root.join("pending-ready.json");
    if !pending_path.is_file() {
        return Ok(None);
    }
    let pending: PendingReadyRecord = serde_json::from_value(read_json_value(&pending_path)?)?;
    if compare_semver(&pending.target_version, current_version)? != std::cmp::Ordering::Greater {
        let _ = fs::remove_file(&pending_path);
        return Ok(None);
    }
    let stage_dir = PathBuf::from(&pending.stage_dir);
    let envelope: UpdateEnvelope =
        serde_json::from_value(read_json_value(&stage_dir.join("envelope.json"))?)?;
    let manifest = verify_update_envelope(&envelope, public_key_pem)?;
    if manifest.version != pending.target_version {
        bail!("暂存版本与签名清单不一致");
    }

    let mut plan_write: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
    for f in &manifest.files {
        let dest = safe_resolve_inside(&ctx.product_dir, &f.path)?;
        let same = fs::read(&dest)
            .map(|b| b.len() as u64 == f.bytes && sha256_hex(&b) == f.sha256)
            .unwrap_or(false);
        if same {
            continue;
        }
        let staged = safe_resolve_inside(&stage_dir.join("files"), &f.path)?;
        let data = fs::read(&staged)?;
        if data.len() as u64 != f.bytes || sha256_hex(&data) != f.sha256 {
            bail!("暂存增量文件校验不匹配: {}", f.path);
        }
        plan_write.push((f.path.clone(), dest, data));
    }
    let mut plan_remove: Vec<(String, PathBuf)> = Vec::new();
    for rp in &manifest.removed_paths {
        if is_rust_binary_path(rp) {
            bail!("拒绝通过清理列表移除核心程序文件: {rp}");
        }
        let dest = safe_resolve_inside(&ctx.product_dir, rp)?;
        if dest.exists() {
            plan_remove.push((rp.clone(), dest));
        }
    }

    let binaries_updated = plan_write.iter().any(|(rel, _, _)| is_rust_binary_path(rel));
    let pid = std::process::id();

    // Create rollback backup
    let backup_dir = ctx
        .updates_root
        .join(format!("backup-{current_version}-{pid}"));
    fs::create_dir_all(&backup_dir)?;
    let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for (rel, dest, _) in &plan_write {
        if dest.exists() {
            let b = backup_dir.join("files").join(rel.replace('/', "\\"));
            if let Some(p) = b.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(dest, &b)?;
            backups.push((dest.clone(), Some(b)));
        } else {
            backups.push((dest.clone(), None));
        }
    }
    for (rel, dest) in &plan_remove {
        let b = backup_dir.join("files").join(rel.replace('/', "\\"));
        if let Some(p) = b.parent() {
            fs::create_dir_all(p)?;
        }
        fs::copy(dest, &b)?;
        backups.push((dest.clone(), Some(b)));
    }

    let mut displaced_binaries: Vec<(PathBuf, PathBuf)> = Vec::new();
    let apply_res: Result<()> = (|| {
        for (rel, dest, data) in &plan_write {
            if let Some(p) = dest.parent() {
                fs::create_dir_all(p)?;
            }
            let tmp_name = format!(
                "{}.upd-{pid}.tmp",
                dest.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".into())
            );
            let tmp = dest.with_file_name(tmp_name);
            fs::write(&tmp, data)?;

            if is_rust_binary_path(rel) {
                // On Windows, a running .exe cannot be overwritten or deleted,
                // but CAN be atomically renamed aside (`<name>.old-<pid>`) before swapping in the new binary.
                if dest.exists() {
                    let old_name = format!(
                        "{}.old-{pid}",
                        dest.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "bin.exe".into())
                    );
                    let old_path = dest.with_file_name(old_name);
                    let _ = fs::remove_file(&old_path);
                    fs::rename(dest, &old_path)?;
                    displaced_binaries.push((dest.clone(), old_path));
                }
                if let Err(e) = fs::rename(&tmp, dest) {
                    let _ = fs::remove_file(&tmp);
                    return Err(e.into());
                }
            } else if fs::rename(&tmp, dest).is_err() {
                let _ = fs::remove_file(dest);
                if let Err(e) = fs::rename(&tmp, dest) {
                    let _ = fs::remove_file(&tmp);
                    return Err(e.into());
                }
            }
        }
        for (_, dest) in &plan_remove {
            let _ = fs::remove_file(dest);
        }
        Ok(())
    })();

    if let Err(err) = apply_res {
        for (dest, old_path) in displaced_binaries.into_iter().rev() {
            if dest.exists() {
                let failed = dest.with_file_name(format!(
                    "{}.failed-{pid}",
                    dest.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "bin".into())
                ));
                let _ = fs::rename(&dest, &failed);
                let _ = fs::remove_file(&failed);
            }
            if old_path.exists() {
                let _ = fs::rename(&old_path, &dest);
            }
        }
        for (dest, backup_opt) in backups.into_iter().rev() {
            if dest
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                && dest.exists()
            {
                continue;
            }
            if let Some(b) = backup_opt {
                let _ = fs::copy(&b, &dest);
            } else {
                let _ = fs::remove_file(&dest);
            }
        }
        return Err(err);
    }

    let _ = fs::remove_file(&pending_path);
    let _ = fs::remove_dir_all(&stage_dir);
    let _ = atomic_write_json(
        &ctx.updates_root.join("last-applied.json"),
        &json!({
            "domain": UPDATE_DOMAIN,
            "channel": ALLOWED_RUST_CHANNEL,
            "fromVersion": current_version,
            "version": manifest.version,
            "changedFiles": plan_write.len(),
            "removedFiles": plan_remove.len(),
            "binariesUpdated": binaries_updated,
            "appliedAt": now_iso(),
        }),
        true,
    );
    Ok(Some(AppliedUpdate {
        version: manifest.version,
        changed_files: plan_write.len(),
        removed_files: plan_remove.len(),
        binaries_updated,
    }))
}

pub fn sha256_of_bytes(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

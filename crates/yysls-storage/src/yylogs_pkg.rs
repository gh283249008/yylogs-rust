use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{anyhow, bail, Context, Result};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PACKAGE_MAGIC: &[u8; 8] = b"YYLOGS1\n";
pub const PARSED_MODE: &str = "parsed-v1";
pub const PARSED_META_FILE: &str = "parsed/report-meta.json";

pub const SIDECARS: &[&str] = &[
    "fight-outcome-events.jsonl",
    "identities.json",
    "attribution-revisions.json",
    "damage-events.jsonl",
    "buff-events.jsonl",
    "settlement-details.jsonl",
    "encounter-events.jsonl",
    "attribute-events.jsonl",
    "auxiliary-number-tips.jsonl",
    "resource-states.jsonl",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadFormatLimits {
    pub schema_version: u32,
    pub expanded_file_bytes: u64,
    pub json_bytes: u64,
    pub jsonl_line_bytes: u64,
    pub expanded_package_bytes: u64,
    pub manifest_bytes: u64,
    pub file_count: usize,
}

impl Default for UploadFormatLimits {
    fn default() -> Self {
        Self {
            schema_version: 1,
            expanded_file_bytes: 8_589_934_592,
            json_bytes: 67_108_864,
            jsonl_line_bytes: 4_194_304,
            expanded_package_bytes: 17_179_869_184,
            manifest_bytes: 2_097_152,
            file_count: 20_000,
        }
    }
}

impl UploadFormatLimits {
    // The compatible server has a separate ceiling for large parsed fight
    // frames. Ordinary JSONL, including the index, uses the configured limit.
    pub(crate) fn line_limit(&self, rel: &str) -> u64 {
        if is_parsed_fight_file(rel) {
            self.json_bytes.min(self.jsonl_line_bytes.max(32 * 1024 * 1024))
        } else {
            self.jsonl_line_bytes
        }
    }

    pub fn load_or_default(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
}

pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

fn check_capture_destination(capture: &Path, destination: &Path) -> Result<()> {
    let root = fs::canonicalize(capture)?;
    let absolute = std::path::absolute(destination)?;
    // Resolve before creating any directory. Windows canonical paths have a
    // different prefix from a path received from the folder picker.
    for parent in absolute.ancestors().skip(1) {
        if parent.try_exists()? {
            let parent = fs::canonicalize(parent)?;
            anyhow::ensure!(!parent.starts_with(&root), "上传包不能写入原始采集目录");
            return Ok(());
        }
    }
    bail!("无法确认输出目录")
}

fn regular_capture_file(root: &Path, file: &Path) -> bool {
    for path in file.ancestors() {
        let Ok(meta) = fs::symlink_metadata(path) else { return false };
        if is_link(&meta) || (path == file && !meta.is_file()) {
            return false;
        }
        if path == root {
            return true;
        }
    }
    false
}

impl From<&yysls_config::UploadFormatLimits> for UploadFormatLimits {
    fn from(cfg: &yysls_config::UploadFormatLimits) -> Self {
        Self {
            schema_version: cfg.schema_version,
            expanded_file_bytes: cfg.expanded_file_bytes,
            json_bytes: cfg.json_bytes,
            jsonl_line_bytes: cfg.jsonl_line_bytes,
            expanded_package_bytes: cfg.expanded_package_bytes,
            manifest_bytes: cfg.manifest_bytes,
            file_count: cfg.file_count,
        }
    }
}

pub fn is_valid_battle_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_parsed_fight_file(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("parsed/fights/") else {
        return false;
    };
    let Some(num) = rest.strip_suffix(".jsonl") else {
        return false;
    };
    !num.is_empty()
        && num.len() <= 4
        && !num.starts_with('0')
        && num.bytes().all(|b| b.is_ascii_digit())
}

pub fn is_parsed_analysis_file(name: &str) -> bool {
    if name == "battles/index.jsonl"
        || name == "identities.json"
        || name == "fight-outcome-events.jsonl"
        || name == PARSED_META_FILE
        || is_parsed_fight_file(name)
    {
        return true;
    }
    if let Some(rest) = name.strip_prefix("battles/") {
        if let Some(key) = rest.strip_suffix("/battle.json") {
            return is_valid_battle_key(key);
        }
    }
    false
}

pub fn is_analysis_file(name: &str) -> bool {
    if SIDECARS.contains(&name) || name == "battles/index.jsonl" {
        return true;
    }
    if let Some(rest) = name.strip_prefix("battles/") {
        if let Some((key, leaf)) = rest.split_once('/') {
            return is_valid_battle_key(key)
                && matches!(leaf, "battle.json" | "statistics.jsonl" | "snapshots.jsonl");
        }
    }
    false
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageMember {
    pub path: String,
    pub size: u64,
    pub raw_size: u64,
    pub encoding: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageManifest {
    pub format: String,
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parser_version: Option<u32>,
    pub files: Vec<PackageMember>,
}

#[derive(Debug, Clone)]
pub struct IndexedMember {
    pub member: PackageMember,
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub struct PackageInfo {
    pub file: PathBuf,
    pub file_size: u64,
    pub modified: Option<SystemTime>,
    pub manifest: PackageManifest,
    pub mode: Option<String>,
    pub payload_offset: u64,
    pub payload_bytes: u64,
    pub fingerprint: String,
    pub by_path: HashMap<String, IndexedMember>,
    limits: UploadFormatLimits,
}

// Server chunks are ranges of the gzip bytes. Two valid encodings with the
// same uncompressed SHA-256 and length can share a manifest. Hash the encoded
// stream during the existing verification pass, before the decoder buffers it.
struct MemberInput {
    data: io::Take<File>,
    encoded: Option<Sha256>,
}

impl Read for MemberInput {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.data.read(buffer)?;
        if let Some(hash) = &mut self.encoded {
            hash.update(&buffer[..n]);
        }
        Ok(n)
    }
}

/// Verify decompressed bytes against the declared length and digest as they are
/// streamed. A truncated, corrupt or substituted member cannot become a valid row.
struct CheckedMember {
    input: MultiGzDecoder<MemberInput>,
    line_limit: Option<u64>,
    line_bytes: u64,
    member: PackageMember,
    bytes: u64,
    hash: Sha256,
    finished: bool,
}

impl CheckedMember {
    fn open(info: &PackageInfo, entry: &IndexedMember) -> Result<Self> {
        Self::open_encoded(info, entry, None)
    }

    fn open_encoded(info: &PackageInfo, entry: &IndexedMember, encoded: Option<Sha256>) -> Result<Self> {
        let mut file = File::open(&info.file)?;
        file.seek(SeekFrom::Start(entry.offset))?;
        Ok(Self {
            input: MultiGzDecoder::new(MemberInput { data: file.take(entry.member.size), encoded }),
            line_bytes: 0,
            line_limit: entry.member.path.ends_with(".jsonl").then(|| info.limits.line_limit(&entry.member.path)),
            member: entry.member.clone(), bytes: 0, hash: Sha256::new(), finished: false,
        })
    }
}

impl Read for CheckedMember {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.finished || buffer.is_empty() { return Ok(0); }
        let n = self.input.read(buffer)?;
        if n != 0 {
            self.bytes += n as u64;
            if self.bytes > self.member.raw_size {
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    format!("解压后长度超过记录值：{}", self.member.path)));
            }
            if let Some(limit) = self.line_limit {
                for fragment in buffer[..n].split_inclusive(|c| *c == b'\n') {
                    let newline = fragment.last() == Some(&b'\n');
                    self.line_bytes += fragment.len() as u64 - u64::from(newline);
                    if self.line_bytes > limit {
                        return Err(io::Error::new(io::ErrorKind::InvalidData,
                            format!("日志单行过大：{}", self.member.path)));
                    }
                    if newline { self.line_bytes = 0; }
                }
            }
            self.hash.update(&buffer[..n]);
        } else {
            if self.bytes != self.member.raw_size || hex::encode(self.hash.clone().finalize()) != self.member.sha256 {
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    format!("文件长度或校验值不符：{}", self.member.path)));
            }
            self.finished = true;
        }
        Ok(n)
    }
}

impl PackageInfo {
    pub fn verify_members(&self, cancelled: impl Fn() -> bool) -> Result<()> {
        self.check_members(cancelled, None).map(|_| ())
    }

    pub fn verified_payload_sha256(&self, cancelled: impl Fn() -> bool) -> Result<String> {
        let hash = self.check_members(cancelled, Some(Sha256::new()))?
            .context("缺少上传数据校验值")?;
        Ok(hex::encode(hash.finalize()))
    }

    fn check_members(
        &self,
        cancelled: impl Fn() -> bool,
        mut encoded: Option<Sha256>,
    ) -> Result<Option<Sha256>> {
        let mut buffer = vec![0; 128 * 1024];
        for member in &self.manifest.files {
            let mut input = CheckedMember::open_encoded(self, &self.by_path[&member.path], encoded)?;
            loop {
                if cancelled() { bail!("已停止上传"); }
                if input.read(&mut buffer)? == 0 { break; }
            }
            let consumed = input.input.into_inner();
            if consumed.data.limit() != 0 { bail!("压缩内容未完整校验"); }
            encoded = consumed.encoded;
        }
        Ok(encoded)
    }
}

pub fn assert_member_sizes(member: &PackageMember, limits: &UploadFormatLimits) -> Result<()> {
    if member.encoding == "gzip" && member.size == 0 {
        bail!("{}：压缩文件大小无效。", member.path);
    }
    let raw = if member.encoding == "gzip" {
        member.raw_size
    } else {
        member.size
    };
    let max = if member.path.ends_with(".json") {
        limits.json_bytes
    } else {
        limits.expanded_file_bytes
    };
    if raw > max {
        bail!(
            "{}：解压后 {} 字节，超过{}上限 {} 字节。",
            member.path,
            raw,
            if member.path.ends_with(".json") {
                " JSON 元数据"
            } else {
                "单个日志"
            },
            max
        );
    }
    Ok(())
}

fn is_sha256_lower(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn inspect_package(file: &Path, limits: &UploadFormatLimits) -> Result<PackageInfo> {
    let mut f = File::open(file).with_context(|| format!("open {}", file.display()))?;
    let meta = f.metadata()?;
    let file_size = meta.len();
    let modified = meta.modified().ok();
    if file_size < 12 {
        bail!("不是有效的 yylogs 压缩包");
    }
    let mut prefix = [0u8; 12];
    f.read_exact(&mut prefix)?;
    if &prefix[0..8] != PACKAGE_MAGIC {
        bail!("不是有效的 yylogs 压缩包");
    }
    let length = u32::from_le_bytes([prefix[8], prefix[9], prefix[10], prefix[11]]) as u64;
    if length == 0 || length > limits.manifest_bytes || 12 + length > file_size {
        bail!("压缩包清单无效");
    }
    let mut header = vec![0u8; length as usize];
    f.read_exact(&mut header)?;
    let manifest: PackageManifest =
        serde_json::from_slice(&header).map_err(|_| anyhow!("压缩包清单 JSON 无效"))?;
    let is_parsed = manifest.mode.as_deref() == Some(PARSED_MODE);
    if manifest.format != "yysls-upload"
        || manifest.version != 1
        || (manifest.mode.is_some() && !is_parsed)
        || manifest.files.is_empty()
        || manifest.files.len() > limits.file_count
    {
        bail!("压缩包版本无效");
    }

    let payload_offset = 12 + length;
    let mut cursor = payload_offset;
    let mut expanded = 0u64;
    let mut seen_lower = HashSet::new();
    let mut by_path = HashMap::new();
    for m in &manifest.files {
        let ok_path = if is_parsed {
            is_parsed_analysis_file(&m.path)
        } else {
            is_analysis_file(&m.path)
        };
        let lower = m.path.to_ascii_lowercase();
        if !ok_path
            || seen_lower.contains(&lower)
            || m.encoding != "gzip"
            || !is_sha256_lower(&m.sha256)
        {
            bail!("压缩包文件清单无效: {}", m.path);
        }
        assert_member_sizes(m, limits)?;
        expanded = expanded.checked_add(m.raw_size)
            .filter(|n| *n <= limits.expanded_package_bytes)
            .ok_or_else(|| anyhow!("解压后总大小超过上限"))?;
        seen_lower.insert(lower);
        by_path.insert(
            m.path.clone(),
            IndexedMember {
                member: m.clone(),
                offset: cursor,
            },
        );
        cursor = cursor
            .checked_add(m.size)
            .ok_or_else(|| anyhow!("压缩包长度溢出"))?;
    }
    if !seen_lower.contains("battles/index.jsonl")
        || (is_parsed && !seen_lower.contains(PARSED_META_FILE))
        || cursor != file_size
    {
        bail!("压缩包不完整");
    }

    let mut hasher = Sha256::new();
    hasher.update(&header);
    let fingerprint = hex::encode(hasher.finalize());

    Ok(PackageInfo {
        file: file.to_path_buf(),
        file_size,
        modified,
        mode: if is_parsed {
            Some(PARSED_MODE.to_string())
        } else {
            None
        },
        manifest,
        payload_offset,
        payload_bytes: cursor - payload_offset,
        fingerprint,
        by_path,
        limits: limits.clone(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageWarning {
    pub file: String,
    pub discarded_incomplete_tail_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct ProgressEvent {
    pub done: usize,
    pub total: usize,
    pub file: String,
}

#[derive(Debug, Clone)]
pub struct PackageBuildResult {
    pub path: PathBuf,
    pub mode: Option<String>,
    pub files: usize,
    pub raw_bytes: u64,
    pub bytes: u64,
    pub manifest: PackageManifest,
    pub warnings: Vec<PackageWarning>,
}

/// Unified reader over either a `.yylogs` package or a `capture/` directory.
pub enum SourceReader {
    Package {
        info: PackageInfo,
        limits: UploadFormatLimits,
    },
    Capture {
        capture_dir: PathBuf,
        recover_tail: bool,
        limits: UploadFormatLimits,
        tracked: HashMap<PathBuf, (u64, Option<SystemTime>)>,
        warnings: Vec<PackageWarning>,
    },
}

impl SourceReader {
    pub fn open(
        source: &Path,
        recover_tail: bool,
        limits: UploadFormatLimits,
    ) -> Result<Self> {
        let is_pkg = source
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("yylogs"))
            .unwrap_or(false)
            && source.is_file();
        if is_pkg {
            let info = inspect_package(source, &limits)?;
            Ok(Self::Package { info, limits })
        } else {
            let meta = fs::symlink_metadata(source)?;
            anyhow::ensure!(meta.is_dir() && !is_link(&meta), "不是有效的原始采集目录");
            Ok(Self::Capture {
                capture_dir: source.to_path_buf(),
                recover_tail,
                limits,
                tracked: HashMap::new(),
                warnings: Vec::new(),
            })
        }
    }

    pub fn mode(&self) -> &str {
        match self {
            Self::Package { info, .. } => info.mode.as_deref().unwrap_or("raw-v1"),
            Self::Capture { .. } => "raw-v1",
        }
    }

    pub(crate) fn check_destination(&self, path: &Path) -> Result<()> {
        if let Self::Capture { capture_dir, .. } = self {
            check_capture_destination(capture_dir, path)?;
        }
        Ok(())
    }

    pub fn is_parsed(&self) -> bool {
        self.mode() == PARSED_MODE
    }

    pub fn warnings(&self) -> &[PackageWarning] {
        match self {
            Self::Package { .. } => &[],
            Self::Capture { warnings, .. } => warnings,
        }
    }

    fn resolve_capture_file(capture_dir: &Path, rel: &str) -> Option<(PathBuf, bool)> {
        if !is_analysis_file(rel) { return None; }
        let plain = capture_dir.join(rel);
        if regular_capture_file(capture_dir, &plain) {
            return Some((plain, false));
        }
        let gz = capture_dir.join(format!("{rel}.gz"));
        if regular_capture_file(capture_dir, &gz) {
            return Some((gz, true));
        }
        None
    }

    pub fn has(&self, rel: &str) -> bool {
        match self {
            Self::Package { info, .. } => info.by_path.contains_key(rel),
            Self::Capture { capture_dir, .. } => {
                Self::resolve_capture_file(capture_dir, rel).is_some()
            }
        }
    }

    pub fn list_paths(&self) -> Vec<String> {
        match self {
            Self::Package { info, .. } => {
                let mut v: Vec<String> = info.by_path.keys().cloned().collect();
                v.sort();
                v
            }
            Self::Capture { capture_dir, .. } => {
                let mut set = HashSet::new();
                fn walk(root: &Path, dir: &Path, set: &mut HashSet<String>) {
                    let Ok(rd) = fs::read_dir(dir) else {
                        return;
                    };
                    for entry in rd.flatten() {
                        let Ok(ft) = fs::symlink_metadata(entry.path()) else {
                            continue;
                        };
                        if is_link(&ft) {
                            continue;
                        }
                        let p = entry.path();
                        if ft.is_dir() {
                            walk(root, &p, set);
                        } else if let Ok(rel) = p.strip_prefix(root) {
                            let s = rel.to_string_lossy().replace('\\', "/");
                            let stripped = s.strip_suffix(".gz").unwrap_or(&s);
                            set.insert(stripped.to_string());
                        }
                    }
                }
                walk(capture_dir, capture_dir, &mut set);
                let mut v: Vec<String> = set.into_iter().collect();
                v.sort();
                v
            }
        }
    }

    pub fn read_json(&mut self, rel: &str) -> Result<Option<Value>> {
        let Some(bytes) = self.read_json_bytes(rel)? else { return Ok(None) };
        Ok(Some(serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))?))
    }

    pub(crate) fn read_json_bytes(&mut self, rel: &str) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Package { info, limits } => {
                let Some(entry) = info.by_path.get(rel) else {
                    return Ok(None);
                };
                let dec = CheckedMember::open(info, entry)?;
                let max_bytes = limits.json_bytes as usize;
                let mut buf = Vec::new();
                dec.take(max_bytes as u64 + 1).read_to_end(&mut buf)?;
                if buf.len() > max_bytes {
                    bail!("JSON文件过大：{}", rel);
                }
                Ok(Some(buf))
            }
            Self::Capture {
                capture_dir,
                limits,
                tracked,
                ..
            } => {
                let Some((full, is_gz)) = Self::resolve_capture_file(capture_dir, rel) else {
                    return Ok(None);
                };
                let meta = fs::metadata(&full)?;
                tracked
                    .entry(full.clone())
                    .or_insert((meta.len(), meta.modified().ok()));
                let mut buf = Vec::new();
                if is_gz {
                    let f = File::open(&full)?;
                    let dec = MultiGzDecoder::new(f);
                    dec.take(limits.json_bytes + 1).read_to_end(&mut buf)?;
                } else {
                    if meta.len() > limits.json_bytes {
                        bail!("JSON文件过大：{}", rel);
                    }
                    buf = fs::read(&full)?;
                }
                if buf.len() as u64 > limits.json_bytes {
                    bail!("JSON文件过大：{}", rel);
                }
                Ok(Some(buf))
            }
        }
    }

    pub fn open_line_reader(&mut self, rel: &str) -> Result<Option<Box<dyn BufRead>>> {
        match self {
            Self::Package { info, .. } => {
                let Some(entry) = info.by_path.get(rel) else {
                    return Ok(None);
                };
                let dec = CheckedMember::open(info, entry)?;
                Ok(Some(Box::new(BufReader::with_capacity(128 * 1024, dec))))
            }
            Self::Capture {
                capture_dir,
                tracked,
                ..
            } => {
                let Some((full, is_gz)) = Self::resolve_capture_file(capture_dir, rel) else {
                    return Ok(None);
                };
                let meta = fs::metadata(&full)?;
                tracked
                    .entry(full.clone())
                    .or_insert((meta.len(), meta.modified().ok()));
                let f = File::open(&full)?;
                if is_gz {
                    Ok(Some(Box::new(BufReader::with_capacity(
                        128 * 1024,
                        MultiGzDecoder::new(f),
                    ))))
                } else {
                    Ok(Some(Box::new(BufReader::with_capacity(128 * 1024, f))))
                }
            }
        }
    }

    pub fn each_jsonl<F>(
        &mut self,
        rel: &str,
        raw_includes: Option<&str>,
        visit: F,
    ) -> Result<()>
    where
        F: FnMut(Value) -> Result<bool>,
    {
        self.each_jsonl_as(rel, raw_includes, visit)
    }

    pub(crate) fn each_jsonl_as<T, F>(
        &mut self,
        rel: &str,
        raw_includes: Option<&str>,
        mut visit: F,
    ) -> Result<()>
    where
        T: serde::de::DeserializeOwned,
        F: FnMut(T) -> Result<bool>,
    {
        let (max_line, recover_tail) = match self {
            Self::Package { limits, .. } => {
                let m = limits.line_limit(rel);
                (m as usize, false)
            }
            Self::Capture {
                limits,
                recover_tail,
                capture_dir,
                ..
            } => {
                let is_gz = Self::resolve_capture_file(capture_dir, rel)
                    .map(|(_, g)| g)
                    .unwrap_or(false);
                (limits.jsonl_line_bytes as usize, *recover_tail && !is_gz)
            }
        };

        let Some(mut reader) = self.open_line_reader(rel)? else {
            return Ok(());
        };
        let mut line_buf = Vec::new();
        let mut pending_warning: Option<PackageWarning> = None;

        loop {
            line_buf.clear();
            let n = (&mut reader).take(max_line as u64 + 3).read_until(b'\n', &mut line_buf)?;
            if n == max_line + 3 {
                bail!("日志单行过大：{}", rel);
            }
            if n == 0 {
                break;
            }
            let has_newline = line_buf.ends_with(b"\n");
            let is_tail = !has_newline;
            if line_buf.ends_with(b"\n") {
                line_buf.pop();
            }
            if line_buf.len() > max_line {
                if is_tail && recover_tail {
                    pending_warning = Some(PackageWarning {
                        file: rel.to_string(),
                        discarded_incomplete_tail_bytes: line_buf.len(),
                    });
                    break;
                }
                bail!("日志单行过大：{}", rel);
            }
            let trimmed = trim_ascii_ws(&line_buf);
            if trimmed.is_empty() {
                continue;
            }
            if let Some(needle) = raw_includes {
                if !contains_bytes(trimmed, needle.as_bytes())
                    && !contains_bytes(trimmed, b"\\u")
                {
                    continue;
                }
            }
            match serde_json::from_slice::<T>(trimmed) {
                Ok(v) => {
                    if !visit(v)? {
                        break;
                    }
                }
                Err(err) => {
                    if is_tail && recover_tail {
                        pending_warning = Some(PackageWarning {
                            file: rel.to_string(),
                            discarded_incomplete_tail_bytes: line_buf.len(),
                        });
                        break;
                    }
                    bail!("记录中段损坏：{} {}", rel, err);
                }
            }
        }
        if let (Some(w), Self::Capture { warnings, .. }) = (pending_warning, self) {
            warnings.push(w);
        }
        Ok(())
    }

    pub fn assert_unchanged(&self) -> Result<()> {
        match self {
            Self::Package { info, .. } => {
                let meta = fs::metadata(&info.file)?;
                if meta.len() != info.file_size || meta.modified().ok() != info.modified {
                    bail!("压缩包发生变化，请重新选择");
                }
            }
            Self::Capture { tracked, .. } => {
                for (path, (size, mtime)) in tracked {
                    let meta = fs::metadata(path)?;
                    if meta.len() != *size || meta.modified().ok() != *mtime {
                        bail!("记录仍在变化，请停止采集后重试。");
                    }
                }
            }
        }
        Ok(())
    }
}

fn trim_ascii_ws(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if first <= 32 {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if last <= 32 {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Streaming writer that computes raw SHA-256 + rawSize while gzip-compressing into a member buffer/file.
pub struct GzipMemberWriter {
    encoder: GzEncoder<File>,
    hasher: Sha256,
    raw_size: u64,
    rel_path: String,
    temp_path: PathBuf,
}

impl GzipMemberWriter {
    pub fn create(work_dir: &Path, rel_path: &str) -> Result<Self> {
        let temp_path = work_dir.join("member.gz");
        let _ = fs::remove_file(&temp_path);
        let file = File::create(&temp_path)?;
        Ok(Self {
            encoder: GzEncoder::new(file, Compression::new(6)),
            hasher: Sha256::new(),
            raw_size: 0,
            rel_path: rel_path.to_string(),
            temp_path,
        })
    }

    pub fn write_chunk(&mut self, bytes: &[u8]) -> Result<()> {
        self.hasher.update(bytes);
        self.raw_size += bytes.len() as u64;
        self.encoder.write_all(bytes)?;
        Ok(())
    }

    pub fn finish_append_to(self, payload_file: &mut File) -> Result<PackageMember> {
        let mut f = self.encoder.finish()?;
        f.flush()?;
        drop(f);
        let size = fs::metadata(&self.temp_path)?.len();
        let mut src = File::open(&self.temp_path)?;
        io::copy(&mut src, payload_file)?;
        drop(src);
        let _ = fs::remove_file(&self.temp_path);
        Ok(PackageMember {
            path: self.rel_path,
            size,
            raw_size: self.raw_size,
            encoding: "gzip".to_string(),
            sha256: hex::encode(self.hasher.finalize()),
        })
    }
}

pub fn assemble_yylogs_file(
    work_dir: &Path,
    payload_path: &Path,
    manifest: &PackageManifest,
    limits: &UploadFormatLimits,
    destination: &Path,
) -> Result<u64> {
    anyhow::ensure!(manifest.files.len() <= limits.file_count, "分析文件数量超过上传包上限");
    let mut expanded = 0u64;
    for member in &manifest.files {
        assert_member_sizes(member, limits)?;
        expanded = expanded.checked_add(member.raw_size).filter(|n| *n <= limits.expanded_package_bytes)
            .ok_or_else(|| anyhow!("解压后总大小超过上限"))?;
    }
    let header = serde_json::to_vec(manifest)?;
    if header.len() as u64 > limits.manifest_bytes {
        bail!("Manifest too large");
    }
    let assembled = work_dir.join("package.assembled");
    {
        let mut out = File::create(&assembled)?;
        out.write_all(PACKAGE_MAGIC)?;
        out.write_all(&(header.len() as u32).to_le_bytes())?;
        out.write_all(&header)?;
        let mut payload = File::open(payload_path)?;
        io::copy(&mut payload, &mut out)?;
        out.flush()?;
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    if destination.exists() {
        bail!("Destination already exists");
    }
    if fs::hard_link(&assembled, destination).is_err() {
        // On a volume without hard links use a non-replacing move as well.
        // fs::rename would replace another concurrent export on Windows.
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::MoveFileW;
        let from: Vec<_> = assembled.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<_> = destination.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe { MoveFileW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()))?; }
    } else {
        let _ = fs::remove_file(&assembled);
    }
    Ok(fs::metadata(destination)?.len())
}

pub(crate) fn package_workspace(destination: &Path, operation: &str) -> Result<PathBuf> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = destination.parent() { fs::create_dir_all(parent)?; }
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_nanos();
    let work = destination.with_extension(format!("{operation}-{}-{stamp}-{}", std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    // Cleanup must only ever operate on a directory owned by this build.
    fs::create_dir(&work)?;
    Ok(work)
}

/// Exact port of `modules/storage/upload-package.cjs` (`createUploadPackage`).
pub fn create_upload_package<F>(
    capture_dir: &Path,
    destination: &Path,
    recover_tail: bool,
    limits: &UploadFormatLimits,
    mut on_progress: F,
) -> Result<PackageBuildResult>
where
    F: FnMut(ProgressEvent),
{
    let meta = fs::symlink_metadata(capture_dir)?;
    anyhow::ensure!(meta.is_dir() && !is_link(&meta), "不是有效的原始采集目录");
    let capture = fs::canonicalize(capture_dir)?;
    if destination.exists() {
        bail!("Destination already exists");
    }
    check_capture_destination(&capture, destination)?;

    let mut files: Vec<(String, PathBuf, u64, Option<SystemTime>)> = Vec::new();
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut Vec<(String, PathBuf, u64, Option<SystemTime>)>,
    ) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let ft = fs::symlink_metadata(entry.path())?;
            if is_link(&ft) {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                walk(root, &p, out)?;
            } else if let Ok(rel) = p.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if is_analysis_file(&rel_str) {
                    let meta = fs::metadata(&p)?;
                    out.push((rel_str, p, meta.len(), meta.modified().ok()));
                }
            }
        }
        Ok(())
    }
    walk(&capture, &capture, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    if files.len() > limits.file_count {
        bail!("分析文件数量超过上传包上限。");
    }
    let mut total_raw = 0u64;
    for (rel, _, size, _) in &files {
        let probe = PackageMember {
            path: rel.clone(),
            size: *size,
            raw_size: *size,
            encoding: "raw".to_string(),
            sha256: String::new(),
        };
        assert_member_sizes(&probe, limits)?;
        total_raw = total_raw.saturating_add(*size);
    }
    if total_raw > limits.expanded_package_bytes {
        bail!(
            "分析数据超过 {} 字节，请按更小的日期范围生成。",
            limits.expanded_package_bytes
        );
    }
    if !files.iter().any(|(rel, _, _, _)| rel == "battles/index.jsonl") {
        bail!("Missing battle index");
    }

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let work_dir = package_workspace(destination, "work")?;

    let res = (|| -> Result<PackageBuildResult> {
        let payload_path = work_dir.join("payload.bin");
        let mut payload_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&payload_path)?;

        let mut manifest = PackageManifest {
            format: "yysls-upload".to_string(),
            version: 1,
            mode: None,
            parser_version: None,
            files: Vec::with_capacity(files.len()),
        };
        let mut warnings = Vec::new();
        let total_files = files.len();

        for (idx, (rel, full_path, expected_size, expected_mtime)) in files.iter().enumerate() {
            let mut writer = GzipMemberWriter::create(&work_dir, rel)?;
            if recover_tail && rel.ends_with(".jsonl") {
                let mut rdr = BufReader::with_capacity(128 * 1024, File::open(full_path)?);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    let n = (&mut rdr).take(limits.jsonl_line_bytes + 3).read_until(b'\n', &mut line)?;
                    if n as u64 == limits.jsonl_line_bytes + 3 {
                        bail!("日志单行过大：{}", rel);
                    }
                    if n == 0 {
                        break;
                    }
                    let has_nl = line.ends_with(b"\n");
                    let trimmed = trim_ascii_ws(&line);
                    if line.len() as u64 - u64::from(has_nl) > limits.jsonl_line_bytes {
                        if !has_nl {
                            warnings.push(PackageWarning {
                                file: rel.clone(),
                                discarded_incomplete_tail_bytes: line.len(),
                            });
                            break;
                        }
                        bail!("日志单行过大：{}", rel);
                    }
                    if !trimmed.is_empty() {
                        if let Err(err) = serde_json::from_slice::<Value>(trimmed) {
                            if !has_nl {
                                warnings.push(PackageWarning {
                                    file: rel.clone(),
                                    discarded_incomplete_tail_bytes: line.len(),
                                });
                                break;
                            }
                            bail!("记录中段损坏，未生成压缩包：{} {}", rel, err);
                        }
                    }
                    writer.write_chunk(&line)?;
                }
            } else if recover_tail && rel.ends_with(".json") {
                if *expected_size > limits.json_bytes {
                    bail!("JSON文件过大：{}", rel);
                }
                let raw = fs::read(full_path)?;
                let text = std::str::from_utf8(&raw)
                    .map_err(|_| anyhow!("元数据不完整：{}", rel))?;
                let _: Value = serde_json::from_str(text.strip_prefix('\u{FEFF}').unwrap_or(text))
                    .map_err(|_| anyhow!("元数据不完整：{}", rel))?;
                writer.write_chunk(&raw)?;
            } else {
                let mut f = File::open(full_path)?;
                let mut buf = vec![0u8; 128 * 1024];
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    writer.write_chunk(&buf[..n])?;
                }
            }

            let after = fs::metadata(full_path)?;
            if after.len() != *expected_size || after.modified().ok() != *expected_mtime {
                bail!("记录仍在变化，请停止采集后重试。");
            }
            let member = writer.finish_append_to(&mut payload_file)?;
            manifest.files.push(member);
            on_progress(ProgressEvent {
                done: idx + 1,
                total: total_files,
                file: rel.clone(),
            });
        }

        // Re-verify all source files unchanged
        for (_, full_path, expected_size, expected_mtime) in &files {
            let after = fs::metadata(full_path)?;
            if after.len() != *expected_size || after.modified().ok() != *expected_mtime {
                bail!("Capture changed during export");
            }
        }
        payload_file.flush()?;
        drop(payload_file);

        let bytes = assemble_yylogs_file(&work_dir, &payload_path, &manifest, limits, destination)?;
        let raw_bytes: u64 = manifest.files.iter().map(|m| m.raw_size).sum();
        Ok(PackageBuildResult {
            path: destination.to_path_buf(),
            mode: None,
            files: manifest.files.len(),
            raw_bytes,
            bytes,
            manifest,
            warnings,
        })
    })();

    let _ = fs::remove_dir_all(&work_dir);
    res
}

/// Export a filtered `.yylogs` containing only selected battles + sidecar rows falling inside their time windows.
pub fn export_filtered_package<F>(
    reader: &mut SourceReader,
    destination: &Path,
    selected_paths: &[String],
    limits: &UploadFormatLimits,
    mut on_progress: F,
) -> Result<PackageBuildResult>
where
    F: FnMut(ProgressEvent),
{
    if reader.is_parsed() {
        bail!("暂不支持对已预解析包按场次二次裁剪，请使用原会话或原始压缩包。");
    }
    if destination.exists() {
        bail!("Destination already exists");
    }
    reader.check_destination(destination)?;
    let selection = crate::selection::Selection::read(reader, selected_paths)?;
    let index_entries = &selection.entries;
    let work_dir = package_workspace(destination, "filter")?;

    let res = (|| -> Result<PackageBuildResult> {
        let payload_path = work_dir.join("payload.bin");
        let mut payload_file = File::create(&payload_path)?;

        let mut plan: Vec<String> = vec!["battles/index.jsonl".to_string()];
        for (_, bpath) in index_entries {
            for leaf in ["battle.json", "statistics.jsonl", "snapshots.jsonl"] {
                let rel = format!("battles/{bpath}/{leaf}");
                if reader.has(&rel) {
                    plan.push(rel);
                }
            }
        }
        for sidecar in SIDECARS {
            if reader.has(sidecar) || (*sidecar == "fight-outcome-events.jsonl" && !selection.completions.is_empty()) {
                plan.push((*sidecar).to_string());
            }
        }
        plan.sort();
        plan.dedup();

        let total = plan.len();
        let mut manifest = PackageManifest {
            format: "yysls-upload".to_string(),
            version: 1,
            mode: None,
            parser_version: None,
            files: Vec::with_capacity(total),
        };

        for (idx, rel) in plan.iter().enumerate() {
            let mut w = GzipMemberWriter::create(&work_dir, rel)?;
            if rel == "battles/index.jsonl" {
                for (entry, _) in index_entries {
                    let s = serde_json::to_string(entry)?;
                    w.write_chunk(s.as_bytes())?;
                    w.write_chunk(b"\n")?;
                }
            } else if rel == "identities.json" || (rel.starts_with("battles/") && rel.ends_with(".json")) {
                // Retain the source object order for older revision digests.
                let raw = reader.read_json_bytes(rel)?.context("缺少战斗元数据")?;
                let _: Value = serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw))?;
                w.write_chunk(&raw)?;
            } else if rel.starts_with("battles/") {
                reader.each_jsonl(rel, None, |row| {
                    w.write_chunk(&serde_json::to_vec(&row)?)?;
                    w.write_chunk(b"\n")?;
                    Ok(true)
                })?;
            } else {
                selection.write_sidecar(reader, rel, &mut w)?;
            }
            let member = w.finish_append_to(&mut payload_file)?;
            manifest.files.push(member);
            on_progress(ProgressEvent {
                done: idx + 1,
                total,
                file: rel.clone(),
            });
        }

        reader.assert_unchanged()?;
        payload_file.flush()?;
        drop(payload_file);
        let bytes = assemble_yylogs_file(&work_dir, &payload_path, &manifest, limits, destination)?;
        let raw_bytes: u64 = manifest.files.iter().map(|m| m.raw_size).sum();
        Ok(PackageBuildResult {
            path: destination.to_path_buf(),
            mode: None,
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

pub fn default_upload_path(capture: &Path, runtime_root: &Path) -> PathBuf {
    let dir = if runtime_root.join("runtime").exists() {
        runtime_root.parent().unwrap_or(runtime_root)
    } else {
        runtime_root
    };
    let name = capture
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("session");
    dir.join(format!("{name}.yylogs"))
}

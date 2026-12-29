use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::http_win::{HttpResponse, WinHttpClient};
use crate::ledger::{atomic_write_json, read_json_value};
use crate::upload_resume::{self, PreparseStamp, ResumeKeys};
use crate::yylogs_pkg::{inspect_package, UploadFormatLimits};

#[path = "report_library.rs"]
mod report_library;
pub use report_library::{ReportDetail, ReportFight, ReportLibrary, ReportSummary};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadClientConfig {
    #[serde(default = "default_schema")]
    pub schema_version: u32,
    pub origin: String,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_attempts")]
    pub attempts: usize,
    #[serde(default = "default_timeout_ms")]
    pub request_timeout_ms: i32,
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
}

fn default_schema() -> u32 {
    1
}
fn default_concurrency() -> usize {
    3
}
fn default_attempts() -> usize {
    4
}
fn default_timeout_ms() -> i32 {
    120_000
}
fn default_poll_ms() -> u64 {
    3_000
}

impl Default for UploadClientConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            origin: "https://yylogs.dreemurr.net".to_string(),
            concurrency: 3,
            attempts: 4,
            request_timeout_ms: 120_000,
            poll_ms: 3_000,
        }
    }
}

impl UploadClientConfig {
    pub fn load_or_default(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadUser {
    pub id: Value,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
}

impl UploadUser {
    pub fn id_key(&self) -> String {
        match &self.id {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerImportTask {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub chunks: Vec<usize>,
    #[serde(default)]
    pub chunk_bytes: Option<u64>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

fn valid_path_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

impl ServerImportTask {
    fn check_id(id: &str) -> Result<()> {
        anyhow::ensure!(valid_path_id(id), "服务器任务编号无效");
        Ok(())
    }

    // A create response only includes status for an already completed report.
    // Resume and polling responses must always include the server's status.
    fn decode(mut value: Value, existing: Option<&str>) -> Result<Self> {
        if existing.is_none() {
            if let Some(row) = value.as_object_mut() {
                if row.get("status").is_none_or(|v| v.is_null() || v.as_str() == Some("")) {
                    row.insert("status".into(), json!("uploading"));
                }
            }
        }
        let deduplicated = value.get("deduplicated").and_then(Value::as_bool) == Some(true);
        let task: Self = serde_json::from_value(value)?;
        Self::check_id(&task.id)?;
        if existing.is_some_and(|id| id != task.id) && !(deduplicated && task.status == "complete") {
            bail!("服务器返回的任务编号不匹配");
        }
        match task.status.as_str() {
            "uploading" | "committing" | "complete" => {}
            "failed" | "expired" | "cancelled" if existing.is_some() => {}
            _ => bail!("服务器任务状态无效"),
        }
        Ok(task)
    }

    fn chunk_size(&self, total: u64) -> Result<u64> {
        if self.status != "uploading" {
            // No payload to send. Completed duplicates can omit the chunk details.
            return Ok(0);
        }
        let size = self.chunk_bytes.filter(|n| (1..=8 * 1024 * 1024).contains(n))
            .ok_or_else(|| anyhow!("服务器分块设置无效"))?;
        let count = total.div_ceil(size);
        if self.chunks.iter().any(|&i| i as u64 >= count) {
            bail!("服务器已接收的分块序号无效");
        }
        Ok(size)
    }
}

#[derive(Debug)]
struct HttpError(u16, String);

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.0, self.1)
    }
}

impl std::error::Error for HttpError {}

fn status_code(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<HttpError>().map(|e| e.0)
}

trait UploadHttp: Send + Sync {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<HttpResponse>;

    fn clear_cookies(&self);
}

impl UploadHttp for WinHttpClient {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<HttpResponse> {
        self.request(method, url, headers, body, 2 * 1024 * 1024, cancel)
    }

    fn clear_cookies(&self) {
        WinHttpClient::clear_cookies(self);
    }
}

#[derive(Debug, Clone)]
pub struct UploadProgress {
    pub stage: String,
    pub done: u64,
    pub total: u64,
    pub speed_bps: f64,
    pub id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UploadComplete {
    pub id: String,
    /// Only the server's canonical code can identify a web report.
    pub report_code: Option<String>,
    pub url: String,
    pub mode: Option<String>,
}

/// Exact port of `package-generator/upload-client.cjs` using WinHTTP.
pub struct UploadClient {
    config: UploadClientConfig,
    limits: UploadFormatLimits,
    state_file: PathBuf,
    http: Arc<dyn UploadHttp>,
    csrf: Mutex<String>,
    user: Mutex<Option<UploadUser>>,
    active: AtomicBool,
    committing: AtomicBool,
    cancel: Arc<AtomicBool>,
}

impl UploadClient {
    pub fn new(
        config: UploadClientConfig,
        limits: UploadFormatLimits,
        state_file: PathBuf,
    ) -> Self {
        let http = Arc::new(WinHttpClient::new(
            "YyslsLogs-Rust/0.6.0",
            config.request_timeout_ms,
        ));
        Self {
            config,
            limits,
            state_file,
            http,
            csrf: Mutex::new(String::new()),
            user: Mutex::new(None),
            active: AtomicBool::new(false),
            committing: AtomicBool::new(false),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn current_user(&self) -> Option<UploadUser> {
        self.user.lock().unwrap().clone()
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        if self.committing.load(Ordering::Relaxed) {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn api_json(
        &self,
        route: &str,
        method: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value)> {
        // A stop must not abort the DELETE itself. Once POST has started,
        // read the new id so we can either cancel or resume it.
        let cancellable = method == "GET" && self.is_active();
        let resp = self.send_json(route, method, body, cancellable.then_some(&self.cancel), &[])?;
        Self::response(resp)
    }

    fn send_json(
        &self,
        route: &str,
        method: &str,
        body: Option<&Value>,
        cancel: Option<&Arc<AtomicBool>>,
        extra_headers: &[(&str, &str)],
    ) -> Result<HttpResponse> {
        let url = format!("{}{}", self.config.origin.trim_end_matches('/'), route);
        let payload = body.map(serde_json::to_vec).transpose()?;
        let csrf = self.csrf.lock().unwrap().clone();
        let mut headers: Vec<(&str, &str)> = vec![
            ("Origin", self.config.origin.as_str()),
            ("Content-Type", "application/json"),
        ];
        if !csrf.is_empty() {
            headers.push(("x-csrf-token", csrf.as_str()));
        }
        headers.extend_from_slice(extra_headers);
        self.http.send(method, &url, &headers, payload.as_deref(), cancel)
    }

    fn response(resp: HttpResponse) -> Result<(u16, Value)> {
        let value = serde_json::from_slice::<Value>(&resp.body);
        if !(200..300).contains(&resp.status) {
            let msg = value.ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| "请求失败".to_owned());
            return Err(HttpError(resp.status, msg).into());
        }
        Ok((resp.status, value.map_err(|_| anyhow!("服务器响应不是有效的 JSON"))?))
    }

    fn api_put_chunk(&self, route: &str, bytes: &[u8]) -> Result<()> {
        let url = format!("{}{}", self.config.origin, route);
        let csrf = self.csrf.lock().unwrap().clone();
        let headers = [
            ("Origin", self.config.origin.as_str()),
            ("Content-Type", "application/octet-stream"),
            ("x-csrf-token", csrf.as_str()),
        ];
        let resp = self.http.send("PUT", &url, &headers, Some(bytes), Some(&self.cancel))?;
        Self::response(resp)?;
        Ok(())
    }

    fn cancel_upload(&self, id: &str) -> Result<()> {
        ServerImportTask::check_id(id)?;
        match self.api_json(&format!("/api/imports/{id}"), "DELETE", None) {
            Ok((_, val)) if val.get("cancelled") == Some(&Value::Bool(true)) => Ok(()),
            Err(e) if status_code(&e) == Some(404) => Ok(()),
            Err(e) => Err(e),
            _ => bail!("服务器未确认取消上传"),
        }
    }

    pub fn login(&self, username: &str, password: &str) -> Result<UploadUser> {
        // WinHTTP can return session headers before the body is complete.
        // A previous attempt may have cookies even without a decoded user.
        self.logout()?;
        self.cancel.store(false, Ordering::Relaxed);
        let (_, val) = self.api_json(
            "/api/auth/login",
            "POST",
            Some(&json!({ "username": username, "password": password })),
        )?;
        let csrf = val
            .get("csrf")
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| anyhow!("登录响应缺少会话信息"))?
            .to_string();
        let user: UploadUser = serde_json::from_value(
            val.get("user")
                .cloned()
                .ok_or_else(|| anyhow!("登录响应缺少用户信息"))?,
        )?;
        if !user.id.is_number() && !user.id.as_str().is_some_and(|id| !id.trim().is_empty()) {
            bail!("登录响应缺少用户标识");
        }
        *self.csrf.lock().unwrap() = csrf;
        *self.user.lock().unwrap() = Some(user.clone());
        Ok(user)
    }

    pub fn logout(&self) -> Result<()> {
        if self.active.load(Ordering::Relaxed) {
            bail!("请先停止上传");
        }
        let was_logged_in = self.user.lock().unwrap().is_some();
        if was_logged_in {
            let _ = self.api_json("/api/auth/logout", "POST", Some(&json!({})));
        }
        self.http.clear_cookies();
        self.csrf.lock().unwrap().clear();
        *self.user.lock().unwrap() = None;
        Ok(())
    }

    pub fn tasks(&self) -> Result<Vec<ServerImportTask>> {
        if self.user.lock().unwrap().is_none() {
            bail!("请先登录");
        }
        if !self.is_active() {
            self.cancel.store(false, Ordering::Relaxed);
        }
        let (_, val) = self.api_json("/api/imports", "GET", None)?;
        let uploads: Vec<ServerImportTask> = val
            .get("uploads")
            .cloned()
            .map(serde_json::from_value)
            .ok_or_else(|| anyhow!("服务器响应缺少任务列表"))??;
        for task in &uploads {
            ServerImportTask::check_id(&task.id)?;
        }
        Ok(uploads
            .into_iter()
            .filter(|t| matches!(t.status.as_str(), "uploading" | "committing"))
            .collect())
    }

    pub fn cancel_task(&self, id: &str) -> Result<()> {
        if self.active.load(Ordering::Relaxed) {
            bail!("请先停止当前上传");
        }
        let user = self
            .user
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("请先登录"))?;
        let tasks = self.tasks()?;
        let task = tasks
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("任务已结束，请刷新"))?;
        if task.status == "committing" {
            bail!("服务器正在分析，请等待完成");
        }
        self.cancel_upload(id)?;
        let mut state = self.load_state()?;
        upload_resume::forget(&mut state, &user.id_key(), id);
        self.save_state(&state)
    }

    fn load_state(&self) -> Result<HashMap<String, String>> {
        if !self.state_file.try_exists()? {
            return Ok(HashMap::new());
        }
        Ok(serde_json::from_value(read_json_value(&self.state_file)?)?)
    }

    fn save_state(&self, state: &HashMap<String, String>) -> Result<()> {
        atomic_write_json(&self.state_file, state, false)
    }

    pub fn preparse_stamp(&self, source_manifest: &str, paths: Option<&[String]>) -> Result<PreparseStamp> {
        let user = self.current_user().ok_or_else(|| anyhow!("请先登录"))?;
        PreparseStamp::find(&self.load_state()?, &user.id_key(), &self.config.origin, source_manifest, paths)
    }

    pub fn upload_file<F>(&self, file: &Path, progress: F) -> Result<UploadComplete>
    where
        F: Fn(UploadProgress) + Send + Sync,
    {
        self.upload_in_batch(file, &AtomicBool::new(false), progress)
    }

    pub fn upload_in_batch<F>(&self, file: &Path, stop: &AtomicBool, progress: F) -> Result<UploadComplete>
    where
        F: Fn(UploadProgress) + Send + Sync,
    {
        self.upload_prepared(file, None, stop, progress)
    }

    pub fn upload_prepared<F>(
        &self, file: &Path, prepared: Option<&PreparseStamp>, stop: &AtomicBool, progress: F,
    ) -> Result<UploadComplete>
    where
        F: Fn(UploadProgress) + Send + Sync,
    {
        let user = self
            .user
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("请先登录"))?;
        if self.active.swap(true, Ordering::SeqCst) {
            bail!("已有上传任务");
        }
        self.committing.store(false, Ordering::SeqCst);
        self.cancel.store(false, Ordering::SeqCst);

        let result = (|| -> Result<UploadComplete> {
            if stop.load(Ordering::SeqCst) { bail!("已停止上传"); }
            let pack = inspect_package(file, &self.limits)?;
            let payload = pack.verified_payload_sha256(
                || stop.load(Ordering::Relaxed) || self.cancel.load(Ordering::Relaxed)
            )?;
            let meta = fs::metadata(file)?;
            if meta.len() != pack.file_size || meta.modified().ok() != pack.modified {
                bail!("压缩包发生变化，请重新选择");
            }

            let mut state = self.load_state()?;
            let owner = user.id_key();
            let keys = ResumeKeys::new(&owner, &pack.fingerprint, &payload, prepared)?;
            let mut job: Option<ServerImportTask> = None;
            let mut pending_id = keys.existing(&state)?;

            if let Some(existing_id) = pending_id.as_deref() {
                ServerImportTask::check_id(existing_id)?;
                match self.api_json(&format!("/api/imports/{existing_id}"), "GET", None) {
                    Ok((_, val)) => {
                        let t = ServerImportTask::decode(val, Some(existing_id))?;
                        if matches!(t.status.as_str(), "uploading" | "committing" | "complete") {
                            keys.check(&state, existing_id)?;
                            job = Some(t);
                        }
                    }
                    Err(e) if matches!(status_code(&e), Some(403 | 404)) => {}
                    Err(e) => return Err(e),
                }
            }

            if job.is_none() {
                if let Some(stale) = pending_id.take() {
                    upload_resume::forget(&mut state, &owner, &stale);
                    self.save_state(&state)?;
                }
                if stop.load(Ordering::SeqCst) || self.cancel.load(Ordering::SeqCst) {
                    bail!("已停止上传");
                }
                let mut body = json!({
                    "transport": "chunks-v1",
                    "files": pack.manifest.files,
                });
                if let Some(ref mode) = pack.mode {
                    body.as_object_mut()
                        .unwrap()
                        .insert("mode".into(), json!(mode));
                }
                let (_, val) = self
                    .api_json("/api/imports", "POST", Some(&body))
                    .map_err(|e| {
                        let s = e.to_string();
                        if status_code(&e) == Some(409) && s.contains("现有上传") {
                            anyhow!("账号有未完成的上传任务。请在下方“账号上传任务”中查看，取消不再需要的任务后重试。")
                        } else {
                            e
                        }
                    })?;
                let created = ServerImportTask::decode(val, None)?;
                if created.status != "complete" {
                    keys.remember(&mut state, &created.id);
                    pending_id = Some(created.id.clone());
                    self.save_state(&state)?;
                }
                job = Some(created);
            }

            let mut job = job.ok_or_else(|| anyhow!("缺少上传任务"))?;
            let start = Instant::now();
            let received = Arc::new(Mutex::new(HashSet::<usize>::from_iter(
                job.chunks.iter().copied(),
            )));
            let chunk_size = job.chunk_size(pack.payload_bytes)?;
            let received_bytes = || -> u64 {
                if chunk_size == 0 {
                    return pack.payload_bytes;
                }
                received.lock().unwrap().iter()
                    .map(|&i| chunk_size.min(pack.payload_bytes - i as u64 * chunk_size))
                    .sum()
            };
            let initial_done = received_bytes();

            let emit = |stage: &str, id: Option<String>| {
                let done = if stage == "uploading" { received_bytes() } else { pack.payload_bytes };
                let secs = start.elapsed().as_secs_f64().max(1.0);
                let speed = if stage == "uploading" {
                    done.saturating_sub(initial_done) as f64 / secs
                } else {
                    0.0
                };
                progress(UploadProgress {
                    stage: stage.to_string(),
                    done,
                    total: pack.payload_bytes,
                    speed_bps: speed,
                    id,
                });
            };

            if job.status == "uploading" {
                let count = pack.payload_bytes.div_ceil(chunk_size) as usize;
                let cursor = Arc::new(AtomicUsize::new(0));
                let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
                let workers = self.config.concurrency.clamp(1, 6);
                let job_id = job.id.clone();

                emit("uploading", None);

                std::thread::scope(|scope| {
                    for _ in 0..workers {
                        let cursor = Arc::clone(&cursor);
                        let received = Arc::clone(&received);
                        let failure = Arc::clone(&failure);
                        let job_id = job_id.clone();
                        let emit = &emit;
                        let pack = &pack;
                        scope.spawn(move || {
                            let Ok(mut f) = File::open(file) else {
                                *failure.lock().unwrap() = Some("无法打开压缩包文件".to_string());
                                return;
                            };
                            loop {
                                if failure.lock().unwrap().is_some()
                                    || self.cancel.load(Ordering::Relaxed)
                                    || stop.load(Ordering::Relaxed)
                                {
                                    return;
                                }
                                let i = cursor.fetch_add(1, Ordering::SeqCst);
                                if i >= count {
                                    return;
                                }
                                if received.lock().unwrap().contains(&i) {
                                    continue;
                                }
                                let byte_len = chunk_size
                                    .min(pack.payload_bytes.saturating_sub(i as u64 * chunk_size))
                                    as usize;
                                let mut buf = vec![0u8; byte_len];
                                if f.seek(SeekFrom::Start(
                                    pack.payload_offset + i as u64 * chunk_size,
                                ))
                                .is_err()
                                    || f.read_exact(&mut buf).is_err()
                                {
                                    *failure.lock().unwrap() = Some("压缩包读取不完整".to_string());
                                    return;
                                }
                                let route = format!("/api/imports/{job_id}/chunks/{i}");
                                let mut ok = false;
                                let mut last_err = String::new();
                                for attempt in 0..self.config.attempts.max(1) {
                                    if self.cancel.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                                        *failure.lock().unwrap() = Some("已停止上传".to_string());
                                        return;
                                    }
                                    match self.api_put_chunk(&route, &buf) {
                                        Ok(_) => {
                                            received.lock().unwrap().insert(i);
                                            emit("uploading", None);
                                            ok = true;
                                            break;
                                        }
                                        Err(e) => {
                                            last_err = e.to_string();
                                            let fatal = matches!(status_code(&e), Some(400 | 401 | 403 | 413));
                                            if fatal || attempt + 1 >= self.config.attempts.max(1) {
                                                break;
                                            }
                                            // Check if server actually received chunk
                                            if let Ok((_, val)) = self.api_json(
                                                &format!("/api/imports/{job_id}"),
                                                "GET",
                                                None,
                                            ) {
                                                if let Ok(t) =
                                                    ServerImportTask::decode(val, Some(&job_id))
                                                {
                                                    if t.chunk_size(pack.payload_bytes).ok() == Some(chunk_size) && t.chunks.contains(&i) {
                                                        received.lock().unwrap().insert(i);
                                                        emit("uploading", None);
                                                        ok = true;
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if !ok {
                                    *failure.lock().unwrap() = Some(last_err);
                                    return;
                                }
                            }
                        });
                    }
                });

                self.committing.store(true, Ordering::SeqCst);
                if self.cancel.load(Ordering::SeqCst) || stop.load(Ordering::SeqCst) {
                    if let Err(error) = self.cancel_upload(&job.id) {
                        bail!("已停止发送，服务器取消未确认，已保留续传记录。{error}");
                    }
                    upload_resume::forget(&mut state, &owner, &job.id);
                    self.save_state(&state)?;
                    bail!("已停止上传");
                }
                if let Some(err) = failure.lock().unwrap().take() {
                    bail!("{err}");
                }
                anyhow::ensure!(received.lock().unwrap().len() == count, "分块上传未完成");
                let after = fs::metadata(file)?;
                if after.len() != pack.file_size || after.modified().ok() != pack.modified {
                    bail!("压缩包发生变化");
                }
                self.api_json(
                    &format!("/api/imports/{}/commit", job.id),
                    "POST",
                    Some(&json!({})),
                )?;
                job.status = "committing".to_string();
            }

            self.committing
                .store(job.status == "committing", Ordering::SeqCst);
            if job.status == "committing" {
                emit("committing", None);
            }

            while job.status == "committing" {
                if self.cancel.load(Ordering::Relaxed) {
                    bail!("已停止上传");
                }
                std::thread::sleep(Duration::from_secs(1));
                let (_, val) = self.api_json(&format!("/api/imports/{}", job.id), "GET", None)?;
                job = ServerImportTask::decode(val, Some(&job.id))?;
            }

            if job.status != "complete" {
                bail!(
                    "{}",
                    job.error.unwrap_or_else(|| "服务器解析失败".to_string())
                );
            }
            // The service may return a different, canonical ID after deduplication.
            if let Some(id) = pending_id {
                upload_resume::forget(&mut state, &owner, &id);
                let _ = self.save_state(&state);
            }
            emit("complete", Some(job.id.clone()));
            let report_code = job.code.filter(|code| valid_path_id(code));
            let url = report_code.as_deref().and_then(|code| self.report_url(code).ok())
                .unwrap_or_default();
            Ok(UploadComplete {
                id: report_code.clone().unwrap_or(job.id),
                report_code,
                url,
                mode: pack.mode,
            })
        })();

        self.committing.store(false, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        result
    }
}

/// Exact port of `package-generator/cache-cleanup.cjs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploaderSettings {
    #[serde(default = "default_schema")]
    pub schema_version: u32,
    #[serde(default)]
    pub local_preparse: bool,
    #[serde(default)]
    pub upload_preparse: bool,
    #[serde(default)]
    pub auto_clean_packages: bool,
    #[serde(default)]
    pub auto_clean_sessions: bool,
}

impl Default for UploaderSettings {
    fn default() -> Self {
        Self {
            schema_version: 1,
            local_preparse: false,
            upload_preparse: false,
            auto_clean_packages: false,
            auto_clean_sessions: false,
        }
    }
}

impl UploaderSettings {
    pub fn load(user_data_dir: &Path) -> Self {
        read_json_value(&user_data_dir.join("uploader-settings.json"))
            .ok()
            .and_then(|v| serde_json::from_value::<Self>(v).ok())
            .filter(|s| s.schema_version == 1)
            .unwrap_or_default()
    }

    pub fn save(&mut self, user_data_dir: &Path) -> Result<()> {
        if !self.auto_clean_packages {
            self.auto_clean_sessions = false;
        }
        atomic_write_json(&user_data_dir.join("uploader-settings.json"), self, true)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageLineageEntry {
    pub session_id: String,
    pub session_dir: String,
    pub original_capture: String,
    pub full_session: bool,
    pub size: u64,
    pub mtime_ms: f64,
    pub recorded_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LineageStore {
    #[serde(default = "default_schema")]
    schema_version: u32,
    #[serde(default)]
    entries: HashMap<String, PackageLineageEntry>,
}

fn normalize_prefix(key: &str) -> String {
    // Rust canonical paths on Windows normally have an extended prefix. The
    // existing JS lineage store uses ordinary absolute paths.
    let key = key.to_lowercase();
    if let Some(rest) = key.strip_prefix(r"\\?\unc\") {
        format!(r"\\{rest}")
    } else {
        key.strip_prefix(r"\\?\").unwrap_or(&key).to_owned()
    }
}

fn norm_key(path: &Path) -> String {
    normalize_prefix(&fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()).to_string_lossy())
}

fn read_lineage(user_data_dir: &Path) -> Option<LineageStore> {
    let path = user_data_dir.join("package-lineage.json");
    let mut store = if path.try_exists().ok()? {
        serde_json::from_value::<LineageStore>(read_json_value(&path).ok()?).ok()?
    } else {
        LineageStore::default()
    };
    // Early Rust builds accidentally initialized schemaVersion to zero.
    if store.schema_version > 1 {
        return None;
    }
    store.schema_version = 1;
    Some(store)
}

fn system_time_ms(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

pub fn record_package_lineage(
    user_data_dir: &Path,
    pkg_file: &Path,
    session_id: &str,
    session_dir: &Path,
    original_capture: &Path,
    full_session: bool,
) {
    let Ok(meta) = fs::metadata(pkg_file) else {
        return;
    };
    let path = user_data_dir.join("package-lineage.json");
    let Some(mut store) = read_lineage(user_data_dir) else { return };
    let key = norm_key(pkg_file);
    store.entries.retain(|k, _| normalize_prefix(k) != key);
    if store.entries.len() > 500 {
        let mut keys: Vec<(u64, String)> = store
            .entries
            .iter()
            .map(|(k, v)| (v.recorded_at, k.clone()))
            .collect();
        keys.sort_by_key(|(ts, _)| *ts);
        let drop_n = keys.len().saturating_sub(400);
        for (_, k) in keys.into_iter().take(drop_n) {
            store.entries.remove(&k);
        }
    }
    let mtime_ms = meta.modified().map(system_time_ms).unwrap_or(0.0);
    let now_ms = system_time_ms(SystemTime::now()) as u64;
    store.entries.insert(
        key,
        PackageLineageEntry {
            session_id: session_id.to_string(),
            session_dir: session_dir.to_string_lossy().into_owned(),
            original_capture: original_capture.to_string_lossy().into_owned(),
            full_session,
            size: meta.len(),
            mtime_ms,
            recorded_at: now_ms,
        },
    );
    let _ = atomic_write_json(&path, &store, true);
}

pub fn lookup_package_lineage(
    user_data_dir: &Path,
    pkg_file: &Path,
) -> Option<PackageLineageEntry> {
    let meta = fs::symlink_metadata(pkg_file).ok()?;
    if !meta.is_file() || crate::yylogs_pkg::is_link(&meta) {
        return None;
    }
    let store = read_lineage(user_data_dir)?;
    let key = norm_key(pkg_file);
    let mut matches = store.entries.iter().filter(|(k, _)| normalize_prefix(k) == key);
    let (_, entry) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let mtime_ms = system_time_ms(meta.modified().ok()?);
    if entry.size != meta.len() || (entry.mtime_ms - mtime_ms).abs() > 2.0 {
        return None;
    }
    Some(entry.clone())
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(h);
        alive
    }
}

pub fn is_session_active_in_collector(
    data_home: &Path,
    session_dir: &Path,
    original_capture: &Path,
) -> bool {
    if crate::session_scan::interrupted_session(original_capture) {
        return true;
    }
    let svc_path = data_home.join("service.json");
    match svc_path.try_exists() {
        Ok(false) => return false,
        Err(_) => return true,
        Ok(true) => {}
    }
    let Ok(svc) = read_json_value(&svc_path) else { return true };
    let Some(pid) = svc.get("pid").and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok()).filter(|n| *n != 0) else { return true };
    let root = norm_key(session_dir);
    ["sessionDir", "latestPath"].iter()
        .filter_map(|k| svc.get(*k).and_then(Value::as_str))
        .any(|path| {
            let path = norm_key(Path::new(path));
            (path == root || path.starts_with(&format!("{root}\\"))) && is_pid_alive(pid)
        })
}

#[derive(Debug, Clone, Default)]
pub struct CleanupOutcome {
    pub package_deleted: bool,
    pub session_deleted: bool,
    pub note: Option<String>,
}

fn has_links_or_new_data(dir: &Path, exported: f64) -> bool {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else { return true };
        let Ok(modified) = meta.modified() else { return true };
        if crate::yylogs_pkg::is_link(&meta) || system_time_ms(modified) > exported {
            return true;
        }
        if meta.is_dir() {
            let Ok(entries) = fs::read_dir(&path) else { return true };
            for entry in entries {
                let Ok(entry) = entry else { return true };
                pending.push(entry.path());
            }
        } else if !meta.is_file() {
            return true;
        }
    }
    false
}

pub fn cleanup_after_completed_upload(
    file: &Path,
    partial_package_override: bool,
    user_data_dir: &Path,
    data_home: &Path,
    valid_roots: &[PathBuf],
    settings: &UploaderSettings,
) -> CleanupOutcome {
    let mut out = CleanupOutcome::default();
    if !settings.auto_clean_packages {
        return out;
    }
    if partial_package_override {
        out.note = Some("仅上传部分场次，已保留原完整包与本地记录".to_string());
        return out;
    }
    let file_ok = file.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("yylogs"))
        && fs::symlink_metadata(file).is_ok_and(|m| m.is_file() && !crate::yylogs_pkg::is_link(&m));
    if !file_ok {
        out.note = Some("无法确认上传包，已保留本地记录".into());
        return out;
    }
    let key = norm_key(file);
    let lineage = lookup_package_lineage(user_data_dir, file);
    if let Err(err) = fs::remove_file(file) {
        out.note = Some(format!("上传包清理失败，已保留本地记录。{err}"));
        return out;
    }
    out.package_deleted = true;
    if let Some(mut store) = read_lineage(user_data_dir) {
        let n = store.entries.len();
        store.entries.retain(|k, _| normalize_prefix(k) != key);
        if store.entries.len() != n {
            let _ = atomic_write_json(&user_data_dir.join("package-lineage.json"), &store, true);
        }
    }
    if !settings.auto_clean_sessions {
        return out;
    }
    let Some(lin) = lineage else {
        out.note = Some("无法确认原始会话，已保留本地记录".into());
        return out;
    };
    if !lin.full_session {
        out.note = Some("非完整会话，已保留原始记录".into());
        return out;
    }
    let sdir = Path::new(&lin.session_dir);
    let ocap = Path::new(&lin.original_capture);
    let parent_ok = sdir.parent().is_some_and(|p| {
        fs::canonicalize(p).is_ok_and(|parent| {
            valid_roots.iter().any(|r| fs::canonicalize(r).is_ok_and(|x| x == parent))
        })
    });
    if !parent_ok
        || !sdir.is_absolute()
        || sdir.file_name().and_then(|s| s.to_str()) != Some(lin.session_id.as_str())
        || ocap != sdir.join("capture")
        || !ocap.join("battles/index.jsonl").is_file()
        || has_links_or_new_data(sdir, lin.mtime_ms)
        || is_session_active_in_collector(data_home, sdir, ocap)
    {
        out.note = Some("原始会话未完整结束、已变化或路径不匹配，已保留记录".into());
        return out;
    }
    match fs::remove_dir_all(sdir) {
        Ok(()) => out.session_deleted = true,
        Err(e) => out.note = Some(format!("原始会话清理失败。{e}")),
    }
    out
}

#[cfg(test)]
#[path = "upload_tests.rs"]
mod tests;

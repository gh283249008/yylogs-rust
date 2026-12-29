use super::*;
use crate::yylogs_pkg::{assemble_yylogs_file, GzipMemberWriter, PackageManifest};
use std::collections::VecDeque;

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Self {
        static INDEX: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "yylogs-upload-test-{}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos(),
            INDEX.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn package(&self) -> PathBuf {
        let file = self.0.join("data.yylogs");
        let payload = self.0.join("payload");
        let mut writer = GzipMemberWriter::create(&self.0, "battles/index.jsonl").unwrap();
        writer.write_chunk(b"{\"path\":\"one\"}\n").unwrap();
        let member = writer.finish_append_to(&mut File::create(&payload).unwrap()).unwrap();
        let manifest = PackageManifest {
            format: "yysls-upload".into(),
            version: 1,
            mode: None,
            parser_version: None,
            files: vec![member],
        };
        assemble_yylogs_file(&self.0, &payload, &manifest, &Default::default(), &file).unwrap();
        file
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Execute the real upload and resume paths against a deterministic, in-memory
// transport. No socket, Windows credentials, user settings or existing data.
type Reply = (&'static str, &'static str, u16, Value);

struct Script {
    replies: Mutex<VecDeque<Reply>>,
    bytes: Mutex<Vec<u8>>,
    cancel_report: AtomicBool,
    login_cookie: AtomicBool,
}

impl UploadHttp for Script {
    fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<HttpResponse> {
        assert!(!cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)));
        let (verb, route, status, value) = self.replies.lock().unwrap().pop_front()
            .expect("unexpected request");
        assert_eq!(verb, method);
        let path = if route.starts_with("/api/") { route.to_owned() } else { format!("/api/imports{route}") };
        assert_eq!(url, format!("https://offline.invalid{path}"));
        if route == "/api/auth/login" {
            assert!(!self.login_cookie.swap(true, Ordering::Relaxed), "leftover login cookie");
            if status == 0 { bail!("登录响应在收到会话头之后中断"); }
            assert!(!headers.iter().any(|(key, _)| *key == "x-csrf-token"));
        } else {
            assert!(headers.contains(&("x-csrf-token", "test")));
        }
        if route.starts_with("/api/report") {
            assert_eq!(method, "GET");
            assert!(body.is_none());
            assert!(headers.contains(&("Origin", "https://offline.invalid")));
            assert_eq!(headers.contains(&("X-YYSLS-Report-State", "1")), route.starts_with("/api/report/"));
            let token = cancel.expect("report requests have an independent cancellation token");
            if self.cancel_report.load(Ordering::Relaxed) {
                token.store(true, Ordering::Release);
            }
            if status == 0 { bail!("模拟网络断开"); }
        }
        if method == "PUT" {
            self.bytes.lock().unwrap().extend_from_slice(body.unwrap());
        }
        if method == "POST" && route.is_empty() {
            let data: Value = serde_json::from_slice(body.unwrap())?;
            assert_eq!(data["transport"], "chunks-v1");
            assert_eq!(data["files"][0]["path"], "battles/index.jsonl");
        }
        if method == "DELETE" {
            assert!(cancel.is_none());
        }
        Ok(HttpResponse {
            status,
            headers: HashMap::new(),
            set_cookies: Vec::new(),
            body: serde_json::to_vec(&value)?,
        })
    }

    fn clear_cookies(&self) { self.login_cookie.store(false, Ordering::Relaxed); }
}

fn client(dir: &Sandbox, replies: Vec<Reply>) -> (UploadClient, Arc<Script>) {
    scripted_client(dir.0.join("state.json"), replies)
}

fn scripted_client(state_file: PathBuf, replies: Vec<Reply>) -> (UploadClient, Arc<Script>) {
    let script = Arc::new(Script {
        replies: Mutex::new(replies.into()),
        bytes: Mutex::new(Vec::new()),
        login_cookie: AtomicBool::new(false),
        cancel_report: AtomicBool::new(false),
    });
    let mut c = UploadClient::new(
        UploadClientConfig {
            origin: "https://offline.invalid".into(),
            concurrency: 1,
            ..Default::default()
        },
        Default::default(),
        state_file,
    );
    c.http = script.clone();
    *c.user.lock().unwrap() = Some(serde_json::from_value(json!({"id": 7, "role":"user"})).unwrap());
    *c.csrf.lock().unwrap() = "test".to_owned();
    (c, script)
}

fn create_job() -> Reply {
    ("POST", "", 201, json!({"id":"abc","chunkBytes":24,"chunks":[],"files":1}))
}

#[test]
fn login_recovers_from_partial_sessions_and_rejects_missing_account_ids() {
    let route = "/api/auth/login";
    let (c, script) = scripted_client(PathBuf::new(), vec![
        ("POST", route, 0, Value::Null),
        ("POST", route, 200, json!({"user":{"id":8}})),
        ("POST", route, 200, json!({"user":{"id":null},"csrf":"test"})),
        ("POST", route, 200, json!({"user":{"id":" "},"csrf":"test"})),
        ("POST", route, 200, json!({"user":{"id":8},"csrf":"test"})),
        ("POST", "/api/auth/logout", 200, json!({})),
    ]);
    *c.user.lock().unwrap() = None;
    for _ in 0..4 {
        assert!(c.login("offline-user", "fixture").is_err());
        assert!(c.current_user().is_none() && c.csrf.lock().unwrap().is_empty());
    }
    assert_eq!(c.login("offline-user", "fixture").unwrap().id_key(), "8");
    assert!(script.login_cookie.load(Ordering::Relaxed));
    c.logout().unwrap();
    assert!(!script.login_cookie.load(Ordering::Relaxed));
    assert!(script.replies.lock().unwrap().is_empty());
}

#[test]
fn reports_share_login_page_locally_and_read_only_the_selected_overview() {
    let (c, script) = scripted_client(PathBuf::new(), vec![
        ("POST", "/api/auth/login", 200, json!({"user":{"id":"7","role":"user"},"csrf":"test"})),
        ("GET", "/api/reports", 200, json!({"reports":[
            {"code":"old","startTime":12,"encounters":[null]},
            {"code":"new_1","startTime":1234,"endTime":2345,"players":6,"archived":true,
             "encounters":["首领"],"fightCount":2,"mode":"live","url":"https://ignored.invalid"}
        ]})),
        ("GET", "/api/report/new_1", 200, json!({"code":"new_1","actors":[{"name":"unused"}],
            "fights":[
                {"id":1,"name":"首领","startTime":0,"endTime":8000,"serverDurationSec":7.5,
                 "players":6,"outcome":{"result":"kill"}},
                {"id":2,"startTime":500,"endTime":2750}
            ]
        })),
    ]);
    let cancel = Arc::new(AtomicBool::new(false));
    *c.user.lock().unwrap() = None;
    c.csrf.lock().unwrap().clear();
    assert!(c.report_library(&cancel).unwrap_err().to_string().contains("登录"));
    assert!(c.report_detail_from_link("new_1", &cancel).is_err());
    c.login("offline-user", "fixture").unwrap();
    let library = c.report_library(&cancel).unwrap();
    assert_eq!(library.len(), 2);
    let row = &library.page(0, 1)[0];
    assert_eq!(row.url, "https://offline.invalid/reports/new_1");
    assert_eq!((row.start_time, row.end_time), (Some(1234), Some(2345)));
    assert_eq!((row.players, row.fight_count, row.archived), (Some(6), Some(2), true));
    let old = &library.page(1, 1)[0];
    assert_eq!(old.encounters[0], "未命名首领");
    assert!(!old.archived && old.players.is_none());
    assert!(library.page(0, 0).is_empty());
    assert!(library.page(usize::MAX, 5).is_empty());
    assert_eq!(script.replies.lock().unwrap().len(), 1);
    let detail = c.report_detail(row, &cancel).unwrap();
    assert_eq!(detail.url, row.url);
    assert_eq!(detail.fights[0].duration_seconds, Some(7.5));
    assert_eq!(detail.fights[0].outcome.as_deref(), Some("kill"));
    assert_eq!(detail.fights[1].duration_seconds, Some(2.25));
    assert!(detail.fights[1].outcome.is_none());
    assert!(script.replies.lock().unwrap().is_empty());
}

#[test]
fn admin_reads_explicit_same_site_reports_without_asking_for_a_site_index() {
    let (c, script) = scripted_client(PathBuf::new(), vec![
        ("GET", "/api/report/one-1", 200, json!({"code":"one-1","fights":[]})),
        ("GET", "/api/report/two", 200, json!({"code":"two","fights":[]})),
        ("GET", "/api/report/three", 200, json!({"code":"three","fights":[]})),
    ]);
    c.user.lock().unwrap().as_mut().unwrap().role = Some("admin".into());
    let cancel = Arc::new(AtomicBool::new(false));
    assert!(c.report_library(&cancel).is_err());
    assert_eq!(c.library_url(), "https://offline.invalid/library");
    for invalid in ["", "../abc", "/reports/%2Fabc", "/reports/a/shares/b",
        "https://another.invalid/reports/a", "https://offline.invalid.other.invalid/reports/a"]
    {
        assert!(c.report_detail_from_link(invalid, &cancel).is_err());
    }
    let detail = c.report_detail_from_link(
        "https://offline.invalid/reports/one-1?fight=42&type=damage-done", &cancel,
    ).unwrap();
    assert_eq!(detail.url, "https://offline.invalid/reports/one-1");
    assert_eq!(c.report_detail_from_link("two", &cancel).unwrap().code, "two");
    assert_eq!(c.report_detail_from_link("/r/three/2/summary", &cancel).unwrap().code, "three");
    assert!(script.replies.lock().unwrap().is_empty());
}

#[test]
fn report_read_handles_empty_old_pending_offline_and_denied_without_retrying() {
    let (c, script) = scripted_client(PathBuf::new(), vec![
        ("GET", "/api/reports", 200, json!({"reports":[]})),
        ("GET", "/api/reports", 200, json!({"legacy":true})),
        ("GET", "/api/reports", 404, json!({})),
        ("GET", "/api/reports", 401, json!({"error":"expired"})),
        ("GET", "/api/reports", 0, json!(null)),
        ("GET", "/api/report/x", 403, json!({})),
        ("GET", "/api/report/x", 202, json!({"pending":true,"state":"running","message":"报告处理中"})),
        ("GET", "/api/report/x", 503, json!({"error":"暂时不可用"})),
        ("GET", "/api/report/x", 200, json!({"code":"other","fights":[]})),
    ]);
    let cancel = Arc::new(AtomicBool::new(false));
    assert!(c.report_library(&cancel).unwrap().is_empty());
    assert!(c.report_library(&cancel).unwrap_err().to_string().contains("格式"));
    assert_eq!(status_code(&c.report_library(&cancel).unwrap_err()), Some(404));
    let expired = c.report_library(&cancel).unwrap_err();
    assert_eq!(status_code(&expired), Some(401));
    assert!(expired.to_string().contains("退出账号后重新登录"));
    assert!(c.report_library(&cancel).unwrap_err().to_string().contains("网络"));
    for expected in [403, 202, 503] {
        let err = c.report_detail_from_link("x", &cancel).unwrap_err();
        assert_eq!(status_code(&err), Some(expected));
        if expected == 202 { assert!(err.to_string().contains("报告处理中")); }
    }
    assert!(c.report_detail_from_link("x", &cancel).unwrap_err().to_string().contains("不匹配"));
    assert!(script.replies.lock().unwrap().is_empty());
}

#[test]
fn report_cancellation_is_independent_of_an_active_upload() {
    let (c, script) = scripted_client(PathBuf::new(), vec![
        ("GET", "/api/reports", 200, json!({"reports":[]})),
        ("GET", "/api/report/x", 200, json!({"code":"x","fights":[]})),
    ]);
    let cancel = Arc::new(AtomicBool::new(true));
    assert!(c.report_library(&cancel).unwrap_err().to_string().contains("取消"));
    cancel.store(false, Ordering::Release);
    c.active.store(true, Ordering::Release);
    c.cancel.store(true, Ordering::Release);
    assert!(c.report_library(&cancel).unwrap().is_empty());
    assert!(c.cancel.load(Ordering::Acquire));
    c.cancel.store(false, Ordering::Release);
    script.cancel_report.store(true, Ordering::Release);
    assert!(c.report_detail_from_link("x", &cancel).unwrap_err().to_string().contains("取消"));
    assert!(!c.cancel.load(Ordering::Acquire));
    assert!(script.replies.lock().unwrap().is_empty());
}

#[test]
fn new_task_without_status_uploads_exact_payload_and_commits() {
    let dir = Sandbox::new();
    let file = dir.package();
    let (c, script) = client(&dir, vec![
        create_job(),
        ("PUT", "/abc/chunks/0", 200, json!({"chunks":[0]})),
        ("PUT", "/abc/chunks/1", 200, json!({"chunks":[0,1]})),
        ("POST", "/abc/commit", 202, json!({"id":"abc","status":"committing"})),
        ("GET", "/abc", 200, json!({"id":"abc","status":"complete","code":"abc"})),
    ]);
    let done = c.upload_file(&file, |_| {}).unwrap();
    assert_eq!(done.report_code.as_deref(), Some("abc"));
    assert_eq!(done.url, "https://offline.invalid/reports/abc");
    assert_eq!(fs::read(dir.0.join("payload")).unwrap(), *script.bytes.lock().unwrap());
    assert!(script.replies.lock().unwrap().is_empty());
    assert!(c.load_state().unwrap().is_empty());
}

#[test]
fn resume_retains_state_on_transient_errors_and_skips_acknowledged_chunks() {
    let dir = Sandbox::new();
    let file = dir.package();
    let (c, script) = client(&dir, vec![
        ("GET", "/abc", 503, json!({"error":"temporary"})),
        ("GET", "/abc", 200, json!({"id":"abc","status":"uploading","chunkBytes":24,"chunks":[0,0]})),
        ("PUT", "/abc/chunks/1", 200, json!({"chunks":[0,1]})),
        ("POST", "/abc/commit", 202, json!({"id":"abc","status":"committing"})),
        ("GET", "/abc", 200, json!({"id":"original","code":"original","status":"complete","deduplicated":true})),
    ]);
    let pack = inspect_package(&file, &c.limits).unwrap();
    let state = HashMap::from([(format!("7:{}", pack.fingerprint), "abc".to_owned())]);
    c.save_state(&state).unwrap();
    let err = c.upload_file(&file, |_| {}).unwrap_err();
    assert_eq!(status_code(&err), Some(503));
    assert_eq!(c.load_state().unwrap(), state);
    let done = c.upload_file(&file, |p| assert!(p.done <= p.total)).unwrap();
    assert_eq!(done.id, "original");
    assert_eq!(done.report_code.as_deref(), Some("original"));
    assert_eq!(done.url, "https://offline.invalid/reports/original");
    assert_eq!(fs::read(dir.0.join("payload")).unwrap()[24..], script.bytes.lock().unwrap()[..]);
    assert!(script.replies.lock().unwrap().is_empty());
    assert!(c.load_state().unwrap().is_empty());
}

#[test]
fn duplicate_has_full_progress_and_missing_resume_can_be_replaced() {
    let dir = Sandbox::new();
    let file = dir.package();
    let (c, script) = client(&dir, vec![
        ("GET", "/old", 404, json!({"error":"missing"})),
        ("POST", "", 201, json!({"id":"original","status":"complete","deduplicated":true,"chunks":[]})),
    ]);
    let hash = inspect_package(&file, &c.limits).unwrap().fingerprint;
    c.save_state(&HashMap::from([(format!("7:{hash}"), "old".into())])).unwrap();
    let count = AtomicUsize::new(0);
    let done = c.upload_file(&file, |p| {
        assert_eq!(p.stage, "complete");
        assert!(p.total > 0 && p.done == p.total && p.speed_bps == 0.0);
        count.fetch_add(1, Ordering::Relaxed);
    }).unwrap();
    assert!(done.report_code.is_none() && done.url.is_empty());
    assert_eq!(count.load(Ordering::Relaxed), 1);
    assert!(script.replies.lock().unwrap().is_empty());
    assert!(c.load_state().unwrap().is_empty());
}

#[test]
fn stopping_cancels_server_job_and_keeps_unconfirmed_state() {
    for (code, reply, kept) in [
        (200, json!({"cancelled":true}), false),
        (409, json!({"error":"busy"}), true),
        (200, json!({}), true),
    ] {
        let dir = Sandbox::new();
        let file = dir.package();
        let (c, script) = client(&dir, vec![create_job(), ("DELETE", "/abc", code, reply)]);
        let result = c.upload_file(&file, |_| c.stop());
        assert!(result.is_err() && !c.is_active());
        assert_eq!(!c.load_state().unwrap().is_empty(), kept);
        assert!(script.replies.lock().unwrap().is_empty());
        assert!(script.bytes.lock().unwrap().is_empty());
    }
}

#[test]
fn rejects_unknown_resume_status_and_invalid_chunk_geometry() {
    for value in [
        json!({"id":"a"}),
        json!({"id":"a","status":"other"}),
        json!({"id":"b","status":"uploading"}),
        json!({"id":"b","status":"complete"}),
        json!({"id":"../x","status":"complete"}),
    ] {
        assert!(ServerImportTask::decode(value, Some("a")).is_err());
    }
    for value in [
        json!({"id":"a"}),
        json!({"id":"a","chunkBytes":0}),
        json!({"id":"a","chunkBytes":8388609}),
        json!({"id":"a","chunkBytes":5,"chunks":[2]}),
        json!({"id":"a","chunkBytes":10,"chunks":[u64::MAX]}),
    ] {
        let job = ServerImportTask::decode(value, None).unwrap();
        assert!(job.chunk_size(10).is_err());
    }
}

fn session(dir: &Sandbox, completion: Value) -> (PathBuf, PathBuf) {
    let sdir = dir.0.join("s");
    let cap = sdir.join("capture");
    fs::create_dir_all(cap.join("battles")).unwrap();
    fs::write(cap.join("battles/index.jsonl"), "{\"path\":\"one\"}\n").unwrap();
    fs::write(cap.join("completion.json"), completion.to_string()).unwrap();
    (sdir, cap)
}

fn clean(dir: &Sandbox, pkg: &Path, partial: bool) -> CleanupOutcome {
    cleanup_after_completed_upload(
        pkg, partial, &dir.0, &dir.0, std::slice::from_ref(&dir.0),
        &UploaderSettings {
            auto_clean_packages: true,
            auto_clean_sessions: true,
            ..Default::default()
        },
    )
}

#[test]
fn cleanup_requires_confirmed_full_unmodified_session() {
    for case in ["ok", "selection", "subset", "foreign", "newer", "service", "mismatch"] {
        let dir = Sandbox::new();
        let (sdir, cap) = session(&dir, json!({"failed":false,"status":"replay-complete"}));
        let pkg = dir.package();
        let session_id = if case == "mismatch" { "other" } else { "s" };
        let recorded = if case == "foreign" { &dir.0 } else { &cap };
        record_package_lineage(&dir.0, &pkg, session_id, &sdir, recorded, case != "subset");
        let store = read_json_value(&dir.0.join("package-lineage.json")).unwrap();
        assert_eq!(store["schemaVersion"], 1);
        assert!(lookup_package_lineage(&dir.0, &pkg).is_some());
        if case == "newer" {
            File::create(cap.join("more.json")).unwrap()
                .set_modified(SystemTime::now() + Duration::from_secs(20)).unwrap();
        }
        if case == "service" { fs::write(dir.0.join("service.json"), "{").unwrap(); }
        let result = clean(&dir, &pkg, case == "selection");
        assert_eq!(result.session_deleted, case == "ok", "{case}: {:?}", result.note);
        assert_eq!(sdir.exists(), case != "ok");
        assert_eq!(result.package_deleted, case != "selection");
        assert_eq!(pkg.exists(), case == "selection");
        assert_eq!(read_lineage(&dir.0).unwrap().entries.is_empty(), case != "selection");
    }
}

#[test]
fn interrupted_or_invalid_completion_is_never_auto_cleaned() {
    for completion in [
        json!({"failed":true}), json!({"drainComplete":false}),
        json!({"failed":"no"}), json!({}), Value::Null,
    ] {
        let dir = Sandbox::new();
        let (sdir, cap) = session(&dir, completion);
        let pkg = dir.package();
        record_package_lineage(&dir.0, &pkg, "s", &sdir, &cap, true);
        assert!(is_session_active_in_collector(&dir.0, &sdir, &cap));
        let outcome = clean(&dir, &pkg, false);
        assert!(outcome.package_deleted && !outcome.session_deleted);
        assert!(cap.join("battles/index.jsonl").is_file());
    }
}

#[test]
fn exports_do_not_write_inside_capture_or_replace_existing_files() {
    use crate::yylogs_pkg::{create_upload_package, SourceReader};
    let dir = Sandbox::new();
    let (_, cap) = session(&dir, json!({"drainComplete":true}));
    let limits = UploadFormatLimits::default();
    let nested = cap.join("nested").join("out.yylogs");
    let input = SourceReader::open(&cap, false, limits.clone()).unwrap();
    assert!(input.check_destination(&nested).is_err());
    assert!(create_upload_package(&cap, &nested, false, &limits, |_| {}).is_err());
    assert!(!cap.join("nested").exists());
    let previous = dir.0.join("previous.yylogs");
    fs::write(&previous, b"existing").unwrap();
    assert!(create_upload_package(&cap, &previous, false, &limits, |_| {}).is_err());
    assert_eq!(fs::read(previous).unwrap(), b"existing");
}

#[test]
fn uploaded_lines_are_bounded_before_the_first_request() {
    let dir = Sandbox::new();
    let pkg = dir.package();
    let (mut client, script) = client(&dir, Vec::new());
    client.limits.jsonl_line_bytes = 8;
    let error = client.upload_file(&pkg, |_| {}).unwrap_err();
    assert!(error.to_string().contains("单行过大"));
    assert!(script.bytes.lock().unwrap().is_empty());
    assert_eq!(client.limits.line_limit("battles/index.jsonl"), 8);
    assert_eq!(client.limits.line_limit("parsed/fights/1.jsonl"), 32 * 1024 * 1024);
    client.limits.json_bytes = 123;
    assert_eq!(client.limits.line_limit("parsed/fights/1.jsonl"), 123);
}

#[test]
fn restart_reuses_preparation_and_sends_only_the_missing_payload() {
    let dir = Sandbox::new();
    let file = dir.package();
    let selected = ["one-private-name".to_string(), "two".to_string()];
    let (mut first, sent) = client(&dir, vec![
        create_job(),
        ("PUT", "/abc/chunks/0", 200, json!({"chunks":[0]})),
        ("PUT", "/abc/chunks/1", 503, json!({"error":"temporary"})),
    ]);
    first.config.attempts = 1;
    let stamp = first.preparse_stamp("source-header", Some(&selected)).unwrap();
    let stop = AtomicBool::new(false);
    assert!(first.upload_prepared(&file, Some(&stamp), &stop, |_| {}).is_err());
    assert!(sent.replies.lock().unwrap().is_empty());
    let saved = first.load_state().unwrap();
    assert_eq!(saved.len(), 3);
    assert!(saved.values().all(|x| x == "abc"));
    assert!(!fs::read_to_string(&first.state_file).unwrap().contains("one-private-name"));
    drop(first);

    let (again, resumed) = client(&dir, vec![
        ("GET", "/abc", 200, json!({"id":"abc","status":"uploading","chunkBytes":24,"chunks":[0]})),
        ("PUT", "/abc/chunks/1", 200, json!({"chunks":[0,1]})),
        ("POST", "/abc/commit", 202, json!({"id":"abc","status":"committing"})),
        ("GET", "/abc", 200, json!({"id":"dedup","status":"complete","deduplicated":true})),
    ]);
    let mut reversed = selected.clone();
    reversed.reverse();
    let restored = again.preparse_stamp("source-header", Some(&reversed)).unwrap();
    assert_eq!(restored.published_at(), stamp.published_at());
    let receipt = again.upload_prepared(&file, Some(&restored), &stop, |_| {}).unwrap();
    assert_eq!(receipt.id, "dedup");
    assert_eq!(fs::read(dir.0.join("payload")).unwrap()[24..], resumed.bytes.lock().unwrap()[..]);
    assert!(resumed.replies.lock().unwrap().is_empty());
    assert!(again.load_state().unwrap().is_empty());
}

#[test]
fn same_manifest_different_gzip_encoding_never_mixes_resume_chunks() {
    use sha2::{Digest, Sha256};
    let dir = Sandbox::new();
    let file = dir.package();
    let (client, script) = client(&dir, vec![
        create_job(),
        ("DELETE", "/abc", 409, json!({"error":"busy"})),
        ("GET", "/abc", 200, json!({"id":"abc","status":"uploading","chunkBytes":24,"chunks":[0]})),
    ]);
    let initial = inspect_package(&file, &client.limits).unwrap();
    let digest = initial.verified_payload_sha256(|| false).unwrap();
    assert_eq!(digest, hex::encode(Sha256::digest(fs::read(dir.0.join("payload")).unwrap())));
    assert!(client.upload_file(&file, |_| client.stop()).is_err());
    let state = client.load_state().unwrap();
    // A different valid gzip timestamp changes no uncompressed bytes, lengths or header fields.
    let mut bytes = fs::read(&file).unwrap();
    bytes[initial.payload_offset as usize + 4] ^= 1;
    fs::write(&file, bytes).unwrap();
    let changed = inspect_package(&file, &client.limits).unwrap();
    assert_eq!(changed.fingerprint, initial.fingerprint);
    assert_ne!(changed.verified_payload_sha256(|| false).unwrap(), digest);
    let result = client.upload_file(&file, |_| {}).unwrap_err().to_string();
    assert!(result.contains("未续传"));
    assert_eq!(state, client.load_state().unwrap());
    assert!(script.bytes.lock().unwrap().is_empty());
    assert!(script.replies.lock().unwrap().is_empty());
}

#[test]
fn cancelling_an_incomplete_preparse_clears_only_that_accounts_entries() {
    let dir = Sandbox::new();
    let file = dir.package();
    let (c, script) = client(&dir, vec![
        create_job(),
        ("DELETE", "/abc", 409, json!({"error":"busy"})),
        ("GET", "", 200, json!({"uploads":[{"id":"abc","status":"uploading"}]})),
        ("DELETE", "/abc", 200, json!({"cancelled":true})),
    ]);
    let stamp = c.preparse_stamp("source", None).unwrap();
    let stop = AtomicBool::new(false);
    assert!(c.upload_prepared(&file, Some(&stamp), &stop, |_| c.stop()).is_err());
    let mut state = c.load_state().unwrap();
    assert_eq!(state.len(), 3);
    let other = HashMap::from([("17:x".to_owned(),"abc".to_owned()),("7:y".to_owned(),"other".to_owned())]);
    state.extend(other.clone());
    c.save_state(&state).unwrap();
    c.cancel_task("abc").unwrap();
    assert_eq!(c.load_state().unwrap(), other);
    assert!(script.replies.lock().unwrap().is_empty());
}

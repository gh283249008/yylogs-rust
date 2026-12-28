pub mod http_win;
pub mod ledger;
pub mod preparser;
mod recovery;
pub use recovery::SessionInput;
mod selection;
pub mod session_scan;
pub mod updater;
mod upload_resume;
pub use upload_resume::PreparseStamp;
pub mod upload_client;
pub mod yylogs_pkg;

pub use ledger::{
    atomic_write_json, compute_battle_id, compute_commander_session_id, now_iso, read_json_value,
    strip_extended_win_prefix, write_commander_session_files, BattleArchive, CaptureLocationConfig,
    CommanderSessionSpec, CommanderSessionWritten, IdentityCache, JsonlWriter, ServiceStatus,
    SessionLedger,
};
pub use preparser::{
    build_parsed_package_from_reader, create_parsed_from_source, PreparserContext,
};
pub use session_scan::{
    battle_difficulty, challenge_buff_ids, compute_outcomes, difficulty_name,
    inspect_reader_battles, inspect_source_battles, observed_difficulty, requires_schema_repair,
    resolve_battle_name, scan_sessions, BattleDifficulty, BattleSummary, InspectedBattles,
    ScannedSession,
};
pub use updater::{
    apply_verified_stage, check_and_stage_update, cleanup_stale_old_binaries, compute_local_diff,
    is_allowed_update_path, is_rust_binary_path, verify_update_envelope, AppliedUpdate,
    InstallContext, UpdateEnvelope, UpdateManifest, UpdateState, ALLOWED_RUST_CHANNEL,
    UPDATE_DOMAIN,
};
pub use upload_client::{
    cleanup_after_completed_upload, is_pid_alive, is_session_active_in_collector,
    lookup_package_lineage, record_package_lineage, CleanupOutcome, ReportDetail, ReportFight,
    ReportLibrary, ReportSummary, ServerImportTask, UploadClient, UploadClientConfig, UploadComplete,
    UploadProgress, UploadUser, UploaderSettings,
};
pub use yylogs_pkg::{
    create_upload_package, default_upload_path, export_filtered_package, inspect_package,
    is_analysis_file, is_parsed_analysis_file, PackageBuildResult, PackageInfo, PackageManifest,
    PackageMember, ProgressEvent, SourceReader, UploadFormatLimits, PACKAGE_MAGIC,
    PARSED_META_FILE, PARSED_MODE, SIDECARS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use yysls_config::AppConfigBundle;

    #[test]
    fn roundtrip_archive_raw_pkg_filtered_and_parsed_pkg() {
        let tmp = std::env::temp_dir().join(format!("yysls-storage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let session_dir = tmp.join("2026-12-28T05-00-00-000Z");
        let capture_dir = session_dir.join("capture");
        std::fs::create_dir_all(&capture_dir).unwrap();

        let source = json!({
            "mode": "live",
            "sessionId": "sess-test-1",
            "gameData": { "manifestSha256": "legacy" }
        });
        let mut ledger = SessionLedger::open(&session_dir, source.clone()).unwrap();
        let start = "2026-12-28T05:00:01.000Z";
        let end = "2026-12-28T05:00:11.000Z";
        let snap = json!({
            "observedAt": end,
            "transportRecordOrdinal": 10,
            "npcNo": 1001,
            "timeCostSeconds": 10.0,
            "sequence": 1,
            "source": source,
            "health": { "status": "ok" },
            "encounterClock": {
                "startObservedAt": start,
                "endObservedAt": end,
                "npcNo": 1001,
                "spaceHash": "sp1",
                "timingBasis": "reception"
            },
            "actors": [
                { "idHash": "p1", "damage": 50000.0, "heal": 1000.0, "absorbDmg": 0.0 }
            ]
        });
        ledger.battle_archive.update(&snap, None, &[]).unwrap();
        ledger
            .damage_writer
            .write_value(&json!({
                "observedAt": "2026-12-28T05:00:05.000Z",
                "sourceActorHash": "p1",
                "targetActorHash": "boss1",
                "rawSkillId": 100,
                "amount": 50000.0,
                "hurt": 50000.0,
                "damageFlags": "67633152",
                "sequence": 1,
                "transportRecordOrdinal": 5,
                "source": source
            }))
            .unwrap();
        ledger.write_identities(&json!({ "names": [{ "idHash": "p1", "name": "测试侠客" }] })).unwrap();
        ledger.write_completion(&json!({ "drainComplete": true, "failed": false })).unwrap();

        let limits = UploadFormatLimits::default();
        let raw_pkg = tmp.join("test.yylogs");
        let built = create_upload_package(&capture_dir, &raw_pkg, true, &limits, |_| {}).unwrap();
        assert!(built.files >= 4);

        let info = inspect_package(&raw_pkg, &limits).unwrap();
        info.verify_members(|| false).unwrap();
        assert!(info.verify_members(|| true).is_err());
        let mut wrong = info.clone();
        let member = &info.manifest.files[0].path;
        wrong.by_path.get_mut(member).unwrap().member.sha256 = "00".repeat(32);
        assert!(wrong.verify_members(|| false).is_err());
        wrong = info.clone();
        wrong.by_path.get_mut(member).unwrap().member.raw_size += 1;
        assert!(wrong.verify_members(|| false).is_err());
        let mut tiny = limits.clone();
        tiny.expanded_package_bytes = 1;
        assert!(inspect_package(&raw_pkg, &tiny).is_err());
        assert!(info.mode.is_none());
        assert!(info.by_path.contains_key("battles/index.jsonl"));

        // Load real 0.5.12 configs and run native local preparser!
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let resources_dir = std::env::var("YYSLS_RESOURCES_ROOT")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.join("config/rdps-simple-v1.json").is_file())
            .or_else(|| {
                [
                    manifest_dir.join("../../resources"),
                    manifest_dir.join("../../../release/YyslsLogs-0.5.12-public/resources"),
                ]
                .into_iter()
                .find(|p| p.join("config/rdps-simple-v1.json").is_file())
            });
        if let Some(resources_dir) = resources_dir {
            let bundle = AppConfigBundle::load(&resources_dir).unwrap();
            let prep_ctx = PreparserContext {
                published_at: now_iso(),
                schemas: &bundle.schema_profiles,
                scoped: &bundle.scoped_catalog,
                display_names: &bundle.encounter_display_names,
                activity_lead_ins: &bundle.activity_lead_ins,
                rdps_legacy: &bundle.rdps_legacy,
                rdps_v49: &bundle.rdps_v49,
                baseline: &bundle.baseline,
                limits: limits.clone(),
            };
            let parsed_pkg = tmp.join("test.parsed.yylogs");
            let parsed_res = create_parsed_from_source(
                &raw_pkg,
                &parsed_pkg,
                None,
                true,
                &prep_ctx,
                |_| {},
            )
            .unwrap();
            assert_eq!(parsed_res.mode.as_deref(), Some(PARSED_MODE));
            let pinfo = inspect_package(&parsed_pkg, &limits).unwrap();
            assert_eq!(pinfo.mode.as_deref(), Some(PARSED_MODE));
            assert!(pinfo.by_path.contains_key(PARSED_META_FILE));
            assert!(pinfo.by_path.contains_key("parsed/fights/1.jsonl"));

            let mut parsed = crate::yylogs_pkg::SourceReader::open(&parsed_pkg, false, limits.clone()).unwrap();
            let mut hits = Vec::new();
            parsed.each_jsonl("parsed/fights/1.jsonl", None, |row| {
                if row["section"] == "hits" {
                    hits.extend(row["items"].as_array().unwrap().iter().cloned());
                }
                Ok(true)
            }).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0]["ht"], "crit");
            assert_eq!(hits[0]["buffDmg"], true);
            assert_eq!(hits[0]["amt"], 50000.0);

            // Also verify scan_sessions discovers our synthetic session
            let scanned = scan_sessions(&tmp, &bundle.schema_profiles);
            assert_eq!(scanned.len(), 1);
            assert_eq!(scanned[0].battle_count, Some(1));
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn updater_path_whitelist_enforces_rust_dedicated_security_rules() {
        // Allowed Rust standard-line targets
        assert!(is_allowed_update_path("燕云 Logs.exe"));
        assert!(is_allowed_update_path("yylogs上传器.exe"));
        assert!(is_allowed_update_path("VERSION.txt"));
        assert!(is_allowed_update_path("build-manifest.json"));
        assert!(is_allowed_update_path("resources/logo.ico"));
        assert!(is_allowed_update_path("resources/config/rdps-simple-v1.json"));
        let cfg: serde_json::Value = serde_json::from_str(
            include_str!("../../../ci/rust-update-channel.json")
        ).unwrap();
        assert_eq!(cfg["channel"], crate::updater::ALLOWED_RUST_CHANNEL);
        assert!(!is_allowed_update_path("resources/config/commander.json"));
        assert!(!is_allowed_update_path("resources/config/tide-forecast.json"));
        assert!(!is_allowed_update_path("resources/config/example-callouts.json"));
        assert!(is_allowed_update_path("resources/config/rust-update-channel.json"));
        assert!(is_allowed_update_path("resources/evidence/p1/encounter-retest/scoped-catalog.json"));
        assert!(is_rust_binary_path("燕云 Logs.exe"));
        assert!(!is_rust_binary_path("resources/config/rdps-simple-v1.json"));

        // Rejected Electron / arbitrary executables / secrets / path traversal
        assert!(is_allowed_update_path("resources/app/package.json"));
        assert!(is_allowed_update_path("resources/package-generator/upload-client.json"));
        assert!(is_allowed_update_path("resources/app/assets/logo.ico"));
        assert!(!is_allowed_update_path("resources/package-generator/another.json"));
        assert!(!is_allowed_update_path("resources/config/Runtime/name.bin"));
        assert!(!is_allowed_update_path("resources/config/temp./settings.json"));
        assert!(!is_allowed_update_path("resources/config/invalid?.json"));
        assert!(!is_allowed_update_path("evil.exe"));
        assert!(!is_allowed_update_path("resources/app/main.cjs"));
        assert!(!is_allowed_update_path("resources/tools/p2-runtime.cjs"));
        assert!(!is_allowed_update_path("resources/config/evil.exe"));
        assert!(!is_allowed_update_path("resources/config/evil.dll"));
        assert!(!is_allowed_update_path("resources/config/secret.private.json"));
        assert!(!is_allowed_update_path("../escape.txt"));
        assert!(!is_allowed_update_path("resources/runtime/python/python.exe"));
    }

    #[test]
    fn rust_incremental_updater_signed_stage_apply_exe_swap_and_isolation() {
        use crate::updater::{PendingReadyRecord, UpdateFileSpec};
        use yysls_config::crypto::{ed25519_spki_pem_from_seed, sha256_hex, sign_ed25519_seed};

        let seed = [0x42u8; 32];
        let pub_pem = ed25519_spki_pem_from_seed(seed);

        let sign_manifest = |domain: &str, manifest: &UpdateManifest| -> UpdateEnvelope {
            let payload = serde_json::to_string(manifest).unwrap();
            let mut msg = Vec::new();
            msg.extend_from_slice(domain.as_bytes());
            msg.push(b'\n');
            msg.extend_from_slice(payload.as_bytes());
            let signature = sign_ed25519_seed(seed, &msg);
            UpdateEnvelope {
                schema_version: 1,
                domain: domain.to_string(),
                payload,
                signature,
            }
        };

        let tmp = std::env::temp_dir().join(format!("yysls-rust-upd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let prod = tmp.join("product");
        let data = tmp.join("data");
        std::fs::create_dir_all(prod.join("resources/config")).unwrap();
        std::fs::write(prod.join("燕云 Logs.exe"), b"OLD_RUST_EXE_V060").unwrap();
        std::fs::write(prod.join("resources/config/test.json"), b"{\"v\":1}").unwrap();
        std::fs::write(prod.join("resources/config/obsolete.json"), b"old").unwrap();

        let new_exe = b"NEW_RUST_EXE_V061_STRIPPED_MSVC";
        let new_cfg = b"{\"v\":2}";
        let base_manifest = UpdateManifest {
            schema_version: 1,
            channel: Some(ALLOWED_RUST_CHANNEL.to_string()),
            version: "0.6.1".to_string(),
            published_at: "2026-12-28T18:00:00Z".to_string(),
            title: "Rust 0.6.1 增量更新".to_string(),
            notes: vec!["测试增量更新".to_string()],
            files: vec![
                UpdateFileSpec {
                    path: "燕云 Logs.exe".to_string(),
                    bytes: new_exe.len() as u64,
                    sha256: sha256_hex(new_exe),
                    gz_bytes: 64,
                    gz_sha256: sha256_hex(b"gz1"),
                    url: None,
                },
                UpdateFileSpec {
                    path: "resources/config/test.json".to_string(),
                    bytes: new_cfg.len() as u64,
                    sha256: sha256_hex(new_cfg),
                    gz_bytes: 32,
                    gz_sha256: sha256_hex(b"gz2"),
                    url: None,
                },
            ],
            removed_paths: vec!["resources/config/obsolete.json".to_string()],
            required_runtime_files: Vec::new(),
            full_download_url: None,
            file_base_url: None,
        };

        // 1. Electron domain MUST be rejected even with a valid signature!
        let electron_env = sign_manifest("yysls-client-update-v1", &base_manifest);
        assert!(verify_update_envelope(&electron_env, &pub_pem).is_err());

        // 2. Non-standard channel MUST be rejected!
        let mut wrong_channel_manifest = base_manifest.clone();
        wrong_channel_manifest.channel = Some("experimental-other".to_string());
        let wrong_channel_env = sign_manifest(UPDATE_DOMAIN, &wrong_channel_manifest);
        assert!(verify_update_envelope(&wrong_channel_env, &pub_pem).is_err());

        wrong_channel_manifest.channel = None;
        assert!(verify_update_envelope(&sign_manifest(UPDATE_DOMAIN, &wrong_channel_manifest), &pub_pem).is_err());
        let mut overlap = base_manifest.clone();
        overlap.removed_paths = vec!["resources/config/TEST.json".into()];
        assert!(verify_update_envelope(&sign_manifest(UPDATE_DOMAIN, &overlap), &pub_pem).is_err());
        overlap.removed_paths = vec!["resources/config/rust-update-channel.json".into()];
        assert!(verify_update_envelope(&sign_manifest(UPDATE_DOMAIN, &overlap), &pub_pem).is_err());

        // 3. Valid Rust standard-line manifest passes verification & applies cleanly via .old-<pid> swap!
        let env = sign_manifest(UPDATE_DOMAIN, &base_manifest);
        assert!(verify_update_envelope(&env, &pub_pem).is_ok());

        let ctx = InstallContext::resolve(prod.clone(), data.clone());
        let stage_dir = ctx.updates_root.join("stage-0.6.1");
        std::fs::create_dir_all(stage_dir.join("files/resources/config")).unwrap();
        atomic_write_json(&stage_dir.join("envelope.json"), &env, false).unwrap();
        std::fs::write(stage_dir.join("files/燕云 Logs.exe"), new_exe).unwrap();
        std::fs::write(stage_dir.join("files/resources/config/test.json"), new_cfg).unwrap();

        let pending = PendingReadyRecord {
            target_version: "0.6.1".to_string(),
            stage_dir: stage_dir.to_string_lossy().into_owned(),
            changed_files: 2,
            downloaded_bytes: 96,
            title: base_manifest.title.clone(),
            notes: base_manifest.notes.clone(),
            published_at: base_manifest.published_at.clone(),
            full_download_url: None,
        };
        atomic_write_json(&ctx.updates_root.join("pending-ready.json"), &pending, true).unwrap();

        // A local pending record may name only the stage for this installation.
        let mut misplaced = pending.clone();
        misplaced.stage_dir = tmp.join("elsewhere").to_string_lossy().into_owned();
        atomic_write_json(&ctx.updates_root.join("pending-ready.json"), &misplaced, true).unwrap();
        let err = apply_verified_stage(&ctx, "0.6.0", &pub_pem).unwrap_err();
        assert!(err.to_string().contains("暂存目录"));
        atomic_write_json(&ctx.updates_root.join("pending-ready.json"), &pending, true).unwrap();

        let mut incomplete = base_manifest.clone();
        incomplete.required_runtime_files.push(crate::updater::RequiredRuntimeFile {
            path: "resources/config/required.json".into(), min_bytes: 5,
        });
        atomic_write_json(&stage_dir.join("envelope.json"), &sign_manifest(UPDATE_DOMAIN, &incomplete), false).unwrap();
        assert!(apply_verified_stage(&ctx, "0.6.0", &pub_pem).unwrap_err().to_string().contains("依赖缺失"));
        atomic_write_json(&stage_dir.join("envelope.json"), &env, false).unwrap();

        // Simulate a locked obsolete file after both an EXE and config are installed.
        // Rollback must restore both originals and leave the verified stage retryable.
        use std::os::windows::fs::OpenOptionsExt;
        let lock = std::fs::OpenOptions::new().read(true).share_mode(1)
            .open(prod.join("resources/config/obsolete.json")).unwrap();
        let failure = apply_verified_stage(&ctx, "0.6.0", &pub_pem).unwrap_err();
        assert!(!failure.to_string().contains("未能还原"), "{failure}");
        assert_eq!(std::fs::read(prod.join("燕云 Logs.exe")).unwrap(), b"OLD_RUST_EXE_V060");
        assert_eq!(std::fs::read(prod.join("resources/config/test.json")).unwrap(), br#"{"v":1}"#);
        assert!(prod.join("resources/config/obsolete.json").exists());
        assert!(ctx.updates_root.join("pending-ready.json").exists());
        drop(lock);
        std::fs::write(stage_dir.join("unrelated.txt"), b"keep").unwrap();

        let applied = apply_verified_stage(&ctx, "0.6.0", &pub_pem)
            .unwrap()
            .expect("applied update");
        assert_eq!(std::fs::read(stage_dir.join("unrelated.txt")).unwrap(), b"keep");
        assert!(!stage_dir.join("files").exists());
        assert_eq!(applied.version, "0.6.1");
        assert!(applied.binaries_updated);
        assert_eq!(applied.changed_files, 2);
        assert_eq!(applied.removed_files, 1);
        assert_eq!(std::fs::read(prod.join("燕云 Logs.exe")).unwrap(), new_exe);
        assert_eq!(
            std::fs::read(prod.join("resources/config/test.json")).unwrap(),
            new_cfg
        );
        assert!(!prod.join("resources/config/obsolete.json").exists());

        // Verify .old-<pid> renamed binary exists and gets cleaned cleanly on next boot!
        let old_exe = prod.join(format!("燕云 Logs.exe.old-{}", std::process::id()));
        assert!(old_exe.is_file());
        assert_eq!(std::fs::read(&old_exe).unwrap(), b"OLD_RUST_EXE_V060");
        let unrelated = prod.join("燕云 Logs.exe.old-notes");
        std::fs::write(&unrelated, b"unrelated").unwrap();
        assert_eq!(cleanup_stale_old_binaries(&prod), 1);
        assert!(unrelated.is_file());
        assert!(!old_exe.exists());

        // 4. Tampered staged binary MUST fail before touching product files!
        let stage_dir_2 = ctx.updates_root.join("stage-0.6.2");
        let new_exe_v062 = b"NEW_RUST_EXE_V062_DIFFERENT_TARGET";
        let mut m2 = base_manifest.clone();
        m2.version = "0.6.2".to_string();
        m2.files[0].bytes = new_exe_v062.len() as u64;
        m2.files[0].sha256 = sha256_hex(new_exe_v062);
        m2.removed_paths.clear();
        let env2 = sign_manifest(UPDATE_DOMAIN, &m2);
        std::fs::create_dir_all(stage_dir_2.join("files/resources/config")).unwrap();
        atomic_write_json(&stage_dir_2.join("envelope.json"), &env2, false).unwrap();
        std::fs::write(stage_dir_2.join("files/燕云 Logs.exe"), b"TAMPERED_BYTES").unwrap();
        std::fs::write(stage_dir_2.join("files/resources/config/test.json"), new_cfg).unwrap();
        let pending2 = PendingReadyRecord {
            target_version: "0.6.2".to_string(),
            stage_dir: stage_dir_2.to_string_lossy().into_owned(),
            changed_files: 1,
            downloaded_bytes: 64,
            title: "tamper".into(),
            notes: Vec::new(),
            published_at: "2026-12-28T18:05:00Z".into(),
            full_download_url: None,
        };
        atomic_write_json(&ctx.updates_root.join("pending-ready.json"), &pending2, true).unwrap();
        assert!(apply_verified_stage(&ctx, "0.6.1", &pub_pem).is_err());
        // Original binary remains intact!
        assert_eq!(std::fs::read(prod.join("燕云 Logs.exe")).unwrap(), new_exe);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commander_023_session_files_and_capture_location_contract() {
        let tmp = std::env::temp_dir().join(format!("yysls-cmd-contract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let data = tmp.join("data");
        let sessions_root = tmp.join("custom-sessions");
        let session_dir = sessions_root.join("2026-12-28T10-00-00-123Z-4321");
        let resources = tmp.join("pkg").join("resources");
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::create_dir_all(&resources).unwrap();

        // 1. capture-location.json must emit schemaVersion=1 + roots array
        CaptureLocationConfig::save(&data, &sessions_root).unwrap();
        let loc_json = read_json_value(&data.join("capture-location.json")).unwrap();
        assert_eq!(loc_json["schemaVersion"], 1);
        assert!(loc_json["roots"].is_array());
        assert!(!loc_json["roots"].as_array().unwrap().is_empty());

        // 2. Write Commander 0.2.3 anchor + session.private.json + manifest.json
        let rc4_s: [u8; 256] = core::array::from_fn(|i| i as u8);
        let flow = json!({
            "clientAddress": "10.0.0.2",
            "clientPort": 54321,
            "serverAddress": "1.2.3.4",
            "serverPort": 20001
        });
        let written = write_commander_session_files(&CommanderSessionSpec {
            session_dir: &session_dir,
            data_root: &data,
            resources_root: &resources,
            pid: 4321,
            process_start_utc: "2026-12-28T09:00:00.000Z",
            process_path: &tmp.join("yysls.exe"),
            client_build_sha256: &"a".repeat(64),
            game_data_manifest_sha256: Some(&"b".repeat(64)),
            transport: "tcp",
            flow: flow.clone(),
            capture_interface: r"\Device\NPF_{TEST}",
            server_encrypted_origin: 1000,
            kcp_meta: None,
            rc4_i: 5,
            rc4_j: 9,
            rc4_s: &rc4_s,
            anchor_records: 8,
            buff_schema_evidence: vec![],
            property_schema_profile: json!({
                "id": "cn-test",
                "count": 11180,
                "file": "config/schema-index-cn-test.json",
                "sha256": "c".repeat(64),
                "clientBuildSha256": "a".repeat(64),
                "gameDataSha256": "b".repeat(64),
                "legacyReplayFallback": false
            }),
            decoder_envelope: None,
            remote_verified_schema_bytes: None,
        })
        .unwrap();

        assert_eq!(written.session_id.len(), 24);
        let cfg = read_json_value(&session_dir.join("session.private.json")).unwrap();
        let man = read_json_value(&session_dir.join("capture/manifest.json")).unwrap();
        assert_eq!(man["sessionId"], written.session_id);
        assert_eq!(man["configSha256"], written.config_sha256);
        assert_eq!(man["initialStateSha256"], written.initial_state_sha256);
        assert_eq!(cfg["cipherStateKind"], "validated-midstream");
        let rep = read_json_value(&session_dir.join("initialization/cipher-anchor-report.json")).unwrap();
        assert_eq!(rep["unique"], true);
        assert_eq!(rep["roundTrip"], true);
        assert_eq!(rep["anchor"]["records"], 8);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

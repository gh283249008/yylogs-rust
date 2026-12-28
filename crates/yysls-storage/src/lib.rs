pub mod http_win;
pub mod ledger;
pub mod preparser;
pub mod session_scan;
pub mod updater;
pub mod upload_client;
pub mod yylogs_pkg;

pub use ledger::{
    atomic_write_json, compute_battle_id, now_iso, read_json_value, BattleArchive,
    CaptureLocationConfig, IdentityCache, JsonlWriter, ServiceStatus, SessionLedger,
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
    apply_verified_stage, check_and_stage_update, compute_local_diff, is_allowed_update_path,
    verify_update_envelope, InstallContext, UpdateEnvelope, UpdateManifest, UpdateState,
};
pub use upload_client::{
    cleanup_after_completed_upload, is_pid_alive, is_session_active_in_collector,
    lookup_package_lineage, record_package_lineage, CleanupOutcome, ServerImportTask, UploadClient,
    UploadClientConfig, UploadComplete, UploadProgress, UploadUser, UploaderSettings,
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
                "damageFlags": 0,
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

            // Also verify scan_sessions discovers our synthetic session
            let scanned = scan_sessions(&tmp, &bundle.schema_profiles);
            assert_eq!(scanned.len(), 1);
            assert_eq!(scanned[0].battle_count, Some(1));
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn updater_path_whitelist_enforces_security_rules() {
        assert!(is_allowed_update_path("resources/app/package.json"));
        assert!(is_allowed_update_path("resources/config/rdps-simple-v1.json"));
        assert!(is_allowed_update_path("VERSION.txt"));
        assert!(!is_allowed_update_path("resources/app/evil.exe"));
        assert!(!is_allowed_update_path("resources/app/secret.private.json"));
        assert!(!is_allowed_update_path("../escape.txt"));
        assert!(!is_allowed_update_path("resources/runtime/python/python.exe"));
    }
}

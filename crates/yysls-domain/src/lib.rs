pub mod attribution_stream;
pub mod boss_hp;
pub mod buff_monitor;
pub mod combat_model;
pub mod effects;
pub mod encounter_meta;
pub mod gap_reconstruct;
pub mod hit_credit;
pub mod kungfu;
pub mod personal_buffs;
pub mod recorded;
pub mod resistance;

#[cfg(test)]
mod tests {
    use crate::boss_hp::{BossHpFeed, BossHpMarker, normalize_markers};
    use crate::buff_monitor::{
        build_monitor_definitions, BuffMonitorFeed, MonitorSelectionItem,
    };
    use crate::hit_credit::{simple_hit_credit, HitCreditInput};
    use crate::personal_buffs::{ActiveBuffEffect, ActorAttributes, PersonalBuffEngine};
    use crate::resistance::physical_resistance_multiplier;
    use serde_json::json;
    use yysls_config::AppConfigBundle;

    #[test]
    fn resistance_curve_matches_three_piecewise_branches() {
        assert!((physical_resistance_multiplier(-40.0).unwrap() - 1.2).abs() < 1e-12);
        assert!((physical_resistance_multiplier(30.0).unwrap() - 0.7).abs() < 1e-12);
        assert!((physical_resistance_multiplier(100.0).unwrap() - 0.2).abs() < 1e-12);
    }

    fn resolve_test_resources() -> Option<std::path::PathBuf> {
        if let Ok(env_dir) = std::env::var("YYSLS_RESOURCES_ROOT") {
            let p = std::path::PathBuf::from(env_dir);
            if p.join("config/rdps-simple-v1.json").is_file() {
                return Some(p);
            }
        }
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for cand in [
            manifest_dir.join("../../resources"),
            manifest_dir.join("../../../release/YyslsLogs-0.5.12-public/resources"),
        ] {
            if cand.join("config/rdps-simple-v1.json").is_file() {
                return Some(cand);
            }
        }
        None
    }

    #[test]
    fn simple_hit_credit_conserves_damage_on_legacy_and_v49() {
        let Some(root_buf) = resolve_test_resources() else {
            return;
        };
        let root = root_buf.as_path();
        let cfg = AppConfigBundle::load(root).unwrap();
        assert!((cfg.baseline.profile.physical_penetration - 63.78).abs() < 1e-9);
        assert!((cfg.baseline.profile.attribute_penetration - 30.0).abs() < 1e-9);

        let engine_v49 = PersonalBuffEngine::from_raw(cfg.rdps_v49.personal_buffs_raw.clone());
        // Test 霖 (+10% SUM damage buff) from teammate provider on 10,000 damage hit
        let mut lin_buff_no = None;
        for (k, r) in &cfg.rdps_v49.policy.rules {
            if r.pool.as_deref() == Some("damage") && r.rate == Some(0.1) && r.holder == "source" {
                lin_buff_no = k.parse::<i64>().ok();
                break;
            }
        }
        let lin_no = lin_buff_no.expect("find +10% damage rule");
        let input = HitCreditInput {
            game_data_manifest_sha: Some(Some(cfg.rdps_route.manifest_sha256.clone())),
            target_state_known: true,
            amount: 11_000.0,
            source_actor_hash: "player_a".into(),
            target_actor_hash: Some("boss_1".into()),
            effects: vec![ActiveBuffEffect {
                buff_no: lin_no,
                level: Some(1),
                charge_level: Some(1),
                buff_instance_hash: Some("inst1".into()),
                source_actor_hash: Some("healer_b".into()),
                target_actor_hash: "player_a".into(),
                resource_change_success: Some(true),
                ambiguous_stack_owner: false,
                expires_ms: f64::MAX,
                raw_start_timestamp: Some(100.0),
                duration: Some(120.0),
                duration_seconds: Some(12.0),
                initial: false,
                kind: "apply_candidate".into(),
                transport_record_ordinal: Some(10),
                chain_providers: None,
                stack_parts: None,
            }],
            target_attributes: ActorAttributes::default(),
            source_attributes: ActorAttributes::default(),
            source_absent_buffs: Vec::new(),
            current_kungfu: None,
            target_weak: Some(false),
            personal_damage_bonus: Some(0.0),
            conditional_damage_eligible: Some(true),
            raw_calcpoint_id: None,
            raw_skill_id: None,
            encounter_school: None,
            schema_preset: Some(10012),
            damage_flags: None,
            observed_at: Some("2026-12-28T00:00:01Z".into()),
            transport_record_ordinal: Some(11),
            sequence: Some(1),
        };
        let res = simple_hit_credit(&cfg.rdps_v49, &cfg.baseline, &engine_v49, &input).unwrap();
        // With 10% external damage and 0 personal bonus: gain = 11000 * (1 - 1/1.1) = 1000.0
        assert!((res.gain - 1000.0).abs() < 1e-6, "got gain={}", res.gain);
        assert_eq!(res.credit.len(), 1);
        assert_eq!(res.credit[0].provider_id, "healer_b");
        assert!((res.conservation_error).abs() < 1e-9);
    }

    #[test]
    fn buff_monitor_cooldown_estimate_and_boss_qi_extension() {
        let Some(root_buf) = resolve_test_resources() else {
            return;
        };
        let root = root_buf.as_path();
        let cfg = AppConfigBundle::load(root).unwrap();
        // Test 四时无常 cooldown estimate (30s) when trigger buff fires
        let cd_rule = &cfg.overlay_buffs.cooldown_estimates[0];
        let defs = build_monitor_definitions(
            &[MonitorSelectionItem {
                key: cd_rule.id.to_string(),
                target: "self".into(),
            }],
            &cfg.overlay_buffs,
            &cfg.monitor_buff_names,
            Some(&cfg.rdps_v49_display),
            true,
        )
        .unwrap();
        let mut feed = BuffMonitorFeed::new(defs, cfg.overlay_buffs.cooldown_estimates.clone());
        feed.consume(
            &json!({
                "kind": "monitor_identity",
                "targetActorHash": "self_hash",
                "identityBasis": "buffs_data.oc_buffs"
            }),
            Some("sess1"),
            10_000.0,
        );
        feed.consume(
            &json!({
                "kind": "apply_candidate",
                "bag": "oc_buffs",
                "targetActorHash": "self_hash",
                "sourceActorHash": "self_hash",
                "buffInstanceHash": "inst_cd",
                "buffNo": cd_rule.trigger_buff_ids[0],
                "initial": false,
                "rawStartTimestamp": 12345.0,
                "durationSeconds": 10.0,
                "observedAt": "2026-12-28T00:00:10.000Z"
            }),
            Some("sess1"),
            10_000.0,
        );
        let t_check = chrono::DateTime::parse_from_rfc3339("2026-12-28T00:00:15.000Z")
            .unwrap()
            .timestamp_millis() as f64;
        let snap = feed.poll(false, t_check);
        assert_eq!(snap.buffs.len(), 1);
        assert!(snap.buffs[0].estimated);
        assert!((snap.buffs[0].remaining_seconds.unwrap() - 25.0).abs() < 0.01);

        // Test Boss HP markers normalization
        let ms = normalize_markers(vec![
            BossHpMarker {
                id: "m1".into(),
                percent: 50.04,
            },
            BossHpMarker {
                id: "m2".into(),
                percent: 80.16,
            },
        ])
        .unwrap();
        assert_eq!(ms[0].percent, 80.2);
        assert_eq!(ms[1].percent, 50.0);

        // Test BossQi weak extension
        let mut hp_feed = BossHpFeed::new(cfg.encounter_display_names.boss_qi.clone());
        hp_feed.consume_encounter(
            &json!({
                "kind": "boss-battle-state",
                "active": true,
                "spaceHash": "sp1",
                "transportRecordOrdinal": 1,
                "identityContext": {
                    "spaceHash": "sp1",
                    "dungeonSid": 1,
                    "dungeonGameId": 1,
                    "preset": 10012,
                    "npcs": [{"actorHash": "boss_a", "entityClass": "Npc", "dungeonSerialId": 1}]
                }
            }),
            Some("sess1"),
        );
        hp_feed.consume_attribute(
            &json!({
                "status": "decoded-observation",
                "targetActorHash": "boss_a",
                "targetClass": "Npc",
                "attribute": "HP_MAX",
                "value": 1_000_000.0,
                "transportRecordOrdinal": 2
            }),
            Some("sess1"),
        );
        hp_feed.consume_attribute(
            &json!({
                "status": "decoded-observation",
                "targetActorHash": "boss_a",
                "targetClass": "Npc",
                "attribute": "HP",
                "value": 750_000.0,
                "transportRecordOrdinal": 3
            }),
            Some("sess1"),
        );
        let hp_snap = hp_feed.poll(
            false,
            None,
            None,
            &cfg.scoped_catalog,
            &cfg.encounter_display_names,
            &cfg.schema_profiles,
            t_check,
        );
        assert!(hp_snap.active);
        assert!((hp_snap.percent.unwrap() - 75.0).abs() < 1e-6);
    }
}

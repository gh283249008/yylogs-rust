//! Synthetic fixtures for attribution indexing, frozen state and ordering.
use super::*;
use yysls_config::rdps_policy::KungfuAttributeChannelsConfig;

#[test]
fn indexed_targets_match_the_full_scan_on_both_clocks() {
    for times in [[1., 2., 2., 4.], [3., 2., 4., 1.]] {
        for records in [
            [Some(1), Some(2), Some(2), Some(4)],
            [Some(3), Some(1), Some(2), Some(4)],
            [Some(3), None, Some(1), None],
            [None; 4],
        ] {
            for targets in [["a", "a", "a", "a"], ["a", "a", "b", "a"]] {
                let mut index = ActorHits::with_capacity(4);
                for i in 0..4 {
                    index.push(SimpleHitRef {
                        amount: 1.0,
                        timestamp_ms: times[i],
                        transport_record_ordinal: records[i],
                    }, targets[i]);
                }
                for start in 0..=4 {
                    for end in 0..=4 {
                        for record in [None, Some(0), Some(1), Some(2), Some(4)] {
                            let found: HashSet<_> = (0..4)
                                .filter(|&i| times[i] > start as f64
                                    && at_or_before(times[i], records[i], end as f64, record))
                                .map(|i| targets[i])
                                .collect();
                            let expected = (found.len() == 1).then(|| *found.iter().next().unwrap());
                            assert_eq!(index.unique_target(start as f64, end as f64, record), expected);
                        }
                    }
                }
            }
        }
    }
}

fn actor(id: &str) -> ActorAttributionRow {
    ActorAttributionRow {
        id: id.into(), damage: 0., observed_damage: 0., external_gain: 0., external_given: 0.,
        reconstructed_damage: 0., reconstructed_gain: 0., reconstructed_given: 0.,
        unreconstructed_damage: 0.,
    }
}

#[test]
fn repeated_school_inputs_resolve_once_per_snapshot_including_unknowns() {
    let cfg: KungfuAttributeChannelsConfig = serde_json::from_value(json!({
        "newSchoolId": 2, "placeholderKungfuIds": [99],
        "bySkill": {
            "10":{"kungfuIds":[99,1,1]}, "11":{"kungfuIds":[3]},
            "12":{"kungfuIds":[1,2]}, "13":{"kungfuIds":[99]},
            "14":{"kungfuIds":[1,3]}, "15":{"kungfuIds":[1,4]}
        },
        "byCalcpoint":{"20":{"kungfuIds":[2]}},
        "byKungfu":{
            "1":{"channel":"A","attributeName":"a","liupaiId":1},
            "2":{"channel":"B","attributeName":"b","liupaiId":2},
            "3":{"channel":"A","attributeName":"c","liupaiId":1},
            "4":{"channel":"A","attributeName":"a","liupaiId":4}
        },
        "byLiupai":{
            "1":{"liupaiId":1,"liupaiName":"first","channel":"A"},
            "2":{"liupaiId":2,"liupaiName":"second","channel":"B"}
        }
    })).unwrap();
    let first = (Some(10), None, None);
    let latest = (Some(11), None, None);
    let shared = (Some(12), Some(20), None);
    let unknown = (Some(13), None, Some(1));
    let resolve = |v49, key: SchoolInput| {
        resolve_encounter_school(&cfg, v49, key.0, key.1, key.2)
    };
    assert!(resolve(false, shared).is_none());
    assert_eq!(resolve(true, shared).unwrap().liupai_id, 2);
    assert!(resolve(true, unknown).is_none());
    assert_eq!(resolve(true, (Some(14), None, None)).unwrap().kungfu_ids, vec![1, 3]);
    assert!(resolve(true, (Some(15), None, None)).is_none());

    let mut choices = SchoolChoices::default();
    let mut calls = 0;
    for _ in 0..1_000 {
        for actor in 0..3 {
            for key in [first, unknown, latest] {
                choices.observe(actor, key, || {
                    calls += 1;
                    resolve(true, key)
                });
            }
        }
    }
    assert_eq!(calls, 3);
    choices.observe(1, shared, || resolve(true, shared));
    choices.observe(1, latest, || panic!("conflict must persist"));
    let actors = [actor("a"), actor("b"), actor("c")];
    let mut issues = BTreeMap::new();
    let schools = choices.finish(&actors, &mut issues);
    assert_eq!(schools.len(), 2);
    assert_eq!(schools["a"].kungfu_ids, vec![3]);
    assert_eq!(schools["c"], schools["a"]);
    assert_eq!(issues["conflicting_encounter_school:b"], 1);
    let mut legacy = SchoolChoices::default();
    legacy.observe(0, shared, || resolve(false, shared));
    assert!(legacy.finish(&actors, &mut BTreeMap::new()).is_empty());
}

#[test]
fn transfer_aggregation_keeps_first_name_and_exact_addition_order() {
    let mut transfers = BTreeMap::new();
    let mut key = String::new();
    let mut entry = CreditEntry {
        provider_id: "a".into(), beneficiary_id: "b".into(), rule_id: "7".into(),
        name: "first".into(), effect_id: None, pool_id: "damage".into(), weight: 1.0,
        credited_damage: 1e16, stage: None, estimate_basis: None,
    };
    let mut expected = entry.credited_damage;
    add_transfer(&mut transfers, &mut key, &entry, false);
    entry.name = "later".into();
    for amount in [1., 1., 2., 0.1] {
        entry.credited_damage = amount;
        expected += amount;
        add_transfer(&mut transfers, &mut key, &entry, false);
    }
    add_transfer(&mut transfers, &mut key, &entry, true);
    assert_eq!(transfers.len(), 2);
    assert_eq!(transfers["a:b:7"].name, "first");
    assert_eq!(transfers["a:b:7"].credited_damage.to_bits(), expected.to_bits());
    assert_eq!(transfers["reconstructed:a:b:7"].name, "later");
    assert!(transfers["reconstructed:a:b:7"].reconstructed);
}

#[test]
fn hits_and_counter_jumps_share_state_until_the_next_write() {
    let cfg = yysls_config::AppConfigBundle::load(
        &crate::tests::resolve_test_resources().expect("missing rule bundle"),
    ).unwrap();
    let bundle = &cfg.rdps_v49;
    let engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
    let mut stream = SimpleRdpsStream::new("replay".into(), "fixture".into(), None, bundle);
    stream.observe_encounter(&json!({
        "kind":"boss-battle-state", "active":true, "previousActive":false, "stateChanged":true,
        "spaceHash":"fixture", "observedAt":"2026-01-01T00:00:00Z"
    }));
    stream.npcs.insert("boss".into());
    let hp = |n| json!({
        "status":"decoded-observation", "targetActorHash":"attacker", "attribute":"HP", "value":n,
    });
    let buff = |source: &str| json!({
        "kind":"apply_candidate", "observedAt":"2026-01-01T00:00:01Z", "buffNo":404017,
        "buffInstanceHash":"buff", "targetActorHash":"boss", "sourceActorHash":source,
        "durationSeconds":30, "duration":300, "rawStartTimestamp":10, "level":1, "charge_level":1,
    });
    let hit = |s: &mut SimpleRdpsStream, ord: u64| s.observe_damage(
        "attacker", "boss", 116.0, None, Some(2020420101), Some(0), None,
        "2026-01-01T00:00:02Z", Some(ord), "synthetic", None, Some(ord),
        bundle, &cfg.baseline, &engine,
    ).unwrap();
    let presets = cfg.schema_profiles.valid_presets();
    let counter = |record, damage| CumulativeCounterSnapshot {
        observed_at: "2026-01-01T00:00:03Z".into(), transport_record_ordinal: Some(record),
        npc_no: 1, time_cost_seconds: 3.0,
        actors: [("support", 0.0), ("attacker", damage)].into_iter()
            .map(|(id, damage)| CumulativeCounterActor {
                id_hash: id.into(), damage, heal: 0., absorb_dmg: 0.,
            }).collect(),
    };
    stream.observe_attribute(&hp(100));
    stream.observe_buff(&buff("support"), bundle, &engine);
    let first = hit(&mut stream, 1);
    for ord in 2..=128 {
        let next = hit(&mut stream, ord);
        assert!(Arc::ptr_eq(&first.hit_input.effects[0], &next.hit_input.effects[0]));
        assert!(Arc::ptr_eq(&first.hit_input.source_attributes, &next.hit_input.source_attributes));
    }
    // A partially confirmed counter defers the tail without losing the stored hits.
    stream.observe_statistic(&counter(128, 116.0 * 64.), &cfg.scoped_catalog, &presets);
    let partial = stream.snapshot(bundle, &cfg.baseline, &engine);
    assert_eq!((partial.hits, partial.deferred_hits), (64, 64));
    stream.observe_statistic(&counter(129, 116.0 * 128.), &cfg.scoped_catalog, &presets);
    stream.observe_statistic(&counter(130, 1.), &cfg.scoped_catalog, &presets);
    let full = stream.snapshot(bundle, &cfg.baseline, &engine);
    assert_eq!((full.hits, full.deferred_hits), (128, 0));
    assert_eq!(full.actors[0].id, "attacker");
    assert_eq!(full.total_given.to_bits(), full.total_taken.to_bits());
    assert_eq!(json!(full), json!(stream.snapshot(bundle, &cfg.baseline, &engine)));

    stream.observe_attribute(&hp(60));
    stream.observe_buff(&buff("other"), bundle, &engine);
    let later = hit(&mut stream, 131);
    assert_eq!(later.hit_input.source_attributes.current_hp, Some(60.));
    assert_eq!(later.hit_input.effects[0].source_actor_hash.as_deref(), Some("other"));
    let history = &stream.current.as_ref().unwrap().stat_history;
    assert_eq!(history.len(), 2);
    for tick in history {
        let jump = tick.jump.as_ref().unwrap();
        assert!(Arc::ptr_eq(&jump.effects[0], &first.hit_input.effects[0]));
        assert!(Arc::ptr_eq(&jump.attributes["attacker"], &first.hit_input.source_attributes));
        assert_eq!(jump.attributes["attacker"].current_hp, Some(100.));
        assert_eq!(jump.effects[0].source_actor_hash.as_deref(), Some("support"));
    }
}

// Exercise the same per-hit and cumulative-counter reducers as the live collector.
// No network capture, clock sleeps, disk recording or desktop is involved.
fn rolling_workload(seconds: usize) -> (String, std::time::Duration) {
    use sha2::{Digest, Sha256};
    let cfg = yysls_config::AppConfigBundle::load(
        &crate::tests::resolve_test_resources().expect("missing rule bundle"),
    )
    .unwrap();
    let bundle = &cfg.rdps_v49;
    let engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
    let presets = cfg.schema_profiles.valid_presets();
    let manifest = cfg.rdps_route.manifest_sha256.clone();
    let mut s = SimpleRdpsStream::new("live".into(), "synthetic".into(), Some(Some(manifest)), bundle);
    s.observe_encounter(&json!({
        "kind":"boss-battle-state","active":true,"previousActive":false,"stateChanged":true,
        "spaceHash":"test","observedAt":"2026-01-01T00:00:00Z"
    }));
    s.npcs.insert("boss".into());
    let mut actors: Vec<_> = (0..10)
        .map(|id| CumulativeCounterActor {
            id_hash: format!("member-{id}"),
            damage: 0.,
            heal: 0.,
            absorb_dmg: 0.,
        })
        .collect();
    let context = bundle.policy.rules["404017"].attacker_buff.unwrap();
    for (target, source, no) in actors
        .iter()
        .map(|a| (a.id_hash.as_str(), a.id_hash.as_str(), context))
        .chain(std::iter::once(("boss", "member-0", 404017)))
    {
        s.observe_buff(
            &json!({
                "kind":"apply_candidate","observedAt":"2026-01-01T00:00:01Z","buffNo":no,
                "buffInstanceHash":"active","targetActorHash":target,"sourceActorHash":source,
                "durationSeconds":600,"duration":6000,"rawStartTimestamp":10,"level":1,"charge_level":1
            }),
            bundle,
            &engine,
        );
    }
    let mut ordinal = 0;
    let mut digest = Sha256::new();
    let mut snapshot_time = std::time::Duration::ZERO;
    for second in 1..=seconds {
        let t = second + 1;
        let at = format!("2026-01-01T00:{:02}:{:02}Z", t / 60, t % 60);
        for skill in 0..8 {
            for actor in &mut actors {
                ordinal += 1;
                let damage = 116.0 + f64::from(skill);
                let h = s.observe_damage(
                    &actor.id_hash,
                    "boss",
                    damage,
                    None,
                    Some(2020420101),
                    Some(0),
                    None,
                    &at,
                    Some(ordinal),
                    "synthetic",
                    None,
                    Some(ordinal),
                    bundle,
                    &cfg.baseline,
                    &engine,
                );
                assert!(h.is_some());
                actor.damage += damage;
            }
        }
        ordinal += 1;
        s.observe_statistic(
            &CumulativeCounterSnapshot {
                observed_at: at,
                transport_record_ordinal: Some(ordinal),
                npc_no: 1,
                time_cost_seconds: t as f64,
                actors: actors.clone(),
            },
            &cfg.scoped_catalog,
            &presets,
        );
        let start = std::time::Instant::now();
        let result = s.snapshot(bundle, &cfg.baseline, &engine);
        snapshot_time += start.elapsed();
        assert_eq!(result.status, "estimated");
        assert_eq!(result.hits, second * 80);
        assert_eq!(result.deferred_hits, 0);
        assert_eq!(result.actors.len(), 10);
        assert!(result.total_given > 0. && !result.transfers.is_empty());
        let record = serde_json::to_value(result).unwrap();
        digest.update(serde_json::to_vec(&record).unwrap());
    }
    (hex::encode(digest.finalize()), snapshot_time)
}

#[test]
fn ten_members_receive_cumulative_credit() {
    rolling_workload(6);
}

#[test]
fn five_minute_live_load() {
    let (digest, elapsed) = rolling_workload(300);
    println!(
        "members=10 seconds=300 hits=24000 snapshots=300 elapsedUs={} digest={digest}",
        elapsed.as_micros()
    );
}

#[test]
fn rolling_credits_match_full_scans_at_counter_and_identity_edges() {
    let mut cfg = yysls_config::AppConfigBundle::load(
        &crate::tests::resolve_test_resources().expect("missing rule bundle"),
    )
    .unwrap();
    cfg.rdps_v49.kungfu_channels = serde_json::from_value(json!({
        "newSchoolId":2, "placeholderKungfuIds":[99],
        "bySkill":{"10":{"kungfuIds":[1]},"11":{"kungfuIds":[2]}},
        "byCalcpoint":{},
        "byKungfu":{
            "1":{"channel":"A","attributeName":"a","liupaiId":1},
            "2":{"channel":"B","attributeName":"b","liupaiId":2}
        },
        "byLiupai":{
            "1":{"liupaiId":1,"liupaiName":"first","channel":"A"},
            "2":{"liupaiId":2,"liupaiName":"second","channel":"B"}
        }
    }))
    .unwrap();
    let bundle = &cfg.rdps_v49;
    let presets = cfg.schema_profiles.valid_presets();
    let engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
    let at = |n| format!("2026-01-01T00:00:{n:02}Z");
    let mut s = SimpleRdpsStream::new("live".into(), "fixture".into(), None, bundle);
    let edge = |n, active: bool| {
        json!({
            "kind":"boss-battle-state","observedAt":at(n),"spaceHash":"area",
            "active":active,"previousActive":!active,"stateChanged":true
        })
    };
    s.observe_encounter(&edge(1, true));
    s.npcs.extend(["boss".to_string(), "other".to_string()]);
    let hit = |s: &mut SimpleRdpsStream, actor: &str, target: &str, skill, record, second| {
        s.observe_damage(
            actor,
            target,
            100.,
            skill,
            None,
            Some(0),
            None,
            &at(second),
            record,
            "fixture",
            None,
            Some(second as u64),
            bundle,
            &cfg.baseline,
            &engine,
        )
        .unwrap();
    };
    let check = |s: &mut SimpleRdpsStream, second, ordinal, a, b, with_other| {
        let mut actors = vec![("a", a), ("b", b)];
        if with_other {
            actors.push(("other", 0.));
        }
        s.observe_statistic(
            &CumulativeCounterSnapshot {
                observed_at: at(second),
                transport_record_ordinal: ordinal,
                npc_no: 1,
                time_cost_seconds: second as f64,
                actors: actors
                    .into_iter()
                    .map(|(id, damage)| CumulativeCounterActor {
                        id_hash: id.into(),
                        damage,
                        heal: 0.,
                        absorb_dmg: 0.,
                    })
                    .collect(),
            },
            &cfg.scoped_catalog,
            &presets,
        );
        let cur = s.current.clone();
        let rolling = s.snapshot(bundle, &cfg.baseline, &engine);
        let prefix = s.prefix.take();
        let updated = std::mem::replace(&mut s.current, cur);
        let full = s.snapshot(bundle, &cfg.baseline, &engine);
        s.current = updated;
        s.prefix = prefix;
        assert_eq!(rolling.status, "estimated");
        assert_eq!(json!(rolling), json!(full), "counter {second}");
        rolling
    };
    hit(&mut s, "a", "boss", None, Some(1), 2);
    hit(&mut s, "b", "boss", None, Some(7), 3);
    hit(&mut s, "a", "boss", None, Some(3), 4);
    // A hit beyond the ordinal cutoff in the middle must not hide later arrivals.
    assert_eq!(check(&mut s, 5, Some(5), 200., 0., false).hits, 2);
    assert_eq!(s.prefix.as_ref().unwrap().through, 1);
    assert_eq!(check(&mut s, 6, Some(7), 200., 0., false).deferred_hits, 1);
    assert_eq!(s.prefix.as_ref().unwrap().through, 1);
    assert_eq!(check(&mut s, 7, Some(8), 200., 100., false).hits, 3);
    assert_eq!(s.prefix.as_ref().unwrap().through, 3);
    hit(&mut s, "a", "boss", Some(10), Some(9), 8);
    assert_eq!(
        check(&mut s, 9, Some(10), 300., 100., false).encounter_schools["a"].liupai_id,
        1
    );
    hit(&mut s, "a", "boss", Some(11), Some(11), 10);
    let conflict = check(&mut s, 11, Some(12), 400., 100., false);
    assert!(!conflict.encounter_schools.contains_key("a"));
    assert!(conflict
        .reasons
        .iter()
        .any(|r| r.contains("conflicting_encounter_school:a")));
    hit(&mut s, "a", "other", None, Some(13), 12);
    assert_eq!(check(&mut s, 13, Some(14), 500., 100., false).hits, 6);
    // The target joins the roster. All earlier target decisions must be revisited.
    assert_eq!(check(&mut s, 14, Some(15), 500., 100., true).hits, 5);
    hit(&mut s, "b", "boss", None, None, 19);
    check(&mut s, 15, Some(16), 500., 200., true);
    check(&mut s, 19, None, 500., 200., true);
    assert!(s.prefix.is_none());
    check(&mut s, 20, Some(17), 500., 200., true);
    assert!(s.prefix.is_some());
    s.observe_encounter(&edge(21, false));
    check(&mut s, 22, Some(18), 500., 200., true);
    assert!(s.prefix.is_none());
    s.observe_encounter(&edge(23, true));
    hit(&mut s, "a", "boss", None, Some(19), 24);
    assert_eq!(check(&mut s, 25, Some(20), 100., 0., false).hits, 1);
    assert!(s.prefix.is_some());
    s.mark_gap();
    check(&mut s, 26, Some(21), 100., 0., false);
    assert!(s.prefix.is_none());
}

#[test]
fn revised_missing_damage_and_targets_do_not_reuse_prior_gap_credit() {
    use crate::gap_reconstruct::ReconstructedGapResult;
    let mut gaps = live_prefix::SavedGaps::default();
    let result = ReconstructedGapResult {
        gain: 3.,
        credit: vec![],
        issues: vec!["fixture".into()],
        buff_changed_in_interval: true,
        interval_start_ms: Some(0.),
        buff_snapshot_at_ms: 1000.,
    };
    for tick in 0..5 {
        let issues = gaps.remember(4, (0, tick), Some("boss"), 25., result.clone());
        assert_eq!(issues, ["fixture"]);
    }
    assert!(gaps.take((0, 0), Some("boss"), 25. - 1e-8).is_none());
    assert!(gaps.take((0, 1), None, 25.).is_none());
    assert!(gaps.take((0, 2), Some("other"), 25.).is_none());
    assert_eq!(gaps.take((0, 3), Some("boss"), 25.).unwrap().gain, 3.);
    assert!(gaps.take((0, 4), Some("boss"), 25.).is_none());
    gaps.remember(1, (0, 5), None, 25., result);
    assert!(gaps.take((1, 5), None, 25.).is_none());
}

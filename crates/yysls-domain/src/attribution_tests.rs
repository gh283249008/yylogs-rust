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

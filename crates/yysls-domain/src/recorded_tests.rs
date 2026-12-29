//! Small synthetic pulls. No captures, real identities or accounts are needed.
use super::*;
use crate::attribution_stream::{CumulativeCounterActor, CumulativeCounterSnapshot};
use crate::hit_credit::{simple_hit_credit, HitCreditInput};
use crate::personal_buffs::ActorAttributes;
use std::sync::Arc;
use yysls_config::AppConfigBundle;

const START: &str = "2026-01-01T00:00:01Z";
const END: &str = "2026-01-01T00:00:05Z";

fn policy(delay: i64) -> RecordedDamagePolicy {
    serde_json::from_value(json!({
        "id":"fixture", "enabled":true, "allowMissingIndependentDetail":true,
        "name":"example", "buffNo":18, "prerequisiteBuffNo":19, "rate":0.2,
        "maxGapDelayMs":delay, "maxWindows":16,
        "models":{"20":{"name":"direct", "skillId":"7", "ratio":0.5, "calcpointIds":[42]}},
        "wholeSource":{"enabled":true, "skillIds":["7"], "retainObservedExcluded":true},
        "partition":{"enabled":true, "maxExcludedHits":8}
    })).unwrap()
}

fn update(id: i64, record: u64, kind: &str, source: &str) -> JsonValue {
    json!({"buffNo":id, "kind":kind, "sourceActorHash":source, "targetActorHash":"target",
        "buffInstanceHash":format!("b{id}"), "bag":"one", "durationSeconds":12, "duration":120,
        "observedAt":format!("2026-01-01T00:00:0{}Z",record / 10),
        "transportRecordOrdinal":record, "sequence":record, "rawStartTimestamp":10})
}

fn detail() -> JsonValue {
    json!({"kind":"server-detailed-settlement", "encounterContext":{"startObservedAt":START},
        "observedAt":END, "transportRecordOrdinal":49, "actors":[{
            "actorHash":"dealer",
            "targets":[{"targetActorHash":"target","categories":{"damage":{
                "skills":[{"skillId":"7","amount":60}]}}}],
            "ownSkillDetails":{"targets":[{"targetActorHash":"target","categories":{
                "damage":[{"skillId":"7", "count":1, "min":60, "max":60}]}}]}
        }]})
}

fn counter(time: &str, record: u64, damage: f64) -> CumulativeCounterSnapshot {
    CumulativeCounterSnapshot {
        observed_at: time.into(), transport_record_ordinal: Some(record), npc_no: 1,
        time_cost_seconds: 4.0, actors: [("dealer", damage), ("provider", 0.0)].into_iter()
            .map(|(id, damage)| CumulativeCounterActor {
                id_hash: id.into(), damage, heal: 0.0, absorb_dmg: 0.0,
            }).collect(),
    }
}

struct Fixture {
    cfg: AppConfigBundle,
    engine: PersonalBuffEngine,
    stream: SimpleRdpsStream,
    tracker: RecordedDamageTracker,
}

impl Fixture {
    fn new(delay: i64, excluded_target: Option<&str>) -> Self {
        let root = crate::tests::resolve_test_resources().expect("missing rDPS resources");
        let cfg = AppConfigBundle::load(&root).unwrap();
        let bundle = &cfg.rdps_legacy;
        let engine = PersonalBuffEngine::from_raw(bundle.personal_buffs_raw.clone());
        let mut stream = SimpleRdpsStream::new("replay".into(), "saved".into(), None, bundle);
        let mut tracker = RecordedDamageTracker::new(Some(policy(delay)));
        stream.current = Some(ActivePull {
            token: Arc::new(()), start_observed_at: START.into(), start_ms: parse_rfc3339_ms(START).unwrap(),
            end_ms: None, space_hash: "zone".into(), schema_preset: None, hits: Vec::new(), npc_no: None,
            counters: None, stat_history: Vec::new(), transport_gaps: 0, history_incomplete: false, overflow: false,
        });
        let presets = cfg.schema_profiles.valid_presets();
        stream.observe_statistic(&counter(START, 10, 0.0), &cfg.scoped_catalog, &presets);
        tracker.observe_buff(&update(18, 15, "apply_candidate", "provider"));
        tracker.observe_buff(&update(19, 16, "apply_candidate", "provider"));
        tracker.observe_buff(&update(20, 20, "apply_candidate", "dealer"));
        let raw = HitCreditInput {
            game_data_manifest_sha: None, target_state_known: true, amount: 100.0,
            source_actor_hash: "dealer".into(), target_actor_hash: Some("target".into()), effects: vec![],
            target_attributes: ActorAttributes::default().into(), source_attributes: ActorAttributes::default().into(),
            source_absent_buffs: vec![], current_kungfu: None, target_weak: Some(false),
            personal_damage_bonus: Some(0.0), conditional_damage_eligible: Some(true),
            raw_calcpoint_id: Some(42), raw_skill_id: Some(1), encounter_school: None,
            schema_preset: None, damage_flags: None, observed_at: Some("2026-01-01T00:00:03Z".into()),
            transport_record_ordinal: Some(30), sequence: Some(1),
        };
        let result = simple_hit_credit(bundle, &cfg.baseline, &engine, &raw).unwrap();
        let hit = Arc::new(AdmittedHit {
            id: "h".into(), transport_record_ordinal: Some(30), timestamp_ms: parse_rfc3339_ms(
                raw.observed_at.as_deref().unwrap()).unwrap(),
            source_actor_hash: "dealer".into(), target_actor_hash: "target".into(),
            amount: 100.0, raw_skill_id: Some(1), raw_calcpoint_id: Some(42),
            hit_input: raw, context_issues: vec![], result, school_key: None,
        });
        stream.current.as_mut().unwrap().hits.push(hit);
        if let Some(target) = excluded_target {
            tracker.observe_damage(&stream, 1, "dealer", target, 10.0, None,
                "2026-01-01T00:00:03Z", Some(34), Some(2), &engine);
        }
        tracker.observe_buff(&update(20, 40, "remove_candidate", "dealer"));
        stream.current.as_mut().unwrap().end_ms = parse_rfc3339_ms(END);
        let damage = if excluded_target.is_some() { 170.0 } else { 160.0 };
        stream.observe_statistic(&counter(END, 50, damage), &cfg.scoped_catalog, &presets);
        Self { cfg, engine, stream, tracker }
    }

    fn report(&mut self, settlement: JsonValue) -> JsonValue {
        self.tracker.observe_settlement(settlement);
        let bundle = &self.cfg.rdps_legacy;
        let snap = self.stream.snapshot(bundle, &self.cfg.baseline, &self.engine);
        let applied = self.tracker.apply(&mut self.stream, snap, bundle, &self.cfg.baseline, &self.engine);
        assert_eq!(applied.hits, 1);
        assert!(close(applied.total_given, applied.total_taken));
        applied.to_record(bundle, &self.cfg.baseline, END, Some(0)).unwrap()
    }
}

#[test]
fn detail_count_extremes_and_missing_evidence_are_distinct() {
    let mut f = Fixture::new(2000, None);
    let good = f.report(detail());
    assert_eq!(good["coverage"]["recordedDamage"]["replaced"].as_array().unwrap().len(), 1);
    assert!(close(good["transfers"][0]["creditedDamage"].as_f64().unwrap(), 10.0));
    assert!(good["transfers"][0].get("estimateBasis").is_none());
    for field in ["min", "max", "count"] {
        let mut bad = detail();
        bad["actors"][0]["ownSkillDetails"]["targets"][0]["categories"]["damage"][0][field] = json!(2);
        let rejected = f.report(bad);
        assert_eq!(rejected["coverage"]["recordedDamage"]["rejected"][0]["reason"], "settlement-model-mismatch");
        assert!(rejected["transfers"].as_array().unwrap().is_empty());
    }
    let mut unknown = detail();
    unknown["actors"][0]["ownSkillDetails"] = JsonValue::Null;
    let estimated = f.report(unknown.clone());
    assert_eq!(estimated["coverage"]["recordedDamage"]["unverifiedReplacements"], 1);
    assert_eq!(estimated["transfers"][0]["estimateBasis"], settlement::MISSING_DETAIL);
    f.tracker.policy.as_mut().unwrap().allow_missing_independent_detail = false;
    assert!(f.report(unknown)["transfers"].as_array().unwrap().is_empty());
}

#[test]
fn mixed_interval_retains_only_a_proven_roster_hit() {
    let mut f = Fixture::new(2000, Some("dealer"));
    let result = f.report(detail());
    let part = &result["coverage"]["recordedDamage"]["replaced"][0]["partition"];
    assert_eq!(part["retainedAmount"], 10.0);
    assert_eq!(part["observedExcluded"][0]["record"], 34);
    assert_eq!(result["coverage"]["gapSeconds"][0]["missing"], 70.0);
    assert_eq!(result["coverage"]["gapSeconds"][0]["recordedDamage"], true);
    let mut other = Fixture::new(2000, Some("unknown"));
    assert!(other.report(detail())["transfers"].as_array().unwrap().is_empty());
}

#[test]
fn whole_source_does_not_invent_a_per_second_gain() {
    for target in [None, Some("dealer")] {
        let mut f = Fixture::new(100, target);
        let result = f.report(detail());
        let group = &result["coverage"]["recordedDamage"]["wholeSources"][0];
        assert_eq!(group["originCount"], 1);
        let gap = &result["coverage"]["gapSeconds"][0];
        assert!(gap["gain"].is_null());
        assert_eq!(gap["previousGain"], 0.0);
        assert_eq!(gap["recordedSource"], "dealer:target:7");
        assert!(close(group["gain"].as_f64().unwrap(), 10.0));
        if target.is_some() {
            assert_eq!(group["retainedAmount"], 10.0);
            assert_eq!(gap["retainedAmount"], 10.0);
        }
        f.stream.current.as_mut().unwrap().token = Arc::new(());
        if target.is_some() {
            assert!(f.report(detail())["transfers"].as_array().unwrap().is_empty());
        }
    }
}

#[test]
fn live_or_conflicting_late_counters_do_not_advance_the_pull() {
    let mut f = Fixture::new(2000, None);
    let late = counter("2026-01-01T00:00:45Z", 60, 160.0);
    let presets = f.cfg.schema_profiles.valid_presets();
    let catalog = &f.cfg.scoped_catalog;
    let clock = json!({"source":{"sessionId":"saved"}, "spaceHash":"zone", "npcNo":1,
                       "startObservedAt":START, "endObservedAt":END});
    f.stream.observe_statistic(&late, catalog, &presets);
    assert_eq!(f.stream.current.as_ref().unwrap().stat_history.len(), 2);
    assert!(!f.stream.observe_archived_statistic(&late, catalog, &presets, None));
    let regression = counter(&late.observed_at, 60, 150.0);
    assert!(!f.stream.observe_archived_statistic(&regression, catalog, &presets, Some(&clock)));
    assert!(f.stream.observe_archived_statistic(&late, catalog, &presets, Some(&clock)));
    assert_eq!(f.stream.current.as_ref().unwrap().stat_history.len(), 3);
}

#[test]
fn buff_interval_keeps_missing_unknown_and_false_distinct() {
    let mut f = Fixture::new(2000, None);
    let mut buff = update(1870156, 20, "apply_candidate", "dealer");
    let bundle = &f.cfg.rdps_legacy;
    f.stream.observe_buff(&buff, bundle, &f.engine);
    let row = |stream: &SimpleRdpsStream| {
        serde_json::to_value(stream.buff_history.last().unwrap()).unwrap()
    };
    assert!(row(&f.stream).get("resourceChangeSuccess").is_none());
    buff["kind"] = json!("update");
    buff["observedAt"] = json!("2026-01-01T00:00:03Z");
    buff["resourceChangeSuccess"] = JsonValue::Null;
    f.stream.observe_buff(&buff, bundle, &f.engine);
    assert_eq!(row(&f.stream).get("resourceChangeSuccess"), Some(&JsonValue::Null));
    buff["observedAt"] = json!("2026-01-01T00:00:04Z");
    buff["resourceChangeSuccess"] = json!(false);
    f.stream.observe_buff(&buff, bundle, &f.engine);
    assert_eq!(row(&f.stream)["resourceChangeSuccess"], false);
}

#[test]
fn only_one_uninterrupted_start_cause_is_accepted() {
    let mut p = policy(2000);
    p.models.get_mut("20").unwrap().starts = Some(serde_json::from_value(json!([
        {"buffNo":17, "order":"after", "cause":"stack", "removalStacks":7, "includeApply":false}
    ])).unwrap());
    let run = |stacks: u64, interrupted: bool, duplicate: bool| {
        let mut tracker = RecordedDamageTracker::new(Some(p.clone()));
        tracker.observe_buff(&update(17, 10, "apply_candidate", "dealer"));
        if interrupted {
            tracker.observe_buff(&update(17, 15, "snapshot", "dealer"));
        }
        tracker.observe_buff(&update(20, 20, "apply_candidate", "dealer"));
        let mut remove = update(17, 20, "remove_candidate", "dealer");
        remove["sequence"] = json!(21);
        remove["charge_level"] = json!(stacks);
        tracker.observe_buff(&remove);
        if duplicate {
            tracker.observe_buff(&remove);
        }
        tracker.observe_buff(&update(20, 40, "remove_candidate", "dealer"));
        tracker.context.bounds(&tracker.windows[0], &p.models["20"])
    };
    assert_eq!(run(7, false, false).unwrap()["cause"], "stack");
    assert!(run(6, false, false).is_none());
    assert!(run(7, true, false).is_none());
    assert!(run(7, false, true).is_none());
}

#[test]
fn duplicate_or_out_of_order_exclusions_never_fill_a_residual() {
    for record in [34, 33] {
        let mut f = Fixture::new(2000, Some("dealer"));
        f.tracker.observe_damage(&f.stream, 1, "dealer", "dealer", 10.0, None,
            "2026-01-01T00:00:03Z", Some(record), Some(2), &f.engine);
        let result = f.report(detail());
        assert!(result["transfers"].as_array().unwrap().is_empty());
        assert_eq!(result["coverage"]["recordedDamage"]["rejected"][0]["reason"],
            "nonunique-or-missing-residual");
    }
}

#[test]
fn no_aggregate_substitution_after_a_gap_or_a_partial_model() {
    let mut f = Fixture::new(100, None);
    f.stream.current.as_mut().unwrap().history_incomplete = true;
    let result = f.report(detail());
    assert!(result["coverage"].get("recordedDamage").is_none());
    f.stream.current.as_mut().unwrap().history_incomplete = false;
    let mut summary = detail();
    summary["actors"][0]["targets"][0]["categories"]["damage"]["skills"][0]["amount"] = json!(55);
    let result = f.report(summary);
    assert!(result["transfers"].as_array().unwrap().is_empty());
    assert!(result["coverage"]["recordedDamage"].get("wholeSources").is_none());
}

#[test]
fn live_details_follow_one_clock_without_resetting_step_windows() {
    let mut t = RecordedDamageTracker::new(Some(policy(1000)));
    let mut unbound = detail();
    unbound["encounterContext"] = JsonValue::Null;
    t.observe_live_settlement(unbound.clone());
    assert!(t.settlements.is_empty());
    t.observe_buff(&update(18, 15, "apply_candidate", "provider"));
    t.observe_buff(&update(19, 16, "apply_candidate", "provider"));
    t.observe_buff(&update(20, 20, "apply_candidate", "dealer"));
    assert!(!t.active.is_empty());
    for i in 0..130 {
        let mut v = detail();
        v["transportRecordOrdinal"] = json!(i);
        t.observe_live_settlement(v);
    }
    assert_eq!(t.settlements.len(), 128);
    assert_eq!(t.settlements[0]["transportRecordOrdinal"], 2);
    t.clear_live_settlements();
    assert!(t.settlements.is_empty());
    assert!(!t.active.is_empty());
    let mut none = RecordedDamageTracker::new(None);
    none.observe_live_settlement(detail());
    assert!(none.settlements.is_empty());
    none.observe_settlement(unbound);
    assert_eq!(none.settlements.len(), 1);
}

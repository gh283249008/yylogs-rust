//! Synthetic disk round trips for the session and per-battle ledgers.
use super::*;

const START: &str = "2026-01-01T00:00:00Z";
const AT: &str = "2026-01-01T00:00:02Z";

fn fixture(case: &str) -> (PathBuf, SessionLedger, Value) {
    let temp = std::env::temp_dir().join(format!("ledger-{case}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir(&temp).unwrap();
    let source = json!({
        "mode":"live", "sessionId":"fixture", "gameData":{"manifestSha256":"example"},
        "extension":{"key":"preserved"}
    });
    let ledger = SessionLedger::open(&temp, source.clone()).unwrap();
    let snapshot = json!({
        "source":source, "sequence":3, "observedAt":AT, "npcNo":42, "timeCostSeconds":2.0,
        "health":{"status":"healthy","session":"valid","gap":false,"unknown":null},
        "encounterClock":{"spaceHash":"arena","startObservedAt":START,"npcNo":42},
        "actors":[{"idHash":"example","damage":23.5,"name":"甲\"乙\n丙"}],
        "extra":[true,null,{"custom":"unchanged"}],
        "attributionEstimate":{
            "source":{"sessionId":"fixture"}, "encounterAnchor":START,
            "spaceHash":"arena","throughObservedAt":AT,"npcNo":42,
            "gain":0.10000000000000003, "items":[{"id":1,"value":-0.0}]
        }
    });
    (temp, ledger, snapshot)
}

fn assert_json(dir: &Path, file: &str, expected: &Value) {
    let raw = fs::read(dir.join(file)).unwrap();
    assert!(raw == serde_json::to_vec(expected).unwrap(), "compact JSON differs in {file}");
}

fn assert_rows(dir: &Path, file: &str, rows: &[&Value]) {
    let mut expected = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut expected, row).unwrap();
        expected.push(b'\n');
    }
    assert!(fs::read(dir.join(file)).unwrap() == expected, "JSONL differs in {file}");
}

#[test]
fn large_bound_estimate_keeps_every_destination_and_flush_boundary() {
    let (temp, mut ledger, mut snapshot) = fixture("bound");
    // A single estimate exceeds the 64 KiB JSONL buffer.
    snapshot["attributionEstimate"]["series"] = json!("a\"b\n".repeat(18_000));
    let names = [json!({"idHash":"example","name":"甲\"乙\n丙","observedAt":AT})];
    let estimate = &snapshot["attributionEstimate"];
    let ids = json!({"source":snapshot["source"],"names":names});
    let mut recorded = snapshot.clone();
    recorded["source"]["mode"] = json!("replay");
    recorded["health"]["status"] = json!("recorded");
    recorded["health"]["session"] = json!("recorded");
    let stats = json!({
        "actors":snapshot["actors"],"npcNo":42,"observedAt":AT,"sequence":3,"timeCostSeconds":2.0
    });
    let pair = json!({"attribution":estimate, "statistics":stats});
    let capture = ledger.capture_dir.clone();
    let id = compute_battle_id("fixture", START);
    let battle = capture.join("battles").join(&id);

    ledger.record_snapshot(&snapshot, estimate, &names);
    assert!(!ledger.write_failed());
    // No flush_all or close here. Both session streams flush on the first row.
    assert_rows(&capture, "statistics.jsonl", &[&snapshot]);
    assert_rows(&capture, "attribution-estimates.jsonl", &[estimate]);
    assert_json(&capture, "latest.json", &snapshot);
    assert_json(&capture, "attribution-estimate.json", estimate);
    assert_json(&capture, "identities.json", &ids);
    assert_json(&battle, "latest.json", &recorded);
    assert_json(&battle, "attribution-estimate.json", estimate);
    assert_json(&battle, "identities.json", &ids);
    let saved = read_json_value(&battle.join("battle.json")).unwrap();
    assert!(saved["updatedAt"].as_str().is_some_and(|v| DateTime::parse_from_rfc3339(v).is_ok()));
    assert_json(&battle, "battle.json", &json!({
        "schemaVersion":1, "id":id, "source":snapshot["source"], "updatedAt":saved["updatedAt"],
        "status":"active","clock":snapshot["encounterClock"],"statistics":stats,
        "identities":names,"attribution":estimate,"health":snapshot["health"],
        "rawSessionDirectory":"../..",
        "rawFiles":["manifest.json","transport.private.tsv","damage-events.jsonl","buff-events.jsonl",
            "encounter-events.jsonl","attribute-events.jsonl","attribution-hit-estimates.jsonl",
            "settlement-details.jsonl"],
        "scope":"Per-fight snapshots and attribution with shared retained raw session evidence. Reception clock; missing events are not reconstructed."
    }));
    // The session retains every row. The archive only deduplicates statistics.
    ledger.record_snapshot(&snapshot, estimate, &names);
    assert!(!ledger.write_failed());
    assert_rows(&capture, "statistics.jsonl", &[&snapshot, &snapshot]);
    assert_rows(&capture, "attribution-estimates.jsonl", &[estimate, estimate]);
    assert_rows(&battle, "statistics.jsonl", &[&recorded]);
    assert_rows(&battle, "snapshots.jsonl", &[&pair]);
    drop(ledger);
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn independent_estimate_never_replaces_the_embedded_or_last_matching_record() {
    let (temp, mut ledger, mut snapshot) = fixture("separate");
    let first = snapshot["attributionEstimate"].clone();
    ledger.record_snapshot(&snapshot, &first, &[]);
    let battle = ledger.capture_dir.join("battles").join(compute_battle_id("fixture", START));
    snapshot["sequence"] = json!(4);
    snapshot["encounterClock"]["endObservedAt"] = json!(AT);
    snapshot["attributionEstimate"]["gain"] = json!(7.25);
    let mut other = first.clone();
    other["spaceHash"] = json!("different");
    ledger.record_snapshot(&snapshot, &other, &[]);
    assert!(!ledger.write_failed());
    assert_json(&ledger.capture_dir, "latest.json", &snapshot);
    assert_json(&ledger.capture_dir, "attribution-estimate.json", &other);
    assert_json(&battle, "attribution-estimate.json", &first);
    let recorded = read_json_value(&battle.join("latest.json")).unwrap();
    assert_eq!(recorded["attributionEstimate"], snapshot["attributionEstimate"]);
    let saved = read_json_value(&battle.join("battle.json")).unwrap();
    assert_eq!(saved["status"], "ended");
    assert_eq!(saved["attribution"], Value::Null);
    assert_eq!(saved["statistics"]["sequence"], 4);
    let lines = fs::read_to_string(battle.join("snapshots.jsonl")).unwrap();
    let rows: Vec<Value> = lines.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["attribution"], first);
    assert_eq!(rows[1]["attribution"], Value::Null);
    drop(ledger);
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn failed_estimate_destination_does_not_block_latest_or_archive() {
    let (temp, mut ledger, snapshot) = fixture("failed");
    let estimate = &snapshot["attributionEstimate"];
    fs::create_dir(ledger.capture_dir.join("attribution-estimate.json")).unwrap();
    ledger.record_snapshot(&snapshot, estimate, &[]);
    assert!(ledger.write_failed());
    assert_json(&ledger.capture_dir, "latest.json", &snapshot);
    assert_rows(&ledger.capture_dir, "attribution-estimates.jsonl", &[estimate]);
    let battle = ledger.capture_dir.join("battles").join(compute_battle_id("fixture", START));
    assert_json(&battle, "attribution-estimate.json", estimate);
    assert!(ledger.write_completion(&json!({"drainComplete":true,"failed":false})).is_err());
    let state = read_json_value(&ledger.capture_dir.join("completion.json")).unwrap();
    assert_eq!(state["failed"], true);
    assert_eq!(state["drainComplete"], false);
    drop(ledger);
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn schools_cache_tracks_success_and_changes_of_battle() {
    let (temp, mut ledger, mut snapshot) = fixture("schools");
    let schools = json!({"example":{"id":2,"name":"甲"}});
    ledger.record_snapshot(&snapshot, &snapshot["attributionEstimate"], &[]);
    let archive = &mut ledger.battle_archive;
    let battle = archive.battles_dir.join(archive.current.as_ref().unwrap());
    let file = battle.join("schools.json");
    fs::create_dir(&file).unwrap();
    assert!(archive.write_schools(&schools).is_err());
    assert!(archive.saved_schools.is_none());
    fs::remove_dir(&file).unwrap();
    archive.write_schools(&schools).unwrap();
    assert_json(&battle, "schools.json", &schools);
    let locked = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new().read(true).share_mode(0).open(&file).unwrap()
    };
    archive.write_schools(&schools).unwrap();
    drop(locked);
    let next = "2026-01-01T00:00:01Z";
    snapshot["encounterClock"]["startObservedAt"] = json!(next);
    ledger.record_snapshot(&snapshot, &snapshot["attributionEstimate"], &[]);
    let archive = &mut ledger.battle_archive;
    assert_eq!(archive.current.as_ref(), Some(&compute_battle_id("fixture", next)));
    assert!(archive.saved_schools.is_none());
    archive.write_schools(&schools).unwrap();
    assert_json(&archive.battles_dir.join(archive.current.as_ref().unwrap()), "schools.json", &schools);
    drop(ledger);
    fs::remove_dir_all(temp).unwrap();
}

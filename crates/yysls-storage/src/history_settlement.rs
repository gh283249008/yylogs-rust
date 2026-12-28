//! Restore a single saved counter, never a blend of different roster snapshots.
//! This path runs only when a user selects a completed battle.
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{ensure, Result};
use serde_json::Value;

use super::{
    known_gap, ordinal_of, parse_ms, select_settled_statistics, selected_counter_clock,
    settled_candidate, SourceReader,
};

fn agrees_with_terminal(row: &Value, original: &Value) -> bool {
    ["sequence", "observedAt", "npcNo", "timeCostSeconds", "actors"].iter()
        .all(|k| row.get(*k).is_some_and(|v| Some(v) == original.get(*k)))
}

fn in_battle(battle: &Value, row: &Value) -> bool {
    selected_counter_clock(row, battle, &battle["statistics"]).is_some()
        && row["source"].get("gameData") == battle["source"].get("gameData")
        && !known_gap(row) && row["health"]["stale"] != true
        && row["health"]["status"] != "invalid" && row["health"]["session"] != "invalid"
}

/// True binds the row to its archived clock even if it arrived long after
/// the end event. The live time limit remains unchanged. On failure the
/// original snapshot stays intact and is still available for display.
pub fn restore_history_settlement(
    dir: &Path, limits: crate::UploadFormatLimits, battle: &Value,
    terminal: &mut Value, cancelled: &AtomicBool,
) -> Result<bool> {
    let saved = &battle["statistics"];
    let credit = &battle["attribution"];
    let clock = &battle["clock"];
    let Some(end) = clock["endObservedAt"].as_str() else { return Ok(false) };
    if battle["status"] != "ended" || known_gap(battle) || !in_battle(battle, terminal)
        || !agrees_with_terminal(terminal, saved) || credit["status"] != "estimated"
        || credit["spaceHash"] != clock["spaceHash"]
        || credit["source"].get("gameData") != battle["source"].get("gameData")
        || cancelled.load(Ordering::Relaxed)
    {
        return Ok(false);
    }
    if settled_candidate(battle, terminal).is_some() {
        return Ok(true);
    }

    // Most battles end above. Only inspect this battle's own sidecar if the
    // last roster disagrees with the independent final damage witness.
    let Some(parent) = dir.parent().filter(|p| p.file_name().is_some_and(|name| name == "battles"))
        else { return Ok(false) };
    let Some(root) = parent.parent() else { return Ok(false) };
    let Some(key) = dir.file_name().and_then(|s| s.to_str()) else { return Ok(false) };
    let mut reader = SourceReader::open(root, false, limits)?;
    let sidecar = format!("battles/{key}/statistics.jsonl");
    let mut best = None;
    let mut previous: Option<(u64, u64, f64)> = None;
    let mut reached = false;
    reader.each_jsonl(&sidecar, Some(end), |row| {
        if cancelled.load(Ordering::Relaxed) { return Ok(false); }
        let stamp = row["sequence"].as_u64().zip(ordinal_of(&row))
            .zip(row["observedAt"].as_str().and_then(parse_ms));
        let Some(((seq, ord), at)) = stamp else { reached = false; return Ok(false) };
        ensure!(in_battle(battle, &row) && !reached && row["timeCostSeconds"] == saved["timeCostSeconds"]
            && previous.is_none_or(|(s, n, t)| s.checked_add(1) == Some(seq) && n < ord && t <= at),
            "inconsistent saved counters");
        previous = Some((seq, ord, at));
        reached = agrees_with_terminal(&row, saved) && ordinal_of(terminal).is_none_or(|n| n == ord);
        if !reached && settled_candidate(battle, &row).is_some() {
            best = Some(row);
        }
        Ok(true)
    })?;
    reader.assert_unchanged()?;
    if !reached || cancelled.load(Ordering::Relaxed) { return Ok(false); }
    let Some(row) = best else { return Ok(false) };
    // The upload path also requires that the last roster can only have
    // lost members or counters. Never restore on a gain or a new member.
    let (_, reason) = select_settled_statistics(battle, settled_candidate(battle, &row), None);
    if reason.is_none() { return Ok(false); }
    *terminal = row;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{yylogs_pkg::package_workspace, UploadFormatLimits};
    use serde_json::json;
    use std::fs;

    fn fixture() -> (Value, Vec<Value>) {
        let source = json!({"sessionId":"one", "gameData":{"manifestSha256":"version"}});
        let clock = json!({
            "source":{"sessionId":"one"}, "spaceHash":"room", "npcNo":7,
            "startObservedAt":"2026-01-01T00:00:00Z", "endObservedAt":"2026-01-01T00:00:10Z"
        });
        let mut rows = Vec::new();
        for seq in 1..=4 {
            let mut actors = vec![json!({
                "idHash":"a", "damage":if seq == 4 { 20 } else { 100 }, "heal":5, "absorbDmg":0
            })];
            if seq <= 2 {
                actors.push(json!({"idHash":"b","damage":40,"heal":0,"absorbDmg":2}));
            }
            rows.push(json!({
                "source":source, "sequence":seq, "npcNo":7, "timeCostSeconds":10,
                "encounterClock":clock, "actors":actors,
                "observedAt":format!("2026-01-01T00:00:1{seq}Z"),
                "transport":{"recordOrdinal":20 + seq}, "attributionEstimate":{"sequence":seq}
            }));
        }
        let battle = json!({
            "source":source, "status":"ended", "clock":clock, "statistics":rows[3],
            "attribution":{"source":source, "npcNo":7, "spaceHash":"room", "status":"estimated",
                "encounterAnchor":clock["startObservedAt"], "throughObservedAt":rows[2]["observedAt"],
                "actors":[{"id":"a","damage":100},{"id":"b","damage":40}]}
        });
        (battle, rows)
    }

    fn recover(battle: &Value, rows: &[Value], cancel: bool) -> Option<Value> {
        let base = package_workspace(&std::env::temp_dir().join("history"), "history").unwrap();
        let dir = base.join("battles/example");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("statistics.jsonl");
        let bytes = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
        fs::write(&file, &bytes).unwrap();
        let mut row = battle["statistics"].clone();
        let ok = restore_history_settlement(&dir, UploadFormatLimits::default(), battle, &mut row, &AtomicBool::new(cancel))
            .unwrap_or(false);
        assert_eq!(fs::read_to_string(&file).unwrap(), bytes);
        fs::remove_file(file).unwrap();
        fs::remove_dir(dir).unwrap();
        fs::remove_dir(base.join("battles")).unwrap();
        fs::remove_dir(base).unwrap();
        if ok { Some(row) } else {
            assert_eq!(row, battle["statistics"]);
            None
        }
    }

    #[test]
    fn restore_only_the_last_complete_row_with_its_own_estimate() {
        let (b, rows) = fixture();
        assert_eq!(recover(&b, &rows, false), Some(rows[1].clone()));
        assert_eq!(recover(&b, &rows, true), None);
        assert_eq!(recover(&b, &rows[..3], false), None);
        let mut incomplete = rows.clone();
        incomplete.remove(2);
        assert_eq!(recover(&b, &incomplete, false), None);
        let mut gain = b.clone();
        gain["statistics"]["actors"][0]["heal"] = json!(6);
        let mut changed = rows;
        changed[3] = gain["statistics"].clone();
        assert_eq!(recover(&gain, &changed, false), None);
    }

    #[test]
    fn complete_archived_clock_needs_no_sidecar() {
        let (mut b, rows) = fixture();
        b["statistics"] = rows[1].clone();
        b["attribution"]["throughObservedAt"] = rows[1]["observedAt"].clone();
        assert_eq!(recover(&b, &[], false), Some(rows[1].clone()));
        for (field, value) in [
            ("/status", json!("active")), ("/attribution/actors/0/damage", json!(99)),
            ("/attribution/actors/1/id", json!("a")), ("/attribution/source/sessionId", json!("two")),
            ("/attribution/spaceHash", json!("another")), ("/clock/npcNo", json!(8)),
        ] {
            let mut changed = b.clone();
            *changed.pointer_mut(field).unwrap() = value;
            assert_eq!(recover(&changed, &[], false), None, "{field}");
        }
    }

    #[test]
    fn decline_conflicts_or_discontinuous_counters() {
        let (b, rows) = fixture();
        for (field, value) in [
            ("/source/sessionId", json!("two")), ("/source/gameData/manifestSha256", json!("other")),
            ("/encounterClock/spaceHash", json!("other")), ("/npcNo", json!(8)),
            ("/timeCostSeconds", json!(9)), ("/transport/recordOrdinal", json!(21)),
            ("/observedAt", json!("2026-01-01T00:00:09Z")),
        ] {
            let mut changed = rows.clone();
            *changed[1].pointer_mut(field).unwrap() = value;
            assert_eq!(recover(&b, &changed, false), None, "{field}");
        }
        let mut changed = rows;
        changed[2]["health"] = json!({"gap":true});
        assert_eq!(recover(&b, &changed, false), None);
    }
}

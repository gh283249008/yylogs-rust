//! Select raw evidence by fight. Outcomes must be resolved against the complete
//! index before trimming, since a second pull can reuse both the space and NPC.
use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

use crate::session_scan::load_battle_index;
use crate::yylogs_pkg::{is_valid_battle_key, GzipMemberWriter, SourceReader};

fn millis(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok().map(|v| v.timestamp_millis())
}

fn ordinal(row: &Value) -> u64 {
    row["transportRecordOrdinal"].as_u64().unwrap_or(0)
}

fn write_row(writer: &mut GzipMemberWriter, row: &Value) -> Result<()> {
    writer.write_chunk(&serde_json::to_vec(row)?)?;
    writer.write_chunk(b"\n")
}

type Pending = HashMap<(String, String), (usize, Value)>;

fn emit_pending(writer: &mut GzipMemberWriter, pending: &mut Pending) -> Result<()> {
    let mut cache: Vec<_> = pending.drain().map(|(_, value)| value).collect();
    // Multiple attributes from one transport record must keep their wire order.
    cache.sort_by_key(|(index, row)| (ordinal(row), *index));
    for (_, previous) in cache { write_row(writer, &previous)?; }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Selection {
    pub entries: Vec<(Value, String)>,
    ids: HashSet<String>,
    starts: HashSet<(String, String)>,
    anchors: HashSet<(String, i64)>,
    pub completions: Vec<Value>,
    ranges: Vec<(i64, i64)>,
}

impl Selection {
    pub fn read(reader: &mut SourceReader, requested: &[String]) -> Result<Self> {
        let paths: HashSet<&str> = requested.iter().map(String::as_str).collect();
        ensure!(!paths.is_empty(), "请至少勾选一场战斗");
        ensure!(paths.iter().all(|p| is_valid_battle_key(p)), "战斗路径无效");
        let (loaded, outcomes) = load_battle_index(reader)?;
        let mut out = Self::default();
        for item in loaded {
            if !paths.contains(item.path_key.as_str()) { continue; }
            let b = &item.battle;
            let sid = b["id"].as_str().unwrap_or(&item.path_key);
            let clock = &b["clock"];
            let start = millis(&clock["startObservedAt"]).context("缺少有效的战斗开始时间")?;
            let start_iso = clock["startObservedAt"].as_str().context("缺少战斗开始时间")?;
            let space = clock["spaceHash"].as_str().unwrap_or("");
            let mut end = start.max(millis(&clock["endObservedAt"]).unwrap_or(start))
                .max(millis(&b["statistics"]["observedAt"]).unwrap_or(start));
            reader.each_jsonl(&format!("battles/{}/statistics.jsonl", item.path_key), None, |row| {
                if let Some(t) = millis(&row["observedAt"]) { end = end.max(t); }
                Ok(true)
            })?;
            out.ranges.push((start, end + 5000));
            out.starts.insert((start_iso.into(), space.into()));
            if let Some(npc) = clock["npcNo"].as_i64().or_else(|| b["statistics"]["npcNo"].as_i64()) {
                out.anchors.insert((start_iso.into(), npc));
            }
            ensure!(out.ids.insert(sid.to_string()), "战斗 ID 重复");
            if let Some(event) = outcomes.get(sid).and_then(|o| o.completion_event.as_ref()) {
                out.completions.push(event.clone());
            }
            out.entries.push((item.entry, item.path_key));
        }
        ensure!(out.entries.len() == paths.len(), "部分所选战斗不存在，请刷新场次列表");
        out.ranges.sort_unstable();
        // Prefix maxima keep overlap queries logarithmic, including nested fights.
        let mut high = i64::MIN;
        for (_, end) in &mut out.ranges {
            high = high.max(*end);
            *end = high;
        }
        out.completions.sort_by_key(|r| (ordinal(r), millis(&r["observedAt"])));
        out.completions.dedup();
        Ok(out)
    }

    fn overlaps(&self, start: i64, end: i64, lead: i64) -> bool {
        let n = self.ranges.partition_point(|&(a, _)| a - lead <= end);
        n > 0 && self.ranges[n - 1].1 >= start
    }

    fn completion(&self, row: &Value) -> bool {
        self.completions.iter().any(|ev| {
            ev["spaceHash"] == row["spaceHash"] && ev["observedAt"] == row["observedAt"]
                && ev["transportRecordOrdinal"] == row["transportRecordOrdinal"]
                && ev["source"]["sessionId"] == row["source"]["sessionId"]
        })
    }

    pub fn write_sidecar(&self, reader: &mut SourceReader, rel: &str, w: &mut GzipMemberWriter) -> Result<()> {
        if rel == "attribution-revisions.json" {
            let mut revisions = reader.read_json(rel)?.context("缺少归因修订")?;
            ensure!(revisions["schemaVersion"] == 1, "归因修订版本不支持");
            let entries = revisions.get_mut("revisions").and_then(Value::as_object_mut)
                .context("归因修订格式无效")?;
            entries.retain(|id, _| self.ids.contains(id));
            return w.write_chunk(&serde_json::to_vec(&json!({"schemaVersion":1, "revisions":entries}))?);
        }
        if rel == "fight-outcome-events.jsonl" {
            for ev in &self.completions { write_row(w, ev)?; }
            return Ok(());
        }

        let mut pending = HashMap::new();
        let mut active_space: Option<String> = None;
        let mut last_target = HashMap::<String, String>::new();
        let mut emitted = HashSet::new();
        let mut order = 0;
        reader.each_jsonl(rel, None, |mut row| {
            order += 1;
            let kind = row["kind"].as_str().unwrap_or("");
            let t = millis(&row["observedAt"]);
            let in_hits = t.is_some_and(|t| self.overlaps(t, t, 10_000));
            let keep = match rel {
                "settlement-details.jsonl" => {
                    let c = &row["encounterContext"];
                    kind == "server-detailed-settlement" && c["startObservedAt"].as_str()
                        .zip(c["npcNo"].as_i64()).is_some_and(|(at, npc)| self.anchors.contains(&(at.into(), npc)))
                }
                "damage-events.jsonl" | "auxiliary-number-tips.jsonl" | "resource-states.jsonl" => in_hits,
                "attribute-events.jsonl" => {
                    if row["initial"] == true || row["status"] == "invalidated" || in_hits {
                        true
                    } else {
                        if let (Some(actor), Some(attr)) = (row["targetActorHash"].as_str(), row["attribute"].as_str()) {
                            pending.insert((actor.into(), attr.into()), (order, row));
                        }
                        return Ok(true);
                    }
                }
                "encounter-events.jsonl" => match kind {
                    "dungeon-completed" => self.completion(&row),
                    "boss-battle-state" => {
                        let sh = row["spaceHash"].as_str().unwrap_or("");
                        let at = row["observedAt"].as_str().unwrap_or("");
                        if row["initial"] == true {
                            false
                        } else if row["active"] == true && row["previousActive"] == false {
                            let selected = self.starts.contains(&(at.into(), sh.into()));
                            active_space = selected.then(|| sh.into());
                            selected
                        } else if row["active"] == false && active_space.as_deref()
                            .is_some_and(|s| sh.is_empty() || s == sh) {
                            active_space = None;
                            true
                        } else { false }
                    }
                    "target-qi-state" if !in_hits => {
                        if let Some(actor) = row["targetActorHash"].as_str() {
                            pending.insert((actor.into(), String::new()), (order, row));
                        }
                        return Ok(true);
                    }
                    _ => true,
                },
                "buff-events.jsonl" => {
                    let instance = row["buffInstanceHash"].as_str().map(String::from);
                    if let (Some(id), Some(target)) = (&instance, row["targetActorHash"].as_str()) {
                        last_target.insert(id.clone(), target.into());
                    }
                    let already = instance.as_ref().is_some_and(|id| emitted.contains(id));
                    let dur = row["durationSeconds"].as_f64().unwrap_or(0.0);
                    let relevant = t.is_some_and(|at| dur == -1.0
                        || self.overlaps(at, at.saturating_add((dur.max(0.0) * 1000.0) as i64), 65_000))
                        || kind.contains("clear") || kind.contains("aoi") || kind.contains("leave")
                        || (kind == "remove_candidate" && already);
                    if relevant {
                        if let Some(id) = instance {
                            if !already && row["targetActorHash"].is_null() {
                                if let Some(target) = last_target.get(&id) { row["targetActorHash"] = json!(target); }
                            }
                            emitted.insert(id);
                        }
                    }
                    relevant
                }
                _ => bail!("未支持的筛选文件：{}", rel),
            };
            if keep {
                if !pending.is_empty() { emit_pending(w, &mut pending)?; }
                write_row(w, &row)?;
            }
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{export_filtered_package, inspect_package, UploadFormatLimits};
    use std::fs;

    fn at(s: u64) -> String { format!("2026-01-01T00:{:02}:{:02}Z", s/60, s%60) }

    #[test]
    fn subset_carries_state_without_later_settlement_or_success_in_same_space() {
        let base = std::env::temp_dir().join(format!("yysls-subset-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let dir = base.join("capture");
        fs::create_dir_all(dir.join("battles")).unwrap();
        let rows = |file: &str, records: Vec<Value>| {
            let text = records.iter().map(|r| format!("{r}\n")).collect::<String>();
            fs::write(dir.join(file), text).unwrap();
        };
        let source = json!({"sessionId":"test"});
        let ctx = json!({"dungeonSid":1,"dungeonGameId":2});
        rows("battles/index.jsonl", vec![json!({"path":"a"}),json!({"path":"b"})]);
        for (id, start) in [("a", 100), ("b", 120)] {
            fs::create_dir(dir.join("battles").join(id)).unwrap();
            let b = json!({"id":id,"source":source,
                "clock":{"spaceHash":"space","npcNo":1,"startObservedAt":at(start),
                    "endObservedAt":null,"identityContext":ctx},
                "statistics":{"observedAt":at(start+8)}});
            fs::write(dir.join(format!("battles/{id}/battle.json")),b.to_string()).unwrap();
        }
        rows("battles/a/statistics.jsonl", vec![json!({"observedAt":at(110)})]);
        rows("damage-events.jsonl", [40,89,90,115,116,120].into_iter()
            .map(|v|json!({"observedAt":at(v),"amount":v})).collect());
        rows("settlement-details.jsonl", [100,120].into_iter()
            .map(|v|json!({"kind":"server-detailed-settlement",
                "encounterContext":{"startObservedAt":at(v),"npcNo":1}})).collect());
        let mut states: Vec<_> = [100, 120].into_iter().map(|v| json!({
            "kind":"boss-battle-state","previousActive":false,"active":true,
            "observedAt":at(v),"spaceHash":"space","transportRecordOrdinal":v
        })).collect();
        states.push(json!({"kind":"dungeon-completed","initial":false,"source":source,"spaceHash":"space",
            "observedAt":at(125),"identityContext":ctx,"transportRecordOrdinal":125}));
        rows("encounter-events.jsonl", states);
        rows("attribute-events.jsonl", [(1,"HP"),(2,"HP_MAX"),(2,"HP_EXTRA"),(3,"HP"),(101,"HP")].into_iter()
            .map(|(i,k)|json!({"attribute":k,"targetActorHash":"t","observedAt":at(i),"transportRecordOrdinal":i})).collect());
        rows("buff-events.jsonl", vec![
            json!({"buffInstanceHash":"i","targetActorHash":"t","observedAt":at(1)}),
            json!({"buffInstanceHash":"i","kind":"field_patch","observedAt":at(102)}),
            json!({"buffInstanceHash":"i","kind":"remove_candidate","observedAt":at(154)})
        ]);
        fs::write(dir.join("attribution-revisions.json"), json!({
            "schemaVersion":1,"revisions":{"a":{"note":1},"b":{"note":2}}}).to_string()).unwrap();
        let limits = UploadFormatLimits::default();
        let out = base.join("selection.yylogs");
        let mut reader = SourceReader::open(&dir, false, limits.clone()).unwrap();
        assert!(Selection::read(&mut reader, &[]).is_err());
        assert!(Selection::read(&mut reader, &["a".into(),"missing".into()]).is_err());
        assert!(Selection::read(&mut reader, &["../other".into()]).is_err());
        let next = Selection::read(&mut reader, &["b".into()]).unwrap();
        assert_eq!(next.completions.len(),1);
        export_filtered_package(&mut reader, &out, &["a".into()], &limits, |_| {}).unwrap();
        inspect_package(&out,&limits).unwrap().verify_members(||false).unwrap();
        let mut result = SourceReader::open(&out,false,limits.clone()).unwrap();
        assert!(!result.has("battles/b/battle.json"));
        assert!(!result.has("fight-outcome-events.jsonl"));
        let revisions = result.read_json("attribution-revisions.json").unwrap().unwrap();
        assert_eq!(revisions["revisions"],json!({"a":{"note":1}}));
        let mut read = |path: &str| {
            let mut list = Vec::new();
            result.each_jsonl(path,None,|r| {list.push(r); Ok(true)}).unwrap();
            list
        };
        assert_eq!(read("encounter-events.jsonl").len(),1);
        assert_eq!(read("settlement-details.jsonl").len(),1);
        let damage = read("damage-events.jsonl");
        assert_eq!(damage.len(),2);
        assert_eq!(damage[0]["amount"],90);
        assert_eq!(damage[1]["amount"],115);
        let attrs = read("attribute-events.jsonl");
        assert_eq!(attrs.iter().map(ordinal).collect::<Vec<_>>(),vec![2,2,3,101]);
        assert_eq!(attrs[0]["attribute"], "HP_MAX");
        let buffs = read("buff-events.jsonl");
        assert_eq!(buffs.len(),2);
        assert_eq!(buffs[0]["targetActorHash"],"t");
        fs::remove_dir_all(&base).unwrap();
    }
}
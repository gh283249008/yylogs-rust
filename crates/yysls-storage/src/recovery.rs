//! Derive settlement-only indexes in a private temporary directory.
//! The original capture and any old statistics-only tree are read-only.
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::session_scan::ScannedSession;
use crate::yylogs_pkg::{package_workspace, UploadFormatLimits, SIDECARS};

pub struct SessionInput {
    pub path: PathBuf,
    temporary: bool,
}

impl Drop for SessionInput {
    fn drop(&mut self) {
        if self.temporary { let _ = fs::remove_dir_all(&self.path); }
    }
}

impl SessionInput {
    pub fn open(session: &ScannedSession, preview: bool) -> Result<Self> {
        if !session.needs_recovery && !session.requires_schema_repair {
            return Ok(Self {path: session.capture.clone(), temporary: false});
        }
        let source = &session.original_capture;
        ensure!(source.join("completion.json").is_file(), "会话尚未结束，未恢复或改写原记录");
        let out = Self {
            path: package_workspace(&std::env::temp_dir().join("yylogs-export"), "statistics")?,
            temporary: true,
        };
        let stats = if source.join("statistics.jsonl").is_file() {
            source.join("statistics.jsonl")
        } else {
            source.join("latest.json")
        };
        let mut inputs = Vec::new();
        let mut track = |path: &Path| -> Result<()> {
            let meta = fs::symlink_metadata(path)?;
            ensure!(meta.is_file() && !meta.file_type().is_symlink(), "统计来源不是常规文件");
            inputs.push((path.to_path_buf(),meta.len(),meta.modified()?));
            Ok(())
        };
        track(&stats)?;
        recover_settlements(&stats, &out.path)?;
        // Mismatched dictionaries cannot be used as evidence for detailed effects.
        if !session.requires_schema_repair {
            for &name in SIDECARS {
                if preview && !matches!(name, "fight-outcome-events.jsonl" | "encounter-events.jsonl") {
                    continue;
                }
                let src = source.join(name);
                if src.is_file() {
                    track(&src)?;
                    fs::copy(src, out.path.join(name))?;
                }
            }
        }
        for (file, len, modified) in inputs {
            let now = fs::metadata(file)?;
            ensure!(now.len() == len && now.modified()? == modified, "记录仍在变化，请停止采集后重试");
        }
        Ok(out)
    }
}

fn valid(row: &Value) -> bool {
    row["sequence"].as_u64().is_some_and(|n| n <= 9_007_199_254_740_991)
        && row["npcNo"].as_i64().is_some_and(|n| n > 0)
        && row["observedAt"].as_str().is_some_and(|v| DateTime::parse_from_rfc3339(v).is_ok())
        && row["timeCostSeconds"].as_f64().is_some_and(|t| t.is_finite() && t > 0.0)
        && row["source"]["sessionId"].as_str().is_some_and(|s| !s.is_empty())
        && row["actors"].as_array().is_some_and(|rows|
            rows.iter().any(|r| r["damage"].as_f64().is_some_and(|d| d > 0.0)))
}

fn recover_settlements(input: &Path, destination: &Path) -> Result<()> {
    let dir = destination.join("battles");
    fs::create_dir(&dir)?;
    let mut index = BufWriter::new(File::create(dir.join("index.jsonl"))?);
    let mut count = 0usize;
    let mut save = |first: Value, row: Value| -> Result<()> {
        let id = format!("statistics-{}",first["sequence"]);
        let observed = DateTime::parse_from_rfc3339(first["observedAt"].as_str().unwrap())?;
        let start = observed.timestamp_millis() as f64 - first["timeCostSeconds"].as_f64().unwrap() * 1000.0;
        let start_iso = DateTime::<Utc>::from_timestamp_millis(start as i64)
            .context("结算时长无效")?.to_rfc3339_opts(SecondsFormat::Millis, true);
        let path = dir.join(&id);
        fs::create_dir(&path)?;
        let clock = json!({"npcNo":row["npcNo"],"startObservedAt":start_iso,"endObservedAt":null,
            "timingBasis":"estimated-from-settled-statistics"});
        let stats = json!({"observedAt":row["observedAt"],"npcNo":row["npcNo"],
            "timeCostSeconds":row["timeCostSeconds"],"sequence":row["sequence"],"actors":row["actors"]});
        let battle = json!({"id":id,"source":row["source"],"clock":clock,"statistics":stats,
            "schemaVersion":1,"status":"interrupted",
            "scope":"Recovered settlement counters only. Start estimated from reported duration."});
        fs::write(path.join("battle.json"), serde_json::to_vec(&battle)?)?;
        fs::write(path.join("statistics.jsonl"),format!("{stats}\n"))?;
        writeln!(index,"{}",json!({"id":id,"path":id,"source":row["source"],"startObservedAt":start_iso}))?;
        count += 1;
        Ok(())
    };
    let mut pending: Option<(Value,Value)> = None;
    let mut visit = |row: Value| -> Result<()> {
        let ok = valid(&row);
        if let Some((first,last)) = pending.take() {
            if ok && row["source"]["sessionId"] == first["source"]["sessionId"]
                && row["npcNo"] == first["npcNo"]
                && row["timeCostSeconds"].as_f64() == first["timeCostSeconds"].as_f64()
                && row["sequence"].as_u64() == last["sequence"].as_u64().map(|s| s+1)
            {
                pending = Some((first,row));
                return Ok(());
            }
            save(first,last)?;
        }
        if ok { pending = Some((row.clone(),row)); }
        Ok(())
    };
    let mut file = BufReader::new(File::open(input)?);
    let limits = UploadFormatLimits::default();
    if input.extension().and_then(|v|v.to_str()) == Some("json") {
        ensure!(file.get_ref().metadata()?.len() <= limits.json_bytes, "统计文件过大");
        visit(serde_json::from_reader(file)?)?;
    } else {
        let mut line = String::new();
        loop {
            line.clear();
            if (&mut file).take(limits.jsonl_line_bytes + 3).read_line(&mut line)? == 0 { break; }
            ensure!(line.trim_end_matches(['\r','\n']).len() as u64 <= limits.jsonl_line_bytes, "统计单行过大");
            if !line.trim().is_empty() {
                visit(serde_json::from_str(line.trim_start_matches('\u{FEFF}'))?)?;
            }
        }
    }
    if let Some((first,last)) = pending { save(first,last)?; }
    ensure!(count > 0, "没有可恢复的已结算战斗，已保留原记录");
    index.flush()?;
    Ok(())
}

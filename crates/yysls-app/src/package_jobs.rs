//! Offline preparation for native generation and upload. Never silently expand
//! an empty selection, fall back to the original file or delete an imported source.
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{ensure, Context, Result};
use yysls_config::AppConfigBundle;
use yysls_storage::{
    challenge_buff_ids, create_parsed_from_source, create_upload_package, export_filtered_package,
    inspect_package, inspect_reader_battles, BattleSummary, PackageBuildResult,
    PreparseStamp, PreparserContext, ProgressEvent, ScannedSession, SessionInput, SourceReader,
    UploadClient, UploadFormatLimits,
};

#[derive(Clone)]
pub enum Input {
    Session(ScannedSession),
    Package(PathBuf),
}

impl Input {
    pub fn key(&self) -> String {
        match self {
            Self::Session(s) => session_key(s),
            Self::Package(file) => package_key(file),
        }
    }

    pub fn output_stem(&self) -> String {
        match self {
            Self::Session(s) => s.id.clone(),
            Self::Package(file) => format!("{}-selected",
                file.file_stem().unwrap_or_default().to_string_lossy()),
        }
    }

    fn with_path<T>(&self, preview: bool, action: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        match self {
            Self::Session(s) => {
                let input = SessionInput::open(s, preview)?;
                action(&input.path)
            }
            Self::Package(path) => action(path),
        }
    }
}

// Two configured directories can contain the same session folder name.
// Never share an in-memory fight selection across those directories.
pub fn session_key(session: &ScannedSession) -> String {
    format!("session:{:?}", session.session_dir)
}

pub fn package_key(file: &Path) -> String {
    format!("package:{}", file.to_string_lossy())
}

pub fn inspect(input: &Input, cfg: &AppConfigBundle) -> Result<(Vec<BattleSummary>, Option<String>)> {
    input.with_path(true, |path| {
        let mut source = SourceReader::open(path, true, UploadFormatLimits::from(&cfg.upload_format))?;
        ensure!(!source.is_parsed(), "已预解析包可直接上传。重新选择场次请打开原始包。");
        let fingerprint = match &source {
            SourceReader::Package { info, .. } => Some(info.fingerprint.clone()),
            _ => None,
        };
        let mut challenges = challenge_buff_ids(&cfg.rdps_legacy);
        challenges.extend(challenge_buff_ids(&cfg.rdps_v49));
        let inspected = inspect_reader_battles(
            &mut source, &cfg.schema_profiles, &cfg.scoped_catalog,
            &cfg.encounter_display_names, &challenges,
        )?;
        source.assert_unchanged()?;
        ensure!(!inspected.summaries.is_empty(), "没有可选择的战斗场次");
        Ok((inspected.summaries, fingerprint))
    })
}

#[derive(Clone)]
pub struct Choice {
    pub paths: Vec<String>,
    pub full: bool,
    fingerprint: Option<String>,
}

impl Choice {
    pub fn new(rows: &[BattleSummary], selected: &HashSet<String>, fingerprint: Option<String>) -> Result<Self> {
        ensure!(!selected.is_empty(), "请至少勾选一场战斗");
        let paths: Vec<_> = rows.iter().filter(|b| selected.contains(&b.path))
            .map(|b| b.path.clone()).collect();
        ensure!(paths.len() == selected.len(), "场次列表已变化，请刷新选择");
        Ok(Self {full: paths.len() == rows.len(), paths, fingerprint})
    }

    fn validate_package(&self, actual: &str) -> Result<()> {
        ensure!(self.fingerprint.as_deref() == Some(actual), "压缩包已变化，请重新选择场次");
        Ok(())
    }
}

pub(crate) fn preparse_context(cfg: &AppConfigBundle) -> PreparserContext<'_> {
    PreparserContext {
        published_at: yysls_storage::now_iso(),
        schemas: &cfg.schema_profiles, scoped: &cfg.scoped_catalog,
        display_names: &cfg.encounter_display_names, activity_lead_ins: &cfg.activity_lead_ins,
        rdps_legacy: &cfg.rdps_legacy, rdps_v49: &cfg.rdps_v49,
        baseline: &cfg.baseline, limits: UploadFormatLimits::from(&cfg.upload_format),
    }
}

pub fn generate(
    input: &Input,
    choice: &Choice,
    dest: &Path,
    parsed: bool,
    cfg: &AppConfigBundle,
    progress: impl FnMut(ProgressEvent),
) -> Result<PackageBuildResult> {
    input.with_path(false, |path| {
        let limits = UploadFormatLimits::from(&cfg.upload_format);
        if matches!(input, Input::Package(_)) {
            let info = inspect_package(path, &limits)?;
            choice.validate_package(&info.fingerprint)?;
        }
        if matches!(input, Input::Session(_)) && choice.full {
            let (current, _) = inspect(input, cfg)?;
            ensure!(current.iter().map(|r| &r.path).eq(choice.paths.iter()),
                "战斗列表已变化，请刷新选择");
        }
        if parsed {
            return create_parsed_from_source(path, dest, Some(&choice.paths), true, &preparse_context(cfg), progress);
        }
        // Partial exports and imported packages must always use the checked paths.
        if let Input::Session(s) = input {
            if choice.full && !s.interrupted && !s.statistics_only && !s.requires_schema_repair {
                return create_upload_package(path, dest, true, &limits, progress);
            }
        }
        let mut reader = SourceReader::open(path, true, limits.clone())?;
        export_filtered_package(&mut reader, dest, &choice.paths, &limits, progress)
    })
}

/// Own only the transient derivative. Its directory is created exclusively.
pub struct UploadInput {
    pub stamp: Option<PreparseStamp>,
    pub path: PathBuf,
    pub partial: bool,
    original: yysls_storage::PackageInfo,
    scratch: Option<PathBuf>,
}

impl UploadInput {
    pub fn unchanged(&self, cfg: &AppConfigBundle) -> bool {
        let src = &self.original;
        let limits = UploadFormatLimits::from(&cfg.upload_format);
        src.modified.is_some() && inspect_package(&src.file, &limits).is_ok_and(|now| {
            now.file_size == src.file_size && now.modified == src.modified
                && now.fingerprint == src.fingerprint
        })
    }
}

impl Drop for UploadInput {
    fn drop(&mut self) {
        if let Some(dir) = &self.scratch {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_dir(dir);
        }
    }
}

pub fn prepare_upload(
    client: &UploadClient,
    file: &Path,
    selection: Option<&Choice>,
    preparse: bool,
    cfg: &AppConfigBundle,
    stop: &AtomicBool,
    progress: impl FnMut(ProgressEvent),
) -> Result<UploadInput> {
    ensure!(!stop.load(Ordering::SeqCst), "已停止上传");
    let limits = UploadFormatLimits::from(&cfg.upload_format);
    let info = inspect_package(file, &limits)?;
    if let Some(choice) = selection { choice.validate_package(&info.fingerprint)?; }
    let partial = selection.is_some_and(|choice| !choice.full);
    let parse = preparse && info.mode.is_none();
    if !partial && !parse {
        return Ok(UploadInput {stamp: None, path: file.to_path_buf(), partial: false, original: info, scratch: None});
    }
    ensure!(info.mode.is_none(), "已预解析包不允许二次裁剪");
    let dir = std::env::temp_dir().join(format!("yylogs-prepare-{}-{}",std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
    fs::create_dir(&dir)?;
    let mut target = UploadInput {
        stamp: None, path: dir.join("upload.yylogs"), partial, original: info, scratch: Some(dir),
    };
    let selected = selection.filter(|v| !v.full).map(|v| v.paths.as_slice());
    if parse {
        let stamp = client.preparse_stamp(&target.original.fingerprint, selected)?;
        let mut ctx = preparse_context(cfg);
        ctx.published_at = stamp.published_at().to_owned();
        create_parsed_from_source(file, &target.path, selected, false, &ctx, progress)?;
        target.stamp = Some(stamp);
    } else {
        let mut reader = SourceReader::open(file, false, limits.clone())?;
        export_filtered_package(&mut reader, &target.path, selected.context("未选场次")?, &limits, progress)?;
    }
    ensure!(!stop.load(Ordering::SeqCst), "已停止上传");
    ensure!(target.unchanged(cfg),
        "原始压缩包已变化，已中止上传");
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use yysls_storage::scan_sessions;

    #[test]
    fn recovered_counters_and_upload_selection_never_change_originals() {
        let cfg = AppConfigBundle::load(&crate::collector_engine::resolve_resources_root()).unwrap();
        let root = std::env::temp_dir().join(format!("yysls-ui-export-{}-{}",std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let cap = root.join("2026-01-01T00-00-00-000Z-1/capture");
        fs::create_dir_all(&cap).unwrap();
        let mut records = String::new();
        for (seq,sec,npc,damage,elapsed) in [(1,10,1,80,5),(2,11,1,100,5),(3,12,0,0,0),(4,20,1,150,6)] {
            let row = json!({"source":{"sessionId":"offline"},"npcNo":npc,"sequence":seq,
                "observedAt":format!("2026-01-01T00:00:{sec:02}Z"),"timeCostSeconds":elapsed,
                "actors":[{"idHash":"actor","damage":damage,"heal":0,"absorbDmg":0}]});
            records.push_str(&format!("{row}\n"));
        }
        fs::write(cap.join("statistics.jsonl"),&records).unwrap();
        assert!(scan_sessions(&root,&cfg.schema_profiles).is_empty());
        fs::write(cap.join("completion.json"),r#"{"drainComplete":false,"failed":true}"#).unwrap();
        let session = scan_sessions(&root,&cfg.schema_profiles).pop().unwrap();
        assert!(session.interrupted && session.needs_recovery && session.statistics_only);
        {
            let prepared = SessionInput::open(&session, true).unwrap();
            let views = crate::replay::saved_fights(&cfg, &prepared.path).unwrap();
            assert_eq!(views.len(), 2);
            assert_eq!(views[0].total_dps, Some(20.0));
            assert_eq!(views[1].total_dps, Some(25.0));
            assert!(views.iter().all(|v| v.attribution_status == "unavailable"
                && v.qi_damage.is_none() && v.actors.iter().all(|a| a.rdps.is_none())));
        }
        let input = Input::Session(session);
        let (battles,_) = inspect(&input,&cfg).unwrap();
        assert_eq!(battles.len(),2);
        assert_eq!(battles[0].total_damage,100.0);
        assert_eq!(battles[0].start_observed_at.as_deref(),Some("2026-01-01T00:00:05.000Z"));
        assert!(Choice::new(&battles,&HashSet::new(),None).is_err());
        let all: HashSet<_> = battles.iter().map(|v| v.path.clone()).collect();
        let full = Choice::new(&battles,&all,None).unwrap();
        assert!(full.full);
        let pkg = root.join("original.yylogs");
        generate(&input,&full,&pkg,false,&cfg,|_|{}).unwrap();
        let before = fs::read(&pkg).unwrap();
        let (raw,hash) = inspect(&Input::Package(pkg.clone()),&cfg).unwrap();
        let part = Choice::new(&raw,&HashSet::from([raw[1].path.clone()]),hash).unwrap();
        assert!(!part.full);
        let client = UploadClient::new(Default::default(), Default::default(), root.join("state.json"));
        let stop = AtomicBool::new(true);
        assert!(prepare_upload(&client,&pkg,Some(&part),false,&cfg,&stop,|_|{}).is_err());
        stop.store(false,Ordering::SeqCst);
        let derived = prepare_upload(&client,&pkg,Some(&part),false,&cfg,&stop,|_|{}).unwrap();
        assert!(derived.partial && derived.path != pkg);
        assert!(derived.unchanged(&cfg));
        let mut limited = cfg.clone();
        limited.upload_format.file_count = 1;
        assert!(prepare_upload(&client,&pkg,None,false,&limited,&stop,|_|{}).is_err());
        let info = inspect_package(&derived.path,&UploadFormatLimits::from(&cfg.upload_format)).unwrap();
        assert!(info.by_path.contains_key("battles/statistics-4/battle.json"));
        assert!(!info.by_path.contains_key("battles/statistics-1/battle.json"));
        let path = derived.path.clone();
        drop(derived);
        assert!(!path.exists());
        let mut stale = part.clone();
        stale.fingerprint = Some("different".into());
        assert!(prepare_upload(&client,&pkg,Some(&stale),false,&cfg,&stop,|_|{}).is_err());
        assert_eq!(fs::read(&pkg).unwrap(),before);
        let direct = prepare_upload(&client,&pkg,None,false,&cfg,&stop,|_|{}).unwrap();
        assert!(direct.unchanged(&cfg));
        fs::write(&pkg, b"changed during transfer").unwrap();
        assert!(!direct.unchanged(&cfg));
        drop(direct);
        assert_eq!(fs::read_to_string(cap.join("statistics.jsonl")).unwrap(),records);
        assert!(!cap.join("battles").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
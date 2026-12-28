use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};

use yysls_config::AppConfigBundle;
use yysls_domain::attribution_stream::{
    CumulativeCounterActor, CumulativeCounterSnapshot, SimpleRdpsStream,
};
use yysls_domain::boss_hp::{
    BossHpMarker, BossHpSnapshot, BossQiReading, HpBarReading, SplitHpReading,
};
use yysls_domain::buff_monitor::{BuffMonitorSnapshot, MonitorBuffItem};
use yysls_domain::combat_model::{CombatModel, OverlayActorRow, OverlayEncounterView, SchoolDisplayTracker};
use yysls_domain::personal_buffs::PersonalBuffEngine;
use yysls_overlay::{
    compute_buff_bounds, render_boss_hp_overlay, render_buff_overlay,
    render_buff_settings_preview_png, render_main_overlay, BossHpOverlayState, BuffOverlayState,
    D2dContext, MainOverlayState, MainOverlayTab, BOSS_HP_WIN_HEIGHT,
};
use yysls_storage::{
    create_parsed_from_source, create_upload_package, inspect_package,
    UploadFormatLimits, PARSED_MODE,
};

use crate::collector_engine::resolve_resources_root;
use crate::uploader_ui::render_uploader_preview_png;

/// Headless Direct2D UI verification: renders all overlays (Main DPS, Main Qi, Main Mechanic row,
/// Buff unlocked, Buff locked transparent, Boss HP normal + 愁铃客 split + Qi + markers) to PNGs!
pub fn run_verify_ui(out_dir: &Path) -> Result<()> {
    fs::create_dir_all(out_dir)?;
    let ctx = D2dContext::new()?;
    let mut surf = ctx.create_surface(730, 360)?;

    let sample_view = OverlayEncounterView {
        encounter_id: "verify:1".into(),
        title: "无相皇（挑战模式）".into(),
        zone_name: "镇守".into(),
        active: true,
        duration_seconds: Some(23.333),
        duration_text: "00:23".into(),
        total_damage: 2_011_822.0,
        total_dps: Some(86_223.0),
        attribution_status: "estimated".into(),
        retained: false,
        qi_status: "ok".into(),
        qi_damage: Some(1_840.0),
        qi_dps: Some(79.0),
        qi_reason: None,
        actors: vec![
            OverlayActorRow {
                id: "p1".into(),
                name: "无名剑客".into(),
                school_name: Some("鸣金·虹".into()),
                school_color: "#e2b25c".into(),
                is_mechanic: false,
                damage: 812_450.0,
                dps: Some(34_820.0),
                damage_percent: Some(40.4),
                heal: 0.0,
                absorb_dmg: 0.0,
                rdps: Some(36_410.0),
                dps_given: Some(3_120.0),
                dps_taken: Some(1_530.0),
                mechanic_damage: 0.0,
                qi_damage: Some(920.0),
                qi_dps: Some(39.4),
                coverage_label: String::new(),
            },
            OverlayActorRow {
                id: "p2".into(),
                name: "陌刀游侠".into(),
                school_name: Some("裂石·威".into()),
                school_color: "#d47656".into(),
                is_mechanic: false,
                damage: 645_200.0,
                dps: Some(27_652.0),
                damage_percent: Some(32.1),
                heal: 12_000.0,
                absorb_dmg: 0.0,
                rdps: Some(25_980.0),
                dps_given: Some(1_150.0),
                dps_taken: Some(2_822.0),
                mechanic_damage: 0.0,
                qi_damage: Some(640.0),
                qi_dps: Some(27.4),
                coverage_label: String::new(),
            },
            OverlayActorRow {
                id: "p3".into(),
                name: "青溪医者".into(),
                school_name: Some("牵丝·霖".into()),
                school_color: "#63b8a6".into(),
                is_mechanic: false,
                damage: 554_172.0,
                dps: Some(23_751.0),
                damage_percent: Some(27.5),
                heal: 342_000.0,
                absorb_dmg: 0.0,
                rdps: Some(21_333.0),
                dps_given: Some(4_900.0),
                dps_taken: Some(7_318.0),
                mechanic_damage: 0.0,
                qi_damage: Some(280.0),
                qi_dps: Some(12.0),
                coverage_label: String::new(),
            },
            OverlayActorRow {
                id: "mechanic:xueji".into(),
                name: "血祭".into(),
                school_name: None,
                school_color: "#bd5a76".into(),
                is_mechanic: true,
                damage: 0.0,
                dps: Some(0.0),
                damage_percent: Some(0.0),
                heal: 0.0,
                absorb_dmg: 0.0,
                rdps: Some(2_500.0),
                dps_given: Some(2_500.0),
                dps_taken: None,
                mechanic_damage: 0.0,
                qi_damage: None,
                qi_dps: None,
                coverage_label: String::new(),
            },
        ],
    };

    // 1. Main DPS/rDPS overlay (default + optional Given/Taken enabled)
    let mut main_state = MainOverlayState {
        mode: "replay".into(),
        locked: false,
        tab: MainOverlayTab::Damage,
        show_given: false,
        show_taken: false,
        scroll_offset: 0,
        service_message: "实时采集中".into(),
        service_detail: String::new(),
        view: Some(sample_view),
    };
    render_main_overlay(&ctx, &mut surf, 730, 260, &main_state)?;
    surf.save_png(&out_dir.join("main-dps.png"))?;

    main_state.show_given = true;
    main_state.show_taken = true;
    render_main_overlay(&ctx, &mut surf, 730, 260, &main_state)?;
    surf.save_png(&out_dir.join("main-dps-given-taken.png"))?;

    // 2. Main Qi tab (verifies mechanic row & Given/Taken toggles hidden on Qi tab)
    main_state.tab = MainOverlayTab::Qi;
    render_main_overlay(&ctx, &mut surf, 730, 260, &main_state)?;
    surf.save_png(&out_dir.join("main-qi.png"))?;

    // 3. Buff Monitor (unlocked + locked transparent)
    let mut buff_state = BuffOverlayState {
        configured_count: 4,
        locked: false,
        snapshot: BuffMonitorSnapshot {
            status: "active".into(),
            subject: Some("p1".into()),
            manual_subject: false,
            boss_name: Some("无相皇".into()),
            buffs: vec![
                MonitorBuffItem {
                    key: "shuogu".into(),
                    style: "shuogu".into(),
                    order: 0,
                    target: "self".into(),
                    target_name: None,
                    id: "1".into(),
                    name: "烁鼓".into(),
                    variant: "+12% 攻击".into(),
                    duration_seconds: Some(12.0),
                    remaining_seconds: Some(8.2),
                    stacks: None,
                    phase: None,
                    estimated: false,
                    uncertain: false,
                },
                MonitorBuffItem {
                    key: "lin".into(),
                    style: "lin".into(),
                    order: 1,
                    target: "self".into(),
                    target_name: None,
                    id: "2".into(),
                    name: "增伤·霖".into(),
                    variant: "+24% 增伤".into(),
                    duration_seconds: Some(24.0),
                    remaining_seconds: Some(14.5),
                    stacks: None,
                    phase: None,
                    estimated: false,
                    uncertain: false,
                },
                MonitorBuffItem {
                    key: "bengjie".into(),
                    style: "bengjie".into(),
                    order: 2,
                    target: "boss".into(),
                    target_name: Some("无相皇".into()),
                    id: "3".into(),
                    name: "崩解".into(),
                    variant: "5 层".into(),
                    duration_seconds: Some(5.0),
                    remaining_seconds: Some(1.7),
                    stacks: Some(5),
                    phase: None,
                    estimated: false,
                    uncertain: false,
                },
                MonitorBuffItem {
                    key: "xueji".into(),
                    style: "xueji".into(),
                    order: 3,
                    target: "self".into(),
                    target_name: None,
                    id: "1870156".into(),
                    name: "血祭".into(),
                    variant: "+25% 独立增伤".into(),
                    duration_seconds: Some(18.0),
                    remaining_seconds: Some(10.0),
                    stacks: None,
                    phase: Some("active".into()),
                    estimated: false,
                    uncertain: false,
                },
            ],
        },
    };
    let mock_area = windows::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    let unlocked_b = compute_buff_bounds(0, 0, mock_area, buff_state.snapshot.buffs.len(), false);
    render_buff_overlay(
        &ctx,
        &mut surf,
        unlocked_b.width as u32,
        unlocked_b.height as u32,
        &buff_state,
    )?;
    surf.save_png(&out_dir.join("buff-unlocked.png"))?;

    buff_state.locked = true;
    let locked_b = compute_buff_bounds(0, 0, mock_area, buff_state.snapshot.buffs.len(), true);
    render_buff_overlay(
        &ctx,
        &mut surf,
        locked_b.width as u32,
        locked_b.height as u32,
        &buff_state,
    )?;
    surf.save_png(&out_dir.join("buff-locked.png"))?;

    // 4. Boss HP normal & 愁铃客 dual split + Qi + markers
    let boss_normal = BossHpOverlayState {
        locked: false,
        hover_marker_key: None,
        dragging_marker_key: None,
        markers: vec![
            BossHpMarker { id: "m1".into(), percent: 70.0 },
            BossHpMarker { id: "m2".into(), percent: 35.5 },
        ],
        snapshot: BossHpSnapshot {
            active: true,
            status: "in-battle".into(),
            boss_actor_hash: Some("b1".into()),
            boss_name: Some("无相皇（挑战模式）".into()),
            hp: Some(14_250_000.0),
            hp_max: Some(20_000_000.0),
            percent: Some(71.25),
            split: None,
            qi: Some(BossQiReading {
                current: 42.5,
                weak: false,
                extra_ms: None,
                remaining_tenths: None,
            }),
        },
    };
    render_boss_hp_overlay(&ctx, &mut surf, 720, BOSS_HP_WIN_HEIGHT as u32, &boss_normal)?;
    surf.save_png(&out_dir.join("boss-hp-normal.png"))?;

    let boss_split = BossHpOverlayState {
        locked: false,
        hover_marker_key: None,
        dragging_marker_key: None,
        markers: vec![
            BossHpMarker { id: "m1".into(), percent: 70.0 },
            BossHpMarker { id: "m2".into(), percent: 30.0 },
        ],
        snapshot: BossHpSnapshot {
            active: true,
            status: "in-battle".into(),
            boss_actor_hash: Some("b1".into()),
            boss_name: Some("愁铃客".into()),
            hp: Some(6_800_000.0),
            hp_max: Some(10_000_000.0),
            percent: Some(68.0),
            split: Some(SplitHpReading {
                real: Some(HpBarReading {
                    boss_actor_hash: "b1".into(),
                    hp: 6_800_000.0,
                    hp_max: 10_000_000.0,
                    percent: 68.0,
                    observed_at: None,
                }),
                fake: Some(HpBarReading {
                    boss_actor_hash: "b2".into(),
                    hp: 4_520_000.0,
                    hp_max: 10_000_000.0,
                    percent: 45.2,
                    observed_at: None,
                }),
            }),
            qi: Some(BossQiReading {
                current: 0.0,
                weak: true,
                extra_ms: Some(1500),
                remaining_tenths: Some(42),
            }),
        },
    };
    render_boss_hp_overlay(&ctx, &mut surf, 780, BOSS_HP_WIN_HEIGHT as u32, &boss_split)?;
    surf.save_png(&out_dir.join("boss-hp-split.png"))?;

    // 5. Modern dark Buff Settings dialog & Uploader Workbench previews
    eprintln!("verify-ui: rendering buff-settings.png...");
    render_buff_settings_preview_png(&out_dir.join("buff-settings.png"))?;
    eprintln!("verify-ui: rendering uploader-workbench.png...");
    let res_root = resolve_resources_root();
    render_uploader_preview_png(&res_root, &out_dir.join("uploader-workbench.png"))?;
    crate::home::render_previews(&res_root,out_dir)?;
    eprintln!("verify-ui: all previews rendered.");

    let report = json!({
        "passed": true,
        "renderer": "Direct2D-1.0 + DirectWrite + WIC + Obsidian Dark Win32",
        "files": [
            "main-dps.png",
            "main-dps-given-taken.png",
            "main-qi.png",
            "buff-unlocked.png",
            "buff-locked.png",
            "boss-hp-normal.png",
            "boss-hp-split.png",
            "buff-settings.png",
            "uploader-workbench.png",
            "home-overview.png",
            "home-history.png",
            "home-login.png",
            "home-reports.png",
            "home-detail.png",
            "home-settings.png"
        ]
    });
    fs::write(
        out_dir.join("ui-verify.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Draw the saved view through the ordinary renderer without an HWND, input
/// hooks or a desktop capture. Redact display names in this PNG only.
fn render_replay_preview(view: &OverlayEncounterView, out: &Path) -> Result<()> {
    let mut replay = view.clone();
    for (index, row) in replay.actors.iter_mut().enumerate() {
        if !row.is_mechanic { row.name = format!("角色 {:02}", index + 1); }
    }
    let height = 116 + replay.actors.len().clamp(4, 20) as u32 * 29;
    let state = MainOverlayState {
        mode: "replay".into(),
        show_given: true,
        show_taken: true,
        view: Some(replay),
        ..MainOverlayState::default()
    };
    let ctx = D2dContext::new()?;
    let mut surface = ctx.create_surface(860, height)?;
    render_main_overlay(&ctx, &mut surface, 860, height, &state)?;
    surface.save_png(out)
}

/// Golden-oracle verification against real saved `0.5.12` battle evidence directories!
pub fn run_verify_saved_capture(
    capture_dir: &Path, out_dir: &Path, preview: bool, retry: bool,
) -> Result<()> {
    fs::create_dir_all(out_dir)?;
    let resources_root = resolve_resources_root();
    let bundle = Arc::new(AppConfigBundle::load(&resources_root)?);
    let limits = UploadFormatLimits::from(&bundle.upload_format);

    let second = out_dir.join("verify-retry.parsed.yylogs");
    anyhow::ensure!(!retry || !second.try_exists()?, "choose a new output directory for retry verification");
    let image = out_dir.join("verify-overlay.png");
    anyhow::ensure!(!preview || !image.try_exists()?, "choose a new output directory for the preview");
    for name in ["verify-raw.yylogs", "verify.parsed.yylogs", "capture-verify.json"] {
        anyhow::ensure!(!out_dir.join(name).exists(), "choose a new output directory: {name} exists");
    }

    // 1. Package capture -> raw .yylogs -> inspect -> parsed .parsed.yylogs -> inspect
    let raw_pkg = out_dir.join("verify-raw.yylogs");
    let raw_res = create_upload_package(capture_dir, &raw_pkg, true, &limits, |_| {})?;
    let raw_info = inspect_package(&raw_pkg, &limits)?;
    raw_info.verify_members(|| false)?;

    let parsed_pkg = out_dir.join("verify.parsed.yylogs");
    let prep_ctx = crate::package_jobs::preparse_context(&bundle);
    let parsed_res = create_parsed_from_source(&raw_pkg, &parsed_pkg, None, true, &prep_ctx, |_| {})?;
    let parsed_info = inspect_package(&parsed_pkg, &limits)?;
    if retry {
        verify_rebuild(&raw_pkg, &second, &parsed_info, &prep_ctx.published_at)?;
    } else {
        parsed_info.verify_members(|| false)?;
    }
    anyhow::ensure!(parsed_info.mode.as_deref() == Some(PARSED_MODE), "wrong report mode");

    // Exercise both the cumulative stream and the same per-fight loader the tray uses.
    // A trailing empty row or unrelated counter in the next map is not the last saved fight.
    let (stat_rows, view) = crate::replay::replay_statistics(&bundle, capture_dir)?;
    let fights = crate::replay::saved_fights(&bundle, capture_dir)?;
    anyhow::ensure!(view.is_some() || !fights.is_empty(), "no usable combat statistics");
    if preview {
        if let Some(fight) = fights.last().or(view.as_ref()) {
            render_replay_preview(fight, &image)?;
        }
    }
    let report = json!({
        "passed": true,
        "captureDir": capture_dir,
        "verifiedRetry": retry,
        "rawPackageBytes": raw_res.bytes,
        "rawPackageFiles": raw_info.manifest.files.len(),
        "parsedPackageBytes": parsed_res.bytes,
        "parsedPackageFiles": parsed_info.manifest.files.len(),
        "sizeReductionPercent": if raw_res.bytes > 0 {
            ((1.0 - (parsed_res.bytes as f64 / raw_res.bytes as f64)) * 100.0 * 10.0).round() / 10.0
        } else { 0.0 },
        "statisticsRows": stat_rows,
        "fights": fights,
        "finalView": view,
    });
    fs::write(
        out_dir.join("capture-verify.json"),
        serde_json::to_string_pretty(&report)?,
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// Replay `evidence/p0/runtime-rpc-analysis/after-exit-final/statistics-verified.json` (an independent counter-only oracle).
pub fn run_verify_statistics_oracle(json_path: &Path) -> Result<()> {
    let resources_root = resolve_resources_root();
    let bundle = AppConfigBundle::load(&resources_root)?;
    let raw = fs::read_to_string(json_path)?;
    let doc: Value = serde_json::from_str(&raw)?;
    let stats = doc
        .get("stats")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("missing stats array"))?;

    let mut model = CombatModel::default();
    let schools = SchoolDisplayTracker::default();
    let identities = HashMap::new();
    let mut rdps = SimpleRdpsStream::new(
        "replay".into(),
        "oracle".into(),
        Some(None),
        &bundle.rdps_legacy,
    );
    let _personal = PersonalBuffEngine::from_raw(bundle.rdps_legacy.personal_buffs_raw.clone());
    let valid_presets = bundle.schema_profiles.valid_presets();

    for (i, r) in stats.iter().enumerate() {
        let npc = r.get("npc_no").and_then(Value::as_i64).unwrap_or(0);
        let tc = r.get("time_cost").and_then(Value::as_f64).unwrap_or(0.0);
        let obs = chrono::DateTime::from_timestamp_millis(1_792_262_212_000 + (i as i64) * 1000)
            .unwrap()
            .to_rfc3339();
        let actors: Vec<CumulativeCounterActor> = r
            .get("actors")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        Some(CumulativeCounterActor {
                            id_hash: a.get("actorHash")?.as_str()?.to_string(),
                            damage: a.get("damage").and_then(Value::as_f64).unwrap_or(0.0),
                            heal: a.get("heal").and_then(Value::as_f64).unwrap_or(0.0),
                            absorb_dmg: a.get("absorb_dmg").and_then(Value::as_f64).unwrap_or(0.0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        model.ingest_statistic("oracle", "replay", &obs, npc, tc, &actors, &identities, None, None);
        rdps.observe_statistic(
            &CumulativeCounterSnapshot {
                observed_at: obs,
                transport_record_ordinal: Some(i as u64),
                npc_no: npc,
                time_cost_seconds: tc,
                actors,
            },
            &bundle.scoped_catalog,
            &valid_presets,
        );
        if tc > 0.0 {
            break;
        }
    }

    let view = model
        .build_overlay_view(
            0.0,
            false,
            &identities,
            &schools,
            None,
            &bundle.rdps_legacy,
            &bundle.scoped_catalog,
            &bundle.encounter_display_names,
            &bundle.schema_profiles,
        )
        .ok_or_else(|| anyhow::anyhow!("no overlay view produced"))?;

    let out = json!({
        "passed": true,
        "totalDamage": view.total_damage.round(),
        "totalDps": view.total_dps.map(|d| d.round()),
        "durationSeconds": view.duration_seconds,
        "actorCount": view.actors.len(),
        "actors": view.actors.iter().map(|a| json!({
            "id": a.id,
            "damage": a.damage.round(),
            "dps": a.dps.map(|d| d.round()),
        })).collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

pub fn verify_all_schema_dictionaries() -> Result<Value> {
    let resources_root = resolve_resources_root();
    let bundle = AppConfigBundle::load(&resources_root)?;
    let catalog = &bundle.schema_profiles;
    let mut loaded = Vec::new();
    let mut bindings = Vec::new();
    bindings.push((None, None, &catalog.legacy_replay_profile_id));
    for (client, id) in &catalog.by_client_sha256 {
        bindings.push((Some(client.as_str()), None, id));
    }
    for (hd, clients) in &catalog.by_game_data_sha256 {
        for (client, id) in clients {
            bindings.push((Some(client.as_str()), Some(hd.as_str()), id));
        }
    }
    let mut verified = std::collections::BTreeMap::new();
    for (client, hd, id) in &bindings {
        let profile = catalog.profiles.get(*id)
            .ok_or_else(|| anyhow::anyhow!("unknown configured profile {id}"))?;
        let dict = catalog.load_dictionary(&resources_root, *client, *hd, None)?;
        anyhow::ensure!(&dict.id == *id && dict.count == profile.count && dict.sha256 == profile.sha256,
            "schema binding mismatch for {id}");
        // The legacy preset has a deliberately sparse table.
        anyhow::ensure!(!dict.by_index.is_empty(), "empty dictionary {id}");
        verified.insert(id.as_str(), json!({
            "id": id, "count": profile.count, "sha256": dict.sha256,
            "loadedCount": dict.count, "indexedRows": dict.by_index.len(),
        }));
    }
    anyhow::ensure!(verified.len() == catalog.profiles.len(), "unreachable schema profiles");
    loaded.extend(verified.into_values());
    Ok(json!({
        "passed": true,
        "appVersion": yysls_config::APP_VERSION,
        "updateChannel": bundle.update_channel.channel,
        "profileCount": loaded.len(),
        "bindingsChecked": bindings.len(),
        "baselinePhysical": bundle.baseline.profile.physical_penetration,
        "baselineAttribute": bundle.baseline.profile.attribute_penetration,
        "profiles": loaded,
    }))
}

fn verify_rebuild(
    raw: &Path,
    second: &Path,
    first: &yysls_storage::yylogs_pkg::PackageInfo,
    prepared_at: &str,
) -> Result<()> {
    // Reload the rules and reader as after restarting the uploader.
    // Only the original preparation time is shared between runs.
    let reloaded = AppConfigBundle::load(&resolve_resources_root())?;
    let mut again = crate::package_jobs::preparse_context(&reloaded);
    again.published_at = prepared_at.to_owned();
    create_parsed_from_source(raw, second, None, false, &again, |_| {})?;
    let repeated = inspect_package(second, &again.limits)?;
    anyhow::ensure!(first.fingerprint == repeated.fingerprint
        && first.verified_payload_sha256(|| false)? == repeated.verified_payload_sha256(|| false)?,
        "重新预解析未能复现同一份上传数据");
    Ok(())
}

/// Reuse a sealed selection for repeatable comparisons without copying its
/// raw data for every build. The caller supplies an unused report directory.
pub fn run_verify_preparse(source: &Path, output: &Path, retry: bool) -> Result<()> {
    let bundle = AppConfigBundle::load(&resolve_resources_root())?;
    let limits = UploadFormatLimits::from(&bundle.upload_format);
    let report = output.join("replay.parsed.yylogs");
    let second = output.join("verify-retry.parsed.yylogs");
    anyhow::ensure!(!report.try_exists()? && (!retry || !second.try_exists()?),
        "choose an unused output directory");
    let index = inspect_package(source, &limits)?;
    index.verify_members(|| false)?;
    let ctx = crate::package_jobs::preparse_context(&bundle);
    let parsed = create_parsed_from_source(source, &report, None, false, &ctx, |_| {})?;
    let info = inspect_package(&report, &limits)?;
    if retry {
        verify_rebuild(source, &second, &info, &ctx.published_at)?;
    } else {
        info.verify_members(|| false)?;
    }
    let is_battle = |p: &&String| p.starts_with("battles/") && p.ends_with("/battle.json");
    let source_ids: std::collections::BTreeSet<_> = index.by_path.keys().filter(is_battle).collect();
    let report_ids: std::collections::BTreeSet<_> = info.by_path.keys().filter(is_battle).collect();
    anyhow::ensure!(!source_ids.is_empty() && source_ids == report_ids, "replay fight mismatch");
    println!("{}", json!({"passed":true, "fights":source_ids.len(),
        "parsedBytes":parsed.bytes, "verifiedRetry":retry}));
    Ok(())
}

/// Round-trip a subset of an existing package or saved directory without a UI or any network calls.
pub fn run_verify_selection(source: &Path, selected: &[String], output: &Path) -> Result<()> {
    let bundle = AppConfigBundle::load(&resolve_resources_root())?;
    let limits = UploadFormatLimits::from(&bundle.upload_format);
    let mut input = yysls_storage::SourceReader::open(source, false, limits.clone())?;
    let path = output.join("verify-selection.yylogs");
    let report = output.join("verify-selection.parsed.yylogs");
    anyhow::ensure!(!path.exists() && !report.exists(), "choose an unused output directory");
    let raw = yysls_storage::export_filtered_package(&mut input, &path, selected, &limits, |_| {})?;
    let index = inspect_package(&path, &limits)?;
    index.verify_members(|| false)?;
    let ctx = crate::package_jobs::preparse_context(&bundle);
    let parsed = create_parsed_from_source(&path, &report, None, false, &ctx, |_| {})?;
    let info = inspect_package(&report, &limits)?;
    info.verify_members(|| false)?;
    let requested: std::collections::HashSet<_> = selected.iter().map(String::as_str).collect();
    for package in [&info, &index] {
        let paths: std::collections::HashSet<_> = package.by_path.keys()
            .filter_map(|p| p.strip_prefix("battles/")?.strip_suffix("/battle.json")).collect();
        anyhow::ensure!(paths == requested && !paths.is_empty(), "selected fight mismatch");
    }
    println!("{}", json!({"passed":true, "fights":requested.len(), "rawBytes":raw.bytes,
        "parsedBytes":parsed.bytes, "rawWarnings":raw.warnings.len()}));
    Ok(())
}

pub fn run_verify_configs() -> Result<()> {
    let v = verify_all_schema_dictionaries()?;
    println!("{}", serde_json::to_string_pretty(&v)?);
    Ok(())
}

pub fn resolve_arg_path(args: &[String], flag: &str) -> Option<PathBuf> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
}

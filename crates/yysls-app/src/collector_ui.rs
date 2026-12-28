use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use crossbeam_channel::{unbounded, Receiver};
use serde_json::Value;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    IsWindowVisible, LoadCursorW, PostQuitMessage, RegisterClassW, SetTimer, SetWindowPos,
    ShowWindow, TranslateMessage, HWND_TOPMOST, IDC_ARROW, MSG, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_HOTKEY,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONUP,
    WM_TIMER, WNDCLASSW, WS_POPUP,
};

use yysls_config::{AppConfigBundle, APP_VERSION};
use yysls_domain::attribution_stream::AttributionEstimateSnapshot;
use yysls_domain::boss_hp::{
    normalize_markers, read_boss_hp_markers, round_marker_percent, save_boss_hp_markers,
    BossHpMarker, MAX_MARKERS,
};
use yysls_domain::buff_monitor::{
    build_buff_groups, compact_monitor_selection, read_monitor_selection, save_monitor_selection,
    MonitorSelectionItem,
};
use yysls_domain::combat_model::{CombatModel, SchoolDisplayTracker};
use yysls_domain::encounter_meta::resolve_encounter_display_identity;
use yysls_overlay::{
    clamp_boss_hp_bounds, compute_buff_bounds, default_boss_hp_bounds, hit_test_boss_hp,
    hit_test_buff_overlay, hit_test_main_overlay, lparam_point, msg_confirm, msg_error, msg_info,
    msg_warn, open_buff_settings_dialog, overlay_ex_style, percent_from_client_x,
    register_global_hotkeys, render_boss_hp_overlay, render_buff_overlay, render_main_overlay,
    set_click_through, shell_open_path_or_url, shell_restart_elevated, show_boss_hp_context_menu,
    show_main_overlay_context_menu, to_wide, unregister_global_hotkeys, work_area_near, BossHpHit,
    BossHpMenuAction, BossHpOverlayState, BuffCatalogEntry, BuffOverlayHit, BuffOverlayState,
    BuffSettingsInput, D2dContext, HistoryMenuItem, LayeredSurface, MainOverlayColumnPrefs,
    MainOverlayHit, MainOverlayMenuAction, MainOverlayState, MainOverlayTab, TrayAction, TrayHost,
    TrayMenuState, WindowBounds, BOSS_HP_WIN_HEIGHT, HOTKEY_QUIT, HOTKEY_TOGGLE_LOCK,
    HOTKEY_TOGGLE_SHOW, WM_TRAY_ICON,
};
use yysls_storage::updater::{register_process_pid, unregister_process_pid};
use yysls_storage::{
    check_and_stage_update, CaptureLocationConfig, InstallContext, UpdateState,
};

use crate::collector_engine::{
    check_capture_environment, download_and_verify_npcap_installer, resolve_capture_root,
    run_live_capture_service, CollectorUiEvent,
};

const TIMER_UI_POLL: usize = 1;

#[derive(Debug, Clone)]
enum DragKind {
    MainMove { start_pt: POINT, orig: WindowBounds },
    MainResize { start_pt: POINT, orig: WindowBounds },
    BuffMove { start_pt: POINT, orig: WindowBounds },
    BossMove { start_pt: POINT, orig: WindowBounds },
    BossResizeLeft { start_pt: POINT, orig: WindowBounds },
    BossResizeRight { start_pt: POINT, orig: WindowBounds },
    BossMarker { id: String, side: String },
}

struct CollectorAppState {
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    d2d: D2dContext,
    hwnd_main: HWND,
    hwnd_buff: HWND,
    hwnd_boss: HWND,
    surf_main: LayeredSurface,
    surf_buff: LayeredSurface,
    surf_boss: LayeredSurface,
    bounds_main: WindowBounds,
    bounds_buff: WindowBounds,
    bounds_boss: WindowBounds,
    main_state: MainOverlayState,
    buff_state: BuffOverlayState,
    boss_state: BossHpOverlayState,
    selection: Arc<Mutex<Vec<MonitorSelectionItem>>>,
    manual_subject: Arc<Mutex<Option<String>>>,
    subjects: Vec<(String, String)>,
    tray: Option<TrayHost>,
    rx: Receiver<CollectorUiEvent>,
    rx_update: Receiver<UpdateState>,
    update_state: Option<UpdateState>,
    stop_flag: Arc<AtomicBool>,
    drag: Option<DragKind>,
    capture_active: bool,
}

thread_local! {
    static APP: RefCell<Option<CollectorAppState>> = const { RefCell::new(None) };
}

impl CollectorAppState {
    fn redraw_main(&mut self) {
        if render_main_overlay(
            &self.d2d,
            &mut self.surf_main,
            self.bounds_main.width.max(1) as u32,
            self.bounds_main.height.max(1) as u32,
            &self.main_state,
        )
        .is_ok()
        {
            let _ = self
                .surf_main
                .present_to_hwnd(self.hwnd_main, self.bounds_main.x, self.bounds_main.y);
        }
    }

    fn redraw_buff(&mut self) {
        let area = work_area_near(self.bounds_buff.x, self.bounds_buff.y);
        let next = compute_buff_bounds(
            self.bounds_buff.x,
            self.bounds_buff.y,
            area,
            self.buff_state.snapshot.buffs.len(),
            self.buff_state.locked,
        );
        self.bounds_buff.width = next.width;
        self.bounds_buff.height = next.height;
        if render_buff_overlay(
            &self.d2d,
            &mut self.surf_buff,
            self.bounds_buff.width.max(1) as u32,
            self.bounds_buff.height.max(1) as u32,
            &self.buff_state,
        )
        .is_ok()
        {
            let _ = self
                .surf_buff
                .present_to_hwnd(self.hwnd_buff, self.bounds_buff.x, self.bounds_buff.y);
        }
    }

    fn redraw_boss(&mut self) {
        if render_boss_hp_overlay(
            &self.d2d,
            &mut self.surf_boss,
            self.bounds_boss.width.max(1) as u32,
            self.bounds_boss.height.max(1) as u32,
            &self.boss_state,
        )
        .is_ok()
        {
            let _ = self
                .surf_boss
                .present_to_hwnd(self.hwnd_boss, self.bounds_boss.x, self.bounds_boss.y);
        }
    }

    fn toggle_main_lock(&mut self) {
        self.main_state.locked = !self.main_state.locked;
        set_click_through(self.hwnd_main, self.main_state.locked);
        self.redraw_main();
    }

    fn save_main_column_prefs(&self) {
        let prefs = MainOverlayColumnPrefs {
            show_given: self.main_state.show_given,
            show_taken: self.main_state.show_taken,
        };
        prefs.save(&self.data_root.join("overlay-columns.json"));
    }

    fn toggle_show_given(&mut self) {
        self.main_state.show_given = !self.main_state.show_given;
        self.save_main_column_prefs();
        self.redraw_main();
    }

    fn toggle_show_taken(&mut self) {
        self.main_state.show_taken = !self.main_state.show_taken;
        self.save_main_column_prefs();
        self.redraw_main();
    }

    fn toggle_buff_lock(&mut self) {
        self.buff_state.locked = !self.buff_state.locked;
        set_click_through(self.hwnd_buff, self.buff_state.locked);
        self.redraw_buff();
    }

    fn toggle_boss_lock(&mut self) {
        self.boss_state.locked = !self.boss_state.locked;
        set_click_through(self.hwnd_boss, self.boss_state.locked);
        self.redraw_boss();
    }

    fn build_buff_catalog(&self) -> Vec<BuffCatalogEntry> {
        build_buff_groups(
            &self.bundle.overlay_buffs,
            &self.bundle.monitor_buff_names,
            Some(&self.bundle.rdps_v49_display),
            true,
        )
        .into_iter()
        .map(|g| BuffCatalogEntry {
            key: g.key,
            name: g.name,
            ids: g.ids,
        })
        .collect()
    }

    fn build_history_menu(&self) -> Vec<HistoryMenuItem> {
        let mut entries: Vec<(String, String, PathBuf)> = Vec::new();
        let root = resolve_capture_root(&self.data_root);
        if let Ok(rd) = fs::read_dir(&root) {
            for sess in rd.flatten() {
                let bdir = sess.path().join("capture").join("battles");
                let Ok(brd) = fs::read_dir(&bdir) else {
                    continue;
                };
                for b in brd.flatten() {
                    let bjson = b.path().join("battle.json");
                    let latest = b.path().join("latest.json");
                    if !bjson.is_file() || !latest.is_file() {
                        continue;
                    }
                    if let Ok(raw) = fs::read_to_string(&bjson) {
                        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                            let start = val
                                .get("clock")
                                .and_then(|c| c.get("startObservedAt"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let npc = val
                                .get("statistics")
                                .and_then(|s| s.get("npcNo"))
                                .and_then(Value::as_i64)
                                .unwrap_or(0);
                            let ctx = val.get("clock").and_then(|c| c.get("identityContext"));
                            let gd = val
                                .get("source")
                                .and_then(|s| s.get("gameData"))
                                .and_then(|g| g.get("manifestSha256"))
                                .and_then(Value::as_str);
                            let boss = ctx
                                .and_then(|c| {
                                    resolve_encounter_display_identity(
                                        &self.bundle.scoped_catalog,
                                        &self.bundle.encounter_display_names,
                                        &self.bundle.schema_profiles,
                                        c,
                                        npc,
                                        gd,
                                    )
                                })
                                .map(|d| d.boss_name)
                                .unwrap_or_else(|| format!("Boss {npc}"));
                            let short_time = start.replace('T', " ");
                            let short_time = short_time.get(..19).unwrap_or(&short_time);
                            entries.push((start, format!("{short_time} · {boss}"), latest));
                        }
                    }
                }
            }
        }
        entries.sort_by(|a, b| b.0.cmp(&a.0));
        let mut out: Vec<HistoryMenuItem> = entries
            .into_iter()
            .take(20)
            .map(|(_, label, file)| HistoryMenuItem { label, file })
            .collect();
        let sample = self.resources_root.join("sample/latest.json");
        if sample.is_file() {
            out.push(HistoryMenuItem {
                label: "演示：已保存战斗记录".to_string(),
                file: sample,
            });
        }
        out
    }

    fn load_saved_latest_file(&mut self, file: &Path) {
        let Ok(raw) = fs::read_to_string(file) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let mut model = CombatModel::default();
        let mut schools = SchoolDisplayTracker::default();
        let mut ids = HashMap::new();
        let mut estimate: Option<AttributionEstimateSnapshot> = None;
        if let Some(parent) = file.parent() {
            if let Ok(iraw) = fs::read_to_string(parent.join("identities.json")) {
                if let Ok(iv) = serde_json::from_str::<Value>(&iraw) {
                    if let Some(arr) = iv.get("names").and_then(Value::as_array) {
                        for n in arr {
                            if let (Some(h), Some(name)) = (
                                n.get("idHash").and_then(Value::as_str),
                                n.get("name").and_then(Value::as_str),
                            ) {
                                ids.insert(h.to_string(), name.to_string());
                            }
                        }
                    }
                }
            }
            if let Ok(araw) = fs::read_to_string(parent.join("attribution-estimate.json")) {
                estimate = serde_json::from_str::<AttributionEstimateSnapshot>(&araw).ok();
            }
            if estimate.is_none() {
                if let Ok(braw) = fs::read_to_string(parent.join("battle.json")) {
                    if let Ok(bv) = serde_json::from_str::<Value>(&braw) {
                        if let Some(attr) = bv.get("attribution") {
                            estimate = serde_json::from_value::<AttributionEstimateSnapshot>(
                                attr.clone(),
                            )
                            .ok();
                        }
                    }
                }
            }
            if let Ok(sraw) = fs::read_to_string(parent.join("schools.json")) {
                if let Ok(smap) = serde_json::from_str(&sraw) {
                    schools.load_primary_map(smap);
                }
            }
        }
        let sid = val
            .get("source")
            .and_then(|s| s.get("sessionId"))
            .and_then(Value::as_str)
            .unwrap_or("saved");
        let gd_sha = val
            .get("source")
            .and_then(|s| s.get("gameData"))
            .and_then(|g| g.get("manifestSha256"))
            .and_then(Value::as_str);
        let obs = val.get("observedAt").and_then(Value::as_str).unwrap_or("");
        let npc = val.get("npcNo").and_then(Value::as_i64).unwrap_or(0);
        let tc = val.get("timeCostSeconds").and_then(Value::as_f64).unwrap_or(0.0);
        let actors: Vec<yysls_domain::attribution_stream::CumulativeCounterActor> = val
            .get("actors")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        Some(yysls_domain::attribution_stream::CumulativeCounterActor {
                            id_hash: a.get("idHash")?.as_str()?.to_string(),
                            damage: a.get("damage").and_then(Value::as_f64).unwrap_or(0.0),
                            heal: a.get("heal").and_then(Value::as_f64).unwrap_or(0.0),
                            absorb_dmg: a.get("absorbDmg").and_then(Value::as_f64).unwrap_or(0.0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let clk = val
            .get("encounterClock")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        model.ingest_statistic(
            sid,
            "replay",
            obs,
            npc,
            tc,
            &actors,
            &ids,
            clk.as_ref(),
            gd_sha,
        );
        let active_bundle = self.bundle.bundle_for_game_data(gd_sha);
        self.main_state.mode = "replay".to_string();
        self.main_state.scroll_offset = 0;
        self.main_state.view = model.build_overlay_view(
            0.0,
            false,
            &ids,
            &schools,
            estimate.as_ref(),
            active_bundle,
            &self.bundle.scoped_catalog,
            &self.bundle.encounter_display_names,
            &self.bundle.schema_profiles,
        );
        self.redraw_main();
    }

    fn apply_boss_hp_action(&mut self, action: BossHpMenuAction) {
        match action {
            BossHpMenuAction::AddMarker(pct) => {
                if self.boss_state.markers.len() < MAX_MARKERS {
                    if let Ok(r) = round_marker_percent(pct) {
                        let id = format!(
                            "m-{}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis())
                                .unwrap_or(0)
                        );
                        let mut next = self.boss_state.markers.clone();
                        next.push(BossHpMarker { id, percent: r });
                        if let Ok(saved) = save_boss_hp_markers(&self.data_root, next) {
                            self.boss_state.markers = saved;
                        }
                    }
                }
            }
            BossHpMenuAction::RemoveMarker(id) => {
                let next: Vec<BossHpMarker> = self
                    .boss_state
                    .markers
                    .iter()
                    .filter(|m| m.id != id)
                    .cloned()
                    .collect();
                if let Ok(saved) = save_boss_hp_markers(&self.data_root, next) {
                    self.boss_state.markers = saved;
                }
            }
            BossHpMenuAction::ClearMarkers => {
                if let Ok(saved) = save_boss_hp_markers(&self.data_root, Vec::new()) {
                    self.boss_state.markers = saved;
                }
            }
            BossHpMenuAction::ToggleLock => {
                self.toggle_boss_lock();
                return;
            }
            BossHpMenuAction::ResetBounds => {
                let _ = fs::remove_file(self.data_root.join("boss-hp-window.json"));
                self.bounds_boss = default_boss_hp_bounds();
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd_boss,
                        HWND_TOPMOST,
                        self.bounds_boss.x,
                        self.bounds_boss.y,
                        self.bounds_boss.width,
                        self.bounds_boss.height,
                        SWP_NOACTIVATE,
                    );
                }
            }
            BossHpMenuAction::Hide => unsafe {
                let _ = ShowWindow(self.hwnd_boss, SW_HIDE);
            },
        }
        self.redraw_boss();
    }

    fn handle_tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::ShowMain => unsafe {
                let _ = ShowWindow(self.hwnd_main, SW_SHOWNOACTIVATE);
                self.redraw_main();
            },
            TrayAction::ToggleMainLock => self.toggle_main_lock(),
            TrayAction::ToggleBuffWindow => unsafe {
                if IsWindowVisible(self.hwnd_buff).as_bool() {
                    let _ = ShowWindow(self.hwnd_buff, SW_HIDE);
                } else {
                    let _ = ShowWindow(self.hwnd_buff, SW_SHOWNOACTIVATE);
                    self.redraw_buff();
                }
            },
            TrayAction::ToggleBuffLock => self.toggle_buff_lock(),
            TrayAction::ToggleBossHpWindow => unsafe {
                if IsWindowVisible(self.hwnd_boss).as_bool() {
                    let _ = ShowWindow(self.hwnd_boss, SW_HIDE);
                } else {
                    let _ = ShowWindow(self.hwnd_boss, SW_SHOWNOACTIVATE);
                    self.redraw_boss();
                }
            },
            TrayAction::ToggleBossHpLock => self.toggle_boss_lock(),
            TrayAction::LiveCapture => {
                self.main_state.mode = "live".to_string();
                self.redraw_main();
            }
            TrayAction::SelectHistory(file) => self.load_saved_latest_file(&file),
            TrayAction::OpenFolder => {
                let dir = resolve_capture_root(&self.data_root);
                let _ = fs::create_dir_all(&dir);
                shell_open_path_or_url(&dir.to_string_lossy());
            }
            TrayAction::StatusAndVersion => {
                let up_note = self
                    .update_state
                    .as_ref()
                    .filter(|u| u.status == "ready")
                    .and_then(|u| u.target_version.as_ref())
                    .map(|v| format!("（新版本 v{v} 已下载就绪）"))
                    .unwrap_or_default();
                let detail = format!(
                    "{}\n版本 v{}（纯原生 Rust）{}\n{}\n记录目录：{}\nrDPS 为简化估算。未知个人增益和未支持条件不会冒充完整归因。",
                    self.main_state.service_message,
                    APP_VERSION,
                    up_note,
                    self.main_state.service_detail,
                    resolve_capture_root(&self.data_root).display()
                );
                msg_info(self.hwnd_main, "燕云 Logs", &detail);
            }
            TrayAction::CheckUpdate => {
                let product_dir = self
                    .resources_root
                    .parent()
                    .unwrap_or(&self.resources_root)
                    .to_path_buf();
                let ctx = InstallContext::resolve(product_dir, self.data_root.clone());
                match check_and_stage_update(&ctx, APP_VERSION, &self.bundle.update_channel) {
                    Ok(st) if st.status == "ready" => {
                        let ver = st.target_version.clone().unwrap_or_default();
                        self.update_state = Some(st);
                        if msg_confirm(
                            self.hwnd_main,
                            "重启完成更新",
                            &format!("新版本 v{ver} 已下载并验签完成，是否立即重启生效？"),
                        ) {
                            self.stop_flag.store(true, Ordering::SeqCst);
                            if let Ok(exe) = std::env::current_exe() {
                                let _ = std::process::Command::new(exe)
                                    .args(["--wait-pid", &std::process::id().to_string()])
                                    .spawn();
                            }
                            unsafe { PostQuitMessage(0) };
                        }
                    }
                    Ok(_) => {
                        msg_info(
                            self.hwnd_main,
                            "检查更新",
                            &format!("当前已是最新版本（v{APP_VERSION}）。"),
                        );
                    }
                    Err(e) => {
                        msg_warn(
                            self.hwnd_main,
                            "检查更新未完成",
                            &format!("暂时无法连接更新服务：\n{e}"),
                        );
                    }
                }
            }
            TrayAction::ApplyUpdate => {
                if msg_confirm(
                    self.hwnd_main,
                    "重启完成更新",
                    "增量更新已完成 Ed25519 签名与完整性校验。是否立即保存并重启生效？",
                ) {
                    self.stop_flag.store(true, Ordering::SeqCst);
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe)
                            .args(["--wait-pid", &std::process::id().to_string()])
                            .spawn();
                    }
                    unsafe { PostQuitMessage(0) };
                }
            }
            TrayAction::CheckRuntime => {
                let env = check_capture_environment();
                if env.npcap_present && env.device_count > 0 {
                    msg_info(self.hwnd_main, "采集环境检查", &env.detail);
                } else if env.npcap_present && env.needs_elevation {
                    if msg_confirm(
                        self.hwnd_main,
                        "采集需要管理员权限",
                        &format!("{}\n\n是否立即以管理员权限重新启动？", env.detail),
                    ) {
                        if let Ok(exe) = std::env::current_exe() {
                            shell_restart_elevated(&exe, "");
                        }
                        self.stop_flag.store(true, Ordering::SeqCst);
                        unsafe { PostQuitMessage(0) };
                    }
                } else if msg_confirm(
                    self.hwnd_main,
                    "首次使用：安装 Npcap 采集驱动",
                    "程序将从 Npcap 官网下载安装程序并验证数字签名。安装完成后重新启动采集器即可。\n\n是否立即下载官方安装器？",
                ) {
                    match download_and_verify_npcap_installer(&self.data_root) {
                        Ok(installer) => {
                            shell_open_path_or_url(&installer.to_string_lossy());
                        }
                        Err(e) => {
                            msg_error(
                                self.hwnd_main,
                                "下载驱动失败",
                                &format!("{e}\n\n请手动访问 https://npcap.com/#download 安装。"),
                            );
                        }
                    }
                }
            }
            TrayAction::RestartElevated => {
                if let Ok(exe) = std::env::current_exe() {
                    shell_restart_elevated(&exe, "");
                }
                self.stop_flag.store(true, Ordering::SeqCst);
                unsafe { PostQuitMessage(0) };
            }
            TrayAction::Quit => {
                self.stop_flag.store(true, Ordering::SeqCst);
                unsafe { PostQuitMessage(0) };
            }
        }
    }
}

unsafe extern "system" fn main_overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam.0 == TIMER_UI_POLL => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    let mut dirty_main = false;
                    let mut dirty_buff = false;
                    let mut dirty_boss = false;
                    while let Ok(ev) = app.rx.try_recv() {
                        match ev {
                            CollectorUiEvent::Status {
                                message,
                                detail,
                                capture_active,
                                ..
                            } => {
                                app.capture_active = capture_active;
                                app.main_state.service_message = message.clone();
                                app.main_state.service_detail = detail;
                                if let Some(ref tray) = app.tray {
                                    tray.set_tooltip(&format!("燕云 Logs · {message}"));
                                }
                                dirty_main = true;
                            }
                            CollectorUiEvent::MainView(v) => {
                                if app.main_state.mode == "live" {
                                    app.main_state.view = v;
                                    dirty_main = true;
                                }
                            }
                            CollectorUiEvent::BuffSnapshot(s) => {
                                app.buff_state.snapshot = s;
                                dirty_buff = true;
                            }
                            CollectorUiEvent::BossHpSnapshot(s) => {
                                app.boss_state.snapshot = s;
                                dirty_boss = true;
                            }
                            CollectorUiEvent::SubjectsUpdated(subs) => {
                                app.subjects = subs;
                            }
                        }
                    }
                    while let Ok(up) = app.rx_update.try_recv() {
                        if up.status == "ready" {
                            if let Some(ref tray) = app.tray {
                                if let Some(ref v) = up.target_version {
                                    tray.set_tooltip(&format!(
                                        "燕云 Logs · 新版 v{v} 已就绪"
                                    ));
                                }
                            }
                            app.update_state = Some(up);
                        }
                    }
                    if dirty_main {
                        app.redraw_main();
                    }
                    if dirty_buff {
                        app.redraw_buff();
                    }
                    if dirty_boss {
                        app.redraw_boss();
                    }
                }
            });
            return LRESULT(0);
        }
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    match id {
                        HOTKEY_TOGGLE_LOCK => app.toggle_main_lock(),
                        HOTKEY_TOGGLE_SHOW => {
                            if IsWindowVisible(app.hwnd_main).as_bool() {
                                let _ = ShowWindow(app.hwnd_main, SW_HIDE);
                            } else {
                                let _ = ShowWindow(app.hwnd_main, SW_SHOWNOACTIVATE);
                                app.redraw_main();
                            }
                        }
                        HOTKEY_QUIT => {
                            app.stop_flag.store(true, Ordering::SeqCst);
                            PostQuitMessage(0);
                        }
                        _ => {}
                    }
                }
            });
            return LRESULT(0);
        }
        WM_TRAY_ICON => {
            let evt = (lparam.0 & 0xffff) as u32;
            if evt == WM_LBUTTONDBLCLK {
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut() {
                        let _ = ShowWindow(app.hwnd_main, SW_SHOWNOACTIVATE);
                        app.redraw_main();
                    }
                });
            } else if evt == WM_RBUTTONUP {
                let action = APP.with(|cell| {
                    let guard = cell.borrow();
                    let app = guard.as_ref()?;
                    let tray = app.tray.as_ref()?;
                    let menu_state = TrayMenuState {
                        update_ready_version: app
                            .update_state
                            .as_ref()
                            .filter(|u| u.status == "ready")
                            .and_then(|u| u.target_version.clone()),
                        update_downloading_version: app
                            .update_state
                            .as_ref()
                            .filter(|u| u.status == "downloading")
                            .and_then(|u| u.target_version.clone()),
                        buff_visible: IsWindowVisible(app.hwnd_buff).as_bool(),
                        buff_locked: app.buff_state.locked,
                        boss_hp_visible: IsWindowVisible(app.hwnd_boss).as_bool(),
                        boss_hp_locked: app.boss_state.locked,
                        history: app.build_history_menu(),
                    };
                    tray.popup_menu(&menu_state)
                });
                if let Some(act) = action {
                    APP.with(|cell| {
                        if let Some(app) = cell.borrow_mut().as_mut() {
                            app.handle_tray_action(act);
                        }
                    });
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    let hit = hit_test_main_overlay(
                        x,
                        y,
                        app.bounds_main.width,
                        app.bounds_main.height,
                        app.main_state.locked,
                        app.main_state.tab,
                    );
                    match hit {
                        MainOverlayHit::TabDamage => {
                            app.main_state.tab = MainOverlayTab::Damage;
                            app.main_state.scroll_offset = 0;
                            app.redraw_main();
                        }
                        MainOverlayHit::TabQi => {
                            app.main_state.tab = MainOverlayTab::Qi;
                            app.main_state.scroll_offset = 0;
                            app.redraw_main();
                        }
                        MainOverlayHit::ToggleLock => app.toggle_main_lock(),
                        MainOverlayHit::HideWindow => {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                        MainOverlayHit::ToggleGiven => app.toggle_show_given(),
                        MainOverlayHit::ToggleTaken => app.toggle_show_taken(),
                        MainOverlayHit::ResizeBottomRight => {
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            app.drag = Some(DragKind::MainResize {
                                start_pt: pt,
                                orig: app.bounds_main,
                            });
                            SetCapture(hwnd);
                        }
                        MainOverlayHit::DragHeader | MainOverlayHit::Body => {
                            if !app.main_state.locked {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                app.drag = Some(DragKind::MainMove {
                                    start_pt: pt,
                                    orig: app.bounds_main,
                                });
                                SetCapture(hwnd);
                            }
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    let Some(drag) = app.drag.clone() else {
                        return;
                    };
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    match drag {
                        DragKind::MainMove { start_pt, orig } => {
                            app.bounds_main.x = orig.x + (pt.x - start_pt.x);
                            app.bounds_main.y = orig.y + (pt.y - start_pt.y);
                            let _ = SetWindowPos(
                                hwnd,
                                HWND_TOPMOST,
                                app.bounds_main.x,
                                app.bounds_main.y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                            );
                        }
                        DragKind::MainResize { start_pt, orig } => {
                            app.bounds_main.width =
                                (orig.width + (pt.x - start_pt.x)).clamp(460, 1600);
                            app.bounds_main.height =
                                (orig.height + (pt.y - start_pt.y)).clamp(180, 1000);
                            app.redraw_main();
                        }
                        _ => {}
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if app.drag.take().is_some() {
                        let _ = ReleaseCapture();
                        app.bounds_main.save(&app.data_root.join("window.json"));
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if app.main_state.locked {
                        return;
                    }
                    let total_rows = app
                        .main_state
                        .view
                        .as_ref()
                        .map(|v| {
                            v.actors
                                .iter()
                                .filter(|a| !(app.main_state.tab == MainOverlayTab::Qi && a.is_mechanic))
                                .count()
                        })
                        .unwrap_or(0);
                    let body_h = (app.bounds_main.height as f32 - 60.0 - 30.0).max(27.0);
                    let visible = ((body_h + 2.0) / 29.0).floor().max(1.0) as usize;
                    let max_scroll = total_rows.saturating_sub(visible);
                    let prev = app.main_state.scroll_offset;
                    let next = if delta > 0 {
                        prev.saturating_sub(1)
                    } else if delta < 0 {
                        (prev + 1).min(max_scroll)
                    } else {
                        prev
                    };
                    if next != prev {
                        app.main_state.scroll_offset = next;
                        app.redraw_main();
                    }
                }
            });
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let menu_action = APP.with(|cell| {
                let guard = cell.borrow();
                let app = guard.as_ref()?;
                if app.main_state.locked || app.main_state.tab != MainOverlayTab::Damage {
                    return None;
                }
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                show_main_overlay_context_menu(
                    hwnd,
                    pt,
                    app.main_state.show_given,
                    app.main_state.show_taken,
                    app.main_state.locked,
                )
            });
            if let Some(act) = menu_action {
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut() {
                        match act {
                            MainOverlayMenuAction::ToggleGiven => app.toggle_show_given(),
                            MainOverlayMenuAction::ToggleTaken => app.toggle_show_taken(),
                            MainOverlayMenuAction::ToggleLock => app.toggle_main_lock(),
                            MainOverlayMenuAction::HideWindow => {
                                let _ = ShowWindow(hwnd, SW_HIDE);
                            }
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return LRESULT(0);
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn buff_overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            let open_settings = APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    match hit_test_buff_overlay(x, y, app.bounds_buff.width, app.buff_state.locked) {
                        BuffOverlayHit::SettingsButton => {
                            return Some(BuffSettingsInput {
                                catalog: app.build_buff_catalog(),
                                selection: app.selection.lock().unwrap().clone(),
                                subjects: app.subjects.clone(),
                                current_subject: app.manual_subject.lock().unwrap().clone(),
                                capture_folder: resolve_capture_root(&app.data_root),
                            });
                        }
                        BuffOverlayHit::DragArea => {
                            if !app.buff_state.locked {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                app.drag = Some(DragKind::BuffMove {
                                    start_pt: pt,
                                    orig: app.bounds_buff,
                                });
                                SetCapture(hwnd);
                            }
                        }
                    }
                }
                None
            });
            if let Some(input) = open_settings {
                if let Some(res) = open_buff_settings_dialog(hwnd, input) {
                    APP.with(|cell| {
                        if let Some(app) = cell.borrow_mut().as_mut() {
                            let groups = build_buff_groups(
                                &app.bundle.overlay_buffs,
                                &app.bundle.monitor_buff_names,
                                Some(&app.bundle.rdps_v49_display),
                                true,
                            );
                            let compacted = compact_monitor_selection(&res.selection, &groups);
                            let _ = save_monitor_selection(&app.data_root, &compacted);
                            app.buff_state.configured_count = compacted.len();
                            *app.selection.lock().unwrap() = compacted;
                            *app.manual_subject.lock().unwrap() = res.subject;
                            if let Some(dir) = res.new_capture_folder {
                                let _ = CaptureLocationConfig::save(&app.data_root, &dir);
                            }
                            app.redraw_buff();
                        }
                    });
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if let Some(DragKind::BuffMove { start_pt, orig }) = app.drag {
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        app.bounds_buff.x = orig.x + (pt.x - start_pt.x);
                        app.bounds_buff.y = orig.y + (pt.y - start_pt.y);
                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            app.bounds_buff.x,
                            app.bounds_buff.y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                        );
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if app.drag.take().is_some() {
                        let _ = ReleaseCapture();
                        app.bounds_buff.save(&app.data_root.join("buff-window.json"));
                    }
                }
            });
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe extern "system" fn boss_hp_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if app.boss_state.locked {
                        return;
                    }
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    match hit_test_boss_hp(x, y, app.bounds_boss.width, &app.boss_state) {
                        BossHpHit::ResizeLeft => {
                            app.drag = Some(DragKind::BossResizeLeft {
                                start_pt: pt,
                                orig: app.bounds_boss,
                            });
                            SetCapture(hwnd);
                        }
                        BossHpHit::ResizeRight => {
                            app.drag = Some(DragKind::BossResizeRight {
                                start_pt: pt,
                                orig: app.bounds_boss,
                            });
                            SetCapture(hwnd);
                        }
                        BossHpHit::Marker { key, id, side } => {
                            app.boss_state.dragging_marker_key = Some(key);
                            app.drag = Some(DragKind::BossMarker { id, side });
                            SetCapture(hwnd);
                            app.redraw_boss();
                        }
                        BossHpHit::Track => {
                            app.drag = Some(DragKind::BossMove {
                                start_pt: pt,
                                orig: app.bounds_boss,
                            });
                            SetCapture(hwnd);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let (x, y) = lparam_point(lparam);
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if let Some(drag) = app.drag.clone() {
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        match drag {
                            DragKind::BossMove { start_pt, orig } => {
                                app.bounds_boss = clamp_boss_hp_bounds(WindowBounds {
                                    x: orig.x + (pt.x - start_pt.x),
                                    y: orig.y + (pt.y - start_pt.y),
                                    width: orig.width,
                                    height: BOSS_HP_WIN_HEIGHT,
                                });
                                let _ = SetWindowPos(
                                    hwnd,
                                    HWND_TOPMOST,
                                    app.bounds_boss.x,
                                    app.bounds_boss.y,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                                );
                            }
                            DragKind::BossResizeLeft { start_pt, orig } => {
                                let dx = pt.x - start_pt.x;
                                let next_w = (orig.width - dx).clamp(240, 2400);
                                let applied = orig.width - next_w;
                                app.bounds_boss = clamp_boss_hp_bounds(WindowBounds {
                                    x: orig.x + applied,
                                    y: orig.y,
                                    width: next_w,
                                    height: BOSS_HP_WIN_HEIGHT,
                                });
                                app.redraw_boss();
                            }
                            DragKind::BossResizeRight { start_pt, orig } => {
                                let dx = pt.x - start_pt.x;
                                app.bounds_boss = clamp_boss_hp_bounds(WindowBounds {
                                    x: orig.x,
                                    y: orig.y,
                                    width: (orig.width + dx).clamp(240, 2400),
                                    height: BOSS_HP_WIN_HEIGHT,
                                });
                                app.redraw_boss();
                            }
                            DragKind::BossMarker { id, side } => {
                                let split = app.boss_state.snapshot.active
                                    && app.boss_state.snapshot.split.is_some();
                                let snap_int = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                                let pct = percent_from_client_x(
                                    x,
                                    app.bounds_boss.width,
                                    split,
                                    Some(&side),
                                    snap_int,
                                );
                                if let Some(m) = app.boss_state.markers.iter_mut().find(|m| m.id == id) {
                                    m.percent = pct;
                                }
                                app.redraw_boss();
                            }
                            _ => {}
                        }
                    } else if !app.boss_state.locked {
                        let next_hover = match hit_test_boss_hp(x, y, app.bounds_boss.width, &app.boss_state) {
                            BossHpHit::Marker { key, .. } => Some(key),
                            _ => None,
                        };
                        if app.boss_state.hover_marker_key != next_hover {
                            app.boss_state.hover_marker_key = next_hover;
                            app.redraw_boss();
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if let Some(drag) = app.drag.take() {
                        let _ = ReleaseCapture();
                        match drag {
                            DragKind::BossMarker { .. } => {
                                app.boss_state.dragging_marker_key = None;
                                if let Ok(norm) = normalize_markers(app.boss_state.markers.clone()) {
                                    if let Ok(saved) = save_boss_hp_markers(&app.data_root, norm) {
                                        app.boss_state.markers = saved;
                                    }
                                }
                                app.redraw_boss();
                            }
                            DragKind::BossMove { .. }
                            | DragKind::BossResizeLeft { .. }
                            | DragKind::BossResizeRight { .. } => {
                                app.bounds_boss
                                    .save(&app.data_root.join("boss-hp-window.json"));
                            }
                            _ => {}
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if app.main_state.locked {
                        return;
                    }
                    let total_rows = app
                        .main_state
                        .view
                        .as_ref()
                        .map(|v| {
                            v.actors
                                .iter()
                                .filter(|a| !(app.main_state.tab == MainOverlayTab::Qi && a.is_mechanic))
                                .count()
                        })
                        .unwrap_or(0);
                    let body_h = (app.bounds_main.height as f32 - 60.0 - 30.0).max(27.0);
                    let visible = ((body_h + 2.0) / 29.0).floor().max(1.0) as usize;
                    let max_scroll = total_rows.saturating_sub(visible);
                    let prev = app.main_state.scroll_offset;
                    let next = if delta > 0 {
                        prev.saturating_sub(1)
                    } else if delta < 0 {
                        (prev + 1).min(max_scroll)
                    } else {
                        prev
                    };
                    if next != prev {
                        app.main_state.scroll_offset = next;
                        app.redraw_main();
                    }
                }
            });
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let (x, y) = lparam_point(lparam);
            let menu_action = APP.with(|cell| {
                let guard = cell.borrow();
                let app = guard.as_ref()?;
                if app.boss_state.locked {
                    return None;
                }
                let split = app.boss_state.snapshot.active && app.boss_state.snapshot.split.is_some();
                let click_pct = percent_from_client_x(x, app.bounds_boss.width, split, None, false);
                let target_marker = match hit_test_boss_hp(x, y, app.bounds_boss.width, &app.boss_state) {
                    BossHpHit::Marker { id, .. } => {
                        app.boss_state.markers.iter().find(|m| m.id == id)
                    }
                    _ => None,
                };
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                show_boss_hp_context_menu(
                    hwnd,
                    pt,
                    click_pct,
                    target_marker,
                    app.boss_state.markers.len(),
                )
            });
            if let Some(act) = menu_action {
                APP.with(|cell| {
                    if let Some(app) = cell.borrow_mut().as_mut() {
                        app.apply_boss_hp_action(act);
                    }
                });
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub fn run_collector_app(resources_root: PathBuf, data_root: PathBuf) -> Result<()> {
    // Enforce single-instance collector
    let mutex_name = to_wide("Local\\YyslsLogsRustCollectorSingleton");
    let _mutex = unsafe { CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr()))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(());
    }

    fs::create_dir_all(&data_root)?;
    let bundle = Arc::new(AppConfigBundle::load(&resources_root)?);
    let d2d = D2dContext::new()?;

    let product_dir = resources_root
        .parent()
        .unwrap_or(&resources_root)
        .to_path_buf();
    let install_ctx = InstallContext::resolve(product_dir, data_root.clone());
    register_process_pid(&install_ctx.updates_root, "collector");

    let hinst = unsafe { GetModuleHandleW(None)? };
    let register = |name: &str, proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT| {
        let w = to_wide(name);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: PCWSTR(w.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }
        w
    };

    let cls_main = register("YyslsMainOverlayCls", main_overlay_wndproc);
    let cls_buff = register("YyslsBuffOverlayCls", buff_overlay_wndproc);
    let cls_boss = register("YyslsBossHpOverlayCls", boss_hp_wndproc);

    let bounds_main = WindowBounds::load(
        &data_root.join("window.json"),
        WindowBounds {
            x: 80,
            y: 100,
            width: 730,
            height: 360,
        },
    );
    let bounds_buff = WindowBounds::load(
        &data_root.join("buff-window.json"),
        WindowBounds {
            x: 830,
            y: 100,
            width: 288,
            height: 110,
        },
    );
    let bounds_boss = clamp_boss_hp_bounds(WindowBounds::load(
        &data_root.join("boss-hp-window.json"),
        default_boss_hp_bounds(),
    ));

    let make_overlay = |cls: &[u16], title: &str, b: WindowBounds, skip_taskbar: bool| -> Result<HWND> {
        let tw = to_wide(title);
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(overlay_ex_style(false, skip_taskbar)),
                PCWSTR(cls.as_ptr()),
                PCWSTR(tw.as_ptr()),
                WS_POPUP,
                b.x,
                b.y,
                b.width,
                b.height,
                HWND::default(),
                None,
                hinst,
                None,
            )
            .map_err(|e| anyhow!("CreateWindowExW({title}) failed: {e}"))
        }
    };

    let hwnd_main = make_overlay(&cls_main, "燕云 Logs · Kagerou", bounds_main, false)?;
    let hwnd_buff = make_overlay(&cls_buff, "燕云 Logs · Buff 提示", bounds_buff, true)?;
    let hwnd_boss = make_overlay(&cls_boss, "燕云 Logs · Boss 血条", bounds_boss, true)?;

    let icon_path = [
        resources_root.join("logo.ico"),
        resources_root.join("app/assets/logo.ico"),
        resources_root.join("../logo.ico"),
    ]
    .into_iter()
    .find(|p| p.is_file());

    let tray = TrayHost::new(
        hwnd_main,
        icon_path.as_deref(),
        "燕云 Logs · Ctrl+Shift+F8锁定 · Ctrl+Shift+F9显示",
    );
    let _hotkeys = register_global_hotkeys(hwnd_main);

    let sel_items = read_monitor_selection(&data_root, &bundle.overlay_buffs);
    let configured_count = sel_items.len();
    let selection = Arc::new(Mutex::new(sel_items));
    let manual_subject: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let markers = read_boss_hp_markers(&data_root);

    let (tx, rx) = unbounded();
    let (tx_up, rx_up) = unbounded();
    let stop_flag = Arc::new(AtomicBool::new(false));

    // Spawn passive live capture thread
    {
        let stop = Arc::clone(&stop_flag);
        let bundle_c = Arc::clone(&bundle);
        let res_c = resources_root.clone();
        let data_c = data_root.clone();
        let sel_c = Arc::clone(&selection);
        let subj_c = Arc::clone(&manual_subject);
        std::thread::spawn(move || {
            run_live_capture_service(stop, tx, bundle_c, res_c, data_c, sel_c, subj_c);
        });
    }

    // Spawn background Ed25519 update checker
    {
        let ctx_c = install_ctx.clone();
        let chan = bundle.update_channel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(3500));
            if let Ok(st) = check_and_stage_update(&ctx_c, APP_VERSION, &chan) {
                let _ = tx_up.send(st);
            }
        });
    }

    let surf_main = d2d.create_surface(bounds_main.width as u32, bounds_main.height as u32)?;
    let surf_buff = d2d.create_surface(bounds_buff.width as u32, bounds_buff.height as u32)?;
    let surf_boss = d2d.create_surface(bounds_boss.width as u32, bounds_boss.height as u32)?;

    let col_prefs = MainOverlayColumnPrefs::load(&data_root.join("overlay-columns.json"));
    let mut state = CollectorAppState {
        bundle,
        resources_root,
        data_root,
        d2d,
        hwnd_main,
        hwnd_buff,
        hwnd_boss,
        surf_main,
        surf_buff,
        surf_boss,
        bounds_main,
        bounds_buff,
        bounds_boss,
        main_state: MainOverlayState {
            show_given: col_prefs.show_given,
            show_taken: col_prefs.show_taken,
            ..Default::default()
        },
        buff_state: BuffOverlayState {
            configured_count,
            ..Default::default()
        },
        boss_state: BossHpOverlayState {
            markers,
            ..Default::default()
        },
        selection,
        manual_subject,
        subjects: Vec::new(),
        tray: Some(tray),
        rx,
        rx_update: rx_up,
        update_state: None,
        stop_flag: Arc::clone(&stop_flag),
        drag: None,
        capture_active: false,
    };

    state.redraw_main();
    state.redraw_buff();
    state.redraw_boss();

    APP.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });

    unsafe {
        let _ = ShowWindow(hwnd_main, SW_SHOWNOACTIVATE);
        let _ = ShowWindow(hwnd_buff, SW_SHOWNOACTIVATE);
        let _ = ShowWindow(hwnd_boss, SW_SHOWNOACTIVATE);
        SetTimer(hwnd_main, TIMER_UI_POLL, 100, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        unregister_global_hotkeys(hwnd_main);
        let _ = DestroyWindow(hwnd_boss);
        let _ = DestroyWindow(hwnd_buff);
        let _ = DestroyWindow(hwnd_main);
    }

    stop_flag.store(true, Ordering::SeqCst);
    APP.with(|cell| {
        let _ = cell.borrow_mut().take();
    });
    unregister_process_pid(&install_ctx.updates_root, "collector");
    Ok(())
}

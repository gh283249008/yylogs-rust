use std::cell::RefCell;
use std::fs;
use std::rc::Rc;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetTimer, SetWindowPos,
    ShowWindow, TranslateMessage, HWND_TOPMOST, IDC_ARROW, MSG, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_HOTKEY,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONUP,
    MA_NOACTIVATE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_DISPLAYCHANGE, WM_MOUSEACTIVATE,
    WM_APP, WM_TIMER, WNDCLASSW, WS_POPUP,
};

use yysls_config::{AppConfigBundle, APP_VERSION};
use yysls_domain::boss_hp::{
    normalize_markers, read_boss_hp_markers, round_marker_percent, save_boss_hp_markers,
    BossHpMarker, MAX_MARKERS,
};
use yysls_domain::buff_monitor::{
    build_buff_groups, compact_monitor_selection, read_monitor_selection, save_monitor_selection,
    MonitorSelectionItem,
};
use yysls_domain::encounter_meta::resolve_encounter_display_identity;
use yysls_overlay::{
    clamp_boss_hp_bounds, compute_buff_bounds, default_boss_hp_bounds, hit_test_boss_hp,
    hit_test_buff_overlay, hit_test_main_overlay, lparam_point, msg_confirm, msg_info,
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
    check_capture_environment, resolve_capture_root,
    run_live_capture_service, CollectorDisplay, CollectorUiEvent,
};

const TIMER_UI_POLL: usize = 1;
const WM_COLLECTOR_READY: u32 = WM_APP + 101;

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

#[derive(Default)]
struct HistoryMenuCache {
    entries: Vec<HistoryMenuItem>,
    pending: Option<Receiver<Vec<HistoryMenuItem>>>,
    queued: bool,
    last_scan: Option<std::time::Instant>,
    last_settled: Option<String>,
}

impl HistoryMenuCache {
    fn needs_refresh(&self) -> bool {
        self.pending.is_none() && self.last_scan.is_none_or(|t| t.elapsed().as_secs() >= 30)
    }

    fn invalidate(&mut self) {
        self.last_scan = None;
        self.queued |= self.pending.is_some();
    }

    // At most one worker and one coalesced refresh. Never display a result
    // from an older folder selection after a newer request has been queued.
    fn poll(&mut self) -> bool {
        let Some(job) = self.pending.as_ref() else { return false };
        match job.try_recv() {
            Err(crossbeam_channel::TryRecvError::Empty) => return false,
            Err(crossbeam_channel::TryRecvError::Disconnected) => self.last_scan = None,
            Ok(items) if !self.queued => {
                self.entries = items;
                self.last_scan = Some(std::time::Instant::now());
            }
            Ok(_) => {}
        }
        self.pending = None;
        crate::home::changed();
        std::mem::take(&mut self.queued)
    }
}

fn trim_history(entries: &mut Vec<(i64, String, PathBuf)>) {
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));
    entries.dedup_by(|a, b| a.2 == b.2);
    entries.truncate(20);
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
    history_menu: HistoryMenuCache,
    driver_job: Option<Receiver<DriverResult>>,
    history_job: Option<crate::replay::HistoryJob>,
    replay: crate::replay::LiveDuringReplay,
    main_state: MainOverlayState,
    buff_state: BuffOverlayState,
    boss_state: BossHpOverlayState,
    selection: Arc<Mutex<Vec<MonitorSelectionItem>>>,
    manual_subject: Arc<Mutex<Option<String>>>,
    subjects: Vec<(String, String)>,
    tray: Option<Rc<TrayHost>>,
    display: Arc<CollectorDisplay>,
    rx: Receiver<CollectorUiEvent>,
    tx_update: Sender<Result<UpdateState, String>>,
    rx_update: Receiver<Result<UpdateState, String>>,
    checking: UpdateCheck,
    update_state: Option<UpdateState>,
    stop_flag: Arc<AtomicBool>,
    drag: Option<DragKind>,
    capture_active: bool,
}

thread_local! {
    static APP: RefCell<Option<CollectorAppState>> = const { RefCell::new(None) };
}

// Win32 callbacks can run recursively in TrackPopupMenu, message boxes and
// control notifications. Never unwind through a window procedure.
fn with_app<R: Default>(f: impl FnOnce(&mut CollectorAppState) -> R) -> R {
    APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else { return R::default() };
        guard.as_mut().map(f).unwrap_or_default()
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum UpdateCheck { Idle, Background, Requested }

impl UpdateCheck {
    fn request(&mut self, manual: bool) -> bool {
        let start = *self == Self::Idle;
        if manual {
            *self = Self::Requested;
        } else if start {
            *self = Self::Background;
        }
        start
    }

    fn finish(&mut self) -> bool {
        std::mem::replace(self, Self::Idle) == Self::Requested
    }
}

fn fit_main(mut bounds: WindowBounds, area: RECT) -> WindowBounds {
    bounds.width = bounds.width.clamp(460, 1600).min((area.right - area.left).max(1));
    bounds.height = bounds.height.clamp(180, 1000).min((area.bottom - area.top).max(1));
    bounds.x = bounds.x.clamp(area.left, (area.right - bounds.width).max(area.left));
    bounds.y = bounds.y.clamp(area.top, (area.bottom - bounds.height).max(area.top));
    bounds
}

fn fit_saved_main(bounds: WindowBounds) -> WindowBounds {
    fit_main(bounds, work_area_near(bounds.x, bounds.y))
}

impl CollectorAppState {
    fn set_window_visible(&self, hwnd: HWND, visible: bool) {
        crate::home::changed();
        unsafe {
            let _ = ShowWindow(hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
            self.display.set_visible(
                IsWindowVisible(self.hwnd_main).as_bool(),
                IsWindowVisible(self.hwnd_boss).as_bool(),
                IsWindowVisible(self.hwnd_buff).as_bool(),
            );
        }
    }

    fn note_settlement(&mut self, id: String) {
        if self.history_menu.last_settled.as_ref() != Some(&id) {
            self.history_menu.last_settled = Some(id);
            if crate::home::shows_history() {
                self.request_history_menu();
            } else {
                self.history_menu.invalidate();
            }
        }
    }

    fn drag_owner(&self) -> Option<HWND> {
        Some(match self.drag.as_ref()? {
            DragKind::MainMove { .. } | DragKind::MainResize { .. } => self.hwnd_main,
            DragKind::BuffMove { .. } => self.hwnd_buff,
            _ => self.hwnd_boss,
        })
    }

    fn finish_drag(&mut self, hwnd: HWND) {
        if self.drag_owner() != Some(hwnd) { return; }
        let Some(drag) = self.drag.take() else { return };
        unsafe {
            if GetCapture() == hwnd { let _ = ReleaseCapture(); }
        }
        match drag {
            DragKind::MainMove { .. } | DragKind::MainResize { .. } => {
                self.bounds_main = fit_saved_main(self.bounds_main);
                self.bounds_main.save(&self.data_root.join("window.json"));
                self.redraw_main();
            }
            DragKind::BuffMove { .. } => {
                self.redraw_buff();
                self.bounds_buff.save(&self.data_root.join("buff-window.json"));
            }
            DragKind::BossMarker { .. } => {
                self.boss_state.dragging_marker_key = None;
                self.boss_state.hover_marker_key = None;
                if let Ok(norm) = normalize_markers(self.boss_state.markers.clone()) {
                    if let Ok(saved) = save_boss_hp_markers(&self.data_root, norm) {
                        self.boss_state.markers = saved;
                    }
                }
                self.redraw_boss();
            }
            _ => self.bounds_boss.save(&self.data_root.join("boss-hp-window.json")),
        }
    }

    fn check_update(&mut self, manual: bool) {
        if !self.checking.request(manual) { return; }
        let product = self.resources_root.parent().unwrap_or(&self.resources_root).to_path_buf();
        let data = self.data_root.clone();
        let channel = self.bundle.update_channel.clone();
        let tx = self.tx_update.clone();
        let stop = Arc::clone(&self.stop_flag);
        let display = Arc::clone(&self.display);
        if let Err(e) = std::thread::Builder::new().name("update-check".into()).spawn(move || {
            if !manual { std::thread::sleep(std::time::Duration::from_millis(3500)); }
            if stop.load(Ordering::Relaxed) { return; }
            let ctx = InstallContext::resolve(product, data);
            let status = check_and_stage_update(&ctx, APP_VERSION, &channel).map_err(|e| e.to_string());
            let _ = tx.send(status);
            display.notify();
        }) {
            let _ = self.tx_update.send(Err(e.to_string()));
            self.display.notify();
        }
    }

    fn poll_update(&mut self) -> Option<Result<UpdateState, String>> {
        let result = self.rx_update.try_recv().ok()?;
        if let Ok(st) = &result {
            if st.status == "ready" {
                if let (Some(tray), Some(version)) = (&self.tray, &st.target_version) {
                    tray.set_tooltip(&format!("燕云 Logs · 新版 v{version} 已就绪"));
                }
            }
            self.update_state = Some(st.clone());
            crate::home::changed();
        }
        self.checking.finish().then_some(result)
    }

    fn redraw_main(&mut self) {
        if !unsafe { IsWindowVisible(self.hwnd_main) }.as_bool() { return; }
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
        if !unsafe { IsWindowVisible(self.hwnd_buff) }.as_bool() { return; }
        let area = work_area_near(self.bounds_buff.x, self.bounds_buff.y);
        let next = compute_buff_bounds(
            self.bounds_buff.x,
            self.bounds_buff.y,
            area,
            self.buff_state.snapshot.buffs.len(),
            self.buff_state.locked,
        );
        self.bounds_buff = next;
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
        if !unsafe { IsWindowVisible(self.hwnd_boss) }.as_bool() { return; }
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
        self.finish_drag(self.hwnd_main);
        self.main_state.locked = !self.main_state.locked;
        crate::home::changed();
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
        self.finish_drag(self.hwnd_buff);
        self.buff_state.locked = !self.buff_state.locked;
        crate::home::changed();
        set_click_through(self.hwnd_buff, self.buff_state.locked);
        self.redraw_buff();
    }

    fn toggle_boss_lock(&mut self) {
        self.finish_drag(self.hwnd_boss);
        self.boss_state.locked = !self.boss_state.locked;
        crate::home::changed();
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

    fn request_history_menu(&mut self) {
        if self.history_menu.pending.is_some() {
            self.history_menu.invalidate();
            return;
        }
        let (send, receive) = crossbeam_channel::bounded(1);
        let bundle = Arc::clone(&self.bundle);
        let data = self.data_root.clone();
        let resources = self.resources_root.clone();
        let display = Arc::clone(&self.display);
        if std::thread::Builder::new().name("tray-records".into()).spawn(move || {
            let _ = send.send(Self::build_history_menu(&bundle, &data, &resources));
            display.notify();
        }).is_ok() {
            self.history_menu.pending = Some(receive);
            crate::home::changed();
        }
    }

    fn build_history_menu(bundle: &AppConfigBundle, data: &Path, resources: &Path) -> Vec<HistoryMenuItem> {
        use yysls_storage::session_scan::{find_battle_capture, is_recording_directory};
        let mut entries: Vec<(i64, String, PathBuf)> = Vec::new();
        for root in CaptureLocationConfig::load_roots(data) {
            let Ok(rd) = fs::read_dir(&root) else { continue };
            for sess in rd.flatten() {
                if !is_recording_directory(&sess.path()) { continue; }
                let original = sess.path().join("capture");
                if !is_recording_directory(&original) { continue; }
                let capture = find_battle_capture(&original).unwrap_or(original);
                let bdir = capture.join("battles");
                if !is_recording_directory(&bdir) { continue; }
                let Ok(battles) = crate::replay::saved_entries(&bdir) else { continue };
                for entry in battles {
                    let Some(info) = entry.info else { continue };
                    let npc = info.npc;
                    let boss = info.clock.as_ref().and_then(|c| c.identity_context.as_ref()).and_then(|ctx| {
                        resolve_encounter_display_identity(
                            &bundle.scoped_catalog, &bundle.encounter_display_names,
                            &bundle.schema_profiles, ctx, npc, info.manifest(),
                        )
                    }).map(|d| d.boss_name).unwrap_or_else(|| format!("目标 {npc}"));
                    let Some(time) = yysls_storage::session_scan::local_fight_time(&info.start)
                        else { continue };
                    let Some(when) = yysls_storage::session_scan::parse_ms(&info.start)
                        else { continue };
                    let note = if info.clock.is_none() { " · 仅结算" } else { "" };
                    entries.push((when as i64, format!("{time} · {boss}{note}"), entry.file));
                }
                // Only twenty items can appear. Avoid retaining the entire
                // history for large archives until the menu is opened.
                if entries.len() > 40 { trim_history(&mut entries); }
            }
        }
        trim_history(&mut entries);
        let mut out: Vec<_> = entries.into_iter()
            .map(|(_, label, file)| HistoryMenuItem { label, file })
            .collect();
        let sample = resources.join("sample/latest.json");
        if sample.is_file() {
            out.push(HistoryMenuItem {
                label: "演示：已保存战斗记录".to_string(),
                file: sample,
            });
        }
        out
    }

    fn poll_history(&mut self) -> Option<Result<()>> {
        if self.history_menu.poll() && crate::home::shows_history() { self.request_history_menu(); }
        let result = self.history_job.as_ref()?.poll()?;
        self.history_job = None;
        Some(result.and_then(|view| {
            let view = view.ok_or_else(|| anyhow!("该记录没有可用的已确认统计。"))?;
            self.replay.select(&mut self.main_state, view);
            crate::home::changed();
            self.redraw_main();
            Ok(())
        }))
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
            BossHpMenuAction::Hide => self.set_window_visible(self.hwnd_boss, false),
        }
        self.redraw_boss();
    }

    fn status_text(&self) -> String {
        let up_note = self
            .update_state
            .as_ref()
            .filter(|u| u.status == "ready")
            .and_then(|u| u.target_version.as_ref())
            .map(|v| format!("（新版本 v{v} 已下载就绪）"))
            .unwrap_or_default();
        format!(
            "{}\n版本 v{}（纯原生 Rust）{}\n{}\n记录目录：{}\nrDPS 为简化估算。未知个人增益和未支持条件不会冒充完整归因。",
            self.main_state.service_message,
            APP_VERSION,
            up_note,
            self.main_state.service_detail,
            resolve_capture_root(&self.data_root).display()
        )
    }
}


pub(crate) fn ensure_recent_history() {
    if crate::home::shows_history() {
        with_app(|app| {
            if app.history_menu.needs_refresh() { app.request_history_menu(); }
        });
    }
}

pub(crate) fn home_info() -> Option<crate::home::Info> {
    with_app(|app| Some(crate::home::Info {
        message: app.main_state.service_message.clone(),
        detail: app.main_state.service_detail.clone(),
        active: app.capture_active,
        replay: app.main_state.mode != "live",
        ready_update: app.update_state.as_ref().is_some_and(|st| st.status == "ready"),
        driver_busy: app.driver_job.is_some(),
        history_pending: app.history_menu.pending.is_some(),
        history: app.history_menu.entries.clone(),
        folder: resolve_capture_root(&app.data_root).display().to_string(),
        locked: [app.main_state.locked, app.buff_state.locked, app.boss_state.locked],
        visible: [app.hwnd_main, app.hwnd_buff, app.hwnd_boss]
            .map(|h| unsafe { IsWindowVisible(h).as_bool() }),
        upload_open: crate::uploader_ui::integrated_open(),
    }))
}

fn buff_settings(app: &CollectorAppState) -> BuffSettingsInput {
    BuffSettingsInput {
        catalog: app.build_buff_catalog(),
        selection: app.selection.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        subjects: app.subjects.clone(),
        current_subject: app.manual_subject.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        capture_folder: resolve_capture_root(&app.data_root),
    }
}

fn save_folder(app: &mut CollectorAppState, dir: &std::path::Path) -> Option<String> {
    if let Err(e) = CaptureLocationConfig::save(&app.data_root, dir) {
        return Some(format!("无法保存记录目录：{e}"));
    }
    app.history_menu.entries.clear();
    app.history_menu.invalidate();
    if crate::home::shows_history() { app.request_history_menu(); }
    crate::home::changed();
    None
}

fn configure_buffs(hwnd: HWND, input: BuffSettingsInput) {
    let Some(res) = open_buff_settings_dialog(hwnd, input) else { return };
    let error = with_app(|app| {
        let groups = build_buff_groups(
            &app.bundle.overlay_buffs,
            &app.bundle.monitor_buff_names,
            Some(&app.bundle.rdps_v49_display),
            true,
        );
        let compacted = compact_monitor_selection(&res.selection, &groups);
        if let Err(e) = save_monitor_selection(&app.data_root, &compacted) {
            return Some(format!("无法保存增益设置：{e}"));
        }
        app.buff_state.configured_count = compacted.len();
        *app.selection.lock().unwrap_or_else(|e| e.into_inner()) = compacted;
        *app.manual_subject.lock().unwrap_or_else(|e| e.into_inner()) = res.subject;
        app.redraw_buff();
        res.new_capture_folder.and_then(|dir| save_folder(app, &dir))
    });
    if let Some(detail) = error { msg_warn(hwnd, "保存设置", &detail); }
}

pub(crate) fn home_action(hwnd: HWND, action: crate::home::Action) {
    use crate::home::Action;
    let Some(main) = with_app(|app| Some(app.hwnd_main)) else { return };
    let forward = |act| handle_tray_action(main, act);
    match action {
        Action::View(file) => {
            forward(TrayAction::ShowMain);
            forward(TrayAction::SelectHistory(file));
        }
        Action::Live => forward(TrayAction::LiveCapture),
        Action::Status => msg_info(hwnd, "燕云 Logs", &with_app(|app| app.status_text())),
        Action::Lock(0) => forward(TrayAction::ToggleMainLock),
        Action::Lock(1) => forward(TrayAction::ToggleBuffLock),
        Action::Lock(2) => forward(TrayAction::ToggleBossHpLock),
        Action::Visible(0) => with_app(|app| {
            let show = !unsafe { IsWindowVisible(main).as_bool() };
            app.set_window_visible(main, show);
            if show { app.redraw_main(); }
        }),
        Action::Visible(1) => forward(TrayAction::ToggleBuffWindow),
        Action::Visible(2) => forward(TrayAction::ToggleBossHpWindow),
        Action::Folder => forward(TrayAction::OpenFolder),
        Action::ChangeFolder => {
            if let Some(dir) = yysls_overlay::pick_folder(hwnd, "选择战斗记录保存目录") {
                if let Some(e) = with_app(|app| save_folder(app, &dir)) {
                    msg_warn(hwnd, "记录目录", &e);
                }
            }
        }
        Action::Buff => {
            if let Some(input) = with_app(|app| Some(buff_settings(app))) {
                configure_buffs(hwnd, input);
            }
        }
        Action::Runtime => start_driver_job(hwnd, DriverAction::Check),
        Action::Logs => start_driver_job(hwnd, DriverAction::Logs),
        Action::Update => {
            if with_app(|app| app.update_state.as_ref().is_some_and(|s| s.status == "ready")) {
                forward(TrayAction::ApplyUpdate);
            } else {
                forward(TrayAction::CheckUpdate);
            }
        }
        Action::Rescan => with_app(|app| {
            if app.history_menu.pending.is_none() { app.request_history_menu(); }
        }),
        Action::Quit => forward(TrayAction::Quit),
        _ => {}
    }
}

pub(crate) fn can_exit(hwnd: HWND) -> bool {
    if crate::uploader_ui::integrated_busy() {
        msg_info(hwnd, "上传工作台仍有任务", "请等待工作台任务完成，或先停止上传再退出。");
        return false;
    }
    if with_app(|app| app.driver_job.is_some()) {
        msg_info(hwnd, "采集环境", "请等待采集环境检查或安装向导结束。");
        return false;
    }
    true
}

// All blocking menus, prompts and shell calls run after releasing APP.
fn confirm_restart(hwnd: HWND, detail: &str) {
    let Some(ctx) = with_app(|app| {
        let dir = app.resources_root.parent().unwrap_or(&app.resources_root);
        Some(InstallContext::resolve(dir.to_owned(), app.data_root.clone()))
    }) else { return };
    if !crate::relaunch_for_update(hwnd, &ctx, false, detail) { return; }
    with_app(|app| app.stop_flag.store(true, Ordering::SeqCst));
    unsafe { PostQuitMessage(0) };
}

fn restart_after_confirmation(hwnd: HWND, stop: &AtomicBool) {
    if !can_exit(hwnd) { return; }
    let args = format!("--wait-pid {}", std::process::id());
    if std::env::current_exe().is_ok_and(|exe| shell_restart_elevated(&exe, &args)) {
        stop.store(true, Ordering::SeqCst);
        unsafe { PostQuitMessage(0) };
    }
}

enum DriverResult {
    Checked(crate::collector_engine::RuntimeEnvCheck, String),
    Logs(String),
    Installed(crate::driver_setup::DriverSetupReport),
}

#[derive(Clone, Copy)]
enum DriverAction { Check, Logs, Install }

fn start_driver_job(hwnd: HWND, action: DriverAction) {
    let result = with_app(|app| -> Option<Result<()>> {
        if app.driver_job.is_some() {
            return Some(Err(anyhow!("正在检查采集环境或等待安装向导结束，请稍候。")));
        }
        if matches!(action, DriverAction::Install) && app.capture_active {
            return Some(Err(anyhow!("当前正在记录战斗，请在结束记录后再安装。")));
        }
        let (send, recv) = crossbeam_channel::bounded(1);
        let display = Arc::clone(&app.display);
        let data_root = app.data_root.clone();
        let stop = Arc::clone(&app.stop_flag);
        let work = std::thread::Builder::new().name("driver-setup".into()).spawn(move || {
            let result = {
                let _gate = display.driver_gate.lock().unwrap_or_else(|e| e.into_inner());
                if stop.load(Ordering::Acquire) { return; }
                match action {
                    DriverAction::Check => {
                        let env = check_capture_environment();
                        let logs = if !env.ready() && !env.needs_elevation {
                            crate::driver_setup::diagnose_recent_install()
                        } else {
                            String::new()
                        };
                        DriverResult::Checked(env, logs)
                    }
                    DriverAction::Logs => DriverResult::Logs(crate::driver_setup::diagnose_recent_install()),
                    DriverAction::Install => DriverResult::Installed(
                        crate::driver_setup::install_and_check(&data_root, &stop),
                    ),
                }
            };
            if send.send(result).is_ok() { display.notify(); }
        });
        if let Err(err) = work { return Some(Err(err.into())); }
        app.driver_job = Some(recv);
        crate::home::changed();
        Some(Ok(()))
    });
    if let Some(Err(e)) = result { msg_warn(hwnd, "采集环境", &e.to_string()); }
}

fn show_driver_result(hwnd: HWND) {
    let Some(result) = with_app(|app| {
        let item = app.driver_job.as_ref()?.try_recv();
        if matches!(item, Err(crossbeam_channel::TryRecvError::Empty)) { return None; }
        app.driver_job = None;
        crate::home::changed();
        if app.stop_flag.load(Ordering::Acquire) { return None; }
        Some((item, Arc::clone(&app.stop_flag)))
    }) else { return };
    match result.0 {
        Ok(DriverResult::Logs(logs)) => msg_info(hwnd, "Npcap 安装诊断", &logs),
        Ok(DriverResult::Checked(env, _)) if env.ready() => msg_info(hwnd, "采集环境检查", &env.detail),
        Ok(DriverResult::Checked(env, _)) if env.needs_elevation => {
            if msg_confirm(hwnd, "采集驱动访问被拒绝",
                &format!("{}\n\n是否以管理员权限重新启动采集器？", env.detail))
            {
                restart_after_confirmation(hwnd, &result.1);
            }
        }
        Ok(DriverResult::Checked(env, logs)) => {
            if msg_confirm(hwnd, "安装或修复 Npcap",
                &format!("{}\n\n{logs}\n\n是否从官网获取新版 Npcap、验证数字签名并打开安装向导？", env.detail))
            {
                start_driver_job(hwnd, DriverAction::Install);
            }
        }
        Ok(DriverResult::Installed(r)) if r.ready => msg_info(hwnd, "采集环境已就绪", &r.detail),
        Ok(DriverResult::Installed(r)) => msg_warn(hwnd, "Npcap 安装结果", &r.detail),
        Err(_) => msg_warn(hwnd, "采集环境", "检查未能完成，请重试。"),
    }
}

fn handle_tray_action(hwnd: HWND, action: TrayAction) {
    let Some((data_root, stop_flag)) = with_app(|app| Some((
        app.data_root.clone(), Arc::clone(&app.stop_flag),
    ))) else { return };
    match action {
        TrayAction::SelectHistory(path) => {
            let error = with_app(|app| {
                app.history_job = None;
                match crate::replay::HistoryJob::start(Arc::clone(&app.bundle), path) {
                    Ok(job) => {
                        app.history_job = Some(job);
                        unsafe { SetTimer(app.hwnd_main, TIMER_UI_POLL, 100, None); }
                        None
                    }
                    Err(e) => Some(e),
                }
            });
            if let Some(e) = error { msg_warn(hwnd, "读取本地记录", &e.to_string()); }
        }
        TrayAction::OpenFolder => {
            match CaptureLocationConfig::primary(&data_root).and_then(|dir| {
                fs::create_dir_all(&dir)?;
                Ok(dir)
            }) {
                Ok(dir) => { shell_open_path_or_url(&dir.to_string_lossy()); }
                Err(e) => msg_warn(hwnd, "无法打开记录目录", &e.to_string()),
            }
        }
        TrayAction::StatusAndVersion => crate::home::reveal(),
        TrayAction::CheckUpdate => with_app(|app| app.check_update(true)),
        TrayAction::ApplyUpdate => confirm_restart(
            hwnd, "增量更新已完成 Ed25519 签名与完整性校验。是否立即保存并重启生效？",
        ),
        TrayAction::CheckRuntime => start_driver_job(hwnd, DriverAction::Check),
        TrayAction::RestartElevated => {
            restart_after_confirmation(hwnd, &stop_flag);
        }
        TrayAction::Quit if !can_exit(hwnd) => {}
        other => with_app(|app| match other {
            TrayAction::ShowMain => {
                app.set_window_visible(app.hwnd_main, true);
                app.redraw_main();
            },
            TrayAction::ToggleMainLock => app.toggle_main_lock(),
            TrayAction::ToggleBuffWindow => unsafe {
                if IsWindowVisible(app.hwnd_buff).as_bool() {
                    app.set_window_visible(app.hwnd_buff, false);
                } else {
                    app.set_window_visible(app.hwnd_buff, true);
                    app.redraw_buff();
                }
            },
            TrayAction::ToggleBuffLock => app.toggle_buff_lock(),
            TrayAction::ToggleBossHpWindow => unsafe {
                if IsWindowVisible(app.hwnd_boss).as_bool() {
                    app.set_window_visible(app.hwnd_boss, false);
                } else {
                    app.set_window_visible(app.hwnd_boss, true);
                    app.redraw_boss();
                }
            },
            TrayAction::ToggleBossHpLock => app.toggle_boss_lock(),
            TrayAction::LiveCapture => {
                app.history_job = None;
                app.replay.resume(&mut app.main_state);
                crate::home::changed();
                app.redraw_main();
            }
            TrayAction::Quit => {
                app.stop_flag.store(true, Ordering::SeqCst);
                unsafe { PostQuitMessage(0) };
            }
            _ => {}
        }),
    }
}

unsafe extern "system" fn main_overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP | WM_CANCELMODE | WM_CAPTURECHANGED => {
            with_app(|app| app.finish_drag(hwnd));
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE => {
            with_app(|app| {
                if let Some(h) = app.drag_owner() { app.finish_drag(h); }
                app.bounds_main = fit_saved_main(app.bounds_main);
                app.bounds_boss = clamp_boss_hp_bounds(app.bounds_boss);
                app.redraw_main();
                app.redraw_buff();
                app.redraw_boss();
            });
            return LRESULT(0);
        }
        WM_TIMER | WM_COLLECTOR_READY if msg == WM_COLLECTOR_READY || wparam.0 == TIMER_UI_POLL => {
            let Some(history) = with_app(|app| {
                app.display.begin_read();
                let result = app.poll_history();
                if msg == WM_TIMER && app.history_job.is_none() {
                    let _ = KillTimer(hwnd, TIMER_UI_POLL);
                }
                Some(result)
            }) else {
                // A nested Win32 callback may still own APP. Retry once it returns.
                if msg == WM_COLLECTOR_READY && hwnd != HWND::default() {
                    SetTimer(hwnd, TIMER_UI_POLL, 100, None);
                }
                return LRESULT(0);
            };
            show_driver_result(hwnd);
            if let Some(Err(e)) = history {
                msg_warn(hwnd, "读取本地记录", &e.to_string());
            }
            let requested = with_app(|app| {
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
                            if app.capture_active == capture_active
                                && app.main_state.service_message == message
                                && app.main_state.service_detail == detail
                            { continue; }
                            app.capture_active = capture_active;
                            crate::home::changed();
                            app.main_state.service_message = message.clone();
                            app.main_state.service_detail = detail;
                            if let Some(ref tray) = app.tray {
                                tray.set_tooltip(&format!("燕云 Logs · {message}"));
                            }
                            dirty_main = true;
                        }
                        CollectorUiEvent::MainView(v) => {
                            if let Some(done) = v.as_ref().filter(|view| !view.active && !view.retained) {
                                app.note_settlement(done.encounter_id.clone());
                            }
                            dirty_main |= app.replay.update(&mut app.main_state, v);
                        }
                        CollectorUiEvent::Settled(id) => app.note_settlement(id),
                        CollectorUiEvent::BuffSnapshot(s) => {
                            if app.buff_state.snapshot != s {
                                app.buff_state.snapshot = s;
                                dirty_buff = true;
                            }
                        }
                        CollectorUiEvent::BossHpSnapshot(s) => {
                            if app.boss_state.snapshot != s {
                                app.boss_state.snapshot = s;
                                dirty_boss = true;
                            }
                        }
                        CollectorUiEvent::SubjectsUpdated(subs) => {
                            app.subjects = subs;
                        }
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
                app.poll_update()
            });
            if let Some(result) = requested {
                match result {
                    Ok(st) if st.status == "ready" => confirm_restart(
                        hwnd,
                        &format!("新版本 v{} 已下载并验签完成，是否立即重启生效？",
                            st.target_version.unwrap_or_default()),
                    ),
                    Ok(_) => msg_info(hwnd, "检查更新", &format!("当前已是最新版本（v{APP_VERSION}）。")),
                    Err(e) => msg_warn(hwnd, "检查更新未完成", &e),
                }
            }
            return LRESULT(0);
        }
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            if id == HOTKEY_QUIT && !can_exit(hwnd) { return LRESULT(0); }
            with_app(|app| {
                match id {
                    HOTKEY_TOGGLE_LOCK => app.toggle_main_lock(),
                    HOTKEY_TOGGLE_SHOW => {
                        if IsWindowVisible(app.hwnd_main).as_bool() {
                            app.set_window_visible(app.hwnd_main, false);
                        } else {
                            app.set_window_visible(app.hwnd_main, true);
                            app.redraw_main();
                        }
                    }
                    HOTKEY_QUIT => {
                        app.stop_flag.store(true, Ordering::SeqCst);
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
            });
            return LRESULT(0);
        }
        WM_TRAY_ICON => {
            let evt = (lparam.0 & 0xffff) as u32;
            if matches!(evt, WM_MOUSEMOVE | WM_RBUTTONUP) {
                with_app(|app| {
                    if app.history_menu.poll() || app.history_menu.needs_refresh() {
                        app.request_history_menu();
                    }
                });
            }
            if evt == WM_LBUTTONDBLCLK {
                with_app(|app| {
                    app.set_window_visible(app.hwnd_main, true);
                    app.redraw_main();
                });
            } else if evt == WM_RBUTTONUP {
                let menu = with_app(|app| {
                    let tray = Rc::clone(app.tray.as_ref()?);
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
                        history: app.history_menu.entries.clone(),
                    };
                    Some((tray, menu_state))
                });
                if let Some(act) = menu.and_then(|(tray, menu)| tray.popup_menu(&menu)) {
                    handle_tray_action(hwnd, act);
                }
            }
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            with_app(|app| {
                if app.main_state.locked { return; }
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
                        app.set_window_visible(hwnd, false);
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
            });
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            if GetCapture() != hwnd { with_app(|app| app.finish_drag(hwnd)); }
            with_app(|app| {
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
            });
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            with_app(|app| {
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
            });
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let menu = with_app(|app| {
                if app.main_state.locked || app.main_state.tab != MainOverlayTab::Damage {
                    return None;
                }
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                Some((pt, app.main_state.show_given, app.main_state.show_taken, app.main_state.locked))
            });
            let menu_action = menu.and_then(|(pt, given, taken, locked)|
                show_main_overlay_context_menu(hwnd, pt, given, taken, locked));
            if let Some(act) = menu_action {
                with_app(|app| {
                    match act {
                        MainOverlayMenuAction::ToggleGiven => app.toggle_show_given(),
                        MainOverlayMenuAction::ToggleTaken => app.toggle_show_taken(),
                        MainOverlayMenuAction::ToggleLock => app.toggle_main_lock(),
                        MainOverlayMenuAction::HideWindow => {
                            app.set_window_visible(hwnd, false);
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            with_app(|app| {
                app.finish_drag(hwnd);
                app.set_window_visible(hwnd, false);
            });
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
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP | WM_CANCELMODE | WM_CAPTURECHANGED => {
            with_app(|app| app.finish_drag(hwnd));
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            let open_settings = with_app(|app| {
                match hit_test_buff_overlay(x, y, app.bounds_buff.width, app.buff_state.locked) {
                    BuffOverlayHit::SettingsButton => {
                        return Some(buff_settings(app));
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
                None
            });
            if let Some(input) = open_settings { configure_buffs(hwnd, input); }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            if GetCapture() != hwnd { with_app(|app| app.finish_drag(hwnd)); }
            with_app(|app| {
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
            });
            return LRESULT(0);
        }
        WM_CLOSE => {
            with_app(|app| {
                app.finish_drag(hwnd);
                app.set_window_visible(hwnd, false);
            });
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
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP | WM_CANCELMODE | WM_CAPTURECHANGED => {
            with_app(|app| app.finish_drag(hwnd));
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point(lparam);
            with_app(|app| {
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
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            with_app(|app| {
                if app.boss_state.hover_marker_key.take().is_some() { app.redraw_boss(); }
            });
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            if GetCapture() != hwnd { with_app(|app| app.finish_drag(hwnd)); }
            let (x, y) = lparam_point(lparam);
            with_app(|app| {
                if app.boss_state.locked { return; }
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
                        if next_hover.is_some() {
                            let mut tracking = TRACKMOUSEEVENT {
                                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                ..Default::default()
                            };
                            let _ = TrackMouseEvent(&mut tracking);
                        }
                        app.boss_state.hover_marker_key = next_hover;
                        app.redraw_boss();
                    }
                }
            });
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let (x, y) = lparam_point(lparam);
            let menu = with_app(|app| {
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
                Some((pt, click_pct, target_marker.cloned(), app.boss_state.markers.len()))
            });
            let menu_action = menu.and_then(|(pt, pct, marker, count)|
                show_boss_hp_context_menu(hwnd, pt, pct, marker.as_ref(), count));
            if let Some(act) = menu_action {
                with_app(|app| {
                    app.apply_boss_hp_action(act);
                });
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            with_app(|app| {
                app.finish_drag(hwnd);
                app.set_window_visible(hwnd, false);
            });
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
        crate::home::show_existing();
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

    let bounds_main = fit_saved_main(bounds_main);
    let bounds_buff = compute_buff_bounds(
        bounds_buff.x, bounds_buff.y, work_area_near(bounds_buff.x, bounds_buff.y), 0, false,
    );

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

    let raw_sel_items = read_monitor_selection(&data_root, &bundle.overlay_buffs);
    let init_groups = build_buff_groups(
        &bundle.overlay_buffs,
        &bundle.monitor_buff_names,
        Some(&bundle.rdps_v49_display),
        true,
    );
    let sel_items = compact_monitor_selection(&raw_sel_items, &init_groups);
    let configured_count = sel_items.len();
    let selection = Arc::new(Mutex::new(sel_items));
    let manual_subject: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let markers = read_boss_hp_markers(&data_root);

    let (tx, rx) = unbounded();
    let (tx_up, rx_up) = unbounded();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stopping = Arc::clone(&stop_flag);
    let target = hwnd_main.0 as usize;
    let display = Arc::new(CollectorDisplay::new(tx, move || {
        !stopping.load(Ordering::Relaxed) && unsafe {
            PostMessageW(HWND(target as _), WM_COLLECTOR_READY, WPARAM(0), LPARAM(0)).is_ok()
        }
    }));

    let surf_main = d2d.create_surface(bounds_main.width as u32, bounds_main.height as u32)?;
    let surf_buff = d2d.create_surface(bounds_buff.width as u32, bounds_buff.height as u32)?;
    let surf_boss = d2d.create_surface(bounds_boss.width as u32, bounds_boss.height as u32)?;

    // Keep the handle so normal exit cannot interrupt the last archive writes.
    let capture_worker = {
        let stop = Arc::clone(&stop_flag);
        let display = Arc::clone(&display);
        let bundle_c = Arc::clone(&bundle);
        let res_c = resources_root.clone();
        let data_c = data_root.clone();
        let sel_c = Arc::clone(&selection);
        let subj_c = Arc::clone(&manual_subject);
        std::thread::spawn(move || {
            run_live_capture_service(stop, display, bundle_c, res_c, data_c, sel_c, subj_c);
        })
    };

    let col_prefs = MainOverlayColumnPrefs::load(&data_root.join("overlay-columns.json"));
    let home_args = (Arc::clone(&bundle), resources_root.clone(), data_root.clone());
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
        history_menu: HistoryMenuCache::default(),
        driver_job: None,
        history_job: None,
        replay: Default::default(),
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
        tray: Some(Rc::new(tray)),
        display,
        rx,
        tx_update: tx_up,
        rx_update: rx_up,
        checking: UpdateCheck::Idle,
        update_state: None,
        stop_flag: Arc::clone(&stop_flag),
        drag: None,
        capture_active: false,
    };

    state.check_update(false);

    APP.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });

    with_app(|app| {
        app.set_window_visible(hwnd_main, true);
        app.set_window_visible(hwnd_buff, true);
        app.set_window_visible(hwnd_boss, true);
        app.redraw_main();
        app.redraw_buff();
        app.redraw_boss();
    });

    if let Err(e) = crate::home::open(home_args.0, home_args.1, home_args.2) {
        msg_warn(hwnd_main, "首页未能启动，采集器仍在运行", &format!("{e:#}"));
    }

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            if crate::home::pretranslate(&msg) || crate::uploader_ui::pretranslate(&msg) { continue; }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        crate::home::shutdown();
        let _ = crate::uploader_ui::close_integrated();
        unregister_global_hotkeys(hwnd_main);
        let _ = DestroyWindow(hwnd_boss);
        let _ = DestroyWindow(hwnd_buff);
        let _ = DestroyWindow(hwnd_main);
    }

    stop_flag.store(true, Ordering::SeqCst);
    APP.with(|cell| {
        let _ = cell.borrow_mut().take();
    });
    let worker_result = capture_worker.join();
    unregister_process_pid(&install_ctx.updates_root, "collector");
    worker_result.map_err(|_| anyhow!("采集线程异常退出"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_uses_recovered_counters_and_rotates_only_the_latest_twenty_rows() {
        let root = std::env::temp_dir().join(format!("yylogs-tray-{}-{}",
            std::process::id(), std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let cfg = AppConfigBundle::load(&crate::collector_engine::resolve_resources_root()).unwrap();
        let battles = root.join("sessions/session/capture/statistics-only/battles");
        fs::create_dir_all(&battles).unwrap();
        let mut index = String::new();
        for sec in 0..45 {
            let id = format!("statistics-{sec}");
            let folder = battles.join(&id);
            fs::create_dir(&folder).unwrap();
            let battle = serde_json::json!({"id":id, "status":"interrupted","source":{"sessionId":"s"},
                "clock":{"startObservedAt":format!("2026-01-01T00:00:{sec:02}Z"),
                    "timingBasis":"estimated-from-settled-statistics","npcNo":1,"endObservedAt":null},
                "statistics":{"actors":[{"idHash":"actor","damage":100}],
                    "observedAt":format!("2026-01-01T00:00:{:02}Z",sec+5),
                    "npcNo":1,"sequence":sec,"timeCostSeconds":5}});
            fs::write(folder.join("battle.json"), serde_json::to_vec(&battle).unwrap()).unwrap();
            index.push_str(&format!("{}\n", serde_json::json!({"id":id,"path":id})));
        }
        fs::write(battles.join("index.jsonl"), index).unwrap();
        let entries = CollectorAppState::build_history_menu(&cfg, &root, &root);
        assert_eq!(entries.len(), 20);
        assert_eq!(entries[0].file, battles.join("statistics-44/battle.json"));
        assert_eq!(entries[19].file, battles.join("statistics-25/battle.json"));
        assert!(entries[0].label.contains("仅结算"));
        let view = crate::replay::load_saved_view(&cfg, &entries[0].file).unwrap().unwrap();
        assert_eq!(view.total_dps, Some(20.0));
        assert_eq!(view.attribution_status, "unavailable");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hidden_history_defers_a_settlement_scan_until_the_next_open() {
        let mut menu = HistoryMenuCache {
            last_scan: Some(std::time::Instant::now()),
            ..HistoryMenuCache::default()
        };
        assert!(!menu.needs_refresh());
        menu.invalidate();
        assert!(menu.needs_refresh() && menu.pending.is_none() && !menu.queued);
    }

    #[test]
    fn tray_scan_never_blocks_or_publishes_a_superseded_directory() {
        let mut menu = HistoryMenuCache::default();
        let (tx, rx) = crossbeam_channel::bounded(1);
        menu.pending = Some(rx);
        assert!(!menu.needs_refresh());
        assert!(!menu.poll());
        let rows = vec![HistoryMenuItem { label:"saved".into(), file:PathBuf::from("saved") }];
        tx.send(rows.clone()).unwrap();
        menu.invalidate();
        assert!(menu.poll() && menu.needs_refresh());
        assert!(menu.entries.is_empty());
        assert!(menu.pending.is_none() && !menu.queued);
        let (tx, rx) = crossbeam_channel::bounded(1);
        menu.pending = Some(rx);
        tx.send(rows).unwrap();
        assert!(!menu.poll());
        assert_eq!(menu.entries[0].label, "saved");
        assert!(!menu.needs_refresh());
    }

    #[test]
    fn stale_geometry_fits_smaller_and_left_hand_monitors() {
        let area = RECT { left: -1280, right: 0, top: 0, bottom: 720 };
        let stale = WindowBounds { x: i32::MAX, y: i32::MIN, width: i32::MAX, height: 5000 };
        let out = fit_main(stale, area);
        assert_eq!((out.x, out.y, out.width, out.height), (-1280, 0, 1280, 720));
        let old = WindowBounds { x: -700, y: 300, width: 500, height: 251 };
        let out = fit_main(old, area);
        assert_eq!((out.x, out.y, out.width, out.height), (-700, 300, 500, 251));
        let buff = compute_buff_bounds(2000, 5000, area, 9, false);
        assert!(buff.x + buff.width <= 0 && buff.y + buff.height <= 720);
    }

    #[test]
    fn nested_window_messages_never_panic_while_state_is_borrowed() {
        APP.with(|cell| {
            let _borrow = cell.borrow_mut();
            unsafe {
                let h = HWND::default();
                let result = main_overlay_wndproc(h, WM_MOUSEACTIVATE, WPARAM(0), LPARAM(0));
                assert_eq!(result.0, MA_NOACTIVATE as isize);
                main_overlay_wndproc(h, WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
                main_overlay_wndproc(h, WM_TIMER, WPARAM(TIMER_UI_POLL), LPARAM(0));
                main_overlay_wndproc(h, WM_COLLECTOR_READY, WPARAM(0), LPARAM(0));
                main_overlay_wndproc(h, WM_TRAY_ICON, WPARAM(0), LPARAM(WM_RBUTTONUP as isize));
                main_overlay_wndproc(h, WM_RBUTTONUP, WPARAM(0), LPARAM(0));
                boss_hp_wndproc(h, WM_RBUTTONUP, WPARAM(0), LPARAM(0));
                buff_overlay_wndproc(h, WM_LBUTTONDOWN, WPARAM(0), LPARAM(0));
            }
        });
    }

    #[test]
    fn manual_checks_share_in_flight_download_and_only_notify_on_request() {
        let mut check = UpdateCheck::Idle;
        assert!(check.request(false));
        assert!(!check.finish());
        assert!(check.request(false));
        assert!(!check.request(true));
        assert!(!check.request(true));
        assert!(check.finish());
        assert!(check.request(true));
        assert!(check.finish());
    }
}

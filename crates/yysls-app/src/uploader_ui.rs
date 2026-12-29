use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, FillRect, InvalidateRect, SetBkColor, SetTextColor, UpdateWindow,
    DT_RIGHT, HDC, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    FindWindowW, GetDlgItem, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, IsIconic, KillTimer, LoadCursorW,
    PeekMessageW, PostMessageW, PostQuitMessage, SetForegroundWindow,
    RegisterClassW, SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, BS_OWNERDRAW, CW_USEDEFAULT, EN_KILLFOCUS, EN_SETFOCUS,
    ES_AUTOHSCROLL, ES_MULTILINE, ES_PASSWORD, ES_READONLY, HMENU, IDC_ARROW, LB_GETCARETINDEX, LB_GETSELCOUNT, LB_GETSELITEMS,
    LBS_EXTENDEDSEL, LBS_HASSTRINGS, LBS_MULTIPLESEL, LBS_NOINTEGRALHEIGHT, LBS_NOTIFY, LBS_OWNERDRAWFIXED,
    LB_ADDSTRING,
    LB_GETCURSEL, LB_GETSEL, LB_RESETCONTENT, LB_SETITEMHEIGHT, LB_SETSEL, MSG, PM_REMOVE,
    SIZE_RESTORED, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW,
    WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_NCDESTROY,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_SETTINGCHANGE, WM_SIZE,
    WM_ERASEBKGND, WM_MEASUREITEM, WM_PAINT, WM_PRINTCLIENT, WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CAPTION,
    WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use yysls_config::{AppConfigBundle, APP_VERSION};
use yysls_overlay::dark_theme::{
    apply_dark_control_theme, apply_dark_window_chrome, capture_hwnd_to_png,
    draw_dark_button, draw_dark_checkbox, draw_dark_list_row_bg,
    draw_hline, draw_list_row_right_tag, draw_pill, draw_round_box, draw_text_line,
    set_edit_placeholder, ButtonVariant, DarkGdiResources, COL_BG_CARD, COL_BG_HEADER,
    COL_BG_INPUT, COL_BG_INSET, COL_BORDER_CARD, COL_BORDER_DIVIDER,
    COL_BORDER_INPUT, COL_BOSS_BG, COL_BOSS_BORDER, COL_BOSS_TEXT, COL_GOLD, COL_GOLD_PILL_BG,
    COL_GOLD_PILL_BORDER, COL_KILL_BG, COL_KILL_BORDER, COL_KILL_TEXT, COL_SELF_BG,
    COL_SELF_BORDER, COL_SELF_TEXT, COL_TEXT_MUTED, COL_TEXT_PRIMARY, COL_TEXT_SECONDARY,
    COL_WIPE_BG, COL_WIPE_BORDER, COL_WIPE_TEXT,
};
use yysls_overlay::{
    msg_error, msg_info, msg_warn, pick_folder, pick_yylogs_files, scale_px,
    shell_open_path_or_url, to_wide, window_dpi_scale, work_area_near,
};
use yysls_storage::updater::{register_process_pid, unregister_process_pid};
use yysls_storage::{
    check_and_stage_update, cleanup_after_completed_upload, record_package_lineage, scan_sessions,
    BattleSummary, InstallContext, ScannedSession, ServerImportTask, UpdateState, UploadClient,
    UploadClientConfig, UploadFormatLimits, UploadUser, UploaderSettings,
};

use crate::package_jobs::{self, Choice, Input, package_key};
use crate::site_logo::SiteLogo;
use crate::collector_engine::resolve_capture_root;

const WM_WORKER_READY: u32 = WM_APP + 102;
const TIMER_RETRY_DISPATCH: usize = 2;
const UPLOADER_CLASS: &str = "YyslsUploaderDarkCls";

const ID_REFRESH_SESSIONS: i32 = 201;
const ID_CHANGE_SOURCE: i32 = 202;
const ID_SESSIONS_LIST: i32 = 203;
const ID_FIGHTS_LIST: i32 = 204;
const ID_SELECT_ALL_FIGHTS: i32 = 205;
const ID_CLEAR_FIGHTS: i32 = 206;
const ID_CHANGE_DEST: i32 = 207;
const ID_OPEN_DEST: i32 = 208;
const ID_CHK_LOCAL_PREPARSE: i32 = 209;
const ID_GENERATE: i32 = 210;
const ID_USERNAME: i32 = 211;
const ID_PASSWORD: i32 = 212;
const ID_LOGIN: i32 = 213;
const ID_LOGOUT: i32 = 214;
const ID_SELECT_PACKAGES: i32 = 215;
const ID_REMOVE_PACKAGE: i32 = 216;
const ID_PACKAGES_LIST: i32 = 217;
const ID_CHK_UPLOAD_PREPARSE: i32 = 218;
const ID_CHK_CLEAN_PKG: i32 = 219;
const ID_CHK_CLEAN_SESS: i32 = 220;
const ID_UPLOAD: i32 = 221;
const ID_STOP_UPLOAD: i32 = 222;
const ID_TASKS_LIST: i32 = 223;
const ID_REFRESH_TASKS: i32 = 224;
const ID_CANCEL_TASK: i32 = 225;
const ID_CHECK_UPDATE: i32 = 226;
const ID_SELECT_KILLS: i32 = 228;
const ID_PACKAGE_FIGHTS: i32 = 229;
const ID_OPEN_REPORT: i32 = 227;

#[derive(Debug, Clone)]
struct SessionListing {
    roots: Vec<PathBuf>,
    sessions: Vec<ScannedSession>,
}

fn scan_sources(data_root: &Path, manual: Option<PathBuf>, cfg: &AppConfigBundle) -> Result<SessionListing> {
    let paths = match manual {
        Some(root) => vec![root],
        None => yysls_storage::CaptureLocationConfig::configured_roots(data_root)?,
    };
    let mut sessions = Vec::new();
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    for root in paths {
        let canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if !seen.insert(canonical) { continue; }
        sessions.extend(scan_sessions(&root, &cfg.schema_profiles));
        roots.push(root);
    }
    sessions.sort_by(|a, b| (&b.date, &b.time, &b.id).cmp(&(&a.date, &a.time, &a.id)));
    Ok(SessionListing { roots, sessions })
}

#[derive(Debug, Clone)]
enum WorkerMsg {
    SessionsLoaded { request: u64, result: Result<SessionListing, String> },
    FightsLoaded { request: u64, key: String, result: Result<(Vec<BattleSummary>, Option<String>), String> },
    StatusLog(String),
    PackageGenerated { path: PathBuf, source: Option<PathBuf>, owner: Option<String> },
    GenerateFinished(String),
    LoginResult(Result<UploadUser, String>),
    LogoutDone,
    TasksLoaded(Result<Vec<ServerImportTask>, String>),
    UploadProgress(String),
    UploadDone { summary: String, url: Option<String>, completed: Vec<(PathBuf, bool)> },
    UpdateCheck(Result<UpdateState, String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Host {
    Standalone,
    Integrated,
    Preview,
}

// The named object guards the shared upload queue and resume file. Keeping it
// alive only while the window exists also permits reopening in the same process.
struct UploaderMutex(HANDLE);

impl UploaderMutex {
    fn acquire() -> Result<Option<Self>> {
        let name = to_wide("Local\\YyslsLogsRustUploaderSingleton");
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr()))? };
        let already_open = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let guard = Self(handle);
        if already_open {
            let class = to_wide(UPLOADER_CLASS);
            if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()) } {
                activate_workbench(hwnd);
            }
            return Ok(None);
        }
        Ok(Some(guard))
    }
}

impl Drop for UploaderMutex {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

// One queued wake per batch. Rapid progress reports replace the last progress
// text while terminal events and package selections keep their exact order.
struct WorkerMailbox {
    window: usize,
    messages: Mutex<Vec<WorkerMsg>>,
}

impl WorkerMailbox {
    fn send(&self, message: WorkerMsg) -> Result<()> {
        let mut messages = self.messages.lock().unwrap();
        if messages.is_empty() {
            unsafe { PostMessageW(HWND(self.window as _), WM_WORKER_READY, WPARAM(0), LPARAM(0))?; }
        }
        Self::push(&mut messages, message);
        Ok(())
    }

    fn push(messages: &mut Vec<WorkerMsg>, message: WorkerMsg) {
        match (messages.last_mut(), message) {
            (Some(WorkerMsg::UploadProgress(old)), WorkerMsg::UploadProgress(next))
            | (Some(WorkerMsg::StatusLog(old)), WorkerMsg::StatusLog(next)) => *old = next,
            (_, next) => messages.push(next),
        }
    }
}

// One in-memory check per queued file. A file checked offline is adopted on
// the next successful login. Files stay in the list when their owner signs out.
#[derive(Default)]
struct PackageChecks {
    owner: Option<String>,
    marks: HashMap<PathBuf, Option<String>>,
}

impl PackageChecks {
    fn switch(&mut self, owner: Option<String>) {
        if let Some(id) = &owner {
            for mark in self.marks.values_mut().filter(|v| v.is_none()) {
                *mark = Some(id.clone());
            }
        }
        self.owner = owner;
    }

    fn checked(&self, path: &Path) -> bool {
        self.marks.get(path) == Some(&self.owner)
    }

    fn select(&mut self, path: PathBuf) {
        self.marks.insert(path, self.owner.clone());
    }

    fn sync(&mut self, picked: Vec<PathBuf>) {
        self.marks.retain(|_, owner| *owner != self.owner);
        for path in picked { self.select(path); }
    }

    fn generated(&mut self, path: PathBuf, source: Option<PathBuf>, started_by: Option<String>) {
        // A login may have changed while the worker was still preparing the file.
        let owner = started_by.or_else(|| self.owner.clone());
        if let Some(source) = source {
            if self.marks.get(&source) == Some(&owner) {
                self.marks.remove(&source);
            }
        }
        self.marks.insert(path, owner);
    }
}

struct UploaderState {
    site_logo: SiteLogo,
    host: Host,
    _instance: Option<UploaderMutex>,
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    user_data_dir: PathBuf,
    source_roots: Vec<PathBuf>,
    manual_root: Option<PathBuf>,
    output_dir: PathBuf,
    settings: UploaderSettings,
    sessions: Vec<ScannedSession>,
    focused_package: Option<PathBuf>,
    fingerprints: HashMap<String, String>,
    checks: PackageChecks,
    scan_request: u64,
    scanning: bool,
    load_request: u64,
    loading_fights: bool,
    inspecting: Option<u64>,
    close_pending: bool,
    batch_stop: Arc<AtomicBool>,
    current_session_idx: Option<usize>,
    session_battles: HashMap<String, Vec<BattleSummary>>,
    selected_fight_paths: HashMap<String, HashSet<String>>,
    packages: Vec<PathBuf>,
    tasks: Vec<ServerImportTask>,
    client: Arc<UploadClient>,
    tx: Arc<WorkerMailbox>,
    busy_update: bool,
    update_ready: Option<String>,
    busy_account: bool,
    busy_generate: bool,
    busy_upload: bool,
    dpi_scale: f32,
    controls: Vec<ChildLayout>,
    refit_on_restore: bool,
    gdi: DarkGdiResources,
    account_text: String,
    update_btn_text: String,
    hwnd_main: HWND,
    hwnd_sessions: HWND,
    hwnd_fights: HWND,
    hwnd_chk_local_pre: HWND,
    hwnd_gen_btn: HWND,
    hwnd_status_log: HWND,
    hwnd_username: HWND,
    hwnd_password: HWND,
    hwnd_login_btn: HWND,
    hwnd_logout_btn: HWND,
    hwnd_packages: HWND,
    hwnd_chk_up_pre: HWND,
    hwnd_chk_clean_pkg: HWND,
    hwnd_chk_clean_sess: HWND,
    hwnd_upload_btn: HWND,
    hwnd_stop_btn: HWND,
    hwnd_upload_status: HWND,
    hwnd_tasks: HWND,
    hwnd_update_btn: HWND,
    hwnd_open_report_btn: HWND,
    last_report_url: Option<String>,
}

thread_local! {
    static UP_APP: RefCell<Option<UploaderState>> = const { RefCell::new(None) };
}

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn set_text(hwnd: HWND, s: &str) {
    let w = to_wide(s);
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

// ── Panic-proof UI sync helpers (NEVER hold UP_APP.borrow_mut() across ANY Win32 message!) ──
fn ui_repaint() {
    let hwnd = UP_APP.with(|cell| cell.try_borrow().ok().and_then(|g| g.as_ref().map(|a| a.hwnd_main)));
    if let Some(h) = hwnd {
        unsafe {
            let _ = InvalidateRect(h, None, false);
        }
    }
}

impl UploaderState {
    fn busy(&self) -> bool {
        self.busy_upload || self.busy_generate || self.busy_account || self.busy_update
            || self.scanning || self.loading_fights || self.inspecting.is_some()
    }

    fn next_inspection(&mut self) -> Option<(Input, u64)> {
        if self.inspecting.is_some() || !self.loading_fights || self.host == Host::Preview {
            return None;
        }
        if self.close_pending {
            self.loading_fights = false;
            return None;
        }
        let Some(input) = self.focused() else {
            self.loading_fights = false;
            return None;
        };
        self.inspecting = Some(self.load_request);
        Some((input, self.load_request))
    }

    fn finish_inspection(&mut self, request: u64, key: &str) -> bool {
        if self.inspecting != Some(request) { return false; }
        self.inspecting = None;
        if request != self.load_request || self.focused().is_none_or(|focus| focus.key() != key) {
            return false;
        }
        self.loading_fights = false;
        true
    }

    fn session_root(&self, session: &ScannedSession) -> Option<(usize, &Path)> {
        let parent = session.session_dir.parent()?;
        self.source_roots.iter().enumerate().find(|(_, root)| root.as_path() == parent)
            .map(|(index, root)| (index + 1, root.as_path()))
    }

    fn add_package(&mut self, path: PathBuf) {
        if !self.packages.contains(&path) {
            self.checks.select(path.clone());
            self.packages.push(path);
        }
    }

    fn finish_packages(&mut self, completed: Vec<(PathBuf, bool)>) -> bool {
        let mut clear_focus = false;
        for (path, retained) in completed {
            self.checks.marks.remove(&path);
            if !retained {
                clear_focus |= self.focused_package.as_ref() == Some(&path);
                self.packages.retain(|f| f != &path);
                let key = package_key(&path);
                self.selected_fight_paths.remove(&key);
                self.fingerprints.remove(&key);
                self.session_battles.remove(&key);
            }
        }
        clear_focus
    }

    fn focused(&self) -> Option<Input> {
        if let Some(file) = &self.focused_package {
            return Some(Input::Package(file.clone()));
        }
        self.sessions.get(self.current_session_idx?).cloned().map(Input::Session)
    }

    fn selection(&self, key: &str) -> Result<Choice> {
        let rows = self.session_battles.get(key).ok_or_else(|| anyhow!("请先读取战斗场次"))?;
        let chosen = self.selected_fight_paths.get(key).ok_or_else(|| anyhow!("请先选择战斗场次"))?;
        Choice::new(rows, chosen, self.fingerprints.get(key).cloned())
    }
}

fn update_allowed(a: &UploaderState) -> bool {
    a.host == Host::Standalone && !a.close_pending && !a.busy()
}

fn persist_settings(dir: &Path, next: &mut UploaderSettings) -> Result<()> {
    let path = dir.join("uploader-settings.json");
    if !path.try_exists()? {
        return next.save(dir);
    }
    // The loader can fall back to defaults. Never replace a damaged or newer
    // settings document with those defaults, or drop keys from another client.
    let mut document = yysls_storage::read_json_value(&path)?;
    let previous: UploaderSettings = serde_json::from_value(document.clone())?;
    anyhow::ensure!(previous.schema_version == 1, "无法识别现有上传设置版本，原文件已保留");
    let fields = document.as_object_mut().ok_or_else(|| anyhow!("原上传设置格式无效"))?;
    let serde_json::Value::Object(changes) = serde_json::to_value(next)? else {
        return Err(anyhow!("上传设置格式无效"));
    };
    fields.extend(changes);
    yysls_storage::atomic_write_json(&path, &document, true)
}

fn change_setting(current: &mut UploaderSettings, dir: &Path, id: i32) -> Result<()> {
    let mut next = current.clone();
    match id {
        ID_CHK_LOCAL_PREPARSE => next.local_preparse = !next.local_preparse,
        ID_CHK_UPLOAD_PREPARSE => next.upload_preparse = !next.upload_preparse,
        ID_CHK_CLEAN_PKG => next.auto_clean_packages = !next.auto_clean_packages,
        ID_CHK_CLEAN_SESS if next.auto_clean_packages => next.auto_clean_sessions = !next.auto_clean_sessions,
        _ => return Ok(()),
    }
    if !next.auto_clean_packages { next.auto_clean_sessions = false; }
    if let Err(error) = persist_settings(dir, &mut next) {
        if (current.auto_clean_packages && !next.auto_clean_packages)
            || (current.auto_clean_sessions && !next.auto_clean_sessions)
        {
            *current = next;
            return Err(anyhow!("本次关闭清理的操作仅在当前窗口生效。下次打开请先检查清理设置。\n{error:#}"));
        }
        return Err(anyhow!("此次更改未生效，原设置已保留。\n{error:#}"));
    }
    *current = next;
    Ok(())
}

fn prompt_ready_update() {
    let info = UP_APP.with(|cell| {
        let guard = cell.try_borrow().ok()?;
        let app = guard.as_ref()?;
        if !update_allowed(app) { return None; }
        let product = app.resources_root.parent().unwrap_or(&app.resources_root);
        Some((app.hwnd_main, app.update_ready.clone()?,
            InstallContext::resolve(product.to_owned(), app.data_root.clone())))
    });
    if let Some((hwnd, version, ctx)) = info {
        let detail = format!("新版本 v{version} 已下载并验签完成，是否立即重启生效？");
        if crate::relaunch_for_update(hwnd, &ctx, true, &detail) {
            unsafe { PostQuitMessage(0) };
        }
    }
}

fn ui_sync_button_states() {
    let snap = UP_APP.with(|cell| {
        let g = cell.try_borrow().ok()?;
        let a = g.as_ref()?;
        let logged_in = a.client.current_user().is_some();
        Some((
            a.hwnd_gen_btn,
            !a.busy_generate && !a.busy_upload && !a.loading_fights && a.focused().is_some(),
            a.hwnd_login_btn,
            !logged_in && !a.busy_upload && !a.busy_account,
            a.hwnd_logout_btn,
            logged_in && !a.busy_upload && !a.busy_account,
            a.hwnd_upload_btn,
            logged_in && !a.busy_upload && !a.busy_account && !a.busy_generate && !a.loading_fights
                && a.packages.iter().any(|p| a.checks.checked(p)),
            a.hwnd_stop_btn,
            a.busy_upload,
            a.hwnd_chk_clean_sess,
            a.settings.auto_clean_packages && !a.busy_upload && !a.busy_generate,
            a.hwnd_open_report_btn,
            a.last_report_url.is_some(),
            a.hwnd_main,
            !a.busy_upload && !a.busy_generate,
            update_allowed(a), !a.scanning,
            [a.hwnd_sessions, a.hwnd_fights, a.hwnd_packages],
            [
                a.hwnd_chk_local_pre,
                a.hwnd_chk_up_pre,
                a.hwnd_chk_clean_pkg,
                a.hwnd_update_btn,
            ],
        ))
    });
    if let Some((
        h_gen, en_gen, h_login, en_login, h_logout, en_logout, h_up, en_up, h_stop, en_stop,
        h_cs, en_cs, h_rep, en_rep, main, ready, can_update, can_refresh, lists, extra,
    )) = snap
    {
        unsafe {
            let _ = EnableWindow(h_gen, en_gen);
            let _ = EnableWindow(h_login, en_login);
            let _ = EnableWindow(h_logout, en_logout);
            let _ = EnableWindow(h_up, en_up);
            let _ = EnableWindow(h_stop, en_stop);
            let _ = EnableWindow(h_cs, en_cs);
            let _ = EnableWindow(h_rep, en_rep);
            for h in lists.into_iter().chain(extra) {
                let _ = EnableWindow(h, ready);
            }
            if let Ok(h) = GetDlgItem(main, ID_CHECK_UPDATE) {
                let _ = EnableWindow(h, ready && can_update);
            }
            for id in [ID_SELECT_PACKAGES, ID_REMOVE_PACKAGE, ID_PACKAGE_FIGHTS,
                ID_CHANGE_DEST,
                ID_SELECT_ALL_FIGHTS, ID_CLEAR_FIGHTS, ID_SELECT_KILLS]
            {
                if let Ok(h) = GetDlgItem(main, id) { let _ = EnableWindow(h, ready); }
            }
            for id in [ID_REFRESH_SESSIONS, ID_CHANGE_SOURCE] {
                if let Ok(h) = GetDlgItem(main, id) { let _ = EnableWindow(h, ready && can_refresh); }
            }
            for id in [ID_REFRESH_TASKS, ID_CANCEL_TASK] {
                if let Ok(h) = GetDlgItem(main, id) { let _ = EnableWindow(h, en_logout); }
            }
            for h in [h_gen, h_login, h_logout, h_up, h_stop, h_cs, h_rep]
                .into_iter()
                .chain(extra)
            {
                let _ = InvalidateRect(h, None, false);
            }
        }
    }
}

fn ui_sync_sessions_listbox() {
    let snap = UP_APP.with(|cell| {
        let g = cell.try_borrow().ok()?;
        let a = g.as_ref()?;
        let ids: Vec<String> = a.sessions.iter().map(|s| s.id.clone()).collect();
        Some((a.hwnd_sessions, a.focused_package.is_none().then_some(a.hwnd_fights), ids))
    });
    if let Some((hs, hf, ids)) = snap {
        unsafe {
            SendMessageW(hs, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            if let Some(hf) = hf {
                SendMessageW(hf, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            }
            for id in ids {
                let w = to_wide(&id);
                SendMessageW(hs, LB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
            }
        }
    }
    ui_repaint();
}

fn ui_refresh_sessions() {
    // Large histories can involve thousands of small files. Never scan them on
    // the Win32 thread, or let a delayed response overwrite a newer folder.
    let job = UP_APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        let a = guard.as_mut()?;
        if a.close_pending || a.scanning || a.host == Host::Preview { return None; }
        a.sessions.clear();
        a.current_session_idx = None;
        if a.focused_package.is_none() {
            a.load_request += 1;
            a.loading_fights = false;
        }
        a.session_battles.retain(|key, _| key.starts_with("package:"));
        a.selected_fight_paths.retain(|key, _| key.starts_with("package:"));
        a.scan_request += 1;
        a.scanning = true;
        Some((a.scan_request, a.data_root.clone(), a.manual_root.clone(), Arc::clone(&a.bundle), a.tx.clone(), a.hwnd_status_log))
    });
    let Some((request, data_root, manual, cfg, tx, log)) = job else { return };
    ui_sync_sessions_listbox();
    ui_sync_button_states();
    if let Err(e) = std::thread::Builder::new().name("session-list".into()).spawn(move || {
        let result = scan_sources(&data_root, manual, &cfg).map_err(|e| format!("读取记录目录失败：{e}"));
        let _ = tx.send(WorkerMsg::SessionsLoaded { request, result });
    }) {
        UP_APP.with(|cell| {
            if let Some(a) = cell.borrow_mut().as_mut() { a.scanning = false; }
        });
        set_text(log, &format!("未能读取记录目录：{e}"));
        ui_sync_button_states();
    }
}

fn ui_redraw_fights_list(session_id: &str) {
    let snap = UP_APP.with(|cell| {
        let g = cell.try_borrow().ok()?;
        let a = g.as_ref()?;
        if a.focused()?.key() != session_id { return None; }
        let battles = a.session_battles.get(session_id)?;
        let selected = a.selected_fight_paths.get(session_id);
        let rows: Vec<(String, bool)> = battles
            .iter()
            .map(|b| {
                (
                    b.name.clone(),
                    selected.map(|s| s.contains(&b.path)).unwrap_or(true),
                )
            })
            .collect();
        Some((a.hwnd_fights, rows))
    });
    if let Some((hf, rows)) = snap {
        unsafe {
            SendMessageW(hf, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for (i, (name, is_sel)) in rows.into_iter().enumerate() {
                let w = to_wide(&name);
                SendMessageW(hf, LB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
                SendMessageW(
                    hf,
                    LB_SETSEL,
                    WPARAM(if is_sel { 1 } else { 0 }),
                    LPARAM(i as isize),
                );
            }
        }
    }
}

fn ui_clear_focus() {
    let list = UP_APP.with(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        let app = state.as_mut()?;
        app.focused_package = None;
        app.current_session_idx = None;
        app.load_request += 1;
        app.loading_fights = false;
        Some(app.hwnd_fights)
    });
    if let Some(list) = list {
        unsafe { SendMessageW(list, LB_RESETCONTENT, WPARAM(0), LPARAM(0)); }
    }
    ui_sync_button_states();
    ui_repaint();
}

fn ui_load_fights(idx: Option<usize>, package: Option<PathBuf>) {
    let job = UP_APP.with(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        let app = state.as_mut()?;
        if app.close_pending || app.host == Host::Preview { return None; }
        if package.is_none() && idx.is_none_or(|i| i >= app.sessions.len()) { return None; }
        app.focused_package = package;
        app.current_session_idx = idx;
        app.load_request += 1;
        app.loading_fights = true;
        Some((app.hwnd_fights, app.hwnd_status_log, app.hwnd_sessions))
    });
    let Some((hf, log, hs)) = job else { return };
    unsafe {
        if idx.is_none() {
            SendMessageW(hs, LB_SETSEL, WPARAM(0), LPARAM(-1));
        }
        SendMessageW(hf, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    }
    ui_sync_button_states();
    ui_repaint();
    set_text(log, "正在读取场次…");
    start_fight_inspection();
}

// Rapid list navigation keeps one running inspection and the latest selection.
fn start_fight_inspection() {
    let job = UP_APP.with(|cell| {
        let mut state = cell.try_borrow_mut().ok()?;
        let app = state.as_mut()?;
        let (input, request) = app.next_inspection()?;
        Some((input, request, Arc::clone(&app.bundle), app.tx.clone()))
    });
    let Some((input, request, cfg, tx)) = job else { return };
    let errors = tx.clone();
    let key = input.key();
    if let Err(e) = std::thread::Builder::new().name("fight-list".into()).spawn(move || {
        let result = package_jobs::inspect(&input, &cfg).map_err(|err| format!("{err:#}"));
        let _ = tx.send(WorkerMsg::FightsLoaded {request, key: input.key(), result});
    }) {
        let _ = errors.send(WorkerMsg::FightsLoaded {request, key, result: Err(e.to_string())});
    }
}

fn ui_current_packages() -> Vec<PathBuf> {
    let data = UP_APP.with(|cell| {
        let state = cell.try_borrow().ok()?;
        let a = state.as_ref()?;
        Some((a.hwnd_packages, a.packages.clone()))
    });
    let Some((list, paths)) = data else {return Vec::new()};
    paths.into_iter().enumerate().filter_map(|(idx,p)| {
        let selected = unsafe {SendMessageW(list, LB_GETSEL, WPARAM(idx), LPARAM(0)).0 > 0};
        selected.then_some(p)
    }).collect()
}

fn ui_sync_current_fight_selection() {
    let snap = UP_APP.with(|cell| {
        let g = cell.try_borrow().ok()?;
        let a = g.as_ref()?;
        if a.loading_fights { return None; }
        let key = a.focused()?.key();
        let paths: Vec<String> = a
            .session_battles
            .get(&key)?
            .iter()
            .map(|b| b.path.clone())
            .collect();
        Some((a.hwnd_fights, key, paths))
    });
    let Some((hf, sid, paths)) = snap else {
        return;
    };
    let mut set = HashSet::new();
    for (i, path) in paths.into_iter().enumerate() {
        let sel = unsafe { SendMessageW(hf, LB_GETSEL, WPARAM(i), LPARAM(0)).0 };
        if sel > 0 {
            set.insert(path);
        }
    }
    UP_APP.with(|cell| {
        if let Ok(mut g) = cell.try_borrow_mut() {
            if let Some(a) = g.as_mut() {
                a.selected_fight_paths.insert(sid, set);
                unsafe { let _ = InvalidateRect(a.hwnd_packages, None, false); }
            }
        }
    });
}

fn ui_refresh_packages_list() {
    let snap = UP_APP.with(|cell| {
        let g = cell.try_borrow().ok()?;
        let a = g.as_ref()?;
        let names: Vec<String> = a
            .packages
            .iter()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned())
            })
            .collect();
        let flags: Vec<_> = a.packages.iter().map(|p| a.checks.checked(p)).collect();
        Some((a.hwnd_packages, names, flags))
    });
    if let Some((hp, names, flags)) = snap {
        unsafe {
            SendMessageW(hp, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for name in names {
                let w = to_wide(&name);
                SendMessageW(hp, LB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
            }
            for (i, selected) in flags.into_iter().enumerate() {
                SendMessageW(hp, LB_SETSEL, WPARAM(selected as usize), LPARAM(i as isize));
            }
        }
    }
    ui_sync_button_states();
}

fn ui_load_tasks(cancel: Option<String>) {
    let info = UP_APP.with(|cell| {
        let mut g = cell.try_borrow_mut().ok()?;
        let a = g.as_mut()?;
        if a.close_pending || a.host == Host::Preview || a.busy_account || a.busy_upload
            || a.client.current_user().is_none() {
            return None;
        }
        a.busy_account = true;
        Some((Arc::clone(&a.client), a.tx.clone()))
    });
    if let Some((client, tx)) = info {
        ui_sync_button_states();
        std::thread::spawn(move || {
            let result = cancel.as_deref().map(|id| client.cancel_task(id)).transpose()
                .and_then(|_| client.tasks()).map_err(|err| err.to_string());
            let _ = tx.send(WorkerMsg::TasksLoaded(result));
        });
    }
}

fn ui_refresh_tasks_list() {
    let snap = UP_APP.with(|cell| {
        let g = cell.try_borrow().ok()?;
        let a = g.as_ref()?;
        let ids: Vec<String> = a.tasks.iter().map(|t| t.id.clone()).collect();
        Some((a.hwnd_tasks, ids))
    });
    if let Some((ht, ids)) = snap {
        unsafe {
            SendMessageW(ht, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for id in ids {
                let w = to_wide(&id);
                SendMessageW(ht, LB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
            }
        }
    }
}

fn selected_sessions(hwnd: HWND) -> Vec<usize> {
    unsafe {
        let count = SendMessageW(hwnd, LB_GETSELCOUNT, WPARAM(0), LPARAM(0)).0;
        if count <= 0 { return Vec::new(); }
        let mut indices = vec![0i32; count as usize];
        let n = SendMessageW(hwnd, LB_GETSELITEMS, WPARAM(indices.len()), LPARAM(indices.as_mut_ptr() as isize)).0;
        if n != count { return Vec::new(); }
        indices.into_iter().filter_map(|idx| usize::try_from(idx).ok()).collect()
    }
}

fn generation_inputs(a: &UploaderState) -> Result<Vec<(Input, Option<Choice>)>> {
    anyhow::ensure!(!a.loading_fights, "场次仍在读取");
    if let Some(file) = &a.focused_package {
        let input = Input::Package(file.clone());
        let choice = a.selection(&input.key())?;
        return Ok(vec![(input, Some(choice))]);
    }
    let indices = selected_sessions(a.hwnd_sessions);
    anyhow::ensure!(!indices.is_empty(), "请先选择会话或打开已有包的场次。");
    indices.into_iter().map(|i| {
        let session = a.sessions.get(i).ok_or_else(|| anyhow!("会话列表已变化，请刷新"))?;
        let key = package_jobs::session_key(session);
        let choice = if a.session_battles.contains_key(&key)
            || a.selected_fight_paths.contains_key(&key) || a.current_session_idx == Some(i)
        {
            Some(a.selection(&key).map_err(|e| anyhow!("{}  {}：{e}",session.date,session.time))?)
        } else {
            // An additional whole session selected as part of a range. Load
            // its index on the worker. Never use this path for a cleared tab.
            None
        };
        Ok((Input::Session(session.clone()), choice))
    }).collect()
}

fn ui_start_generate() {
    ui_sync_current_fight_selection();
    let prep = UP_APP.with(|cell| {
        let mut g = cell.try_borrow_mut().ok()?;
        let a = g.as_mut()?;
        if a.busy_generate || a.busy_upload || a.loading_fights { return None; }
        let inputs = match generation_inputs(a) {
            Ok(v) => v,
            Err(e) => return Some(Err((a.hwnd_main, e.to_string()))),
        };
        a.busy_generate = true;
        Some(Ok((a.hwnd_status_log, inputs, a.settings.local_preparse, a.output_dir.clone(),
            Arc::clone(&a.bundle), a.tx.clone(), a.user_data_dir.clone(), a.checks.owner.clone())))
    });
    let Some(result) = prep else { return };
    let (log, inputs, parsed, output_dir, bundle, tx, user_data_dir, owner) = match result {
        Ok(v) => v,
        Err((hwnd,message)) => { msg_warn(hwnd, "生成上传包", &message); return; }
    };
    ui_sync_button_states();
    set_text(log, "正在生成所选战斗的上传包…");
    std::thread::spawn(move || {
        let mut messages = Vec::new();
        let total = inputs.len();
        for (i, (input, choice)) in inputs.into_iter().enumerate() {
            let stem = input.output_stem();
            let result = (|| -> Result<_> {
                let choice = match choice {
                    Some(choice) => choice,
                    None => {
                        let (rows, hash) = package_jobs::inspect(&input, &bundle)?;
                        let all = rows.iter().map(|row| row.path.clone()).collect();
                        Choice::new(&rows, &all, hash)?
                    }
                };
                let ext = if parsed { ".parsed.yylogs" } else { ".yylogs" };
                let mut dest = output_dir.join(format!("{stem}{ext}"));
                let mut suffix = 1u32;
                while dest.try_exists()? {
                    dest = output_dir.join(format!("{stem}-{suffix}{ext}"));
                    suffix += 1;
                }
                let built = package_jobs::generate(&input, &choice, &dest, parsed, &bundle, |p| {
                    let _ = tx.send(WorkerMsg::StatusLog(format!(
                        "第 {}/{total} 个包 [{}/{}] {}",i+1,p.done,p.total,p.file)));
                })?;
                if let Input::Session(sess) = &input {
                    let full = choice.full && !sess.interrupted && !sess.statistics_only
                        && !sess.requires_schema_repair && built.warnings.is_empty();
                    record_package_lineage(
                        &user_data_dir, &built.path, &sess.id, &sess.session_dir, &sess.original_capture, full,
                    );
                }
                let note = match &input {
                    Input::Session(s) if s.requires_schema_repair || s.statistics_only => "（仅结算统计）",
                    _ if !built.warnings.is_empty() => "（忽略了未完整写入的末行，原记录已保留）",
                    _ => "",
                };
                let summary = format!("生成完成{note}：{}（{}，原始 {}，共 {} 个文件）",
                    built.path.display(), format_size(built.bytes), format_size(built.raw_bytes), built.files);
                let source = if let Input::Package(path) = &input { Some(path.clone()) } else { None };
                let _ = tx.send(WorkerMsg::PackageGenerated {path: built.path, source, owner: owner.clone()});
                Ok(summary)
            })();
            messages.push(result.unwrap_or_else(|e| format!("{stem} 生成失败：{e}")));
        }
        let _ = tx.send(WorkerMsg::GenerateFinished(messages.join("\r\n")));
    });
}

fn ui_start_upload() {
    ui_sync_current_fight_selection();
    let selected = ui_current_packages();
    let prep = UP_APP.with(|cell| {
        let mut g = cell.try_borrow_mut().ok()?;
        let a = g.as_mut()?;
        if a.busy_upload || a.busy_generate || a.busy_account || a.loading_fights { return None; }
        let user = a.client.current_user()?;
        if a.checks.owner.as_ref() != Some(&user.id_key()) || selected.iter().any(|p| !a.checks.checked(p)) {
            return Some(Err((a.hwnd_main, "上传账号或已选文件发生变化，请重新勾选。".into())));
        }
        if selected.is_empty() {
            return Some(Err((a.hwnd_main,"请先选择至少一个 .yylogs 文件。".to_string())));
        }
        let mut chosen = Vec::new();
        for pkg in selected {
            let key = package_key(&pkg);
            let choice = if a.fingerprints.contains_key(&key) {
                match a.selection(&key) {
                    Ok(choice) => Some(choice),
                    Err(e) => return Some(Err((a.hwnd_main,format!("{}：{e}",pkg.display())))),
                }
            } else { None };
            chosen.push((pkg,choice));
        }
        a.busy_upload = true;
        a.batch_stop = Arc::new(AtomicBool::new(false));
        let mut roots = yysls_storage::CaptureLocationConfig::load_roots(&a.data_root);
        if let Some(root) = &a.manual_root { roots.push(root.clone()); }
        Some(Ok((a.hwnd_upload_status, Arc::clone(&a.client), Arc::clone(&a.bundle),
            a.settings.clone(), a.user_data_dir.clone(), a.data_root.clone(), roots,
            a.tx.clone(), chosen, Arc::clone(&a.batch_stop))))
    });
    let Some(result) = prep else { return };
    let (h_status, client, bundle, settings, user_data_dir, data_root, valid_roots, tx, chosen, stop) =
        match result {
            Ok(v) => v,
            Err((hwnd,message)) => { msg_warn(hwnd, "上传", &message); return; }
        };
    ui_sync_button_states();
    set_text(h_status, "准备上传所选包…");

    std::thread::spawn(move || {
        let mut results = Vec::new();
        let mut completed = Vec::new();
        let mut last_url: Option<String> = None;
        for (pkg,choice) in chosen {
            let _ = tx.send(WorkerMsg::UploadProgress("正在核对上传包与所选场次…".into()));
            let prepared = match package_jobs::prepare_upload(
                &client, &pkg, choice.as_ref(), settings.upload_preparse, &bundle, &stop, |p| {
                    let _ = tx.send(WorkerMsg::UploadProgress(format!("本地处理 [{}/{}] {}",p.done,p.total,p.file)));
                },
            ) {
                Ok(v) => v,
                Err(e) => {
                    results.push(format!("未上传 {}：{e}",pkg.display()));
                    break;
                }
            };
            let tx_p = tx.clone();
            let up_res = client.upload_prepared(&prepared.path, prepared.stamp.as_ref(), &stop, move |p| {
                let pct = if p.total > 0 {
                    (p.done as f64 / p.total as f64 * 100.0).min(100.0)
                } else {
                    0.0
                };
                let mibs = p.speed_bps / (1024.0 * 1024.0);
                let stage_cn = match p.stage.as_str() {
                    "uploading" => "上传中",
                    "committing" => "服务器解析中",
                    "complete" => "已完成",
                    other => other,
                };
                let _ = tx_p.send(WorkerMsg::UploadProgress(format!(
                    "{stage_cn} {pct:.1}% ({} / {}) · {mibs:.2} MiB/s",
                    format_size(p.done),
                    format_size(p.total)
                )));
            });

            let partial = prepared.partial;
            match up_res {
                Ok(done) => {
                    // A completed legacy job can lack a report code. Never leave
                    // the previous package's link attached to that result.
                    last_url = done.report_code.as_deref()
                        .and_then(|code| client.report_url(code).ok());
                    let clean = if settings.auto_clean_packages && !prepared.unchanged(&bundle) {
                        yysls_storage::CleanupOutcome {
                            note: Some("上传期间源包已变化，已保留本地文件与原始记录".into()),
                            ..Default::default()
                        }
                    } else {
                        cleanup_after_completed_upload(
                            &pkg,
                            partial,
                            &user_data_dir,
                            &data_root,
                            &valid_roots,
                            &settings,
                        )
                    };
                    let mut line = format!("已上传 {}", pkg.display());
                    if let Some(url) = last_url.as_deref() {
                        line.push_str(&format!(" → {url}"));
                    } else {
                        line.push_str("，网站没有返回报告编号，可在网页报告库查看");
                    }
                    if clean.package_deleted {
                        line.push_str(" [已清理本地包]");
                    }
                    if clean.session_deleted {
                        line.push_str(" [已清理原始记录]");
                    }
                    if let Some(note) = clean.note {
                        line.push_str(&format!(" ({note})"));
                    }
                    results.push(line);
                    // Resolve package state on the worker, never on the home/UI thread.
                    let retained = !clean.package_deleted && pkg.exists();
                    completed.push((pkg, retained));
                }
                Err(e) => {
                    results.push(format!("上传中断 {}：{e}",pkg.display()));
                    break;
                }
            }
        }
        let _ = tx.send(WorkerMsg::UploadDone {summary: results.join("\r\n"), url: last_url, completed});
    });
}

fn paint_uploader_window(hwnd: HWND, hdc: HDC, app: &UploaderState) {
    let sx = |v: i32| scale_px(v, app.dpi_scale);
    let mut cli = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut cli);
        FillRect(hdc, &cli, app.gdi.br_window);
    }

    // ── Top Brand Header Bar ──
    let header_rc = RECT {
        left: 0,
        top: 0,
        right: cli.right,
        bottom: sx(56),
    };
    unsafe {
        FillRect(hdc, &header_rc, app.gdi.br_header);
    }
    draw_hline(hdc, 0, cli.right, sx(56), COL_BORDER_DIVIDER);

    app.site_logo.paint(hdc, app.dpi_scale);
    draw_text_line(
        hdc,
        app.gdi.font_title,
        COL_TEXT_PRIMARY,
        RECT {
            left: sx(60),
            top: sx(12),
            right: sx(210),
            bottom: sx(36),
        },
        "燕云 LOGS",
        0,
    );
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_MUTED,
        RECT {
            left: sx(60),
            top: sx(34),
            right: sx(648),
            bottom: sx(50),
        },
        "记录工作台 · 场次自选 · 本地预解析 · 分片断点续传 · 纯原生 Rust 零依赖",
        0,
    );
    // Version pill
    let ver_pill = format!("v{APP_VERSION}-rust");
    draw_pill(
        hdc,
        app.gdi.font_badge,
        sx(760),
        sx(16),
        sx(24),
        sx(10),
        sx(12),
        &ver_pill,
        COL_GOLD_PILL_BG,
        COL_GOLD_PILL_BORDER,
        COL_GOLD,
    );

    let card_rad = sx(10);
    let lx = sx(16);
    let lr = sx(556);
    let rx = sx(570);
    let rr = cli.right - sx(16);

    // ── Card 01: 选择战斗记录与场次 ──
    draw_round_box(
        hdc,
        RECT {
            left: lx,
            top: sx(66),
            right: lr,
            bottom: sx(436),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    let w01 = draw_pill(
        hdc,
        app.gdi.font_badge,
        lx + sx(14),
        sx(78),
        sx(20),
        sx(7),
        sx(5),
        "01",
        COL_GOLD_PILL_BG,
        COL_GOLD_PILL_BORDER,
        COL_GOLD,
    );
    draw_text_line(
        hdc,
        app.gdi.font_section,
        COL_TEXT_PRIMARY,
        RECT {
            left: lx + sx(22) + w01,
            top: sx(76),
            right: sx(376),
            bottom: sx(100),
        },
        "选择战斗记录与场次",
        0,
    );

    // Source location inset pill
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(14),
            top: sx(106),
            right: lr - sx(14),
            bottom: sx(132),
        },
        sx(6),
        COL_BG_INSET,
        COL_BORDER_DIVIDER,
    );
    let src_text = if app.scanning {
        "正在读取本地战斗记录…".to_string()
    } else if app.source_roots.len() > 1 {
        let (index, folder) = app.current_session_idx.and_then(|i| app.sessions.get(i))
            .and_then(|s| app.session_root(s)).unwrap_or((1, &app.source_roots[0]));
        format!("目录 {index}/{} · 共 {} 个会话  {}", app.source_roots.len(), app.sessions.len(), folder.display())
    } else if let Some(root) = app.source_roots.first() {
        format!("记录来源：{}（共 {} 个会话）", root.display(), app.sessions.len())
    } else {
        "未找到可用记录目录".to_string()
    };
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_SECONDARY,
        RECT {
            left: lx + sx(24),
            top: sx(106),
            right: lr - sx(24),
            bottom: sx(132),
        },
        &src_text,
        0,
    );

    // Sessions listbox frame
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(13),
            top: sx(139),
            right: lr - sx(13),
            bottom: sx(270),
        },
        sx(6),
        COL_BG_INPUT,
        COL_BORDER_CARD,
    );

    // Fights sub-header
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_SECONDARY,
        RECT {
            left: lx + sx(14),
            top: sx(278),
            right: sx(300),
            bottom: sx(298),
        },
        if app.loading_fights { "正在读取场次…" }
        else if app.focused_package.is_some() { "已有包场次（仅上传勾选项）" }
        else { "会话战斗场次（可多选）" },
        0,
    );
    // Fights listbox frame
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(13),
            top: sx(303),
            right: lr - sx(13),
            bottom: sx(424),
        },
        sx(6),
        COL_BG_INPUT,
        COL_BORDER_CARD,
    );

    // ── Card 02: 生成上传包 ──
    draw_round_box(
        hdc,
        RECT {
            left: lx,
            top: sx(448),
            right: lr,
            bottom: sx(684),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    let w02 = draw_pill(
        hdc,
        app.gdi.font_badge,
        lx + sx(14),
        sx(460),
        sx(20),
        sx(7),
        sx(5),
        "02",
        COL_GOLD_PILL_BG,
        COL_GOLD_PILL_BORDER,
        COL_GOLD,
    );
    draw_text_line(
        hdc,
        app.gdi.font_section,
        COL_TEXT_PRIMARY,
        RECT {
            left: lx + sx(22) + w02,
            top: sx(458),
            right: sx(350),
            bottom: sx(482),
        },
        "生成上传包",
        0,
    );
    // Output folder inset
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(14),
            top: sx(488),
            right: lr - sx(14),
            bottom: sx(514),
        },
        sx(6),
        COL_BG_INSET,
        COL_BORDER_DIVIDER,
    );
    let dst_text = format!("保存到：{}", app.output_dir.display());
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_SECONDARY,
        RECT {
            left: lx + sx(24),
            top: sx(488),
            right: lr - sx(24),
            bottom: sx(514),
        },
        &dst_text,
        0,
    );
    // Status log inset frame
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(13),
            top: sx(585),
            right: lr - sx(13),
            bottom: sx(672),
        },
        sx(6),
        COL_BG_INSET,
        COL_BORDER_DIVIDER,
    );

    // ── Card 03: 同步到报告库 ──
    draw_round_box(
        hdc,
        RECT {
            left: rx,
            top: sx(66),
            right: rr,
            bottom: sx(684),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    let w03 = draw_pill(
        hdc,
        app.gdi.font_badge,
        rx + sx(14),
        sx(78),
        sx(20),
        sx(7),
        sx(5),
        "03",
        COL_GOLD_PILL_BG,
        COL_GOLD_PILL_BORDER,
        COL_GOLD,
    );
    draw_text_line(
        hdc,
        app.gdi.font_section,
        COL_TEXT_PRIMARY,
        RECT {
            left: rx + sx(22) + w03,
            top: sx(76),
            right: rr - sx(80),
            bottom: sx(100),
        },
        "同步到报告库",
        0,
    );
    draw_text_line(
        hdc,
        app.gdi.font_badge,
        COL_TEXT_MUTED,
        RECT {
            left: rr - sx(90),
            top: sx(78),
            right: rr - sx(14),
            bottom: sx(98),
        },
        if app.client.current_user().is_some() {"已登录"} else {"未登录"},
        DT_RIGHT.0,
    );

    // Account inset card
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(14),
            top: sx(106),
            right: rr - sx(14),
            bottom: sx(218),
        },
        sx(8),
        COL_BG_INSET,
        COL_BORDER_DIVIDER,
    );
    draw_text_line(
        hdc,
        app.gdi.font_body_bold,
        COL_TEXT_PRIMARY,
        RECT {
            left: rx + sx(24),
            top: sx(113),
            right: rr - sx(88),
            bottom: sx(133),
        },
        &app.account_text,
        0,
    );
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_MUTED,
        RECT {
            left: rx + sx(24),
            top: sx(132),
            right: rr - sx(88),
            bottom: sx(147),
        },
        if app.checks.owner.is_some() {
            "浏览器需单独登录，登录后请重新打开报告。"
        } else {
            "yylogs.dreemurr.net · 密码不保存在本机"
        },
        0,
    );

    // Username & password input frames
    let focus_hwnd = unsafe { GetFocus() };
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(24),
            top: sx(151),
            right: rx + sx(185),
            bottom: sx(179),
        },
        sx(6),
        COL_BG_INPUT,
        if focus_hwnd == app.hwnd_username {
            COL_GOLD
        } else {
            COL_BORDER_INPUT
        },
    );
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(193),
            top: sx(151),
            right: rr - sx(24),
            bottom: sx(179),
        },
        sx(6),
        COL_BG_INPUT,
        if focus_hwnd == app.hwnd_password {
            COL_GOLD
        } else {
            COL_BORDER_INPUT
        },
    );

    // Packages header + listbox frame
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_SECONDARY,
        RECT {
            left: rx + sx(14),
            top: sx(227),
            right: rx + sx(180),
            bottom: sx(247),
        },
        "待上传文件队列",
        0,
    );
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(13),
            top: sx(252),
            right: rr - sx(13),
            bottom: sx(346),
        },
        sx(6),
        COL_BG_INPUT,
        COL_BORDER_CARD,
    );

    // Upload options inset card
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(14),
            top: sx(354),
            right: rr - sx(14),
            bottom: sx(434),
        },
        sx(8),
        COL_BG_INSET,
        COL_BORDER_DIVIDER,
    );

    // Upload status log frame
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(13),
            top: sx(482),
            right: rr - sx(13),
            bottom: sx(564),
        },
        sx(6),
        COL_BG_INSET,
        COL_BORDER_DIVIDER,
    );

    // Server tasks header + listbox frame
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_SECONDARY,
        RECT {
            left: rx + sx(14),
            top: sx(572),
            right: rx + sx(180),
            bottom: sx(592),
        },
        "账号云端解析任务",
        0,
    );
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(13),
            top: sx(597),
            right: rr - sx(13),
            bottom: sx(672),
        },
        sx(6),
        COL_BG_INPUT,
        COL_BORDER_CARD,
    );
}

fn draw_uploader_item(dis: &DRAWITEMSTRUCT, app: &UploaderState) -> bool {
    let id = dis.CtlID as i32;
    let sx = |v: i32| scale_px(v, app.dpi_scale);

    match id {
        ID_CHECK_UPDATE => {
            draw_dark_button(dis, &app.update_btn_text, ButtonVariant::Quiet, app.gdi.font_small, COL_BG_HEADER, app.dpi_scale, false);
            true
        }
        ID_REFRESH_SESSIONS => {
            draw_dark_button(dis, "刷新列表", ButtonVariant::Quiet, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_CHANGE_SOURCE => {
            draw_dark_button(dis, "更换目录", ButtonVariant::Secondary, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_SELECT_KILLS => {
            draw_dark_button(dis, "仅击杀", ButtonVariant::Quiet, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_PACKAGE_FIGHTS => {
            draw_dark_button(dis, "选场", ButtonVariant::Quiet, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_SELECT_ALL_FIGHTS => {
            draw_dark_button(dis, "全选场次", ButtonVariant::Quiet, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_CLEAR_FIGHTS => {
            draw_dark_button(dis, "清空勾选", ButtonVariant::Quiet, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_CHANGE_DEST => {
            draw_dark_button(dis, "更换目录", ButtonVariant::Quiet, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_OPEN_DEST => {
            draw_dark_button(dis, "打开文件夹 ↗", ButtonVariant::Secondary, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_GENERATE => {
            draw_dark_button(dis, "生成所选压缩包 →", ButtonVariant::Primary, app.gdi.font_body_bold, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_LOGOUT => {
            draw_dark_button(dis, "退出", ButtonVariant::Danger, app.gdi.font_small, COL_BG_INSET, app.dpi_scale, false);
            true
        }
        ID_LOGIN => {
            draw_dark_button(dis, "登录账号", ButtonVariant::Secondary, app.gdi.font_body_bold, COL_BG_INSET, app.dpi_scale, false);
            true
        }
        ID_SELECT_PACKAGES => {
            draw_dark_button(dis, "选择已有包 +", ButtonVariant::Secondary, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_REMOVE_PACKAGE => {
            draw_dark_button(dis, "移除", ButtonVariant::Danger, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_UPLOAD => {
            draw_dark_button(dis, "上传所选包 ↑", ButtonVariant::Primary, app.gdi.font_body_bold, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_STOP_UPLOAD => {
            draw_dark_button(dis, "停止上传", ButtonVariant::Danger, app.gdi.font_body, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_OPEN_REPORT => {
            draw_dark_button(dis, "打开报告网页 ↗", ButtonVariant::Secondary, app.gdi.font_body, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_REFRESH_TASKS => {
            draw_dark_button(dis, "刷新", ButtonVariant::Quiet, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_CANCEL_TASK => {
            draw_dark_button(dis, "取消任务", ButtonVariant::Danger, app.gdi.font_small, COL_BG_CARD, app.dpi_scale, false);
            true
        }
        ID_CHK_LOCAL_PREPARSE => {
            draw_dark_checkbox(
                dis,
                "先在本地预解析为轻量报告包（推荐大文件，体积通常缩小 90%+）",
                app.settings.local_preparse,
                app.gdi.font_small,
                COL_BG_CARD,
                app.dpi_scale,
            );
            true
        }
        ID_CHK_UPLOAD_PREPARSE => {
            draw_dark_checkbox(
                dis,
                "对未预解析的原始包先本地预解析再上传",
                app.settings.upload_preparse,
                app.gdi.font_small,
                COL_BG_INSET,
                app.dpi_scale,
            );
            true
        }
        ID_CHK_CLEAN_PKG => {
            draw_dark_checkbox(
                dis,
                "上传完成后自动删除本地上传包 (.yylogs)",
                app.settings.auto_clean_packages,
                app.gdi.font_small,
                COL_BG_INSET,
                app.dpi_scale,
            );
            true
        }
        ID_CHK_CLEAN_SESS => {
            draw_dark_checkbox(
                dis,
                "整段会话上传后清理原始记录（采集中自动保护）",
                app.settings.auto_clean_sessions,
                app.gdi.font_small,
                COL_BG_INSET,
                app.dpi_scale,
            );
            true
        }
        ID_SESSIONS_LIST => {
            let idx = dis.itemID as usize;
            if dis.itemID == u32::MAX || idx >= app.sessions.len() {
                return true;
            }
            let s = &app.sessions[idx];
            let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
            draw_dark_list_row_bg(dis.hDC, dis.rcItem, idx, selected, app.dpi_scale);

            let mut x = dis.rcItem.left + sx(10);
            let pill_h = sx(18);
            let pill_y = dis.rcItem.top + ((dis.rcItem.bottom - dis.rcItem.top - pill_h) / 2);
            let battles = s
                .battle_count
                .map(|n| format!("{n} 场"))
                .unwrap_or_else(|| "待恢复".into());
            let bw = draw_pill(
                dis.hDC,
                app.gdi.font_badge,
                x,
                pill_y,
                pill_h,
                sx(6),
                sx(4),
                &battles,
                COL_SELF_BG,
                COL_SELF_BORDER,
                COL_SELF_TEXT,
            );
            x += bw + sx(8);

            if s.interrupted {
                let tw = draw_pill(
                    dis.hDC,
                    app.gdi.font_badge,
                    x,
                    pill_y,
                    pill_h,
                    sx(6),
                    sx(4),
                    "未完整",
                    COL_BOSS_BG,
                    COL_BOSS_BORDER,
                    COL_BOSS_TEXT,
                );
                x += tw + sx(8);
            }

            let size_str = format_size(s.raw_bytes);
            draw_list_row_right_tag(
                dis.hDC,
                app.gdi.font_small,
                dis.rcItem,
                sx(10),
                &size_str,
                if selected { COL_GOLD } else { COL_TEXT_MUTED },
            );

            let mut title = format!("{}  {}", s.date, s.time);
            if app.source_roots.len() > 1 {
                if let Some((i, _)) = app.session_root(s) { title.push_str(&format!("  ·  目录 {i}")); }
            }
            draw_text_line(
                dis.hDC,
                if selected { app.gdi.font_body_bold } else { app.gdi.font_body },
                COL_TEXT_PRIMARY,
                RECT {
                    left: x,
                    top: dis.rcItem.top,
                    right: dis.rcItem.right - sx(85),
                    bottom: dis.rcItem.bottom,
                },
                &title,
                0,
            );
            true
        }
        ID_FIGHTS_LIST => {
            let idx = dis.itemID as usize;
            let battles = app.focused().and_then(|source| app.session_battles.get(&source.key()));
            let Some(b) = battles.and_then(|v| v.get(idx)) else {
                return true;
            };
            let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
            draw_dark_list_row_bg(dis.hDC, dis.rcItem, idx, selected, app.dpi_scale);

            let mut x = dis.rcItem.left + sx(10);
            let chk = if selected { "✓" } else { "○" };
            draw_text_line(
                dis.hDC,
                app.gdi.font_body_bold,
                if selected { COL_GOLD } else { COL_TEXT_MUTED },
                RECT {
                    left: x,
                    top: dis.rcItem.top,
                    right: x + sx(16),
                    bottom: dis.rcItem.bottom,
                },
                chk,
                0,
            );
            x += sx(20);

            let pill_h = sx(18);
            let pill_y = dis.rcItem.top + ((dis.rcItem.bottom - dis.rcItem.top - pill_h) / 2);
            let (lbl, bg, bd, fg) = if b.result == "kill" {
                ("击杀", COL_KILL_BG, COL_KILL_BORDER, COL_KILL_TEXT)
            } else {
                ("团灭", COL_WIPE_BG, COL_WIPE_BORDER, COL_WIPE_TEXT)
            };
            let pw = draw_pill(dis.hDC, app.gdi.font_badge, x, pill_y, pill_h, sx(6), sx(4), lbl, bg, bd, fg);
            x += pw + sx(8);

            let meta = format!("{:.0}s · 伤害 {:.0}", b.duration_sec, b.total_damage);
            draw_list_row_right_tag(
                dis.hDC,
                app.gdi.font_small,
                dis.rcItem,
                sx(10),
                &meta,
                if selected { COL_TEXT_SECONDARY } else { COL_TEXT_MUTED },
            );

            let name = format!("#{} {}", b.index, b.name);
            draw_text_line(
                dis.hDC,
                if selected { app.gdi.font_body_bold } else { app.gdi.font_body },
                COL_TEXT_PRIMARY,
                RECT {
                    left: x,
                    top: dis.rcItem.top,
                    right: dis.rcItem.right - sx(155),
                    bottom: dis.rcItem.bottom,
                },
                &name,
                0,
            );
            true
        }
        ID_PACKAGES_LIST => {
            let idx = dis.itemID as usize;
            let Some(p) = app.packages.get(idx) else {
                return true;
            };
            let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
            draw_dark_list_row_bg(dis.hDC, dis.rcItem, idx, selected, app.dpi_scale);

            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string_lossy().into_owned());
            let key = package_key(p);
            let size = if let Some(chosen) = app.selected_fight_paths.get(&key) {
                format!("{}/{} 场",chosen.len(),app.session_battles.get(&key).map_or(0, Vec::len))
            } else {
                fs::metadata(p).map(|m| format_size(m.len())).unwrap_or_default()
            };
            draw_list_row_right_tag(
                dis.hDC,
                app.gdi.font_small,
                dis.rcItem,
                sx(10),
                &size,
                if selected { COL_GOLD } else { COL_TEXT_MUTED },
            );
            let prefix = if selected { "✓ " } else { "○ " };
            draw_text_line(
                dis.hDC,
                if selected { app.gdi.font_body_bold } else { app.gdi.font_body },
                COL_TEXT_PRIMARY,
                RECT {
                    left: dis.rcItem.left + sx(10),
                    top: dis.rcItem.top,
                    right: dis.rcItem.right - sx(80),
                    bottom: dis.rcItem.bottom,
                },
                &format!("{prefix}{name}"),
                0,
            );
            true
        }
        ID_TASKS_LIST => {
            let idx = dis.itemID as usize;
            let Some(t) = app.tasks.get(idx) else {
                return true;
            };
            let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
            draw_dark_list_row_bg(dis.hDC, dis.rcItem, idx, selected, app.dpi_scale);

            let status = match t.status.as_str() {
                "uploading" => "等待续传",
                "committing" => "服务器解析中",
                _ => &t.status,
            };
            draw_list_row_right_tag(
                dis.hDC,
                app.gdi.font_small,
                dis.rcItem,
                sx(10),
                status,
                COL_GOLD,
            );
            draw_text_line(
                dis.hDC,
                app.gdi.font_small,
                COL_TEXT_PRIMARY,
                RECT {
                    left: dis.rcItem.left + sx(10),
                    top: dis.rcItem.top,
                    right: dis.rcItem.right - sx(120),
                    bottom: dis.rcItem.bottom,
                },
                &t.id,
                0,
            );
            true
        }
        _ => false,
    }
}

// Logical client canvas. The OS draws the caption and frame at the monitor's
// actual DPI, even when the content has to shrink to fit a short work area.
const CLIENT_W: i32 = 964;
const CLIENT_H: i32 = 700;

fn workbench_style() -> WINDOW_STYLE {
    WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN
}

fn fit_workbench(
    area: RECT,
    desired: f32,
    (dx, dy): (i32, i32),
    anchor: Option<(i32, i32)>,
) -> (RECT, f32) {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    let scale = desired
        .min((aw - dx - 12).max(1) as f32 / CLIENT_W as f32)
        .min((ah - dy - 12).max(1) as f32 / CLIENT_H as f32);
    let (w, h) = (scale_px(CLIENT_W, scale) + dx, scale_px(CLIENT_H, scale) + dy);
    let (x, y) = anchor.unwrap_or((area.left + (aw - w) / 2, area.top + (ah - h) / 2));
    let left = x.clamp(area.left, (area.right - w).max(area.left));
    let top = y.clamp(area.top, (area.bottom - h).max(area.top));
    (RECT { left, top, right: left + w, bottom: top + h }, scale)
}

fn position_workbench(hwnd: HWND, suggested: Option<(RECT, u32)>, center: bool) -> Result<f32> {
    unsafe {
        let mut current = RECT::default();
        GetWindowRect(hwnd, &mut current)?;
        let (rc, dpi) = suggested.unwrap_or_else(|| (current, GetDpiForWindow(hwnd).max(96)));
        let area = work_area_near((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2);
        let mut frame = RECT::default();
        AdjustWindowRectExForDpi(&mut frame, workbench_style(), false, Default::default(), dpi)?;
        let (bounds, scale) = fit_workbench(
            area,
            dpi as f32 / 96.,
            (frame.right - frame.left, frame.bottom - frame.top),
            (!center).then_some((rc.left, rc.top)),
        );
        if bounds != current {
            SetWindowPos(
                hwnd, HWND::default(), bounds.left, bounds.top,
                bounds.right - bounds.left, bounds.bottom - bounds.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        Ok(scale)
    }
}

fn row_height(id: i32, scale: f32) -> Option<i32> {
    let height = match id {
        ID_SESSIONS_LIST | ID_FIGHTS_LIST => 30,
        ID_PACKAGES_LIST | ID_TASKS_LIST => 26,
        _ => return None,
    };
    Some(scale_px(height, scale).max(1))
}

#[derive(Clone, Copy)]
struct ChildLayout {
    hwnd: HWND,
    id: i32,
    logical: RECT,
    small: bool,
}

fn scaled_bounds(rect: RECT, scale: f32) -> RECT {
    RECT {
        left: scale_px(rect.left, scale),
        top: scale_px(rect.top, scale),
        right: scale_px(rect.right, scale),
        bottom: scale_px(rect.bottom, scale),
    }
}

impl ChildLayout {
    fn apply_font(self, body: usize, small: usize, scale: f32) {
        unsafe {
            SendMessageW(self.hwnd, WM_SETFONT, WPARAM(if self.small { small } else { body }), LPARAM(0));
            if let Some(h) = row_height(self.id, scale) {
                SendMessageW(self.hwnd, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(h as isize));
            }
        }
    }
}

fn refit_workbench(hwnd: HWND, suggested: Option<(RECT, u32)>) {
    let iconic = unsafe { IsIconic(hwnd).as_bool() };
    let old_scale = UP_APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        let app = guard.as_mut().filter(|a| a.hwnd_main == hwnd)?;
        app.refit_on_restore = iconic;
        (!iconic).then_some(app.dpi_scale)
    });
    let Some(old_scale) = old_scale else { return };
    let Ok(scale) = position_workbench(hwnd, suggested, false) else { return };
    if scale != old_scale || suggested.is_some() {
        rescale_controls(hwnd, scale);
    }
}

fn rescale_controls(hwnd: HWND, scale: f32) {
    let gdi = DarkGdiResources::new(scale);
    let body = gdi.font_body.0 as usize;
    let small = gdi.font_small.0 as usize;
    let site_logo = SiteLogo::load(scale);
    let Some((controls, old_gdi)) = UP_APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        let app = guard.as_mut().filter(|a| a.hwnd_main == hwnd)?;
        if let Ok(icon) = site_logo { app.site_logo = icon; }
        app.dpi_scale = scale;
        Some((app.controls.clone(), std::mem::replace(&mut app.gdi, gdi)))
    }) else { return };
    // Keep the native controls, focus and selections. No RefCell borrow may
    // span a synchronous Win32 callback, and all old fonts must remain live.
    for c in controls {
        let r = scaled_bounds(c.logical, scale);
        unsafe {
            let _ = SetWindowPos(
                c.hwnd, HWND::default(), r.left, r.top, r.right - r.left, r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            c.apply_font(body, small, scale);
            let _ = InvalidateRect(c.hwnd, None, true);
        }
    }
    drop(old_gdi);
    ui_repaint();
}

unsafe extern "system" fn uploader_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DPICHANGED if lparam.0 != 0 => {
            refit_workbench(hwnd, Some((*(lparam.0 as *const RECT), (wparam.0 & 0xffff) as u32)));
            return LRESULT(0);
        }
        WM_EXITSIZEMOVE | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => refit_workbench(hwnd, None),
        WM_SIZE if wparam.0 == SIZE_RESTORED as usize => {
            let pending = UP_APP.with(|cell| cell.try_borrow().ok().is_some_and(|g| {
                g.as_ref().is_some_and(|a| a.hwnd_main == hwnd && a.refit_on_restore)
            }));
            if pending { refit_workbench(hwnd, None); }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            UP_APP.with(|cell| {
                if let Ok(g) = cell.try_borrow() {
                    if let Some(app) = g.as_ref() {
                        paint_uploader_window(hwnd, hdc, app);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                UP_APP.with(|cell| {
                    if let Ok(g) = cell.try_borrow() {
                        if let Some(app) = g.as_ref() {
                            paint_uploader_window(hwnd, hdc, app);
                        }
                    }
                });
            }
            return LRESULT(0);
        }
        WM_MEASUREITEM => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let mis = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
            let scale = UP_APP.with(|cell| cell.try_borrow().ok()
                .and_then(|g| g.as_ref().map(|a| a.dpi_scale)))
                .unwrap_or_else(|| window_dpi_scale(hwnd));
            let Some(h) = row_height(mis.CtlID as i32, scale) else { return LRESULT(0) };
            mis.itemHeight = h as u32;
            return LRESULT(1);
        }
        WM_DRAWITEM => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let dis = &*(lparam.0 as *const DRAWITEMSTRUCT);
            if dis.hDC.0.is_null() {
                return LRESULT(0);
            }
            let handled = UP_APP.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|app| draw_uploader_item(dis, app)))
                    .unwrap_or(false)
            });
            if handled {
                return LRESULT(1);
            }
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as _);
            let ctrl_hwnd = HWND(lparam.0 as _);
            let res = UP_APP.with(|cell| {
                let g = cell.try_borrow().ok()?;
                let app = g.as_ref()?;
                if ctrl_hwnd == app.hwnd_status_log || ctrl_hwnd == app.hwnd_upload_status {
                    Some((COL_BG_INSET, COL_TEXT_SECONDARY, app.gdi.br_inset.0 as isize))
                } else {
                    Some((COL_BG_INPUT, COL_TEXT_PRIMARY, app.gdi.br_input.0 as isize))
                }
            });
            if let Some((bg, fg, br)) = res {
                SetTextColor(hdc, fg);
                SetBkColor(hdc, bg);
                return LRESULT(br);
            }
        }
        WM_CTLCOLORLISTBOX => {
            let hdc = HDC(wparam.0 as _);
            SetTextColor(hdc, COL_TEXT_PRIMARY);
            SetBkColor(hdc, COL_BG_INPUT);
            let br = UP_APP.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|app| app.gdi.br_input.0 as isize))
            });
            if let Some(b) = br {
                return LRESULT(b);
            }
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as _);
            let ctrl_hwnd = HWND(lparam.0 as _);
            let res = UP_APP.with(|cell| {
                let g = cell.try_borrow().ok()?;
                let app = g.as_ref()?;
                if ctrl_hwnd == app.hwnd_status_log || ctrl_hwnd == app.hwnd_upload_status {
                    Some((COL_BG_INSET, app.gdi.br_inset.0 as isize))
                } else {
                    Some((COL_BG_CARD, app.gdi.br_card.0 as isize))
                }
            });
            if let Some((bg, br)) = res {
                SetTextColor(hdc, COL_TEXT_SECONDARY);
                SetBkColor(hdc, bg);
                return LRESULT(br);
            }
        }
        WM_WORKER_READY | WM_TIMER if msg == WM_WORKER_READY || wparam.0 == TIMER_RETRY_DISPATCH => {
            let batch = UP_APP.with(|cell| {
                let guard = cell.try_borrow_mut().ok()?;
                let a = guard.as_ref().filter(|a| a.hwnd_main == hwnd)?;
                let msgs = std::mem::take(&mut *a.tx.messages.lock().unwrap());
                Some((msgs, a.hwnd_main, a.hwnd_status_log, a.hwnd_password,
                    a.hwnd_upload_status, a.close_pending))
            });
            let Some((msgs, h_main, h_log, h_pass, h_up_status, closing)) = batch else {
                // Retry only when a nested Windows callback currently owns UP_APP.
                if msg == WM_WORKER_READY && hwnd != HWND::default() {
                    SetTimer(hwnd, TIMER_RETRY_DISPATCH, 100, None);
                }
                return LRESULT(0);
            };
            if msg == WM_TIMER { let _ = KillTimer(hwnd, TIMER_RETRY_DISPATCH); }
            for m in msgs {
                match m {
                    WorkerMsg::SessionsLoaded {request, result} => {
                        let current = UP_APP.with(|cell| {
                            let mut guard = cell.try_borrow_mut().ok()?;
                            let app = guard.as_mut()?;
                            if !app.scanning || request != app.scan_request { return None; }
                            app.scanning = false;
                            let error = match result {
                                Ok(list) => {
                                    app.source_roots = list.roots;
                                    app.sessions = list.sessions;
                                    None
                                }
                                Err(e) => {
                                    app.source_roots.clear();
                                    Some(e)
                                }
                            };
                            Some((app.hwnd_status_log, error))
                        });
                        if let Some((log, error)) = current {
                            if let Some(e) = error { set_text(log, &e); }
                            ui_sync_sessions_listbox();
                            ui_sync_button_states();
                        }
                    }
                    WorkerMsg::FightsLoaded {request, key, result} => {
                        let failed = result.is_err();
                        let message = UP_APP.with(|cell| {
                            let mut g = cell.try_borrow_mut().ok()?;
                            let app = g.as_mut()?;
                            if !app.finish_inspection(request, &key) { return None; }
                            match result {
                                Ok((summaries, fingerprint)) => {
                                    let mut paths: HashSet<_> = summaries.iter().map(|v|v.path.clone()).collect();
                                    if let Some(old) = app.selected_fight_paths.get(&key) {
                                        paths.retain(|p| old.contains(p));
                                    }
                                    if let Some(hash) = fingerprint {
                                        if app.fingerprints.get(&key).is_some_and(|old| old != &hash) {
                                            paths.clear();
                                        }
                                        app.fingerprints.insert(key.clone(),hash);
                                    }
                                    let message = match app.focused()? {
                                        Input::Package(file) => format!("正在选择已有包的场次：{}。上传时只发送勾选的场次。", file.display()),
                                        Input::Session(s) if s.requires_schema_repair =>
                                            "字段字典版本不匹配，仅恢复已结算统计。原记录会保留。".into(),
                                        Input::Session(s) if s.statistics_only =>
                                            "仅恢复已有结算统计，开始时间为估算值，原记录会保留。".into(),
                                        _ => format!("已读取 {} 场战斗。可选择场次生成上传包。",summaries.len()),
                                    };
                                    app.selected_fight_paths.insert(key.clone(),paths);
                                    app.session_battles.insert(key.clone(),summaries);
                                    Some(message)
                                }
                                Err(err) => {
                                    if let Some(pkg) = app.focused_package.take() {
                                        app.checks.marks.remove(&pkg);
                                    } else {
                                        app.selected_fight_paths.insert(key.clone(), HashSet::new());
                                        app.session_battles.remove(&key);
                                    }
                                    app.current_session_idx = None;
                                    Some(format!("场次读取失败：{err}"))
                                }
                            }
                        });
                        if let Some(msg) = message {
                            set_text(h_log,&msg);
                            if failed {
                                ui_refresh_packages_list();
                            } else {
                                ui_redraw_fights_list(&key);
                            }
                            ui_sync_button_states();
                            ui_repaint();
                        } else {
                            start_fight_inspection();
                            ui_sync_button_states();
                        }
                    }
                    WorkerMsg::StatusLog(s) => set_text(h_log, &s),
                    WorkerMsg::PackageGenerated { path, source, owner } => {
                        UP_APP.with(|cell| {
                            if let Ok(mut g) = cell.try_borrow_mut() {
                                if let Some(a) = g.as_mut() {
                                    a.checks.generated(path.clone(), source, owner);
                                    if !a.packages.contains(&path) {
                                        a.packages.push(path);
                                    }
                                }
                            }
                        });
                        ui_refresh_packages_list();
                    }
                    WorkerMsg::GenerateFinished(res) => {
                        UP_APP.with(|cell| {
                            if let Ok(mut g) = cell.try_borrow_mut() {
                                if let Some(a) = g.as_mut() {
                                    a.busy_generate = false;
                                }
                            }
                        });
                        ui_sync_button_states();
                        set_text(h_log, &res);
                    }
                    WorkerMsg::LoginResult(res) => {
                        crate::home::changed();
                        UP_APP.with(|cell| {
                            if let Some(a) = cell.borrow_mut().as_mut() { a.busy_account = false; }
                        });
                        match res {
                            Ok(u) => {
                                let label = account_label(&u);
                                UP_APP.with(|cell| {
                                    if let Some(a) = cell.borrow_mut().as_mut() {
                                        a.account_text = label;
                                        a.checks.switch(Some(u.id_key()));
                                    }
                                });
                                set_text(h_pass, "");
                                set_text(h_up_status, "已登录。请核对勾选的文件后上传。");
                                ui_refresh_packages_list();
                                ui_load_tasks(None);
                            }
                            Err(e) if !closing => msg_error(h_main, "登录失败", &e),
                            Err(_) => {}
                        }
                        ui_repaint();
                        ui_sync_button_states();
                    }
                    WorkerMsg::LogoutDone => {
                        crate::home::changed();
                        UP_APP.with(|cell| {
                            if let Some(a) = cell.borrow_mut().as_mut() {
                                a.account_text = "燕云 LOGS 账号 · 未登录".into();
                                a.checks.switch(None);
                                a.busy_account = false;
                                a.tasks.clear();
                                a.last_report_url = None;
                            }
                        });
                        set_text(h_up_status, "已退出账号。原账号的勾选会在重新登录时恢复。");
                        ui_refresh_packages_list();
                        ui_refresh_tasks_list();
                        ui_repaint();
                        ui_sync_button_states();
                    }
                    WorkerMsg::TasksLoaded(res) => {
                        let error = UP_APP.with(|cell| {
                            let mut state = cell.try_borrow_mut().ok()?;
                            let app = state.as_mut()?;
                            app.busy_account = false;
                            match res {
                                Ok(list) => { app.tasks = list; None }
                                Err(error) => Some(error),
                            }
                        });
                        if let Some(error) = error {
                            set_text(h_up_status, &format!("处理账号任务失败。{error}"));
                        }
                        ui_refresh_tasks_list();
                        ui_sync_button_states();
                    }
                    WorkerMsg::UploadProgress(s) => {
                        if !closing { set_text(h_up_status, &s); }
                    }
                    WorkerMsg::UploadDone { summary, url, completed } => {
                        let succeeded = !completed.is_empty();
                        let clear_focus = UP_APP.with(|cell| {
                            let mut state = cell.borrow_mut();
                            let Some(a) = state.as_mut() else { return false };
                            a.busy_upload = false;
                            if succeeded { a.last_report_url = url; }
                            a.finish_packages(completed)
                        });
                        if clear_focus { ui_clear_focus(); }
                        set_text(h_up_status, &summary);
                        ui_refresh_packages_list();
                        if succeeded && !closing { ui_refresh_sessions(); }
                        ui_sync_button_states();
                    }
                    WorkerMsg::UpdateCheck(res) => {
                        let ready = res.as_ref().ok().filter(|st| st.status == "ready")
                            .and_then(|st| st.target_version.clone());
                        let notify = UP_APP.with(|cell| {
                            let mut guard = cell.try_borrow_mut().ok()?;
                            let app = guard.as_mut()?;
                            app.busy_update = false;
                            app.update_ready = ready.clone();
                            app.update_btn_text = if ready.is_some() { "重启更新" } else { "检查更新" }.into();
                            Some(update_allowed(app))
                        }).unwrap_or(false);
                        ui_sync_button_states();
                        if !notify { continue; }
                        match res {
                            Ok(_) if ready.is_some() => prompt_ready_update(),
                            Ok(_) => msg_info(h_main, "检查更新",
                                &format!("当前已是最新版本（v{APP_VERSION}）。")),
                            Err(e) => msg_warn(h_main, "检查更新未完成", &e),
                        }
                    }
                }
            }
            let close = UP_APP.with(|cell| cell.try_borrow().ok()
                .and_then(|g| g.as_ref().map(|a| a.hwnd_main == hwnd && a.close_pending && !a.busy()))
                .unwrap_or(false));
            if close { let _ = DestroyWindow(hwnd); }
            return LRESULT(0);
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            let allowed = UP_APP.with(|cell| cell.try_borrow().ok().is_some_and(|g| {
                g.as_ref().is_some_and(|a| a.hwnd_main == hwnd && !a.close_pending
                    && (a.host != Host::Preview || matches!(id, ID_FIGHTS_LIST | ID_PACKAGES_LIST
                        | ID_REMOVE_PACKAGE | ID_CLEAR_FIGHTS | ID_SELECT_ALL_FIGHTS | ID_SELECT_KILLS)))
            }));
            if !allowed { return LRESULT(0); }
            if (id == ID_USERNAME || id == ID_PASSWORD)
                && (code == EN_SETFOCUS || code == EN_KILLFOCUS)
            {
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            if id == ID_FIGHTS_LIST && code == 1 {
                ui_sync_current_fight_selection();
                ui_repaint();
                return LRESULT(0);
            }
            if id == ID_PACKAGES_LIST && code == 1 {
                let picked = ui_current_packages();
                UP_APP.with(|cell| {
                    if let Ok(mut g) = cell.try_borrow_mut() {
                        if let Some(a) = g.as_mut() {
                            a.checks.sync(picked);
                        }
                    }
                });
                ui_sync_button_states();
                return LRESULT(0);
            }
            if id == ID_SESSIONS_LIST && code == 1 {
                ui_sync_current_fight_selection();
                let hs = UP_APP.with(|cell| {
                    cell.try_borrow().ok().and_then(|g| g.as_ref().map(|a| a.hwnd_sessions))
                });
                if let Some(hs) = hs {
                    let cursor = SendMessageW(hs, LB_GETCARETINDEX, WPARAM(0), LPARAM(0)).0;
                    let selected = selected_sessions(hs);
                    let index = usize::try_from(cursor).ok().filter(|v| selected.contains(v))
                        .or_else(|| selected.first().copied());
                    if let Some(idx) = index {
                        ui_load_fights(Some(idx), None);
                    } else {
                        ui_clear_focus();
                    }
                }
                return LRESULT(0);
            }
            match id {
                ID_REFRESH_SESSIONS => ui_refresh_sessions(),
                ID_CHANGE_SOURCE => {
                    if let Some(dir) = pick_folder(hwnd, "选择采集记录会话根目录") {
                        UP_APP.with(|cell| {
                            if let Ok(mut g) = cell.try_borrow_mut() {
                                if let Some(a) = g.as_mut() {
                                    a.manual_root = Some(dir);
                                }
                            }
                        });
                        ui_refresh_sessions();
                    }
                }
                ID_PACKAGE_FIGHTS => {
                    ui_sync_current_fight_selection();
                    let mut selected = ui_current_packages();
                    if selected.len() != 1 {
                        msg_warn(hwnd, "已有包选场", "请在队列中只勾选一个原始 .yylogs 包，再点击选场。");
                    } else {
                        ui_load_fights(None, selected.pop());
                    }
                }
                ID_SELECT_ALL_FIGHTS | ID_CLEAR_FIGHTS | ID_SELECT_KILLS => {
                    let data = UP_APP.with(|cell| {
                        let g = cell.try_borrow().ok()?;
                        let a = g.as_ref()?;
                        if a.loading_fights { return None; }
                        let source = a.focused()?;
                        let rows = a.session_battles.get(&source.key())?;
                        let selected: Vec<bool> = rows.iter().map(|r|
                            id == ID_SELECT_ALL_FIGHTS || (id == ID_SELECT_KILLS && r.result == "kill")
                        ).collect();
                        Some((a.hwnd_fights, selected))
                    });
                    if let Some((hf, selected)) = data {
                        for (idx,on) in selected.into_iter().enumerate() {
                            SendMessageW(hf, LB_SETSEL, WPARAM(on as usize), LPARAM(idx as isize));
                        }
                        ui_sync_current_fight_selection();
                        ui_repaint();
                    }
                }
                ID_CHANGE_DEST => {
                    if let Some(dir) = pick_folder(hwnd, "选择上传包输出目录") {
                        UP_APP.with(|cell| {
                            if let Ok(mut g) = cell.try_borrow_mut() {
                                if let Some(a) = g.as_mut() {
                                    a.output_dir = dir;
                                }
                            }
                        });
                        ui_repaint();
                    }
                }
                ID_OPEN_DEST => {
                    let out = UP_APP.with(|cell| {
                        cell.try_borrow().ok().and_then(|g| g.as_ref().map(|a| a.output_dir.clone()))
                    });
                    if let Some(dir) = out {
                        let _ = fs::create_dir_all(&dir);
                        shell_open_path_or_url(&dir.to_string_lossy());
                    }
                }
                ID_CHK_LOCAL_PREPARSE
                | ID_CHK_UPLOAD_PREPARSE
                | ID_CHK_CLEAN_PKG
                | ID_CHK_CLEAN_SESS => {
                    let snapshot = UP_APP.with(|cell| {
                        let guard = cell.try_borrow().ok()?;
                        let a = guard.as_ref()?;
                        Some((a.settings.clone(), a.user_data_dir.clone()))
                    });
                    let Some((mut settings, dir)) = snapshot else { return LRESULT(0) };
                    let result = change_setting(&mut settings, &dir, id);
                    UP_APP.with(|cell| {
                        if let Some(a) = cell.borrow_mut().as_mut() { a.settings = settings; }
                    });
                    ui_sync_button_states();
                    if let Err(error) = result {
                        msg_warn(hwnd, "上传设置未保存", &error.to_string());
                    }
                }
                ID_GENERATE => ui_start_generate(),
                ID_LOGIN => {
                    let info = UP_APP.with(|cell| {
                        let g = cell.try_borrow().ok()?;
                        let a = g.as_ref()?;
                        if a.busy_account || a.busy_upload || a.client.current_user().is_some() { return None; }
                        Some((a.hwnd_username, a.hwnd_password, Arc::clone(&a.client), a.tx.clone()))
                    });
                    if let Some((hu, hp, c, tx)) = info {
                        let user = get_text(hu).trim().to_string();
                        let pass = get_text(hp);
                        if user.is_empty() || pass.is_empty() {
                            msg_warn(hwnd, "登录账号", "请输入用户名与密码。");
                        } else {
                            UP_APP.with(|cell| {
                                if let Some(a) = cell.borrow_mut().as_mut() { a.busy_account = true; }
                            });
                            ui_sync_button_states();
                            std::thread::spawn(move || {
                                let res = c.login(&user, &pass).map_err(|e| e.to_string());
                                let _ = tx.send(WorkerMsg::LoginResult(res));
                            });
                        }
                    }
                }
                ID_LOGOUT => {
                    let info = UP_APP.with(|cell| {
                        let g = cell.try_borrow().ok()?;
                        let a = g.as_ref()?;
                        if a.busy_account || a.busy_upload || a.client.current_user().is_none() { return None; }
                        Some((Arc::clone(&a.client), a.tx.clone()))
                    });
                    if let Some((c, tx)) = info {
                        UP_APP.with(|cell| {
                            if let Some(a) = cell.borrow_mut().as_mut() { a.busy_account = true; }
                        });
                        ui_sync_button_states();
                        std::thread::spawn(move || {
                            let _ = c.logout();
                            let _ = tx.send(WorkerMsg::LogoutDone);
                        });
                    }
                }
                ID_SELECT_PACKAGES => {
                    let picked = pick_yylogs_files(hwnd, "选择已有 .yylogs 上传包");
                    if !picked.is_empty() {
                        UP_APP.with(|cell| {
                            if let Ok(mut g) = cell.try_borrow_mut() {
                                if let Some(a) = g.as_mut() {
                                    for p in picked { a.add_package(p); }
                                }
                            }
                        });
                        ui_refresh_packages_list();
                    }
                }
                ID_REMOVE_PACKAGE => {
                    let snap = UP_APP.with(|cell| {
                        let g = cell.try_borrow().ok()?;
                        let a = g.as_ref()?;
                        Some((a.hwnd_packages, a.packages.clone()))
                    });
                    if let Some((hp, pkgs)) = snap {
                        let mut clear_focus = false;
                        let mut keep = Vec::new();
                        for (i, p) in pkgs.into_iter().enumerate() {
                            let sel = SendMessageW(hp, LB_GETSEL, WPARAM(i), LPARAM(0)).0;
                            if sel <= 0 {
                                keep.push(p);
                            }
                        }
                        UP_APP.with(|cell| {
                            if let Ok(mut g) = cell.try_borrow_mut() {
                                if let Some(a) = g.as_mut() {
                                    for removed in a.packages.iter().filter(|p| !keep.contains(p)) {
                                        a.checks.marks.remove(removed);
                                        let key = package_key(removed);
                                        a.selected_fight_paths.remove(&key);
                                        a.fingerprints.remove(&key);
                                        a.session_battles.remove(&key);
                                    }
                                    if a.focused_package.as_ref().is_some_and(|p| !keep.contains(p)) {
                                        clear_focus = true;
                                    }
                                    a.packages = keep;
                                }
                            }
                        });
                        if clear_focus { ui_clear_focus(); }
                        ui_refresh_packages_list();
                    }
                }
                ID_UPLOAD => ui_start_upload(),
                ID_STOP_UPLOAD => {
                    let info = UP_APP.with(|cell| {
                        let g = cell.try_borrow().ok()?;
                        let a = g.as_ref()?;
                        a.batch_stop.store(true, Ordering::SeqCst);
                        Some((Arc::clone(&a.client), a.hwnd_upload_status))
                    });
                    if let Some((c, hs)) = info {
                        c.stop();
                        set_text(hs, "正在停止上传。已提交的报告将等待服务器确认。");
                    }
                }
                ID_REFRESH_TASKS => ui_load_tasks(None),
                ID_CANCEL_TASK => {
                    let selected = UP_APP.with(|cell| {
                        let g = cell.try_borrow().ok()?;
                        let a = g.as_ref()?;
                        let index = SendMessageW(a.hwnd_tasks, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        a.tasks.get(usize::try_from(index).ok()?).map(|t| t.id.clone())
                    });
                    if let Some(id) = selected {
                        ui_load_tasks(Some(id));
                    } else {
                        msg_warn(hwnd, "取消任务", "请先从账号任务列表中选择一个上传任务。");
                    }
                }
                ID_OPEN_REPORT => {
                    let url = UP_APP.with(|cell| {
                        cell.try_borrow()
                            .ok()
                            .and_then(|g| g.as_ref().and_then(|a| a.last_report_url.clone()))
                    });
                    if let Some(u) = url {
                        shell_open_path_or_url(&u);
                    }
                }
                ID_CHECK_UPDATE => {
                    let info = UP_APP.with(|cell| {
                        let mut guard = cell.try_borrow_mut().ok()?;
                        let a = guard.as_mut()?;
                        if !update_allowed(a) { return None; }
                        if a.update_ready.is_some() { return Some(None); }
                        a.busy_update = true;
                        a.update_btn_text = "正在检查".into();
                        let product = a.resources_root.parent().unwrap_or(&a.resources_root);
                        Some(Some((
                            InstallContext::resolve(product.to_owned(), a.data_root.clone()),
                            a.bundle.update_channel.clone(),
                            a.tx.clone(),
                        )))
                    });
                    match info {
                        Some(Some((ctx, chan, tx))) => {
                            ui_sync_button_states();
                            let errors = tx.clone();
                            if let Err(e) = std::thread::Builder::new().name("update-check".into()).spawn(move || {
                                let status = check_and_stage_update(&ctx, APP_VERSION, &chan)
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(WorkerMsg::UpdateCheck(status));
                            }) {
                                let _ = errors.send(WorkerMsg::UpdateCheck(Err(e.to_string())));
                            }
                        }
                        Some(None) => prompt_ready_update(),
                        None => {}
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            let working = UP_APP.with(|cell| {
                let mut g = cell.try_borrow_mut().ok()?;
                let app = g.as_mut()?;
                app.close_pending = true;
                if app.busy_upload {
                    app.batch_stop.store(true, Ordering::SeqCst);
                    app.client.stop();
                }
                Some((app.busy(), app.busy_upload, app.hwnd_upload_status))
            });
            let Some((busy, uploading, status)) = working else { return LRESULT(0) };
            if busy {
                let text = if uploading {
                    "已请求停止上传。等待服务器确认和本地写入完成后自动关闭。"
                } else {
                    "正在等待当前任务结束，完成后自动关闭。"
                };
                set_text(status, text);
                return LRESULT(0);
            }
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            let standalone = UP_APP.with(|cell| cell.try_borrow().ok().is_some_and(|g| {
                g.as_ref().is_some_and(|a| a.hwnd_main == hwnd && a.host == Host::Standalone)
            }));
            if standalone { PostQuitMessage(0); } else { crate::home::changed(); }
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            UP_APP.with(|cell| {
                if let Ok(mut g) = cell.try_borrow_mut() {
                    if g.as_ref().is_some_and(|a| a.hwnd_main == hwnd) {
                        g.take();
                    }
                }
            });
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn create_uploader_hwnd(
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    user_data_dir: PathBuf,
    source_root: PathBuf,
    output_dir: PathBuf,
    settings: UploaderSettings,
    client: Arc<UploadClient>,
    host: Host,
    instance: Option<UploaderMutex>,
) -> Result<HWND> {
    let hinst = unsafe { GetModuleHandleW(None)? };
    let cls = to_wide(UPLOADER_CLASS);
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(uploader_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let title = to_wide(&format!("燕云 LOGS 上传工作台 v{APP_VERSION}"));
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(cls.as_ptr()),
            PCWSTR(title.as_ptr()),
            workbench_style(),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CLIENT_W,
            CLIENT_H,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .map_err(|e| anyhow!("CreateWindowExW uploader failed: {e}"))?;

        apply_dark_window_chrome(hwnd, COL_BG_HEADER);
        let dpi_scale = match position_workbench(hwnd, None, true) {
            Ok(scale) => scale,
            Err(error) => {
                let _ = DestroyWindow(hwnd);
                return Err(error);
            }
        };

        let site_logo = match SiteLogo::load(dpi_scale) {
            Ok(icon) => icon,
            Err(error) => {
                let _ = DestroyWindow(hwnd);
                return Err(error);
            }
        };
        SiteLogo::set_uploader_icon(hwnd);
        let gdi = DarkGdiResources::new(dpi_scale);
        let font_body_ptr = gdi.font_body.0 as usize;
        let font_small_ptr = gdi.font_small.0 as usize;

        let mut controls = Vec::new();
        let mut ctrl = |cls_s: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32, small: bool| -> HWND {
            let cw = to_wide(cls_s);
            let tw = to_wide(text);
            let logical = RECT { left: x, top: y, right: x + w, bottom: y + h };
            let r = scaled_bounds(logical, dpi_scale);
            let c = CreateWindowExW(
                Default::default(),
                PCWSTR(cw.as_ptr()),
                PCWSTR(tw.as_ptr()),
                WINDOW_STYLE(style),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                hwnd,
                HMENU(id as _),
                hinst,
                None,
            )
            .unwrap_or_default();
            if c != HWND::default() {
                controls.push(ChildLayout { hwnd: c, id, logical, small });
            }
            c
        };

        let base = WS_CHILD.0 | WS_VISIBLE.0;
        let btn = base | BS_OWNERDRAW as u32 | WS_TABSTOP.0;

        // Top header update button (fits cleanly inside 964px client width even on 1024x768 displays)
        let hwnd_update_btn = ctrl("BUTTON", "检查更新", btn, 856, 14, 92, 28, ID_CHECK_UPDATE, true);
        if host == Host::Integrated {
            let _ = ShowWindow(hwnd_update_btn, SW_HIDE);
        }

        // Card 01: Sessions & Fights (x=16..556, inner x=30..542)
        ctrl("BUTTON", "刷新列表", btn, 382, 74, 74, 26, ID_REFRESH_SESSIONS, true);
        ctrl("BUTTON", "更换目录", btn, 462, 74, 80, 26, ID_CHANGE_SOURCE, true);
        let hwnd_sessions = ctrl(
            "LISTBOX",
            "",
            base
                | WS_VSCROLL.0
                | LBS_NOTIFY as u32
                | LBS_EXTENDEDSEL as u32
                | LBS_NOINTEGRALHEIGHT as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            32,
            142,
            508,
            125,
            ID_SESSIONS_LIST,
            false,
        );
        apply_dark_control_theme(hwnd_sessions, "DarkMode_Explorer");

        ctrl("BUTTON", "仅击杀", btn, 310, 275, 65, 24, ID_SELECT_KILLS, true);
        ctrl("BUTTON", "全选场次", btn, 382, 275, 74, 24, ID_SELECT_ALL_FIGHTS, true);
        ctrl("BUTTON", "清空勾选", btn, 462, 275, 80, 24, ID_CLEAR_FIGHTS, true);
        let hwnd_fights = ctrl(
            "LISTBOX",
            "",
            base
                | WS_VSCROLL.0
                | LBS_MULTIPLESEL as u32
                | LBS_NOTIFY as u32
                | LBS_NOINTEGRALHEIGHT as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            32,
            306,
            508,
            115,
            ID_FIGHTS_LIST,
            false,
        );
        apply_dark_control_theme(hwnd_fights, "DarkMode_Explorer");

        // Card 02: Generate
        ctrl("BUTTON", "更换目录", btn, 360, 456, 80, 26, ID_CHANGE_DEST, true);
        ctrl("BUTTON", "打开文件夹 ↗", btn, 446, 456, 96, 26, ID_OPEN_DEST, true);
        let hwnd_chk_local_pre = ctrl("BUTTON", "", btn, 30, 522, 512, 22, ID_CHK_LOCAL_PREPARSE, true);
        let hwnd_gen_btn = ctrl("BUTTON", "生成所选压缩包 →", btn, 30, 549, 184, 30, ID_GENERATE, false);
        let hwnd_status_log = ctrl(
            "EDIT",
            "按住 Ctrl 或 Shift 可选多个会话，每个会话生成一个包。未展开的所选会话包含全部场次。",
            base | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_READONLY as u32,
            34,
            590,
            504,
            78,
            0,
            true,
        );
        apply_dark_control_theme(hwnd_status_log, "DarkMode_Explorer");

        // Card 03: Right column Sync & Upload (x=570..948, inner x=584..934)
        let rx = 570;
        let hwnd_logout_btn = ctrl("BUTTON", "退出", btn, rx + 296, 116, 58, 24, ID_LOGOUT, true);
        let hwnd_username = ctrl(
            "EDIT",
            "",
            base | ES_AUTOHSCROLL as u32 | WS_TABSTOP.0,
            rx + 32,
            157,
            145,
            18,
            ID_USERNAME,
            false,
        );
        apply_dark_control_theme(hwnd_username, "DarkMode_Explorer");
        set_edit_placeholder(hwnd_username, "网站用户名");

        let hwnd_password = ctrl(
            "EDIT",
            "",
            base | ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32 | WS_TABSTOP.0,
            rx + 201,
            157,
            145,
            18,
            ID_PASSWORD,
            false,
        );
        apply_dark_control_theme(hwnd_password, "DarkMode_Explorer");
        set_edit_placeholder(hwnd_password, "登录密码");

        let hwnd_login_btn = ctrl("BUTTON", "登录账号", btn, rx + 24, 185, 330, 26, ID_LOGIN, false);

        ctrl("BUTTON", "选场", btn, rx + 140, 224, 56, 24, ID_PACKAGE_FIGHTS, true);
        ctrl("BUTTON", "选择已有包 +", btn, rx + 202, 224, 96, 24, ID_SELECT_PACKAGES, true);
        ctrl("BUTTON", "移除", btn, rx + 304, 224, 60, 24, ID_REMOVE_PACKAGE, true);
        let hwnd_packages = ctrl(
            "LISTBOX",
            "",
            base
                | WS_VSCROLL.0
                | LBS_MULTIPLESEL as u32
                | LBS_NOTIFY as u32
                | LBS_NOINTEGRALHEIGHT as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            rx + 16,
            255,
            346,
            88,
            ID_PACKAGES_LIST,
            false,
        );
        apply_dark_control_theme(hwnd_packages, "DarkMode_Explorer");

        let hwnd_chk_up_pre = ctrl("BUTTON", "", btn, rx + 22, 360, 334, 22, ID_CHK_UPLOAD_PREPARSE, true);
        let hwnd_chk_clean_pkg = ctrl("BUTTON", "", btn, rx + 22, 384, 334, 22, ID_CHK_CLEAN_PKG, true);
        let hwnd_chk_clean_sess = ctrl("BUTTON", "", btn, rx + 36, 408, 320, 22, ID_CHK_CLEAN_SESS, true);

        let hwnd_upload_btn = ctrl("BUTTON", "上传所选包 ↑", btn, rx + 14, 442, 116, 32, ID_UPLOAD, false);
        let hwnd_stop_btn = ctrl("BUTTON", "停止上传", btn, rx + 136, 442, 90, 32, ID_STOP_UPLOAD, false);
        let hwnd_open_report_btn = ctrl("BUTTON", "打开报告网页 ↗", btn, rx + 232, 442, 132, 32, ID_OPEN_REPORT, false);

        let hwnd_upload_status = ctrl(
            "EDIT",
            "登录后手动上传。断线后可重新选择同一个包断点续传。",
            base | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_READONLY as u32,
            rx + 18,
            487,
            342,
            72,
            0,
            true,
        );
        apply_dark_control_theme(hwnd_upload_status, "DarkMode_Explorer");

        ctrl("BUTTON", "刷新", btn, rx + 230, 569, 54, 24, ID_REFRESH_TASKS, true);
        ctrl("BUTTON", "取消任务", btn, rx + 290, 569, 74, 24, ID_CANCEL_TASK, true);
        let hwnd_tasks = ctrl(
            "LISTBOX",
            "",
            base
                | WS_VSCROLL.0
                | LBS_NOTIFY as u32
                | LBS_NOINTEGRALHEIGHT as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            rx + 16,
            600,
            346,
            69,
            ID_TASKS_LIST,
            true,
        );
        apply_dark_control_theme(hwnd_tasks, "DarkMode_Explorer");
        for child in &controls {
            child.apply_font(font_body_ptr, font_small_ptr, dpi_scale);
        }

        let account = client.current_user();
        let account_text = account.as_ref().map(account_label)
            .unwrap_or_else(|| "燕云 LOGS 账号 · 未登录".into());
        let st = UploaderState {
            site_logo,
            host,
            _instance: instance,
            bundle,
            resources_root,
            data_root,
            user_data_dir,
            source_roots: vec![source_root],
            manual_root: None,
            output_dir,
            settings,
            sessions: Vec::new(),
            focused_package: None,
            fingerprints: HashMap::new(),
            checks: PackageChecks { owner: account.as_ref().map(UploadUser::id_key), ..Default::default() },
            scan_request: 0,
            scanning: false,
            load_request: 0,
            loading_fights: false,
            inspecting: None,
            close_pending: false,
            batch_stop: Arc::new(AtomicBool::new(false)),
            current_session_idx: None,
            session_battles: HashMap::new(),
            selected_fight_paths: HashMap::new(),
            packages: Vec::new(),
            tasks: Vec::new(),
            client,
            tx: Arc::new(WorkerMailbox { window: hwnd.0 as usize, messages: Mutex::new(Vec::new()) }),
            busy_update: false,
            update_ready: None,
            busy_account: false,
            busy_generate: false,
            busy_upload: false,
            dpi_scale,
            controls,
            refit_on_restore: false,
            gdi,
            account_text,
            update_btn_text: "检查更新".into(),
            hwnd_main: hwnd,
            hwnd_sessions,
            hwnd_fights,
            hwnd_chk_local_pre,
            hwnd_gen_btn,
            hwnd_status_log,
            hwnd_username,
            hwnd_password,
            hwnd_login_btn,
            hwnd_logout_btn,
            hwnd_packages,
            hwnd_chk_up_pre,
            hwnd_chk_clean_pkg,
            hwnd_chk_clean_sess,
            hwnd_upload_btn,
            hwnd_stop_btn,
            hwnd_upload_status,
            hwnd_tasks,
            hwnd_update_btn,
            hwnd_open_report_btn,
            last_report_url: None,
        };
        UP_APP.with(|cell| {
            *cell.borrow_mut() = Some(st);
        });
        Ok(hwnd)
    }
}

fn account_label(user: &UploadUser) -> String {
    let name = user.display_name.clone().or_else(|| user.username.clone())
        .unwrap_or_else(|| user.id_key());
    format!("已登录：{name}")
}

pub fn home_client(bundle: &AppConfigBundle, data_root: &Path) -> Result<Arc<UploadClient>> {
    let folder = data_root.join("uploader");
    fs::create_dir_all(&folder)?;
    let cfg = &bundle.upload_client;
    Ok(Arc::new(UploadClient::new(
        UploadClientConfig {
            schema_version: cfg.schema_version,
            origin: cfg.origin.clone(),
            concurrency: cfg.concurrency,
            attempts: cfg.attempts,
            request_timeout_ms: cfg.request_timeout_ms as i32,
            poll_ms: cfg.poll_ms,
        },
        UploadFormatLimits::from(&bundle.upload_format),
        folder.join("upload-state.json"),
    )))
}

fn activate_workbench(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn open_workbench(
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    client: Arc<UploadClient>,
    host: Host,
    instance: UploaderMutex,
) -> Result<()> {
    let user_data_dir = data_root.join("uploader");
    let source_root = resolve_capture_root(&data_root);
    let output_dir = resources_root.parent().unwrap_or(&resources_root).to_owned();
    let settings = UploaderSettings::load(&user_data_dir);
    let hwnd = create_uploader_hwnd(
        bundle, resources_root, data_root, user_data_dir, source_root, output_dir,
        settings, client, host, Some(instance),
    )?;
    ui_refresh_sessions();
    ui_sync_button_states();
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
    }
    Ok(())
}

pub fn pretranslate(msg: &MSG) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{IsWindowEnabled, VK_RETURN, VK_TAB};
    use windows::Win32::UI::WindowsAndMessaging::{IsChild, IsDialogMessageW, WM_KEYDOWN};
    if msg.message != WM_KEYDOWN { return false; }
    let tab = msg.wParam.0 == VK_TAB.0 as usize;
    if !tab && msg.wParam.0 != VK_RETURN.0 as usize { return false; }
    let snap = UP_APP.with(|store| {
        let g = store.try_borrow().ok()?;
        let a = g.as_ref()?;
        Some((a.hwnd_main, a.hwnd_password, a.hwnd_login_btn, a.close_pending))
    });
    let Some((hwnd, password, login, false)) = snap else { return false };
    unsafe {
        if !IsChild(hwnd, msg.hwnd).as_bool() && msg.hwnd != hwnd { return false; }
        if tab { return IsDialogMessageW(hwnd, msg).as_bool(); }
        if msg.hwnd == password && IsWindowEnabled(login).as_bool() {
            SendMessageW(hwnd, WM_COMMAND, WPARAM(ID_LOGIN as usize), LPARAM(login.0 as isize));
            return true;
        }
    }
    false
}

pub fn integrated_open() -> bool {
    UP_APP.with(|cell| cell.try_borrow().map(|g| {
        g.as_ref().is_some_and(|a| a.host == Host::Integrated)
    }).unwrap_or(true))
}

pub fn integrated_busy() -> bool {
    UP_APP.with(|cell| cell.try_borrow().map(|g| {
        g.as_ref().is_some_and(|a| a.host == Host::Integrated && a.busy())
    }).unwrap_or(true))
}

/// Called on the collector UI thread before exit. An exit check must never
/// interrupt a write, login or upload. The workbench's own Close button stops uploads.
pub fn close_integrated() -> bool {
    let target = UP_APP.with(|cell| {
        let g = cell.try_borrow_mut().ok()?;
        let app = g.as_ref().filter(|a| a.host == Host::Integrated);
        if app.is_some_and(UploaderState::busy) { return None; }
        Some(app.map(|a| a.hwnd_main))
    });
    match target {
        None => false,
        Some(None) => true,
        Some(Some(hwnd)) => unsafe { DestroyWindow(hwnd).is_ok() },
    }
}

fn existing_workbench() -> Result<Option<HWND>> {
    let existing = UP_APP.with(|cell| -> Result<_> {
        let mut g = cell.try_borrow_mut().map_err(|_| anyhow!("工作台正在处理当前操作"))?;
        let Some(app) = g.as_mut() else { return Ok(None) };
        anyhow::ensure!(app.host == Host::Integrated, "上传工作台已打开");
        let closing = std::mem::take(&mut app.close_pending);
        Ok(Some((app.hwnd_main, app.hwnd_upload_status, closing, app.busy_upload)))
    })?;
    let Some((hwnd, status, closing, stopping)) = existing else { return Ok(None) };
    if closing {
        set_text(status, if stopping { "正在停止上传，结束后可手动续传。" } else { "正在完成当前任务。" });
        ui_sync_button_states();
    }
    Ok(Some(hwnd))
}

pub fn show_integrated(
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    client: Arc<UploadClient>,
) -> Result<()> {
    if let Some(hwnd) = existing_workbench()? {
        activate_workbench(hwnd);
        return Ok(());
    }
    let Some(instance) = UploaderMutex::acquire()? else {
        return Err(anyhow!("独立上传器已打开。要在首页读取报告，请先关闭独立上传器，再从首页打开工作台并登录。"));
    };
    open_workbench(bundle, resources_root, data_root, client, Host::Integrated, instance)
}

pub fn run_uploader_app(resources_root: PathBuf, data_root: PathBuf) -> Result<()> {
    let Some(instance) = UploaderMutex::acquire()? else { return Ok(()) };
    let bundle = Arc::new(AppConfigBundle::load(&resources_root)?);
    let client = home_client(&bundle, &data_root)?;
    let product = resources_root.parent().unwrap_or(&resources_root).to_owned();
    let install_ctx = InstallContext::resolve(product, data_root.clone());
    open_workbench(bundle, resources_root, data_root, client, Host::Standalone, instance)?;
    register_process_pid(&install_ctx.updates_root, "uploader");
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            if pretranslate(&msg) { continue; }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    UP_APP.with(|cell| { cell.borrow_mut().take(); });
    unregister_process_pid(&install_ctx.updates_root, "uploader");
    Ok(())
}

fn dispatch_preview_worker(hwnd: HWND) -> Result<()> {
    let mut msg = MSG::default();
    unsafe {
        anyhow::ensure!(PeekMessageW(
            &mut msg, hwnd, WM_WORKER_READY, WM_WORKER_READY, PM_REMOVE,
        ).as_bool() && msg.message == WM_WORKER_READY, "missing worker notification");
        DispatchMessageW(&msg);
    }
    Ok(())
}

// Exercise the real Win32 lists after rendering the synthetic CI preview.
// No global input, file pickers, account requests, generation or uploads.
fn verify_preview_selection(hwnd: HWND) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_STYLE, LB_GETITEMHEIGHT};
    let (sessions, fights, packages, original, tx, scale, controls) = UP_APP.with(|cell| {
        let g = cell.borrow();
        let app = g.as_ref().unwrap();
        (app.hwnd_sessions, app.hwnd_fights, app.hwnd_packages, app.packages[0].clone(),
         app.tx.clone(), app.dpi_scale, app.controls.clone())
    });
    let plan = || UP_APP.with(|cell| generation_inputs(cell.borrow().as_ref().unwrap()));
    let command = |id: i32| unsafe {
        SendMessageW(hwnd, WM_COMMAND, WPARAM(id as usize), LPARAM(0));
    };
    unsafe {
        for list in [sessions, fights, packages] {
            anyhow::ensure!(GetWindowLongW(list, GWL_STYLE) & LBS_NOTIFY != 0, "missing list notifications");
        }
        SendMessageW(sessions, LB_SETSEL, WPARAM(1), LPARAM(1));
        let _ = ShowWindow(hwnd, SW_HIDE);
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client)?;
        for s in [scale * 0.8, scale] {
            rescale_controls(hwnd, s);
            for c in &controls {
                let r = scaled_bounds(c.logical, s);
                let mut actual = RECT::default();
                GetWindowRect(c.hwnd, &mut actual)?;
                anyhow::ensure!(actual.right - actual.left == r.right - r.left
                    && actual.bottom - actual.top == r.bottom - r.top,
                    "control {} did not resize", c.id);
                anyhow::ensure!(r.right <= client.right && r.bottom <= client.bottom,
                    "control {} exceeds the client area", c.id);
                if let Some(h) = row_height(c.id, s) {
                    let actual = SendMessageW(c.hwnd, LB_GETITEMHEIGHT, WPARAM(0), LPARAM(0));
                    anyhow::ensure!(actual.0 == h as isize, "bad row height for {}", c.id);
                }
            }
        }
    }
    // A stale directory scan cannot erase a newer selection.
    UP_APP.with(|cell| {
        let mut guard = cell.borrow_mut();
        let app = guard.as_mut().unwrap();
        // The second session has the same label in a different folder.
        // The first session's partial selection must remain independent.
        app.sessions[1].id = app.sessions[0].id.clone();
        app.sessions[1].session_dir = PathBuf::from("D:/archive").join(&app.sessions[1].id);
        app.scanning = true;
        app.scan_request = 2;
    });
    tx.send(WorkerMsg::SessionsLoaded {request: 1, result: Err("stale".into())})
        .map_err(|_| anyhow!("preview worker channel closed"))?;
    // Delayed update responses must not interrupt or discard a running job.
    UP_APP.with(|cell| {
        let mut g = cell.borrow_mut();
        let app = g.as_mut().unwrap();
        app.busy_update = true;
        app.busy_upload = true;
        assert!(!update_allowed(app));
    });
    command(ID_CHECK_UPDATE);
    tx.send(WorkerMsg::UpdateCheck(Err("offline check".into())))
        .map_err(|_| anyhow!("preview worker channel closed"))?;
    dispatch_preview_worker(hwnd)?;
    let blocked = UP_APP.with(|cell| {
        let mut g = cell.borrow_mut();
        let app = g.as_mut().unwrap();
        let ok = app.busy_upload && !app.busy_update && !update_allowed(app);
        app.busy_upload = false;
        ok
    });
    anyhow::ensure!(blocked, "update completion interrupted an upload");
    ui_sync_button_states();
    let inputs = plan()?;
    anyhow::ensure!(inputs.len() == 2 && inputs[0].1.as_ref().is_some_and(|c| !c.full)
        && inputs[1].1.is_none(), "session range must retain individual choices");
    command(ID_CLEAR_FIGHTS);
    anyhow::ensure!(plan().is_err(), "cleared session was silently selected");
    command(ID_SELECT_ALL_FIGHTS);
    anyhow::ensure!(plan()?[0].1.as_ref().is_some_and(|c| c.full), "select all");
    command(ID_SELECT_KILLS);
    anyhow::ensure!(plan()?[0].1.as_ref().is_some_and(|c| c.paths == ["battles/001.json"]), "kills only");
    unsafe {
        SendMessageW(packages, LB_SETSEL, WPARAM(0), LPARAM(-1));
        SendMessageW(hwnd, WM_COMMAND, WPARAM(ID_PACKAGES_LIST as usize | (1 << 16)), LPARAM(0));
    }
    ui_refresh_packages_list();
    anyhow::ensure!(ui_current_packages().is_empty(), "refresh reselected unchecked package");
    let derived = original.with_file_name("selected.yylogs");
    tx.send(WorkerMsg::PackageGenerated {path: derived.clone(), source: Some(original), owner: None})
        .map_err(|_| anyhow!("preview worker channel closed"))?;
    dispatch_preview_worker(hwnd)?;
    anyhow::ensure!(ui_current_packages() == [derived.clone()], "only the derived package should be selected");
    // Only the preview UI is switched. Its task loader never contacts the website.
    let signed_in = |id: &str| WorkerMsg::LoginResult(Ok(UploadUser {
        id: serde_json::json!(id), username: None, role: Some("user".into()), display_name: None,
    }));
    tx.send(signed_in("a"))?;
    dispatch_preview_worker(hwnd)?;
    anyhow::ensure!(ui_current_packages() == [derived.clone()], "offline selection was lost");
    let late = derived.with_file_name("delayed.yylogs");
    tx.send(WorkerMsg::LogoutDone)?;
    tx.send(signed_in("b"))?;
    tx.send(WorkerMsg::PackageGenerated {
        path: late.clone(), source: Some(derived), owner: Some("a".into()),
    })?;
    dispatch_preview_worker(hwnd)?;
    anyhow::ensure!(ui_current_packages().is_empty(), "previous account's package was checked");
    tx.send(WorkerMsg::LogoutDone)?;
    tx.send(signed_in("a"))?;
    dispatch_preview_worker(hwnd)?;
    anyhow::ensure!(ui_current_packages() == [late], "returning account lost its pending subset");
    command(ID_REMOVE_PACKAGE);
    tx.send(WorkerMsg::SessionsLoaded {request: 2, result: Ok(SessionListing {roots: Vec::new(), sessions: Vec::new()})})
        .map_err(|_| anyhow!("preview worker channel closed"))?;
    dispatch_preview_worker(hwnd)?;
    anyhow::ensure!(UP_APP.with(|cell| cell.borrow().as_ref()
        .is_some_and(|a| !a.scanning && a.sessions.is_empty())), "missing latest directory response");
    anyhow::ensure!(ui_current_packages().is_empty(), "removal expanded the upload queue");
    Ok(())
}

/// Renders a real painted snapshot of the dark Uploader workbench to a PNG for visual CI inspection.
pub fn render_uploader_preview_png(resources_root: &Path, out_path: &Path) -> Result<()> {
    let bundle = Arc::new(AppConfigBundle::load(resources_root)?);
    let tmp = std::env::temp_dir().join(format!("yysls-up-preview-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()));
    fs::create_dir(&tmp)?;
    let mut settings = UploaderSettings::default();
    settings.local_preparse = true;
    settings.upload_preparse = true;
    settings.auto_clean_packages = true;
    let client = Arc::new(UploadClient::new(
        UploadClientConfig {
            schema_version: 1,
            origin: "https://offline.invalid".into(),
            concurrency: 2,
            attempts: 2,
            request_timeout_ms: 5000,
            poll_ms: 1000,
        },
        UploadFormatLimits::from(&bundle.upload_format),
        tmp.join("state.json"),
    ));
    let hwnd = create_uploader_hwnd(
        bundle,
        resources_root.to_path_buf(),
        tmp.clone(),
        tmp.clone(),
        PathBuf::from(r"D:\yylogs123"),
        PathBuf::from(r"D:\yylogs123\exports"),
        settings,
        client,
        Host::Preview,
        None,
    )?;

    let sid = "2026-12-28T19-30-00-000Z-8120".to_string();
    let (hs, sid) = UP_APP.with(|cell| {
        let mut g = cell.borrow_mut();
        let st = g.as_mut().unwrap();
        st.sessions = vec![
            ScannedSession {
                id: sid.clone(),
                date: "2026-12-28".into(),
                time: "19:30:00".into(),
                session_dir: PathBuf::from(r"D:\yylogs123\2026-12-28T19-30-00-000Z-8120"),
                capture: PathBuf::from(r"D:\yylogs123\2026-12-28T19-30-00-000Z-8120\capture"),
                original_capture: PathBuf::from(r"D:\yylogs123\2026-12-28T19-30-00-000Z-8120\capture"),
                statistics_only: false,
                needs_recovery: false,
                raw_bytes: 18_400_000,
                battle_count: Some(3),
                interrupted: true,
                requires_schema_repair: false,
            },
            ScannedSession {
                id: "2026-12-28T15-10-12-400Z-5510".into(),
                date: "2026-12-28".into(),
                time: "15:10:12".into(),
                session_dir: PathBuf::from(r"D:\yylogs123\2026-12-28T15-10-12-400Z-5510"),
                capture: PathBuf::from(r"D:\yylogs123\2026-12-28T15-10-12-400Z-5510\capture"),
                original_capture: PathBuf::from(r"D:\yylogs123\2026-12-28T15-10-12-400Z-5510\capture"),
                statistics_only: false,
                needs_recovery: false,
                raw_bytes: 42_600_000,
                battle_count: Some(5),
                interrupted: false,
                requires_schema_repair: false,
            },
        ];
        let sid = package_jobs::session_key(&st.sessions[0]);
        st.current_session_idx = Some(0);
        st.session_battles.insert(
            sid.clone(),
            vec![
                BattleSummary {
                    index: 1,
                    id: "b1".into(),
                    path: "battles/001.json".into(),
                    name: "愁铃客（挑战模式）".into(),
                    difficulty_mode: "challenge".into(),
                    result: "kill".into(),
                    start_observed_at: Some("2026-12-28T19:31:00Z".into()),
                    duration_sec: 194.0,
                    player_count: 10,
                    total_damage: 34_820_500.0,
                    status: "completed".into(),
                },
                BattleSummary {
                    index: 2,
                    id: "b2".into(),
                    path: "battles/002.json".into(),
                    name: "虚妄身（竞速挑战）".into(),
                    difficulty_mode: "challenge".into(),
                    result: "wipe".into(),
                    start_observed_at: Some("2026-12-28T19:36:00Z".into()),
                    duration_sec: 88.0,
                    player_count: 10,
                    total_damage: 14_210_900.0,
                    status: "completed".into(),
                },
            ],
        );
        st.selected_fight_paths.insert(
            sid.clone(),
            ["battles/001.json".to_string()].into_iter().collect(),
        );
        st.add_package(PathBuf::from(r"D:\yylogs123\exports\2026-12-28T19-30-00.parsed.yylogs"));
        (st.hwnd_sessions, sid)
    });
    ui_sync_sessions_listbox();
    unsafe {
        SendMessageW(
            hs,
            LB_SETSEL,
            WPARAM(1),
            LPARAM(0),
        );
    }
    ui_redraw_fights_list(&sid);
    ui_refresh_packages_list();
    ui_sync_button_states();

    unsafe {
        // WM_PRINT renders the client and child controls without showing a preview.
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let res = capture_hwnd_to_png(hwnd, out_path).and_then(|_| verify_preview_selection(hwnd));
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    UP_APP.with(|cell| {
        let _ = cell.borrow_mut().take();
    });
    let _ = fs::remove_dir(&tmp);
    res
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn queue_keeps_offline_work_and_restores_checks_only_for_their_owner() {
        let first = PathBuf::from("before-login.yylogs");
        let failed = PathBuf::from("retry.yylogs");
        let other = PathBuf::from("other.yylogs");
        let mut checks = PackageChecks::default();
        checks.select(first.clone());
        assert!(checks.checked(&first));
        checks.switch(Some("a".into()));
        assert!(checks.checked(&first));
        checks.select(failed.clone());
        checks.sync(vec![failed.clone()]);
        checks.switch(None);
        assert!(!checks.checked(&failed));
        checks.select(other.clone());
        checks.switch(Some("b".into()));
        assert!(checks.checked(&other) && !checks.checked(&failed));
        checks.sync(vec![other.clone()]);
        checks.switch(None);
        checks.switch(Some("a".into()));
        assert!(checks.checked(&failed) && !checks.checked(&first) && !checks.checked(&other));
        checks.switch(None);
        checks.switch(Some("a".into()));
        assert!(checks.checked(&failed));
    }

    #[test]
    fn delayed_generation_cannot_check_a_package_for_the_next_account() {
        let source = PathBuf::from("original.yylogs");
        let subset = PathBuf::from("subset.yylogs");
        let offline = PathBuf::from("offline.yylogs");
        let mut checks = PackageChecks::default();
        checks.switch(Some("a".into()));
        checks.select(source.clone());
        let owner = checks.owner.clone();
        checks.switch(None);
        checks.switch(Some("b".into()));
        checks.generated(subset.clone(), Some(source.clone()), owner);
        assert!(!checks.checked(&subset) && !checks.checked(&source));
        checks.generated(offline.clone(), None, None);
        assert!(checks.checked(&offline));
        checks.switch(Some("a".into()));
        assert!(checks.checked(&subset) && !checks.checked(&source) && !checks.checked(&offline));
    }

    #[test]
    fn settings_survive_failed_saves_and_preserve_unknown_fields() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "yylogs-settings-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir(&dir)?;
        let path = dir.join("uploader-settings.json");
        let mut settings = UploaderSettings::default();
        change_setting(&mut settings, &dir, ID_CHK_CLEAN_PKG)?;
        change_setting(&mut settings, &dir, ID_CHK_CLEAN_SESS)?;
        assert!(UploaderSettings::load(&dir).auto_clean_sessions);
        let mut doc = yysls_storage::read_json_value(&path)?;
        doc["otherClient"] = serde_json::json!({"enabled":true});
        yysls_storage::atomic_write_json(&path, &doc, false)?;
        change_setting(&mut settings, &dir, ID_CHK_UPLOAD_PREPARSE)?;
        let updated = yysls_storage::read_json_value(&path)?;
        assert_eq!(updated["otherClient"], doc["otherClient"]);
        assert_eq!(updated["uploadPreparse"], true);

        // A regular file in place of the settings directory simulates a write failure.
        assert!(change_setting(&mut settings, &path, ID_CHK_CLEAN_PKG).is_err());
        assert!(!settings.auto_clean_packages && !settings.auto_clean_sessions);
        assert_eq!(yysls_storage::read_json_value(&path)?, updated);
        for original in ["invalid", r#"{"schemaVersion":2}"#] {
            fs::write(&path, original)?;
            assert!(change_setting(&mut settings, &dir, ID_CHK_CLEAN_PKG).is_err());
            assert!(!settings.auto_clean_packages);
            assert_eq!(fs::read_to_string(&path)?, original);
        }
        fs::remove_file(path)?;
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn workbench_keeps_the_full_canvas_when_space_permits() {
        let area = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        for (desired, frame) in [(1.0, (16, 38)), (1.25, (20, 48))] {
            let (r, scale) = fit_workbench(area, desired, frame, None);
            assert_eq!(scale, desired);
            assert_eq!(r.right - r.left, scale_px(964, desired) + frame.0);
            assert_eq!(r.bottom - r.top, scale_px(700, desired) + frame.1);
            assert!((r.left + r.right - area.right).abs() <= 1);
            assert!((r.top + r.bottom - area.bottom).abs() <= 1);
        }
    }

    #[test]
    fn workbench_fits_short_and_offset_work_areas_at_high_dpi() {
        for (w, h, desired, frame) in [
            (1366, 728, 1.25, (20, 48)), (1024, 728, 1.5, (24, 57)),
            (1280, 672, 1.0, (16, 38)), (1920, 1032, 1.5, (24, 57)),
            (800, 560, 1.5, (24, 57)), (900, 1200, 2.0, (32, 76)),
        ] {
            let area = RECT { left: -w, top: 36, right: 0, bottom: h + 36 };
            for anchor in [None, Some((-2400, -80)), Some((120, 980))] {
                let (r, s) = fit_workbench(area, desired, frame, anchor);
                assert!(s > 0. && s < desired);
                assert!(r.left >= area.left && r.top >= area.top);
                assert!(r.right <= area.right && r.bottom <= area.bottom);
                let client = (r.right - r.left - frame.0, r.bottom - r.top - frame.1);
                assert!(scale_px(948, s) <= client.0 && scale_px(684, s) <= client.1);
                let tasks = scaled_bounds(RECT { left: 586, top: 600, right: 932, bottom: 669 }, s);
                assert!(tasks.top > scale_px(593, s) && tasks.bottom <= client.1);
                assert!(tasks.bottom - tasks.top >= row_height(ID_TASKS_LIST, s).unwrap() * 2);
                assert_eq!(row_height(ID_SESSIONS_LIST, s), Some(scale_px(30, s)));
                assert_eq!(row_height(ID_PACKAGES_LIST, s), Some(scale_px(26, s)));
            }
        }
    }

    #[test]
    fn progress_bursts_keep_only_the_latest_text_between_results() {
        let mut batch = Vec::new();
        for i in 0..5000 {
            WorkerMailbox::push(&mut batch, WorkerMsg::UploadProgress(i.to_string()));
        }
        WorkerMailbox::push(&mut batch, WorkerMsg::GenerateFinished("done".into()));
        WorkerMailbox::push(&mut batch, WorkerMsg::StatusLog("a".into()));
        WorkerMailbox::push(&mut batch, WorkerMsg::StatusLog("b".into()));
        assert!(matches!(&batch[..], [
            WorkerMsg::UploadProgress(first), WorkerMsg::GenerateFinished(done), WorkerMsg::StatusLog(last),
        ] if first == "4999" && done == "done" && last == "b"));
    }

    #[test]
    fn integrated_close_waits_for_work_reuses_selection_and_never_quits_collector() -> Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{PM_NOREMOVE, WM_QUIT};
        let resources = crate::collector_engine::resolve_resources_root();
        let bundle = Arc::new(AppConfigBundle::load(&resources)?);
        let dir = std::env::temp_dir().join("yylogs-synthetic-uploader");
        let client = Arc::new(UploadClient::new(
            UploadClientConfig { origin: "https://offline.invalid".into(), ..Default::default() },
            UploadFormatLimits::from(&bundle.upload_format), dir.join("state.json"),
        ));
        // Hidden window and scripted completions only. No scanning, user input,
        // process-wide mutex, remote requests, file generation or upload.
        let hwnd = create_uploader_hwnd(
            bundle, resources, dir.clone(), dir.clone(), dir.clone(), dir.clone(),
            UploaderSettings::default(), Arc::clone(&client), Host::Integrated, None,
        )?;
        let selected = dir.join("chosen.yylogs");
        let (tx, stop) = UP_APP.with(|cell| {
            let mut g = cell.borrow_mut();
            let a = g.as_mut().unwrap();
            assert!(Arc::ptr_eq(&a.client, &client));
            assert!(!update_allowed(a));
            a.loading_fights = true;
            a.focused_package = Some(dir.join("first.yylogs"));
            let (first, number) = a.next_inspection().unwrap();
            for i in 1..=100 {
                a.load_request = i;
                a.focused_package = Some(dir.join(format!("{i}.yylogs")));
                assert!(a.next_inspection().is_none());
            }
            assert!(!a.finish_inspection(number, &first.key()));
            let (latest, number) = a.next_inspection().unwrap();
            assert_eq!(number, 100);
            assert_eq!(latest.key(), package_key(&dir.join("100.yylogs")));
            assert!(a.finish_inspection(number, &latest.key()) && !a.busy());
            let removed = a.focused_package.clone().unwrap();
            a.add_package(removed.clone());
            assert!(!a.finish_packages(vec![(removed.clone(),true)]));
            assert!(!a.checks.checked(&removed));
            assert!(a.finish_packages(vec![(removed.clone(),false)]));
            assert!(a.packages.is_empty() && a.checks.marks.is_empty());
            a.focused_package = None;
            a.add_package(selected.clone());
            a.busy_upload = true;
            (a.tx.clone(), Arc::clone(&a.batch_stop))
        });
        ui_refresh_packages_list();
        assert!(integrated_open() && integrated_busy());
        assert!(!close_integrated() && !stop.load(Ordering::Acquire));
        unsafe { SendMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)); }
        assert!(stop.load(Ordering::Acquire));
        assert_eq!(existing_workbench()?, Some(hwnd));
        assert_eq!(ui_current_packages(), [selected]);
        tx.send(WorkerMsg::UploadDone {
            summary: "已停止上传".into(), url: None, completed: vec![],
        })?;
        dispatch_preview_worker(hwnd)?;
        assert!(integrated_open() && !integrated_busy());
        UP_APP.with(|cell| cell.borrow_mut().as_mut().unwrap().busy_account = true);
        assert!(!close_integrated());
        tx.send(WorkerMsg::TasksLoaded(Ok(vec![])))?;
        dispatch_preview_worker(hwnd)?;
        UP_APP.with(|cell| cell.borrow_mut().as_mut().unwrap().busy_generate = true);
        unsafe { SendMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)); }
        assert!(integrated_open() && !close_integrated());
        tx.send(WorkerMsg::GenerateFinished("写入完成".into()))?;
        dispatch_preview_worker(hwnd)?;
        assert!(!integrated_open() && !integrated_busy() && close_integrated());
        let mut msg = MSG::default();
        assert!(!unsafe { PeekMessageW(&mut msg, HWND::default(), WM_QUIT, WM_QUIT, PM_NOREMOVE) }.as_bool());
        Ok(())
    }

    #[test]
    fn configured_directories_are_combined_but_manual_choice_and_selection_are_scoped() {
        let cfg = AppConfigBundle::load(&crate::collector_engine::resolve_resources_root()).unwrap();
        let root = std::env::temp_dir().join(format!(
            "yylogs-multi-root-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let (a, b) = (root.join("archive"), root.join("current"));
        let name = "2026-01-01T00-00-00-123Z-1";
        for dir in [&a, &b] {
            let battles = dir.join(name).join("capture/battles");
            fs::create_dir_all(&battles).unwrap();
            fs::write(battles.join("index.jsonl"), b"{}\n").unwrap();
        }
        let location = root.join("capture-location.json");
        fs::write(&location, serde_json::to_vec(&serde_json::json!({
            "schemaVersion":1, "roots":[b,a,b]
        })).unwrap()).unwrap();
        let all = scan_sources(&root, None, &cfg).unwrap();
        assert_eq!(all.roots, vec![b.clone(), a.clone()]);
        assert_eq!(all.sessions.len(), 2);
        let first = Input::Session(all.sessions[0].clone());
        let second = Input::Session(all.sessions[1].clone());
        assert_ne!(first.key(), second.key());
        assert_eq!(first.output_stem(), name);
        assert_eq!(second.output_stem(), name);
        let picked = scan_sources(&root, Some(a.clone()), &cfg).unwrap();
        assert_eq!(picked.sessions.len(), 1);
        assert_eq!(picked.sessions[0].session_dir, a.join(name));
        fs::write(&location, b"invalid").unwrap();
        assert!(scan_sources(&root, None, &cfg).is_err());
        assert_eq!(scan_sources(&root, Some(b), &cfg).unwrap().sessions.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}

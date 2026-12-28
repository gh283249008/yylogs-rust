use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, FillRect, InvalidateRect, SetBkColor, SetTextColor, DT_RIGHT, HDC,
    PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, LoadCursorW, PeekMessageW, PostQuitMessage,
    RegisterClassW, SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, UpdateWindow, BS_OWNERDRAW, CW_USEDEFAULT, EN_KILLFOCUS, EN_SETFOCUS,
    ES_AUTOHSCROLL, ES_MULTILINE, ES_PASSWORD, ES_READONLY, HMENU, IDC_ARROW, LBS_EXTENDEDSEL,
    LBS_HASSTRINGS, LBS_MULTIPLESEL, LBS_NOTIFY, LBS_OWNERDRAWFIXED, LB_ADDSTRING, LB_GETCOUNT,
    LB_GETCURSEL, LB_GETSEL, LB_RESETCONTENT, LB_SETITEMHEIGHT, LB_SETSEL, MSG, PM_REMOVE,
    SWP_NOMOVE, SWP_NOZORDER, SW_SHOW, SW_SHOWNOACTIVATE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM,
    WM_ERASEBKGND, WM_MEASUREITEM, WM_PAINT, WM_SETFONT, WM_TIMER, WNDCLASSW, WS_CAPTION,
    WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

use yysls_config::{AppConfigBundle, APP_VERSION};
use yysls_overlay::dark_theme::{
    apply_dark_control_theme, apply_dark_window_chrome, capture_hwnd_to_png,
    center_window_on_owner, draw_dark_button, draw_dark_checkbox, draw_dark_list_row_bg,
    draw_hline, draw_list_row_right_tag, draw_pill, draw_round_box, draw_text_line,
    set_edit_placeholder, ButtonVariant, DarkGdiResources, COL_BG_CARD, COL_BG_HEADER,
    COL_BG_INPUT, COL_BG_INSET, COL_BG_WINDOW, COL_BORDER_CARD, COL_BORDER_DIVIDER,
    COL_BORDER_INPUT, COL_BOSS_BG, COL_BOSS_BORDER, COL_BOSS_TEXT, COL_GOLD, COL_GOLD_PILL_BG,
    COL_GOLD_PILL_BORDER, COL_KILL_BG, COL_KILL_BORDER, COL_KILL_TEXT, COL_SELF_BG,
    COL_SELF_BORDER, COL_SELF_TEXT, COL_TEXT_MUTED, COL_TEXT_PRIMARY, COL_TEXT_SECONDARY,
    COL_WIPE_BG, COL_WIPE_BORDER, COL_WIPE_TEXT,
};
use yysls_overlay::{
    msg_confirm, msg_error, msg_info, msg_warn, pick_folder, pick_yylogs_files, scale_px,
    shell_open_path_or_url, to_wide, window_dpi_scale,
};
use yysls_storage::updater::{register_process_pid, unregister_process_pid};
use yysls_storage::{
    challenge_buff_ids, check_and_stage_update, cleanup_after_completed_upload,
    create_parsed_from_source, create_upload_package, export_filtered_package,
    inspect_source_battles, record_package_lineage, scan_sessions, BattleSummary, InstallContext,
    PreparserContext, ScannedSession, ServerImportTask, UpdateState, UploadClient,
    UploadClientConfig, UploadFormatLimits, UploadUser, UploaderSettings,
};

use crate::collector_engine::resolve_capture_root;

const TIMER_UPLOADER_POLL: usize = 2;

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
const ID_OPEN_REPORT: i32 = 227;

#[derive(Debug, Clone)]
enum WorkerMsg {
    StatusLog(String),
    PackageGenerated { path: PathBuf, summary: String },
    GenerateFinished(Result<String, String>),
    LoginResult(Result<UploadUser, String>),
    LogoutDone,
    TasksLoaded(Result<Vec<ServerImportTask>, String>),
    UploadProgress(String),
    UploadDone(Result<(String, Option<String>), String>),
    UpdateCheck(Result<UpdateState, String>),
}

struct UploaderState {
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    user_data_dir: PathBuf,
    source_root: PathBuf,
    output_dir: PathBuf,
    settings: UploaderSettings,
    sessions: Vec<ScannedSession>,
    current_session_idx: Option<usize>,
    session_battles: HashMap<String, Vec<BattleSummary>>,
    selected_fight_paths: HashMap<String, HashSet<String>>,
    packages: Vec<PathBuf>,
    tasks: Vec<ServerImportTask>,
    client: Arc<UploadClient>,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    busy_generate: bool,
    busy_upload: bool,
    dpi_scale: f32,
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

impl UploaderState {
    fn repaint(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd_main, None, false);
        }
    }

    fn refresh_sessions(&mut self) {
        self.sessions = scan_sessions(&self.source_root, &self.bundle.schema_profiles);
        self.current_session_idx = None;
        unsafe {
            SendMessageW(self.hwnd_sessions, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            SendMessageW(self.hwnd_fights, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for s in &self.sessions {
                let w = to_wide(&s.id);
                SendMessageW(
                    self.hwnd_sessions,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w.as_ptr() as isize),
                );
            }
        }
        self.repaint();
    }

    fn load_fights_for_session(&mut self, idx: usize) {
        let Some(sess) = self.sessions.get(idx).cloned() else {
            return;
        };
        self.current_session_idx = Some(idx);
        if !self.session_battles.contains_key(&sess.id) {
            let limits = UploadFormatLimits::default();
            let cids = challenge_buff_ids(&self.bundle.rdps_legacy);
            if let Ok(insp) = inspect_source_battles(
                &sess.capture,
                true,
                &limits,
                &self.bundle.schema_profiles,
                &self.bundle.scoped_catalog,
                &self.bundle.encounter_display_names,
                &cids,
            ) {
                let all_paths: HashSet<String> = insp.summaries.iter().map(|b| b.path.clone()).collect();
                self.selected_fight_paths
                    .entry(sess.id.clone())
                    .or_insert(all_paths);
                self.session_battles.insert(sess.id.clone(), insp.summaries);
            }
        }
        self.redraw_fights_list(&sess.id);
    }

    fn redraw_fights_list(&self, session_id: &str) {
        unsafe {
            SendMessageW(self.hwnd_fights, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            let Some(battles) = self.session_battles.get(session_id) else {
                return;
            };
            let selected = self.selected_fight_paths.get(session_id);
            for (i, b) in battles.iter().enumerate() {
                let w = to_wide(&b.name);
                SendMessageW(
                    self.hwnd_fights,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w.as_ptr() as isize),
                );
                let is_sel = selected.map(|s| s.contains(&b.path)).unwrap_or(true);
                SendMessageW(
                    self.hwnd_fights,
                    LB_SETSEL,
                    WPARAM(if is_sel { 1 } else { 0 }),
                    LPARAM(i as isize),
                );
            }
        }
    }

    fn sync_current_fight_selection(&mut self) {
        let Some(idx) = self.current_session_idx else {
            return;
        };
        let Some(sess) = self.sessions.get(idx) else {
            return;
        };
        let Some(battles) = self.session_battles.get(&sess.id) else {
            return;
        };
        let mut set = HashSet::new();
        for (i, b) in battles.iter().enumerate() {
            let sel = unsafe { SendMessageW(self.hwnd_fights, LB_GETSEL, WPARAM(i), LPARAM(0)).0 };
            if sel > 0 {
                set.insert(b.path.clone());
            }
        }
        self.selected_fight_paths.insert(sess.id.clone(), set);
    }

    fn refresh_packages_list(&self) {
        unsafe {
            SendMessageW(self.hwnd_packages, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for p in &self.packages {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned());
                let w = to_wide(&name);
                SendMessageW(
                    self.hwnd_packages,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w.as_ptr() as isize),
                );
            }
            let count = SendMessageW(self.hwnd_packages, LB_GETCOUNT, WPARAM(0), LPARAM(0)).0;
            for i in 0..count {
                SendMessageW(self.hwnd_packages, LB_SETSEL, WPARAM(1), LPARAM(i));
            }
        }
        self.update_button_states();
    }

    fn refresh_tasks_list(&self) {
        unsafe {
            SendMessageW(self.hwnd_tasks, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for t in &self.tasks {
                let w = to_wide(&t.id);
                SendMessageW(
                    self.hwnd_tasks,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w.as_ptr() as isize),
                );
            }
        }
    }

    fn update_button_states(&self) {
        let logged_in = self.client.current_user().is_some();
        unsafe {
            let _ = EnableWindow(self.hwnd_gen_btn, !self.busy_generate);
            let _ = EnableWindow(self.hwnd_login_btn, !logged_in && !self.busy_upload);
            let _ = EnableWindow(self.hwnd_logout_btn, logged_in && !self.busy_upload);
            let _ = EnableWindow(
                self.hwnd_upload_btn,
                logged_in && !self.busy_upload && !self.packages.is_empty(),
            );
            let _ = EnableWindow(self.hwnd_stop_btn, self.busy_upload);
            let _ = EnableWindow(self.hwnd_chk_clean_sess, self.settings.auto_clean_packages);
            let _ = EnableWindow(self.hwnd_open_report_btn, self.last_report_url.is_some());
            for h in [
                self.hwnd_gen_btn,
                self.hwnd_login_btn,
                self.hwnd_logout_btn,
                self.hwnd_upload_btn,
                self.hwnd_stop_btn,
                self.hwnd_chk_local_pre,
                self.hwnd_chk_up_pre,
                self.hwnd_chk_clean_pkg,
                self.hwnd_chk_clean_sess,
                self.hwnd_open_report_btn,
                self.hwnd_update_btn,
            ] {
                let _ = InvalidateRect(h, None, false);
            }
        }
    }

    fn start_generate(&mut self) {
        self.sync_current_fight_selection();
        let Some(idx) = self.current_session_idx else {
            msg_warn(self.hwnd_main, "生成上传包", "请先在左侧列表选择一个战斗会话。");
            return;
        };
        let Some(sess) = self.sessions.get(idx).cloned() else {
            return;
        };
        let local_preparse = self.settings.local_preparse;
        let selected_paths: Option<Vec<String>> = self.selected_fight_paths.get(&sess.id).map(|s| {
            let mut v: Vec<String> = s.iter().cloned().collect();
            v.sort();
            v
        });
        let total_battles = self
            .session_battles
            .get(&sess.id)
            .map(|v| v.len())
            .unwrap_or(0);
        let full_session = selected_paths
            .as_ref()
            .map(|v| v.len() >= total_battles)
            .unwrap_or(true);

        let ext = if local_preparse { ".parsed.yylogs" } else { ".yylogs" };
        let mut dest = self.output_dir.join(format!("{}{}", sess.id, ext));
        let mut suffix = 1u32;
        while dest.exists() {
            dest = self
                .output_dir
                .join(format!("{}-{}{}", sess.id, suffix, ext));
            suffix += 1;
        }

        self.busy_generate = true;
        self.update_button_states();
        set_text(self.hwnd_status_log, "正在生成上传包，请稍候…");

        let bundle = Arc::clone(&self.bundle);
        let tx = self.tx.clone();
        let user_data_dir = self.user_data_dir.clone();

        std::thread::spawn(move || {
            let limits = UploadFormatLimits::default();
            let res = if local_preparse {
                let ctx = PreparserContext {
                    schemas: &bundle.schema_profiles,
                    scoped: &bundle.scoped_catalog,
                    display_names: &bundle.encounter_display_names,
                    activity_lead_ins: &bundle.activity_lead_ins,
                    rdps_legacy: &bundle.rdps_legacy,
                    rdps_v49: &bundle.rdps_v49,
                    baseline: &bundle.baseline,
                    limits,
                };
                create_parsed_from_source(
                    &sess.capture,
                    &dest,
                    selected_paths.as_deref(),
                    true,
                    &ctx,
                    |p| {
                        let _ = tx.send(WorkerMsg::StatusLog(format!(
                            "预解析 [{}/{}] {}",
                            p.done, p.total, p.file
                        )));
                    },
                )
            } else if !full_session {
                if let Some(ref sel) = selected_paths {
                    match yysls_storage::SourceReader::open(&sess.capture, true, limits.clone()) {
                        Ok(mut r) => export_filtered_package(&mut r, &dest, sel, &limits, |p| {
                            let _ = tx.send(WorkerMsg::StatusLog(format!(
                                "筛选打包 [{}/{}] {}",
                                p.done, p.total, p.file
                            )));
                        }),
                        Err(e) => Err(e),
                    }
                } else {
                    create_upload_package(&sess.capture, &dest, true, &limits, |p| {
                        let _ = tx.send(WorkerMsg::StatusLog(format!(
                            "打包 [{}/{}] {}",
                            p.done, p.total, p.file
                        )));
                    })
                }
            } else {
                create_upload_package(&sess.capture, &dest, true, &limits, |p| {
                    let _ = tx.send(WorkerMsg::StatusLog(format!(
                        "打包 [{}/{}] {}",
                        p.done, p.total, p.file
                    )));
                })
            };

            match res {
                Ok(built) => {
                    record_package_lineage(
                        &user_data_dir,
                        &built.path,
                        &sess.id,
                        &sess.session_dir,
                        &sess.original_capture,
                        full_session,
                    );
                    let msg = format!(
                        "生成完成：{}（{}，原始 {}，共 {} 个文件）",
                        built.path.display(),
                        format_size(built.bytes),
                        format_size(built.raw_bytes),
                        built.files
                    );
                    let _ = tx.send(WorkerMsg::PackageGenerated {
                        path: built.path,
                        summary: msg.clone(),
                    });
                    let _ = tx.send(WorkerMsg::GenerateFinished(Ok(msg)));
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::GenerateFinished(Err(format!("生成失败：{e}"))));
                }
            }
        });
    }

    fn start_upload(&mut self) {
        let mut chosen = Vec::new();
        for (i, p) in self.packages.iter().enumerate() {
            let sel = unsafe { SendMessageW(self.hwnd_packages, LB_GETSEL, WPARAM(i), LPARAM(0)).0 };
            if sel > 0 {
                chosen.push(p.clone());
            }
        }
        if chosen.is_empty() {
            msg_warn(self.hwnd_main, "上传", "请在右侧列表中选择至少一个 .yylogs 文件。");
            return;
        }
        self.busy_upload = true;
        self.update_button_states();
        set_text(self.hwnd_upload_status, "准备上传所选包…");

        let client = Arc::clone(&self.client);
        let bundle = Arc::clone(&self.bundle);
        let settings = self.settings.clone();
        let user_data_dir = self.user_data_dir.clone();
        let data_root = self.data_root.clone();
        let valid_roots = vec![self.source_root.clone(), resolve_capture_root(&self.data_root)];
        let tx = self.tx.clone();

        std::thread::spawn(move || {
            let limits = UploadFormatLimits::default();
            let mut results = Vec::new();
            let mut last_url: Option<String> = None;
            for pkg in chosen {
                let mut target_file = pkg.clone();
                let mut temp_parsed: Option<PathBuf> = None;
                if settings.upload_preparse {
                    if let Ok(info) = yysls_storage::inspect_package(&pkg, &limits) {
                        if info.mode.is_none() {
                            let tmp = pkg.with_extension(format!(
                                "preparse-{}.parsed.yylogs",
                                std::process::id()
                            ));
                            let _ = fs::remove_file(&tmp);
                            let ctx = PreparserContext {
                                schemas: &bundle.schema_profiles,
                                scoped: &bundle.scoped_catalog,
                                display_names: &bundle.encounter_display_names,
                                activity_lead_ins: &bundle.activity_lead_ins,
                                rdps_legacy: &bundle.rdps_legacy,
                                rdps_v49: &bundle.rdps_v49,
                                baseline: &bundle.baseline,
                                limits: limits.clone(),
                            };
                            let _ = tx.send(WorkerMsg::UploadProgress("正在上传前本地预解析…".into()));
                            if create_parsed_from_source(&pkg, &tmp, None, true, &ctx, |_| {}).is_ok() {
                                target_file = tmp.clone();
                                temp_parsed = Some(tmp);
                            }
                        }
                    }
                }

                let tx_p = tx.clone();
                let up_res = client.upload_file(&target_file, move |p| {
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

                if let Some(tmp) = temp_parsed {
                    let _ = fs::remove_file(&tmp);
                }

                match up_res {
                    Ok(done) => {
                        if !done.url.trim().is_empty() {
                            last_url = Some(done.url.clone());
                        }
                        let clean = cleanup_after_completed_upload(
                            &pkg,
                            false,
                            &user_data_dir,
                            &data_root,
                            &valid_roots,
                            &settings,
                        );
                        let mut line = format!("上传成功：{} -> {}", pkg.display(), done.url);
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
                    }
                    Err(e) => {
                        let _ = tx.send(WorkerMsg::UploadDone(Err(format!("上传中断：{e}"))));
                        return;
                    }
                }
            }
            let _ = tx.send(WorkerMsg::UploadDone(Ok((results.join("\r\n"), last_url))));
        });
    }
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

    draw_round_box(
        hdc,
        RECT {
            left: sx(18),
            top: sx(14),
            right: sx(22),
            bottom: sx(42),
        },
        sx(2),
        COL_GOLD,
        COL_GOLD,
    );
    draw_text_line(
        hdc,
        app.gdi.font_title,
        COL_TEXT_PRIMARY,
        RECT {
            left: sx(32),
            top: sx(12),
            right: sx(150),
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
            left: sx(32),
            top: sx(34),
            right: sx(620),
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
        sx(828),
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
    let lx = sx(18);
    let lr = sx(612);
    let rx = sx(628);
    let rr = cli.right - sx(18);

    // ── Card 01: 选择战斗记录与场次 ──
    draw_round_box(
        hdc,
        RECT {
            left: lx,
            top: sx(68),
            right: lr,
            bottom: sx(446),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    let w01 = draw_pill(
        hdc,
        app.gdi.font_badge,
        lx + sx(14),
        sx(80),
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
            top: sx(78),
            right: sx(410),
            bottom: sx(102),
        },
        "选择战斗记录与场次",
        0,
    );

    // Source location inset pill
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(14),
            top: sx(108),
            right: lr - sx(14),
            bottom: sx(134),
        },
        sx(6),
        COL_BG_INSET,
        COL_BORDER_DIVIDER,
    );
    let src_text = format!(
        "记录来源：{}（共 {} 个会话）",
        app.source_root.display(),
        app.sessions.len()
    );
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_SECONDARY,
        RECT {
            left: lx + sx(24),
            top: sx(108),
            right: lr - sx(24),
            bottom: sx(134),
        },
        &src_text,
        0,
    );

    // Sessions listbox frame
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(13),
            top: sx(141),
            right: lr - sx(13),
            bottom: sx(276),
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
            top: sx(284),
            right: sx(420),
            bottom: sx(304),
        },
        "会话内战斗场次（点击可多选精确勾选单场战斗）",
        0,
    );
    // Fights listbox frame
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(13),
            top: sx(309),
            right: lr - sx(13),
            bottom: sx(434),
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
            top: sx(458),
            right: lr,
            bottom: sx(704),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    let w02 = draw_pill(
        hdc,
        app.gdi.font_badge,
        lx + sx(14),
        sx(470),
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
            top: sx(468),
            right: sx(360),
            bottom: sx(492),
        },
        "生成上传包",
        0,
    );
    // Output folder inset
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(14),
            top: sx(498),
            right: lr - sx(14),
            bottom: sx(524),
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
            top: sx(498),
            right: lr - sx(24),
            bottom: sx(524),
        },
        &dst_text,
        0,
    );
    // Status log inset frame
    draw_round_box(
        hdc,
        RECT {
            left: lx + sx(13),
            top: sx(597),
            right: lr - sx(13),
            bottom: sx(692),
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
            top: sx(68),
            right: rr,
            bottom: sx(704),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    let w03 = draw_pill(
        hdc,
        app.gdi.font_badge,
        rx + sx(14),
        sx(80),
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
            top: sx(78),
            right: rr - sx(80),
            bottom: sx(102),
        },
        "同步到报告库",
        0,
    );
    draw_text_line(
        hdc,
        app.gdi.font_badge,
        COL_TEXT_MUTED,
        RECT {
            left: rr - sx(100),
            top: sx(80),
            right: rr - sx(14),
            bottom: sx(100),
        },
        "ONLINE",
        DT_RIGHT.0,
    );

    // Account inset card
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(14),
            top: sx(108),
            right: rr - sx(14),
            bottom: sx(222),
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
            left: rx + sx(26),
            top: sx(116),
            right: rr - sx(110),
            bottom: sx(136),
        },
        &app.account_text,
        0,
    );
    draw_text_line(
        hdc,
        app.gdi.font_small,
        COL_TEXT_MUTED,
        RECT {
            left: rx + sx(26),
            top: sx(135),
            right: rr - sx(110),
            bottom: sx(150),
        },
        "yylogs.dreemurr.net · 密码不保存在本机",
        0,
    );

    // Username & password input frames
    let focus_hwnd = unsafe { GetFocus() };
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(26),
            top: sx(154),
            right: rx + sx(206),
            bottom: sx(182),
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
            left: rx + sx(214),
            top: sx(154),
            right: rr - sx(26),
            bottom: sx(182),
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
            top: sx(232),
            right: rx + sx(200),
            bottom: sx(252),
        },
        "待上传文件队列",
        0,
    );
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(13),
            top: sx(257),
            right: rr - sx(13),
            bottom: sx(354),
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
            top: sx(362),
            right: rr - sx(14),
            bottom: sx(442),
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
            top: sx(492),
            right: rr - sx(13),
            bottom: sx(576),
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
            top: sx(584),
            right: rx + sx(200),
            bottom: sx(604),
        },
        "账号云端解析任务",
        0,
    );
    draw_round_box(
        hdc,
        RECT {
            left: rx + sx(13),
            top: sx(609),
            right: rr - sx(13),
            bottom: sx(692),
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
                    "采集中",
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

            let title = format!("{}  {}", s.date, s.time);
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
            let battles = app
                .current_session_idx
                .and_then(|si| app.sessions.get(si))
                .and_then(|s| app.session_battles.get(&s.id));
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
            let size = fs::metadata(p).map(|m| format_size(m.len())).unwrap_or_default();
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

            let mode = t.mode.as_deref().unwrap_or("raw");
            draw_list_row_right_tag(
                dis.hDC,
                app.gdi.font_small,
                dis.rcItem,
                sx(10),
                &format!("{} ({mode})", t.status),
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

unsafe extern "system" fn uploader_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            UP_APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    paint_uploader_window(hwnd, hdc, app);
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_MEASUREITEM => {
            let mis = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
            let scale = window_dpi_scale(hwnd);
            let h = match mis.CtlID as i32 {
                ID_SESSIONS_LIST | ID_FIGHTS_LIST => 30,
                _ => 26,
            };
            mis.itemHeight = scale_px(h, scale) as u32;
            return LRESULT(1);
        }
        WM_DRAWITEM => {
            let dis = &*(lparam.0 as *const DRAWITEMSTRUCT);
            let handled = UP_APP.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|app| draw_uploader_item(dis, app))
                    .unwrap_or(false)
            });
            if handled {
                return LRESULT(1);
            }
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as _);
            let ctrl_hwnd = HWND(lparam.0 as _);
            let (bg, fg, is_inset) = UP_APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    if ctrl_hwnd == app.hwnd_status_log || ctrl_hwnd == app.hwnd_upload_status {
                        return (COL_BG_INSET, COL_TEXT_SECONDARY, true);
                    }
                }
                (COL_BG_INPUT, COL_TEXT_PRIMARY, false)
            });
            SetTextColor(hdc, fg);
            SetBkColor(hdc, bg);
            let br = UP_APP.with(|cell| {
                cell.borrow().as_ref().map(|app| {
                    if is_inset {
                        app.gdi.br_inset.0 as isize
                    } else {
                        app.gdi.br_input.0 as isize
                    }
                })
            });
            if let Some(b) = br {
                return LRESULT(b);
            }
        }
        WM_CTLCOLORLISTBOX => {
            let hdc = HDC(wparam.0 as _);
            SetTextColor(hdc, COL_TEXT_PRIMARY);
            SetBkColor(hdc, COL_BG_INPUT);
            let br = UP_APP.with(|cell| cell.borrow().as_ref().map(|app| app.gdi.br_input.0 as isize));
            if let Some(b) = br {
                return LRESULT(b);
            }
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as _);
            let ctrl_hwnd = HWND(lparam.0 as _);
            let is_log = UP_APP.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .is_some_and(|app| ctrl_hwnd == app.hwnd_status_log || ctrl_hwnd == app.hwnd_upload_status)
            });
            SetTextColor(hdc, COL_TEXT_SECONDARY);
            SetBkColor(hdc, if is_log { COL_BG_INSET } else { COL_BG_CARD });
            let br = UP_APP.with(|cell| {
                cell.borrow().as_ref().map(|app| {
                    if is_log {
                        app.gdi.br_inset.0 as isize
                    } else {
                        app.gdi.br_card.0 as isize
                    }
                })
            });
            if let Some(b) = br {
                return LRESULT(b);
            }
        }
        WM_TIMER if wparam.0 == TIMER_UPLOADER_POLL => {
            UP_APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    while let Ok(m) = app.rx.try_recv() {
                        match m {
                            WorkerMsg::StatusLog(s) => set_text(app.hwnd_status_log, &s),
                            WorkerMsg::PackageGenerated { path, summary } => {
                                if !app.packages.contains(&path) {
                                    app.packages.push(path);
                                }
                                app.refresh_packages_list();
                                set_text(app.hwnd_status_log, &summary);
                            }
                            WorkerMsg::GenerateFinished(res) => {
                                app.busy_generate = false;
                                app.update_button_states();
                                if let Err(e) = res {
                                    set_text(app.hwnd_status_log, &e);
                                }
                            }
                            WorkerMsg::LoginResult(res) => match res {
                                Ok(u) => {
                                    let name = u
                                        .display_name
                                        .clone()
                                        .or_else(|| u.username.clone())
                                        .unwrap_or_else(|| u.id_key());
                                    app.account_text = format!("已登录：{name}");
                                    set_text(app.hwnd_password, "");
                                    app.repaint();
                                    app.update_button_states();
                                    let c = Arc::clone(&app.client);
                                    let tx = app.tx.clone();
                                    std::thread::spawn(move || {
                                        let _ = tx.send(WorkerMsg::TasksLoaded(
                                            c.tasks().map_err(|e| e.to_string()),
                                        ));
                                    });
                                }
                                Err(e) => {
                                    msg_error(app.hwnd_main, "登录失败", &e);
                                }
                            },
                            WorkerMsg::LogoutDone => {
                                app.account_text = "燕云 LOGS 账号 · 未登录".into();
                                app.tasks.clear();
                                app.refresh_tasks_list();
                                app.repaint();
                                app.update_button_states();
                            }
                            WorkerMsg::TasksLoaded(res) => {
                                if let Ok(list) = res {
                                    app.tasks = list;
                                    app.refresh_tasks_list();
                                }
                            }
                            WorkerMsg::UploadProgress(s) => set_text(app.hwnd_upload_status, &s),
                            WorkerMsg::UploadDone(res) => {
                                app.busy_upload = false;
                                match res {
                                    Ok((summary, url)) => {
                                        if url.is_some() {
                                            app.last_report_url = url;
                                        }
                                        set_text(app.hwnd_upload_status, &summary);
                                        app.packages.retain(|p| p.exists());
                                        app.refresh_packages_list();
                                        app.refresh_sessions();
                                    }
                                    Err(e) => set_text(app.hwnd_upload_status, &e),
                                }
                                app.update_button_states();
                            }
                            WorkerMsg::UpdateCheck(res) => match res {
                                Ok(st) if st.status == "ready" => {
                                    let v = st.target_version.unwrap_or_default();
                                    app.update_btn_text = format!("重启更新 v{v}");
                                    app.update_button_states();
                                    if msg_confirm(
                                        app.hwnd_main,
                                        "发现新版本",
                                        &format!("新版本 v{v} 已下载并验签完成，是否立即重启生效？"),
                                    ) {
                                        if let Ok(exe) = std::env::current_exe() {
                                            let _ = std::process::Command::new(exe)
                                                .args([
                                                    "--wait-pid",
                                                    &std::process::id().to_string(),
                                                    "--generate-yylogs",
                                                ])
                                                .spawn();
                                        }
                                        PostQuitMessage(0);
                                    }
                                }
                                Ok(_) => msg_info(
                                    app.hwnd_main,
                                    "检查更新",
                                    &format!("当前已是最新版本（v{APP_VERSION}）。"),
                                ),
                                Err(e) => msg_warn(app.hwnd_main, "检查更新未完成", &e),
                            },
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            if (id == ID_USERNAME || id == ID_PASSWORD)
                && (code == EN_SETFOCUS || code == EN_KILLFOCUS)
            {
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            UP_APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if id == ID_SESSIONS_LIST && code == 1 {
                        app.sync_current_fight_selection();
                        let sel = SendMessageW(app.hwnd_sessions, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        if sel >= 0 {
                            app.load_fights_for_session(sel as usize);
                        }
                        return;
                    }
                    match id {
                        ID_REFRESH_SESSIONS => app.refresh_sessions(),
                        ID_CHANGE_SOURCE => {
                            if let Some(dir) = pick_folder(hwnd, "选择采集记录会话根目录") {
                                app.source_root = dir;
                                app.refresh_sessions();
                            }
                        }
                        ID_SELECT_ALL_FIGHTS => {
                            let cnt = SendMessageW(app.hwnd_fights, LB_GETCOUNT, WPARAM(0), LPARAM(0)).0;
                            for i in 0..cnt {
                                SendMessageW(app.hwnd_fights, LB_SETSEL, WPARAM(1), LPARAM(i));
                            }
                            app.sync_current_fight_selection();
                        }
                        ID_CLEAR_FIGHTS => {
                            let cnt = SendMessageW(app.hwnd_fights, LB_GETCOUNT, WPARAM(0), LPARAM(0)).0;
                            for i in 0..cnt {
                                SendMessageW(app.hwnd_fights, LB_SETSEL, WPARAM(0), LPARAM(i));
                            }
                            app.sync_current_fight_selection();
                        }
                        ID_CHANGE_DEST => {
                            if let Some(dir) = pick_folder(hwnd, "选择上传包输出目录") {
                                app.output_dir = dir;
                                app.repaint();
                            }
                        }
                        ID_OPEN_DEST => {
                            let _ = fs::create_dir_all(&app.output_dir);
                            shell_open_path_or_url(&app.output_dir.to_string_lossy());
                        }
                        ID_CHK_LOCAL_PREPARSE => {
                            app.settings.local_preparse = !app.settings.local_preparse;
                            let _ = app.settings.save(&app.user_data_dir);
                            app.update_button_states();
                        }
                        ID_CHK_UPLOAD_PREPARSE => {
                            app.settings.upload_preparse = !app.settings.upload_preparse;
                            let _ = app.settings.save(&app.user_data_dir);
                            app.update_button_states();
                        }
                        ID_CHK_CLEAN_PKG => {
                            app.settings.auto_clean_packages = !app.settings.auto_clean_packages;
                            if !app.settings.auto_clean_packages {
                                app.settings.auto_clean_sessions = false;
                            }
                            let _ = app.settings.save(&app.user_data_dir);
                            app.update_button_states();
                        }
                        ID_CHK_CLEAN_SESS => {
                            if app.settings.auto_clean_packages {
                                app.settings.auto_clean_sessions = !app.settings.auto_clean_sessions;
                                let _ = app.settings.save(&app.user_data_dir);
                                app.update_button_states();
                            }
                        }
                        ID_GENERATE => app.start_generate(),
                        ID_LOGIN => {
                            let user = get_text(app.hwnd_username).trim().to_string();
                            let pass = get_text(app.hwnd_password);
                            if user.is_empty() || pass.is_empty() {
                                msg_warn(hwnd, "登录账号", "请输入用户名与密码。");
                                return;
                            }
                            let c = Arc::clone(&app.client);
                            let tx = app.tx.clone();
                            std::thread::spawn(move || {
                                let res = c.login(&user, &pass).map_err(|e| e.to_string());
                                let _ = tx.send(WorkerMsg::LoginResult(res));
                            });
                        }
                        ID_LOGOUT => {
                            let c = Arc::clone(&app.client);
                            let tx = app.tx.clone();
                            std::thread::spawn(move || {
                                let _ = c.logout();
                                let _ = tx.send(WorkerMsg::LogoutDone);
                            });
                        }
                        ID_SELECT_PACKAGES => {
                            for p in pick_yylogs_files(hwnd, "选择已有 .yylogs 上传包") {
                                if !app.packages.contains(&p) {
                                    app.packages.push(p);
                                }
                            }
                            app.refresh_packages_list();
                        }
                        ID_REMOVE_PACKAGE => {
                            let mut keep = Vec::new();
                            for (i, p) in app.packages.iter().enumerate() {
                                let sel = SendMessageW(app.hwnd_packages, LB_GETSEL, WPARAM(i), LPARAM(0)).0;
                                if sel <= 0 {
                                    keep.push(p.clone());
                                }
                            }
                            app.packages = keep;
                            app.refresh_packages_list();
                        }
                        ID_UPLOAD => app.start_upload(),
                        ID_STOP_UPLOAD => {
                            app.client.stop();
                            set_text(app.hwnd_upload_status, "正在停止上传并清理暂存…");
                        }
                        ID_REFRESH_TASKS => {
                            let c = Arc::clone(&app.client);
                            let tx = app.tx.clone();
                            std::thread::spawn(move || {
                                let _ = tx.send(WorkerMsg::TasksLoaded(
                                    c.tasks().map_err(|e| e.to_string()),
                                ));
                            });
                        }
                        ID_CANCEL_TASK => {
                            let sel = SendMessageW(app.hwnd_tasks, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                            if sel >= 0 && (sel as usize) < app.tasks.len() {
                                let tid = app.tasks[sel as usize].id.clone();
                                let c = Arc::clone(&app.client);
                                let tx = app.tx.clone();
                                std::thread::spawn(move || {
                                    if c.cancel_task(&tid).is_ok() {
                                        let _ = tx.send(WorkerMsg::TasksLoaded(
                                            c.tasks().map_err(|e| e.to_string()),
                                        ));
                                    }
                                });
                            }
                        }
                        ID_OPEN_REPORT => {
                            if let Some(ref url) = app.last_report_url {
                                shell_open_path_or_url(url);
                            }
                        }
                        ID_CHECK_UPDATE => {
                            let product_dir = app
                                .resources_root
                                .parent()
                                .unwrap_or(&app.resources_root)
                                .to_path_buf();
                            let ctx = InstallContext::resolve(product_dir, app.data_root.clone());
                            let chan = app.bundle.update_channel.clone();
                            let tx = app.tx.clone();
                            std::thread::spawn(move || {
                                let res = check_and_stage_update(&ctx, APP_VERSION, &chan)
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(WorkerMsg::UpdateCheck(res));
                            });
                        }
                        _ => {}
                    }
                }
            });
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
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

fn create_uploader_hwnd(
    bundle: Arc<AppConfigBundle>,
    resources_root: PathBuf,
    data_root: PathBuf,
    user_data_dir: PathBuf,
    source_root: PathBuf,
    output_dir: PathBuf,
    settings: UploaderSettings,
    client: Arc<UploadClient>,
) -> Result<HWND> {
    let hinst = unsafe { GetModuleHandleW(None)? };
    let cls = to_wide("YyslsUploaderDarkCls");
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
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1068,
            758,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .map_err(|e| anyhow!("CreateWindowExW uploader failed: {e}"))?;

        apply_dark_window_chrome(hwnd, COL_BG_HEADER);
        let dpi_scale = window_dpi_scale(hwnd);
        let sx = |v: i32| scale_px(v, dpi_scale);
        if (dpi_scale - 1.0).abs() > 0.02 {
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                sx(1068),
                sx(758),
                SWP_NOMOVE | SWP_NOZORDER,
            );
        }
        center_window_on_owner(hwnd, HWND::default());

        let gdi = DarkGdiResources::new(dpi_scale);
        let font_body_ptr = gdi.font_body.0 as usize;
        let font_small_ptr = gdi.font_small.0 as usize;

        let ctrl = |cls_s: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32, small: bool| -> HWND {
            let cw = to_wide(cls_s);
            let tw = to_wide(text);
            let c = CreateWindowExW(
                Default::default(),
                PCWSTR(cw.as_ptr()),
                PCWSTR(tw.as_ptr()),
                WINDOW_STYLE(style),
                sx(x),
                sx(y),
                sx(w),
                sx(h),
                hwnd,
                HMENU(id as _),
                hinst,
                None,
            )
            .unwrap_or_default();
            SendMessageW(
                c,
                WM_SETFONT,
                WPARAM(if small { font_small_ptr } else { font_body_ptr }),
                LPARAM(1),
            );
            c
        };

        let base = WS_CHILD.0 | WS_VISIBLE.0;
        let btn = base | BS_OWNERDRAW as u32 | WS_TABSTOP.0;

        // Top header update button
        let hwnd_update_btn = ctrl("BUTTON", "检查更新", btn, 938, 14, 96, 28, ID_CHECK_UPDATE, true);

        // Card 01: Sessions & Fights
        ctrl("BUTTON", "刷新列表", btn, 434, 76, 76, 26, ID_REFRESH_SESSIONS, true);
        ctrl("BUTTON", "更换目录", btn, 516, 76, 80, 26, ID_CHANGE_SOURCE, true);
        let hwnd_sessions = ctrl(
            "LISTBOX",
            "",
            base | WS_VSCROLL.0 | LBS_NOTIFY as u32 | LBS_OWNERDRAWFIXED as u32 | LBS_HASSTRINGS as u32,
            34,
            144,
            562,
            128,
            ID_SESSIONS_LIST,
            false,
        );
        apply_dark_control_theme(hwnd_sessions, "DarkMode_Explorer");
        SendMessageW(hwnd_sessions, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(sx(30) as isize));

        ctrl("BUTTON", "全选场次", btn, 434, 281, 76, 24, ID_SELECT_ALL_FIGHTS, true);
        ctrl("BUTTON", "清空勾选", btn, 516, 281, 80, 24, ID_CLEAR_FIGHTS, true);
        let hwnd_fights = ctrl(
            "LISTBOX",
            "",
            base
                | WS_VSCROLL.0
                | LBS_MULTIPLESEL as u32
                | LBS_EXTENDEDSEL as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            34,
            312,
            562,
            118,
            ID_FIGHTS_LIST,
            false,
        );
        apply_dark_control_theme(hwnd_fights, "DarkMode_Explorer");
        SendMessageW(hwnd_fights, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(sx(30) as isize));

        // Card 02: Generate
        ctrl("BUTTON", "更换目录", btn, 412, 466, 82, 26, ID_CHANGE_DEST, true);
        ctrl("BUTTON", "打开文件夹 ↗", btn, 500, 466, 96, 26, ID_OPEN_DEST, true);
        let hwnd_chk_local_pre = ctrl("BUTTON", "", btn, 32, 532, 560, 22, ID_CHK_LOCAL_PREPARSE, true);
        let hwnd_gen_btn = ctrl("BUTTON", "生成所选压缩包 →", btn, 32, 560, 190, 30, ID_GENERATE, false);
        let hwnd_status_log = ctrl(
            "EDIT",
            "勾选上方会话与战斗场次后，点击「生成所选压缩包 →」。",
            base | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_READONLY as u32,
            36,
            602,
            556,
            84,
            0,
            true,
        );
        apply_dark_control_theme(hwnd_status_log, "DarkMode_Explorer");

        // Card 03: Right column Sync & Upload
        let rx = 628;
        let hwnd_logout_btn = ctrl("BUTTON", "退出", btn, rx + 332, 118, 60, 24, ID_LOGOUT, true);
        let hwnd_username = ctrl(
            "EDIT",
            "",
            base | ES_AUTOHSCROLL as u32 | WS_TABSTOP.0,
            rx + 34,
            160,
            164,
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
            rx + 222,
            160,
            162,
            18,
            ID_PASSWORD,
            false,
        );
        apply_dark_control_theme(hwnd_password, "DarkMode_Explorer");
        set_edit_placeholder(hwnd_password, "登录密码");

        let hwnd_login_btn = ctrl("BUTTON", "登录账号", btn, rx + 26, 188, 366, 26, ID_LOGIN, false);

        ctrl("BUTTON", "选择已有包 +", btn, rx + 236, 229, 98, 24, ID_SELECT_PACKAGES, true);
        ctrl("BUTTON", "移除", btn, rx + 340, 229, 64, 24, ID_REMOVE_PACKAGE, true);
        let hwnd_packages = ctrl(
            "LISTBOX",
            "",
            base
                | WS_VSCROLL.0
                | LBS_MULTIPLESEL as u32
                | LBS_EXTENDEDSEL as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            rx + 16,
            260,
            386,
            90,
            ID_PACKAGES_LIST,
            false,
        );
        apply_dark_control_theme(hwnd_packages, "DarkMode_Explorer");
        SendMessageW(hwnd_packages, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(sx(26) as isize));

        let hwnd_chk_up_pre = ctrl("BUTTON", "", btn, rx + 24, 368, 372, 22, ID_CHK_UPLOAD_PREPARSE, true);
        let hwnd_chk_clean_pkg = ctrl("BUTTON", "", btn, rx + 24, 392, 372, 22, ID_CHK_CLEAN_PKG, true);
        let hwnd_chk_clean_sess = ctrl("BUTTON", "", btn, rx + 40, 416, 356, 22, ID_CHK_CLEAN_SESS, true);

        let hwnd_upload_btn = ctrl("BUTTON", "上传所选包 ↑", btn, rx + 14, 452, 136, 32, ID_UPLOAD, false);
        let hwnd_stop_btn = ctrl("BUTTON", "停止上传", btn, rx + 158, 452, 102, 32, ID_STOP_UPLOAD, false);
        let hwnd_open_report_btn = ctrl("BUTTON", "打开报告网页 ↗", btn, rx + 268, 452, 136, 32, ID_OPEN_REPORT, false);

        let hwnd_upload_status = ctrl(
            "EDIT",
            "登录后手动上传。断线后可重新选择同一个包断点续传。",
            base | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_READONLY as u32,
            rx + 18,
            497,
            380,
            74,
            0,
            true,
        );
        apply_dark_control_theme(hwnd_upload_status, "DarkMode_Explorer");

        ctrl("BUTTON", "刷新", btn, rx + 266, 581, 56, 24, ID_REFRESH_TASKS, true);
        ctrl("BUTTON", "取消任务", btn, rx + 328, 581, 76, 24, ID_CANCEL_TASK, true);
        let hwnd_tasks = ctrl(
            "LISTBOX",
            "",
            base | WS_VSCROLL.0 | LBS_NOTIFY as u32 | LBS_OWNERDRAWFIXED as u32 | LBS_HASSTRINGS as u32,
            rx + 16,
            612,
            386,
            76,
            ID_TASKS_LIST,
            true,
        );
        apply_dark_control_theme(hwnd_tasks, "DarkMode_Explorer");
        SendMessageW(hwnd_tasks, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(sx(26) as isize));

        let (tx, rx_chan) = unbounded();
        let st = UploaderState {
            bundle,
            resources_root,
            data_root,
            user_data_dir,
            source_root,
            output_dir,
            settings,
            sessions: Vec::new(),
            current_session_idx: None,
            session_battles: HashMap::new(),
            selected_fight_paths: HashMap::new(),
            packages: Vec::new(),
            tasks: Vec::new(),
            client,
            tx,
            rx: rx_chan,
            busy_generate: false,
            busy_upload: false,
            dpi_scale,
            gdi,
            account_text: "燕云 LOGS 账号 · 未登录".into(),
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

pub fn run_uploader_app(resources_root: PathBuf, data_root: PathBuf) -> Result<()> {
    fs::create_dir_all(&data_root)?;
    let bundle = Arc::new(AppConfigBundle::load(&resources_root)?);
    let user_data_dir = data_root.join("uploader");
    fs::create_dir_all(&user_data_dir)?;

    let product_dir = resources_root
        .parent()
        .unwrap_or(&resources_root)
        .to_path_buf();
    let install_ctx = InstallContext::resolve(product_dir.clone(), data_root.clone());
    register_process_pid(&install_ctx.updates_root, "uploader");

    let source_root = resolve_capture_root(&data_root);
    let output_dir = product_dir.clone();
    let settings = UploaderSettings::load(&user_data_dir);
    let upload_cfg = UploadClientConfig {
        schema_version: bundle.upload_client.schema_version,
        origin: bundle.upload_client.origin.clone(),
        concurrency: bundle.upload_client.concurrency,
        attempts: bundle.upload_client.attempts,
        request_timeout_ms: bundle.upload_client.request_timeout_ms as i32,
        poll_ms: bundle.upload_client.poll_ms,
    };
    let client = Arc::new(UploadClient::new(
        upload_cfg,
        UploadFormatLimits::default(),
        user_data_dir.join("upload-state.json"),
    ));

    let hwnd = create_uploader_hwnd(
        bundle,
        resources_root,
        data_root,
        user_data_dir,
        source_root,
        output_dir,
        settings,
        client,
    )?;

    UP_APP.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.refresh_sessions();
            st.update_button_states();
        }
    });

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        SetTimer(hwnd, TIMER_UPLOADER_POLL, 150, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    UP_APP.with(|cell| {
        let _ = cell.borrow_mut().take();
    });
    unregister_process_pid(&install_ctx.updates_root, "uploader");
    Ok(())
}

/// Renders a real painted snapshot of the dark Uploader workbench to a PNG for visual CI inspection.
pub fn render_uploader_preview_png(resources_root: &Path, out_path: &Path) -> Result<()> {
    let bundle = Arc::new(AppConfigBundle::load(resources_root)?);
    let tmp = std::env::temp_dir().join(format!("yysls-up-preview-{}", std::process::id()));
    let _ = fs::create_dir_all(&tmp);
    let mut settings = UploaderSettings::default();
    settings.local_preparse = true;
    settings.upload_preparse = true;
    settings.auto_clean_packages = true;
    let client = Arc::new(UploadClient::new(
        UploadClientConfig {
            schema_version: 1,
            origin: bundle.upload_client.origin.clone(),
            concurrency: 2,
            attempts: 2,
            request_timeout_ms: 5000,
            poll_ms: 1000,
        },
        UploadFormatLimits::default(),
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
    )?;

    UP_APP.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.sessions = vec![
                ScannedSession {
                    id: "2026-12-28T19-30-00-000Z-8120".into(),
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
            let sid = st.sessions[0].id.clone();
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
            unsafe {
                for s in &st.sessions {
                    let w = to_wide(&s.id);
                    SendMessageW(st.hwnd_sessions, LB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
                }
                SendMessageW(st.hwnd_sessions, windows::Win32::UI::WindowsAndMessaging::LB_SETCURSEL, WPARAM(0), LPARAM(0));
            }
            st.redraw_fights_list(&sid);
            st.packages.push(PathBuf::from(r"D:\yylogs123\exports\2026-12-28T19-30-00.parsed.yylogs"));
            st.refresh_packages_list();
            st.update_button_states();
        }
    });

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(hwnd);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let res = capture_hwnd_to_png(hwnd, out_path);
    unsafe {
        let _ = DestroyWindow(hwnd);
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    UP_APP.with(|cell| {
        let _ = cell.borrow_mut().take();
    });
    let _ = fs::remove_dir_all(&tmp);
    res
}

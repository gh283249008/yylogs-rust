use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateFontW, GetStockObject, DEFAULT_GUI_FONT, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, LoadCursorW, PostQuitMessage, RegisterClassW,
    SendMessageW, SetTimer, SetWindowTextW, ShowWindow, TranslateMessage, BM_GETCHECK,
    BM_SETCHECK, BS_AUTOCHECKBOX, CW_USEDEFAULT, ES_AUTOHSCROLL, ES_MULTILINE, ES_PASSWORD,
    ES_READONLY, HMENU, IDC_ARROW, LBS_EXTENDEDSEL, LBS_MULTIPLESEL, LBS_NOTIFY, LB_ADDSTRING,
    LB_GETCOUNT, LB_GETCURSEL, LB_GETSEL, LB_RESETCONTENT, LB_SETSEL, MSG, SW_SHOW, WINDOW_STYLE,
    WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_SETFONT, WM_TIMER, WNDCLASSW, WS_BORDER,
    WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    WS_VSCROLL,
};

use yysls_config::{AppConfigBundle, APP_VERSION};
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
    hwnd_main: HWND,
    hwnd_source_lbl: HWND,
    hwnd_sessions: HWND,
    hwnd_fights: HWND,
    hwnd_dest_lbl: HWND,
    hwnd_chk_local_pre: HWND,
    hwnd_gen_btn: HWND,
    hwnd_status_log: HWND,
    hwnd_account_lbl: HWND,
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

fn is_checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == 1 }
}

fn set_checked(hwnd: HWND, checked: bool) {
    unsafe {
        SendMessageW(hwnd, BM_SETCHECK, WPARAM(if checked { 1 } else { 0 }), LPARAM(0));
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
    fn refresh_sessions(&mut self) {
        self.sessions = scan_sessions(&self.source_root, &self.bundle.schema_profiles);
        self.current_session_idx = None;
        unsafe {
            SendMessageW(self.hwnd_sessions, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            SendMessageW(self.hwnd_fights, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for s in &self.sessions {
                let battles = s
                    .battle_count
                    .map(|n| format!("{n} 场"))
                    .unwrap_or_else(|| "待恢复".into());
                let tag = if s.interrupted { " [采集中/未结束]" } else { "" };
                let label = format!(
                    "{} {} · {} · {}{}",
                    s.date,
                    s.time,
                    battles,
                    format_size(s.raw_bytes),
                    tag
                );
                let w = to_wide(&label);
                SendMessageW(
                    self.hwnd_sessions,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w.as_ptr() as isize),
                );
            }
        }
        set_text(
            self.hwnd_source_lbl,
            &format!("记录来源：{}（共 {} 个会话）", self.source_root.display(), self.sessions.len()),
        );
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
                let res_lbl = if b.result == "kill" { "击杀" } else { "团灭" };
                let label = format!(
                    "#{} {} · {} · {:.0}秒 · 伤害 {:.0}",
                    b.index, b.name, res_lbl, b.duration_sec, b.total_damage
                );
                let w = to_wide(&label);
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
                let size = fs::metadata(p).map(|m| format_size(m.len())).unwrap_or_default();
                let w = to_wide(&format!("{name}  ({size})"));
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
                let w = to_wide(&format!("{} · {} ({})", t.id, t.status, t.mode.as_deref().unwrap_or("raw")));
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
        let local_preparse = is_checked(self.hwnd_chk_local_pre);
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
                            let tmp = pkg.with_extension(format!("preparse-{}.parsed.yylogs", std::process::id()));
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

unsafe extern "system" fn uploader_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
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
                                    set_text(app.hwnd_account_lbl, &format!("已登录：{name}"));
                                    set_text(app.hwnd_password, "");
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
                                set_text(app.hwnd_account_lbl, "未登录");
                                app.tasks.clear();
                                app.refresh_tasks_list();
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
                                    set_text(app.hwnd_update_btn, &format!("重启更新 v{v}"));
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
            UP_APP.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    if id == ID_SESSIONS_LIST && code == 1 {
                        // LBN_SELCHANGE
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
                                set_text(
                                    app.hwnd_dest_lbl,
                                    &format!("保存到：{}", app.output_dir.display()),
                                );
                            }
                        }
                        ID_OPEN_DEST => {
                            let _ = fs::create_dir_all(&app.output_dir);
                            shell_open_path_or_url(&app.output_dir.to_string_lossy());
                        }
                        ID_CHK_LOCAL_PREPARSE
                        | ID_CHK_UPLOAD_PREPARSE
                        | ID_CHK_CLEAN_PKG
                        | ID_CHK_CLEAN_SESS => {
                            app.settings.local_preparse = is_checked(app.hwnd_chk_local_pre);
                            app.settings.upload_preparse = is_checked(app.hwnd_chk_up_pre);
                            app.settings.auto_clean_packages = is_checked(app.hwnd_chk_clean_pkg);
                            app.settings.auto_clean_sessions =
                                app.settings.auto_clean_packages && is_checked(app.hwnd_chk_clean_sess);
                            set_checked(app.hwnd_chk_clean_sess, app.settings.auto_clean_sessions);
                            let _ = app.settings.save(&app.user_data_dir);
                            app.update_button_states();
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

    let hinst = unsafe { GetModuleHandleW(None)? };
    let cls = to_wide("YyslsUploaderMainCls");
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(uploader_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(16 as _),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let title = to_wide(&format!("燕云 LOGS 上传工作台 v{APP_VERSION}（纯原生 Rust）"));
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(cls.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1060,
            720,
            HWND::default(),
            None,
            hinst,
            None,
        )
        .map_err(|e| anyhow!("CreateWindowExW uploader failed: {e}"))?;

        let dpi_scale = window_dpi_scale(hwnd);
        let sx = |v: i32| scale_px(v, dpi_scale);
        if (dpi_scale - 1.0).abs() > 0.02 {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                sx(1060),
                sx(720),
                windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                    | windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            );
        }

        let font_name = to_wide("Microsoft YaHei UI");
        let hfont = CreateFontW(
            -sx(13),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            0,
            PCWSTR(font_name.as_ptr()),
        );
        let font_ptr = if hfont.is_invalid() {
            GetStockObject(DEFAULT_GUI_FONT).0 as usize
        } else {
            hfont.0 as usize
        };

        let ctrl = |cls_s: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32| -> HWND {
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
            SendMessageW(c, WM_SETFONT, WPARAM(font_ptr), LPARAM(1));
            c
        };

        let base = WS_CHILD.0 | WS_VISIBLE.0;

        // Top header bar
        ctrl(
            "STATIC",
            "燕云 LOGS 记录工作台 · 场次自选 · 本地预解析 · 分片断点续传 · Ed25519 增量更新",
            base,
            16,
            12,
            740,
            22,
            0,
        );
        let hwnd_update_btn = ctrl(
            "BUTTON",
            "检查更新",
            base | WS_TABSTOP.0,
            920,
            8,
            110,
            26,
            ID_CHECK_UPDATE,
        );

        // Left column: 01 Sessions & Fights + 02 Generate Package
        ctrl("STATIC", "01 选择战斗记录与场次", base, 16, 44, 220, 20, 0);
        ctrl("BUTTON", "刷新列表", base | WS_TABSTOP.0, 420, 40, 80, 24, ID_REFRESH_SESSIONS);
        ctrl("BUTTON", "更换目录", base | WS_TABSTOP.0, 508, 40, 80, 24, ID_CHANGE_SOURCE);
        let hwnd_source_lbl = ctrl(
            "STATIC",
            &format!("记录来源：{}", source_root.display()),
            base,
            16,
            68,
            572,
            20,
            0,
        );
        let hwnd_sessions = ctrl(
            "LISTBOX",
            "",
            base | WS_BORDER.0 | WS_VSCROLL.0 | LBS_NOTIFY as u32,
            16,
            92,
            572,
            165,
            ID_SESSIONS_LIST,
        );
        ctrl("STATIC", "会话内战斗场次（可多选精确勾选单场战斗）：", base, 16, 264, 340, 20, 0);
        ctrl("BUTTON", "全选场次", base | WS_TABSTOP.0, 420, 260, 80, 24, ID_SELECT_ALL_FIGHTS);
        ctrl("BUTTON", "清空勾选", base | WS_TABSTOP.0, 508, 260, 80, 24, ID_CLEAR_FIGHTS);
        let hwnd_fights = ctrl(
            "LISTBOX",
            "",
            base | WS_BORDER.0 | WS_VSCROLL.0 | LBS_MULTIPLESEL as u32 | LBS_EXTENDEDSEL as u32,
            16,
            288,
            572,
            135,
            ID_FIGHTS_LIST,
        );

        // 02 Generate
        ctrl("STATIC", "02 生成上传包", base, 16, 434, 180, 20, 0);
        ctrl("BUTTON", "更换输出目录", base | WS_TABSTOP.0, 390, 430, 100, 24, ID_CHANGE_DEST);
        ctrl("BUTTON", "打开文件夹", base | WS_TABSTOP.0, 498, 430, 90, 24, ID_OPEN_DEST);
        let hwnd_dest_lbl = ctrl(
            "STATIC",
            &format!("保存到：{}", output_dir.display()),
            base,
            16,
            458,
            572,
            20,
            0,
        );
        let hwnd_chk_local_pre = ctrl(
            "BUTTON",
            "先在本地预解析为轻量报告包（推荐大文件，体积通常缩小 90% 以上）",
            base | BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
            16,
            482,
            572,
            22,
            ID_CHK_LOCAL_PREPARSE,
        );
        set_checked(hwnd_chk_local_pre, settings.local_preparse);
        let hwnd_gen_btn = ctrl(
            "BUTTON",
            "生成所选压缩包 →",
            base | WS_TABSTOP.0,
            16,
            512,
            210,
            32,
            ID_GENERATE,
        );
        let hwnd_status_log = ctrl(
            "EDIT",
            "勾选上方会话与战斗场次后，点击「生成所选压缩包」。",
            base | WS_BORDER.0 | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_READONLY as u32,
            16,
            552,
            572,
            116,
            0,
        );

        // Right column: 03 Sync & Upload
        let rx = 612;
        ctrl("STATIC", "03 同步到报告库 (yylogs.dreemurr.net)", base, rx, 44, 340, 20, 0);
        let hwnd_account_lbl = ctrl("STATIC", "未登录（密码不保存在本机）", base, rx, 68, 320, 20, 0);
        let hwnd_logout_btn = ctrl("BUTTON", "退出登录", base | WS_TABSTOP.0, rx + 334, 64, 84, 24, ID_LOGOUT);
        ctrl("STATIC", "用户名：", base, rx, 98, 60, 20, 0);
        let hwnd_username = ctrl(
            "EDIT",
            "",
            base | WS_BORDER.0 | ES_AUTOHSCROLL as u32 | WS_TABSTOP.0,
            rx + 62,
            95,
            140,
            24,
            ID_USERNAME,
        );
        ctrl("STATIC", "密码：", base, rx + 210, 98, 46, 20, 0);
        let hwnd_password = ctrl(
            "EDIT",
            "",
            base | WS_BORDER.0 | ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32 | WS_TABSTOP.0,
            rx + 258,
            95,
            160,
            24,
            ID_PASSWORD,
        );
        let hwnd_login_btn = ctrl("BUTTON", "登录账号", base | WS_TABSTOP.0, rx, 126, 418, 28, ID_LOGIN);

        ctrl("STATIC", "待上传文件队列：", base, rx, 166, 160, 20, 0);
        ctrl("BUTTON", "选择已有包 ＋", base | WS_TABSTOP.0, rx + 216, 162, 110, 24, ID_SELECT_PACKAGES);
        ctrl("BUTTON", "移除所选", base | WS_TABSTOP.0, rx + 332, 162, 86, 24, ID_REMOVE_PACKAGE);
        let hwnd_packages = ctrl(
            "LISTBOX",
            "",
            base | WS_BORDER.0 | WS_VSCROLL.0 | LBS_MULTIPLESEL as u32 | LBS_EXTENDEDSEL as u32,
            rx,
            190,
            418,
            115,
            ID_PACKAGES_LIST,
        );

        let hwnd_chk_up_pre = ctrl(
            "BUTTON",
            "对未预解析的原始包先本地预解析再上传",
            base | BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
            rx,
            312,
            418,
            22,
            ID_CHK_UPLOAD_PREPARSE,
        );
        set_checked(hwnd_chk_up_pre, settings.upload_preparse);

        let hwnd_chk_clean_pkg = ctrl(
            "BUTTON",
            "上传完成后自动删除本地上传包 (.yylogs)",
            base | BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
            rx,
            336,
            418,
            22,
            ID_CHK_CLEAN_PKG,
        );
        set_checked(hwnd_chk_clean_pkg, settings.auto_clean_packages);

        let hwnd_chk_clean_sess = ctrl(
            "BUTTON",
            "整段会话上传后同时清理原始记录（采集中自动保护）",
            base | BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
            rx + 16,
            360,
            402,
            22,
            ID_CHK_CLEAN_SESS,
        );
        set_checked(hwnd_chk_clean_sess, settings.auto_clean_sessions);

        let hwnd_upload_btn = ctrl("BUTTON", "上传所选包 ↑", base | WS_TABSTOP.0, rx, 390, 146, 32, ID_UPLOAD);
        let hwnd_stop_btn = ctrl("BUTTON", "停止上传", base | WS_TABSTOP.0, rx + 154, 390, 114, 32, ID_STOP_UPLOAD);
        let hwnd_open_report_btn = ctrl("BUTTON", "打开报告网页 ↗", base | WS_TABSTOP.0, rx + 276, 390, 142, 32, ID_OPEN_REPORT);

        let hwnd_upload_status = ctrl(
            "EDIT",
            "登录后手动上传。断线后可重新选择同一个包断点续传。",
            base | WS_BORDER.0 | WS_VSCROLL.0 | ES_MULTILINE as u32 | ES_READONLY as u32,
            rx,
            430,
            418,
            105,
            0,
        );

        ctrl("STATIC", "账号上传任务：", base, rx, 544, 140, 20, 0);
        ctrl("BUTTON", "刷新任务", base | WS_TABSTOP.0, rx + 244, 540, 82, 24, ID_REFRESH_TASKS);
        ctrl("BUTTON", "取消任务", base | WS_TABSTOP.0, rx + 334, 540, 84, 24, ID_CANCEL_TASK);
        let hwnd_tasks = ctrl(
            "LISTBOX",
            "",
            base | WS_BORDER.0 | WS_VSCROLL.0 | LBS_NOTIFY as u32,
            rx,
            568,
            418,
            100,
            ID_TASKS_LIST,
        );

        let (tx, rx_chan) = unbounded();
        let mut st = UploaderState {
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
            hwnd_main: hwnd,
            hwnd_source_lbl,
            hwnd_sessions,
            hwnd_fights,
            hwnd_dest_lbl,
            hwnd_chk_local_pre,
            hwnd_gen_btn,
            hwnd_status_log,
            hwnd_account_lbl,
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
        st.refresh_sessions();
        st.update_button_states();

        UP_APP.with(|cell| {
            *cell.borrow_mut() = Some(st);
        });

        let _ = ShowWindow(hwnd, SW_SHOW);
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

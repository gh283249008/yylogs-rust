use std::cell::RefCell;
use std::path::PathBuf;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateFontW, GetStockObject, DEFAULT_GUI_FONT, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, LoadCursorW, PostQuitMessage, RegisterClassW,
    SendMessageW, SetWindowTextW, ShowWindow, TranslateMessage, BM_GETCHECK, CB_ADDSTRING,
    CB_GETCURSEL, CB_SETCURSEL, CBS_DROPDOWNLIST, CW_USEDEFAULT, EN_CHANGE, ES_AUTOHSCROLL,
    IDC_ARROW, LBS_NOTIFY, LB_ADDSTRING, LB_DELETESTRING, LB_GETCURSEL, LB_RESETCONTENT, MSG,
    SW_SHOW, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION,
    WS_CHILD, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use yysls_domain::buff_monitor::MonitorSelectionItem;

use crate::window_util::{msg_warn, pick_folder, scale_px, to_wide, window_dpi_scale};

#[derive(Debug, Clone)]
pub struct BuffCatalogEntry {
    pub key: String,
    pub name: String,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BuffSettingsInput {
    pub catalog: Vec<BuffCatalogEntry>,
    pub selection: Vec<MonitorSelectionItem>,
    pub subjects: Vec<(String, String)>, // (actorHash, displayName)
    pub current_subject: Option<String>,
    pub capture_folder: PathBuf,
}

#[derive(Debug, Clone)]
pub struct BuffSettingsResult {
    pub selection: Vec<MonitorSelectionItem>,
    pub subject: Option<String>,
    pub new_capture_folder: Option<PathBuf>,
}

struct DialogState {
    catalog: Vec<BuffCatalogEntry>,
    subjects: Vec<(String, String)>,
    draft: Vec<MonitorSelectionItem>,
    suggestions: Vec<String>,
    new_folder: Option<PathBuf>,
    saved: bool,
    chosen_subject: Option<String>,
    hwnd_subject: HWND,
    hwnd_scope: HWND,
    hwnd_search: HWND,
    hwnd_suggest: HWND,
    hwnd_choices: HWND,
    hwnd_folder_btn: HWND,
}

thread_local! {
    static ACTIVE_STATE: RefCell<Option<DialogState>> = const { RefCell::new(None) };
}

const ID_SUBJECT: i32 = 101;
const ID_SCOPE: i32 = 102;
const ID_SEARCH: i32 = 103;
const ID_ADD: i32 = 104;
const ID_SUGGEST: i32 = 105;
const ID_CHOICES: i32 = 106;
const ID_TOGGLE_SCOPE: i32 = 107;
const ID_REMOVE: i32 = 108;
const ID_FOLDER: i32 = 109;
const ID_SAVE: i32 = 110;
const ID_CANCEL: i32 = 111;

fn get_edit_text(hwnd: HWND) -> String {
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

fn format_item_label(catalog: &[BuffCatalogEntry], item: &MonitorSelectionItem) -> String {
    let scope = if item.target == "boss" {
        "[Boss Debuff] "
    } else {
        "[自身 Buff] "
    };
    if let Some(entry) = catalog
        .iter()
        .find(|e| e.key == item.key || e.ids.iter().any(|id| id == &item.key))
    {
        if entry.ids.len() > 1 {
            format!("{scope}{}（全部 {} 个 ID）", entry.name, entry.ids.len())
        } else {
            format!("{scope}{} · {}", entry.name, entry.ids.first().map(String::as_str).unwrap_or(&entry.key))
        }
    } else {
        format!("{scope}ID {}", item.key)
    }
}

fn refresh_choices_list(st: &DialogState) {
    unsafe {
        SendMessageW(st.hwnd_choices, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
        for item in &st.draft {
            let w = to_wide(&format_item_label(&st.catalog, item));
            SendMessageW(
                st.hwnd_choices,
                LB_ADDSTRING,
                WPARAM(0),
                LPARAM(w.as_ptr() as isize),
            );
        }
    }
}

fn refresh_suggestions(st: &mut DialogState) {
    let q = get_edit_text(st.hwnd_search).trim().to_string();
    st.suggestions.clear();
    unsafe {
        SendMessageW(st.hwnd_suggest, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
    }
    if q.is_empty() {
        return;
    }
    let numeric = q.bytes().all(|b| b.is_ascii_digit());
    let mut added = 0usize;
    for entry in &st.catalog {
        let matches = entry.name.contains(&q)
            || (numeric && entry.ids.iter().any(|id| id.starts_with(&q)));
        if matches {
            st.suggestions.push(entry.key.clone());
            let label = if entry.ids.len() > 1 {
                format!("{}（{} 个 ID）", entry.name, entry.ids.len())
            } else {
                format!(
                    "{} · {}",
                    entry.name,
                    entry.ids.first().map(String::as_str).unwrap_or(&entry.key)
                )
            };
            let w = to_wide(&label);
            unsafe {
                SendMessageW(
                    st.hwnd_suggest,
                    LB_ADDSTRING,
                    WPARAM(0),
                    LPARAM(w.as_ptr() as isize),
                );
            }
            added += 1;
            if added >= 30 {
                break;
            }
        }
    }
}

unsafe extern "system" fn settings_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            if id == ID_SEARCH && code == EN_CHANGE {
                ACTIVE_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        refresh_suggestions(st);
                    }
                });
                return LRESULT(0);
            }
            if id == ID_SUGGEST && code == 2 {
                ACTIVE_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        let idx = SendMessageW(st.hwnd_suggest, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        if idx >= 0 && (idx as usize) < st.suggestions.len() {
                            let key = st.suggestions[idx as usize].clone();
                            let scope_idx = SendMessageW(st.hwnd_scope, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                            let target = if scope_idx == 1 { "boss" } else { "self" }.to_string();
                            if !st.draft.iter().any(|x| x.key == key && x.target == target) {
                                st.draft.push(MonitorSelectionItem { key, target });
                                refresh_choices_list(st);
                            }
                        }
                    }
                });
                return LRESULT(0);
            }
            match id {
                ID_ADD => {
                    let mut warn_msg = None;
                    ACTIVE_STATE.with(|cell| {
                        if let Some(st) = cell.borrow_mut().as_mut() {
                            let q = get_edit_text(st.hwnd_search).trim().to_string();
                            let sidx = SendMessageW(st.hwnd_suggest, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                            let raw_key = if sidx >= 0 && (sidx as usize) < st.suggestions.len() {
                                Some(st.suggestions[sidx as usize].clone())
                            } else if !q.is_empty() && q.bytes().all(|b| b.is_ascii_digit()) {
                                Some(
                                    st.catalog
                                        .iter()
                                        .find(|e| e.ids.iter().any(|i| i == &q) || e.key == q)
                                        .map(|e| e.key.clone())
                                        .unwrap_or(q),
                                )
                            } else {
                                st.catalog
                                    .iter()
                                    .find(|e| e.name == q)
                                    .map(|e| e.key.clone())
                            };
                            if let Some(key) = raw_key {
                                let scope_idx = SendMessageW(st.hwnd_scope, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                                let target = if scope_idx == 1 { "boss" } else { "self" }.to_string();
                                if st.draft.iter().any(|x| x.key == key && x.target == target) {
                                    warn_msg = Some("该状态已在监控列表中");
                                } else {
                                    st.draft.push(MonitorSelectionItem { key, target });
                                    refresh_choices_list(st);
                                    let empty = to_wide("");
                                    let _ = SetWindowTextW(st.hwnd_search, PCWSTR(empty.as_ptr()));
                                    refresh_suggestions(st);
                                }
                            } else {
                                warn_msg = Some("请在匹配列表中选择一项，或输入纯数字状态 ID。");
                            }
                        }
                    });
                    if let Some(m) = warn_msg {
                        msg_warn(hwnd, "Buff 设置", m);
                    }
                    return LRESULT(0);
                }
                ID_TOGGLE_SCOPE => {
                    ACTIVE_STATE.with(|cell| {
                        if let Some(st) = cell.borrow_mut().as_mut() {
                            let idx = SendMessageW(st.hwnd_choices, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                            if idx >= 0 && (idx as usize) < st.draft.len() {
                                let i = idx as usize;
                                let next_target = if st.draft[i].target == "boss" {
                                    "self"
                                } else {
                                    "boss"
                                };
                                let key = st.draft[i].key.clone();
                                if !st.draft.iter().any(|x| x.key == key && x.target == next_target) {
                                    st.draft[i].target = next_target.to_string();
                                    refresh_choices_list(st);
                                }
                            }
                        }
                    });
                    return LRESULT(0);
                }
                ID_REMOVE => {
                    ACTIVE_STATE.with(|cell| {
                        if let Some(st) = cell.borrow_mut().as_mut() {
                            let idx = SendMessageW(st.hwnd_choices, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                            if idx >= 0 && (idx as usize) < st.draft.len() {
                                st.draft.remove(idx as usize);
                                SendMessageW(st.hwnd_choices, LB_DELETESTRING, WPARAM(idx as usize), LPARAM(0));
                            }
                        }
                    });
                    return LRESULT(0);
                }
                ID_FOLDER => {
                    if let Some(dir) = pick_folder(hwnd, "选择今后保存采集记录的目录") {
                        ACTIVE_STATE.with(|cell| {
                            if let Some(st) = cell.borrow_mut().as_mut() {
                                let lbl = to_wide(&format!("记录目录：{}", dir.display()));
                                let _ = SetWindowTextW(st.hwnd_folder_btn, PCWSTR(lbl.as_ptr()));
                                st.new_folder = Some(dir);
                            }
                        });
                    }
                    return LRESULT(0);
                }
                ID_SAVE => {
                    ACTIVE_STATE.with(|cell| {
                        if let Some(st) = cell.borrow_mut().as_mut() {
                            let sidx = SendMessageW(st.hwnd_subject, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                            st.chosen_subject = if sidx > 0 && (sidx as usize) <= st.subjects.len() {
                                Some(st.subjects[(sidx - 1) as usize].0.clone())
                            } else {
                                None
                            };
                            st.saved = true;
                        }
                    });
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                ID_CANCEL => {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                _ => {}
            }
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
    let _ = BM_GETCHECK;
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Opens a native Win32 modal dialog for Buff Monitor settings (Chinese IME supported natively).
pub fn open_buff_settings_dialog(
    owner: HWND,
    input: BuffSettingsInput,
) -> Option<BuffSettingsResult> {
    let class_name = to_wide("YyslsBuffSettingsDlg");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(settings_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(16 as _), // COLOR_BTNFACE + 1
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let title = to_wide("自选 Buff / Debuff 与记录目录设置");
        let init_scale = window_dpi_scale(owner);
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale_px(520, init_scale),
            scale_px(490, init_scale),
            owner,
            None,
            hinst,
            None,
        )
        .ok()?;
        let dpi_scale = window_dpi_scale(hwnd);
        let sx = |v: i32| scale_px(v, dpi_scale);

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
        let font_lparam = LPARAM(if hfont.is_invalid() {
            GetStockObject(DEFAULT_GUI_FONT).0 as isize
        } else {
            hfont.0 as isize
        });

        let make_ctrl = |cls: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32| -> HWND {
            let cw = to_wide(cls);
            let tw = to_wide(text);
            let c = CreateWindowExW(
                Default::default(),
                PCWSTR(cw.as_ptr()),
                PCWSTR(tw.as_ptr()),
                windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(style),
                sx(x),
                sx(y),
                sx(w),
                sx(h),
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::HMENU(id as _),
                hinst,
                None,
            )
            .unwrap_or_default();
            SendMessageW(c, WM_SETFONT, WPARAM(font_lparam.0 as usize), LPARAM(1));
            c
        };

        let ws_base = WS_CHILD.0 | WS_VISIBLE.0;
        make_ctrl("STATIC", "本人角色（仅本次采集有效）：", ws_base, 14, 14, 210, 20, 0);
        let hwnd_subject = make_ctrl(
            "COMBOBOX",
            "",
            ws_base | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | WS_TABSTOP.0,
            224,
            10,
            268,
            180,
            ID_SUBJECT,
        );
        let auto_w = to_wide("自动识别");
        SendMessageW(hwnd_subject, CB_ADDSTRING, WPARAM(0), LPARAM(auto_w.as_ptr() as isize));
        let mut sel_sub = 0usize;
        for (i, (id, name)) in input.subjects.iter().enumerate() {
            let short = if id.len() > 6 { &id[id.len() - 6..] } else { id.as_str() };
            let lbl = to_wide(&format!("{name} · {short}"));
            SendMessageW(hwnd_subject, CB_ADDSTRING, WPARAM(0), LPARAM(lbl.as_ptr() as isize));
            if input.current_subject.as_deref() == Some(id.as_str()) {
                sel_sub = i + 1;
            }
        }
        SendMessageW(hwnd_subject, CB_SETCURSEL, WPARAM(sel_sub), LPARAM(0));

        make_ctrl("STATIC", "监控对象与搜索（输入中文名或 Buff ID）：", ws_base, 14, 46, 360, 20, 0);
        let hwnd_scope = make_ctrl(
            "COMBOBOX",
            "",
            ws_base | CBS_DROPDOWNLIST as u32 | WS_TABSTOP.0,
            14,
            70,
            116,
            120,
            ID_SCOPE,
        );
        let s1 = to_wide("自身 Buff");
        let s2 = to_wide("Boss Debuff");
        SendMessageW(hwnd_scope, CB_ADDSTRING, WPARAM(0), LPARAM(s1.as_ptr() as isize));
        SendMessageW(hwnd_scope, CB_ADDSTRING, WPARAM(0), LPARAM(s2.as_ptr() as isize));
        SendMessageW(hwnd_scope, CB_SETCURSEL, WPARAM(0), LPARAM(0));

        let hwnd_search = make_ctrl(
            "EDIT",
            "",
            ws_base | WS_BORDER.0 | ES_AUTOHSCROLL as u32 | WS_TABSTOP.0,
            138,
            70,
            274,
            24,
            ID_SEARCH,
        );
        make_ctrl("BUTTON", "添加", ws_base | WS_TABSTOP.0, 420, 69, 72, 26, ID_ADD);

        let hwnd_suggest = make_ctrl(
            "LISTBOX",
            "",
            ws_base | WS_BORDER.0 | WS_VSCROLL.0 | LBS_NOTIFY as u32,
            14,
            100,
            478,
            110,
            ID_SUGGEST,
        );

        make_ctrl("STATIC", "已选监控状态（同名自动合并，自身与 Boss 分开监控）：", ws_base, 14, 218, 360, 20, 0);
        let hwnd_choices = make_ctrl(
            "LISTBOX",
            "",
            ws_base | WS_BORDER.0 | WS_VSCROLL.0 | LBS_NOTIFY as u32,
            14,
            242,
            378,
            145,
            ID_CHOICES,
        );
        make_ctrl("BUTTON", "切换对象", ws_base | WS_TABSTOP.0, 400, 242, 92, 28, ID_TOGGLE_SCOPE);
        make_ctrl("BUTTON", "移除所选", ws_base | WS_TABSTOP.0, 400, 278, 92, 28, ID_REMOVE);

        let folder_lbl = format!("记录目录：{}", input.capture_folder.display());
        let hwnd_folder_btn = make_ctrl(
            "BUTTON",
            &folder_lbl,
            ws_base | WS_TABSTOP.0,
            14,
            402,
            310,
            30,
            ID_FOLDER,
        );
        make_ctrl("BUTTON", "保存", ws_base | WS_TABSTOP.0, 336, 402, 74, 30, ID_SAVE);
        make_ctrl("BUTTON", "取消", ws_base | WS_TABSTOP.0, 418, 402, 74, 30, ID_CANCEL);

        let st = DialogState {
            catalog: input.catalog,
            subjects: input.subjects,
            draft: input.selection,
            suggestions: Vec::new(),
            new_folder: None,
            saved: false,
            chosen_subject: input.current_subject,
            hwnd_subject,
            hwnd_scope,
            hwnd_search,
            hwnd_suggest,
            hwnd_choices,
            hwnd_folder_btn,
        };
        refresh_choices_list(&st);
        ACTIVE_STATE.with(|cell| {
            *cell.borrow_mut() = Some(st);
        });

        if owner.0 != std::ptr::null_mut() {
            let _ = EnableWindow(owner, false);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if owner.0 != std::ptr::null_mut() {
            let _ = EnableWindow(owner, true);
        }
        let out = ACTIVE_STATE.with(|cell| cell.borrow_mut().take())?;
        if out.saved {
            Some(BuffSettingsResult {
                selection: out.draft,
                subject: out.chosen_subject,
                new_capture_folder: out.new_folder,
            })
        } else {
            None
        }
    }
}

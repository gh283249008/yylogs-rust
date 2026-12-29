use std::cell::RefCell;
use std::path::{Path, PathBuf};

use anyhow::Result;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, FillRect, InvalidateRect, SetBkColor, SetTextColor, UpdateWindow, HDC,
    PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    GetWindowTextLengthW, GetWindowTextW, IsWindow, LoadCursorW, PeekMessageW, PostQuitMessage,
    RegisterClassW, SendMessageW, SetWindowTextW, ShowWindow, TranslateMessage,
    BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBS_DROPDOWNLIST, CW_USEDEFAULT,
    EN_CHANGE, EN_KILLFOCUS, EN_SETFOCUS, ES_AUTOHSCROLL, HMENU, IDC_ARROW, LBS_HASSTRINGS,
    LBS_NOINTEGRALHEIGHT, LBS_NOTIFY, LBS_OWNERDRAWFIXED, LB_ADDSTRING, LB_GETCURSEL,
    LB_RESETCONTENT, LB_SETCURSEL,
    LB_SETITEMHEIGHT, MSG, PM_REMOVE, SW_SHOW, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DRAWITEM,
    WM_ERASEBKGND, WM_MEASUREITEM, WM_PAINT, WM_PRINTCLIENT, WM_SETFONT, WNDCLASSW, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use yysls_domain::buff_monitor::MonitorSelectionItem;

use crate::dark_theme::{
    apply_dark_control_theme, apply_dark_window_chrome, capture_hwnd_to_png,
    draw_dark_button, draw_dark_list_row_bg, draw_hline,
    draw_list_row_right_tag, draw_pill, draw_round_box, draw_text_line, set_edit_placeholder,
    ButtonVariant, DarkGdiResources, COL_BG_CARD, COL_BG_HEADER, COL_BG_INPUT, COL_BG_WINDOW,
    COL_BORDER_CARD, COL_BORDER_DIVIDER, COL_BORDER_INPUT, COL_BOSS_BG, COL_BOSS_BORDER,
    COL_BOSS_TEXT, COL_GOLD, COL_SELF_BG, COL_SELF_BORDER, COL_SELF_TEXT, COL_TEXT_MUTED,
    COL_TEXT_PRIMARY, COL_TEXT_SECONDARY,
};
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
    suggestions: Vec<usize>, // indices into catalog
    scope_target: &'static str, // "self" | "boss"
    new_folder: Option<PathBuf>,
    folder_display: String,
    saved: bool,
    chosen_subject: Option<String>,
    layout: crate::dialog_layout::Layout,
    dpi_scale: f32,
    gdi: DarkGdiResources,
    hwnd_subject: HWND,
    hwnd_scope_self: HWND,
    hwnd_scope_boss: HWND,
    hwnd_search: HWND,
    hwnd_suggest: HWND,
    hwnd_choices: HWND,
    hwnd_folder_btn: HWND,
}

thread_local! {
    static ACTIVE_STATE: RefCell<Option<DialogState>> = const { RefCell::new(None) };
}

const ID_SUBJECT: i32 = 101;
const ID_SCOPE_SELF: i32 = 102;
const ID_SCOPE_BOSS: i32 = 112;
const ID_SEARCH: i32 = 103;
const ID_ADD: i32 = 104;
const ID_SUGGEST: i32 = 105;
const ID_CHOICES: i32 = 106;
const ID_TOGGLE_SCOPE: i32 = 107;
const ID_REMOVE: i32 = 108;
const ID_FOLDER: i32 = 109;
const ID_SAVE: i32 = 110;
const ID_CANCEL: i32 = 111;

const POPULAR_NAMES: &[&str] = &[
    "烁鼓", "崩解", "连中", "增伤", "易伤", "破竹", "会心", "血祭", "霖", "断石",
];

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

/// Canonicalizes & deduplicates saved selection entries against the grouped Buff catalog
/// so legacy multi-ID entries (e.g. 3 raw IDs of "连中") never appear as duplicates.
fn normalize_selection_with_catalog(
    raw: &[MonitorSelectionItem],
    catalog: &[BuffCatalogEntry],
) -> Vec<MonitorSelectionItem> {
    let mut out: Vec<MonitorSelectionItem> = Vec::new();
    for item in raw {
        let target = if item.target == "boss" { "boss" } else { "self" };
        let canonical_key = catalog
            .iter()
            .find(|e| e.key == item.key || e.ids.iter().any(|id| id == &item.key))
            .map(|e| e.key.clone())
            .unwrap_or_else(|| item.key.clone());
        if !out
            .iter()
            .any(|x| x.key == canonical_key && x.target == target)
        {
            out.push(MonitorSelectionItem {
                key: canonical_key,
                target: target.to_string(),
            });
        }
    }
    out
}

fn resolve_entry<'a>(
    catalog: &'a [BuffCatalogEntry],
    key: &str,
) -> Option<&'a BuffCatalogEntry> {
    catalog
        .iter()
        .find(|e| e.key == key || e.ids.iter().any(|id| id == key))
}

fn compute_suggestions(catalog: &[BuffCatalogEntry], query: &str) -> Vec<usize> {
    let q = query.trim();
    let mut out = Vec::new();
    if q.is_empty() {
        for &pop in POPULAR_NAMES {
            if let Some(idx) = catalog.iter().position(|e| e.name == pop) {
                if !out.contains(&idx) {
                    out.push(idx);
                }
            }
        }
        for (idx, _) in catalog.iter().enumerate() {
            if out.len() >= 40 {
                break;
            }
            if !out.contains(&idx) {
                out.push(idx);
            }
        }
    } else {
        let numeric = q.bytes().all(|b| b.is_ascii_digit());
        for (idx, entry) in catalog.iter().enumerate() {
            if entry.name == q || (numeric && entry.ids.iter().any(|id| id == q)) {
                out.push(idx);
            }
        }
        for (idx, entry) in catalog.iter().enumerate() {
            if out.len() >= 40 {
                break;
            }
            if out.contains(&idx) {
                continue;
            }
            if entry.name.contains(q)
                || (numeric && entry.ids.iter().any(|id| id.starts_with(q)))
            {
                out.push(idx);
            }
        }
    }
    out
}

fn sync_choices_listbox() {
    let items: Option<(HWND, Vec<String>)> = ACTIVE_STATE.with(|cell| {
        let g = cell.try_borrow().ok()?;
        let st = g.as_ref()?;
        let labels = st
            .draft
            .iter()
            .map(|item| {
                resolve_entry(&st.catalog, &item.key)
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| item.key.clone())
            })
            .collect();
        Some((st.hwnd_choices, labels))
    });
    if let Some((hwnd_choices, labels)) = items {
        unsafe {
            SendMessageW(hwnd_choices, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            for label in labels {
                let w = to_wide(&label);
                SendMessageW(hwnd_choices, LB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
            }
        }
    }
}

fn sync_suggestions_listbox() {
    let hwnd_search = ACTIVE_STATE.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.hwnd_search))
    });
    let Some(hwnd_search) = hwnd_search else {
        return;
    };
    let q = get_edit_text(hwnd_search);
    let list_info: Option<(HWND, Vec<String>)> = ACTIVE_STATE.with(|cell| {
        let mut g = cell.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        st.suggestions = compute_suggestions(&st.catalog, &q);
        let labels = st
            .suggestions
            .iter()
            .map(|&idx| st.catalog[idx].name.clone())
            .collect();
        Some((st.hwnd_suggest, labels))
    });
    if let Some((hwnd_suggest, labels)) = list_info {
        unsafe {
            SendMessageW(hwnd_suggest, LB_RESETCONTENT, WPARAM(0), LPARAM(0));
            let has_any = !labels.is_empty();
            for label in labels {
                let w = to_wide(&label);
                SendMessageW(hwnd_suggest, LB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
            }
            if has_any {
                SendMessageW(hwnd_suggest, LB_SETCURSEL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn paint_settings_window(hwnd: HWND, hdc: HDC, st: &DialogState) {
    let sx = |v: i32| scale_px(v, st.dpi_scale);
    let mut cli = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut cli);
        FillRect(hdc, &cli, st.gdi.br_window);
    }

    // Header band
    let header_rc = RECT {
        left: 0,
        top: 0,
        right: cli.right,
        bottom: sx(58),
    };
    unsafe {
        FillRect(hdc, &header_rc, st.gdi.br_header);
    }
    draw_hline(hdc, 0, cli.right, sx(58), COL_BORDER_DIVIDER);
    // Gold vertical bar accent
    draw_round_box(
        hdc,
        RECT {
            left: sx(18),
            top: sx(15),
            right: sx(22),
            bottom: sx(43),
        },
        sx(2),
        COL_GOLD,
        COL_GOLD,
    );
    draw_text_line(
        hdc,
        st.gdi.font_title,
        COL_TEXT_PRIMARY,
        RECT {
            left: sx(32),
            top: sx(10),
            right: cli.right - sx(18),
            bottom: sx(33),
        },
        "自选 Buff / Debuff 与记录设置",
        0,
    );
    draw_text_line(
        hdc,
        st.gdi.font_small,
        COL_TEXT_MUTED,
        RECT {
            left: sx(32),
            top: sx(33),
            right: cli.right - sx(18),
            bottom: sx(50),
        },
        "同名状态自动合并 · 自身 Buff 与 Boss Debuff 分开监控",
        0,
    );

    let card_l = sx(16);
    let card_r = cli.right - sx(16);
    let card_rad = sx(10);

    // Card 1: 本人角色
    draw_round_box(
        hdc,
        RECT {
            left: card_l,
            top: sx(70),
            right: card_r,
            bottom: sx(122),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    draw_text_line(
        hdc,
        st.gdi.font_section,
        COL_TEXT_PRIMARY,
        RECT {
            left: sx(30),
            top: sx(79),
            right: sx(220),
            bottom: sx(99),
        },
        "本人角色",
        0,
    );
    draw_text_line(
        hdc,
        st.gdi.font_small,
        COL_TEXT_MUTED,
        RECT {
            left: sx(30),
            top: sx(99),
            right: sx(220),
            bottom: sx(115),
        },
        "仅本次采集会话生效",
        0,
    );

    // Card 2: 添加监控状态
    draw_round_box(
        hdc,
        RECT {
            left: card_l,
            top: sx(134),
            right: card_r,
            bottom: sx(336),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    draw_text_line(
        hdc,
        st.gdi.font_section,
        COL_TEXT_PRIMARY,
        RECT {
            left: sx(30),
            top: sx(144),
            right: sx(240),
            bottom: sx(164),
        },
        "添加监控状态",
        0,
    );
    draw_text_line(
        hdc,
        st.gdi.font_small,
        COL_TEXT_MUTED,
        RECT {
            left: sx(145),
            top: sx(145),
            right: card_r - sx(14),
            bottom: sx(164),
        },
        "点击对象标签切换 · 双击候选列表快速添加",
        windows::Win32::Graphics::Gdi::DT_RIGHT.0,
    );

    // Sleek rounded input frame around search EDIT
    let search_focused = unsafe { GetFocus() } == st.hwnd_search;
    draw_round_box(
        hdc,
        RECT {
            left: sx(208),
            top: sx(171),
            right: sx(470),
            bottom: sx(201),
        },
        sx(6),
        COL_BG_INPUT,
        if search_focused {
            COL_GOLD
        } else {
            COL_BORDER_INPUT
        },
    );
    // Border frame around suggestion listbox
    draw_round_box(
        hdc,
        RECT {
            left: sx(29),
            top: sx(209),
            right: card_r - sx(13),
            bottom: sx(324),
        },
        sx(6),
        COL_BG_INPUT,
        COL_BORDER_CARD,
    );

    // Card 3: 已选监控状态
    draw_round_box(
        hdc,
        RECT {
            left: card_l,
            top: sx(348),
            right: card_r,
            bottom: sx(542),
        },
        card_rad,
        COL_BG_CARD,
        COL_BORDER_CARD,
    );
    let sel_title = format!("已选监控状态（共 {} 项）", st.draft.len());
    draw_text_line(
        hdc,
        st.gdi.font_section,
        COL_TEXT_PRIMARY,
        RECT {
            left: sx(30),
            top: sx(358),
            right: sx(300),
            bottom: sx(378),
        },
        &sel_title,
        0,
    );
    draw_text_line(
        hdc,
        st.gdi.font_small,
        COL_TEXT_MUTED,
        RECT {
            left: sx(250),
            top: sx(359),
            right: card_r - sx(14),
            bottom: sx(378),
        },
        "选中后可在右侧切换对象或移除",
        windows::Win32::Graphics::Gdi::DT_RIGHT.0,
    );
    // Border frame around choices listbox
    draw_round_box(
        hdc,
        RECT {
            left: sx(29),
            top: sx(384),
            right: sx(452),
            bottom: sx(529),
        },
        sx(6),
        COL_BG_INPUT,
        COL_BORDER_CARD,
    );

    // Footer separator
    draw_hline(hdc, 0, cli.right, sx(554), COL_BORDER_DIVIDER);
}

fn draw_settings_item(dis: &DRAWITEMSTRUCT, st: &DialogState) -> bool {
    let id = dis.CtlID as i32;
    let sx = |v: i32| scale_px(v, st.dpi_scale);

    match id {
        ID_SCOPE_SELF => {
            let var = if st.scope_target == "self" {
                ButtonVariant::SelfScopeActive
            } else {
                ButtonVariant::Quiet
            };
            draw_dark_button(dis, "自身 Buff", var, st.gdi.font_badge, COL_BG_CARD, st.dpi_scale, false);
            true
        }
        ID_SCOPE_BOSS => {
            let var = if st.scope_target == "boss" {
                ButtonVariant::BossScopeActive
            } else {
                ButtonVariant::Quiet
            };
            draw_dark_button(dis, "Boss Debuff", var, st.gdi.font_badge, COL_BG_CARD, st.dpi_scale, false);
            true
        }
        ID_ADD => {
            draw_dark_button(dis, "+ 添加", ButtonVariant::Secondary, st.gdi.font_body_bold, COL_BG_CARD, st.dpi_scale, false);
            true
        }
        ID_TOGGLE_SCOPE => {
            draw_dark_button(dis, "切换对象", ButtonVariant::Secondary, st.gdi.font_body, COL_BG_CARD, st.dpi_scale, false);
            true
        }
        ID_REMOVE => {
            draw_dark_button(dis, "移除所选", ButtonVariant::Danger, st.gdi.font_body, COL_BG_CARD, st.dpi_scale, false);
            true
        }
        ID_FOLDER => {
            let lbl = format!("记录目录：{}", st.folder_display);
            draw_dark_button(dis, &lbl, ButtonVariant::Quiet, st.gdi.font_small, COL_BG_WINDOW, st.dpi_scale, true);
            true
        }
        ID_SAVE => {
            draw_dark_button(dis, "保存设置", ButtonVariant::Primary, st.gdi.font_body_bold, COL_BG_WINDOW, st.dpi_scale, false);
            true
        }
        ID_CANCEL => {
            draw_dark_button(dis, "取消", ButtonVariant::Quiet, st.gdi.font_body, COL_BG_WINDOW, st.dpi_scale, false);
            true
        }
        ID_SUGGEST => {
            let idx = dis.itemID as usize;
            if dis.itemID == u32::MAX || idx >= st.suggestions.len() {
                return true;
            }
            let entry = &st.catalog[st.suggestions[idx]];
            let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
            draw_dark_list_row_bg(dis.hDC, dis.rcItem, idx, selected, st.dpi_scale);

            let right_tag = if entry.ids.len() > 1 {
                format!("全部 {} 个 ID", entry.ids.len())
            } else {
                format!(
                    "ID {}",
                    entry.ids.first().map(String::as_str).unwrap_or(&entry.key)
                )
            };
            draw_list_row_right_tag(
                dis.hDC,
                st.gdi.font_small,
                dis.rcItem,
                sx(12),
                &right_tag,
                if selected { COL_GOLD } else { COL_TEXT_MUTED },
            );
            let name_rc = RECT {
                left: dis.rcItem.left + sx(12),
                top: dis.rcItem.top,
                right: dis.rcItem.right - sx(115),
                bottom: dis.rcItem.bottom,
            };
            draw_text_line(
                dis.hDC,
                if selected { st.gdi.font_body_bold } else { st.gdi.font_body },
                COL_TEXT_PRIMARY,
                name_rc,
                &entry.name,
                0,
            );
            true
        }
        ID_CHOICES => {
            let idx = dis.itemID as usize;
            if dis.itemID == u32::MAX || idx >= st.draft.len() {
                return true;
            }
            let item = &st.draft[idx];
            let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;
            draw_dark_list_row_bg(dis.hDC, dis.rcItem, idx, selected, st.dpi_scale);

            let is_boss = item.target == "boss";
            let (pill_txt, pill_bg, pill_bd, pill_fg) = if is_boss {
                ("Boss Debuff", COL_BOSS_BG, COL_BOSS_BORDER, COL_BOSS_TEXT)
            } else {
                ("自身 Buff", COL_SELF_BG, COL_SELF_BORDER, COL_SELF_TEXT)
            };
            let pill_h = sx(20);
            let pill_y = dis.rcItem.top + ((dis.rcItem.bottom - dis.rcItem.top - pill_h) / 2);
            let pill_w = draw_pill(
                dis.hDC,
                st.gdi.font_badge,
                dis.rcItem.left + sx(10),
                pill_y,
                pill_h,
                sx(7),
                sx(4),
                pill_txt,
                pill_bg,
                pill_bd,
                pill_fg,
            );

            let (name_str, meta_str) = if let Some(entry) = resolve_entry(&st.catalog, &item.key) {
                let m = if entry.ids.len() > 1 {
                    format!("全部 {} 个 ID", entry.ids.len())
                } else {
                    format!(
                        "ID {}",
                        entry.ids.first().map(String::as_str).unwrap_or(&entry.key)
                    )
                };
                (entry.name.clone(), m)
            } else {
                (format!("状态 {}", item.key), format!("ID {}", item.key))
            };

            draw_list_row_right_tag(
                dis.hDC,
                st.gdi.font_small,
                dis.rcItem,
                sx(10),
                &meta_str,
                if selected { COL_TEXT_SECONDARY } else { COL_TEXT_MUTED },
            );

            let name_rc = RECT {
                left: dis.rcItem.left + sx(10) + pill_w + sx(10),
                top: dis.rcItem.top,
                right: dis.rcItem.right - sx(100),
                bottom: dis.rcItem.bottom,
            };
            draw_text_line(
                dis.hDC,
                if selected { st.gdi.font_body_bold } else { st.gdi.font_body },
                COL_TEXT_PRIMARY,
                name_rc,
                &name_str,
                0,
            );
            true
        }
        _ => false,
    }
}

unsafe extern "system" fn settings_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    use windows::Win32::UI::WindowsAndMessaging::{WM_DISPLAYCHANGE, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_SETTINGCHANGE};
    match msg {
        WM_DPICHANGED | WM_EXITSIZEMOVE | WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
            let previous = ACTIVE_STATE.with(|cell| {
                let guard = cell.try_borrow().ok()?;
                let st = guard.as_ref()?;
                Some((st.layout.clone(), st.dpi_scale, st.hwnd_suggest, st.hwnd_choices))
            });
            if let Some((layout, old, suggest, choices)) = previous {
                let suggested = (msg == WM_DPICHANGED && lparam.0 != 0)
                    .then(|| (*(lparam.0 as *const RECT), (wparam.0 & 0xffff) as u32));
                if let Some((scale, resources)) = layout.resize(hwnd, suggested, old) {
                    for (list, height) in [(suggest, 28), (choices, 34)] {
                        SendMessageW(list, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(scale_px(height, scale) as isize));
                    }
                    ACTIVE_STATE.with(|cell| {
                        if let Some(st) = cell.borrow_mut().as_mut() {
                            st.dpi_scale = scale;
                            st.gdi = resources;
                        }
                    });
                }
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            ACTIVE_STATE.with(|cell| {
                if let Ok(g) = cell.try_borrow() {
                    if let Some(st) = g.as_ref() {
                        paint_settings_window(hwnd, hdc, st);
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_PRINTCLIENT => {
            let hdc = HDC(wparam.0 as _);
            if !hdc.0.is_null() {
                ACTIVE_STATE.with(|cell| {
                    if let Ok(g) = cell.try_borrow() {
                        if let Some(st) = g.as_ref() {
                            paint_settings_window(hwnd, hdc, st);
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
            let scale = window_dpi_scale(hwnd);
            let h = if mis.CtlID as i32 == ID_CHOICES { 34 } else { 28 };
            mis.itemHeight = scale_px(h, scale) as u32;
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
            let handled = ACTIVE_STATE.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| draw_settings_item(dis, st)))
                    .unwrap_or(false)
            });
            if handled {
                return LRESULT(1);
            }
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as _);
            SetTextColor(hdc, COL_TEXT_PRIMARY);
            SetBkColor(hdc, COL_BG_INPUT);
            let br = ACTIVE_STATE.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.gdi.br_input.0 as isize))
                    .unwrap_or(0)
            });
            if br != 0 {
                return LRESULT(br);
            }
        }
        WM_CTLCOLORLISTBOX => {
            let hdc = HDC(wparam.0 as _);
            SetTextColor(hdc, COL_TEXT_PRIMARY);
            SetBkColor(hdc, COL_BG_INPUT);
            let br = ACTIVE_STATE.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.gdi.br_input.0 as isize))
                    .unwrap_or(0)
            });
            if br != 0 {
                return LRESULT(br);
            }
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(wparam.0 as _);
            SetTextColor(hdc, COL_TEXT_SECONDARY);
            SetBkColor(hdc, COL_BG_CARD);
            let br = ACTIVE_STATE.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.gdi.br_card.0 as isize))
                    .unwrap_or(0)
            });
            if br != 0 {
                return LRESULT(br);
            }
        }
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            if id == ID_SEARCH && (code == EN_SETFOCUS || code == EN_KILLFOCUS) {
                let _ = InvalidateRect(hwnd, None, false);
                return LRESULT(0);
            }
            if id == ID_SEARCH && code == EN_CHANGE {
                sync_suggestions_listbox();
                return LRESULT(0);
            }
            if id == ID_SUGGEST && code == 2 {
                // Double-click suggestion to add immediately (never hold borrow_mut across SendMessageW!)
                let hwnd_suggest = ACTIVE_STATE.with(|cell| {
                    cell.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|s| s.hwnd_suggest))
                });
                if let Some(hs) = hwnd_suggest {
                    let idx = SendMessageW(hs, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                    let added = ACTIVE_STATE.with(|cell| {
                        let Ok(mut g) = cell.try_borrow_mut() else {
                            return false;
                        };
                        let Some(st) = g.as_mut() else {
                            return false;
                        };
                        if idx >= 0 && (idx as usize) < st.suggestions.len() {
                            let key = st.catalog[st.suggestions[idx as usize]].key.clone();
                            let target = st.scope_target.to_string();
                            if !st.draft.iter().any(|x| x.key == key && x.target == target) {
                                st.draft.push(MonitorSelectionItem { key, target });
                                return true;
                            }
                        }
                        false
                    });
                    if added {
                        sync_choices_listbox();
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                return LRESULT(0);
            }
            match id {
                ID_SCOPE_SELF | ID_SCOPE_BOSS => {
                    let next_scope = if id == ID_SCOPE_BOSS { "boss" } else { "self" };
                    let btns = ACTIVE_STATE.with(|cell| {
                        let mut g = cell.try_borrow_mut().ok()?;
                        let st = g.as_mut()?;
                        st.scope_target = next_scope;
                        Some((st.hwnd_scope_self, st.hwnd_scope_boss))
                    });
                    if let Some((b1, b2)) = btns {
                        let _ = InvalidateRect(b1, None, false);
                        let _ = InvalidateRect(b2, None, false);
                    }
                    return LRESULT(0);
                }
                ID_ADD => {
                    let handles = ACTIVE_STATE.with(|cell| {
                        cell.try_borrow()
                            .ok()
                            .and_then(|g| g.as_ref().map(|s| (s.hwnd_search, s.hwnd_suggest)))
                    });
                    if let Some((h_search, h_suggest)) = handles {
                        let q = get_edit_text(h_search).trim().to_string();
                        let sidx = SendMessageW(h_suggest, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        let mut warn_msg = None;
                        let added = ACTIVE_STATE.with(|cell| {
                            let Ok(mut g) = cell.try_borrow_mut() else {
                                return false;
                            };
                            let Some(st) = g.as_mut() else {
                                return false;
                            };
                            let raw_key = if sidx >= 0 && (sidx as usize) < st.suggestions.len() {
                                Some(st.catalog[st.suggestions[sidx as usize]].key.clone())
                            } else if !q.is_empty() && q.bytes().all(|b| b.is_ascii_digit()) {
                                Some(
                                    resolve_entry(&st.catalog, &q)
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
                                let target = st.scope_target.to_string();
                                if st.draft.iter().any(|x| x.key == key && x.target == target) {
                                    warn_msg = Some("该状态已在监控列表中");
                                    false
                                } else {
                                    st.draft.push(MonitorSelectionItem { key, target });
                                    true
                                }
                            } else {
                                warn_msg = Some("请在匹配列表中选择一项，或输入纯数字状态 ID。");
                                false
                            }
                        });
                        if added {
                            sync_choices_listbox();
                            let empty = to_wide("");
                            let _ = SetWindowTextW(h_search, PCWSTR(empty.as_ptr()));
                            sync_suggestions_listbox();
                            let _ = InvalidateRect(hwnd, None, false);
                        } else if let Some(m) = warn_msg {
                            msg_warn(hwnd, "Buff 设置", m);
                        }
                    }
                    return LRESULT(0);
                }
                ID_TOGGLE_SCOPE => {
                    let hc = ACTIVE_STATE.with(|cell| {
                        cell.try_borrow()
                            .ok()
                            .and_then(|g| g.as_ref().map(|s| s.hwnd_choices))
                    });
                    if let Some(hc) = hc {
                        let idx = SendMessageW(hc, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        let toggled = ACTIVE_STATE.with(|cell| {
                            let Ok(mut g) = cell.try_borrow_mut() else {
                                return None;
                            };
                            let st = g.as_mut()?;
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
                                    return Some(i);
                                }
                            }
                            None
                        });
                        if let Some(i) = toggled {
                            sync_choices_listbox();
                            SendMessageW(hc, LB_SETCURSEL, WPARAM(i), LPARAM(0));
                        }
                    }
                    return LRESULT(0);
                }
                ID_REMOVE => {
                    let hc = ACTIVE_STATE.with(|cell| {
                        cell.try_borrow()
                            .ok()
                            .and_then(|g| g.as_ref().map(|s| s.hwnd_choices))
                    });
                    if let Some(hc) = hc {
                        let idx = SendMessageW(hc, LB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
                        let next_sel = ACTIVE_STATE.with(|cell| {
                            let Ok(mut g) = cell.try_borrow_mut() else {
                                return None;
                            };
                            let st = g.as_mut()?;
                            if idx >= 0 && (idx as usize) < st.draft.len() {
                                let i = idx as usize;
                                st.draft.remove(i);
                                return Some(if st.draft.is_empty() {
                                    None
                                } else {
                                    Some(i.min(st.draft.len() - 1))
                                });
                            }
                            None
                        });
                        if let Some(sel) = next_sel {
                            sync_choices_listbox();
                            if let Some(i) = sel {
                                SendMessageW(hc, LB_SETCURSEL, WPARAM(i), LPARAM(0));
                            }
                            let _ = InvalidateRect(hwnd, None, false);
                        }
                    }
                    return LRESULT(0);
                }
                ID_FOLDER => {
                    if let Some(dir) = pick_folder(hwnd, "选择今后保存采集记录的目录") {
                        let btn = ACTIVE_STATE.with(|cell| {
                            let mut g = cell.try_borrow_mut().ok()?;
                            let st = g.as_mut()?;
                            st.folder_display = dir.display().to_string();
                            st.new_folder = Some(dir);
                            Some(st.hwnd_folder_btn)
                        });
                        if let Some(b) = btn {
                            let _ = InvalidateRect(b, None, false);
                        }
                    }
                    return LRESULT(0);
                }
                ID_SAVE => {
                    let hs = ACTIVE_STATE.with(|cell| {
                        cell.try_borrow()
                            .ok()
                            .and_then(|g| g.as_ref().map(|s| s.hwnd_subject))
                    });
                    let sidx = hs
                        .map(|h| SendMessageW(h, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0)
                        .unwrap_or(0);
                    ACTIVE_STATE.with(|cell| {
                        if let Ok(mut g) = cell.try_borrow_mut() {
                            if let Some(st) = g.as_mut() {
                                st.chosen_subject = if sidx > 0 && (sidx as usize) <= st.subjects.len() {
                                    Some(st.subjects[(sidx - 1) as usize].0.clone())
                                } else {
                                    None
                                };
                                st.saved = true;
                            }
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
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn create_buff_settings_hwnd(owner: HWND, input: BuffSettingsInput) -> Option<HWND> {
    let class_name = to_wide("YyslsBuffSettingsDarkDlg");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(settings_wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let title = to_wide("燕云 Logs · Buff 监控与记录设置");
        let init_scale = window_dpi_scale(owner);
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale_px(584, init_scale),
            scale_px(642, init_scale),
            owner,
            None,
            hinst,
            None,
        )
        .ok()?;
        apply_dark_window_chrome(hwnd, COL_BG_HEADER);
        let size = (570, 608);
        let dpi_scale = crate::dialog_layout::initial(hwnd, owner, size)?;
        let sx = |v: i32| scale_px(v, dpi_scale);
        let gdi = DarkGdiResources::new(dpi_scale);
        let font_body_ptr = gdi.font_body.0 as usize;

        let make_ctrl = |cls: &str, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32, id: i32| -> HWND {
            let cw = to_wide(cls);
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
            SendMessageW(c, WM_SETFONT, WPARAM(font_body_ptr), LPARAM(1));
            c
        };

        let ws_base = WS_CHILD.0 | WS_VISIBLE.0;

        // Card 1: 本人角色
        let hwnd_subject = make_ctrl(
            "COMBOBOX",
            "",
            ws_base | CBS_DROPDOWNLIST as u32 | WS_VSCROLL.0 | WS_TABSTOP.0,
            228,
            82,
            312,
            220,
            ID_SUBJECT,
        );
        apply_dark_control_theme(hwnd_subject, "DarkMode_CFD");
        let auto_w = to_wide("自动识别（推荐）");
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

        // Card 2: Scope pill buttons + Search input + Add button + Suggestion ListBox
        let hwnd_scope_self = make_ctrl(
            "BUTTON",
            "自身 Buff",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            30,
            172,
            76,
            28,
            ID_SCOPE_SELF,
        );
        let hwnd_scope_boss = make_ctrl(
            "BUTTON",
            "Boss Debuff",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            110,
            172,
            92,
            28,
            ID_SCOPE_BOSS,
        );
        let hwnd_search = make_ctrl(
            "EDIT",
            "",
            ws_base | ES_AUTOHSCROLL as u32 | WS_TABSTOP.0,
            216,
            177,
            246,
            19,
            ID_SEARCH,
        );
        apply_dark_control_theme(hwnd_search, "DarkMode_Explorer");
        set_edit_placeholder(hwnd_search, "搜索中文名或输入纯数字 ID...");

        make_ctrl(
            "BUTTON",
            "+ 添加",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            476,
            172,
            66,
            28,
            ID_ADD,
        );

        let hwnd_suggest = make_ctrl(
            "LISTBOX",
            "",
            ws_base
                | WS_VSCROLL.0
                | LBS_NOTIFY as u32
                | LBS_NOINTEGRALHEIGHT as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            32,
            212,
            508,
            110,
            ID_SUGGEST,
        );
        apply_dark_control_theme(hwnd_suggest, "DarkMode_Explorer");
        SendMessageW(hwnd_suggest, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(sx(28) as isize));

        // Card 3: Selected choices ListBox + action buttons
        let hwnd_choices = make_ctrl(
            "LISTBOX",
            "",
            ws_base
                | WS_VSCROLL.0
                | LBS_NOTIFY as u32
                | LBS_NOINTEGRALHEIGHT as u32
                | LBS_OWNERDRAWFIXED as u32
                | LBS_HASSTRINGS as u32,
            32,
            387,
            418,
            139,
            ID_CHOICES,
        );
        apply_dark_control_theme(hwnd_choices, "DarkMode_Explorer");
        SendMessageW(hwnd_choices, LB_SETITEMHEIGHT, WPARAM(0), LPARAM(sx(34) as isize));

        make_ctrl(
            "BUTTON",
            "切换对象",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            460,
            387,
            82,
            30,
            ID_TOGGLE_SCOPE,
        );
        make_ctrl(
            "BUTTON",
            "移除所选",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            460,
            425,
            82,
            30,
            ID_REMOVE,
        );

        // Footer bar
        let folder_display = input.capture_folder.display().to_string();
        let hwnd_folder_btn = make_ctrl(
            "BUTTON",
            "",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            16,
            564,
            352,
            32,
            ID_FOLDER,
        );
        make_ctrl(
            "BUTTON",
            "保存设置",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            380,
            564,
            92,
            32,
            ID_SAVE,
        );
        make_ctrl(
            "BUTTON",
            "取消",
            ws_base | BS_OWNERDRAW as u32 | WS_TABSTOP.0,
            480,
            564,
            72,
            32,
            ID_CANCEL,
        );

        let normalized_draft = normalize_selection_with_catalog(&input.selection, &input.catalog);
        let has_choices = !normalized_draft.is_empty();
        let st = DialogState {
            catalog: input.catalog,
            subjects: input.subjects,
            draft: normalized_draft,
            suggestions: Vec::new(),
            scope_target: "self",
            new_folder: None,
            folder_display,
            saved: false,
            chosen_subject: input.current_subject,
            layout: crate::dialog_layout::Layout::capture(hwnd, size, dpi_scale),
            dpi_scale,
            gdi,
            hwnd_subject,
            hwnd_scope_self,
            hwnd_scope_boss,
            hwnd_search,
            hwnd_suggest,
            hwnd_choices,
            hwnd_folder_btn,
        };
        ACTIVE_STATE.with(|cell| {
            *cell.borrow_mut() = Some(st);
        });
        sync_suggestions_listbox();
        sync_choices_listbox();
        if has_choices {
            SendMessageW(hwnd_choices, LB_SETCURSEL, WPARAM(0), LPARAM(0));
        }
        Some(hwnd)
    }
}

/// Opens a sleek Obsidian + Antique Gold native Win32 modal dialog for Buff Monitor settings.
pub fn open_buff_settings_dialog(
    owner: HWND,
    input: BuffSettingsInput,
) -> Option<BuffSettingsResult> {
    let hwnd = create_buff_settings_hwnd(owner, input)?;
    unsafe {
        if !owner.0.is_null() {
            let _ = EnableWindow(owner, false);
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        let mut msg = MSG::default();
        // Closing this dialog must not post a process-wide quit. If the owner
        // quits (e.g. the existing Exit hotkey), relay it to the outer pump.
        while IsWindow(hwnd).as_bool() {
            let next = windows::Win32::UI::WindowsAndMessaging::GetMessageW(
                &mut msg, HWND::default(), 0, 0,
            );
            if next.0 <= 0 {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(if next.0 == 0 { msg.wParam.0 as i32 } else { 1 });
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !owner.0.is_null() {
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

/// Headlessly creates, paints, captures, and destroys the Buff Settings dialog to a PNG for visual verification.
pub fn render_buff_settings_preview_png(out_path: &Path) -> Result<()> {
    let sample = BuffSettingsInput {
        catalog: vec![
            BuffCatalogEntry {
                key: "group:烁鼓".into(),
                name: "烁鼓".into(),
                ids: vec!["101".into(), "102".into(), "103".into(), "104".into()],
            },
            BuffCatalogEntry {
                key: "group:崩解".into(),
                name: "崩解".into(),
                ids: vec!["201".into(), "202".into(), "203".into(), "204".into()],
            },
            BuffCatalogEntry {
                key: "group:连中".into(),
                name: "连中".into(),
                ids: vec!["301".into(), "302".into(), "303".into()],
            },
            BuffCatalogEntry {
                key: "group:增伤".into(),
                name: "增伤".into(),
                ids: (1..=69).map(|i| i.to_string()).collect(),
            },
            BuffCatalogEntry {
                key: "group:易伤".into(),
                name: "易伤".into(),
                ids: (1..=60).map(|i| (1000 + i).to_string()).collect(),
            },
            BuffCatalogEntry {
                key: "1161458".into(),
                name: "被动词条-连中".into(),
                ids: vec!["1161458".into()],
            },
        ],
        // Intentionally pass duplicate legacy IDs for 连中 to verify automatic compaction!
        selection: vec![
            MonitorSelectionItem { key: "group:烁鼓".into(), target: "self".into() },
            MonitorSelectionItem { key: "1161458".into(), target: "boss".into() },
            MonitorSelectionItem { key: "301".into(), target: "boss".into() },
            MonitorSelectionItem { key: "302".into(), target: "boss".into() },
            MonitorSelectionItem { key: "303".into(), target: "boss".into() },
            MonitorSelectionItem { key: "group:增伤".into(), target: "boss".into() },
            MonitorSelectionItem { key: "group:易伤".into(), target: "boss".into() },
        ],
        subjects: vec![("aaaa1111bbbb2222".into(), "无名剑客".into())],
        current_subject: None,
        capture_folder: PathBuf::from(r"D:\yylogs123"),
    };
    let hwnd = create_buff_settings_hwnd(HWND::default(), sample)
        .ok_or_else(|| anyhow::anyhow!("Failed to create buff settings preview window"))?;
    unsafe {
        // WM_PRINT renders the client and child controls without showing a preview.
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
    ACTIVE_STATE.with(|cell| {
        let _ = cell.borrow_mut().take();
    });
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_deduplicates_legacy_multi_id_buff_selection() {
        let catalog = vec![
            BuffCatalogEntry {
                key: "group:连中".into(),
                name: "连中".into(),
                ids: vec!["301".into(), "302".into(), "303".into()],
            },
            BuffCatalogEntry {
                key: "group:增伤".into(),
                name: "增伤".into(),
                ids: vec!["401".into(), "402".into()],
            },
        ];
        let raw = vec![
            MonitorSelectionItem { key: "301".into(), target: "boss".into() },
            MonitorSelectionItem { key: "302".into(), target: "boss".into() },
            MonitorSelectionItem { key: "303".into(), target: "boss".into() },
            MonitorSelectionItem { key: "301".into(), target: "self".into() },
            MonitorSelectionItem { key: "group:增伤".into(), target: "boss".into() },
        ];
        let norm = normalize_selection_with_catalog(&raw, &catalog);
        assert_eq!(norm.len(), 3);
        assert_eq!(norm[0].key, "group:连中");
        assert_eq!(norm[0].target, "boss");
        assert_eq!(norm[1].key, "group:连中");
        assert_eq!(norm[1].target, "self");
        assert_eq!(norm[2].key, "group:增伤");
        assert_eq!(norm[2].target, "boss");
    }

    #[test]
    fn headless_dark_buff_settings_preview_renders_png() {
        let tmp = std::env::temp_dir().join(format!("yysls-buff-settings-prev-{}.png", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        render_buff_settings_preview_png(&tmp).expect("render dark buff settings preview");
        assert!(std::fs::metadata(&tmp).unwrap().len() > 2000);
        let _ = std::fs::remove_file(&tmp);
    }
}

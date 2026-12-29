//! Shared Obsidian + Antique Gold dark UI theme for native Win32 dialogs
//! (`buff_settings.rs` and `uploader_ui.rs`).
//! Zero external crates: uses dynamic DWM (`dwmapi.dll`), UxTheme (`uxtheme.dll`),
//! GDI rounded primitives, owner-drawn buttons/checkboxes/listboxes, and embedded icon.

use std::ffi::c_void;
use std::path::Path;

use anyhow::{anyhow, Result};
use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush,
    DeleteDC, DeleteObject, DrawTextW, FillRect, GetDIBits, LineTo, MoveToEx, RoundRect,
    SelectObject, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    CLEARTYPE_QUALITY, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, HBRUSH, HDC, HFONT, HPEN, PS_SOLID,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_HOTLIGHT, ODS_SELECTED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowRect, LoadIconW, SendMessageW, SetWindowPos, ICON_BIG, ICON_SMALL,
    PRF_CHILDREN, PRF_CLIENT, PRF_ERASEBKGND, PRF_NONCLIENT, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    WM_PRINT, WM_PRINTCLIENT, WM_SETICON,
};

use crate::d2d::D2dContext;
use crate::window_util::{primary_work_area, scale_px, to_wide, work_area_near};

#[inline]
pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

// ── Shared Obsidian + Antique Gold Palette (matches 0.5.12 buff-monitor & package-generator) ──
pub const COL_BG_WINDOW: COLORREF = rgb(0x10, 0x15, 0x1D);
pub const COL_BG_HEADER: COLORREF = rgb(0x14, 0x1A, 0x24);
pub const COL_BG_CARD: COLORREF = rgb(0x17, 0x1F, 0x2B);
pub const COL_BG_INSET: COLORREF = rgb(0x12, 0x18, 0x21);
pub const COL_BG_INPUT: COLORREF = rgb(0x1C, 0x25, 0x33);
pub const COL_BG_ROW_ALT: COLORREF = rgb(0x19, 0x22, 0x2F);
pub const COL_BG_ROW_SEL: COLORREF = rgb(0x24, 0x33, 0x48);

pub const COL_BORDER_CARD: COLORREF = rgb(0x2A, 0x36, 0x47);
pub const COL_BORDER_INPUT: COLORREF = rgb(0x3A, 0x49, 0x5E);
pub const COL_BORDER_DIVIDER: COLORREF = rgb(0x23, 0x2D, 0x3B);

pub const COL_TEXT_PRIMARY: COLORREF = rgb(0xEE, 0xF2, 0xF7);
pub const COL_TEXT_SECONDARY: COLORREF = rgb(0x9E, 0xAC, 0xBE);
pub const COL_TEXT_MUTED: COLORREF = rgb(0x70, 0x80, 0x95);

pub const COL_GOLD: COLORREF = rgb(0xE8, 0xC2, 0x7E);
pub const COL_GOLD_HOVER: COLORREF = rgb(0xF5, 0xD7, 0x9B);
pub const COL_GOLD_PRESS: COLORREF = rgb(0xCB, 0xA4, 0x60);
pub const COL_GOLD_BORDER: COLORREF = rgb(0xF7, 0xDF, 0xB3);
pub const COL_GOLD_DARK_TEXT: COLORREF = rgb(0x1D, 0x18, 0x11);
pub const COL_GOLD_PILL_BG: COLORREF = rgb(0x2E, 0x26, 0x19);
pub const COL_GOLD_PILL_BORDER: COLORREF = rgb(0x5E, 0x4B, 0x28);

pub const COL_SELF_BG: COLORREF = rgb(0x14, 0x32, 0x33);
pub const COL_SELF_BORDER: COLORREF = rgb(0x2E, 0x6B, 0x6A);
pub const COL_SELF_TEXT: COLORREF = rgb(0x78, 0xE3, 0xD3);

pub const COL_BOSS_BG: COLORREF = rgb(0x33, 0x25, 0x15);
pub const COL_BOSS_BORDER: COLORREF = rgb(0x6D, 0x4F, 0x26);
pub const COL_BOSS_TEXT: COLORREF = rgb(0xF5, 0xCF, 0x83);

pub const COL_KILL_BG: COLORREF = rgb(0x1B, 0x34, 0x27);
pub const COL_KILL_BORDER: COLORREF = rgb(0x32, 0x5B, 0x44);
pub const COL_KILL_TEXT: COLORREF = rgb(0x8F, 0xDF, 0xB0);

pub const COL_WIPE_BG: COLORREF = rgb(0x32, 0x20, 0x22);
pub const COL_WIPE_BORDER: COLORREF = rgb(0x58, 0x34, 0x38);
pub const COL_WIPE_TEXT: COLORREF = rgb(0xE2, 0x9F, 0x9C);

pub const COL_BTN_SEC_BG: COLORREF = rgb(0x21, 0x2C, 0x3B);
pub const COL_BTN_SEC_HOVER: COLORREF = rgb(0x2B, 0x39, 0x4C);
pub const COL_BTN_SEC_PRESS: COLORREF = rgb(0x1A, 0x23, 0x30);
pub const COL_BTN_SEC_BORDER: COLORREF = rgb(0x3D, 0x4D, 0x63);

pub const COL_BTN_QUIET_BG: COLORREF = rgb(0x16, 0x1E, 0x29);
pub const COL_BTN_QUIET_HOVER: COLORREF = rgb(0x1F, 0x2A, 0x39);
pub const COL_BTN_QUIET_PRESS: COLORREF = rgb(0x13, 0x19, 0x22);
pub const COL_BTN_QUIET_BORDER: COLORREF = rgb(0x2F, 0x3C, 0x4E);

pub const COL_BTN_DANGER_BG: COLORREF = rgb(0x2D, 0x1C, 0x20);
pub const COL_BTN_DANGER_HOVER: COLORREF = rgb(0x41, 0x25, 0x2B);
pub const COL_BTN_DANGER_PRESS: COLORREF = rgb(0x24, 0x15, 0x18);
pub const COL_BTN_DANGER_BORDER: COLORREF = rgb(0x63, 0x34, 0x3B);
pub const COL_BTN_DANGER_TEXT: COLORREF = rgb(0xF4, 0x9E, 0x9B);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Quiet,
    Danger,
    SelfScopeActive,
    BossScopeActive,
}

/// Reusable GDI brush & font bundle owned by a dark dialog window and cleaned up on Drop.
pub struct DarkGdiResources {
    pub br_window: HBRUSH,
    pub br_header: HBRUSH,
    pub br_card: HBRUSH,
    pub br_inset: HBRUSH,
    pub br_input: HBRUSH,
    pub font_title: HFONT,
    pub font_section: HFONT,
    pub font_body: HFONT,
    pub font_body_bold: HFONT,
    pub font_small: HFONT,
    pub font_badge: HFONT,
}

impl DarkGdiResources {
    pub fn new(dpi_scale: f32) -> Self {
        let sx = |v: i32| scale_px(v, dpi_scale);
        let mk_font = |px: i32, weight: i32| unsafe {
            let name = to_wide("Microsoft YaHei UI");
            CreateFontW(
                -sx(px),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                1,
                0,
                0,
                CLEARTYPE_QUALITY.0 as u32,
                0,
                PCWSTR(name.as_ptr()),
            )
        };
        unsafe {
            Self {
                br_window: CreateSolidBrush(COL_BG_WINDOW),
                br_header: CreateSolidBrush(COL_BG_HEADER),
                br_card: CreateSolidBrush(COL_BG_CARD),
                br_inset: CreateSolidBrush(COL_BG_INSET),
                br_input: CreateSolidBrush(COL_BG_INPUT),
                font_title: mk_font(17, 700),
                font_section: mk_font(13, 600),
                font_body: mk_font(13, 400),
                font_body_bold: mk_font(13, 600),
                font_small: mk_font(11, 400),
                font_badge: mk_font(11, 600),
            }
        }
    }
}

impl Drop for DarkGdiResources {
    fn drop(&mut self) {
        unsafe {
            for h in [
                self.br_window.0,
                self.br_header.0,
                self.br_card.0,
                self.br_inset.0,
                self.br_input.0,
                self.font_title.0,
                self.font_section.0,
                self.font_body.0,
                self.font_body_bold.0,
                self.font_small.0,
                self.font_badge.0,
            ] {
                if !h.is_null() {
                    let _ = DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(h));
                }
            }
        }
    }
}

/// Applies Windows 10/11 dark titlebar, seamless dark caption fill, rounded corners, and embedded logo icon.
pub fn apply_dark_window_chrome(hwnd: HWND, caption_color: COLORREF) {
    unsafe {
        if let Ok(hinst) = GetModuleHandleW(None) {
            if let Ok(hicon) = LoadIconW(
                windows::Win32::Foundation::HINSTANCE(hinst.0),
                PCWSTR(1usize as *const u16),
            ) {
                if !hicon.is_invalid() {
                    SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(hicon.0 as isize));
                    SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(hicon.0 as isize));
                }
            }
        }
        let dll = to_wide("dwmapi.dll");
        let Ok(hmod) = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
            return;
        };
        let Some(p) = GetProcAddress(hmod, PCSTR(b"DwmSetWindowAttribute\0".as_ptr())) else {
            return;
        };
        let dwm_set: extern "system" fn(HWND, u32, *const c_void, u32) -> i32 =
            std::mem::transmute(p);

        let dark: u32 = 1;
        let _ = dwm_set(hwnd, 20 /* DWMWA_USE_IMMERSIVE_DARK_MODE */, &dark as *const _ as _, 4);
        let _ = dwm_set(hwnd, 19 /* Win10 1903 fallback */, &dark as *const _ as _, 4);

        let corner: u32 = 2; // DWMWCP_ROUND
        let _ = dwm_set(hwnd, 33 /* DWMWA_WINDOW_CORNER_PREFERENCE */, &corner as *const _ as _, 4);

        let border = COL_BORDER_CARD.0;
        let _ = dwm_set(hwnd, 34 /* DWMWA_BORDER_COLOR */, &border as *const _ as _, 4);

        let cap = caption_color.0;
        let _ = dwm_set(hwnd, 35 /* DWMWA_CAPTION_COLOR */, &cap as *const _ as _, 4);

        let txt = COL_TEXT_PRIMARY.0;
        let _ = dwm_set(hwnd, 36 /* DWMWA_TEXT_COLOR */, &txt as *const _ as _, 4);
    }
}

/// Applies Win10/11 dark scrollbar / combo-box visual theme (`"DarkMode_Explorer"`, `"DarkMode_CFD"`).
pub fn apply_dark_control_theme(hwnd: HWND, sub_app_name: &str) {
    unsafe {
        let dll = to_wide("uxtheme.dll");
        let Ok(hmod) = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
            return;
        };
        let Some(p) = GetProcAddress(hmod, PCSTR(b"SetWindowTheme\0".as_ptr())) else {
            return;
        };
        let set_theme: extern "system" fn(HWND, PCWSTR, PCWSTR) -> i32 = std::mem::transmute(p);
        let name = to_wide(sub_app_name);
        let _ = set_theme(hwnd, PCWSTR(name.as_ptr()), PCWSTR::null());
    }
}

/// Sets a native Edit cue banner (placeholder text when empty).
pub fn set_edit_placeholder(hwnd: HWND, text: &str) {
    const EM_SETCUEBANNER_MSG: u32 = 0x1501;
    let w = to_wide(text);
    unsafe {
        SendMessageW(hwnd, EM_SETCUEBANNER_MSG, WPARAM(1), LPARAM(w.as_ptr() as isize));
    }
}

/// Centers `hwnd` on the work area containing `owner` (or primary monitor if `owner` is null).
pub fn center_window_on_owner(hwnd: HWND, owner: HWND) {
    unsafe {
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return;
        }
        let w = wr.right - wr.left;
        let h = wr.bottom - wr.top;
        let wa = if !owner.0.is_null() {
            let mut or = RECT::default();
            if GetWindowRect(owner, &mut or).is_ok() {
                work_area_near((or.left + or.right) / 2, (or.top + or.bottom) / 2)
            } else {
                primary_work_area()
            }
        } else {
            primary_work_area()
        };
        let x = wa.left + ((wa.right - wa.left - w) / 2).max(0);
        let y = wa.top + ((wa.bottom - wa.top - h) / 2).max(0);
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Draws a filled rounded rectangle with 1px border (safe GDI object cleanup).
pub fn draw_round_box(
    hdc: HDC,
    rc: RECT,
    radius: i32,
    fill: COLORREF,
    border: COLORREF,
) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let old_b = SelectObject(hdc, brush);
        let old_p = SelectObject(hdc, pen);
        let r = (radius * 2).max(0);
        let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, r, r);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
        let _ = DeleteObject(brush);
        let _ = DeleteObject(pen);
    }
}

/// Draws a subtle horizontal 1px divider line.
pub fn draw_hline(hdc: HDC, x1: i32, x2: i32, y: i32, color: COLORREF) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, color);
        let old = SelectObject(hdc, pen);
        let _ = MoveToEx(hdc, x1, y, None);
        let _ = LineTo(hdc, x2, y);
        SelectObject(hdc, old);
        let _ = DeleteObject(pen);
    }
}

/// Draws single-line text with ClearType & transparent background.
pub fn draw_text_line(
    hdc: HDC,
    font: HFONT,
    color: COLORREF,
    rc: RECT,
    text: &str,
    align: u32,
) {
    if text.is_empty() || hdc.0.is_null() {
        return;
    }
    unsafe {
        let old_f = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color);
        let mut w: Vec<u16> = text.encode_utf16().collect();
        let mut r = rc;
        DrawTextW(
            hdc,
            &mut w,
            &mut r,
            windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(
                DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0 | DT_END_ELLIPSIS.0 | align,
            ),
        );
        SelectObject(hdc, old_f);
    }
}

/// Measures single-line text pixel width.
pub fn measure_text_width(hdc: HDC, font: HFONT, text: &str) -> i32 {
    if text.is_empty() || hdc.0.is_null() {
        return 0;
    }
    unsafe {
        let old_f = SelectObject(hdc, font);
        let mut w: Vec<u16> = text.encode_utf16().collect();
        let mut r = RECT::default();
        DrawTextW(
            hdc,
            &mut w,
            &mut r,
            windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(
                DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_CALCRECT.0,
            ),
        );
        SelectObject(hdc, old_f);
        r.right - r.left
    }
}

/// Draws a sleek rounded pill badge and returns its total width.
pub fn draw_pill(
    hdc: HDC,
    font: HFONT,
    x: i32,
    y: i32,
    h: i32,
    pad_x: i32,
    radius: i32,
    text: &str,
    bg: COLORREF,
    border: COLORREF,
    fg: COLORREF,
) -> i32 {
    let tw = measure_text_width(hdc, font, text);
    let w = tw + pad_x * 2;
    let rc = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    draw_round_box(hdc, rc, radius, bg, border);
    draw_text_line(hdc, font, fg, rc, text, DT_CENTER.0);
    w
}

/// Draws a modern rounded owner-drawn button (`BS_OWNERDRAW`).
pub fn draw_dark_button(
    dis: &DRAWITEMSTRUCT,
    text: &str,
    variant: ButtonVariant,
    font: HFONT,
    parent_bg: COLORREF,
    dpi_scale: f32,
    left_align: bool,
) {
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;
    let hot = (dis.itemState.0 & ODS_HOTLIGHT.0) != 0;
    let focused = (dis.itemState.0 & ODS_FOCUS.0) != 0;

    // Clear corners with parent surface color so rounded edges never show white/grey artifacts
    unsafe {
        let bg_br = CreateSolidBrush(parent_bg);
        FillRect(hdc, &rc, bg_br);
        let _ = DeleteObject(bg_br);
    }

    let (fill, border, fg) = if disabled {
        (COL_BG_INSET, COL_BORDER_DIVIDER, COL_TEXT_MUTED)
    } else {
        match variant {
            ButtonVariant::Primary => (
                if pressed {
                    COL_GOLD_PRESS
                } else if hot {
                    COL_GOLD_HOVER
                } else {
                    COL_GOLD
                },
                COL_GOLD_BORDER,
                COL_GOLD_DARK_TEXT,
            ),
            ButtonVariant::Secondary => (
                if pressed {
                    COL_BTN_SEC_PRESS
                } else if hot {
                    COL_BTN_SEC_HOVER
                } else {
                    COL_BTN_SEC_BG
                },
                if focused || hot {
                    COL_GOLD
                } else {
                    COL_BTN_SEC_BORDER
                },
                COL_TEXT_PRIMARY,
            ),
            ButtonVariant::Quiet => (
                if pressed {
                    COL_BTN_QUIET_PRESS
                } else if hot {
                    COL_BTN_QUIET_HOVER
                } else {
                    COL_BTN_QUIET_BG
                },
                if focused || hot {
                    COL_GOLD_PILL_BORDER
                } else {
                    COL_BTN_QUIET_BORDER
                },
                if hot { COL_TEXT_PRIMARY } else { COL_TEXT_SECONDARY },
            ),
            ButtonVariant::Danger => (
                if pressed {
                    COL_BTN_DANGER_PRESS
                } else if hot {
                    COL_BTN_DANGER_HOVER
                } else {
                    COL_BTN_DANGER_BG
                },
                if hot { COL_BTN_DANGER_TEXT } else { COL_BTN_DANGER_BORDER },
                COL_BTN_DANGER_TEXT,
            ),
            ButtonVariant::SelfScopeActive => (COL_SELF_BG, COL_SELF_BORDER, COL_SELF_TEXT),
            ButtonVariant::BossScopeActive => (COL_BOSS_BG, COL_BOSS_BORDER, COL_BOSS_TEXT),
        }
    };

    let radius = scale_px(6, dpi_scale);
    draw_round_box(hdc, rc, radius, fill, border);

    let pad = scale_px(10, dpi_scale);
    let text_rc = if left_align {
        RECT {
            left: rc.left + pad,
            top: rc.top,
            right: rc.right - pad,
            bottom: rc.bottom,
        }
    } else {
        RECT {
            left: rc.left + scale_px(4, dpi_scale),
            top: rc.top + if pressed && !disabled { 1 } else { 0 },
            right: rc.right - scale_px(4, dpi_scale),
            bottom: rc.bottom,
        }
    };
    draw_text_line(
        hdc,
        font,
        fg,
        text_rc,
        text,
        if left_align { DT_LEFT.0 } else { DT_CENTER.0 },
    );
}

/// Draws a sleek custom dark checkbox (`BS_OWNERDRAW`) with an antique-gold checkmark box.
pub fn draw_dark_checkbox(
    dis: &DRAWITEMSTRUCT,
    text: &str,
    checked: bool,
    font: HFONT,
    parent_bg: COLORREF,
    dpi_scale: f32,
) {
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0;

    unsafe {
        let bg_br = CreateSolidBrush(parent_bg);
        FillRect(hdc, &rc, bg_br);
        let _ = DeleteObject(bg_br);
    }

    let box_sz = scale_px(15, dpi_scale);
    let cy = (rc.top + rc.bottom) / 2;
    let box_rc = RECT {
        left: rc.left + 1,
        top: cy - box_sz / 2,
        right: rc.left + 1 + box_sz,
        bottom: cy - box_sz / 2 + box_sz,
    };

    let (fill, border) = if disabled {
        (COL_BG_INSET, COL_BORDER_DIVIDER)
    } else if checked {
        (COL_GOLD, COL_GOLD_BORDER)
    } else {
        (COL_BG_INPUT, COL_BORDER_INPUT)
    };
    draw_round_box(hdc, box_rc, scale_px(4, dpi_scale), fill, border);

    if checked {
        unsafe {
            let pen: HPEN = CreatePen(
                PS_SOLID,
                scale_px(2, dpi_scale).max(2),
                if disabled { COL_TEXT_MUTED } else { COL_GOLD_DARK_TEXT },
            );
            let old_p = SelectObject(hdc, pen);
            let x0 = box_rc.left + scale_px(3, dpi_scale);
            let y0 = box_rc.top + box_sz / 2;
            let x1 = box_rc.left + scale_px(6, dpi_scale);
            let y1 = box_rc.bottom - scale_px(4, dpi_scale);
            let x2 = box_rc.right - scale_px(3, dpi_scale);
            let y2 = box_rc.top + scale_px(4, dpi_scale);
            let _ = MoveToEx(hdc, x0, y0, None);
            let _ = LineTo(hdc, x1, y1);
            let _ = LineTo(hdc, x2, y2);
            SelectObject(hdc, old_p);
            let _ = DeleteObject(pen);
        }
    }

    let text_rc = RECT {
        left: box_rc.right + scale_px(8, dpi_scale),
        top: rc.top,
        right: rc.right,
        bottom: rc.bottom,
    };
    let fg = if disabled {
        COL_TEXT_MUTED
    } else if checked {
        COL_TEXT_PRIMARY
    } else {
        COL_TEXT_SECONDARY
    };
    draw_text_line(hdc, font, fg, text_rc, text, DT_LEFT.0);
}

/// Draws a standard dark listbox row background with optional gold selection strip and subtle divider.
pub fn draw_dark_list_row_bg(
    hdc: HDC,
    rc: RECT,
    index: usize,
    selected: bool,
    dpi_scale: f32,
) {
    let bg = if selected {
        COL_BG_ROW_SEL
    } else if index % 2 == 1 {
        COL_BG_ROW_ALT
    } else {
        COL_BG_INPUT
    };
    unsafe {
        let br = CreateSolidBrush(bg);
        FillRect(hdc, &rc, br);
        let _ = DeleteObject(br);
    }
    if selected {
        let strip = RECT {
            left: rc.left,
            top: rc.top + scale_px(3, dpi_scale),
            right: rc.left + scale_px(3, dpi_scale),
            bottom: rc.bottom - scale_px(3, dpi_scale),
        };
        unsafe {
            let br = CreateSolidBrush(COL_GOLD);
            FillRect(hdc, &strip, br);
            let _ = DeleteObject(br);
        }
    }
    draw_hline(hdc, rc.left + scale_px(8, dpi_scale), rc.right - scale_px(8, dpi_scale), rc.bottom - 1, COL_BORDER_DIVIDER);
}

// A hidden CBS_DROPDOWNLIST often paints its border and arrow only. Read the
// real selection and font from the preview control; fail if the selection is
// absent instead of substituting a default label.
fn render_combo_selection(child: HWND, dc: HDC) -> bool {
    use windows::Win32::UI::Controls::{GetComboBoxInfo, COMBOBOXINFO};
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetWindowTextW, CB_GETCURSEL, WM_GETFONT};
    unsafe {
        let mut class = [0u16; 32];
        let n = GetClassNameW(child, &mut class) as usize;
        if !String::from_utf16_lossy(&class[..n]).eq_ignore_ascii_case("combobox") {
            return true;
        }
        let mut info = COMBOBOXINFO {
            cbSize: std::mem::size_of::<COMBOBOXINFO>() as u32,
            ..Default::default()
        };
        let mut label = [0u16; 260];
        let count = GetWindowTextW(child, &mut label);
        if count <= 0 || SendMessageW(child, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0 < 0
            || GetComboBoxInfo(child, &mut info).is_err()
        {
            return false;
        }
        let font = HFONT(SendMessageW(child, WM_GETFONT, WPARAM(0), LPARAM(0)).0 as _);
        let text = String::from_utf16_lossy(&label[..count as usize]);
        let mut area = info.rcItem;
        area.left += 2;
        draw_text_line(dc, font, COL_TEXT_PRIMARY, area, &text, 0);
        true
    }
}

/// Captures a live Win32 window's full client rendering to a PNG file (for visual CI inspection).
pub fn capture_hwnd_to_png(hwnd: HWND, out_path: &Path) -> Result<()> {
    unsafe {
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc)?;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        let screen_dc = windows::Win32::Graphics::Gdi::GetDC(HWND::default());
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        let old_bmp = SelectObject(mem_dc, bmp);

        // Draw hidden dialogs directly. WM_PRINT on a whole hidden top-level
        // window may shift its children by the caption height on Windows.
        use windows::Win32::Graphics::Gdi::{IntersectClipRect, RestoreDC, SaveDC, SetViewportOrgEx};
        let target = WPARAM(mem_dc.0 as usize);
        SendMessageW(hwnd, WM_PRINTCLIENT, target, LPARAM(PRF_CLIENT as isize));
        let items = crate::dialog_layout::children(hwnd, true);
        let mut fits = !items.is_empty();
        for (child, rect) in items.into_iter().rev() {
            fits &= rect.left >= 0 && rect.top >= 0 && rect.right <= w && rect.bottom <= h;
            let saved = SaveDC(mem_dc);
            let _ = IntersectClipRect(mem_dc, rect.left, rect.top, rect.right, rect.bottom);
            let _ = SetViewportOrgEx(mem_dc, rect.left, rect.top, None);
            SendMessageW(child, WM_PRINT, target, LPARAM(
                (PRF_CLIENT | PRF_CHILDREN | PRF_ERASEBKGND | PRF_NONCLIENT) as isize,
            ));
            fits &= render_combo_selection(child, mem_dc);
            let _ = RestoreDC(mem_dc, saved);
        }

        // Deselect bitmap before GetDIBits per Win32 contract
        SelectObject(mem_dc, old_bmp);

        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down BGRA
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        let got = GetDIBits(
            mem_dc,
            bmp,
            0,
            h as u32,
            Some(pixels.as_mut_ptr() as *mut c_void),
            &mut bi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);
        let _ = windows::Win32::Graphics::Gdi::ReleaseDC(HWND::default(), screen_dc);

        if !fits {
            return Err(anyhow!("Missing, empty or clipped controls in {}", out_path.display()));
        }
        if got != h || !pixels.chunks_exact(4).any(|p| p[..3] != pixels[..3]) {
            return Err(anyhow!("Incomplete or blank Win32 preview"));
        }
        // Force alpha = 255 for opaque GDI windows
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let ctx = D2dContext::new()?;
        ctx.save_bgra_png(w as u32, h as u32, &pixels, out_path)?;
        Ok(())
    }
}

/// Right-aligned helper text inside a listbox row.
pub fn draw_list_row_right_tag(
    hdc: HDC,
    font: HFONT,
    rc: RECT,
    right_margin: i32,
    text: &str,
    color: COLORREF,
) {
    let tr = RECT {
        left: rc.left,
        top: rc.top,
        right: rc.right - right_margin,
        bottom: rc.bottom,
    };
    draw_text_line(hdc, font, color, tr, text, DT_RIGHT.0);
}

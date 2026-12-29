//! Work-area fitting and child placement for fixed native settings dialogs.
//! Windows draws the title bar at the monitor DPI. Scale only the client.
use crate::dark_theme::{center_window_on_owner, DarkGdiResources};
use crate::window_util::{scale_px, work_area_near};
use std::rc::Rc;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, InvalidateRect};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::*;

fn fit(
    area: RECT,
    client: (i32, i32),
    dpi: u32,
    frame: (i32, i32),
    anchor: Option<(i32, i32)>,
) -> (RECT, f32) {
    let (w, h) = (area.right - area.left, area.bottom - area.top);
    let scale = (dpi as f32 / 96.)
        .min((w - frame.0 - 12).max(1) as f32 / client.0 as f32)
        .min((h - frame.1 - 12).max(1) as f32 / client.1 as f32);
    let width = scale_px(client.0, scale) + frame.0;
    let height = scale_px(client.1, scale) + frame.1;
    let (x, y) = anchor.unwrap_or((area.left + (w - width) / 2, area.top + (h - height) / 2));
    let left = x.clamp(area.left, (area.right - width).max(area.left));
    let top = y.clamp(area.top, (area.bottom - height).max(area.top));
    (
        RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        },
        scale,
    )
}

fn place(
    hwnd: HWND,
    client: (i32, i32),
    suggested: Option<(RECT, u32)>,
    center: bool,
) -> windows::core::Result<f32> {
    unsafe {
        let mut current = RECT::default();
        GetWindowRect(hwnd, &mut current)?;
        let (r, dpi) = suggested.unwrap_or_else(|| (current, GetDpiForWindow(hwnd).max(96)));
        let area = work_area_near((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        let mut frame = RECT::default();
        let style = WINDOW_STYLE(GetWindowLongW(hwnd, GWL_STYLE) as u32);
        AdjustWindowRectExForDpi(&mut frame, style, false, Default::default(), dpi)?;
        let (pos, scale) = fit(
            area,
            client,
            dpi,
            (frame.right - frame.left, frame.bottom - frame.top),
            (!center).then_some((r.left, r.top)),
        );
        if current != pos {
            SetWindowPos(
                hwnd,
                HWND::default(),
                pos.left,
                pos.top,
                pos.right - pos.left,
                pos.bottom - pos.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        Ok(scale)
    }
}

pub(crate) fn initial(hwnd: HWND, owner: HWND, client: (i32, i32)) -> Option<f32> {
    center_window_on_owner(hwnd, owner);
    match place(hwnd, client, None, true) {
        Ok(scale) => Some(scale),
        Err(_) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            None
        }
    }
}

// Direct children only. A combo box paints its own edit field and drop arrow.
pub(crate) fn children(hwnd: HWND, visible_only: bool) -> Vec<(HWND, RECT)> {
    let mut list = Vec::new();
    unsafe {
        let mut top = POINT::default();
        if !ClientToScreen(hwnd, &mut top).as_bool() {
            return list;
        }
        let mut next = GetWindow(hwnd, GW_CHILD);
        while let Ok(child) = next {
            next = GetWindow(child, GW_HWNDNEXT);
            if visible_only && GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE.0 == 0 {
                continue;
            }
            let mut r = RECT::default();
            if GetWindowRect(child, &mut r).is_ok() {
                r.left -= top.x;
                r.right -= top.x;
                r.top -= top.y;
                r.bottom -= top.y;
                list.push((child, r));
            }
        }
    }
    list
}

#[derive(Clone)]
pub(crate) struct Layout {
    size: (i32, i32),
    initial: f32,
    controls: Rc<[(HWND, RECT)]>,
}

impl Layout {
    pub(crate) fn capture(hwnd: HWND, size: (i32, i32), initial: f32) -> Self {
        Self {
            size,
            initial,
            controls: children(hwnd, false).into(),
        }
    }

    // Dispatch window messages without a borrow of the dialog's thread-local
    // state. The new font set stays alive until it replaces the previous one.
    pub(crate) fn resize(
        &self,
        hwnd: HWND,
        suggested: Option<(RECT, u32)>,
        old: f32,
    ) -> Option<(f32, DarkGdiResources)> {
        let scale = place(hwnd, self.size, suggested, false).ok()?;
        if (old - scale).abs() < 0.0001 {
            return None;
        }
        let resources = DarkGdiResources::new(scale);
        let coord = |v| scale_px(v, scale / self.initial);
        unsafe {
            for &(child, rect) in self.controls.iter() {
                SendMessageW(
                    child,
                    WM_SETFONT,
                    WPARAM(resources.font_body.0 as usize),
                    LPARAM(0),
                );
                let _ = SetWindowPos(
                    child,
                    HWND::default(),
                    coord(rect.left),
                    coord(rect.top),
                    coord(rect.right) - coord(rect.left),
                    coord(rect.bottom) - coord(rect.top),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let _ = InvalidateRect(hwnd, None, false);
        }
        Some((scale, resources))
    }
}

#[test]
fn native_dialogs_reserve_the_real_title_bar_even_on_short_high_dpi_screens() {
    for (width, height, dpi) in [
        (1024, 560, 96),
        (1366, 700, 144),
        (1920, 1000, 192),
        (2560, 1360, 144),
    ] {
        let work = RECT {
            left: -width,
            top: 22,
            right: 0,
            bottom: height + 22,
        };
        let frame = (scale_px(6, dpi as f32 / 96.), scale_px(34, dpi as f32 / 96.));
        for size in [(570, 608), (916, 640)] {
            for anchor in [None, Some((-9000, 9000))] {
                let (r, s) = fit(work, size, dpi, frame, anchor);
                assert!(
                    r.left >= work.left
                        && r.top >= work.top
                        && r.right <= work.right
                        && r.bottom <= work.bottom
                );
                assert_eq!(r.bottom - r.top - frame.1, scale_px(size.1, s));
                assert_eq!(r.right - r.left - frame.0, scale_px(size.0, s));
                assert!(s > 0.75 && s <= dpi as f32 / 96.);
            }
        }
    }
}

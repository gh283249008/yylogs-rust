use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, TrackPopupMenu, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
};
use yysls_domain::combat_model::{OverlayActorRow, OverlayEncounterView};

use crate::d2d::{
    align_center, align_left, align_right, parse_hex_color, rgba, weight_bold, weight_normal,
    weight_semibold, D2dContext, LayeredSurface,
};
use crate::window_util::to_wide;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MainOverlayColumnPrefs {
    #[serde(default)]
    pub show_given: bool,
    #[serde(default)]
    pub show_taken: bool,
}

impl MainOverlayColumnPrefs {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        let _ = yysls_storage::atomic_write_json(path, self, false);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainOverlayMenuAction {
    ToggleGiven,
    ToggleTaken,
    ToggleLock,
    HideWindow,
}

pub fn show_main_overlay_context_menu(
    hwnd: HWND,
    screen_pt: POINT,
    show_given: bool,
    show_taken: bool,
    locked: bool,
) -> Option<MainOverlayMenuAction> {
    const CMD_GIVEN: usize = 301;
    const CMD_TAKEN: usize = 302;
    const CMD_LOCK: usize = 303;
    const CMD_HIDE: usize = 304;
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let add = |id: usize, text: &str, checked: bool| {
            let w = to_wide(text);
            let flags = if checked {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
        };
        add(CMD_GIVEN, "显示 Given（提供增伤秒伤）", show_given);
        add(CMD_TAKEN, "显示 Taken（受到增伤秒伤）", show_taken);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        add(CMD_LOCK, "锁定 / 鼠标穿透", locked);
        add(CMD_HIDE, "隐藏悬浮窗", false);

        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            screen_pt.x,
            screen_pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        match cmd.0 as usize {
            CMD_GIVEN => Some(MainOverlayMenuAction::ToggleGiven),
            CMD_TAKEN => Some(MainOverlayMenuAction::ToggleTaken),
            CMD_LOCK => Some(MainOverlayMenuAction::ToggleLock),
            CMD_HIDE => Some(MainOverlayMenuAction::HideWindow),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainOverlayTab {
    Damage,
    Qi,
}

#[derive(Debug, Clone)]
pub struct MainOverlayState {
    pub mode: String, // "live" | "replay"
    pub locked: bool,
    pub tab: MainOverlayTab,
    pub show_given: bool,
    pub show_taken: bool,
    pub scroll_offset: usize,
    pub service_message: String,
    pub service_detail: String,
    pub view: Option<OverlayEncounterView>,
}

impl Default for MainOverlayState {
    fn default() -> Self {
        Self {
            mode: "live".to_string(),
            locked: false,
            tab: MainOverlayTab::Damage,
            show_given: false,
            show_taken: false,
            scroll_offset: 0,
            service_message: "等待采集服务启动".to_string(),
            service_detail: String::new(),
            view: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainOverlayHit {
    DragHeader,
    TabDamage,
    TabQi,
    ToggleLock,
    HideWindow,
    ToggleGiven,
    ToggleTaken,
    ResizeBottomRight,
    Body,
}

fn footer_transfer_pill_rects(w: f32, h: f32) -> (D2D_RECT_F, D2D_RECT_F) {
    // Anchored cleanly to the left of the footer right-aligned total DPS (~106px slot).
    let y0 = h - 23.0;
    let y1 = h - 5.0;
    let taken_r = w - 122.0;
    let taken_l = taken_r - 58.0;
    let given_r = taken_l - 6.0;
    let given_l = given_r - 58.0;
    (
        D2D_RECT_F {
            left: given_l,
            top: y0,
            right: given_r,
            bottom: y1,
        },
        D2D_RECT_F {
            left: taken_l,
            top: y0,
            right: taken_r,
            bottom: y1,
        },
    )
}

fn rect_contains(r: D2D_RECT_F, x: i32, y: i32) -> bool {
    let fx = x as f32;
    let fy = y as f32;
    fx >= r.left && fx <= r.right && fy >= r.top && fy <= r.bottom
}

pub fn hit_test_main_overlay(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    locked: bool,
    tab: MainOverlayTab,
) -> MainOverlayHit {
    if !locked && x >= w - 18 && y >= h - 18 {
        return MainOverlayHit::ResizeBottomRight;
    }
    if !locked && tab == MainOverlayTab::Damage {
        let (given_rect, taken_rect) = footer_transfer_pill_rects(w as f32, h as f32);
        if rect_contains(given_rect, x, y) {
            return MainOverlayHit::ToggleGiven;
        }
        if rect_contains(taken_rect, x, y) {
            return MainOverlayHit::ToggleTaken;
        }
    }
    if y >= 0 && y <= 34 {
        // Right buttons: Hide [w-34..w-6], Lock [w-66..w-38], Qi tab [w-128..w-72], DPS tab [w-198..w-132]
        if x >= w - 34 && x <= w - 4 {
            return MainOverlayHit::HideWindow;
        }
        if x >= w - 66 && x <= w - 36 {
            return MainOverlayHit::ToggleLock;
        }
        if x >= w - 128 && x <= w - 70 {
            return MainOverlayHit::TabQi;
        }
        if x >= w - 202 && x <= w - 132 {
            return MainOverlayHit::TabDamage;
        }
        return MainOverlayHit::DragHeader;
    }
    MainOverlayHit::Body
}

pub fn format_signed_transfer(v: Option<f64>, sign: char) -> (String, bool) {
    match v {
        Some(n) if n.is_finite() => {
            let r = n.abs().round();
            if r < 1.0 {
                ("0".to_string(), false)
            } else {
                (format!("{sign}{}", format_int_commas(r)), true)
            }
        }
        _ => ("—".to_string(), false),
    }
}

pub fn format_int_commas(v: f64) -> String {
    if !v.is_finite() {
        return "—".to_string();
    }
    let neg = v < 0.0;
    let n = v.abs().round() as u64;
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn render_main_overlay(
    ctx: &D2dContext,
    surface: &mut LayeredSurface,
    width: u32,
    height: u32,
    state: &MainOverlayState,
) -> Result<()> {
    surface.ensure_size(ctx, width, height)?;
    let w = width as f32;
    let h = height as f32;

    let fmt_title = ctx.text_format("Microsoft YaHei UI", 13.0, weight_bold(), align_left(), true)?;
    let fmt_tab = ctx.text_format("Microsoft YaHei UI", 11.5, weight_semibold(), align_center(), true)?;
    let fmt_hdr_l = ctx.text_format("Microsoft YaHei UI", 11.0, weight_semibold(), align_left(), true)?;
    let fmt_hdr_r = ctx.text_format("Microsoft YaHei UI", 11.0, weight_semibold(), align_right(), true)?;
    let fmt_name = ctx.text_format("Microsoft YaHei UI", 12.5, weight_semibold(), align_left(), true)?;
    let fmt_school = ctx.text_format("Microsoft YaHei UI", 10.0, weight_normal(), align_left(), true)?;
    let fmt_num = ctx.text_format("Segoe UI", 12.5, weight_bold(), align_right(), true)?;
    let fmt_sub = ctx.text_format("Microsoft YaHei UI", 11.0, weight_normal(), align_left(), true)?;
    let fmt_foot_r = ctx.text_format("Segoe UI", 12.5, weight_bold(), align_right(), true)?;
    let fmt_chip = ctx.text_format("Segoe UI", 10.5, weight_semibold(), align_left(), true)?;

    surface.begin();

    // Outer translucent card
    let bg_rect = D2D_RECT_F {
        left: 0.5,
        top: 0.5,
        right: w - 0.5,
        bottom: h - 0.5,
    };
    surface.fill_rounded(bg_rect, 6.0, rgba(13, 18, 28, 0.88));
    surface.stroke_rounded(
        bg_rect,
        6.0,
        if state.locked {
            rgba(181, 199, 223, 0.18)
        } else {
            rgba(232, 189, 105, 0.42)
        },
        1.0,
    );

    // Header bar (height 34)
    let hdr_rect = D2D_RECT_F {
        left: 1.0,
        top: 1.0,
        right: w - 1.0,
        bottom: 34.0,
    };
    if let Ok(grad) = surface.linear_gradient_v(
        1.0,
        34.0,
        &[
            (0.0, rgba(24, 32, 47, 0.96)),
            (1.0, rgba(16, 22, 34, 0.94)),
        ],
    ) {
        unsafe {
            surface.rt.FillRectangle(&hdr_rect, &grad);
        }
    }
    surface.draw_line(1.0, 34.0, w - 1.0, 34.0, rgba(232, 189, 105, 0.35), 1.0);

    // Left title: duration + boss name or service status
    let (dur_text, title_text) = if let Some(ref view) = state.view {
        let mode_prefix = if state.mode == "replay" { "回放 · " } else { "" };
        (
            format!("{}{}", mode_prefix, view.duration_text),
            view.title.clone(),
        )
    } else {
        (state.service_message.clone(), String::new())
    };
    let left_limit = (w - 210.0).max(120.0);
    let combined_title = if title_text.is_empty() {
        dur_text
    } else {
        format!("{dur_text}  ·  {title_text}")
    };
    surface.draw_text_shadowed(
        &combined_title,
        &fmt_title,
        D2D_RECT_F {
            left: 12.0,
            top: 4.0,
            right: left_limit,
            bottom: 31.0,
        },
        rgba(246, 224, 173, 1.0),
    );

    // Tabs & Header buttons
    let tab_dmg_rect = D2D_RECT_F {
        left: w - 202.0,
        top: 6.0,
        right: w - 134.0,
        bottom: 28.0,
    };
    let tab_qi_rect = D2D_RECT_F {
        left: w - 128.0,
        top: 6.0,
        right: w - 72.0,
        bottom: 28.0,
    };
    let lock_rect = D2D_RECT_F {
        left: w - 66.0,
        top: 6.0,
        right: w - 38.0,
        bottom: 28.0,
    };
    let hide_rect = D2D_RECT_F {
        left: w - 34.0,
        top: 6.0,
        right: w - 8.0,
        bottom: 28.0,
    };

    let draw_pill = |rect: D2D_RECT_F, label: &str, active: bool| {
        if active {
            surface.fill_rounded(rect, 4.0, rgba(232, 189, 105, 0.22));
            surface.stroke_rounded(rect, 4.0, rgba(232, 189, 105, 0.72), 1.0);
            surface.draw_text(label, &fmt_tab, rect, rgba(255, 238, 194, 1.0));
        } else {
            surface.fill_rounded(rect, 4.0, rgba(255, 255, 255, 0.05));
            surface.draw_text(label, &fmt_tab, rect, rgba(185, 198, 214, 0.9));
        }
    };
    draw_pill(tab_dmg_rect, "伤害/rDPS", state.tab == MainOverlayTab::Damage);
    draw_pill(tab_qi_rect, "真气", state.tab == MainOverlayTab::Qi);
    draw_pill(lock_rect, if state.locked { "锁" } else { "开" }, state.locked);
    draw_pill(hide_rect, "—", false);

    // Table header row (y: 36..58)
    let col_hdr_y0 = 36.0;
    let col_hdr_y1 = 58.0;
    surface.fill_rect(
        D2D_RECT_F {
            left: 1.0,
            top: col_hdr_y0,
            right: w - 1.0,
            bottom: col_hdr_y1,
        },
        rgba(9, 13, 20, 0.68),
    );

    // Dynamic column layout (right-to-left) so optional Given/Taken never collide with names
    let show_given = state.tab == MainOverlayTab::Damage && state.show_given;
    let show_taken = state.tab == MainOverlayTab::Damage && state.show_taken;

    let base_total_w = 84.0f32;
    let base_pct_w = 56.0f32;
    let base_dps_w = if state.tab == MainOverlayTab::Damage { 70.0f32 } else { 78.0f32 };
    let base_taken_w = if show_taken { 68.0f32 } else { 0.0f32 };
    let base_given_w = if show_given { 68.0f32 } else { 0.0f32 };
    let base_rdps_w = if state.tab == MainOverlayTab::Damage { 72.0f32 } else { 0.0f32 };
    let base_gap = 6.0f32;
    let gap_count = 2.0
        + if state.tab == MainOverlayTab::Damage { 1.0 } else { 0.0 }
        + if show_given { 1.0 } else { 0.0 }
        + if show_taken { 1.0 } else { 0.0 };
    let raw_num_w = base_total_w
        + base_pct_w
        + base_dps_w
        + base_taken_w
        + base_given_w
        + base_rdps_w
        + gap_count * base_gap;
    let avail_for_nums = (w - 148.0).max(200.0);
    let scale = if raw_num_w > avail_for_nums {
        (avail_for_nums / raw_num_w).clamp(0.76, 1.0)
    } else {
        1.0
    };

    let total_w = base_total_w * scale;
    let pct_w = base_pct_w * scale;
    let dps_w = base_dps_w * scale;
    let taken_w = base_taken_w * scale;
    let given_w = base_given_w * scale;
    let rdps_w = base_rdps_w * scale;
    let gap = base_gap * scale;

    let col_total_r = w - 12.0;
    let col_pct_r = col_total_r - total_w - gap;
    let col_dps_r = col_pct_r - pct_w - gap;
    let mut cursor_r = col_dps_r - dps_w - gap;
    let col_taken_r = if show_taken {
        let r = cursor_r;
        cursor_r -= taken_w + gap;
        Some(r)
    } else {
        None
    };
    let col_given_r = if show_given {
        let r = cursor_r;
        cursor_r -= given_w + gap;
        Some(r)
    } else {
        None
    };
    let col_rdps_r = cursor_r;
    let name_right = if state.tab == MainOverlayTab::Damage {
        (col_rdps_r - rdps_w - 6.0).max(112.0)
    } else {
        (col_dps_r - dps_w - 6.0).max(112.0)
    };

    let hdr_c = rgba(168, 184, 204, 0.9);
    surface.draw_text(
        "角色 / 流派",
        &fmt_hdr_l,
        D2D_RECT_F {
            left: 12.0,
            top: col_hdr_y0,
            right: name_right,
            bottom: col_hdr_y1,
        },
        hdr_c,
    );
    if state.tab == MainOverlayTab::Damage {
        surface.draw_text(
            "rDPS",
            &fmt_hdr_r,
            D2D_RECT_F {
                left: col_rdps_r - rdps_w,
                top: col_hdr_y0,
                right: col_rdps_r,
                bottom: col_hdr_y1,
            },
            rgba(246, 214, 140, 0.95),
        );
        if let Some(gr) = col_given_r {
            surface.draw_text(
                "Given",
                &fmt_hdr_r,
                D2D_RECT_F {
                    left: gr - given_w,
                    top: col_hdr_y0,
                    right: gr,
                    bottom: col_hdr_y1,
                },
                rgba(130, 224, 178, 0.95),
            );
        }
        if let Some(tr) = col_taken_r {
            surface.draw_text(
                "Taken",
                &fmt_hdr_r,
                D2D_RECT_F {
                    left: tr - taken_w,
                    top: col_hdr_y0,
                    right: tr,
                    bottom: col_hdr_y1,
                },
                rgba(242, 152, 152, 0.95),
            );
        }
        surface.draw_text(
            "秒伤",
            &fmt_hdr_r,
            D2D_RECT_F {
                left: col_dps_r - dps_w,
                top: col_hdr_y0,
                right: col_dps_r,
                bottom: col_hdr_y1,
            },
            hdr_c,
        );
        surface.draw_text(
            "占比",
            &fmt_hdr_r,
            D2D_RECT_F {
                left: col_pct_r - pct_w,
                top: col_hdr_y0,
                right: col_pct_r,
                bottom: col_hdr_y1,
            },
            hdr_c,
        );
        surface.draw_text(
            "伤害",
            &fmt_hdr_r,
            D2D_RECT_F {
                left: col_total_r - total_w,
                top: col_hdr_y0,
                right: col_total_r,
                bottom: col_hdr_y1,
            },
            hdr_c,
        );
    } else {
        surface.draw_text(
            "真气秒伤",
            &fmt_hdr_r,
            D2D_RECT_F {
                left: col_dps_r - dps_w,
                top: col_hdr_y0,
                right: col_dps_r,
                bottom: col_hdr_y1,
            },
            rgba(136, 224, 245, 0.95),
        );
        surface.draw_text(
            "占比",
            &fmt_hdr_r,
            D2D_RECT_F {
                left: col_pct_r - pct_w,
                top: col_hdr_y0,
                right: col_pct_r,
                bottom: col_hdr_y1,
            },
            hdr_c,
        );
        surface.draw_text(
            "真气输出",
            &fmt_hdr_r,
            D2D_RECT_F {
                left: col_total_r - total_w,
                top: col_hdr_y0,
                right: col_total_r,
                bottom: col_hdr_y1,
            },
            hdr_c,
        );
    }

    // Actor rows
    let footer_h = 28.0;
    let body_top = 60.0;
    let body_bottom = (h - footer_h - 2.0).max(body_top);
    let row_h = 27.0;
    let row_gap = 2.0;

    if let Some(ref view) = state.view {
        let mut rows: Vec<&OverlayActorRow> = view
            .actors
            .iter()
            .filter(|a| !(state.tab == MainOverlayTab::Qi && a.is_mechanic))
            .collect();

        if state.tab == MainOverlayTab::Damage {
            rows.sort_by(|a, b| {
                let va = a.rdps.or(a.dps).unwrap_or(a.damage);
                let vb = b.rdps.or(b.dps).unwrap_or(b.damage);
                vb.partial_cmp(&va).unwrap_or(std::cmp::Ordering::Equal)
            });
        } else {
            rows.sort_by(|a, b| {
                let va = a.qi_damage.unwrap_or(-1.0);
                let vb = b.qi_damage.unwrap_or(-1.0);
                vb.partial_cmp(&va).unwrap_or(std::cmp::Ordering::Equal)
            });
        }

        let max_metric = if state.tab == MainOverlayTab::Damage {
            rows.iter()
                .map(|a| a.rdps.or(a.dps).unwrap_or(a.damage))
                .fold(0.0f64, f64::max)
                .max(1.0)
        } else {
            rows.iter()
                .filter_map(|a| a.qi_damage)
                .fold(0.0f64, f64::max)
                .max(1.0)
        };
        let total_qi: f64 = rows.iter().filter_map(|a| a.qi_damage).sum();
        let total_rows = rows.len();
        let visible_rows = (((body_bottom - body_top) + row_gap) / (row_h + row_gap))
            .floor()
            .max(1.0) as usize;
        let max_scroll = total_rows.saturating_sub(visible_rows);
        let start_idx = state.scroll_offset.min(max_scroll);
        let end_idx = (start_idx + visible_rows).min(total_rows);
        let has_scrollbar = total_rows > visible_rows;
        let row_right_margin = if has_scrollbar { 11.0 } else { 6.0 };

        let mut y = body_top;
        for row in &rows[start_idx..end_idx] {
            if y + row_h > body_bottom {
                break;
            }
            let bar_rect = D2D_RECT_F {
                left: 6.0,
                top: y,
                right: w - row_right_margin,
                bottom: y + row_h,
            };
            surface.fill_rounded(bar_rect, 3.0, rgba(22, 30, 44, 0.55));

            let ratio = if state.tab == MainOverlayTab::Damage {
                (row.rdps.or(row.dps).unwrap_or(row.damage) / max_metric).clamp(0.0, 1.0)
            } else {
                (row.qi_damage.unwrap_or(0.0) / max_metric).clamp(0.0, 1.0)
            };
            let gauge_w = ((w - 6.0 - row_right_margin) * ratio as f32).max(2.0);
            let gauge_color = if state.tab == MainOverlayTab::Qi {
                rgba(58, 146, 178, 0.62)
            } else {
                parse_hex_color(&row.school_color, 0.58)
            };
            let gauge_hi = if state.tab == MainOverlayTab::Qi {
                rgba(116, 212, 238, 0.85)
            } else {
                parse_hex_color(&row.school_color, 0.92)
            };
            let gauge_rect = D2D_RECT_F {
                left: 6.0,
                top: y,
                right: 6.0 + gauge_w,
                bottom: y + row_h,
            };
            surface.fill_rounded(gauge_rect, 3.0, gauge_color);
            surface.fill_rect(
                D2D_RECT_F {
                    left: 6.0,
                    top: y + row_h - 2.0,
                    right: 6.0 + gauge_w,
                    bottom: y + row_h,
                },
                gauge_hi,
            );

            // Name (always white per 0.5.12 UI verification contract)
            let name_w = ctx.measure_text_width(&row.name, &fmt_name).min(name_right - 16.0);
            surface.draw_text_shadowed(
                &row.name,
                &fmt_name,
                D2D_RECT_F {
                    left: 12.0,
                    top: y,
                    right: (12.0 + name_w + 4.0).min(name_right),
                    bottom: y + row_h,
                },
                rgba(255, 255, 255, 1.0),
            );
            if let Some(ref school) = row.school_name {
                let sx = 18.0 + name_w;
                if sx + 28.0 < name_right {
                    surface.draw_text(
                        school,
                        &fmt_school,
                        D2D_RECT_F {
                            left: sx,
                            top: y + 1.0,
                            right: name_right,
                            bottom: y + row_h,
                        },
                        rgba(220, 232, 245, 0.82),
                    );
                }
            }

            if state.tab == MainOverlayTab::Damage {
                let rdps_str = row.rdps.map(format_int_commas).unwrap_or_else(|| "—".into());
                let dps_str = row.dps.map(format_int_commas).unwrap_or_else(|| "—".into());
                let pct_str = row
                    .damage_percent
                    .map(|p| format!("{p:.1}%"))
                    .unwrap_or_else(|| "0.0%".into());
                let dmg_str = format_int_commas(row.damage);

                surface.draw_text_shadowed(
                    &rdps_str,
                    &fmt_num,
                    D2D_RECT_F {
                        left: col_rdps_r - rdps_w,
                        top: y,
                        right: col_rdps_r,
                        bottom: y + row_h,
                    },
                    rgba(255, 232, 166, 1.0),
                );
                if let Some(gr) = col_given_r {
                    let (given_str, nonzero) = format_signed_transfer(row.dps_given, '+');
                    surface.draw_text_shadowed(
                        &given_str,
                        &fmt_num,
                        D2D_RECT_F {
                            left: gr - given_w,
                            top: y,
                            right: gr,
                            bottom: y + row_h,
                        },
                        if nonzero {
                            rgba(148, 238, 194, 1.0)
                        } else {
                            rgba(170, 184, 200, 0.72)
                        },
                    );
                }
                if let Some(tr) = col_taken_r {
                    let (taken_str, nonzero) = format_signed_transfer(row.dps_taken, '-');
                    surface.draw_text_shadowed(
                        &taken_str,
                        &fmt_num,
                        D2D_RECT_F {
                            left: tr - taken_w,
                            top: y,
                            right: tr,
                            bottom: y + row_h,
                        },
                        if nonzero {
                            rgba(250, 174, 174, 1.0)
                        } else {
                            rgba(170, 184, 200, 0.72)
                        },
                    );
                }
                surface.draw_text_shadowed(
                    &dps_str,
                    &fmt_num,
                    D2D_RECT_F {
                        left: col_dps_r - dps_w,
                        top: y,
                        right: col_dps_r,
                        bottom: y + row_h,
                    },
                    rgba(245, 248, 252, 0.96),
                );
                surface.draw_text_shadowed(
                    &pct_str,
                    &fmt_num,
                    D2D_RECT_F {
                        left: col_pct_r - pct_w,
                        top: y,
                        right: col_pct_r,
                        bottom: y + row_h,
                    },
                    rgba(216, 228, 240, 0.92),
                );
                surface.draw_text_shadowed(
                    &dmg_str,
                    &fmt_num,
                    D2D_RECT_F {
                        left: col_total_r - total_w,
                        top: y,
                        right: col_total_r,
                        bottom: y + row_h,
                    },
                    rgba(245, 248, 252, 0.96),
                );
            } else {
                let qdps_str = row.qi_dps.map(format_int_commas).unwrap_or_else(|| "—".into());
                let qpct_str = match row.qi_damage {
                    Some(q) if total_qi > 0.0 => format!("{:.1}%", q / total_qi * 100.0),
                    _ => "—".into(),
                };
                let qdmg_str = row.qi_damage.map(format_int_commas).unwrap_or_else(|| "—".into());
                surface.draw_text_shadowed(
                    &qdps_str,
                    &fmt_num,
                    D2D_RECT_F {
                        left: col_dps_r - dps_w,
                        top: y,
                        right: col_dps_r,
                        bottom: y + row_h,
                    },
                    rgba(176, 238, 255, 1.0),
                );
                surface.draw_text_shadowed(
                    &qpct_str,
                    &fmt_num,
                    D2D_RECT_F {
                        left: col_pct_r - pct_w,
                        top: y,
                        right: col_pct_r,
                        bottom: y + row_h,
                    },
                    rgba(216, 228, 240, 0.92),
                );
                surface.draw_text_shadowed(
                    &qdmg_str,
                    &fmt_num,
                    D2D_RECT_F {
                        left: col_total_r - total_w,
                        top: y,
                        right: col_total_r,
                        bottom: y + row_h,
                    },
                    rgba(245, 248, 252, 0.96),
                );
            }

            y += row_h + row_gap;
        }
        if has_scrollbar {
            let track_h = (body_bottom - body_top).max(16.0);
            surface.fill_rounded(
                D2D_RECT_F {
                    left: w - 7.5,
                    top: body_top + 1.0,
                    right: w - 3.5,
                    bottom: body_bottom - 1.0,
                },
                2.0,
                rgba(255, 255, 255, 0.08),
            );
            let thumb_h = ((visible_rows as f32 / total_rows as f32) * track_h).clamp(18.0, track_h);
            let frac = if max_scroll > 0 {
                start_idx as f32 / max_scroll as f32
            } else {
                0.0
            };
            let thumb_y = body_top + frac * (track_h - thumb_h);
            surface.fill_rounded(
                D2D_RECT_F {
                    left: w - 7.5,
                    top: thumb_y,
                    right: w - 3.5,
                    bottom: thumb_y + thumb_h,
                },
                2.0,
                rgba(232, 189, 105, 0.65),
            );
        }
    } else {
        let hint = if state.service_detail.is_empty() {
            "等待战斗数据…（进入首领战斗后自动开始统计）"
        } else {
            &state.service_detail
        };
        surface.draw_text(
            hint,
            &fmt_sub,
            D2D_RECT_F {
                left: 16.0,
                top: body_top + 12.0,
                right: w - 16.0,
                bottom: body_top + 48.0,
            },
            rgba(182, 198, 216, 0.85),
        );
    }

    // Footer bar
    let fy0 = h - footer_h;
    surface.draw_line(1.0, fy0, w - 1.0, fy0, rgba(255, 255, 255, 0.12), 1.0);
    surface.fill_rect(
        D2D_RECT_F {
            left: 1.0,
            top: fy0 + 0.5,
            right: w - 1.0,
            bottom: h - 1.0,
        },
        rgba(9, 13, 21, 0.88),
    );
    let (foot_left, foot_right) = if let Some(ref view) = state.view {
        if state.tab == MainOverlayTab::Damage {
            let tag = if view.attribution_status == "estimated" {
                "团队秒伤 · rDPS 简化估算"
            } else {
                "团队秒伤"
            };
            let val = view
                .total_dps
                .map(format_int_commas)
                .unwrap_or_else(|| "0".into());
            (tag.to_string(), format!("{val} /s"))
        } else {
            let val = view
                .qi_dps
                .map(format_int_commas)
                .unwrap_or_else(|| "—".into());
            ("团队真气秒伤".to_string(), val)
        }
    } else {
        (state.service_message.clone(), "v0.6.0 Rust".to_string())
    };
    let show_transfer_toggles = state.tab == MainOverlayTab::Damage && !state.locked;
    let foot_left_right = if show_transfer_toggles {
        (w - 250.0).max(120.0)
    } else {
        (w - 140.0).max(120.0)
    };
    surface.draw_text(
        &foot_left,
        &fmt_sub,
        D2D_RECT_F {
            left: 12.0,
            top: fy0,
            right: foot_left_right,
            bottom: h,
        },
        rgba(176, 192, 210, 0.9),
    );
    if show_transfer_toggles {
        let (given_rect, taken_rect) = footer_transfer_pill_rects(w, h);
        let draw_toggle_chip = |rect: D2D_RECT_F,
                                label: &str,
                                active: bool,
                                accent_fill: windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F,
                                accent_stroke: windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F,
                                accent_text: windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F| {
            if active {
                surface.fill_rounded(rect, 4.0, accent_fill);
                surface.stroke_rounded(rect, 4.0, accent_stroke, 1.0);
            } else {
                surface.fill_rounded(rect, 4.0, rgba(255, 255, 255, 0.04));
                surface.stroke_rounded(rect, 4.0, rgba(255, 255, 255, 0.14), 1.0);
            }
            let dot_cy = (rect.top + rect.bottom) * 0.5;
            let dot_rect = D2D_RECT_F {
                left: rect.left + 6.0,
                top: dot_cy - 3.0,
                right: rect.left + 12.0,
                bottom: dot_cy + 3.0,
            };
            if active {
                surface.fill_rounded(dot_rect, 3.0, accent_text);
            } else {
                surface.stroke_rounded(dot_rect, 3.0, rgba(164, 178, 194, 0.65), 1.0);
            }
            surface.draw_text(
                label,
                &fmt_chip,
                D2D_RECT_F {
                    left: rect.left + 16.0,
                    top: rect.top - 0.5,
                    right: rect.right - 4.0,
                    bottom: rect.bottom,
                },
                if active {
                    accent_text
                } else {
                    rgba(164, 178, 194, 0.82)
                },
            );
        };
        draw_toggle_chip(
            given_rect,
            "Given",
            state.show_given,
            rgba(74, 198, 146, 0.22),
            rgba(116, 224, 178, 0.72),
            rgba(154, 240, 198, 1.0),
        );
        draw_toggle_chip(
            taken_rect,
            "Taken",
            state.show_taken,
            rgba(228, 114, 114, 0.22),
            rgba(242, 148, 148, 0.72),
            rgba(252, 180, 180, 1.0),
        );
    }
    surface.draw_text(
        &foot_right,
        &fmt_foot_r,
        D2D_RECT_F {
            left: w - 118.0,
            top: fy0,
            right: w - 16.0,
            bottom: h,
        },
        rgba(246, 224, 173, 1.0),
    );

    // Bottom-right resize grip ticks when unlocked
    if !state.locked {
        for d in [4.0f32, 8.0, 12.0] {
            surface.draw_line(
                w - d - 2.0,
                h - 2.0,
                w - 2.0,
                h - d - 2.0,
                rgba(232, 189, 105, 0.55),
                1.0,
            );
        }
    }

    surface.end()?;
    Ok(())
}

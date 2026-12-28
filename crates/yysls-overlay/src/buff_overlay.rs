use anyhow::Result;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use yysls_domain::buff_monitor::{BuffMonitorSnapshot, MonitorBuffItem};

use crate::d2d::{
    align_center, align_left, rgba, weight_bold, weight_extrabold, weight_normal, weight_semibold,
    D2dContext, LayeredSurface,
};
use crate::window_util::WindowBounds;

pub const BUFF_CELL_WIDTH: i32 = 94;
pub const BUFF_CELL_HEIGHT: i32 = 110;
pub const BUFF_GAP: i32 = 8;
pub const BUFF_PAD_UNLOCKED: i32 = 8;
pub const BUFF_TOOLBAR_HEIGHT: i32 = 34;
pub const BUFF_MAX_COLS_PER_ROW: i32 = 6;
pub const BUFF_UNLOCKED_MIN_W: i32 = 256;

#[derive(Debug, Clone)]
pub struct BuffOverlayState {
    pub snapshot: BuffMonitorSnapshot,
    pub configured_count: usize,
    pub locked: bool,
}

impl Default for BuffOverlayState {
    fn default() -> Self {
        Self {
            snapshot: BuffMonitorSnapshot {
                status: "waiting".to_string(),
                subject: None,
                manual_subject: false,
                boss_name: None,
                buffs: Vec::new(),
            },
            configured_count: 0,
            locked: false,
        }
    }
}

/// Computes compact horizontal-first grid bounds for circular countdown Buff badges.
pub fn compute_buff_bounds(
    anchor_x: i32,
    anchor_y: i32,
    area: RECT,
    count: usize,
    locked: bool,
) -> WindowBounds {
    let area_w = (area.right - area.left).max(260);
    let area_h = (area.bottom - area.top).max(120);
    let pad = if locked { 2 } else { BUFF_PAD_UNLOCKED };
    let chrome_top = if locked { 2 } else { BUFF_TOOLBAR_HEIGHT + 4 };
    let chrome_bot = if locked { 2 } else { BUFF_PAD_UNLOCKED };

    let (w, h) = if count == 0 {
        if locked {
            (BUFF_CELL_WIDTH + 4, BUFF_CELL_HEIGHT + 4)
        } else {
            (288.min(area_w), (chrome_top + 64 + chrome_bot).min(area_h))
        }
    } else {
        let items = count as i32;
        let max_cols_screen = ((area_w - pad * 2 + BUFF_GAP) / (BUFF_CELL_WIDTH + BUFF_GAP)).max(1);
        let max_cols = max_cols_screen.min(BUFF_MAX_COLS_PER_ROW);
        let cols = items.min(max_cols).max(1);
        let rows = (items + cols - 1) / cols;
        let grid_w = cols * BUFF_CELL_WIDTH + (cols - 1) * BUFF_GAP + pad * 2;
        let grid_h = chrome_top + rows * BUFF_CELL_HEIGHT + (rows - 1) * BUFF_GAP + chrome_bot;
        let min_w = if locked { 0 } else { BUFF_UNLOCKED_MIN_W };
        (grid_w.max(min_w).min(area_w), grid_h.min(area_h))
    };

    let x = anchor_x.clamp(area.left, (area.right - w).max(area.left));
    let y = anchor_y.clamp(area.top, (area.bottom - h).max(area.top));
    WindowBounds {
        x,
        y,
        width: w,
        height: h,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuffOverlayHit {
    SettingsButton,
    DragArea,
}

pub fn hit_test_buff_overlay(x: i32, y: i32, w: i32, locked: bool) -> BuffOverlayHit {
    if !locked && y >= 4 && y <= 32 && x >= w - 68 && x <= w - 4 {
        return BuffOverlayHit::SettingsButton;
    }
    BuffOverlayHit::DragArea
}

fn style_palette(item: &MonitorBuffItem) -> (D2D1_COLOR_F, (u8, u8, u8)) {
    if matches!(item.phase.as_deref(), Some("pending") | Some("unknown")) {
        return (rgba(206, 194, 210, 1.0), (95, 88, 110));
    }
    if item.target == "boss" {
        return (rgba(245, 207, 131, 1.0), (146, 102, 36));
    }
    match item.style.as_str() {
        "bengjie" => (rgba(255, 162, 124, 1.0), (168, 72, 38)),
        "lin" => (rgba(136, 202, 255, 1.0), (46, 106, 176)),
        "xueji" => (rgba(255, 154, 186, 1.0), (168, 54, 106)),
        _ => (rgba(112, 222, 206, 1.0), (38, 124, 118)),
    }
}

fn rgba_mul_alpha(mut c: D2D1_COLOR_F, mult: f32) -> D2D1_COLOR_F {
    c.a = (c.a * mult).clamp(0.0, 1.0);
    c
}

pub fn render_buff_overlay(
    ctx: &D2dContext,
    surface: &mut LayeredSurface,
    width: u32,
    height: u32,
    state: &BuffOverlayState,
) -> Result<()> {
    surface.ensure_size(ctx, width, height)?;
    let w = width as f32;
    let h = height as f32;

    let fmt_head = ctx.text_format("Microsoft YaHei UI", 12.0, weight_semibold(), align_left(), true)?;
    let fmt_btn = ctx.text_format("Microsoft YaHei UI", 11.5, weight_normal(), align_center(), true)?;
    let fmt_empty = ctx.text_format("Microsoft YaHei UI", 12.0, weight_normal(), align_center(), true)?;
    let fmt_time = ctx.text_format("Segoe UI", 19.5, weight_extrabold(), align_center(), true)?;
    let fmt_time_sm = ctx.text_format("Segoe UI", 15.0, weight_bold(), align_center(), true)?;
    let fmt_unit = ctx.text_format("Segoe UI", 10.0, weight_semibold(), align_center(), true)?;
    let fmt_badge = ctx.text_format("Microsoft YaHei UI", 9.5, weight_bold(), align_center(), true)?;
    let fmt_name = ctx.text_format("Microsoft YaHei UI", 12.5, weight_bold(), align_center(), true)?;
    let fmt_sub = ctx.text_format("Microsoft YaHei UI", 10.0, weight_semibold(), align_center(), true)?;

    surface.begin();

    let pad = if state.locked { 2.0 } else { BUFF_PAD_UNLOCKED as f32 };
    let content_top = if state.locked {
        2.0
    } else {
        (BUFF_TOOLBAR_HEIGHT + 4) as f32
    };

    // Outer frame & toolbar ONLY when unlocked (locked = pure transparent per 0.5.12 contract)
    if !state.locked {
        let panel_rect = D2D_RECT_F {
            left: 0.5,
            top: 0.5,
            right: w - 0.5,
            bottom: h - 0.5,
        };
        surface.fill_rounded(panel_rect, 8.0, rgba(12, 18, 28, 0.90));
        surface.stroke_rounded(panel_rect, 8.0, rgba(181, 199, 223, 0.28), 1.0);
        surface.draw_line(
            8.0,
            BUFF_TOOLBAR_HEIGHT as f32,
            w - 8.0,
            BUFF_TOOLBAR_HEIGHT as f32,
            rgba(255, 255, 255, 0.08),
            1.0,
        );

        // Grip dots
        for gx in [10.0f32, 14.0] {
            for gy in [11.0f32, 16.0, 21.0] {
                surface.fill_rect(
                    D2D_RECT_F {
                        left: gx,
                        top: gy,
                        right: gx + 2.0,
                        bottom: gy + 2.0,
                    },
                    rgba(151, 169, 191, 0.85),
                );
            }
        }

        // Heading
        let heading = if !state.snapshot.buffs.is_empty()
            && state.snapshot.buffs.iter().all(|r| r.target == "boss")
        {
            "Boss Debuff"
        } else if !state.snapshot.buffs.is_empty()
            && state.snapshot.buffs.iter().all(|r| r.target != "boss")
        {
            "自身 Buff"
        } else {
            "状态监控"
        };
        surface.draw_text(
            heading,
            &fmt_head,
            D2D_RECT_F {
                left: 22.0,
                top: 4.0,
                right: w - 74.0,
                bottom: 30.0,
            },
            rgba(199, 211, 221, 1.0),
        );

        // Settings button
        let btn_rect = D2D_RECT_F {
            left: w - 64.0,
            top: 6.0,
            right: w - 6.0,
            bottom: 28.0,
        };
        surface.fill_rounded(btn_rect, 4.0, rgba(255, 255, 255, 0.08));
        surface.stroke_rounded(btn_rect, 4.0, rgba(255, 255, 255, 0.14), 1.0);
        surface.draw_text("⚙ 设置", &fmt_btn, btn_rect, rgba(226, 236, 245, 0.95));
    }

    let buffs = &state.snapshot.buffs;
    if buffs.is_empty() {
        // Locked empty state MUST remain completely invisible
        if !state.locked {
            let empty_msg = if state.configured_count == 0 {
                "还未选择监控状态，点「设置」添加"
            } else {
                match state.snapshot.status.as_str() {
                    "catching-up" => "正在同步当前 Buff 状态",
                    "interrupted" => "采集已中断，等待状态重新同步",
                    "waiting-identity" => "等待识别本人，可在设置中选择自己的角色",
                    "identity-conflict" => "角色身份有冲突，请在设置中确认本人",
                    "waiting-boss" => "等待识别本场 Boss，不显示其他目标的 Debuff",
                    _ => "等待所选 Buff / Debuff 触发",
                }
            };
            surface.draw_text(
                empty_msg,
                &fmt_empty,
                D2D_RECT_F {
                    left: 8.0,
                    top: content_top,
                    right: w - 8.0,
                    bottom: h - 6.0,
                },
                rgba(190, 203, 219, 0.95),
            );
        }
    } else {
        let cell_w = BUFF_CELL_WIDTH as f32;
        let cell_h = BUFF_CELL_HEIGHT as f32;
        let gap = BUFF_GAP as f32;
        let usable_w = (w - pad * 2.0).max(cell_w);
        let cols = (((usable_w + gap) / (cell_w + gap)).floor() as usize)
            .clamp(1, BUFF_MAX_COLS_PER_ROW as usize);
        let grid_actual_w = (buffs.len().min(cols) as f32) * cell_w
            + ((buffs.len().min(cols)).saturating_sub(1) as f32) * gap;
        let start_x = pad + ((usable_w - grid_actual_w) * 0.5).max(0.0);

        for (idx, item) in buffs.iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let x0 = start_x + (col as f32) * (cell_w + gap);
            let y0 = content_top + (row as f32) * (cell_h + gap);
            if y0 + cell_h > h + 2.0 {
                break;
            }

            let (accent, (tr, tg, tb)) = style_palette(item);
            let is_boss = item.target == "boss";
            let rem = item
                .remaining_seconds
                .filter(|v| v.is_finite())
                .map(|v| v.max(0.0));
            let dur = item
                .duration_seconds
                .filter(|v| v.is_finite() && *v > 0.0);
            let urgent = rem.is_some_and(|r| r <= 2.0);
            let soon = rem.is_some_and(|r| r > 2.0 && r <= 4.0);
            let long_num = rem.is_some_and(|r| r >= 100.0);
            let prog = match (rem, dur) {
                (Some(r), Some(d)) => (r / d).clamp(0.0, 1.0) as f32,
                (None, _) => 1.0,
                _ => 1.0,
            };

            let ring_color = if urgent {
                rgba(255, 114, 96, 1.0)
            } else if item.estimated {
                rgba_mul_alpha(accent, 0.78)
            } else {
                accent
            };
            let pie_color = if urgent {
                rgba(220, 68, 56, 0.28)
            } else {
                rgba(tr, tg, tb, 0.34)
            };

            // Circle geometry
            let cx = x0 + cell_w * 0.5;
            let cy = y0 + 36.0;
            let r_outer = 33.0f32;
            let r_ring = 28.5f32;
            let r_inner = 25.0f32;

            // 1. Dark obsidian circular backing + subtle radial glow
            surface.fill_ellipse(cx, cy + 1.0, r_outer + 0.5, r_outer + 0.5, rgba(0, 0, 0, 0.45));
            surface.fill_ellipse(cx, cy, r_outer, r_outer, rgba(11, 17, 26, 0.92));
            surface.fill_radial_circle(
                cx,
                cy,
                r_inner,
                &[
                    (0.0, rgba(tr, tg, tb, 0.30)),
                    (1.0, rgba(10, 15, 24, 0.05)),
                ],
            );

            // 2. Inner radial sweep pie wedge (clockwise from 12 o'clock)
            if rem.is_some() && dur.is_some() {
                surface.fill_pie_clockwise(cx, cy, r_inner, prog, pie_color);
            }

            // 3. Ring background track + outer rim
            surface.stroke_ellipse(cx, cy, r_ring, r_ring, rgba(255, 255, 255, 0.12), 5.0);
            surface.stroke_ellipse(
                cx,
                cy,
                r_outer - 0.5,
                r_outer - 0.5,
                if urgent {
                    rgba(255, 128, 110, 0.55)
                } else {
                    rgba_mul_alpha(accent, 0.32)
                },
                1.0,
            );

            // 4. Active circular countdown arc (rounded caps, clockwise from 12 o'clock)
            if rem.is_some() && dur.is_some() {
                // Soft glow under active arc
                surface.draw_arc_clockwise(
                    cx,
                    cy,
                    r_ring,
                    prog,
                    rgba_mul_alpha(ring_color, 0.25),
                    8.5,
                );
                surface.draw_arc_clockwise(cx, cy, r_ring, prog, ring_color, 5.0);
            } else {
                surface.stroke_ellipse(
                    cx,
                    cy,
                    r_ring,
                    r_ring,
                    rgba_mul_alpha(accent, 0.65),
                    4.5,
                );
            }

            // 5. Center countdown number
            let timer_color = if rem.is_none() {
                rgba(196, 208, 222, 0.92)
            } else if urgent {
                rgba(255, 146, 128, 1.0)
            } else if soon {
                rgba(255, 222, 138, 1.0)
            } else {
                rgba(248, 250, 252, 1.0)
            };
            let time_str = match rem {
                Some(r) if r >= 100.0 => format!("{}", r.round() as u64),
                Some(r) => format!("{r:.1}"),
                None => "--".to_string(),
            };
            surface.draw_text_shadowed(
                &time_str,
                if long_num { &fmt_time_sm } else { &fmt_time },
                D2D_RECT_F {
                    left: cx - 25.0,
                    top: cy - 16.0,
                    right: cx + 25.0,
                    bottom: cy + 8.0,
                },
                timer_color,
            );
            if rem.is_some() {
                let unit_lbl = if item.estimated { "冷却" } else { "秒" };
                surface.draw_text(
                    unit_lbl,
                    &fmt_unit,
                    D2D_RECT_F {
                        left: cx - 22.0,
                        top: cy + 7.0,
                        right: cx + 22.0,
                        bottom: cy + 20.0,
                    },
                    if urgent {
                        rgba(255, 154, 136, 0.92)
                    } else {
                        rgba_mul_alpha(accent, 0.92)
                    },
                );
            }

            // 6. Overlapping corner badges on ring: BOSS badge (top-left) & Stacks badge (top-right)
            if is_boss {
                let boss_rect = D2D_RECT_F {
                    left: x0 + 3.0,
                    top: y0 + 2.0,
                    right: x0 + 37.0,
                    bottom: y0 + 16.0,
                };
                surface.fill_rounded(boss_rect, 7.0, rgba(96, 64, 18, 0.95));
                surface.stroke_rounded(boss_rect, 7.0, rgba(245, 207, 131, 0.85), 1.0);
                surface.draw_text("BOSS", &fmt_badge, boss_rect, rgba(255, 232, 178, 1.0));
            }
            if let Some(stacks) = item.stacks.filter(|&s| s > 0) {
                let stack_txt = format!("{stacks}层");
                let sw = (ctx.measure_text_width(&stack_txt, &fmt_badge) + 10.0).clamp(24.0, 40.0);
                let stack_rect = D2D_RECT_F {
                    left: x0 + cell_w - sw - 2.0,
                    top: y0 + 2.0,
                    right: x0 + cell_w - 2.0,
                    bottom: y0 + 16.0,
                };
                surface.fill_rounded(stack_rect, 7.0, rgba(tr, tg, tb, 0.95));
                surface.stroke_rounded(stack_rect, 7.0, rgba_mul_alpha(accent, 0.9), 1.0);
                surface.draw_text(&stack_txt, &fmt_badge, stack_rect, rgba(255, 250, 238, 1.0));
            }

            // 7. Sleek dark caption plate below the ring (readable on both light & dark game scenes)
            let cap_rect = D2D_RECT_F {
                left: x0 + 2.0,
                top: y0 + 72.0,
                right: x0 + cell_w - 2.0,
                bottom: y0 + cell_h - 1.0,
            };
            surface.fill_rounded(cap_rect, 5.0, rgba(11, 17, 26, 0.84));
            surface.stroke_rounded(cap_rect, 5.0, rgba_mul_alpha(accent, 0.28), 1.0);

            surface.draw_text_shadowed(
                &item.name,
                &fmt_name,
                D2D_RECT_F {
                    left: cap_rect.left + 3.0,
                    top: cap_rect.top + 1.0,
                    right: cap_rect.right - 3.0,
                    bottom: cap_rect.top + 19.0,
                },
                rgba(246, 248, 252, 1.0),
            );

            let sub_text = if !item.variant.is_empty() && item.stacks.is_none() {
                item.variant.clone()
            } else if is_boss {
                item.target_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "Boss".to_string())
            } else if !item.variant.is_empty() {
                item.variant.clone()
            } else {
                "自身".to_string()
            };
            surface.draw_text(
                &sub_text,
                &fmt_sub,
                D2D_RECT_F {
                    left: cap_rect.left + 3.0,
                    top: cap_rect.top + 19.0,
                    right: cap_rect.right - 3.0,
                    bottom: cap_rect.bottom - 1.0,
                },
                accent,
            );
        }
    }

    surface.end()?;
    Ok(())
}

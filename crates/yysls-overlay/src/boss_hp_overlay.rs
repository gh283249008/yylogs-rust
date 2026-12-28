use anyhow::Result;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, TrackPopupMenu, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
};
use yysls_domain::boss_hp::{BossHpMarker, BossHpSnapshot, HpBarReading, MAX_MARKERS};

use crate::d2d::{
    align_center, rgba, weight_bold, weight_extrabold, weight_semibold, D2dContext, LayeredSurface,
};
use crate::main_overlay::format_int_commas;
use crate::window_util::{
    monitor_bounds_matching, primary_monitor_bounds, to_wide, WindowBounds,
};

pub const BOSS_HP_WIN_HEIGHT: i32 = 54;
pub const BOSS_HP_TRACK_PAD: i32 = 16;

#[derive(Debug, Clone)]
pub struct BossHpOverlayState {
    pub snapshot: BossHpSnapshot,
    pub markers: Vec<BossHpMarker>,
    pub locked: bool,
    pub hover_marker_key: Option<String>,
    pub dragging_marker_key: Option<String>,
}

impl Default for BossHpOverlayState {
    fn default() -> Self {
        Self {
            snapshot: BossHpSnapshot {
                active: false,
                status: "waiting-boss".to_string(),
                boss_actor_hash: None,
                boss_name: None,
                hp: None,
                hp_max: None,
                percent: None,
                split: None,
                qi: None,
            },
            markers: Vec::new(),
            locked: false,
            hover_marker_key: None,
            dragging_marker_key: None,
        }
    }
}

pub fn default_boss_hp_bounds() -> WindowBounds {
    let d = primary_monitor_bounds();
    let dw = (d.right - d.left) as f64;
    let dh = (d.bottom - d.top) as f64;
    let track_w = (dw * 0.357).min(dh * 0.635).round().max(300.0) as i32;
    let width = track_w + BOSS_HP_TRACK_PAD * 2;
    let x = d.left + ((d.right - d.left - width) / 2);
    let y = d.top + (((dh * 0.0435).round() as i32) - 31).max(2);
    WindowBounds {
        x,
        y,
        width,
        height: BOSS_HP_WIN_HEIGHT,
    }
}

pub fn clamp_boss_hp_bounds(raw: WindowBounds) -> WindowBounds {
    let width = raw.width.clamp(240, 2400);
    let rect = RECT {
        left: raw.x,
        top: raw.y,
        right: raw.x.saturating_add(width),
        bottom: raw.y.saturating_add(BOSS_HP_WIN_HEIGHT),
    };
    let d = monitor_bounds_matching(rect);
    let dw = (d.right - d.left).max(240);
    let clamped_w = width.clamp(240, dw);
    let x = raw.x.clamp(d.left, (d.right - clamped_w).max(d.left));
    let y = raw.y.clamp(d.top, (d.bottom - BOSS_HP_WIN_HEIGHT).max(d.top));
    WindowBounds {
        x,
        y,
        width: clamped_w,
        height: BOSS_HP_WIN_HEIGHT,
    }
}

pub fn fmt_hp(v: f64) -> String {
    if !(v > 0.0) {
        return "0".to_string();
    }
    if v < 1.0 {
        return "1".to_string();
    }
    format_int_commas(v)
}

pub fn fmt_pct(v: f64) -> String {
    if !(v > 0.0) {
        return "0.00".to_string();
    }
    if v < 0.01 {
        return "0.01".to_string();
    }
    if v >= 100.0 {
        return "100.00".to_string();
    }
    format!("{v:.2}")
}

pub fn marker_x_ratio(percent: f64, side: &str) -> f64 {
    match side {
        "real" => (50.0 - percent / 2.0) / 100.0,
        "fake" => (50.0 + percent / 2.0) / 100.0,
        _ => percent / 100.0,
    }
}

pub fn percent_from_client_x(
    client_x: i32,
    win_width: i32,
    split: bool,
    side: Option<&str>,
    snap_int: bool,
) -> f64 {
    let track_l = BOSS_HP_TRACK_PAD as f64;
    let track_w = (win_width - BOSS_HP_TRACK_PAD * 2).max(1) as f64;
    let x = (client_x as f64 - track_l) / track_w * 100.0;
    let raw = if !split {
        x
    } else {
        match side {
            Some("real") => 100.0 - 2.0 * x,
            Some("fake") => 2.0 * x - 100.0,
            _ => (2.0 * x - 100.0).abs(),
        }
    };
    if snap_int {
        raw.round().clamp(1.0, 99.0)
    } else {
        (raw.clamp(0.1, 99.9) * 10.0).round() / 10.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BossHpHit {
    ResizeLeft,
    ResizeRight,
    Marker { key: String, id: String, side: String },
    Track,
}

pub fn hit_test_boss_hp(
    x: i32,
    y: i32,
    win_width: i32,
    state: &BossHpOverlayState,
) -> BossHpHit {
    let track_l = BOSS_HP_TRACK_PAD;
    let track_r = win_width - BOSS_HP_TRACK_PAD;
    let track_w = (track_r - track_l).max(1) as f64;

    if !state.locked && y >= 20 && y <= 44 {
        if (x - track_l).abs() <= 6 {
            return BossHpHit::ResizeLeft;
        }
        if (x - track_r).abs() <= 6 {
            return BossHpHit::ResizeRight;
        }
    }

    if !state.locked && y >= 0 && y <= 44 {
        let split = state.snapshot.active && state.snapshot.split.is_some();
        let sides: &[&str] = if split { &["real", "fake"] } else { &["single"] };
        for &side in sides {
            for m in &state.markers {
                let mx = track_l as f64 + marker_x_ratio(m.percent, side) * track_w;
                if ((x as f64) - mx).abs() <= 9.0 {
                    return BossHpHit::Marker {
                        key: format!("{side}:{}", m.id),
                        id: m.id.clone(),
                        side: side.to_string(),
                    };
                }
            }
        }
    }

    BossHpHit::Track
}

#[derive(Debug, Clone)]
pub enum BossHpMenuAction {
    AddMarker(f64),
    RemoveMarker(String),
    ClearMarkers,
    ToggleLock,
    ResetBounds,
    Hide,
}

/// Shows exact `0.5.12` Win32 popup context menu for Boss HP overlay.
pub fn show_boss_hp_context_menu(
    owner: HWND,
    screen_pt: POINT,
    click_percent: f64,
    target_marker: Option<&BossHpMarker>,
    marker_count: usize,
) -> Option<BossHpMenuAction> {
    const CMD_ADD_HERE: usize = 1001;
    const CMD_REMOVE_TARGET: usize = 1002;
    const CMD_CLEAR_ALL: usize = 1003;
    const CMD_LOCK: usize = 1004;
    const CMD_RESET: usize = 1005;
    const CMD_HIDE: usize = 1006;
    const CMD_PRESET_BASE: usize = 2000;
    const PRESETS: [u32; 14] = [90, 80, 75, 70, 65, 60, 50, 40, 30, 25, 20, 15, 10, 5];

    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let can_add = marker_count < MAX_MARKERS;
        let add_lbl = to_wide(&format!("在此处添加压机制标记 ({click_percent:.1}%)"));
        let _ = AppendMenuW(
            menu,
            MF_STRING | if can_add { Default::default() } else { MF_GRAYED },
            CMD_ADD_HERE,
            PCWSTR(add_lbl.as_ptr()),
        );

        if let Some(m) = target_marker {
            let rm_lbl = to_wide(&format!("删除该标记 ({:.1}%)", m.percent));
            let _ = AppendMenuW(menu, MF_STRING, CMD_REMOVE_TARGET, PCWSTR(rm_lbl.as_ptr()));
        }

        let sub = CreatePopupMenu().ok()?;
        for (i, &p) in PRESETS.iter().enumerate() {
            let lbl = to_wide(&format!("{p}% 血量线"));
            let _ = AppendMenuW(sub, MF_STRING, CMD_PRESET_BASE + i, PCWSTR(lbl.as_ptr()));
        }
        let sub_lbl = to_wide("快速添加指定百分比标记");
        let _ = AppendMenuW(
            menu,
            MF_POPUP | if can_add { Default::default() } else { MF_GRAYED },
            sub.0 as usize,
            PCWSTR(sub_lbl.as_ptr()),
        );

        let clear_lbl = to_wide(&format!("清空全部标记 ({marker_count})"));
        let _ = AppendMenuW(
            menu,
            MF_STRING | if marker_count > 0 { Default::default() } else { MF_GRAYED },
            CMD_CLEAR_ALL,
            PCWSTR(clear_lbl.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let lock_lbl = to_wide("锁定 Boss 血条 / 鼠标穿透（可在托盘解锁）");
        let _ = AppendMenuW(menu, MF_STRING, CMD_LOCK, PCWSTR(lock_lbl.as_ptr()));
        let reset_lbl = to_wide("重置为默认血条位置与宽度");
        let _ = AppendMenuW(menu, MF_STRING, CMD_RESET, PCWSTR(reset_lbl.as_ptr()));
        let hide_lbl = to_wide("隐藏 Boss 血条悬浮窗");
        let _ = AppendMenuW(menu, MF_STRING, CMD_HIDE, PCWSTR(hide_lbl.as_ptr()));

        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            screen_pt.x,
            screen_pt.y,
            0,
            owner,
            None,
        );
        let _ = DestroyMenu(menu);

        let id = cmd.0 as usize;
        match id {
            CMD_ADD_HERE => Some(BossHpMenuAction::AddMarker(click_percent)),
            CMD_REMOVE_TARGET => target_marker.map(|m| BossHpMenuAction::RemoveMarker(m.id.clone())),
            CMD_CLEAR_ALL => Some(BossHpMenuAction::ClearMarkers),
            CMD_LOCK => Some(BossHpMenuAction::ToggleLock),
            CMD_RESET => Some(BossHpMenuAction::ResetBounds),
            CMD_HIDE => Some(BossHpMenuAction::Hide),
            x if (CMD_PRESET_BASE..CMD_PRESET_BASE + PRESETS.len()).contains(&x) => {
                Some(BossHpMenuAction::AddMarker(PRESETS[x - CMD_PRESET_BASE] as f64))
            }
            _ => None,
        }
    }
}

fn reading_for_side<'a>(snap: &'a BossHpSnapshot, side: &str) -> Option<(f64, f64, f64)> {
    match side {
        "real" => snap
            .split
            .as_ref()
            .and_then(|s| s.real.as_ref())
            .map(|r: &HpBarReading| (r.hp, r.hp_max, r.percent)),
        "fake" => snap
            .split
            .as_ref()
            .and_then(|s| s.fake.as_ref())
            .map(|r: &HpBarReading| (r.hp, r.hp_max, r.percent)),
        _ => match (snap.hp, snap.hp_max, snap.percent) {
            (Some(h), Some(hm), Some(p)) if hm > 0.0 => Some((h, hm, p)),
            _ => None,
        },
    }
}

pub fn render_boss_hp_overlay(
    ctx: &D2dContext,
    surface: &mut LayeredSurface,
    width: u32,
    height: u32,
    state: &BossHpOverlayState,
) -> Result<()> {
    surface.ensure_size(ctx, width, height)?;
    let w = width as f32;
    let pad = BOSS_HP_TRACK_PAD as f32;
    let track_l = pad;
    let track_r = (w - pad).max(track_l + 20.0);
    let track_w = track_r - track_l;
    let track_t = 22.0f32;
    let track_b = 40.0f32;

    let split = state.snapshot.active && state.snapshot.split.is_some();
    let active = state.snapshot.active
        && (split
            || (state.snapshot.hp_max.is_some_and(|v| v > 0.0) && state.snapshot.hp.is_some()));

    surface.begin();

    // Locked + inactive -> completely invisible
    if state.locked && !active {
        surface.end()?;
        return Ok(());
    }

    let fmt_label = ctx.text_format("Microsoft YaHei UI", 12.0, weight_extrabold(), align_center(), true)?;
    let fmt_idle = ctx.text_format("Microsoft YaHei UI", 11.0, weight_semibold(), align_center(), true)?;
    let fmt_badge = ctx.text_format(
        "Segoe UI",
        if width < 360 { 9.0 } else { 10.0 },
        weight_extrabold(),
        align_center(),
        true,
    )?;
    let fmt_qi = ctx.text_format(
        "Microsoft YaHei UI",
        if width < 360 { 10.0 } else { 11.5 },
        weight_bold(),
        align_center(),
        true,
    )?;
    let fmt_helper = ctx.text_format("Microsoft YaHei UI", 11.0, weight_bold(), align_center(), true)?;

    // Track background
    let track_rect = D2D_RECT_F {
        left: track_l,
        top: track_t,
        right: track_r,
        bottom: track_b,
    };
    if active {
        surface.fill_rounded(track_rect, 2.0, rgba(12, 14, 20, 0.78));
        surface.stroke_rounded(track_rect, 2.0, rgba(235, 226, 212, 0.44), 1.0);
    } else {
        surface.fill_rounded(track_rect, 2.0, rgba(14, 17, 25, 0.72));
        surface.stroke_rounded(track_rect, 2.0, rgba(232, 189, 105, 0.62), 1.0);
    }

    // Fill bars & main text
    if split {
        let mid_x = track_l + track_w * 0.5;
        let half_w = track_w * 0.5;
        // Left half: Real (red, grows left from center)
        if let Some((hp, hp_max, pct)) = reading_for_side(&state.snapshot, "real") {
            let fw = half_w * (pct.clamp(0.0, 100.0) as f32 / 100.0);
            if fw > 0.5 {
                let r = D2D_RECT_F {
                    left: mid_x - fw,
                    top: track_t + 1.0,
                    right: mid_x,
                    bottom: track_b - 1.0,
                };
                if let Ok(g) = surface.linear_gradient_v(
                    track_t,
                    track_b,
                    &[
                        (0.0, rgba(222, 88, 81, 1.0)),
                        (0.56, rgba(183, 54, 52, 1.0)),
                        (1.0, rgba(142, 34, 33, 1.0)),
                    ],
                ) {
                    unsafe {
                        surface.rt.FillRectangle(&r, &g);
                    }
                }
                surface.draw_line(
                    mid_x - fw,
                    track_t + 1.0,
                    mid_x - fw,
                    track_b - 1.0,
                    rgba(255, 230, 217, 0.88),
                    1.0,
                );
            }
            let txt = format_split_label("真", state.snapshot.boss_name.as_deref(), Some((hp, hp_max, pct)), width);
            surface.draw_text_shadowed(
                &txt,
                &fmt_label,
                D2D_RECT_F {
                    left: track_l + 4.0,
                    top: track_t,
                    right: mid_x - 4.0,
                    bottom: track_b,
                },
                rgba(255, 255, 255, 1.0),
            );
        } else {
            surface.draw_text_shadowed(
                "真 —",
                &fmt_label,
                D2D_RECT_F {
                    left: track_l + 4.0,
                    top: track_t,
                    right: mid_x - 4.0,
                    bottom: track_b,
                },
                rgba(255, 222, 209, 0.9),
            );
        }

        // Right half: Fake (blue, grows right from center)
        if let Some((hp, hp_max, pct)) = reading_for_side(&state.snapshot, "fake") {
            let fw = half_w * (pct.clamp(0.0, 100.0) as f32 / 100.0);
            if fw > 0.5 {
                let r = D2D_RECT_F {
                    left: mid_x,
                    top: track_t + 1.0,
                    right: mid_x + fw,
                    bottom: track_b - 1.0,
                };
                if let Ok(g) = surface.linear_gradient_v(
                    track_t,
                    track_b,
                    &[
                        (0.0, rgba(65, 140, 177, 1.0)),
                        (0.56, rgba(35, 100, 136, 1.0)),
                        (1.0, rgba(25, 69, 101, 1.0)),
                    ],
                ) {
                    unsafe {
                        surface.rt.FillRectangle(&r, &g);
                    }
                }
                surface.draw_line(
                    mid_x + fw,
                    track_t + 1.0,
                    mid_x + fw,
                    track_b - 1.0,
                    rgba(213, 244, 255, 0.88),
                    1.0,
                );
            }
            let txt = format_split_label("假", state.snapshot.boss_name.as_deref(), Some((hp, hp_max, pct)), width);
            surface.draw_text_shadowed(
                &txt,
                &fmt_label,
                D2D_RECT_F {
                    left: mid_x + 4.0,
                    top: track_t,
                    right: track_r - 4.0,
                    bottom: track_b,
                },
                rgba(203, 243, 255, 1.0),
            );
        } else {
            surface.draw_text_shadowed(
                "假 —",
                &fmt_label,
                D2D_RECT_F {
                    left: mid_x + 4.0,
                    top: track_t,
                    right: track_r - 4.0,
                    bottom: track_b,
                },
                rgba(205, 244, 255, 0.9),
            );
        }

        // Center divider seam
        surface.fill_rect(
            D2D_RECT_F {
                left: mid_x - 1.0,
                top: track_t,
                right: mid_x + 1.0,
                bottom: track_b,
            },
            rgba(255, 240, 200, 1.0),
        );
    } else if active {
        let hp = state.snapshot.hp.unwrap_or(0.0);
        let hp_max = state.snapshot.hp_max.unwrap_or(1.0);
        let pct = state.snapshot.percent.unwrap_or(0.0).clamp(0.0, 100.0);
        let fw = track_w * (pct as f32 / 100.0);
        if fw > 0.5 {
            let fill_r = D2D_RECT_F {
                left: track_l + 1.0,
                top: track_t + 1.0,
                right: (track_l + fw).min(track_r - 1.0),
                bottom: track_b - 1.0,
            };
            if let Ok(g) = surface.linear_gradient_v(
                track_t,
                track_b,
                &[
                    (0.0, rgba(220, 86, 80, 1.0)),
                    (0.56, rgba(185, 53, 50, 1.0)),
                    (1.0, rgba(143, 34, 32, 1.0)),
                ],
            ) {
                unsafe {
                    surface.rt.FillRectangle(&fill_r, &g);
                }
            }
            surface.draw_line(
                fill_r.right,
                track_t + 1.0,
                fill_r.right,
                track_b - 1.0,
                rgba(255, 232, 224, 0.88),
                1.0,
            );
        }
        let prefix = state
            .snapshot
            .boss_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|n| format!("{n}   "))
            .unwrap_or_default();
        let label = format!("{prefix}{} / {}  ·  {}%", fmt_hp(hp), fmt_hp(hp_max), fmt_pct(pct));
        surface.draw_text_shadowed(&label, &fmt_label, track_rect, rgba(255, 255, 255, 1.0));
    } else {
        let msg = if state.snapshot.status == "interrupted" {
            "Boss 血条 · 采集未连接（右键添加压机制标记 · 拖动对齐血条）"
        } else {
            "Boss 血条悬浮窗 · 右键添加压机制标记 · 拖动对齐游戏血条"
        };
        surface.draw_text(msg, &fmt_idle, track_rect, rgba(230, 213, 184, 0.96));
    }

    // Collect marker badge boxes for Qi badge collision avoidance
    struct BadgeDraw {
        tick_x: f32,
        badge_left: f32,
        badge_right: f32,
        text: String,
        approaching: bool,
        passed: bool,
        dragging: bool,
    }

    let sides: &[&str] = if split { &["real", "fake"] } else { &["single"] };
    let mut badges: Vec<BadgeDraw> = Vec::new();
    for &side in sides {
        let cur_pct = reading_for_side(&state.snapshot, side).map(|(_, _, p)| p);
        for m in &state.markers {
            let key = format!("{side}:{}", m.id);
            let tick_x = track_l + (marker_x_ratio(m.percent, side) as f32) * track_w;
            let text = if (m.percent - m.percent.round()).abs() < 1e-6 {
                format!("{:.0}%", m.percent)
            } else {
                format!("{:.1}%", m.percent)
            };
            let bw = (ctx.measure_text_width(&text, &fmt_badge) + 10.0).max(26.0);
            let half_bw = bw * 0.5;
            let mut center_x = tick_x;
            if split {
                let edge = if width < 360 { 3.0 } else { 9.0 };
                let seam = if width < 360 { 17.0 } else { 23.0 };
                let mid = track_l + track_w * 0.5;
                if side == "real" {
                    center_x = center_x.clamp(track_l + edge + half_bw, mid - seam - half_bw);
                } else {
                    center_x = center_x.clamp(mid + seam + half_bw, track_r - edge - half_bw);
                }
            } else {
                center_x = center_x.clamp(half_bw + 2.0, w - half_bw - 2.0);
            }
            let passed = active && cur_pct.is_some_and(|p| p <= m.percent);
            let approaching = active && cur_pct.is_some_and(|p| p > m.percent && p - m.percent <= 5.0);
            let dragging = state.dragging_marker_key.as_deref() == Some(key.as_str());
            badges.push(BadgeDraw {
                tick_x,
                badge_left: center_x - half_bw,
                badge_right: center_x + half_bw,
                text,
                approaching,
                passed,
                dragging,
            });
        }
    }

    // Determine helper tooltip or Boss Qi badge placement in top zone (y: 1..20)
    let helper_text: Option<String> = if !state.locked {
        state
            .dragging_marker_key
            .as_ref()
            .or(state.hover_marker_key.as_ref())
            .and_then(|key| {
                let (side, id) = key.split_once(':')?;
                let m = state.markers.iter().find(|x| x.id == id)?;
                let pct = format!("{:.1}%", m.percent);
                let role_lbl = match side {
                    "real" => "真 ",
                    "fake" => "假 ",
                    _ => "压机制线 ",
                };
                if !active {
                    return Some(format!("压机制标记 {pct} · 左右拖动调整 · 右键可删除"));
                }
                let Some((hp, hp_max, _)) = reading_for_side(&state.snapshot, side) else {
                    return Some(format!("{role_lbl}{pct} · 血量待同步"));
                };
                let target = hp_max * (m.percent / 100.0);
                let diff = hp - target;
                let st = if diff > 0.0 {
                    format!("距此线还差 {}", fmt_hp(diff))
                } else {
                    "已压过此线".to_string()
                };
                Some(format!("{role_lbl}{pct}（{}）· {st}", fmt_hp(target)))
            })
    } else {
        None
    };

    let mut qi_span: Option<(f32, f32, String, bool)> = None;
    if helper_text.is_none() && active {
        if let Some(ref qi) = state.snapshot.qi {
            let cur_str = if qi.current > 0.0 && qi.current < 0.1 {
                "<0.1".to_string()
            } else {
                format!("{:.1}", qi.current)
                    .trim_end_matches('0')
                    .trim_end_matches('.')
                    .to_string()
            };
            let timer = qi
                .remaining_tenths
                .filter(|&t| t > 0)
                .map(|t| format!(" {:.1}秒", t as f64 / 10.0))
                .unwrap_or_default();
            let bonus = qi
                .extra_ms
                .filter(|&e| e > 0 && width >= 360)
                .map(|e| format!("  +{:.1}秒", e as f64 / 1000.0))
                .unwrap_or_default();
            let txt = if qi.weak {
                format!("气竭{timer}{bonus}")
            } else {
                format!("真气 {cur_str}")
            };
            let qw = ctx.measure_text_width(&txt, &fmt_qi) + 14.0;
            let half = qw * 0.5;
            let center = w * 0.5;
            let mut sorted_boxes: Vec<(f32, f32)> =
                badges.iter().map(|b| (b.badge_left, b.badge_right)).collect();
            sorted_boxes.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut left = 1.0f32;
            let mut best = center;
            let mut dist = f32::INFINITY;
            let mut widest = 0.0f32;
            for (bl, br) in sorted_boxes.into_iter().chain(std::iter::once((w - 1.0, w - 1.0))) {
                let right = bl - 2.0;
                if right - left >= 2.0 * half {
                    let x = center.clamp(left + half, right - half);
                    if (center - x).abs() < dist {
                        best = x;
                        dist = (center - x).abs();
                    }
                } else if dist.is_infinite() && right - left > widest {
                    widest = right - left;
                    best = ((left + right) * 0.5).clamp(half + 1.0, (w - half - 1.0).max(half + 1.0));
                }
                left = left.max(br + 2.0);
            }
            qi_span = Some((best - half, best + half, txt, qi.weak));
        }
    }

    // Draw marker ticks & badges
    for b in &badges {
        let (line_col, border_col, bg_col, txt_col) = if b.dragging {
            (
                rgba(255, 209, 102, 1.0),
                rgba(255, 240, 168, 1.0),
                rgba(255, 209, 102, 1.0),
                rgba(28, 22, 8, 1.0),
            )
        } else if b.approaching {
            (
                rgba(255, 159, 67, 1.0),
                rgba(255, 159, 67, 1.0),
                rgba(112, 42, 12, 0.94),
                rgba(255, 242, 214, 1.0),
            )
        } else if b.passed {
            (
                rgba(180, 202, 218, 0.5),
                rgba(164, 186, 204, 0.55),
                rgba(18, 24, 32, 0.76),
                rgba(200, 216, 228, 0.75),
            )
        } else {
            (
                rgba(255, 209, 102, 1.0),
                rgba(255, 209, 102, 1.0),
                rgba(24, 20, 12, 0.92),
                rgba(255, 209, 102, 1.0),
            )
        };

        // Tick vertical line across track
        surface.fill_rect(
            D2D_RECT_F {
                left: b.tick_x - 1.0,
                top: track_t - 2.0,
                right: b.tick_x + 1.0,
                bottom: track_b + 2.0,
            },
            line_col,
        );

        let covered_by_qi = qi_span
            .as_ref()
            .is_some_and(|(ql, qr, _, _)| b.badge_right > *ql && b.badge_left < *qr);
        if !covered_by_qi && helper_text.is_none() {
            let br = D2D_RECT_F {
                left: b.badge_left,
                top: 2.0,
                right: b.badge_right,
                bottom: 18.0,
            };
            surface.fill_rounded(br, 3.0, bg_col);
            surface.stroke_rounded(br, 3.0, border_col, 1.0);
            surface.draw_text(&b.text, &fmt_badge, br, txt_col);
        }
    }

    // Draw Qi badge
    if let Some((ql, qr, txt, weak)) = qi_span {
        let qrect = D2D_RECT_F {
            left: ql,
            top: 1.0,
            right: qr,
            bottom: 19.0,
        };
        if weak {
            surface.fill_rounded(qrect, 4.0, rgba(51, 28, 16, 0.98));
            surface.stroke_rounded(qrect, 4.0, rgba(240, 188, 96, 1.0), 1.0);
            surface.draw_text(&txt, &fmt_qi, qrect, rgba(255, 236, 172, 1.0));
        } else {
            surface.fill_rounded(qrect, 4.0, rgba(13, 36, 51, 0.96));
            surface.stroke_rounded(qrect, 4.0, rgba(107, 166, 175, 1.0), 1.0);
            surface.draw_text(&txt, &fmt_qi, qrect, rgba(213, 249, 255, 1.0));
        }
    }

    // Draw helper tooltip over top zone when hovering/dragging a marker
    if let Some(htxt) = helper_text {
        let hw = (ctx.measure_text_width(&htxt, &fmt_helper) + 16.0).min(w - 8.0);
        let hrect = D2D_RECT_F {
            left: (w - hw) * 0.5,
            top: 1.0,
            right: (w + hw) * 0.5,
            bottom: 19.0,
        };
        surface.fill_rounded(hrect, 4.0, rgba(14, 16, 22, 0.94));
        surface.stroke_rounded(hrect, 4.0, rgba(255, 209, 102, 0.55), 1.0);
        surface.draw_text(&htxt, &fmt_helper, hrect, rgba(255, 229, 158, 1.0));
    }

    // Left / right resize grips when unlocked
    if !state.locked {
        surface.fill_rect(
            D2D_RECT_F {
                left: track_l - 4.0,
                top: track_t - 2.0,
                right: track_l - 2.0,
                bottom: track_b + 2.0,
            },
            rgba(232, 189, 105, 0.85),
        );
        surface.fill_rect(
            D2D_RECT_F {
                left: track_r + 2.0,
                top: track_t - 2.0,
                right: track_r + 4.0,
                bottom: track_b + 2.0,
            },
            rgba(232, 189, 105, 0.85),
        );
    }

    surface.end()?;
    Ok(())
}

fn format_split_label(
    role: &str,
    boss_name: Option<&str>,
    reading: Option<(f64, f64, f64)>,
    width: u32,
) -> String {
    let Some((hp, hp_max, pct)) = reading else {
        return format!("{role} —");
    };
    let boss = if width >= 774 {
        boss_name.map(|n| format!(" {n}")).unwrap_or_default()
    } else {
        String::new()
    };
    let nums = if width >= 562 {
        format!(" {} / {}", fmt_hp(hp), fmt_hp(hp_max))
    } else if width >= 386 {
        format!(" {}", fmt_hp(hp))
    } else {
        String::new()
    };
    format!("[{role}]{boss}{nums} {}%", fmt_pct(pct))
}

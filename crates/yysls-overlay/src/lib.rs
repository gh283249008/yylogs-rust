pub mod boss_hp_overlay;
pub mod buff_overlay;
pub mod buff_settings;
pub mod d2d;
mod dialog_layout;
pub mod dark_theme;
pub mod main_overlay;
pub mod tray;
pub mod window_util;

pub use boss_hp_overlay::{
    clamp_boss_hp_bounds, default_boss_hp_bounds, hit_test_boss_hp, percent_from_client_x,
    render_boss_hp_overlay, show_boss_hp_context_menu, BossHpHit, BossHpMenuAction,
    BossHpOverlayState, BOSS_HP_TRACK_PAD, BOSS_HP_WIN_HEIGHT,
};
pub use buff_overlay::{
    compute_buff_bounds, hit_test_buff_overlay, render_buff_overlay, BuffOverlayHit,
    BuffOverlayState,
};
pub use buff_settings::{
    open_buff_settings_dialog, render_buff_settings_preview_png, BuffCatalogEntry,
    BuffSettingsInput, BuffSettingsResult,
};
pub use d2d::{D2dContext, LayeredSurface};
pub use main_overlay::{
    format_int_commas, format_signed_transfer, hit_test_main_overlay, render_main_overlay,
    show_main_overlay_context_menu, MainOverlayColumnPrefs, MainOverlayHit, MainOverlayMenuAction,
    MainOverlayState, MainOverlayTab,
};
pub use tray::{
    register_global_hotkeys, unregister_global_hotkeys, HistoryMenuItem, TrayAction, TrayHost,
    TrayMenuState, HOTKEY_QUIT, HOTKEY_TOGGLE_LOCK, HOTKEY_TOGGLE_SHOW, WM_TRAY_ICON,
};
pub use window_util::{
    init_dpi_and_com, lparam_point, msg_confirm, msg_error, msg_info, msg_warn, overlay_ex_style,
    pick_folder, pick_save_yylogs, pick_yylogs_files, primary_monitor_bounds, primary_work_area,
    scale_px, set_click_through, shell_open_path_or_url, shell_restart_elevated, to_wide,
    window_dpi_scale, work_area_near, WindowBounds,
};

#[cfg(test)]
mod tests {
    use super::*;
    use yysls_domain::boss_hp::{BossHpMarker, BossHpSnapshot, BossQiReading, HpBarReading, SplitHpReading};
    use yysls_domain::buff_monitor::{BuffMonitorSnapshot, MonitorBuffItem};
    use yysls_domain::combat_model::{OverlayActorRow, OverlayEncounterView};

    #[test]
    fn headless_d2d_renders_all_three_overlays_to_png() {
        let ctx = D2dContext::new().expect("init Direct2D/DirectWrite/WIC");
        let tmp = std::env::temp_dir().join(format!("yysls-overlay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // 1. Main DPS/rDPS overlay (default + Given/Taken optional columns)
        let mut surf = ctx.create_surface(730, 320).unwrap();
        let mut main_state = MainOverlayState {
            mode: "replay".into(),
            locked: false,
            tab: MainOverlayTab::Damage,
            show_given: false,
            show_taken: false,
            scroll_offset: 0,
            service_message: "实时采集中".into(),
            service_detail: String::new(),
            view: Some(OverlayEncounterView {
                encounter_id: "e1".into(),
                title: "愁铃客（挑战模式）".into(),
                zone_name: "首领战".into(),
                active: true,
                duration_seconds: Some(85.0),
                duration_text: "01:25".into(),
                total_damage: 2_011_822.0,
                total_dps: Some(86_223.0),
                attribution_status: "estimated".into(),
                retained: false,
                qi_status: "ok".into(),
                qi_damage: Some(1200.0),
                qi_dps: Some(14.0),
                qi_reason: None,
                actors: vec![
                    OverlayActorRow {
                        id: "p1".into(),
                        name: "无名剑客".into(),
                        school_name: Some("鸣金·虹".into()),
                        school_color: "#e2b25c".into(),
                        is_mechanic: false,
                        damage: 1_211_822.0,
                        dps: Some(52_000.0),
                        damage_percent: Some(60.2),
                        heal: 0.0,
                        absorb_dmg: 0.0,
                        rdps: Some(54_120.0),
                        dps_given: Some(4_200.0),
                        dps_taken: Some(2_080.0),
                        mechanic_damage: 0.0,
                        qi_damage: Some(800.0),
                        qi_dps: Some(9.4),
                        coverage_label: String::new(),
                    },
                    OverlayActorRow {
                        id: "mechanic:xueji".into(),
                        name: "血祭".into(),
                        school_name: None,
                        school_color: "#bd5a76".into(),
                        is_mechanic: true,
                        damage: 0.0,
                        dps: Some(0.0),
                        damage_percent: Some(0.0),
                        heal: 0.0,
                        absorb_dmg: 0.0,
                        rdps: Some(3_850.0),
                        dps_given: Some(3_850.0),
                        dps_taken: Some(0.0),
                        mechanic_damage: 0.0,
                        qi_damage: None,
                        qi_dps: None,
                        coverage_label: String::new(),
                    },
                ],
            }),
        };
        render_main_overlay(&ctx, &mut surf, 730, 320, &main_state).unwrap();
        let main_png = tmp.join("main.png");
        surf.save_png(&main_png).unwrap();
        assert!(std::fs::metadata(&main_png).unwrap().len() > 2000);

        main_state.show_given = true;
        main_state.show_taken = true;
        render_main_overlay(&ctx, &mut surf, 730, 320, &main_state).unwrap();
        let main_gt_png = tmp.join("main-gt.png");
        surf.save_png(&main_gt_png).unwrap();
        assert!(std::fs::metadata(&main_gt_png).unwrap().len() > 2000);

        // Verify scrolling with scrollbar renders cleanly when window is shorter than actor list
        main_state.scroll_offset = 1;
        render_main_overlay(&ctx, &mut surf, 730, 120, &main_state).unwrap();
        main_state.scroll_offset = 0;
        assert_eq!(
            hit_test_main_overlay(515, 306, 730, 320, false, MainOverlayTab::Damage),
            MainOverlayHit::ToggleGiven
        );
        assert_eq!(
            hit_test_main_overlay(579, 306, 730, 320, false, MainOverlayTab::Damage),
            MainOverlayHit::ToggleTaken
        );
        assert_eq!(
            hit_test_main_overlay(515, 306, 730, 320, false, MainOverlayTab::Qi),
            MainOverlayHit::Body
        );

        // 2. Buff Monitor overlay (unlocked + locked transparent)
        let buff_state = BuffOverlayState {
            configured_count: 4,
            locked: false,
            snapshot: BuffMonitorSnapshot {
                status: "active".into(),
                subject: Some("p1".into()),
                manual_subject: false,
                boss_name: Some("愁铃客".into()),
                buffs: vec![
                    MonitorBuffItem {
                        key: "shuogu".into(),
                        style: "shuogu".into(),
                        order: 0,
                        target: "self".into(),
                        target_name: None,
                        id: "1".into(),
                        name: "烁鼓".into(),
                        variant: "+12% 攻击".into(),
                        duration_seconds: Some(12.0),
                        remaining_seconds: Some(8.4),
                        stacks: None,
                        phase: None,
                        estimated: false,
                        uncertain: false,
                    },
                    MonitorBuffItem {
                        key: "bengjie".into(),
                        style: "bengjie".into(),
                        order: 1,
                        target: "boss".into(),
                        target_name: Some("愁铃客".into()),
                        id: "2".into(),
                        name: "崩解".into(),
                        variant: "5 层".into(),
                        duration_seconds: Some(5.0),
                        remaining_seconds: Some(1.6),
                        stacks: Some(5),
                        phase: None,
                        estimated: false,
                        uncertain: false,
                    },
                ],
            },
        };
        render_buff_overlay(&ctx, &mut surf, 256, 156, &buff_state).unwrap();
        let buff_png = tmp.join("buff.png");
        surf.save_png(&buff_png).unwrap();
        assert!(std::fs::metadata(&buff_png).unwrap().len() > 1500);

        // 3. Boss HP overlay (愁铃客 split mode + Qi + markers)
        let boss_state = BossHpOverlayState {
            locked: false,
            hover_marker_key: None,
            dragging_marker_key: None,
            markers: vec![
                BossHpMarker { id: "m1".into(), percent: 70.0 },
                BossHpMarker { id: "m2".into(), percent: 30.5 },
            ],
            snapshot: BossHpSnapshot {
                active: true,
                status: "in-battle".into(),
                boss_actor_hash: Some("b1".into()),
                boss_name: Some("愁铃客".into()),
                hp: Some(12_400_000.0),
                hp_max: Some(20_000_000.0),
                percent: Some(62.0),
                split: Some(SplitHpReading {
                    real: Some(HpBarReading {
                        boss_actor_hash: "b1".into(),
                        hp: 6_800_000.0,
                        hp_max: 10_000_000.0,
                        percent: 68.0,
                        observed_at: None,
                    }),
                    fake: Some(HpBarReading {
                        boss_actor_hash: "b2".into(),
                        hp: 4_500_000.0,
                        hp_max: 10_000_000.0,
                        percent: 45.0,
                        observed_at: None,
                    }),
                }),
                qi: Some(BossQiReading {
                    current: 0.0,
                    weak: true,
                    extra_ms: Some(1500),
                    remaining_tenths: Some(42),
                }),
            },
        };
        render_boss_hp_overlay(&ctx, &mut surf, 720, BOSS_HP_WIN_HEIGHT as u32, &boss_state).unwrap();
        let boss_png = tmp.join("boss-hp.png");
        surf.save_png(&boss_png).unwrap();
        assert!(std::fs::metadata(&boss_png).unwrap().len() > 1500);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

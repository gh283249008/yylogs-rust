//! Logical units for the home page, shared by Direct2D previews and native controls.
use super::art::{glyph, ink, landscape, rect};
use super::{Action, Home, HomeCanvas, Panel};
use anyhow::Result;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR};
use yysls_overlay::d2d::{align_center, align_left, align_right, weight_normal, weight_semibold};
use yysls_overlay::{D2dContext, LayeredSurface};

pub(super) const WIDTH: i32 = 976;
pub(super) const HEIGHT: i32 = 628;
pub(super) const BUTTONS: usize = 28;
pub(super) const PAGE: usize = 6;
// Keep the mark's charcoal and gold at native sRGB values. Copper is
// reserved for the active indicator and sunset, never small body type.
const BACK: u32 = 0x14181F;
const GOLD: u32 = 0xE8C87A;
const SIDE: u32 = 0x1A1F28;
const SURFACE: u32 = 0x1E242E;
const BORDER: u32 = 0x343C48;
const SELECTED: u32 = 0x3D2E27;
const TEXT: u32 = 0xF3F1EC;
const SECONDARY: u32 = 0xB6BBC5;
const QUIET: u32 = 0x9AA3B2;
const SUCCESS: u32 = 0x8AD5B2;

#[derive(Clone)]
pub(super) struct Button {
    pub area: D2D_RECT_F,
    pub title: String,
    pub action: Action,
}

#[derive(Default)]
pub(super) struct Layout {
    pub buttons: Vec<Button>,
    pub input: Option<D2D_RECT_F>,
}

struct Draw<'a> {
    ctx: &'a D2dContext,
    s: &'a LayeredSurface,
    layout: Layout,
}

#[derive(Clone, Copy)]
enum Kind {
    Primary,
    Secondary,
    Quiet,
    Accent,
    Danger,
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

#[allow(clippy::too_many_arguments)]
impl Draw<'_> {
    fn label(
        &self,
        area: D2D_RECT_F,
        text: &str,
        size: f32,
        tone: u32,
        strong: bool,
        align: Align,
    ) -> Result<()> {
        let a = match align {
            Align::Left => align_left(),
            Align::Center => align_center(),
            Align::Right => align_right(),
        };
        let font = self.ctx.text_format(
            "Microsoft YaHei UI",
            size,
            if strong {
                weight_semibold()
            } else {
                weight_normal()
            },
            a,
            true,
        )?;
        let width = (area.right - area.left).max(1.);
        let mut value = text
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(256)
            .collect::<String>();
        if !value.is_empty() && self.ctx.measure_text_width(&value, &font) > width {
            let limits: Vec<_> = value.char_indices().map(|(i, _)| i).collect();
            let keep = limits.partition_point(|i| {
                self.ctx.measure_text_width(&format!("{}…", &value[..*i]), &font) <= width
            });
            value.truncate(limits[keep.saturating_sub(1)]);
            value.push('…');
        }
        self.s.draw_text(&value, &font, area, ink(tone));
        Ok(())
    }

    fn text(
        &self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        text: &str,
        size: f32,
        tone: u32,
        bold: bool,
    ) -> Result<()> {
        self.label(rect(x, y, w, h), text, size, tone, bold, Align::Left)
    }

    fn line(&self, x: f32, y: f32, end: f32) {
        self.s.draw_line(x, y + 0.5, end, y + 0.5, ink(BORDER), 1.);
    }

    fn add(&mut self, area: D2D_RECT_F, title: &str, action: Action) {
        self.layout.buttons.push(Button {
            area,
            title: title.to_owned(),
            action,
        });
    }

    fn button(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        title: &str,
        kind: Kind,
        action: Action,
    ) -> Result<()> {
        let r = rect(x, y, w, h);
        let (fill, border, text) = match kind {
            Kind::Primary => (GOLD, GOLD, BACK),
            Kind::Secondary => (0x2A303B, 0x505865, TEXT),
            Kind::Accent => (SELECTED, 0x895D3D, GOLD),
            Kind::Quiet => (0, 0, GOLD),
            Kind::Danger => (0x322729, 0x5A3B3D, 0xF3A7A2),
        };
        if fill != 0 {
            self.s.fill_rounded(r, 7., ink(fill));
            self.s
                .stroke_rounded(rect(x + 0.5, y + 0.5, w - 1., h - 1.), 7., ink(border), 1.);
        }
        self.label(
            r,
            title,
            if h >= 36. { 14. } else { 13. },
            text,
            true,
            Align::Center,
        )?;
        self.add(r, title, action);
        Ok(())
    }

    fn side(&mut self, home: &Home, logo: &ID2D1Bitmap) -> Result<()> {
        self.s.fill_rect(rect(0., 0., 184., 628.), ink(SIDE));
        self.s.fill_rect(rect(183., 0., 1., 628.), ink(BORDER));
        let side = crate::site_logo::SIZE as f32;
        let bounds = rect(26., 28., side, side);
        unsafe {
            self.s
                .rt
                .DrawBitmap(logo, Some(&bounds), 1., D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
        }
        self.text(70., 22., 100., 28., "燕云", 21., TEXT, true)?;
        self.text(71., 47., 100., 18., "L O G S", 11., GOLD, true)?;
        let names = [
            ("战斗概览", Panel::Overview),
            ("本地记录", Panel::History),
            ("网页报告", Panel::Reports),
            ("设置", Panel::Settings),
        ];
        for (i, (name, which)) in names.into_iter().enumerate() {
            let y = 106. + i as f32 * 54.;
            let area = rect(16., y, 151., 44.);
            let active = which == home.panel;
            let col = if active { GOLD } else { SECONDARY };
            if active {
                self.s.fill_rounded(area, 8., ink(SELECTED));
                self.s.fill_rounded(rect(16., y + 12., 3., 20.), 1.5, ink(0xF19D65));
            }
            glyph(self.s, i, 43., y + 22., ink(col));
            self.text(67., y, 96., 44., name, 15., col, active)?;
            self.add(area, name, Action::Panel(which));
        }
        self.line(23., 504., 161.);
        let account = home.reports.user();
        let label = account
            .and_then(|u| {
                u.display_name
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or(u.username.as_deref())
            })
            .unwrap_or(if account.is_some() {
                "已登录"
            } else {
                "登录账号"
            });
        self.s.fill_ellipse(40., 545., 18., 18., ink(SELECTED));
        glyph(self.s, 5, 40., 545., ink(GOLD));
        self.text(68., 521., 100., 26., label, 14., TEXT, true)?;
        self.text(68., 546., 100., 22., "上传工作台", 12., QUIET, false)?;
        self.add(rect(17., 516., 151., 59.), "打开上传工作台", Action::Upload);
        self.text(
            23.,
            585.,
            144.,
            22.,
            &format!("v{}   ·   常规版", yysls_config::APP_VERSION),
            12.,
            QUIET,
            false,
        )
    }

    fn header(&mut self, home: &Home) -> Result<()> {
        let title = match home.panel {
            Panel::Overview => "战斗概览",
            Panel::History => "本地记录",
            Panel::Reports if home.reports.detail().is_some() => "报告详情",
            Panel::Reports => "网页报告",
            Panel::Settings => "设置",
        };
        self.text(216., 22., 310., 42., title, 24., TEXT, true)?;
        let area = rect(798., 24., 146., 38.);
        self.s.fill_rounded(area, 7., ink(GOLD));
        glyph(self.s, 4, 821., 43., ink(BACK));
        let label = if home.info.upload_open {
            "返回上传工作台"
        } else {
            "上传工作台"
        };
        self.label(
            rect(834., 24., 106., 38.),
            label,
            14.,
            BACK,
            true,
            Align::Center,
        )?;
        self.add(area, label, Action::Upload);
        if home.info.replay {
            self.button(649., 25., 134., 36., "返回实时统计", Kind::Accent, Action::Live)?;
        }
        Ok(())
    }

    fn local_rows(&mut self, home: &Home, compact: bool) -> Result<()> {
        let first = if compact { 0 } else { home.offset() };
        let top = if compact { 352. } else { 150. };
        let height = if compact { 59. } else { 61. };
        let amount = if compact { 3 } else { PAGE };
        let rows = &home.info.history;
        self.s
            .fill_rounded(rect(216., top, 728., height * amount as f32), 11., ink(SURFACE));
        if rows.is_empty() {
            let text = if home.info.history_pending {
                "正在读取本地战斗…"
            } else {
                "暂无战斗记录"
            };
            let y = top + height * amount as f32 / 2. - 30.;
            self.label(rect(232., y, 696., 30.), text, 17., TEXT, true, Align::Center)?;
            self.label(
                rect(236., y + 34., 688., 24.),
                "完成战斗后，可以在这里回看统计。",
                13.,
                SECONDARY,
                false,
                Align::Center,
            )?;
        }
        for (n, entry) in rows.iter().skip(first).take(amount).enumerate() {
            let y = top + n as f32 * height;
            if n > 0 {
                self.line(235., y, 925.);
            }
            let (time, target) = entry
                .label
                .split_once(" · ")
                .unwrap_or(("本地记录", entry.label.as_str()));
            let item = rect(224., y + 2., 712., height - 4.);
            self.label(
                rect(235., y, 34., height),
                &format!("{:02}", first + n + 1),
                13.,
                QUIET,
                true,
                Align::Center,
            )?;
            self.text(288., y, 300., height, target, 15., TEXT, true)?;
            self.text(614., y, 210., height, time, 13., SECONDARY, false)?;
            self.label(
                rect(843., y, 78., height),
                "回看  ›",
                14.,
                GOLD,
                true,
                Align::Right,
            )?;
            self.add(
                item,
                &format!("回看 {}", entry.label),
                Action::View(entry.file.clone()),
            );
        }
        if !compact {
            self.pages(home, rows.len())?;
        }
        Ok(())
    }

    fn overview(&mut self, home: &Home) -> Result<()> {
        landscape(self.s)?;
        let info = &home.info;
        let dot = if info.active { SUCCESS } else { GOLD };
        self.s.fill_ellipse(248., 119., 4., 4., ink(dot));
        let status = if info.active { "采集中" } else { "采集服务" };
        self.text(261., 107., 210., 24., status, 13., dot, true)?;
        let service = if info.message.trim().is_empty() {
            "正在启动"
        } else {
            &info.message
        };
        self.text(243., 136., 384., 42., service, 26., TEXT, true)?;
        self.text(244., 180., 374., 26., &info.detail, 13., 0xDED5CE, false)?;
        if info.replay {
            self.button(244., 226., 120., 36., "返回实时统计", Kind::Accent, Action::Live)?;
        } else {
            self.button(
                244.,
                226.,
                120.,
                36.,
                if info.visible[0] {
                    "隐藏统计窗"
                } else {
                    "显示统计窗"
                },
                Kind::Accent,
                Action::Visible(0),
            )?;
        }
        self.button(
            376.,
            226.,
            128.,
            36.,
            "检查采集环境",
            Kind::Secondary,
            Action::Runtime,
        )?;
        self.text(216., 303., 270., 42., "最近战斗", 17., TEXT, true)?;
        self.button(
            840.,
            308.,
            104.,
            32.,
            "全部记录  ›",
            Kind::Quiet,
            Action::Panel(Panel::History),
        )?;
        self.local_rows(home, true)?;
        self.text(
            216.,
            555.,
            506.,
            32.,
            "关闭首页后，采集器会留在系统托盘。",
            13.,
            SECONDARY,
            false,
        )?;
        self.button(
            812.,
            554.,
            132.,
            34.,
            "状态与版本",
            Kind::Secondary,
            Action::Status,
        )
    }

    fn pages(&mut self, home: &Home, count: usize) -> Result<()> {
        let total = count.div_ceil(PAGE).max(1);
        let page = home.offset() / PAGE;
        self.text(
            220.,
            555.,
            320.,
            34.,
            &format!("第 {} / {} 页", page + 1, total),
            13.,
            SECONDARY,
            false,
        )?;
        if page > 0 {
            self.button(746., 555., 92., 34., "上一页", Kind::Secondary, Action::Prev)?;
        }
        if page + 1 < total {
            self.button(852., 555., 92., 34., "下一页", Kind::Accent, Action::Next)?;
        }
        Ok(())
    }

    fn history(&mut self, home: &Home) -> Result<()> {
        self.text(
            216.,
            88.,
            438.,
            36.,
            "显示最近保存的战斗。选择一场，在统计窗中回看。",
            13.,
            SECONDARY,
            false,
        )?;
        self.button(
            692.,
            89.,
            140.,
            34.,
            "打开记录目录",
            Kind::Secondary,
            Action::Folder,
        )?;
        self.button(
            845.,
            89.,
            99.,
            34.,
            if home.info.history_pending {
                "读取中…"
            } else {
                "刷新"
            },
            Kind::Accent,
            Action::Rescan,
        )?;
        self.local_rows(home, false)
    }

    fn web(&mut self, home: &Home) -> Result<()> {
        let reports = &home.reports;
        let detail = reports.detail();
        let Some(user) = reports.user() else {
            self.s
                .fill_rounded(rect(216., 86., 728., 429.), 12., ink(SURFACE));
            self.s.fill_ellipse(580., 213., 33., 33., ink(SELECTED));
            glyph(self.s, 2, 580., 213., ink(GOLD));
            self.label(
                rect(256., 265., 648., 34.),
                "查看已上传的战斗",
                21.,
                TEXT,
                true,
                Align::Center,
            )?;
            self.label(
                rect(249., 312., 662., 26.),
                "请在上传工作台登录，再回到这里读取报告。",
                14.,
                SECONDARY,
                false,
                Align::Center,
            )?;
            self.button(
                491.,
                371.,
                178.,
                42.,
                "打开上传工作台",
                Kind::Primary,
                Action::Upload,
            )?;
            self.button(
                794.,
                554.,
                150.,
                36.,
                "在浏览器打开  ↗",
                Kind::Secondary,
                Action::Library,
            )?;
            return Ok(());
        };
        if let Some(r) = detail {
            self.button(
                216.,
                89.,
                114.,
                36.,
                "‹  返回报告库",
                Kind::Secondary,
                Action::Back,
            )?;
            self.text(
                350.,
                89.,
                395.,
                36.,
                &format!("报告 {}  ·  {} 场战斗", r.code, r.fights.len()),
                14.,
                SECONDARY,
                false,
            )?;
            self.button(
                787.,
                89.,
                157.,
                36.,
                "打开完整网页  ↗",
                Kind::Accent,
                Action::Website(None),
            )?;
        } else {
            let personal = user.role.as_deref() == Some("user");
            let width = if personal || reports.busy() { 487. } else { 600. };
            let box_area = rect(216., 86., width, 38.);
            self.s.fill_rounded(box_area, 7., ink(0x1C2533));
            self.s.stroke_rounded(box_area, 7., ink(0x565E6B), 1.);
            self.layout.input = Some(rect(228., 95., width - 24., 21.));
            if home.preview {
                self.text(
                    228.,
                    86.,
                    width - 24.,
                    38.,
                    "粘贴本站报告链接或编号",
                    13.,
                    QUIET,
                    false,
                )?;
            }
            self.button(
                216. + width + 11.,
                86.,
                106.,
                38.,
                "读取报告",
                Kind::Accent,
                Action::Lookup,
            )?;
            if reports.busy() {
                self.button(834., 86., 110., 38., "取消", Kind::Secondary, Action::Cancel)?;
            } else if personal {
                self.button(834., 86., 110., 38., "刷新列表", Kind::Secondary, Action::Refresh)?;
            }
        }
        if detail.is_none() {
            self.text(217., 129., 715., 33., reports.notice(), 13., SECONDARY, false)?;
        }
        let count = home.item_count();
        if count == 0 {
            self.s
                .fill_rounded(rect(216., 180., 728., 324.), 12., ink(SURFACE));
            let text = if reports.busy() {
                "正在读取…"
            } else if detail.is_some() {
                "报告中没有场次"
            } else {
                "尚未显示报告"
            };
            self.label(rect(244., 279., 672., 48.), text, 18., TEXT, true, Align::Center)?;
            self.label(
                rect(244., 331., 672., 42.),
                "也可以前往网站的报告库选择要查看的报告。",
                14.,
                SECONDARY,
                false,
                Align::Center,
            )?;
            return self.button(
                500.,
                398.,
                160.,
                36.,
                "打开网页报告库  ↗",
                Kind::Accent,
                Action::Library,
            );
        }
        let height = 59.;
        let first = home.offset();
        self.s
            .fill_rounded(rect(216., 170., 728., height * PAGE as f32), 12., ink(SURFACE));
        let people = |v: Option<usize>| v.map_or_else(|| "人数未知".into(), |n| format!("{n} 人"));
        for i in 0..PAGE.min(count.saturating_sub(first)) {
            let y = 170. + i as f32 * height;
            let hit = rect(223., y + 2., 714., height - 4.);
            if i > 0 {
                self.line(237., y, 922.);
            }
            if let Some(detail) = detail {
                let fight = &detail.fights[first + i];
                let duration = fight
                    .duration_seconds
                    .filter(|x| x.is_finite() && *x >= 0.)
                    .map(|x| format!("{x:.1} 秒"))
                    .unwrap_or_else(|| "时长未知".into());
                self.text(237., y, 59., height, &format!("#{}", fight.id), 13., QUIET, false)?;
                self.text(298., y, 215., height, &fight.name, 15., TEXT, true)?;
                let (outcome, col) = match fight.outcome.as_deref() {
                    Some("kill") => ("击杀", SUCCESS),
                    Some("wipe") => ("团灭", 0xECA5A0),
                    _ => ("未知", QUIET),
                };
                self.text(536., y, 62., height, outcome, 13., col, true)?;
                self.text(613., y, 102., height, &duration, 13., SECONDARY, false)?;
                self.text(
                    735.,
                    y,
                    87.,
                    height,
                    &people(fight.players),
                    13.,
                    SECONDARY,
                    false,
                )?;
                self.label(
                    rect(832., y, 87., height),
                    "网页  ↗",
                    13.,
                    GOLD,
                    true,
                    Align::Right,
                )?;
                self.add(
                    hit,
                    &format!("网页查看 {}", fight.name),
                    Action::Website(Some(fight.id)),
                );
            } else if let Some(lib) = reports.library() {
                let row = &lib.page(home.page_index(), PAGE)[i];
                let time = row
                    .start_time
                    .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                    .and_then(|d| yysls_storage::session_scan::local_fight_time(&d.to_rfc3339()))
                    .unwrap_or_else(|| "时间未知".into());
                let title = if row.encounters.is_empty() {
                    format!("报告 {}", row.code)
                } else {
                    row.encounters
                        .iter()
                        .take(4)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("、")
                };
                self.text(238., y + 6., 362., 25., &title, 15., TEXT, true)?;
                self.text(238., y + 30., 365., 21., &time, 12., QUIET, false)?;
                if row.archived {
                    self.text(595., y, 74., height, "已归档", 12., GOLD, false)?;
                }
                let times = row
                    .fight_count
                    .map_or_else(|| "场次未知".into(), |n| format!("{n} 场"));
                self.text(672., y, 78., height, &times, 13., SECONDARY, false)?;
                self.text(758., y, 77., height, &people(row.players), 13., SECONDARY, false)?;
                self.label(
                    rect(836., y, 85., height),
                    "详情  ›",
                    13.,
                    GOLD,
                    true,
                    Align::Right,
                )?;
                self.add(hit, &format!("读取 {}", title), Action::Report(row.code.clone()));
            }
        }
        self.pages(home, count)?;
        if detail.is_none() {
            self.button(
                484.,
                557.,
                177.,
                32.,
                "打开网页报告库  ↗",
                Kind::Quiet,
                Action::Library,
            )?;
        }
        Ok(())
    }

    fn settings(&mut self, home: &Home) -> Result<()> {
        let info = &home.info;
        self.s
            .fill_rounded(rect(216., 86., 728., 200.), 11., ink(SURFACE));
        for (i, title) in ["战斗统计", "增益与减益", "首领血条"].iter().enumerate() {
            let y = 87. + i as f32 * 66.;
            if i > 0 {
                self.line(237., y, 923.);
            }
            self.text(239., y + 10., 350., 25., title, 15., TEXT, true)?;
            self.text(
                239.,
                y + 34.,
                355.,
                22.,
                [
                    "伤害、治疗与团队贡献",
                    "可选择监控项目与玩家",
                    "血量、真气与阶段标记",
                ][i],
                12.,
                SECONDARY,
                false,
            )?;
            if i == 1 {
                self.button(
                    570.,
                    y + 16.,
                    114.,
                    34.,
                    "监控设置",
                    Kind::Secondary,
                    Action::Buff,
                )?;
            }
            self.button(
                696.,
                y + 16.,
                108.,
                34.,
                if info.locked[i] { "已锁定" } else { "可拖动" },
                if info.locked[i] {
                    Kind::Accent
                } else {
                    Kind::Secondary
                },
                Action::Lock(i),
            )?;
            self.button(
                816.,
                y + 16.,
                106.,
                34.,
                if info.visible[i] { "已显示" } else { "已隐藏" },
                if info.visible[i] {
                    Kind::Accent
                } else {
                    Kind::Secondary
                },
                Action::Visible(i),
            )?;
        }
        self.s
            .fill_rounded(rect(216., 302., 728., 154.), 11., ink(SURFACE));
        self.text(239., 314., 342., 26., "记录目录", 15., TEXT, true)?;
        self.text(239., 340., 431., 26., &info.folder, 13., SECONDARY, false)?;
        self.button(
            690.,
            322.,
            109.,
            34.,
            "更改目录",
            Kind::Secondary,
            Action::ChangeFolder,
        )?;
        self.button(811., 322., 111., 34., "打开目录", Kind::Secondary, Action::Folder)?;
        self.line(237., 376., 923.);
        self.text(239., 388., 214., 28., "采集驱动", 15., TEXT, true)?;
        self.text(
            239.,
            415.,
            411.,
            21.,
            "Npcap  ·  安装前会请求确认",
            12.,
            SECONDARY,
            false,
        )?;
        self.button(690., 398., 109., 34., "安装诊断", Kind::Secondary, Action::Logs)?;
        self.button(
            811.,
            398.,
            111.,
            34.,
            if info.driver_busy {
                "检查中…"
            } else {
                "检查环境"
            },
            Kind::Accent,
            Action::Runtime,
        )?;
        self.s
            .fill_rounded(rect(216., 472., 728., 63.), 11., ink(SURFACE));
        self.text(239., 472., 275., 63., "启动时打开首页", 15., TEXT, true)?;
        self.button(
            816.,
            486.,
            106.,
            34.,
            if home.prefs.open_on_start {
                "已开启"
            } else {
                "已关闭"
            },
            if home.prefs.open_on_start {
                Kind::Accent
            } else {
                Kind::Secondary
            },
            Action::OnStart,
        )?;
        self.button(
            216.,
            556.,
            114.,
            36.,
            "状态与版本",
            Kind::Secondary,
            Action::Status,
        )?;
        self.button(
            342.,
            556.,
            116.,
            36.,
            if info.ready_update {
                "重启更新"
            } else {
                "检查更新"
            },
            Kind::Secondary,
            Action::Update,
        )?;
        self.button(820., 556., 124., 36., "退出采集器", Kind::Danger, Action::Quit)
    }
}

pub(super) fn draw(ctx: &D2dContext, canvas: &HomeCanvas, home: &Home) -> Result<Layout> {
    let s = &canvas.frame;
    let mut d = Draw {
        ctx,
        s,
        layout: Layout::default(),
    };
    s.begin();
    let result = (|| -> Result<()> {
        s.fill_rect(rect(0., 0., WIDTH as f32 + 1., HEIGHT as f32 + 1.), ink(BACK));
        d.side(home, &canvas.logo)?;
        d.header(home)?;
        match home.panel {
            Panel::Overview => d.overview(home),
            Panel::History => d.history(home),
            Panel::Reports => d.web(home),
            Panel::Settings => d.settings(home),
        }
    })();
    s.end()?;
    result?;
    anyhow::ensure!(d.layout.buttons.len() <= BUTTONS, "首页控件数量超出布局");
    Ok(d.layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(rgb: u32) -> f64 {
        let linear = |shift: u32| {
            let s = ((rgb >> shift) & 0xff) as f64 / 255.;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(16) + 0.7152 * linear(8) + 0.0722 * linear(0)
    }

    #[test]
    fn small_labels_retain_contrast_on_home_surfaces() {
        for tone in [TEXT, SECONDARY, QUIET, GOLD, SUCCESS] {
            for background in [BACK, SIDE, SURFACE, SELECTED] {
                let ratio = (luminance(tone) + 0.05) / (luminance(background) + 0.05);
                assert!(ratio >= 4.5, "#{tone:06x} on #{background:06x}: {ratio:.2}");
            }
        }
    }
}

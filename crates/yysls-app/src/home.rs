//! Native launcher and report browser on the collector's existing UI thread.
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DrawFocusRect, EndPaint, FillRect, FrameRect, InvalidateRect, SetBkColor, SetTextColor,
    HDC, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, EM_SETLIMITTEXT, ODS_FOCUS, ODS_SELECTED};
use windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::*;
use yysls_config::AppConfigBundle;
use yysls_overlay::dark_theme::{
    apply_dark_control_theme, apply_dark_window_chrome, rgb, set_edit_placeholder, DarkGdiResources,
    COL_BG_INPUT, COL_TEXT_PRIMARY,
};
use yysls_overlay::{
    msg_warn, primary_work_area, scale_px, shell_open_path_or_url, to_wide, window_dpi_scale,
    work_area_near, D2dContext, HistoryMenuItem, LayeredSurface,
};
use yysls_storage::UploadClient;

use crate::home_reports::Reports;
use crate::site_logo::SiteLogo;
use crate::{collector_ui, uploader_ui};
#[path = "home_art.rs"]
mod art;
#[path = "home_scene.rs"]
mod scene;
use scene::{Layout, BUTTONS, HEIGHT, PAGE, WIDTH};

const CLASS: PCWSTR = w!("YyslsLogsNativeHome");
const COMMAND_BASE: usize = 4100;
const INPUT_ID: usize = 4140;
const WM_REBUILD: u32 = WM_APP + 103;
const WM_WORKBENCH: u32 = WM_APP + 105;
const WM_REVEAL: u32 = WM_APP + 104;

#[derive(Clone, Debug, PartialEq, Eq, Copy, Default)]
pub enum Panel {
    #[default]
    Overview,
    History,
    Reports,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Panel(Panel),
    View(PathBuf),
    Report(String),
    Website(Option<u64>),
    Lock(usize),
    Visible(usize),
    Upload,
    Live,
    Folder,
    ChangeFolder,
    Status,
    Runtime,
    Logs,
    Buff,
    Update,
    Quit,
    OnStart,
    Rescan,
    Lookup,
    Refresh,
    Library,
    Back,
    Prev,
    Next,
    Cancel,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
struct Preferences {
    open_on_start: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self { open_on_start: true }
    }
}

impl Preferences {
    fn path(root: &Path) -> PathBuf {
        root.join("home-preferences.json")
    }
    fn load(root: &Path) -> Self {
        std::fs::read(Self::path(root))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    fn toggle(&mut self, root: &Path) -> Result<()> {
        let next = Self {
            open_on_start: !self.open_on_start,
        };
        yysls_storage::ledger::atomic_write_json(&Self::path(root), &next, true)?;
        *self = next;
        Ok(())
    }
}

#[derive(Default)]
pub struct Info {
    pub message: String,
    pub detail: String,
    pub active: bool,
    pub replay: bool,
    pub ready_update: bool,
    pub driver_busy: bool,
    pub history_pending: bool,
    pub history: Vec<HistoryMenuItem>,
    pub folder: String,
    pub locked: [bool; 3],
    pub visible: [bool; 3],
    pub upload_open: bool,
}

struct HomeCanvas {
    frame: LayeredSurface,
    logo: windows::Win32::Graphics::Direct2D::ID2D1Bitmap,
}

struct Home {
    hwnd: HWND,
    children: Vec<HWND>,
    edit: HWND,
    scale: f32,
    d2d: D2dContext,
    gdi: DarkGdiResources,
    surface: Option<HomeCanvas>,
    layout: Layout,
    panel: Panel,
    local_page: usize,
    list_page: usize,
    detail_page: usize,
    bundle: Arc<AppConfigBundle>,
    resources: PathBuf,
    data: PathBuf,
    prefs: Preferences,
    client: Arc<UploadClient>,
    reports: Reports,
    info: Info,
    preview: bool,
}

thread_local! {
    static HOME: RefCell<Option<Home>> = const { RefCell::new(None) };
    static WINDOW: Cell<HWND> = Cell::new(HWND::default());
    static PENDING: Cell<bool> = const { Cell::new(false) };
}

fn with_home<R: Default>(f: impl FnOnce(&mut Home) -> R) -> R {
    HOME.with(|store| {
        let Ok(mut app) = store.try_borrow_mut() else {
            return R::default();
        };
        app.as_mut().map(f).unwrap_or_default()
    })
}

fn target() -> HWND {
    WINDOW.with(Cell::get)
}

pub fn shows_history() -> bool {
    let hwnd = target();
    hwnd != HWND::default()
        && unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
        && with_home(|ui| !ui.preview && matches!(ui.panel, Panel::Overview | Panel::History))
}

pub fn changed() {
    let hwnd = target();
    if hwnd == HWND::default() {
        return;
    }
    PENDING.with(|p| {
        if !p.replace(true) && unsafe { PostMessageW(hwnd, WM_REBUILD, WPARAM(0), LPARAM(0)) }.is_err() {
            p.set(false);
        }
    });
}

pub fn show_existing() {
    if let Ok(window) = unsafe { FindWindowW(CLASS, PCWSTR::null()) } {
        unsafe {
            let _ = PostMessageW(window, WM_REVEAL, WPARAM(0), LPARAM(0));
        }
    }
}

/// The existing uploader executable can activate the collector's workbench.
/// No command-line values, files or credentials are forwarded to the window.
pub fn request_workbench() -> bool {
    unsafe {
        FindWindowW(CLASS, PCWSTR::null())
            .is_ok_and(|window| PostMessageW(window, WM_WORKBENCH, WPARAM(0), LPARAM(0)).is_ok())
    }
}

pub fn reveal() {
    let hwnd = target();
    if hwnd == HWND::default() {
        return;
    }
    unsafe {
        let _ = ShowWindow(
            hwnd,
            if IsIconic(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            },
        );
        let _ = SetForegroundWindow(hwnd);
    }
    collector_ui::ensure_recent_history();
    changed();
}

pub fn shutdown() {
    let hwnd = target();
    if hwnd != HWND::default() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    WINDOW.with(|p| p.set(HWND::default()));
    HOME.with(|p| {
        p.borrow_mut().take();
    });
}

pub fn pretranslate(msg: &MSG) -> bool {
    let h = target();
    if h == HWND::default() || (msg.hwnd != h && !unsafe { IsChild(h, msg.hwnd) }.as_bool()) {
        return false;
    }
    if msg.message == WM_KEYDOWN {
        if msg.wParam.0 == VK_ESCAPE.0 as usize {
            unsafe {
                let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            return true;
        }
        if msg.wParam.0 == VK_RETURN.0 as usize {
            let focus = unsafe { GetFocus() };
            let action = with_home(|ui| {
                if focus == ui.edit && ui.layout.input.is_some() {
                    return Some(Action::Lookup);
                }
                let i = ui.children.iter().position(|w| *w == focus)?;
                ui.layout.buttons.get(i).map(|b| b.action.clone())
            });
            if let Some(action) = action {
                perform(action);
            }
            return true;
        }
    }
    unsafe { IsDialogMessageW(h, msg).as_bool() }
}

impl Home {
    fn item_count(&self) -> usize {
        match self.panel {
            Panel::Reports => self
                .reports
                .detail()
                .map(|r| r.fights.len())
                .or_else(|| self.reports.library().map(|r| r.len()))
                .unwrap_or(0),
            Panel::History => self.info.history.len(),
            _ => 0,
        }
    }
    fn page_mut(&mut self) -> &mut usize {
        match self.panel {
            Panel::Reports if self.reports.detail().is_some() => &mut self.detail_page,
            Panel::Reports => &mut self.list_page,
            _ => &mut self.local_page,
        }
    }
    fn page_index(&self) -> usize {
        let page = match self.panel {
            Panel::Reports if self.reports.detail().is_some() => self.detail_page,
            Panel::Reports => self.list_page,
            _ => self.local_page,
        };
        page.min(self.item_count().saturating_sub(1) / PAGE)
    }
    fn offset(&self) -> usize {
        self.page_index() * PAGE
    }
    fn render(&mut self) -> Result<()> {
        let w = scale_px(WIDTH, self.scale) as u32;
        let h = scale_px(HEIGHT, self.scale) as u32;
        let mut canvas = match self.surface.take() {
            Some(old) if old.frame.width == w && old.frame.height == h => old,
            _ => {
                let frame = self.d2d.create_surface(w, h)?;
                let logo = SiteLogo::bitmap(&self.d2d, &frame, self.scale)?;
                HomeCanvas { frame, logo }
            }
        };
        unsafe {
            canvas.frame.rt.SetDpi(self.scale * 96., self.scale * 96.);
        }
        self.layout = scene::draw(&self.d2d, &canvas, self)?;
        canvas.frame.copy_pixels()?;
        self.surface = Some(canvas);
        Ok(())
    }
}

fn pixel(area: D2D_RECT_F, scale: f32) -> RECT {
    let px = |d: f32| (d * scale).round() as i32;
    RECT {
        left: px(area.left),
        top: px(area.top),
        right: px(area.right),
        bottom: px(area.bottom),
    }
}

// Do not retain a RefCell borrow across child window messages or a modal dialog.
fn layout_controls() {
    let Some((h, children, edit, scale, buttons, input, font)) = with_home(|ui| {
        Some((
            ui.hwnd,
            ui.children.clone(),
            ui.edit,
            ui.scale,
            ui.layout.buttons.clone(),
            ui.layout.input,
            ui.gdi.font_body.0 as usize,
        ))
    }) else {
        return;
    };
    unsafe {
        let place = |ctrl: HWND, a: D2D_RECT_F| {
            let r = pixel(a, scale);
            let _ = SetWindowPos(
                ctrl,
                HWND::default(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(ctrl, None, false);
        };
        for (i, child) in children.iter().enumerate() {
            if let Some(b) = buttons.get(i) {
                let _ = SetWindowTextW(*child, PCWSTR(to_wide(&b.title).as_ptr()));
                place(*child, b.area);
            } else {
                let _ = ShowWindow(*child, SW_HIDE);
            }
        }
        if let Some(area) = input {
            SendMessageW(edit, WM_SETFONT, WPARAM(font), LPARAM(0));
            place(edit, area);
        } else {
            let _ = ShowWindow(edit, SW_HIDE);
        }
        let _ = InvalidateRect(h, None, false);
    }
}

fn rebuild() {
    PENDING.with(|p| p.set(false));
    let h = target();
    if h == HWND::default() {
        return;
    }
    let visible = unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() };
    let info = if visible { collector_ui::home_info() } else { None };
    let mut clear = false;
    let render = with_home(|ui| {
        let before = ui.reports.user().map(|u| (u.id.clone(), u.role.clone()));
        ui.reports.poll();
        if before != ui.reports.user().map(|u| (u.id.clone(), u.role.clone())) {
            ui.list_page = 0;
            ui.detail_page = 0;
            clear = true;
        }
        if !visible {
            ui.surface = None;
            return None;
        }
        if let Some(info) = info {
            ui.info = info;
        }
        Some(ui.render())
    });
    if clear {
        if let Some(edit) = with_home(|ui| Some(ui.edit)) {
            unsafe {
                let _ = SetWindowTextW(edit, w!(""));
            }
        }
    }
    match render {
        Some(Ok(())) => layout_controls(),
        Some(Err(e)) => {
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
            msg_warn(h, "首页绘制失败", &e.to_string());
        }
        None => {}
    }
}

fn perform(action: Action) {
    let h = target();
    if h == HWND::default() {
        return;
    }
    let Some(preview) = with_home(|ui| Some(ui.preview)) else {
        return;
    };
    if preview
        && !matches!(
            action,
            Action::Panel(_) | Action::Prev | Action::Next | Action::Back | Action::Cancel
        )
    {
        return;
    }
    match action {
        Action::Panel(next) => {
            with_home(|ui| {
                if next != Panel::Reports {
                    ui.reports.cancel();
                }
                ui.panel = next;
            });
            if !preview {
                collector_ui::ensure_recent_history();
            }
        }
        Action::Prev | Action::Next => with_home(|ui| {
            let page = ui.page_index();
            let last = ui.item_count().saturating_sub(1) / PAGE;
            *ui.page_mut() = if action == Action::Prev {
                page.saturating_sub(1)
            } else {
                (page + 1).min(last)
            };
        }),
        Action::Upload => {
            let args = with_home(|ui| {
                Some((
                    ui.bundle.clone(),
                    ui.resources.clone(),
                    ui.data.clone(),
                    ui.client.clone(),
                ))
            });
            if let Some((bundle, resources, data, client)) = args {
                if let Err(e) = uploader_ui::show_integrated(bundle, resources, data, client) {
                    msg_warn(h, "无法打开上传工作台", &format!("{e:#}"));
                }
            }
        }
        Action::OnStart => {
            if let Some(Err(e)) = with_home(|ui| Some(ui.prefs.toggle(&ui.data))) {
                msg_warn(h, "未能保存设置", &format!("{e:#}"));
            }
        }
        Action::Refresh => with_home(|ui| {
            ui.list_page = 0;
            ui.reports.refresh();
        }),
        Action::Report(_) | Action::Lookup => {
            let input = match action {
                Action::Report(code) => code,
                _ => {
                    let Some(edit) = with_home(|ui| ui.layout.input.map(|_| ui.edit)) else {
                        return;
                    };
                    let mut buf = [0u16; 2049];
                    let n = unsafe { GetWindowTextW(edit, &mut buf) };
                    String::from_utf16_lossy(&buf[..n as usize])
                }
            };
            with_home(|ui| {
                ui.detail_page = 0;
                ui.reports.open(&input);
            });
        }
        Action::Cancel => with_home(|ui| ui.reports.cancel()),
        Action::Back => with_home(|ui| ui.reports.back()),
        Action::Library | Action::Website(_) => {
            // The shell only sees URLs constructed by UploadClient from the configured site.
            let link = with_home(|ui| {
                if action == Action::Library {
                    return Some(ui.client.library_url());
                }
                if ui.reports.sync_account() {
                    return None;
                }
                let detail = ui.reports.detail()?;
                if let Action::Website(Some(id)) = action {
                    if !detail.fights.iter().any(|f| f.id == id) {
                        return None;
                    }
                    Some(format!("{}?fight={id}&type=damage-done", detail.url))
                } else {
                    Some(detail.url.clone())
                }
            });
            if let Some(url) = link {
                shell_open_path_or_url(&url);
            }
        }
        other => collector_ui::home_action(h, other),
    }
    changed();
}

fn main_style() -> WINDOW_STYLE {
    WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN
}

fn position(hwnd: HWND, desired: f32, area: RECT, anchor: Option<(i32, i32)>) -> Result<f32> {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    let mut frame = RECT::default();
    unsafe {
        AdjustWindowRectExForDpi(
            &mut frame,
            main_style(),
            false,
            Default::default(),
            (desired * 96.).round() as u32,
        )?;
    }
    let (dx, dy) = (frame.right - frame.left, frame.bottom - frame.top);
    let scale = desired
        .min((aw - dx - 12) as f32 / WIDTH as f32)
        .min((ah - dy - 12) as f32 / HEIGHT as f32)
        .clamp(0.55, 3.);
    let (w, h) = (scale_px(WIDTH, scale) + dx, scale_px(HEIGHT, scale) + dy);
    let (x, y) = anchor.unwrap_or((area.left + (aw - w) / 2, area.top + (ah - h) / 2));
    let x = x.clamp(area.left, (area.right - w).max(area.left));
    let y = y.clamp(area.top, (area.bottom - h).max(area.top));
    unsafe {
        SetWindowPos(hwnd, HWND::default(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)?;
    }
    Ok(scale)
}

fn paint(dc: HDC) {
    with_home(|ui| {
        if let Some(HomeCanvas { frame: s, .. }) = &ui.surface {
            let _ = s.paint_cached(dc, 0, 0, s.width as i32, s.height as i32);
        } else {
            let mut r = RECT::default();
            unsafe {
                let _ = GetClientRect(ui.hwnd, &mut r);
                FillRect(dc, &r, ui.gdi.br_window);
            }
        }
    });
}

unsafe extern "system" fn home_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_REBUILD => {
            rebuild();
            return LRESULT(0);
        }
        WM_WORKBENCH => {
            perform(Action::Upload);
            return LRESULT(0);
        }
        WM_REVEAL => {
            reveal();
            return LRESULT(0);
        }
        WM_ACTIVATE if w.0 & 0xffff != 0 => {
            collector_ui::ensure_recent_history();
            changed();
        }
        WM_CLOSE => {
            with_home(|ui| {
                ui.reports.cancel();
                ui.surface = None;
            });
            let _ = ShowWindow(hwnd, SW_HIDE);
            return LRESULT(0);
        }
        WM_SIZE => {
            if w.0 == SIZE_MINIMIZED as usize {
                with_home(|ui| {
                    ui.surface = None;
                });
            } else {
                changed();
            }
        }
        WM_DPICHANGED if l.0 != 0 && target() == hwnd => {
            let rc = *(l.0 as *const RECT);
            let dpi = (w.0 & 0xffff) as f32 / 96.;
            let work = work_area_near((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2);
            if let Ok(scale) = position(hwnd, dpi, work, Some((rc.left, rc.top))) {
                // Change the edit font before releasing the previous GDI resources.
                let resources = DarkGdiResources::new(scale);
                if let Some(edit) = with_home(|ui| Some(ui.edit)) {
                    SendMessageW(
                        edit,
                        WM_SETFONT,
                        WPARAM(resources.font_body.0 as usize),
                        LPARAM(0),
                    );
                }
                with_home(|ui| {
                    ui.gdi = resources;
                    ui.scale = scale;
                    ui.surface = None;
                });
                changed();
            }
            return LRESULT(0);
        }
        WM_COMMAND if l.0 != 0 && w.0 >> 16 == BN_CLICKED as usize => {
            if let Some(i) = (w.0 & 0xffff).checked_sub(COMMAND_BASE) {
                let action = with_home(|ui| {
                    if ui.children.get(i)?.0 as isize != l.0 {
                        return None;
                    }
                    ui.layout.buttons.get(i).map(|b| b.action.clone())
                });
                if let Some(action) = action {
                    perform(action);
                }
            }
            return LRESULT(0);
        }
        WM_DRAWITEM if l.0 != 0 && (COMMAND_BASE..COMMAND_BASE + BUTTONS).contains(&w.0) => {
            let dis = &*(l.0 as *const DRAWITEMSTRUCT);
            with_home(|ui| {
                let i = w.0 - COMMAND_BASE;
                if ui.children.get(i) != Some(&dis.hwndItem) {
                    return;
                }
                if let (Some(HomeCanvas { frame, .. }), Some(b)) = (&ui.surface, ui.layout.buttons.get(i)) {
                    let r = pixel(b.area, ui.scale);
                    let _ =
                        frame.paint_cached(dis.hDC, r.left, r.top, r.right - r.left, r.bottom - r.top);
                    if dis.itemState.0 & ODS_SELECTED.0 != 0 {
                        FrameRect(dis.hDC, &dis.rcItem, ui.gdi.br_header);
                    }
                    if dis.itemState.0 & ODS_FOCUS.0 != 0 {
                        let mut f = dis.rcItem;
                        f.left += 3;
                        f.top += 3;
                        f.right -= 3;
                        f.bottom -= 3;
                        let _ = DrawFocusRect(dis.hDC, &f);
                    }
                }
            });
            return LRESULT(1);
        }
        WM_CTLCOLOREDIT => {
            let dc = HDC(w.0 as _);
            SetBkColor(dc, COL_BG_INPUT);
            SetTextColor(dc, COL_TEXT_PRIMARY);
            if let Some(brush) = with_home(|ui| Some(ui.gdi.br_input)) {
                return LRESULT(brush.0 as isize);
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PRINTCLIENT => {
            paint(HDC(w.0 as _));
            return LRESULT(0);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            paint(dc);
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, w, l)
}

pub fn open(bundle: Arc<AppConfigBundle>, resources: PathBuf, data: PathBuf) -> Result<()> {
    create(bundle, resources, data, false)
}

fn create(bundle: Arc<AppConfigBundle>, resources: PathBuf, data: PathBuf, preview: bool) -> Result<()> {
    if target() != HWND::default() {
        return Err(anyhow!("首页已开启"));
    }
    let prefs = Preferences::load(&data);
    let show = !preview && prefs.open_on_start;
    let client = uploader_ui::home_client(&bundle, &data)?;
    let d2d = D2dContext::new()?;
    let instance = unsafe { GetModuleHandleW(None)? };
    let hwnd = unsafe {
        let wc = WNDCLASSW {
            hIcon: LoadIconW(instance, PCWSTR(1 as _)).unwrap_or_default(),
            lpfnWndProc: Some(home_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            Default::default(),
            CLASS,
            w!("燕云 Logs"),
            main_style(),
            0,
            0,
            WIDTH,
            HEIGHT,
            None,
            None,
            instance,
            None,
        )?
    };
    let setup = (|| -> Result<Home> {
        let scale = position(hwnd, window_dpi_scale(hwnd), primary_work_area(), None)?;
        apply_dark_window_chrome(hwnd, rgb(0x14, 0x18, 0x1F));
        let mut children = Vec::with_capacity(BUTTONS);
        for i in 0..BUTTONS {
            let control = unsafe {
                CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    w!(""),
                    WS_CHILD | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                    0,
                    0,
                    1,
                    1,
                    hwnd,
                    HMENU((COMMAND_BASE + i) as _),
                    instance,
                    None,
                )?
            };
            children.push(control);
        }
        let edit = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                w!(""),
                WS_CHILD | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                0,
                0,
                1,
                1,
                hwnd,
                HMENU(INPUT_ID as _),
                instance,
                None,
            )?
        };
        unsafe {
            SendMessageW(edit, EM_SETLIMITTEXT, WPARAM(2048), LPARAM(0));
        }
        apply_dark_control_theme(edit, "DarkMode_Explorer");
        set_edit_placeholder(edit, "粘贴本站报告链接或编号");
        let raw = hwnd.0 as usize;
        let reports = Reports::new(client.clone(), move || unsafe {
            let _ = PostMessageW(HWND(raw as _), WM_REBUILD, WPARAM(0), LPARAM(0));
        });
        Ok(Home {
            hwnd,
            children,
            edit,
            scale,
            d2d,
            gdi: DarkGdiResources::new(scale),
            surface: None,
            layout: Layout::default(),
            panel: Panel::Overview,
            local_page: 0,
            list_page: 0,
            detail_page: 0,
            bundle,
            resources,
            data,
            prefs,
            client,
            reports,
            info: Info::default(),
            preview,
        })
    })();
    match setup {
        Ok(ui) => {
            HOME.with(|p| *p.borrow_mut() = Some(ui));
            WINDOW.with(|p| p.set(hwnd));
            PENDING.with(|p| p.set(false));
            if show {
                reveal();
            }
            Ok(())
        }
        Err(e) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            Err(e)
        }
    }
}

// Hidden win32 integration and rendered samples, with no capture, network, files from
// the user's account, or external applications. This is run by the Windows build.
pub fn render_previews(resources: &Path, out: &Path) -> Result<()> {
    use anyhow::ensure;
    use serde_json::json;
    let data = std::env::temp_dir().join(format!(
        "yylogs-home-check-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir(&data)?;
    let run = (|| -> Result<()> {
        let bundle = Arc::new(AppConfigBundle::load(resources)?);
        create(bundle, resources.to_owned(), data.clone(), true)?;
        let save = |name: &str, scale: f32, panel: Panel, input: bool, page: usize| -> Result<()> {
            let result = with_home(|ui| {
                Some((|| -> Result<()> {
                    ensure!(
                        ui.preview && ui.panel == panel && ui.page_index() == page,
                        "首页导航未切换 {name}"
                    );
                    ui.scale = scale;
                    ui.render()?;
                    let size = unsafe { ui.surface.as_ref().unwrap().logo.GetPixelSize() };
                    let side = scale_px(crate::site_logo::SIZE, scale) as u32;
                    ensure!(size.width == side && size.height == side, "网站图标缩放异常 {name}");
                    ensure!(ui.layout.input.is_some() == input, "报告输入框状态错误 {name}");
                    let mut rects = Vec::new();
                    for area in ui.layout.buttons.iter().map(|b| b.area).chain(ui.layout.input) {
                        let r = pixel(area, scale);
                        ensure!(
                            r.left >= 0
                                && r.top >= 0
                                && r.right <= scale_px(WIDTH, scale)
                                && r.bottom <= scale_px(HEIGHT, scale)
                                && r.right > r.left
                                && r.bottom > r.top,
                            "首页控件超出边界 {name}"
                        );
                        for q in &rects {
                            let q: &RECT = q;
                            ensure!(
                                r.left >= q.right
                                    || r.right <= q.left
                                    || r.top >= q.bottom
                                    || r.bottom <= q.top,
                                "首页控件重叠 {name} ({},{}) ({},{})",
                                r.left,
                                r.top,
                                q.left,
                                q.top
                            );
                        }
                        rects.push(r);
                    }
                    if !name.is_empty() {
                        ui.surface.as_ref().unwrap().frame.save_png(&out.join(name))?;
                    }
                    Ok(())
                })())
            });
            result.ok_or_else(|| anyhow!("未能访问首页窗口"))??;
            layout_controls();
            Ok(())
        };
        let click = |action: Action| -> Result<()> {
            let (index, handle) = with_home(|ui| {
                let i = ui.layout.buttons.iter().position(|b| b.action == action)?;
                Some((i, ui.children[i]))
            })
            .ok_or_else(|| anyhow!("未找到控件 {action:?}"))?;
            unsafe {
                SendMessageW(
                    target(),
                    WM_COMMAND,
                    WPARAM(COMMAND_BASE + index),
                    LPARAM(handle.0 as isize),
                );
            }
            Ok(())
        };
        let names = [
            "寄棺主",
            "陆铮",
            "青瓶居士",
            "迷踪守宫",
            "愁铃客",
            "南无",
            "容鸢",
            "叶万山",
        ];
        with_home(|ui| {
            ui.info = Info {
                message: "等待进入角色".into(),
                detail: "进入游戏后自动开始记录战斗".into(),
                visible: [true, true, false],
                locked: [true, false, false],
                folder: r"D:\燕云 Logs\战斗记录".into(),
                history: names
                    .iter()
                    .enumerate()
                    .map(|(i, name)| HistoryMenuItem {
                        label: format!("12-28  {:02}:{:02} · {name}", 22 - i, 53 - i * 3),
                        file: PathBuf::from(format!("fixture-{i}")),
                    })
                    .collect(),
                ..Info::default()
            };
        });
        save("home-overview.png", 1., Panel::Overview, false, 0)?;
        click(Action::Panel(Panel::History))?;
        save("home-history.png", 1., Panel::History, false, 0)?;
        click(Action::Next)?;
        save("", 0.75, Panel::History, false, 1)?;
        click(Action::Prev)?;
        save("", 1.25, Panel::History, false, 0)?;
        click(Action::Panel(Panel::Reports))?;
        save("home-login.png", 1., Panel::Reports, false, 0)?;
        let user: yysls_storage::UploadUser =
            serde_json::from_value(json!({"id":1,"role":"user","displayName":"浮云客"}))?;
        let list: yysls_storage::ReportLibrary = serde_json::from_value(
            json!({"reports":names.iter().enumerate().map(|(i,name)|
            json!({"code":format!("sample{i}"),"archived":i==3,"startTime":1798497840000i64 - i as i64*7531000,
                "encounters":if i==0{names[..4].to_vec()}else{vec![*name]},"players":10,"fightCount":if i==0{8}else{1}})
        ).collect::<Vec<_>>()}),
        )?;
        let detail: yysls_storage::ReportDetail = serde_json::from_value(
            json!({"code":"sample0","fights":names.iter().enumerate().map(|(i,name)|
            json!({"id":i+1,"name":name,"serverDurationSec":411.1-37.5*i as f64,"players":10,
                "outcome":{"result":if i==2{"wipe"}else{"kill"}}})).collect::<Vec<_>>()}),
        )?;
        with_home(|ui| ui.reports.load_preview(user.clone(), list.clone(), None));
        save("home-reports.png", 1., Panel::Reports, true, 0)?;
        click(Action::Next)?;
        save("", 1.5, Panel::Reports, true, 1)?;
        with_home(|ui| ui.reports.load_preview(user, list, Some(detail)));
        save("home-detail.png", 1., Panel::Reports, false, 0)?;
        click(Action::Next)?;
        save("", 1.25, Panel::Reports, false, 1)?;
        click(Action::Back)?;
        save("", 1., Panel::Reports, true, 1)?;
        click(Action::Panel(Panel::Settings))?;
        save("home-settings.png", 1., Panel::Settings, false, 0)?;
        let mut prefs = Preferences::default();
        prefs.toggle(&data)?;
        ensure!(!Preferences::load(&data).open_on_start, "首页启动偏好未保存");
        prefs.toggle(&data)?;
        ensure!(Preferences::load(&data).open_on_start, "首页启动偏好未恢复");
        unsafe {
            SendMessageW(target(), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        ensure!(
            with_home(|ui| ui.surface.is_none() && !ui.reports.busy()),
            "关闭首页未释放离屏画布"
        );
        ensure!(
            unsafe { IsWindow(target()).as_bool() && !IsWindowVisible(target()).as_bool() },
            "关闭首页误退出"
        );
        Ok(())
    })();
    shutdown();
    let _ = std::fs::remove_file(Preferences::path(&data));
    let _ = std::fs::remove_dir(data.join("uploader"));
    let _ = std::fs::remove_dir(data);
    run
}

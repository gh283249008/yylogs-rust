use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog, IShellItem,
    ShellExecuteW, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PICKFOLDERS,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, MessageBoxW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST,
    MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO, IDYES, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNORMAL, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn init_dpi_and_com() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

pub fn window_dpi_scale(hwnd: HWND) -> f32 {
    if hwnd.0.is_null() {
        return 1.0;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        (dpi as f32 / 96.0).clamp(0.75, 3.0)
    }
}

pub fn scale_px(px: i32, scale: f32) -> i32 {
    ((px as f32) * scale).round() as i32
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl WindowBounds {
    pub fn load(path: &Path, default: Self) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .filter(|b| b.width > 40 && b.height > 20)
            .unwrap_or(default)
    }

    pub fn save(&self, path: &Path) {
        let _ = yysls_storage::atomic_write_json(path, self, false);
    }
}

pub fn primary_work_area() -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        }
    }
}

pub fn primary_monitor_bounds() -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            info.rcMonitor
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        }
    }
}

pub fn work_area_near(x: i32, y: i32) -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            info.rcWork
        } else {
            primary_work_area()
        }
    }
}

pub fn monitor_bounds_matching(rect: RECT) -> RECT {
    unsafe {
        let hmon = MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            info.rcMonitor
        } else {
            primary_monitor_bounds()
        }
    }
}

pub fn overlay_ex_style(locked: bool, skip_taskbar: bool) -> u32 {
    let mut style = WS_EX_LAYERED.0 | WS_EX_TOPMOST.0 | WS_EX_NOACTIVATE.0;
    if skip_taskbar {
        style |= WS_EX_TOOLWINDOW.0;
    }
    if locked {
        style |= WS_EX_TRANSPARENT.0;
    }
    style
}

pub fn set_click_through(hwnd: HWND, locked: bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let next = if locked {
            ex | WS_EX_TRANSPARENT.0
        } else {
            ex & !WS_EX_TRANSPARENT.0
        };
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next as isize);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOZORDER,
        );
    }
}

pub fn msg_info(owner: HWND, title: &str, text: &str) {
    let t = to_wide(title);
    let b = to_wide(text);
    unsafe {
        MessageBoxW(owner, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), MB_OK | MB_ICONINFORMATION);
    }
}

pub fn msg_warn(owner: HWND, title: &str, text: &str) {
    let t = to_wide(title);
    let b = to_wide(text);
    unsafe {
        MessageBoxW(owner, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), MB_OK | MB_ICONWARNING);
    }
}

pub fn msg_error(owner: HWND, title: &str, text: &str) {
    let t = to_wide(title);
    let b = to_wide(text);
    unsafe {
        MessageBoxW(owner, PCWSTR(b.as_ptr()), PCWSTR(t.as_ptr()), MB_OK | MB_ICONERROR);
    }
}

pub fn msg_confirm(owner: HWND, title: &str, text: &str) -> bool {
    let t = to_wide(title);
    let b = to_wide(text);
    unsafe {
        MessageBoxW(
            owner,
            PCWSTR(b.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_YESNO | MB_ICONINFORMATION,
        ) == IDYES
    }
}

pub fn shell_open_path_or_url(target: &str) {
    let op = to_wide("open");
    let f = to_wide(target);
    unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(op.as_ptr()),
            PCWSTR(f.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

pub fn shell_restart_elevated(exe: &Path, args: &str) -> bool {
    let op = to_wide("runas");
    let f = to_wide(&exe.to_string_lossy());
    let p = to_wide(args);
    unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(op.as_ptr()),
            PCWSTR(f.as_ptr()),
            if args.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(p.as_ptr())
            },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        ).0 as isize > 32
    }
}

fn shell_item_path(item: &IShellItem) -> Result<PathBuf> {
    unsafe {
        let pwstr: PWSTR = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let s = pwstr.to_string().map_err(|_| anyhow!("invalid utf16 path"))?;
        CoTaskMemFree(Some(pwstr.0 as *const _));
        Ok(PathBuf::from(s))
    }
}

pub fn pick_folder(owner: HWND, title: &str) -> Option<PathBuf> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let base: IFileDialog = dialog.clone().into();
        let opts = base.GetOptions().ok()?;
        base.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        let t = to_wide(title);
        let _ = base.SetTitle(PCWSTR(t.as_ptr()));
        if base.Show(owner).is_err() {
            return None;
        }
        let item = base.GetResult().ok()?;
        shell_item_path(&item).ok()
    }
}

pub fn pick_yylogs_files(owner: HWND, title: &str) -> Vec<PathBuf> {
    unsafe {
        let Ok(dialog): Result<IFileOpenDialog, _> =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
        else {
            return Vec::new();
        };
        let base: IFileDialog = dialog.clone().into();
        let Ok(opts) = base.GetOptions() else {
            return Vec::new();
        };
        use windows::Win32::UI::Shell::FOS_ALLOWMULTISELECT;
        let _ = base.SetOptions(opts | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_ALLOWMULTISELECT);
        let t = to_wide(title);
        let _ = base.SetTitle(PCWSTR(t.as_ptr()));
        let name = to_wide("燕云上传包 (*.yylogs)");
        let spec = to_wide("*.yylogs");
        let filters = [COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(spec.as_ptr()),
        }];
        let _ = base.SetFileTypes(&filters);
        if base.Show(owner).is_err() {
            return Vec::new();
        }
        let Ok(arr) = dialog.GetResults() else {
            return Vec::new();
        };
        let count = arr.GetCount().unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..count {
            if let Ok(item) = arr.GetItemAt(i) {
                if let Ok(p) = shell_item_path(&item) {
                    out.push(p);
                }
            }
        }
        out
    }
}

pub fn pick_save_yylogs(owner: HWND, title: &str, default_name: &str) -> Option<PathBuf> {
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let base: IFileDialog = dialog.clone().into();
        let opts = base.GetOptions().ok()?;
        base.SetOptions(opts | FOS_FORCEFILESYSTEM | FOS_OVERWRITEPROMPT).ok()?;
        let t = to_wide(title);
        let _ = base.SetTitle(PCWSTR(t.as_ptr()));
        let dn = to_wide(default_name);
        let _ = base.SetFileName(PCWSTR(dn.as_ptr()));
        let name = to_wide("燕云上传包 (*.yylogs)");
        let spec = to_wide("*.yylogs");
        let filters = [COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(spec.as_ptr()),
        }];
        let _ = base.SetFileTypes(&filters);
        let ext = to_wide("yylogs");
        let _ = base.SetDefaultExtension(PCWSTR(ext.as_ptr()));
        if base.Show(owner).is_err() {
            return None;
        }
        let item = base.GetResult().ok()?;
        shell_item_path(&item).ok()
    }
}

pub fn lparam_point(lp: LPARAM) -> (i32, i32) {
    let x = (lp.0 & 0xffff) as i16 as i32;
    let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
    (x, y)
}

use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_CONTROL, MOD_SHIFT,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, LoadImageW, SetForegroundWindow,
    TrackPopupMenu, HICON, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, MF_CHECKED, MF_GRAYED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, WM_APP,
};

use crate::window_util::to_wide;

pub const WM_TRAY_ICON: u32 = WM_APP + 100;
pub const HOTKEY_TOGGLE_LOCK: i32 = 1; // Ctrl+Shift+F8
pub const HOTKEY_TOGGLE_SHOW: i32 = 2; // Ctrl+Shift+F9
pub const HOTKEY_QUIT: i32 = 3; // Ctrl+Shift+F10

const VK_F8: u32 = 0x77;
const VK_F9: u32 = 0x78;
const VK_F10: u32 = 0x79;

#[derive(Debug, Clone)]
pub struct HistoryMenuItem {
    pub label: String,
    pub file: PathBuf,
}

#[derive(Debug, Clone)]
pub struct TrayMenuState {
    pub update_ready_version: Option<String>,
    pub update_downloading_version: Option<String>,
    pub buff_visible: bool,
    pub buff_locked: bool,
    pub boss_hp_visible: bool,
    pub boss_hp_locked: bool,
    pub history: Vec<HistoryMenuItem>,
}

#[derive(Debug, Clone)]
pub enum TrayAction {
    ApplyUpdate,
    ShowMain,
    ToggleMainLock,
    ToggleBuffWindow,
    ToggleBuffLock,
    ToggleBossHpWindow,
    ToggleBossHpLock,
    LiveCapture,
    SelectHistory(PathBuf),
    OpenFolder,
    StatusAndVersion,
    CheckUpdate,
    CheckRuntime,
    RestartElevated,
    Quit,
}

pub struct TrayHost {
    hwnd: HWND,
    icon: HICON,
    added: bool,
}

impl TrayHost {
    pub fn new(hwnd: HWND, icon_path: Option<&Path>, tooltip: &str) -> Self {
        let icon = icon_path
            .and_then(|p| {
                if !p.is_file() {
                    return None;
                }
                let w = to_wide(&p.to_string_lossy());
                unsafe {
                    LoadImageW(
                        None,
                        PCWSTR(w.as_ptr()),
                        IMAGE_ICON,
                        32,
                        32,
                        LR_LOADFROMFILE | LR_DEFAULTSIZE,
                    )
                    .ok()
                    .map(|h| HICON(h.0))
                }
            })
            .unwrap_or_default();

        let mut host = Self {
            hwnd,
            icon,
            added: false,
        };
        host.add(tooltip);
        host
    }

    fn make_nid(&self, tooltip: &str) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_TIP | if !self.icon.is_invalid() { NIF_ICON } else { Default::default() },
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: self.icon,
            ..Default::default()
        };
        let wide: Vec<u16> = tooltip.encode_utf16().take(127).collect();
        nid.szTip[..wide.len()].copy_from_slice(&wide);
        nid
    }

    fn add(&mut self, tooltip: &str) {
        let nid = self.make_nid(tooltip);
        unsafe {
            self.added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
        }
    }

    pub fn set_tooltip(&self, tooltip: &str) {
        if !self.added {
            return;
        }
        let nid = self.make_nid(tooltip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn popup_menu(&self, state: &TrayMenuState) -> Option<TrayAction> {
        const CMD_APPLY_UPDATE: usize = 100;
        const CMD_SHOW_MAIN: usize = 101;
        const CMD_LOCK_MAIN: usize = 102;
        const CMD_TOGGLE_BUFF: usize = 103;
        const CMD_LOCK_BUFF: usize = 104;
        const CMD_TOGGLE_BOSS: usize = 105;
        const CMD_LOCK_BOSS: usize = 106;
        const CMD_LIVE: usize = 107;
        const CMD_OPEN_FOLDER: usize = 108;
        const CMD_STATUS: usize = 109;
        const CMD_CHECK_UPDATE: usize = 110;
        const CMD_CHECK_RUNTIME: usize = 111;
        const CMD_ELEVATED: usize = 112;
        const CMD_QUIT: usize = 113;
        const CMD_HIST_BASE: usize = 500;

        unsafe {
            let menu = CreatePopupMenu().ok()?;
            if let Some(ref ver) = state.update_ready_version {
                let lbl = to_wide(&format!("★ 新版本 v{ver} 已就绪（点击重启更新）"));
                let _ = AppendMenuW(menu, MF_STRING, CMD_APPLY_UPDATE, PCWSTR(lbl.as_ptr()));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }

            let add_item = |id: usize, text: &str, flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS| {
                let w = to_wide(text);
                let _ = AppendMenuW(menu, MF_STRING | flags, id, PCWSTR(w.as_ptr()));
            };

            add_item(CMD_SHOW_MAIN, "显示悬浮窗", Default::default());
            add_item(CMD_LOCK_MAIN, "锁定 / 鼠标穿透 (Ctrl+Shift+F8)", Default::default());
            add_item(
                CMD_TOGGLE_BUFF,
                if state.buff_visible {
                    "隐藏 Buff 提示窗"
                } else {
                    "显示 Buff 提示窗"
                },
                Default::default(),
            );
            add_item(
                CMD_LOCK_BUFF,
                "锁定 Buff 提示窗 / 鼠标穿透",
                if state.buff_locked { MF_CHECKED } else { Default::default() },
            );
            add_item(
                CMD_TOGGLE_BOSS,
                if state.boss_hp_visible {
                    "隐藏 Boss 血条悬浮窗"
                } else {
                    "显示 Boss 血条悬浮窗"
                },
                Default::default(),
            );
            add_item(
                CMD_LOCK_BOSS,
                "锁定 Boss 血条 / 鼠标穿透",
                if state.boss_hp_locked { MF_CHECKED } else { Default::default() },
            );
            add_item(CMD_LIVE, "实时采集", Default::default());

            // History submenu
            let sub = CreatePopupMenu().ok()?;
            if state.history.is_empty() {
                let empty = to_wide("暂无已保存战斗");
                let _ = AppendMenuW(sub, MF_STRING | MF_GRAYED, 0, PCWSTR(empty.as_ptr()));
            } else {
                for (i, item) in state.history.iter().take(25).enumerate() {
                    let w = to_wide(&item.label);
                    let _ = AppendMenuW(sub, MF_STRING, CMD_HIST_BASE + i, PCWSTR(w.as_ptr()));
                }
            }
            let hlbl = to_wide("本地战斗记录");
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(hlbl.as_ptr()));

            add_item(CMD_OPEN_FOLDER, "打开记录文件夹", Default::default());
            add_item(CMD_STATUS, "首页 · 状态与版本", Default::default());
            if let Some(ref dv) = state.update_downloading_version {
                add_item(
                    CMD_CHECK_UPDATE,
                    &format!("正在后台下载更新 v{dv}…"),
                    MF_GRAYED,
                );
            } else {
                add_item(CMD_CHECK_UPDATE, "检查软件更新", Default::default());
            }
            add_item(CMD_CHECK_RUNTIME, "检查采集环境 / 安装驱动", Default::default());
            add_item(CMD_ELEVATED, "以管理员权限重新启动", Default::default());
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            add_item(CMD_QUIT, "退出", Default::default());

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                pt.x,
                pt.y,
                0,
                self.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);

            match cmd.0 as usize {
                CMD_APPLY_UPDATE => Some(TrayAction::ApplyUpdate),
                CMD_SHOW_MAIN => Some(TrayAction::ShowMain),
                CMD_LOCK_MAIN => Some(TrayAction::ToggleMainLock),
                CMD_TOGGLE_BUFF => Some(TrayAction::ToggleBuffWindow),
                CMD_LOCK_BUFF => Some(TrayAction::ToggleBuffLock),
                CMD_TOGGLE_BOSS => Some(TrayAction::ToggleBossHpWindow),
                CMD_LOCK_BOSS => Some(TrayAction::ToggleBossHpLock),
                CMD_LIVE => Some(TrayAction::LiveCapture),
                CMD_OPEN_FOLDER => Some(TrayAction::OpenFolder),
                CMD_STATUS => Some(TrayAction::StatusAndVersion),
                CMD_CHECK_UPDATE => Some(TrayAction::CheckUpdate),
                CMD_CHECK_RUNTIME => Some(TrayAction::CheckRuntime),
                CMD_ELEVATED => Some(TrayAction::RestartElevated),
                CMD_QUIT => Some(TrayAction::Quit),
                x if x >= CMD_HIST_BASE && x < CMD_HIST_BASE + state.history.len() => {
                    Some(TrayAction::SelectHistory(state.history[x - CMD_HIST_BASE].file.clone()))
                }
                _ => None,
            }
        }
    }
}

impl Drop for TrayHost {
    fn drop(&mut self) {
        if self.added {
            let nid = self.make_nid("");
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
    }
}

pub fn register_global_hotkeys(hwnd: HWND) -> [bool; 3] {
    unsafe {
        let r1 = RegisterHotKey(hwnd, HOTKEY_TOGGLE_LOCK, MOD_CONTROL | MOD_SHIFT, VK_F8).is_ok();
        let r2 = RegisterHotKey(hwnd, HOTKEY_TOGGLE_SHOW, MOD_CONTROL | MOD_SHIFT, VK_F9).is_ok();
        let r3 = RegisterHotKey(hwnd, HOTKEY_QUIT, MOD_CONTROL | MOD_SHIFT, VK_F10).is_ok();
        [r1, r2, r3]
    }
}

pub fn unregister_global_hotkeys(hwnd: HWND) {
    unsafe {
        let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_LOCK);
        let _ = UnregisterHotKey(hwnd, HOTKEY_TOGGLE_SHOW);
        let _ = UnregisterHotKey(hwnd, HOTKEY_QUIT);
    }
}

//! Explicit tray actions only. The UI calls install_and_check on its worker
//! after confirmation. No polling, service changes or unattended installation.

use crate::collector_engine::{check_capture_environment, download_and_verify_npcap_installer};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use yysls_capture::npcap::NPCAP_OFFICIAL_PAGE;

pub(crate) struct DriverSetupReport {
    pub(crate) ready: bool,
    pub(crate) detail: String,
}

const NO_DRIVER_SELECTED: u32 = 0x800f0203;
const DRIVER_GUIDANCE: &str = "0x800f0203 表示 Windows 未选中驱动程序。请确认使用 Npcap 1.90 或更新的正式版。若仍失败，请对照安装时间查看 NPFInstall.log 和 %SystemRoot%\\INF\\setupapi.dev.log 中的 Npcap 条目。";

fn log_paths() -> [PathBuf; 2] {
    let dir = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("Npcap");
    [dir.join("install.log"), dir.join("NPFInstall.log")]
}

struct LogTail {
    length: u64,
    modified: SystemTime,
    bytes: Vec<u8>,
}

impl LogTail {
    // Never hold a log open while the wizard is running.
    fn read(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let length = meta.len();
        let count = length.min(128 * 1024);
        let mut bytes = vec![0; count as usize];
        file.seek(SeekFrom::Start(length - count))?;
        file.read_exact(&mut bytes)?;
        Ok(Self { length, modified: meta.modified()?, bytes })
    }

    fn new_error(&self, previous: &io::Result<Self>) -> bool {
        let before = match previous {
            Ok(old) => old,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return has_error(&self.bytes),
            Err(_) => return false,
        };
        // An append may move the beginning of the bounded tail. Compare only
        // the overlapping bytes, then search beyond the previous end of file.
        let start = self.length - self.bytes.len() as u64;
        if (start..=self.length).contains(&before.length) {
            let split = (before.length - start) as usize;
            if before.bytes.ends_with(&self.bytes[..split]) {
                return has_error(&self.bytes[split..]);
            }
        }
        // On truncation or replacement, do not attribute a pre-existing code
        // to this run when the old and new lines cannot be distinguished.
        self.modified > before.modified && !has_error(&before.bytes) && has_error(&self.bytes)
    }
}

fn has_error(bytes: &[u8]) -> bool {
    // Match the ASCII token in both single-byte and UTF-16 installer logs.
    const CODE: &[u8] = b"0x800f0203";
    let text: Vec<_> = bytes.iter().copied().filter(|b| *b != 0).collect();
    text.windows(CODE.len()).enumerate().any(|(i, w)| {
        w.eq_ignore_ascii_case(CODE)
            && (i == 0 || !text[i - 1].is_ascii_hexdigit())
            && !text.get(i + CODE.len()).is_some_and(u8::is_ascii_hexdigit)
    })
}

/// Only for a separate, user-requested diagnosis. Do not quote log lines.
pub(crate) fn diagnose_recent_install() -> String {
    let mut detail = String::from("以下为本地安装日志的修改时间和末尾检查结果，可能来自上一次安装。");
    let mut found = false;
    for path in log_paths() {
        let result = match LogTail::read(&path) {
            Ok(log) => {
                let at = DateTime::<Utc>::from(log.modified);
                let time = yysls_storage::session_scan::local_fight_time(&at.to_rfc3339())
                    .unwrap_or_else(|| at.to_rfc3339());
                let status = if has_error(&log.bytes) {
                    found = true;
                    "发现 0x800f0203"
                } else {
                    "未发现 0x800f0203"
                };
                format!("{time}，{status}")
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => "未找到日志".into(),
            Err(_) => "无法读取日志".into(),
        };
        detail.push_str(&format!("\n\n{}\n{result}", path.display()));
    }
    if found {
        detail.push_str(&format!("\n\n{DRIVER_GUIDANCE}"));
    }
    detail.push_str(&format!("\n\n官方安装页 {NPCAP_OFFICIAL_PAGE}"));
    detail
}

fn run_installer(path: &Path) -> Result<u32> {
    let file: Vec<u16> = std::path::absolute(path)?.as_os_str().encode_wide().chain([0]).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // The "open" verb lets Windows display the signed wizard and its normal
    // consent prompt. The executable is a path, never a command line.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let launched = unsafe { ShellExecuteExW(&mut info) };
    unsafe { CoUninitialize() };
    if let Err(e) = launched {
        if e.code().0 as u32 == 0x800704c7 {
            bail!("已取消对安装向导的授权。");
        }
        return Err(e).context("未能启动 Npcap 官方安装向导");
    }
    let process = info.hProcess;
    if process.is_invalid() {
        bail!("无法取得安装进程，请在向导结束后手动检查采集环境。");
    }
    let mut code = 0;
    let result = if unsafe { WaitForSingleObject(process, INFINITE) } == WAIT_OBJECT_0 {
        unsafe { GetExitCodeProcess(process, &mut code) }
    } else {
        Err(windows::core::Error::from_win32())
    };
    unsafe { let _ = CloseHandle(process); }
    result.context("无法确认安装结果，请在向导结束后手动检查采集环境")?;
    Ok(code)
}

fn report(code: u32, available: bool, new_error_log: Option<&Path>) -> DriverSetupReport {
    let ready = code == 0 && available;
    let message = match code {
        0 if available => "Npcap 安装完成，已检测到可用网卡。",
        0 => "安装向导已完成，但复查仍未发现可用网卡。请检查安装日志，若向导提示重启，请手动重启后复查。",
        1 => "已取消安装。需要时可重新打开安装向导。",
        2 => "安装脚本已中止。请结合本次安装日志确认原因。",
        350 => "安装未完成。请在方便时手动重启 Windows，再运行安装向导。",
        1618 => "另一个安装程序正在运行。请等它结束后再试。",
        1633 => "安装程序不支持当前平台。请到官网核对 Windows 版本和系统架构。",
        3010 => "Npcap 已安装，需要重启 Windows 才能生效。请在方便时手动重启后复查。",
        NO_DRIVER_SELECTED => "Windows 未选中 Npcap 驱动。",
        _ => "安装向导返回异常，请核对本次安装日志。",
    };
    let mut detail = format!("{message}（退出码 {code}）");
    if code != 0 && available {
        detail.push_str("\n复查发现系统已有可用驱动。");
    } else if code == 2 {
        detail.push_str("\n复查仍未发现可用网卡。");
    }
    if let Some(path) = new_error_log {
        detail.push_str(&format!("\n本次安装期间出现 0x800f0203，见 {}", path.display()));
    }
    if code == NO_DRIVER_SELECTED || (new_error_log.is_some() && !ready) {
        detail.push_str(&format!("\n{DRIVER_GUIDANCE}"));
    }
    if !ready && !matches!(code, 1 | 1618 | 3010) {
        let [install, npf] = log_paths();
        detail.push_str(&format!("\n\n安装日志\n{}\n{}\n官方安装页 {NPCAP_OFFICIAL_PAGE}",
            install.display(), npf.display()));
    }
    DriverSetupReport { ready, detail }
}

/// Run once on the UI's worker after the user approves the official setup.
pub(crate) fn install_and_check(
    data_root: &Path,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> DriverSetupReport {
    let failure = |e: anyhow::Error| DriverSetupReport {
        ready: false,
        detail: format!("{e:#}\n\n官方安装页 {NPCAP_OFFICIAL_PAGE}"),
    };
    if check_capture_environment().ready() {
        return DriverSetupReport { ready: true, detail: "复查时已发现可用驱动，无需继续安装。".into() };
    }
    let installer = match download_and_verify_npcap_installer(data_root, stop) {
        Ok(path) => path,
        Err(e) => return failure(e),
    };
    if stop.load(std::sync::atomic::Ordering::Acquire) {
        return failure(anyhow::anyhow!("程序正在退出，已取消启动安装向导。"));
    }
    let paths = log_paths();
    let before = paths.each_ref().map(|path| LogTail::read(path));
    let code = match run_installer(&installer) {
        Ok(code) => code,
        Err(e) => return failure(e),
    };
    let new_error = paths.iter().zip(&before).find_map(|(path, previous)| {
        LogTail::read(path).ok()?.new_error(previous).then_some(path.as_path())
    });
    let env = check_capture_environment();
    let mut result = report(code, env.ready(), new_error);
    if !env.ready() && !matches!(code, 1 | 3010 | 350 | 1618 | 1633) {
        result.detail.push_str(&format!("\n\n采集环境复查\n{}", env.detail));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn tail(prefix: u64, text: &str, second: u64) -> LogTail {
        LogTail {
            length: prefix + text.len() as u64,
            modified: UNIX_EPOCH + Duration::from_secs(second),
            bytes: text.as_bytes().to_vec(),
        }
    }

    #[test]
    fn ignore_prior_failures_but_detect_repeated_error_in_appended_lines() {
        let old = Ok(tail(0, "old 0x800F0203\n", 1));
        assert!(!tail(0, "old 0x800F0203\n", 1).new_error(&old));
        assert!(!tail(0, "old 0x800F0203\nsuccess\n", 2).new_error(&old));
        assert!(!tail(4, "0x800F0203\nnew\n", 2).new_error(&old));
        assert!(tail(4, "0x800F0203\n0x800f0203\n", 2).new_error(&old));
        assert!(!tail(0, "0x800f0203\n", 2).new_error(&old));
        assert!(tail(0, "0x800f0203\n", 2).new_error(&Ok(tail(0, "previously ok", 1))));
        let missing = Err(io::ErrorKind::NotFound.into());
        let denied = Err(io::ErrorKind::PermissionDenied.into());
        assert!(tail(0, "0x800f0203\n", 2).new_error(&missing));
        assert!(!tail(0, "0x800f0203\n", 2).new_error(&denied));
    }

    #[test]
    fn recognize_the_exact_token_in_utf16_and_single_byte_text() {
        let wide: Vec<_> = "错误 0X800F0203\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(has_error(&wide));
        assert!(has_error(b"result=0x800f0203."));
        assert!(!has_error(b"result=0x800f02030"));
        assert!(!has_error(b"result=a0x800f0203"));
        assert!(!has_error(b"result=0x800f0204"));
    }

    #[test]
    fn distinguish_wizard_exit_code_from_runtime_readiness() {
        assert!(report(0, true, None).ready);
        assert!(!report(0, false, None).ready);
        for (code, expected) in [
            (1, "取消"), (2, "中止"), (350, "安装未完成"), (1618, "另一个安装程序"),
            (1633, "不支持"), (3010, "已安装"), (NO_DRIVER_SELECTED, "0x800f0203"),
        ] {
            let result = report(code, true, None);
            assert!(!result.ready);
            assert!(result.detail.contains(expected));
            assert!(result.detail.contains(&code.to_string()));
        }
        assert!(!report(2, false, None).detail.contains("0x800f0203"));
        let current = report(2, false, Some(Path::new("install.log")));
        assert!(current.detail.contains("0x800f0203"));
        assert!(current.detail.contains("1.90"));
        assert!(current.detail.contains("install.log"));
    }
}

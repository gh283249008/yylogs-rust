#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod driver_setup;
mod collector_engine;
mod collector_ui;
mod home;
mod home_reports;
mod site_logo;
mod uploader_ui;
mod package_jobs;
mod replay;
mod verify;

use anyhow::Result;

fn main() {
    yysls_overlay::init_dpi_and_com();
    if let Err(err) = dispatch() {
        let args: Vec<String> = std::env::args().collect();
        let is_cli = args.iter().any(|a| a.starts_with("--verify-") || a == "--render-preview");
        if is_cli {
            eprintln!("ERROR: {err:#}");
            std::process::exit(1);
        } else {
            yysls_overlay::msg_error(
                windows::Win32::Foundation::HWND::default(),
                "燕云 Logs 启动错误",
                &format!("{err:#}"),
            );
            std::process::exit(1);
        }
    }
}

/// Called only on the UI thread after an explicitly requested update.
/// If the sibling is open the startup guard would skip the swap, so keep both
/// processes alive and leave the staged version for the next normal launch.
fn relaunch_for_update(
    hwnd: windows::Win32::Foundation::HWND,
    ctx: &yysls_storage::InstallContext,
    uploader: bool,
    detail: &str,
) -> bool {
    let can_restart = || {
        if !uploader && !collector_ui::can_exit(hwnd) { return false; }
        if yysls_storage::updater::has_active_sibling_or_capture(ctx, std::process::id()).0 {
            yysls_overlay::msg_info(hwnd, "更新已就绪",
                "采集器或上传器仍在运行。请先完成当前操作，两个程序都退出后，下次启动时会应用更新。");
            return false;
        }
        true
    };
    if !can_restart() || !yysls_overlay::msg_confirm(hwnd, "重启完成更新", detail) || !can_restart() {
        return false;
    }
    let result = std::env::current_exe().and_then(|exe| {
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--wait-pid").arg(std::process::id().to_string());
        if uploader { cmd.arg("--generate-yylogs"); }
        cmd.spawn()
    });
    if let Err(e) = result {
        yysls_overlay::msg_warn(hwnd, "重启失败", &e.to_string());
        return false;
    }
    true
}

fn wait_for_parent_exit(args: &[String]) {
    if let Some(pos) = args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid_str) = args.get(pos + 1) {
            if let Ok(pid) = pid_str.parse::<u32>() {
                if pid != 0 && pid != std::process::id() {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    while std::time::Instant::now() < deadline && yysls_storage::is_pid_alive(pid) {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }
    }
}

fn strip_wait_pid_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 1usize;
    while i < args.len() {
        if args[i] == "--wait-pid" {
            i += 2;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn dispatch() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--verify-ui") {
        let out_dir = verify::resolve_arg_path(&args, "--out")
            .unwrap_or_else(|| std::env::temp_dir().join("yysls-verify-ui"));
        return verify::run_verify_ui(&out_dir);
    }

    if args.get(1).is_some_and(|arg| arg == "--verify-overlay-load") && args.len() == 2 {
        return collector_engine::verify_overlay_load();
    }

    if args.iter().any(|a| a == "--verify-configs") {
        return verify::run_verify_configs();
    }

    if let Some(oracle_file) = verify::resolve_arg_path(&args, "--verify-oracle") {
        return verify::run_verify_statistics_oracle(&oracle_file);
    }

    if let Some(cap_dir) = verify::resolve_arg_path(&args, "--verify-capture") {
        let out_dir = verify::resolve_arg_path(&args, "--out")
            .unwrap_or_else(|| std::env::temp_dir().join("yysls-verify-capture"));
        let preview = args.iter().any(|arg| arg == "--render-preview");
        let retry = args.iter().any(|arg| arg == "--verify-retry");
        return verify::run_verify_saved_capture(&cap_dir, &out_dir, preview, retry);
    }

    if args.get(1).is_some_and(|a| a == "--verify-kcp-rows") && args.len() == 2 {
        let check = yysls_capture::kcp_stream::verify_saved_kcp(std::io::stdin().lock())?;
        println!("{check}");
        return Ok(());
    }
    if let Some(source) = verify::resolve_arg_path(&args, "--verify-preparse") {
        let output = verify::resolve_arg_path(&args, "--out")
            .ok_or_else(|| anyhow::anyhow!("--verify-preparse requires --out"))?;
        let retry = args.iter().any(|arg| arg == "--verify-retry");
        return verify::run_verify_preparse(&source, &output, retry);
    }
    if let Some(source) = verify::resolve_arg_path(&args, "--verify-selection") {
        let selected: Vec<_> = args.windows(2).filter(|args| args[0] == "--battle")
            .map(|args| args[1].to_owned()).collect();
        let output = verify::resolve_arg_path(&args, "--out")
            .ok_or_else(|| anyhow::anyhow!("--verify-selection requires --out"))?;
        return verify::run_verify_selection(&source, &selected, &output);
    }
    if args.iter().any(|a| a.starts_with("--verify-") || a == "--render-preview") {
        anyhow::bail!("unknown or incomplete verification arguments");
    }

    // If respawned by an updating prior instance, wait for it to exit cleanly before applying update & taking mutex
    wait_for_parent_exit(&args);

    // Boot-time Rust-dedicated staged update application (pure native, safe live-EXE rename-and-swap)
    let resources_root = collector_engine::resolve_resources_root();
    let data_root = collector_engine::default_data_root();
    let product_dir = resources_root
        .parent()
        .unwrap_or(&resources_root)
        .to_path_buf();
    let _ = yysls_storage::cleanup_stale_old_binaries(&product_dir);

    if std::env::var("YYSLS_BOOT_UPDATED").as_deref() != Ok("1") {
        if let Ok(channel) = yysls_config::UpdateChannelConfig::load_native(&resources_root) {
            let ctx = yysls_storage::InstallContext::resolve(product_dir, data_root.clone());
            let (sibling_alive, _) =
                yysls_storage::updater::has_active_sibling_or_capture(&ctx, std::process::id());
            if !sibling_alive {
                if let Ok(Some(applied)) = yysls_storage::apply_verified_stage(
                    &ctx,
                    yysls_config::APP_VERSION,
                    &channel.public_key,
                ) {
                    if applied.binaries_updated {
                        if let Ok(exe) = std::env::current_exe() {
                            let fwd_args = strip_wait_pid_args(&args);
                            if std::process::Command::new(exe)
                                .args(fwd_args)
                                .env("YYSLS_BOOT_UPDATED", "1")
                                .spawn()
                                .is_ok()
                            {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
    }

    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .unwrap_or_default();

    let is_uploader = args
        .iter()
        .any(|a| a == "--generate-yylogs" || a == "--uploader")
        || exe_name.contains("上传器")
        || exe_name.contains("uploader");

    if is_uploader {
        if home::request_workbench() { return Ok(()); }
        uploader_ui::run_uploader_app(resources_root, data_root)
    } else {
        collector_ui::run_collector_app(resources_root, data_root)
    }
}

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod collector_engine;
mod collector_ui;
mod uploader_ui;
mod verify;

use anyhow::Result;

fn main() {
    yysls_overlay::init_dpi_and_com();
    if let Err(err) = dispatch() {
        let args: Vec<String> = std::env::args().collect();
        let is_cli = args.iter().any(|a| a.starts_with("--verify-"));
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

fn dispatch() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--verify-ui") {
        let out_dir = verify::resolve_arg_path(&args, "--out")
            .unwrap_or_else(|| std::env::temp_dir().join("yysls-verify-ui"));
        return verify::run_verify_ui(&out_dir);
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
        return verify::run_verify_saved_capture(&cap_dir, &out_dir);
    }

    // Boot-time staged update application (zero PowerShell, pure native)
    let resources_root = collector_engine::resolve_resources_root();
    let data_root = collector_engine::default_data_root();
    if std::env::var("YYSLS_BOOT_UPDATED").as_deref() != Ok("1") {
        if let Ok(bundle) = yysls_config::AppConfigBundle::load(&resources_root) {
            let product_dir = resources_root
                .parent()
                .unwrap_or(&resources_root)
                .to_path_buf();
            let ctx = yysls_storage::InstallContext::resolve(product_dir, data_root.clone());
            let (sibling_alive, _) =
                yysls_storage::updater::has_active_sibling_or_capture(&ctx, std::process::id());
            if !sibling_alive {
                let _ = yysls_storage::apply_verified_stage(
                    &ctx,
                    yysls_config::APP_VERSION,
                    &bundle.update_channel.public_key,
                );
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
        uploader_ui::run_uploader_app(resources_root, data_root)
    } else {
        collector_ui::run_collector_app(resources_root, data_root)
    }
}

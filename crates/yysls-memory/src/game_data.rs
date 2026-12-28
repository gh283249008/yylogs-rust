use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use yysls_config::crypto::sha256_hex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameDataProfile {
    pub manifest_sha256: Option<String>,
}

/// Resolve `LocalData/Patch/HD/v2/MANIFEST` from `...\Engine\Binaries\Win64r[h]\yysls.exe`
/// (including `LocalData\Patch\BinPatch\Engine\Binaries\...`).
pub fn resolve_manifest_path(exe_path: &Path) -> Result<(PathBuf, PathBuf)> {
    let full = exe_path.canonicalize().unwrap_or_else(|_| exe_path.to_path_buf());
    let s = full.to_string_lossy().replace('/', "\\");
    let lower = s.to_ascii_lowercase();
    if !(lower.ends_with("\\engine\\binaries\\win64r\\yysls.exe")
        || lower.ends_with("\\engine\\binaries\\win64rh\\yysls.exe"))
    {
        bail!("unsupported_game_install_layout");
    }
    let binaries_root = full
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .ok_or_else(|| anyhow::anyhow!("unsupported_game_install_layout"))?;
    let br_lower = binaries_root
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let root = if br_lower.ends_with("\\localdata\\patch\\binpatch") {
        binaries_root
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .ok_or_else(|| anyhow::anyhow!("unsupported_game_install_layout"))?
            .to_path_buf()
    } else {
        binaries_root.to_path_buf()
    };
    let file = root
        .join("LocalData")
        .join("Patch")
        .join("HD")
        .join("v2")
        .join("MANIFEST");
    Ok((root, file))
}

/// Safe read of the installed game's HD `MANIFEST` with symlink boundary & TOCTOU check.
pub fn read_game_data_profile(exe_path: &Path) -> GameDataProfile {
    let inner = || -> Result<String> {
        let (root, file) = resolve_manifest_path(exe_path)?;
        let real_root = root.canonicalize()?;
        let real_file = file.canonicalize()?;
        let root_str = real_root.to_string_lossy().to_ascii_lowercase();
        let file_str = real_file.to_string_lossy().to_ascii_lowercase();
        if !file_str.starts_with(&format!("{root_str}\\")) {
            bail!("game_manifest_outside_install");
        }
        let before = std::fs::metadata(&real_file)?;
        if !before.is_file() || before.len() == 0 || before.len() > 8 * 1024 * 1024 {
            bail!("invalid_game_manifest_size");
        }
        let bytes = std::fs::read(&real_file)?;
        let after = std::fs::metadata(&real_file)?;
        if bytes.len() as u64 != before.len()
            || after.len() != before.len()
            || before.modified().ok() != after.modified().ok()
        {
            bail!("game_manifest_changed_during_read");
        }
        Ok(sha256_hex(&bytes))
    };
    GameDataProfile {
        manifest_sha256: inner().ok(),
    }
}

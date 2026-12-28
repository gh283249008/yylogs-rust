//! Pure-Rust Win32 `.res` icon resource generator (zero external crates, zero Cargo.lock changes).
//! Embeds `logo.ico` as RT_GROUP_ICON(1) + RT_ICON(1..=N) into the MSVC Windows binary so
//! `燕云 Logs.exe` and `yylogs上传器.exe` display the crisp application icon in Explorer and taskbar.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn find_icon_path() -> Option<PathBuf> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").ok()?);
    let candidates = [
        manifest_dir.join("../../resources/logo.ico"),
        manifest_dir.join("../../../release/YyslsLogs-0.5.12-public/resources/app/assets/logo.ico"),
        manifest_dir.join("../../../outputs/yylogs-rust-repo/resources/logo.ico"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    let data_size = data.len() as u32;
    let header_size = 32u32;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030u16.to_le_bytes()); // MOVEABLE | PURE | DISCARDABLE
    out.extend_from_slice(&0x0000u16.to_le_bytes()); // LanguageId (LANG_NEUTRAL)
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn build_icon_res(ico_bytes: &[u8]) -> Option<Vec<u8>> {
    if ico_bytes.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico_bytes[0], ico_bytes[1]]);
    let ico_type = u16::from_le_bytes([ico_bytes[2], ico_bytes[3]]);
    let count = u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico_bytes.len() < 6 + count * 16 {
        return None;
    }

    // Standard 32-byte empty Win32 .res file header
    let mut res = Vec::with_capacity(ico_bytes.len() + 256);
    res.extend_from_slice(&0u32.to_le_bytes()); // DataSize = 0
    res.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize = 32
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0x0000u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0x0000u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    // Build GRPICONDIR (6 bytes header + 14 bytes per icon)
    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&ico_bytes[0..6]);

    for i in 0..count {
        let dir_off = 6 + i * 16;
        let entry = &ico_bytes[dir_off..dir_off + 16];
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        if img_offset.checked_add(bytes_in_res).is_none_or(|end| end > ico_bytes.len()) {
            return None;
        }
        let icon_id = (i + 1) as u16;
        push_res_entry(&mut res, 3 /* RT_ICON */, icon_id, &ico_bytes[img_offset..img_offset + bytes_in_res]);
        group.extend_from_slice(&entry[0..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_entry(&mut res, 14 /* RT_GROUP_ICON */, 1, &group);
    Some(res)
}

const APP_MANIFEST_XML: &[u8] = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="0.6.0.0" processorArchitecture="*" name="YyslsLogs.Native" type="win32"/>
  <description>Yysls Logs Native Rust Collector and Uploader</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}"/>
      <supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}"/>
    </application>
  </compatibility>
</assembly>
"#;

fn build_combined_res(ico_bytes: Option<&[u8]>) -> Vec<u8> {
    let mut res = ico_bytes
        .and_then(build_icon_res)
        .unwrap_or_else(|| {
            let mut empty = Vec::with_capacity(APP_MANIFEST_XML.len() + 128);
            empty.extend_from_slice(&0u32.to_le_bytes());
            empty.extend_from_slice(&32u32.to_le_bytes());
            empty.extend_from_slice(&0xFFFFu16.to_le_bytes());
            empty.extend_from_slice(&0x0000u16.to_le_bytes());
            empty.extend_from_slice(&0xFFFFu16.to_le_bytes());
            empty.extend_from_slice(&0x0000u16.to_le_bytes());
            empty.extend_from_slice(&[0u8; 16]);
            empty
        });
    // RT_MANIFEST = 24, CREATEPROCESS_MANIFEST_RESOURCE_ID = 1
    push_res_entry(&mut res, 24, 1, APP_MANIFEST_XML);
    res
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }
    let ico_bytes = find_icon_path().and_then(|ico_path| {
        println!("cargo:rerun-if-changed={}", ico_path.display());
        fs::read(&ico_path).ok()
    });
    let res_bytes = build_combined_res(ico_bytes.as_deref());
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path: PathBuf = Path::new(&out_dir).join("yysls-app-resources.res");
    if fs::write(&res_path, res_bytes).is_ok() {
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
        // Instruct MSVC linker not to auto-generate a conflicting default manifest
        println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
    }
}

//! Windows resources. Group 1 stays the collector icon for the shell and tray.
//! Group 2 is the original website artwork for the home page and uploader.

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

fn append_icon_group(res: &mut Vec<u8>, ico_bytes: &[u8], group_id: u16, first_id: u16) -> Option<()> {
    if ico_bytes.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico_bytes[0], ico_bytes[1]]);
    let ico_type = u16::from_le_bytes([ico_bytes[2], ico_bytes[3]]);
    let count = u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico_bytes.len() < 6 + count * 16 {
        return None;
    }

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
        let icon_id = first_id.checked_add(i as u16)?;
        push_res_entry(res, 3 /* RT_ICON */, icon_id, &ico_bytes[img_offset..img_offset + bytes_in_res]);
        group.extend_from_slice(&entry[0..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_entry(res, 14 /* RT_GROUP_ICON */, group_id, &group);
    Some(())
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
    // Standard 32-byte empty Win32 .res file header
    let mut res = Vec::with_capacity(APP_MANIFEST_XML.len() + 128);
    res.extend_from_slice(&0u32.to_le_bytes()); // DataSize = 0
    res.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize = 32
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0x0000u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0x0000u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    if let Some(bytes) = ico_bytes {
        append_icon_group(&mut res, bytes, 1, 1).expect("invalid collector icon");
    }
    // Same seven PNG frames as the original uploader, rendered from /logo.svg.
    let site = include_bytes!("assets/site-logo.ico");
    append_icon_group(&mut res, site, 2, 101).expect("invalid website icon");

    // RT_MANIFEST = 24, CREATEPROCESS_MANIFEST_RESOURCE_ID = 1
    push_res_entry(&mut res, 24, 1, APP_MANIFEST_XML);
    res
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/site-logo.ico");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || !matches!(target_env.as_str(), "msvc" | "gnu") {
        return;
    }
    let ico_bytes = find_icon_path().and_then(|ico_path| {
        println!("cargo:rerun-if-changed={}", ico_path.display());
        fs::read(&ico_path).ok()
    });
    let res_bytes = build_combined_res(ico_bytes.as_deref());
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path: PathBuf = Path::new(&out_dir).join("yysls-app-resources.res");
    fs::write(&res_path, res_bytes).expect("write native Windows resources");
    if target_env == "msvc" {
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
        // Instruct MSVC linker not to auto-generate a conflicting default manifest
        println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
    } else {
        #[cfg(windows)]
        link_gnu_resources(&res_path);
    }
}

#[cfg(windows)]
fn link_gnu_resources(input: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    // Win64 GNU ld consumes a COFF object. Use the Windows resource converter
    // for the exact same .res (icon and DPI manifest) that MSVC accepts.
    let cvt = PathBuf::from(env::var_os("SystemRoot").expect("SystemRoot"))
        .join("Microsoft.NET/Framework64/v4.0.30319/cvtres.exe");
    let obj = input.with_extension("obj");
    let status = Command::new(cvt)
        .args(["/NOLOGO", "/MACHINE:X64"])
        .arg(format!("/OUT:{}", obj.display()))
        .arg(input)
        .creation_flags(0x08000000)
        .status()
        .expect("convert native Windows resources");
    assert!(status.success(), "Windows resource conversion failed");
    println!("cargo:rustc-link-arg-bins={}", obj.display());
}

use anyhow::{bail, Result};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const PAGE_SIZE: u64 = 4096;
pub const MIN_USER_ADDR: u64 = 0x10000;
pub const MAX_USER_ADDR: u64 = 0x7FFF_FFFF_FFFF;
const MAX_PE_HEADER_READ: usize = 65536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeSection {
    pub va: u64,
    pub vsize: u64,
}

impl PeSection {
    pub fn contains_rva(&self, rva: u64) -> bool {
        rva >= self.va && rva < self.va + self.vsize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeSectionLayout {
    pub image_size: u64,
    pub rdata: PeSection,
    pub data: PeSection,
}

#[inline]
pub fn u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
pub fn u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
pub fn i32_le(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
pub fn u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

/// Parse PE64 `.rdata` and `.data` section bounds from header bytes (zero `.text` scanning).
pub fn parse_pe_section_layout(hdr: &[u8]) -> Result<PeSectionLayout> {
    if hdr.len() < 0x100 || &hdr[0..2] != b"MZ" {
        bail!("not a valid PE executable (missing MZ)");
    }
    let lfanew = u32_le(hdr, 0x3C) as usize;
    if lfanew + 24 > hdr.len() || &hdr[lfanew..lfanew + 4] != b"PE\0\0" {
        bail!("invalid PE signature");
    }
    let num_sections = u16_le(hdr, lfanew + 6) as usize;
    let opt_size = u16_le(hdr, lfanew + 20) as usize;
    let opt_off = lfanew + 24;
    if opt_off + opt_size > hdr.len() || opt_size < 0x40 {
        bail!("PE optional header truncated");
    }
    let magic = u16_le(hdr, opt_off);
    if magic != 0x20B {
        bail!("expected PE32+ (64-bit) image, got magic 0x{magic:x}");
    }
    let image_size = u32_le(hdr, opt_off + 56) as u64;
    let sec_off = opt_off + opt_size;
    if sec_off + num_sections * 40 > hdr.len() {
        bail!("PE section table truncated");
    }

    let mut rdata = None;
    let mut data = None;
    for i in 0..num_sections {
        let o = sec_off + i * 40;
        let name_raw = &hdr[o..o + 8];
        let nul = name_raw.iter().position(|&b| b == 0).unwrap_or(8);
        let name = std::str::from_utf8(&name_raw[..nul]).unwrap_or("");
        let vsize = u32_le(hdr, o + 8) as u64;
        let va = u32_le(hdr, o + 12) as u64;
        if name == ".rdata" {
            rdata = Some(PeSection { va, vsize });
        } else if name == ".data" {
            data = Some(PeSection { va, vsize });
        }
    }

    let rdata = match rdata {
        Some(s) if s.va >= PAGE_SIZE && s.vsize > 0 => s,
        _ => bail!("PE image missing valid .rdata section"),
    };
    let data = match data {
        Some(s) if s.va >= PAGE_SIZE && s.vsize > 0 => s,
        _ => bail!("PE image missing valid .data section"),
    };
    let max_end = (rdata.va + rdata.vsize).max(data.va + data.vsize);
    if image_size < max_end {
        bail!("PE SizeOfImage inconsistent with section bounds");
    }
    Ok(PeSectionLayout {
        image_size,
        rdata,
        data,
    })
}

/// Parse PE64 section headers strictly from the on-disk executable header.
pub fn read_pe_section_layout(exe_path: &Path) -> Result<PeSectionLayout> {
    let mut f = File::open(exe_path)?;
    let mut hdr = vec![0u8; PAGE_SIZE as usize];
    let n = f.read(&mut hdr)?;
    hdr.truncate(n);
    if hdr.len() >= 0x40 && &hdr[0..2] == b"MZ" {
        let lfanew = u32_le(&hdr, 0x3C) as usize;
        if lfanew + 24 <= hdr.len() && &hdr[lfanew..lfanew + 4] == b"PE\0\0" {
            let num_sections = u16_le(&hdr, lfanew + 6) as usize;
            let opt_size = u16_le(&hdr, lfanew + 20) as usize;
            let needed = lfanew + 24 + opt_size + num_sections * 40;
            if hdr.len() < needed && needed <= MAX_PE_HEADER_READ {
                let extra = needed - hdr.len();
                let mut more = vec![0u8; extra];
                let m = f.read(&mut more)?;
                hdr.extend_from_slice(&more[..m]);
            }
        }
    }
    parse_pe_section_layout(&hdr)
}

#[inline]
pub fn is_heap_ptr(addr: u64, image_base: u64, image_size: u64) -> bool {
    addr >= MIN_USER_ADDR
        && addr < MAX_USER_ADDR
        && (addr & 7) == 0
        && !(addr >= image_base && addr < image_base.saturating_add(image_size))
}

pub fn spiral_page_rvas(sec: PeSection, hint_rel: u64, max_radius: Option<u64>) -> Vec<u64> {
    let start_page = sec.va & !(PAGE_SIZE - 1);
    let end_rva = sec.va + sec.vsize;
    if end_rva <= start_page {
        return Vec::new();
    }
    let total_pages = (end_rva - start_page + PAGE_SIZE - 1) / PAGE_SIZE;
    let clamped_hint = hint_rel.min(sec.vsize.saturating_sub(1));
    let center_idx = ((sec.va + clamped_hint) - start_page) / PAGE_SIZE;
    let max_step = match max_radius {
        Some(r) => (r / PAGE_SIZE).min(total_pages),
        None => total_pages,
    };

    let mut out = Vec::with_capacity((max_step * 2 + 1).min(total_pages) as usize);
    if center_idx < total_pages {
        out.push(start_page + center_idx * PAGE_SIZE);
    }
    for step in 1..=max_step {
        let hi = center_idx + step;
        if hi < total_pages {
            out.push(start_page + hi * PAGE_SIZE);
        }
        if let Some(lo) = center_idx.checked_sub(step) {
            if lo < total_pages {
                out.push(start_page + lo * PAGE_SIZE);
            }
        }
    }
    out
}

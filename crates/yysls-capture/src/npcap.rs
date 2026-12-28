//! Direct pure-Rust Npcap (`wpcap.dll`) runtime loader, Ethernet/PPPoE/Loopback/IPv4/TCP/UDP
//! passive packet parser, legacy TSV replay row parser, and official Npcap Authenticode verifier.
//! Completely eliminates `tshark.exe` (111 MB runtime + external process spawn).

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, TimeZone, Utc};
use core::ffi::{c_char, c_int, c_uchar, c_uint, c_void};
use std::ffi::{CStr, CString};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Security::WinTrust::{
    WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

pub const NPCAP_OFFICIAL_PAGE: &str = "https://npcap.com/#download";

// Standard libpcap DLT constants
pub const DLT_NULL: i32 = 0;
pub const DLT_EN10MB: i32 = 1;
pub const DLT_RAW: i32 = 12;
pub const DLT_LOOP: i32 = 108;

#[repr(C)]
struct PcapTimeval {
    tv_sec: i32,
    tv_usec: i32,
}

#[repr(C)]
struct PcapPkthdr {
    ts: PcapTimeval,
    caplen: u32,
    len: u32,
}

#[repr(C)]
struct BpfProgram {
    bf_len: c_uint,
    bf_insns: *mut c_void,
}

#[repr(C)]
struct PcapIf {
    next: *mut PcapIf,
    name: *mut c_char,
    description: *mut c_char,
    addresses: *mut c_void,
    flags: c_uint,
}

type FnPcapOpenLive = unsafe extern "C" fn(
    device: *const c_char,
    snaplen: c_int,
    promisc: c_int,
    to_ms: c_int,
    errbuf: *mut c_char,
) -> *mut c_void;
type FnPcapClose = unsafe extern "C" fn(p: *mut c_void);
type FnPcapDatalink = unsafe extern "C" fn(p: *mut c_void) -> c_int;
type FnPcapCompile = unsafe extern "C" fn(
    p: *mut c_void,
    fp: *mut BpfProgram,
    str_filter: *const c_char,
    optimize: c_int,
    netmask: c_uint,
) -> c_int;
type FnPcapSetfilter = unsafe extern "C" fn(p: *mut c_void, fp: *mut BpfProgram) -> c_int;
type FnPcapFreecode = unsafe extern "C" fn(fp: *mut BpfProgram);
type FnPcapNextEx = unsafe extern "C" fn(
    p: *mut c_void,
    pkt_header: *mut *const PcapPkthdr,
    pkt_data: *mut *const c_uchar,
) -> c_int;
type FnPcapGeterr = unsafe extern "C" fn(p: *mut c_void) -> *const c_char;
type FnPcapFindalldevs =
    unsafe extern "C" fn(alldevsp: *mut *mut PcapIf, errbuf: *mut c_char) -> c_int;
type FnPcapFreealldevs = unsafe extern "C" fn(alldevs: *mut PcapIf);
type FnPcapSetbuff = unsafe extern "C" fn(p: *mut c_void, dim: c_int) -> c_int;

struct LoadedDll(HMODULE);

impl Drop for LoadedDll {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

pub struct NpcapLibrary {
    // Fields drop in declaration order. Release wpcap before our Packet
    // preload, including when this was only a short environment check.
    _module: LoadedDll,
    _packet: Option<LoadedDll>,
    open_live: FnPcapOpenLive,
    close: FnPcapClose,
    datalink: FnPcapDatalink,
    compile: FnPcapCompile,
    setfilter: FnPcapSetfilter,
    freecode: FnPcapFreecode,
    next_ex: FnPcapNextEx,
    geterr: FnPcapGeterr,
    findalldevs: FnPcapFindalldevs,
    freealldevs: FnPcapFreealldevs,
    setbuff: Option<FnPcapSetbuff>,
}

unsafe impl Send for NpcapLibrary {}
unsafe impl Sync for NpcapLibrary {}

pub fn npcap_dll_path() -> Option<PathBuf> {
    let sys_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let npcap_dir = sys_root.join("System32").join("Npcap");
    let wpcap = npcap_dir.join("wpcap.dll");
    let packet = npcap_dir.join("Packet.dll");
    if wpcap.is_file() && packet.is_file() {
        return Some(wpcap);
    }
    let fallback = sys_root.join("System32").join("wpcap.dll");
    if fallback.is_file() {
        return Some(fallback);
    }
    None
}

pub fn is_npcap_installed() -> bool {
    npcap_dll_path().is_some()
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl NpcapLibrary {
    pub fn load() -> Result<Arc<Self>> {
        // Pre-load Packet.dll from System32\Npcap if present so wpcap.dll resolves its dependency cleanly
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let npcap_dir = sys_root.join("System32").join("Npcap");
        let packet_dll = npcap_dir.join("Packet.dll");
        let wpcap_path = npcap_dll_path()
            .ok_or_else(|| anyhow!("未检测到 Npcap 抓包驱动 (System32\\Npcap\\wpcap.dll)"))?;
        let packet = if packet_dll.is_file() {
            let w = to_wide(&packet_dll.to_string_lossy());
            unsafe { LoadLibraryW(PCWSTR(w.as_ptr())) }.ok().map(LoadedDll)
        } else {
            None
        };
        let w = to_wide(&wpcap_path.to_string_lossy());
        let module = unsafe { LoadLibraryW(PCWSTR(w.as_ptr())) }
            .map(LoadedDll)
            .map_err(|e| anyhow!("无法加载 Npcap wpcap.dll ({}): {e}", wpcap_path.display()))?;

        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let cname = concat!($name, "\0");
                let p = unsafe {
                    GetProcAddress(module.0, windows::core::PCSTR(cname.as_ptr()))
                };
                match p {
                    Some(f) => unsafe { std::mem::transmute::<_, $ty>(f) },
                    None => bail!("wpcap.dll 缺少导出函数 {}", $name),
                }
            }};
        }

        let open_live = sym!("pcap_open_live", FnPcapOpenLive);
        let close = sym!("pcap_close", FnPcapClose);
        let datalink = sym!("pcap_datalink", FnPcapDatalink);
        let compile = sym!("pcap_compile", FnPcapCompile);
        let setfilter = sym!("pcap_setfilter", FnPcapSetfilter);
        let freecode = sym!("pcap_freecode", FnPcapFreecode);
        let next_ex = sym!("pcap_next_ex", FnPcapNextEx);
        let geterr = sym!("pcap_geterr", FnPcapGeterr);
        let findalldevs = sym!("pcap_findalldevs", FnPcapFindalldevs);
        let freealldevs = sym!("pcap_freealldevs", FnPcapFreealldevs);
        let setbuff = unsafe {
            GetProcAddress(module.0, windows::core::PCSTR(b"pcap_setbuff\0".as_ptr()))
                .map(|f| std::mem::transmute::<_, FnPcapSetbuff>(f))
        };

        Ok(Arc::new(Self {
            _module: module,
            _packet: packet,
            open_live,
            close,
            datalink,
            compile,
            setfilter,
            freecode,
            next_ex,
            geterr,
            findalldevs,
            freealldevs,
            setbuff,
        }))
    }

    pub fn list_devices(&self) -> Result<Vec<(String, String)>> {
        let mut alldevs: *mut PcapIf = std::ptr::null_mut();
        let mut errbuf = [0i8; 256];
        let rc = unsafe { (self.findalldevs)(&mut alldevs, errbuf.as_mut_ptr()) };
        if rc != 0 {
            let msg = unsafe { CStr::from_ptr(errbuf.as_ptr()) }
                .to_string_lossy()
                .to_string();
            bail!("pcap_findalldevs failed: {msg}");
        }
        let mut out = Vec::new();
        let mut cur = alldevs;
        while !cur.is_null() {
            let d = unsafe { &*cur };
            let name = if d.name.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(d.name) }
                    .to_string_lossy()
                    .to_string()
            };
            let desc = if d.description.is_null() {
                String::new()
            } else {
                unsafe { CStr::from_ptr(d.description) }
                    .to_string_lossy()
                    .to_string()
            };
            out.push((name, desc));
            cur = d.next;
        }
        if !alldevs.is_null() {
            unsafe { (self.freealldevs)(alldevs) };
        }
        Ok(out)
    }

    /// Opens a single passive capture handle on `interface` with strict BPF filter (promisc=0, snaplen=65535).
    pub fn open_live_filtered(
        self: &Arc<Self>,
        interface: &str,
        bpf_filter: &str,
    ) -> Result<NpcapSession> {
        let c_iface = CString::new(interface)?;
        let mut errbuf = [0i8; 256];
        // Passive non-promiscuous capture, 25ms read timeout so stop flag responds immediately.
        let handle = unsafe { (self.open_live)(c_iface.as_ptr(), 65535, 0, 25, errbuf.as_mut_ptr()) };
        if handle.is_null() {
            let msg = unsafe { CStr::from_ptr(errbuf.as_ptr()) }
                .to_string_lossy()
                .to_string();
            bail!("无法打开抓包网卡 {interface}: {msg}");
        }
        // Request a generous 16MiB kernel ring buffer to avoid packet drops during combat bursts.
        if let Some(setbuff) = self.setbuff {
            unsafe {
                let _ = setbuff(handle, 16 * 1024 * 1024);
            }
        }
        let datalink = unsafe { (self.datalink)(handle) };
        let c_filter = CString::new(bpf_filter)?;
        let mut prog = BpfProgram {
            bf_len: 0,
            bf_insns: std::ptr::null_mut(),
        };
        let rc = unsafe { (self.compile)(handle, &mut prog, c_filter.as_ptr(), 1, 0xffff_ffff) };
        if rc != 0 {
            let err = unsafe { CStr::from_ptr((self.geterr)(handle)) }
                .to_string_lossy()
                .to_string();
            unsafe { (self.close)(handle) };
            bail!("BPF 过滤器编译失败 ({bpf_filter}): {err}");
        }
        let rc = unsafe { (self.setfilter)(handle, &mut prog) };
        unsafe { (self.freecode)(&mut prog) };
        if rc != 0 {
            let err = unsafe { CStr::from_ptr((self.geterr)(handle)) }
                .to_string_lossy()
                .to_string();
            unsafe { (self.close)(handle) };
            bail!("BPF 过滤器设置失败: {err}");
        }
        Ok(NpcapSession {
            lib: Arc::clone(self),
            handle,
            datalink,
            frame_counter: 0,
        })
    }
}

pub struct NpcapSession {
    lib: Arc<NpcapLibrary>,
    handle: *mut c_void,
    pub datalink: i32,
    frame_counter: u64,
}

unsafe impl Send for NpcapSession {}

impl Drop for NpcapSession {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.lib.close)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[derive(Debug, Clone)]
pub struct CapturedPacket {
    pub frame: u64,
    pub time_secs: f64,
    pub observed_at: String,
    pub payload: ParsedTransportPacket,
}

#[derive(Debug, Clone)]
pub enum ParsedTransportPacket {
    Tcp(ParsedTcpPacket),
    Udp(ParsedRawUdpPacket),
}

#[derive(Debug, Clone)]
pub struct ParsedTcpPacket {
    pub frame: u64,
    pub time_secs: f64,
    pub observed_at: String,
    pub iface: u32,
    pub src: String,
    pub sport: u16,
    pub dst: String,
    pub dport: u16,
    pub seq: u32,
    pub syn: bool,
    pub fin: bool,
    pub rst: bool,
    pub data: Vec<u8>,
}

impl ParsedTcpPacket {
    pub fn is_connection_boundary(&self) -> bool {
        self.syn || self.fin || self.rst
    }
}

#[derive(Debug, Clone)]
pub struct ParsedRawUdpPacket {
    pub frame: u64,
    pub time_secs: f64,
    pub observed_at: String,
    pub iface: u32,
    pub src: String,
    pub sport: u16,
    pub dst: String,
    pub dport: u16,
    pub data: Vec<u8>,
}

impl NpcapSession {
    /// Polls the next packet. Returns `Ok(None)` on read timeout (every 25ms) so caller can check `stop`.
    pub fn next_packet(&mut self) -> Result<Option<CapturedPacket>> {
        let mut hdr_ptr: *const PcapPkthdr = std::ptr::null();
        let mut data_ptr: *const c_uchar = std::ptr::null();
        let rc = unsafe { (self.lib.next_ex)(self.handle, &mut hdr_ptr, &mut data_ptr) };
        match rc {
            1 => {
                let hdr = unsafe { &*hdr_ptr };
                let slice = unsafe { std::slice::from_raw_parts(data_ptr, hdr.caplen as usize) };
                self.frame_counter += 1;
                let secs = (hdr.ts.tv_sec as f64) + (hdr.ts.tv_usec as f64) / 1_000_000.0;
                let observed_at = epoch_to_iso_utc(hdr.ts.tv_sec as i64, hdr.ts.tv_usec as u32 * 1000);
                if let Some(payload) =
                    decode_link_frame(self.datalink, slice, self.frame_counter, secs, &observed_at)
                {
                    Ok(Some(CapturedPacket {
                        frame: self.frame_counter,
                        time_secs: secs,
                        observed_at,
                        payload,
                    }))
                } else {
                    Ok(None)
                }
            }
            0 => Ok(None), // timeout
            -2 => bail!("Npcap capture EOF"),
            _ => {
                let err = unsafe { CStr::from_ptr((self.lib.geterr)(self.handle)) }
                    .to_string_lossy()
                    .to_string();
                bail!("Npcap read error: {err}");
            }
        }
    }

    pub fn run_loop<F>(&mut self, stop: &AtomicBool, mut on_packet: F) -> Result<()>
    where
        F: FnMut(CapturedPacket) -> Result<()>,
    {
        while !stop.load(Ordering::Relaxed) {
            if let Some(pkt) = self.next_packet()? {
                on_packet(pkt)?;
            }
        }
        Ok(())
    }
}

pub fn epoch_to_iso_utc(secs: i64, nanos: u32) -> String {
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, nanos.min(999_999_999))
        .single()
        .unwrap_or_else(|| DateTime::<Utc>::from(std::time::SystemTime::now()));
    dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Decodes raw link-layer frame (Ethernet, 802.1Q VLAN, PPPoE Session, Loopback NULL/LOOP, Raw IP)
/// into IPv4 TCP or UDP transport packet.
pub fn decode_link_frame(
    datalink: i32,
    frame_bytes: &[u8],
    frame_no: u64,
    time_secs: f64,
    observed_at: &str,
) -> Option<ParsedTransportPacket> {
    let ip_slice: &[u8] = match datalink {
        DLT_EN10MB => {
            if frame_bytes.len() < 14 {
                return None;
            }
            let mut ethertype = u16::from_be_bytes([frame_bytes[12], frame_bytes[13]]);
            let mut off = 14usize;
            // Handle 802.1Q / QinQ VLAN tags
            while matches!(ethertype, 0x8100 | 0x88a8) {
                if frame_bytes.len() < off + 4 {
                    return None;
                }
                ethertype = u16::from_be_bytes([frame_bytes[off + 2], frame_bytes[off + 3]]);
                off += 4;
            }
            // Handle PPPoE Session (0x8864): 6-byte PPPoE header + 2-byte PPP protocol (0x0021 = IPv4)
            if ethertype == 0x8864 {
                if frame_bytes.len() < off + 8 {
                    return None;
                }
                let ppp_proto = u16::from_be_bytes([frame_bytes[off + 6], frame_bytes[off + 7]]);
                if ppp_proto != 0x0021 {
                    return None;
                }
                off += 8;
                &frame_bytes[off..]
            } else if ethertype == 0x0800 {
                &frame_bytes[off..]
            } else {
                return None;
            }
        }
        DLT_NULL | DLT_LOOP => {
            if frame_bytes.len() < 4 {
                return None;
            }
            let af_le = u32::from_le_bytes(frame_bytes[0..4].try_into().unwrap());
            let af_be = u32::from_be_bytes(frame_bytes[0..4].try_into().unwrap());
            if af_le != 2 && af_be != 2 {
                return None; // Not AF_INET
            }
            &frame_bytes[4..]
        }
        DLT_RAW => frame_bytes,
        _ => {
            // Fallback: check if starts with IPv4 header
            if !frame_bytes.is_empty() && (frame_bytes[0] >> 4) == 4 {
                frame_bytes
            } else {
                return None;
            }
        }
    };

    decode_ipv4_packet(ip_slice, frame_no, time_secs, observed_at)
}

pub fn decode_ipv4_packet(
    ip: &[u8],
    frame_no: u64,
    time_secs: f64,
    observed_at: &str,
) -> Option<ParsedTransportPacket> {
    if ip.len() < 20 {
        return None;
    }
    let version = ip[0] >> 4;
    if version != 4 {
        return None;
    }
    let ihl = ((ip[0] & 0x0f) as usize) * 4;
    if ihl < 20 || ip.len() < ihl {
        return None;
    }
    let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    let total_len = if total_len == 0 {
        // TCP Segmentation Offload (TSO) on loopback/NIC may set IP total_len = 0
        ip.len()
    } else {
        total_len.min(ip.len())
    };
    if total_len < ihl {
        return None;
    }
    let proto = ip[9];
    let src = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]).to_string();
    let dst = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]).to_string();
    let l4 = &ip[ihl..total_len];

    match proto {
        6 => {
            // TCP
            if l4.len() < 20 {
                return None;
            }
            let sport = u16::from_be_bytes([l4[0], l4[1]]);
            let dport = u16::from_be_bytes([l4[2], l4[3]]);
            let seq = u32::from_be_bytes([l4[4], l4[5], l4[6], l4[7]]);
            let data_off = ((l4[12] >> 4) as usize) * 4;
            if data_off < 20 || l4.len() < data_off {
                return None;
            }
            let flags = l4[13];
            let fin = (flags & 0x01) != 0;
            let syn = (flags & 0x02) != 0;
            let rst = (flags & 0x04) != 0;
            Some(ParsedTransportPacket::Tcp(ParsedTcpPacket {
                frame: frame_no,
                time_secs,
                observed_at: observed_at.to_string(),
                iface: 0,
                src,
                sport,
                dst,
                dport,
                seq,
                syn,
                fin,
                rst,
                data: l4[data_off..].to_vec(),
            }))
        }
        17 => {
            // UDP
            if l4.len() < 8 {
                return None;
            }
            let sport = u16::from_be_bytes([l4[0], l4[1]]);
            let dport = u16::from_be_bytes([l4[2], l4[3]]);
            let udp_len = u16::from_be_bytes([l4[4], l4[5]]) as usize;
            let end = if udp_len >= 8 {
                udp_len.min(l4.len())
            } else {
                l4.len()
            };
            Some(ParsedTransportPacket::Udp(ParsedRawUdpPacket {
                frame: frame_no,
                time_secs,
                observed_at: observed_at.to_string(),
                iface: 0,
                src,
                sport,
                dst,
                dport,
                data: l4[8..end].to_vec(),
            }))
        }
        _ => None,
    }
}

/// Parses TCP TSV flags matching `modules/acquisition/capture-flags.cjs`.
pub fn parse_capture_flag(value: &str) -> Result<bool> {
    match value.trim() {
        "1" | "True" | "true" => Ok(true),
        "0" | "False" | "false" => Ok(false),
        other => bail!("Missing or unsupported TCP flag representation: {other}"),
    }
}

/// Parses saved 8-field (legacy replay) or 13/21-field (live/replay v2) TCP TSV rows
/// so Rust replays existing saved `.tsv` captures with 100% parity.
pub fn parse_tcp_tsv_row(line: &str, expected_replay_iface: Option<u32>) -> Result<Option<ParsedTcpPacket>> {
    let trimmed = line.strip_prefix('\u{feff}').unwrap_or(line).trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return Ok(None);
    }
    let a: Vec<&str> = trimmed.split('\t').collect();
    if a.len() == 8 {
        let frame: u64 = a[0].parse()?;
        let time: f64 = a[1].parse()?;
        let iface: u32 = a[2].parse()?;
        if let Some(exp) = expected_replay_iface {
            if iface != exp {
                bail!("Unexpected replay interface: {iface} != {exp}");
            }
        }
        let src = a[3].to_string();
        let sport: u16 = a[4].parse()?;
        let seq: u32 = a[5].parse()?;
        let len: usize = a[6].parse()?;
        let data = if a[7].is_empty() {
            Vec::new()
        } else {
            hex::decode(a[7].replace(':', ""))?
        };
        if data.len() != len {
            bail!("Truncated capture payload: got {}, expected {len}", data.len());
        }
        let secs = time.trunc() as i64;
        let nanos = ((time.fract() * 1_000_000_000.0).round() as u32).min(999_999_999);
        Ok(Some(ParsedTcpPacket {
            frame,
            time_secs: time,
            observed_at: epoch_to_iso_utc(secs, nanos),
            iface,
            src,
            sport,
            dst: String::new(),
            dport: 0,
            seq,
            syn: false,
            fin: false,
            rst: false,
            data,
        }))
    } else if a.len() == 13 || a.len() == 21 {
        let frame: u64 = a[0].parse()?;
        let time: f64 = a[1].parse()?;
        let iface: u32 = a[2].parse()?;
        let src = a[3].to_string();
        let sport: u16 = a[4].parse()?;
        let dst = a[5].to_string();
        let dport: u16 = a[6].parse()?;
        let seq: u32 = a[7].parse()?;
        let len: usize = a[8].parse()?;
        let syn = parse_capture_flag(a[9])?;
        let fin = parse_capture_flag(a[10])?;
        let rst = parse_capture_flag(a[11])?;
        let data = if a[12].is_empty() {
            Vec::new()
        } else {
            hex::decode(a[12].replace(':', ""))?
        };
        if data.len() != len {
            bail!("Truncated capture payload: got {}, expected {len}", data.len());
        }
        let secs = time.trunc() as i64;
        let nanos = ((time.fract() * 1_000_000_000.0).round() as u32).min(999_999_999);
        Ok(Some(ParsedTcpPacket {
            frame,
            time_secs: time,
            observed_at: epoch_to_iso_utc(secs, nanos),
            iface,
            src,
            sport,
            dst,
            dport,
            seq,
            syn,
            fin,
            rst,
            data,
        }))
    } else {
        bail!("Live/replay TSV requires 8, 13, or 21 fields, got {}", a.len());
    }
}

fn official_release(link: &str) -> Option<((u32, u32, u32), &str)> {
    let path = link.strip_prefix("https://npcap.com/")
        .or_else(|| link.strip_prefix('/'))
        .unwrap_or(link);
    let version = path.strip_prefix("dist/npcap-")?.strip_suffix(".exe")?;
    let component = |s: &str| {
        if s.bytes().all(|b| b.is_ascii_digit()) { s.parse::<u32>().ok() } else { None }
    };
    let mut parts = version.split('.');
    let key = (
        component(parts.next()?)?,
        component(parts.next()?)?,
        component(parts.next().unwrap_or("0"))?,
    );
    (parts.next().is_none() && key >= (1, 90, 0)).then_some((key, version))
}

/// Pick the newest official stable release, independent of the order of
/// links on the page. Compare numeric components so 1.100 follows 1.99.
pub fn extract_npcap_installer_url(html: &str) -> Result<String> {
    let lower = html.to_ascii_lowercase();
    let (_, version) = lower.match_indices("href")
        .filter_map(|(pos, _)| {
            if pos > 0 && !lower.as_bytes()[pos - 1].is_ascii_whitespace() {
                return None;
            }
            let attr = lower[pos + 4..].trim_start().strip_prefix('=')?.trim_start();
            let quote = attr.chars().next().filter(|q| matches!(*q, '"' | '\''))?;
            let (link, _) = attr[1..].split_once(quote)?;
            official_release(link)
        })
        .max_by_key(|(key, _)| *key)
        .ok_or_else(|| anyhow!("官网未找到 1.90 或更新的 Npcap 正式版，请检查 {NPCAP_OFFICIAL_PAGE}"))?;
    Ok(format!("https://npcap.com/dist/npcap-{version}.exe"))
}

#[cfg(test)]
mod installer_tests {
    use super::*;

    #[test]
    fn newest_official_stable_installer_wins_numerically() {
        let html = r#"
            <a href="/dist/npcap-1.80.exe">old</a>
            <a HREF = 'https://Npcap.com/dist/npcap-1.100.exe'>new</a>
            <a href="dist/npcap-1.99.exe">archive</a>
            <a href="/dist/npcap-1.101-beta.exe">preview</a>
            <a href="https://npcap.com.example/dist/npcap-9.99.exe">other</a>
        "#;
        assert_eq!(extract_npcap_installer_url(html).unwrap(), "https://npcap.com/dist/npcap-1.100.exe");
        let patch = r#"<a href='dist/npcap-1.90.exe'><a href='/dist/npcap-1.90.1.exe'>"#;
        assert_eq!(extract_npcap_installer_url(patch).unwrap(), "https://npcap.com/dist/npcap-1.90.1.exe");
    }

    #[test]
    fn reject_old_malformed_or_unofficial_installers() {
        for link in [
            "dist/npcap-1.89.9.exe", "dist/npcap-1.9.exe", "dist/npcap-1..90.exe",
            "dist/npcap-1.95.exe?url=other", "dist/npcap-1.90-rc1.exe", "dist/npcap-oem-1.99.exe",
            "//example.org/dist/npcap-2.0.exe", "http://npcap.com/dist/npcap-2.0.exe",
        ] {
            assert!(extract_npcap_installer_url(&format!("<a href='{link}'>")).is_err(), "{link}");
        }
    }
}

/// Verifies Windows Authenticode signature trust on a downloaded installer using WinVerifyTrust.
pub fn verify_authenticode_trust(file: &Path) -> Result<()> {
    let wide_path = to_wide(&file.to_string_lossy());
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide_path.as_ptr()),
        hFile: Default::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            windows::Win32::Foundation::HWND(std::ptr::null_mut()),
            &mut action,
            &mut data as *mut _ as *mut c_void,
        )
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    let _ = unsafe {
        WinVerifyTrust(
            windows::Win32::Foundation::HWND(std::ptr::null_mut()),
            &mut action,
            &mut data as *mut _ as *mut c_void,
        )
    };
    if status != 0 {
        bail!("驱动的数字签名未通过验证 (WinVerifyTrust=0x{:x})，请从 Npcap 官网安装。", status as u32);
    }
    Ok(())
}

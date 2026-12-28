//! Direct Win32 read-only process discovery, TCP/UDP table inspection,
//! routing-to-Npcap interface selection, passive OS diagnostics, and strictly
//! read-only `ReadProcessMemory` wrapper (`PROCESS_VM_READ | PROCESS_QUERY_INFORMATION`).
//! Replaces both `p2-discover.ps1` and `p1-live-session-watch.ps1` with zero PowerShell spawns.

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GetBestInterface, GetExtendedTcpTable, GetExtendedUdpTable,
    GetTcpStatistics, GAA_FLAG_INCLUDE_PREFIX, IP_ADAPTER_ADDRESSES_LH, MIB_TCP6ROW_OWNER_PID,
    MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCPSTATS_LH, MIB_TCPTABLE_OWNER_PID,
    MIB_TCP_STATE_ESTAB, MIB_UDPROW_OWNER_PID, MIB_UDPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    UDP_TABLE_OWNER_PID,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_IN};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Process32FirstW, Process32NextW,
    MODULEENTRY32W, PROCESSENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetProcessIoCounters, GetProcessTimes, GetSystemTimes, OpenProcess, QueryFullProcessImageNameW,
    IO_COUNTERS, PROCESS_NAME_FORMAT, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ,
};

use crate::lua53::MemoryReader;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TcpFlow {
    pub client_address: String,
    pub client_port: u16,
    pub server_address: String,
    pub server_port: u16,
    #[serde(default)]
    pub loopback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UdpEndpoint {
    pub client_address: String,
    pub client_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InterfaceSelectionEntry {
    pub interface: String,
    pub interface_index: Option<u32>,
    pub method: String,
    pub flow: TcpFlow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UdpRouteEntry {
    pub interface: String,
    pub method: String,
    pub endpoint: UdpEndpoint,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionCounts {
    pub established: usize,
    pub ipv4: usize,
    pub ipv6: usize,
    pub loopback: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredGame {
    pub pid: u32,
    pub process_start_utc: String,
    pub process_start_filetime: u64,
    pub image_base: u64,
    pub module_path: PathBuf,
    pub flows: Vec<TcpFlow>,
    pub interfaces: Vec<String>,
    pub interface_selection: Vec<InterfaceSelectionEntry>,
    pub udp_endpoints: Vec<UdpEndpoint>,
    pub udp_routes: Vec<UdpRouteEntry>,
    pub connection_counts: ConnectionCounts,
}

#[derive(Debug, Clone)]
pub enum DiscoveryStatus {
    WaitingGame,
    Running(DiscoveredGame),
    AccessError(String),
}

/// Strictly read-only handle to the target game process (`PROCESS_VM_READ | PROCESS_QUERY_INFORMATION`).
pub struct ReadOnlyProcessMemory {
    handle: HANDLE,
}

impl ReadOnlyProcessMemory {
    pub fn open(pid: u32) -> Result<Self> {
        // 0x0410 = PROCESS_QUERY_INFORMATION | PROCESS_VM_READ; strictly read-only.
        let handle = unsafe { OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, false, pid) }
            .map_err(|e| anyhow!("无法以只读方式打开游戏进程 (PID {pid}): {e}"))?;
        if handle.is_invalid() {
            bail!("OpenProcess returned invalid handle for PID {pid}");
        }
        Ok(Self { handle })
    }
}

impl Drop for ReadOnlyProcessMemory {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

impl MemoryReader for ReadOnlyProcessMemory {
    fn read_bytes(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        if len == 0 || len > 16 * 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; len];
        let mut read_len: usize = 0;
        let ok = unsafe {
            ReadProcessMemory(
                self.handle,
                addr as *const core::ffi::c_void,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                len,
                Some(&mut read_len),
            )
        };
        if ok.is_ok() && read_len == len {
            Some(buf)
        } else {
            None
        }
    }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn utc_now() -> DateTime<Utc> {
    DateTime::<Utc>::from(std::time::SystemTime::now())
}

fn filetime_to_iso_utc(ft_100ns: u64) -> String {
    // Windows FILETIME epoch: 1601-01-01; Unix epoch delta: 11644473600 seconds.
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    if ft_100ns < EPOCH_DIFF_100NS {
        return utc_now().to_rfc3339();
    }
    let rel = ft_100ns - EPOCH_DIFF_100NS;
    let secs = (rel / 10_000_000) as i64;
    let nanos = ((rel % 10_000_000) * 100) as u32;
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, nanos)
        .single()
        .unwrap_or_else(utc_now);
    dt.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

pub fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(h, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut len)
    };
    unsafe {
        let _ = CloseHandle(h);
    }
    if ok.is_ok() && len > 0 {
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    } else {
        None
    }
}

pub fn query_process_start_filetime(pid: u32) -> Option<u64> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe { GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user) };
    unsafe {
        let _ = CloseHandle(h);
    }
    if ok.is_ok() {
        Some(filetime_to_u64(create))
    } else {
        None
    }
}

fn find_yysls_pid(specific_pid: Option<u32>) -> Result<Option<u32>> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = None;
    unsafe {
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
                let is_yysls = name.eq_ignore_ascii_case("yysls.exe");
                if is_yysls {
                    if let Some(want) = specific_pid {
                        if entry.th32ProcessID == want {
                            found = Some(want);
                            break;
                        }
                    } else {
                        found = Some(entry.th32ProcessID);
                        break;
                    }
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    Ok(found)
}

fn find_main_module_base(pid: u32) -> Result<u64> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) }
        .map_err(|e| anyhow!("游戏模块不可访问，可能需要管理员权限运行：{e}"))?;
    let mut entry = MODULEENTRY32W {
        dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
        ..Default::default()
    };
    let mut base = None;
    unsafe {
        if Module32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry
                    .szModule
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szModule.len());
                let name = String::from_utf16_lossy(&entry.szModule[..nul]);
                if name.eq_ignore_ascii_case("yysls.exe") {
                    base = Some(entry.modBaseAddr as u64);
                    break;
                }
                if Module32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    base.ok_or_else(|| anyhow!("无法获取 yysls.exe 主模块基址"))
}

fn ntohs_port(raw_dw: u32) -> u16 {
    u16::from_be((raw_dw & 0xFFFF) as u16)
}

fn ipv4_from_dw(raw_dw: u32) -> Ipv4Addr {
    Ipv4Addr::from(raw_dw.to_ne_bytes())
}

pub fn list_process_tcp_v4_flows(pid: u32) -> Result<Vec<TcpFlow>> {
    let mut size: u32 = 0;
    unsafe {
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        );
    }
    if size == 0 {
        return Ok(Vec::new());
    }
    for _ in 0..3 {
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            GetExtendedTcpTable(
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut size,
                false,
                AF_INET.0 as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if rc == 122 {
            continue;
        }
        if rc != 0 {
            bail!("GetExtendedTcpTable failed: {rc}");
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID) };
        let count = table.dwNumEntries as usize;
        let rows_ptr = table.table.as_ptr();
        let mut flows = Vec::new();
        for i in 0..count {
            let row: MIB_TCPROW_OWNER_PID = unsafe { *rows_ptr.add(i) };
            if row.dwOwningPid == pid && row.dwState == MIB_TCP_STATE_ESTAB.0 as u32 {
                let local = ipv4_from_dw(row.dwLocalAddr);
                let remote = ipv4_from_dw(row.dwRemoteAddr);
                flows.push(TcpFlow {
                    client_address: local.to_string(),
                    client_port: ntohs_port(row.dwLocalPort),
                    server_address: remote.to_string(),
                    server_port: ntohs_port(row.dwRemotePort),
                    loopback: remote.is_loopback(),
                });
            }
        }
        return Ok(flows);
    }
    bail!("TCP table changed during bounded read")
}

pub fn count_process_tcp_v6_established(pid: u32) -> usize {
    let mut size: u32 = 0;
    unsafe {
        let _ = GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET6.0 as u32,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        );
    }
    if size == 0 {
        return 0;
    }
    for _ in 0..3 {
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            GetExtendedTcpTable(
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut size,
                false,
                AF_INET6.0 as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if rc == 122 {
            continue;
        }
        if rc != 0 {
            return 0;
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID) };
        let count = table.dwNumEntries as usize;
        let rows_ptr = table.table.as_ptr();
        let mut estab = 0usize;
        for i in 0..count {
            let row: MIB_TCP6ROW_OWNER_PID = unsafe { *rows_ptr.add(i) };
            if row.dwOwningPid == pid && row.dwState == MIB_TCP_STATE_ESTAB.0 as u32 {
                estab += 1;
            }
        }
        return estab;
    }
    0
}

pub fn list_process_udp_v4_endpoints(pid: u32) -> Result<Vec<UdpEndpoint>> {
    let mut size: u32 = 0;
    unsafe {
        let _ = GetExtendedUdpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            UDP_TABLE_OWNER_PID,
            0,
        );
    }
    if size == 0 {
        return Ok(Vec::new());
    }
    for _ in 0..3 {
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            GetExtendedUdpTable(
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut size,
                false,
                AF_INET.0 as u32,
                UDP_TABLE_OWNER_PID,
                0,
            )
        };
        if rc == 122 {
            continue;
        }
        if rc != 0 {
            bail!("GetExtendedUdpTable failed: {rc}");
        }
        let table = unsafe { &*(buf.as_ptr() as *const MIB_UDPTABLE_OWNER_PID) };
        let count = table.dwNumEntries as usize;
        let rows_ptr = table.table.as_ptr();
        let mut out = Vec::new();
        for i in 0..count {
            let row: MIB_UDPROW_OWNER_PID = unsafe { *rows_ptr.add(i) };
            if row.dwOwningPid == pid {
                out.push(UdpEndpoint {
                    client_address: ipv4_from_dw(row.dwLocalAddr).to_string(),
                    client_port: ntohs_port(row.dwLocalPort),
                });
            }
        }
        return Ok(out);
    }
    bail!("UDP table changed during bounded read")
}

#[derive(Debug, Clone)]
struct AdapterInfo {
    if_index: u32,
    guid_name: String,
    description: String,
    friendly_name: String,
    if_type: u32,
    tunnel_type: u32,
    phys_addr_len: u32,
    oper_up: bool,
    ipv4_addrs: Vec<Ipv4Addr>,
}

pub fn is_virtual_adapter_name(description: &str, friendly_name: &str) -> bool {
    let combined = format!(
        "{} {}",
        description.to_ascii_lowercase(),
        friendly_name.to_ascii_lowercase()
    );
    const VIRTUAL_TOKENS: &[&str] = &[
        "hyper-v",
        "vethernet",
        "vmware",
        "virtualbox",
        "virtual",
        "tap-windows",
        "tap-",
        "wintun",
        "wireguard",
        "npcap",
        "loopback",
        "tailscale",
        "zerotier",
        "hamachi",
        "radmin",
        "bluetooth",
        "wan miniport",
        "ras async",
        "microsoft wi-fi direct",
        "ndiswan",
        "clash",
        "sing-box",
        "mihomo",
        "uu",
    ];
    VIRTUAL_TOKENS.iter().any(|tok| combined.contains(tok))
}

impl AdapterInfo {
    fn is_hardware_ethernet(&self) -> bool {
        self.oper_up
            && self.if_type == 6
            && self.tunnel_type == 0
            && self.phys_addr_len == 6
            && !is_virtual_adapter_name(&self.description, &self.friendly_name)
    }
}

unsafe fn pwstr_to_string(p: PWSTR) -> String {
    if p.0.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *p.0.add(len) != 0 && len < 1024 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
}

fn list_ipv4_adapters() -> Result<Vec<AdapterInfo>> {
    let mut size: u32 = 65536;
    let mut buf = vec![0u8; size as usize];
    let mut rc = unsafe {
        GetAdaptersAddresses(
            AF_INET.0 as u32,
            GAA_FLAG_INCLUDE_PREFIX,
            None,
            Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
            &mut size,
        )
    };
    if rc == 111 {
        buf.resize(size as usize, 0);
        rc = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                GAA_FLAG_INCLUDE_PREFIX,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            )
        };
    }
    if rc != 0 {
        bail!("GetAdaptersAddresses failed: {rc}");
    }
    let mut out = Vec::new();
    let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !cur.is_null() {
        let a = unsafe { &*cur };
        let if_index = unsafe { a.Anonymous1.Anonymous.IfIndex };
        let guid_name = if !a.AdapterName.0.is_null() {
            unsafe { std::ffi::CStr::from_ptr(a.AdapterName.0 as *const i8) }
                .to_string_lossy()
                .to_string()
        } else {
            String::new()
        };
        let mut ipv4_addrs = Vec::new();
        let mut ua = a.FirstUnicastAddress;
        while !ua.is_null() {
            let u = unsafe { &*ua };
            if !u.Address.lpSockaddr.is_null() {
                let sa = unsafe { &*u.Address.lpSockaddr };
                if sa.sa_family == AF_INET {
                    let sin = unsafe { &*(u.Address.lpSockaddr as *const SOCKADDR_IN) };
                    let raw = unsafe { sin.sin_addr.S_un.S_addr };
                    ipv4_addrs.push(ipv4_from_dw(raw));
                }
            }
            ua = u.Next;
        }
        let description = unsafe { pwstr_to_string(a.Description) };
        let friendly_name = unsafe { pwstr_to_string(a.FriendlyName) };
        out.push(AdapterInfo {
            if_index,
            guid_name,
            description,
            friendly_name,
            if_type: a.IfType,
            tunnel_type: a.TunnelType.0 as u32,
            phys_addr_len: a.PhysicalAddressLength,
            oper_up: a.OperStatus.0 == 1, // IfOperStatusUp
            ipv4_addrs,
        });
        cur = a.Next;
    }
    Ok(out)
}

fn select_interface_for_flow(
    adapters: &[AdapterInfo],
    flow: &TcpFlow,
) -> Result<InterfaceSelectionEntry> {
    let remote: Ipv4Addr = flow.server_address.parse()?;
    if remote.is_loopback() {
        return Ok(InterfaceSelectionEntry {
            interface: r"\Device\NPF_Loopback".into(),
            interface_index: None,
            method: "game-owned-loopback".into(),
            flow: flow.clone(),
        });
    }
    let up: Vec<&AdapterInfo> = adapters.iter().filter(|a| a.oper_up).collect();
    let dst_dw = u32::from_ne_bytes(remote.octets());
    let mut best_if: u32 = 0;
    let route_ok = unsafe { GetBestInterface(dst_dw, &mut best_if) } == 0;

    let mut matched: Vec<&AdapterInfo> = if route_ok {
        up.iter().copied().filter(|a| a.if_index == best_if).collect()
    } else {
        Vec::new()
    };
    let mut method = "bound-flow-route";

    if matched.len() != 1 && flow.client_address != "0.0.0.0" {
        if let Ok(local_ip) = flow.client_address.parse::<Ipv4Addr>() {
            matched = up
                .iter()
                .copied()
                .filter(|a| a.ipv4_addrs.contains(&local_ip))
                .collect();
            method = "unique-local-address";
        }
    }

    // PPPoE fallback: if the route points to a PPP interface (ifType == 23) and there is a
    // unique active physical Ethernet interface (ifType == 6, HardwareInterface), capture PPPoE frames on it.
    let is_ppp_route = route_ok
        && adapters
            .iter()
            .any(|a| a.if_index == best_if && a.if_type == 23);
    if (matched.is_empty() || (matched.len() == 1 && matched[0].if_type == 23)) && is_ppp_route {
        let eths: Vec<&AdapterInfo> = up
            .iter()
            .copied()
            .filter(|a| a.is_hardware_ethernet())
            .collect();
        if eths.len() == 1 {
            matched = eths;
            method = "pppoe-ethernet";
        }
    }

    if matched.len() != 1 {
        bail!("Cannot uniquely select game capture adapter; refusing all-adapter capture");
    }
    let chosen = matched[0];
    let guid = chosen.guid_name.trim_matches(|c| c == '{' || c == '}');
    Ok(InterfaceSelectionEntry {
        interface: format!(r"\Device\NPF_{{{guid}}}"),
        interface_index: Some(chosen.if_index),
        method: method.into(),
        flow: flow.clone(),
    })
}

/// Native Win32 replacement for `p2-discover.ps1`.
pub fn discover_game(
    bound_pid: Option<u32>,
    expected_start_filetime: Option<u64>,
    udp_remote: Option<(&str, u16)>,
) -> DiscoveryStatus {
    let pid = match find_yysls_pid(bound_pid) {
        Ok(Some(p)) => p,
        Ok(None) => return DiscoveryStatus::WaitingGame,
        Err(e) => return DiscoveryStatus::AccessError(e.to_string()),
    };

    let Some(start_ft) = query_process_start_filetime(pid) else {
        return DiscoveryStatus::AccessError("无法读取游戏进程启动时间，可能需要管理员权限".into());
    };
    if let Some(exp) = expected_start_filetime {
        if exp != start_ft {
            return DiscoveryStatus::AccessError("Selected game process changed".into());
        }
    }
    let Some(module_path) = query_process_image_path(pid) else {
        return DiscoveryStatus::AccessError("Game module is inaccessible; administrator launch required".into());
    };
    let image_base = match find_main_module_base(pid) {
        Ok(b) => b,
        Err(e) => return DiscoveryStatus::AccessError(e.to_string()),
    };
    let flows = match list_process_tcp_v4_flows(pid) {
        Ok(f) => f,
        Err(e) => return DiscoveryStatus::AccessError(e.to_string()),
    };
    let udp_endpoints = match list_process_udp_v4_endpoints(pid) {
        Ok(u) => u,
        Err(e) => return DiscoveryStatus::AccessError(e.to_string()),
    };
    let adapters = match list_ipv4_adapters() {
        Ok(a) => a,
        Err(e) => return DiscoveryStatus::AccessError(e.to_string()),
    };

    let mut selection = Vec::new();
    let mut iface_set = HashSet::new();
    let mut interfaces = Vec::new();
    for f in &flows {
        if let Ok(sel) = select_interface_for_flow(&adapters, f) {
            if iface_set.insert(sel.interface.to_ascii_lowercase()) {
                interfaces.push(sel.interface.clone());
            }
            selection.push(sel);
        }
    }

    let mut udp_routes = Vec::new();
    if let Some((remote_ip, remote_port)) = udp_remote {
        if remote_ip.parse::<Ipv4Addr>().is_ok() && remote_port > 0 {
            for ep in &udp_endpoints {
                let synth = TcpFlow {
                    client_address: ep.client_address.clone(),
                    client_port: ep.client_port,
                    server_address: remote_ip.to_string(),
                    server_port: remote_port,
                    loopback: false,
                };
                if let Ok(sel) = select_interface_for_flow(&adapters, &synth) {
                    udp_routes.push(UdpRouteEntry {
                        interface: sel.interface,
                        method: sel.method,
                        endpoint: ep.clone(),
                    });
                }
            }
        }
    }

    let loopback_count = flows.iter().filter(|f| f.loopback).count();
    let ipv6_count = count_process_tcp_v6_established(pid);
    DiscoveryStatus::Running(DiscoveredGame {
        pid,
        process_start_utc: filetime_to_iso_utc(start_ft),
        process_start_filetime: start_ft,
        image_base,
        module_path,
        connection_counts: ConnectionCounts {
            established: flows.len() + ipv6_count,
            ipv4: flows.len(),
            ipv6: ipv6_count,
            loopback: loopback_count,
        },
        flows,
        interfaces,
        interface_selection: selection,
        udp_endpoints,
        udp_routes,
    })
}

/// Passive OS network/process diagnostic snapshot (replacement for `p1-live-session-watch.ps1`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PassiveOsDiagnostics {
    pub kind: &'static str,
    pub at: String,
    pub capture_interface: String,
    pub system_times_100ns: Option<[u64; 3]>,
    pub system_tcp: Option<HashMap<&'static str, u32>>,
    pub self_working_set_bytes: Option<usize>,
    pub game_working_set_bytes: Option<usize>,
    pub self_io_write_bytes: Option<u64>,
    pub scope: &'static str,
}

pub fn collect_passive_os_diagnostics(
    capture_interface: &str,
    game_pid: u32,
) -> PassiveOsDiagnostics {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let system_times_100ns = unsafe {
        if GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_ok() {
            Some([
                filetime_to_u64(idle),
                filetime_to_u64(kernel),
                filetime_to_u64(user),
            ])
        } else {
            None
        }
    };

    let mut tcp_stats = MIB_TCPSTATS_LH::default();
    let system_tcp = unsafe {
        if GetTcpStatistics(&mut tcp_stats) == 0 {
            let mut m = HashMap::new();
            m.insert("sent", tcp_stats.dwOutSegs);
            m.insert("received", tcp_stats.dwInSegs);
            m.insert("resent", tcp_stats.dwRetransSegs);
            Some(m)
        } else {
            None
        }
    };

    let read_ws = |pid: u32| -> (Option<usize>, Option<u64>) {
        let Ok(h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
            return (None, None);
        };
        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let ws = unsafe {
            if GetProcessMemoryInfo(h, &mut pmc, pmc.cb).is_ok() {
                Some(pmc.WorkingSetSize)
            } else {
                None
            }
        };
        let mut io = IO_COUNTERS::default();
        let write_b = unsafe {
            if GetProcessIoCounters(h, &mut io).is_ok() {
                Some(io.WriteTransferCount)
            } else {
                None
            }
        };
        unsafe {
            let _ = CloseHandle(h);
        }
        (ws, write_b)
    };

    let (self_ws, self_io_write) = read_ws(std::process::id());
    let (game_ws, _) = read_ws(game_pid);

    PassiveOsDiagnostics {
        kind: "network-os",
        at: utc_now().to_rfc3339(),
        capture_interface: capture_interface.to_string(),
        system_times_100ns,
        system_tcp,
        self_working_set_bytes: self_ws,
        game_working_set_bytes: game_ws,
        self_io_write_bytes: self_io_write,
        scope: "OS counters include other applications; not game packet loss or RTT",
    }
}

/// Checks if a bound PID + start time + image path + TCP/UDP binding still matches (1 Hz session watch).
pub fn verify_session_binding(
    pid: u32,
    expected_start_ft: u64,
    expected_path: &PathBuf,
    tcp_flow: Option<&TcpFlow>,
    udp_endpoint: Option<&UdpEndpoint>,
) -> bool {
    let Some(start) = query_process_start_filetime(pid) else {
        return false;
    };
    if start != expected_start_ft {
        return false;
    }
    let Some(path) = query_process_image_path(pid) else {
        return false;
    };
    if !path
        .to_string_lossy()
        .eq_ignore_ascii_case(&expected_path.to_string_lossy())
    {
        return false;
    }
    if let Some(ep) = udp_endpoint {
        let Ok(eps) = list_process_udp_v4_endpoints(pid) else {
            return false;
        };
        eps.iter()
            .filter(|e| e.client_address == ep.client_address && e.client_port == ep.client_port)
            .count()
            == 1
    } else if let Some(flow) = tcp_flow {
        let Ok(flows) = list_process_tcp_v4_flows(pid) else {
            return false;
        };
        flows
            .iter()
            .filter(|f| {
                f.client_address == flow.client_address
                    && f.client_port == flow.client_port
                    && f.server_address == flow.server_address
                    && f.server_port == flow.server_port
            })
            .count()
            == 1
    } else {
        false
    }
}

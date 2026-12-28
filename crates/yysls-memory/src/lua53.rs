use std::collections::HashSet;
use std::net::Ipv4Addr;
use thiserror::Error;
use yysls_config::client_build::ClientBuildProfile;

use crate::pe64::{i32_le, u16_le, u32_le, u64_le, MAX_USER_ADDR, MIN_USER_ADDR};

/// Read-only memory source abstraction (enables deterministic unit tests on synthetic memory
/// and live `ReadProcessMemory` on Windows without changing verification logic).
pub trait MemoryReader {
    fn read_bytes(&self, addr: u64, len: usize) -> Option<Vec<u8>>;
}

#[derive(Debug, Error)]
pub enum StateReadError {
    #[error("{message}")]
    ConnectionNotReady { message: String },
    #[error("连接结构校验未通过：{stage}")]
    StructureMismatch { stage: String },
    #[error("{0}")]
    Other(String),
}

impl StateReadError {
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::ConnectionNotReady { .. } => "connection-not-ready",
            Self::StructureMismatch { .. } => "structure-mismatch",
            Self::Other(_) => "read-error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteEndpoint {
    pub address: String,
    pub port: u16,
}

#[derive(Debug, Clone)]
pub struct StateRecovery {
    pub status: &'static str,
    pub transport_protocol: Option<String>,
    pub remote_endpoint: Option<RemoteEndpoint>,
    pub expected_vtable: Option<u64>,
    pub rc4_object: Option<Vec<u8>>,
}

/// Exact Lua 5.3 string hash (from `p2_auto_adapt.py` / `p2_state_reader.py`).
pub fn lua_string_hash(seed: u32, encoded: &[u8]) -> u32 {
    let mut hs = seed ^ (encoded.len() as u32);
    for &c in encoded.iter().rev() {
        let step = (hs << 5).wrapping_add(hs >> 2).wrapping_add(c as u32);
        hs ^= step;
    }
    hs
}

pub fn try_read<R: MemoryReader + ?Sized>(reader: &R, addr: u64, len: usize) -> Option<Vec<u8>> {
    if addr < MIN_USER_ADDR || addr >= MAX_USER_ADDR || len == 0 {
        return None;
    }
    let data = reader.read_bytes(addr, len)?;
    if data.len() != len {
        return None;
    }
    Some(data)
}

pub fn lookup_lua_key<R: MemoryReader + ?Sized>(
    reader: &R,
    seed: u32,
    table_addr: u64,
    key: &str,
) -> Option<(u64, u8)> {
    let encoded = key.as_bytes();
    let h = try_read(reader, table_addr, 40)?;
    if h[8] != 5 && h[8] != 12 {
        return None;
    }
    let (lg, nodes) = if h[8] == 12 {
        let dict_ptr = u64_le(&h, 32);
        let dh = try_read(reader, dict_ptr, 40)?;
        if dh[8] != 26 {
            return None;
        }
        (dh[20], u64_le(&dh, 24))
    } else {
        (h[17], u64_le(&h, 32))
    };

    if lg > 24 || nodes < MIN_USER_ADDR || nodes >= MAX_USER_ADDR {
        return None;
    }

    let count = 1i64 << (lg as u32);
    let hs = lua_string_hash(seed, encoded);
    let mut index = (hs as i64) & (count - 1);
    let mut seen = HashSet::new();

    for _ in 0..64 {
        if index < 0 || index >= count || !seen.insert(index) {
            return None;
        }
        let node = try_read(reader, nodes.checked_add(24 * (index as u64))?, 24)?;
        if node[9] == 0x44 {
            let sp = u64_le(&node, 16);
            if let Some(st) = try_read(reader, sp, 32) {
                if st[8] == 4 && st[17] as usize == encoded.len() {
                    if let Some(sbytes) = try_read(reader, sp + 32, encoded.len()) {
                        if sbytes == encoded {
                            return Some((u64_le(&node, 0), node[8]));
                        }
                    }
                }
            }
        }
        let delta = i32_le(&node, 12);
        if delta == 0 {
            return None;
        }
        index += delta as i64;
    }
    None
}

fn is_nil(val: Option<(u64, u8)>) -> bool {
    match val {
        None => true,
        Some((_, tag)) => tag == 0,
    }
}

pub fn validate_rc4_object_bytes(cipher: &[u8], expected_vtable: u64) -> Result<(), String> {
    if cipher.len() != 1040 {
        return Err(format!("新版客户端 RC4 对象长度异常 ({})", cipher.len()));
    }
    if u64_le(cipher, 0) != expected_vtable {
        return Err("新版客户端 RC4 对象虚表不匹配".into());
    }
    let rc4_i = u32_le(cipher, 8);
    let rc4_j = u32_le(cipher, 12);
    if rc4_i > 255 || rc4_j > 255 {
        return Err(format!("新版客户端 RC4 游标异常 (i={rc4_i}, j={rc4_j})"));
    }
    let mut seen = [false; 256];
    for idx in 0..256 {
        let v = u32_le(cipher, 16 + 4 * idx);
        if v > 255 || seen[v as usize] {
            return Err("新版客户端 RC4 对象 S-box 排列校验失败".into());
        }
        seen[v as usize] = true;
    }
    Ok(())
}

/// Exact port of `p2_state_reader.py::StateReader`.
pub struct StateReader<'a, R: MemoryReader + ?Sized> {
    reader: &'a R,
    base: u64,
    profile: &'a ClientBuildProfile,
    seed: u32,
}

impl<'a, R: MemoryReader + ?Sized> StateReader<'a, R> {
    pub fn new(reader: &'a R, base: u64, profile: &'a ClientBuildProfile) -> Self {
        Self {
            reader,
            base,
            profile,
            seed: 0,
        }
    }

    fn req(cond: bool, stage: impl Into<String>) -> Result<(), StateReadError> {
        if cond {
            Ok(())
        } else {
            Err(StateReadError::StructureMismatch {
                stage: stage.into(),
            })
        }
    }

    fn read_checked(&self, addr: u64, len: usize, stage: &str) -> Result<Vec<u8>, StateReadError> {
        try_read(self.reader, addr, len).ok_or_else(|| StateReadError::StructureMismatch {
            stage: stage.to_string(),
        })
    }

    fn lookup_strict(&self, table: u64, key: &str) -> Result<Option<(u64, u8)>, StateReadError> {
        let encoded = key.as_bytes();
        let h = self.read_checked(table, 40, &format!("table header for {key}"))?;
        Self::req(h[8] == 5 || h[8] == 12, format!("table type for {key}"))?;
        let (lg, nodes) = if h[8] == 12 {
            let dh = self.read_checked(u64_le(&h, 32), 40, &format!("instance dict for {key}"))?;
            Self::req(dh[8] == 26, format!("instance dictionary type for {key}"))?;
            (dh[20], u64_le(&dh, 24))
        } else {
            (h[17], u64_le(&h, 32))
        };
        Self::req(lg <= 24, format!("hash size for {key}"))?;
        let count = 1i64 << (lg as u32);
        let hs = lua_string_hash(self.seed, encoded);
        let mut index = (hs as i64) & (count - 1);
        let mut seen = HashSet::new();
        for _ in 0..64 {
            Self::req(
                index >= 0 && index < count && seen.insert(index),
                format!("hash chain for {key}"),
            )?;
            let node = self.read_checked(
                nodes.wrapping_add(24 * (index as u64)),
                24,
                &format!("hashchain node for {key}"),
            )?;
            if node[9] == 0x44 {
                let sp = u64_le(&node, 16);
                let st = self.read_checked(sp, 32, &format!("string header for {key}"))?;
                if st[8] == 4 && st[17] as usize == encoded.len() {
                    let sb =
                        self.read_checked(sp + 32, encoded.len(), &format!("string eq for {key}"))?;
                    if sb == encoded {
                        return Ok(Some((u64_le(&node, 0), node[8])));
                    }
                }
            }
            let delta = i32_le(&node, 12);
            if delta == 0 {
                return Ok(None);
            }
            index += delta as i64;
        }
        Err(StateReadError::StructureMismatch {
            stage: format!("Exact hashchain bound reached ({key})"),
        })
    }

    fn short_string(
        &self,
        val: Option<(u64, u8)>,
        limit: usize,
        purpose: &str,
    ) -> Result<Option<String>, StateReadError> {
        let Some((ptr, tag)) = val else {
            return Ok(None);
        };
        if tag == 0 || tag != 0x44 {
            return Ok(None);
        }
        let h = self.read_checked(ptr, 32, &format!("{purpose} string header"))?;
        let len = h[17] as usize;
        Self::req(h[8] == 4 && len > 0 && len <= limit, format!("{purpose} string length"))?;
        let raw = self.read_checked(ptr + 32, len, &format!("{purpose} value"))?;
        let s = String::from_utf8(raw).map_err(|_| StateReadError::StructureMismatch {
            stage: format!("{purpose} ascii"),
        })?;
        Ok(Some(s))
    }

    pub fn recover(&mut self, check_connection: bool) -> Result<StateRecovery, StateReadError> {
        for guard in &self.profile.code_guards {
            let expected = hex::decode(&guard.bytes).map_err(|_| {
                StateReadError::StructureMismatch {
                    stage: format!("bad guard hex {}", guard.purpose),
                }
            })?;
            let rva = yysls_config::crypto::parse_hex_rva(&guard.rva).map_err(|_| {
                StateReadError::StructureMismatch {
                    stage: format!("bad guard rva {}", guard.purpose),
                }
            })?;
            let actual = self.read_checked(self.base + rva, expected.len(), &guard.purpose)?;
            Self::req(actual == expected, format!("build code: {}", guard.purpose))?;
        }

        let lua_root_rva = self
            .profile
            .state_offsets
            .lua_root_rva_u64()
            .map_err(|e| StateReadError::Other(e.to_string()))?;
        let wrapper_vt_rva = self
            .profile
            .state_offsets
            .wrapper_vtable_rva_u64()
            .map_err(|e| StateReadError::Other(e.to_string()))?;
        let rc4_vt_rva = self
            .profile
            .state_offsets
            .rc4_vtable_rva_u64()
            .map_err(|e| StateReadError::Other(e.to_string()))?;

        let root = self.read_checked(self.base + lua_root_rva, 16, "lua root")?;
        let state = self.read_checked(u64_le(&root, 8), 64, "lua state header")?;
        let g = self.read_checked(u64_le(&state, 32), 112, "global_State")?;
        self.seed = u32_le(&g, 96);
        let registry = u64_le(&g, 64);
        Self::req(g[72] == 0x45, "registry type")?;
        let h = self.read_checked(registry, 40, "registry header")?;
        Self::req(h[8] == 5 && u32_le(&h, 20) >= 2, "registry globals array")?;
        let gv = self.read_checked(u64_le(&h, 24) + 16, 16, "globals TValue")?;
        Self::req(gv[8] == 0x45, "globals type")?;

        let mut game = self.lookup_strict(u64_le(&gv, 0), "G")?;
        if is_nil(game) {
            let loaded = self.lookup_strict(registry, "_LOADED")?;
            Self::req(
                !is_nil(loaded) && loaded.unwrap().1 == 0x45,
                "loaded modules type",
            )?;
            game = self.lookup_strict(loaded.unwrap().0, "hexm.client.G")?;
        }
        Self::req(!is_nil(game) && game.unwrap().1 == 0x45, "G type")?;
        let net = self.lookup_strict(game.unwrap().0, "net")?;
        Self::req(
            !is_nil(net) && matches!(net.unwrap().1, 0x45 | 0x4C),
            "G.net type",
        )?;
        let net_ptr = net.unwrap().0;

        let protocol = self.short_string(
            self.lookup_strict(net_ptr, "cur_protocol")?,
            16,
            "current transport protocol",
        )?;
        let transport_protocol = match protocol.as_deref() {
            Some("TCP") => Some("TCP".to_string()),
            Some("KCP") => Some("KCP".to_string()),
            None => None,
            _ => {
                return Err(StateReadError::StructureMismatch {
                    stage: "unsupported transport protocol".into(),
                })
            }
        };

        let asio = self.lookup_strict(net_ptr, "_asio_gate_client")?;
        if is_nil(asio) {
            return Err(StateReadError::ConnectionNotReady {
                message: "角色连接尚未建立；请进入角色，正在切换或重连时会自动等待".into(),
            });
        }
        let (asio_ptr, asio_tag) = asio.unwrap();
        Self::req(
            asio_tag == 0x4C,
            format!("G.net._asio_gate_client type (tag=0x{asio_tag:x})"),
        )?;

        let mut native_type: u16 = 19;
        if let Some(rule) = &self.profile.rpc_handler_type {
            native_type = rule.expected;
            let rva = rule
                .registered_rva_u64()
                .map_err(|_| StateReadError::StructureMismatch {
                    stage: "registered rpc_handler RVA".into(),
                })?;
            let reg_bytes = self.read_checked(self.base + rva, 2, "registered rpc_handler type")?;
            let registered = u16_le(&reg_bytes, 0);
            Self::req(registered == native_type, "Registered rpc_handler type mismatch")?;
        }
        Self::req(native_type > 0, "profile rpc_handler type")?;

        let obj = self.read_checked(asio_ptr, 80, "asio engineobject")?;
        Self::req(
            obj[8] == 12 && u64_le(&obj, 48) >= 16 && u16_le(&obj, 64) == native_type,
            format!("rpc_handler type{native_type}"),
        )?;

        let mut remote_endpoint = None;
        if transport_protocol.as_deref() == Some("KCP") {
            let ip = self.short_string(self.lookup_strict(asio_ptr, "ip")?, 64, "KCP remote IP")?;
            let port_val = self.lookup_strict(asio_ptr, "port")?;
            let ip_str = ip.ok_or_else(|| StateReadError::StructureMismatch {
                stage: "KCP remote endpoint".into(),
            })?;
            let (port_raw, port_tag) = port_val.ok_or_else(|| StateReadError::StructureMismatch {
                stage: "KCP remote endpoint".into(),
            })?;
            Self::req(
                port_tag == 3 && port_raw > 0 && port_raw < 65536,
                "KCP remote endpoint",
            )?;
            let _parsed_v4: Ipv4Addr =
                ip_str
                    .parse()
                    .map_err(|_| StateReadError::StructureMismatch {
                        stage: "KCP IPv4 endpoint".into(),
                    })?;
            remote_endpoint = Some(RemoteEndpoint {
                address: ip_str,
                port: port_raw as u16,
            });
        }

        if check_connection {
            return Ok(StateRecovery {
                status: "connection-ready",
                transport_protocol,
                remote_endpoint,
                expected_vtable: None,
                rc4_object: None,
            });
        }

        let handler = self.read_checked(u64_le(&obj, 72), 32, "rpc_handler impl")?;
        let conn_impl = self.read_checked(u64_le(&handler, 8), 144, "conn_impl")?;
        let trans = self.read_checked(u64_le(&conn_impl, 80), 48, "transform")?;
        let wrapper = self.read_checked(u64_le(&trans, 16), 16, "inbound wrapper")?;
        Self::req(
            u64_le(&wrapper, 0) == self.base + wrapper_vt_rva,
            "inbound wrapper vtable",
        )?;
        let cipher = self.read_checked(u64_le(&wrapper, 8), 1040, "inbound RC4 object")?;
        let expected_vtable = self.base + rc4_vt_rva;
        validate_rc4_object_bytes(&cipher, expected_vtable).map_err(|stage| {
            StateReadError::StructureMismatch { stage }
        })?;

        Ok(StateRecovery {
            status: "snapshot-ready",
            transport_protocol,
            remote_endpoint,
            expected_vtable: Some(expected_vtable),
            rc4_object: Some(cipher),
        })
    }
}

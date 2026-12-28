use std::collections::HashSet;
use yysls_config::client_build::{ClientBuildProfile, RpcHandlerType, StateOffsets};
use yysls_config::crypto::is_sha256_hex;

use crate::lua53::{lookup_lua_key, try_read, validate_rc4_object_bytes, MemoryReader};
use crate::pe64::{
    is_heap_ptr, spiral_page_rvas, u16_le, u32_le, u64_le, PeSection, PeSectionLayout,
    MAX_USER_ADDR, MIN_USER_ADDR, PAGE_SIZE,
};

pub const DEFAULT_LUA_ROOT_DATA_HINT: u64 = 0x00C9_0EF8;
pub const DEFAULT_RPC_TYPE_RDATA_HINT: u64 = 0x005E_C654;
pub const FAST_PASS_RADIUS: u64 = 4 * 1024 * 1024;

const FULL_RPC_ANCHOR_SUFFIX: &[u8] =
    b"dispatch_rpc\0\0\0\0getpeername\0\0\0\0\0enable_compressor";
const SHORT_RPC_ANCHOR_SUFFIX: &[u8] = b"dispatch_rpc\0";

#[derive(Debug, Clone)]
pub enum AutoAdaptOutcome {
    Adapted(ClientBuildProfile),
    WaitingCharacter { lua_root_rva: u64 },
    NotReady { reason: String },
    Failed { reason: String },
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub fn verify_lua_state_candidate<R: MemoryReader + ?Sized>(
    reader: &R,
    state_ptr: u64,
    image_base: u64,
    image_size: u64,
) -> Option<(u32, u64)> {
    let state = try_read(reader, state_ptr, 64)?;
    let g_ptr = u64_le(&state, 32);
    if g_ptr == state_ptr || !is_heap_ptr(g_ptr, image_base, image_size) {
        return None;
    }
    let g = try_read(reader, g_ptr, 112)?;
    if g[72] != 0x45 {
        return None;
    }
    let seed = u32_le(&g, 96);
    let registry = u64_le(&g, 64);
    if !is_heap_ptr(registry, image_base, image_size) {
        return None;
    }
    let reg_hdr = try_read(reader, registry, 40)?;
    if reg_hdr[8] != 5 || u32_le(&reg_hdr, 20) < 2 {
        return None;
    }
    let arr_ptr = u64_le(&reg_hdr, 24);
    if !is_heap_ptr(arr_ptr, image_base, image_size) {
        return None;
    }
    let gv = try_read(reader, arr_ptr + 16, 16)?;
    if gv[8] != 0x45 {
        return None;
    }
    let globals_ptr = u64_le(&gv, 0);
    if !is_heap_ptr(globals_ptr, image_base, image_size) {
        return None;
    }

    let mut game = lookup_lua_key(reader, seed, globals_ptr, "G");
    if game.is_none() || game.unwrap().1 == 0 {
        let loaded = lookup_lua_key(reader, seed, registry, "_LOADED")?;
        if loaded.1 != 0x45 {
            return None;
        }
        game = lookup_lua_key(reader, seed, loaded.0, "hexm.client.G");
    }
    let (game_ptr, game_tag) = game?;
    if game_tag != 0x45 {
        return None;
    }
    let (net_ptr, net_tag) = lookup_lua_key(reader, seed, game_ptr, "net")?;
    if net_tag != 0x45 && net_tag != 0x4C {
        return None;
    }
    Some((seed, net_ptr))
}

pub fn find_rpc_handler_type_in_rdata<R: MemoryReader + ?Sized>(
    reader: &R,
    image_base: u64,
    rdata: PeSection,
    expected_type: u16,
) -> Option<u64> {
    let prefix = (expected_type as u32).to_le_bytes();
    let mut full_anchor = Vec::with_capacity(4 + FULL_RPC_ANCHOR_SUFFIX.len());
    full_anchor.extend_from_slice(&prefix);
    full_anchor.extend_from_slice(FULL_RPC_ANCHOR_SUFFIX);

    let mut short_anchor = Vec::with_capacity(4 + SHORT_RPC_ANCHOR_SUFFIX.len());
    short_anchor.extend_from_slice(&prefix);
    short_anchor.extend_from_slice(SHORT_RPC_ANCHOR_SUFFIX);

    let pages = spiral_page_rvas(rdata, DEFAULT_RPC_TYPE_RDATA_HINT, None);
    let mut short_fallback = None;

    for page_rva in pages {
        let addr = image_base + page_rva;
        let buf = try_read(reader, addr, (PAGE_SIZE as usize) + 64)
            .or_else(|| try_read(reader, addr, PAGE_SIZE as usize));
        let Some(buf) = buf else { continue };
        if let Some(pos) = find_subslice(&buf, &full_anchor) {
            let rva = page_rva + pos as u64;
            if rdata.contains_rva(rva) {
                return Some(rva);
            }
        }
        if short_fallback.is_none() {
            if let Some(pos) = find_subslice(&buf, &short_anchor) {
                let rva = page_rva + pos as u64;
                if rdata.contains_rva(rva) {
                    short_fallback = Some(rva);
                }
            }
        }
    }
    short_fallback
}

/// Exact port of `p2_auto_adapt.py::auto_adapt_from_reader`.
pub fn auto_adapt_from_reader<R: MemoryReader + ?Sized>(
    reader: &R,
    image_base: u64,
    image_sha256: &str,
    layout: PeSectionLayout,
) -> AutoAdaptOutcome {
    if !is_sha256_hex(image_sha256) {
        return AutoAdaptOutcome::Failed {
            reason: "客户端 SHA-256 指纹格式无效".into(),
        };
    }
    if image_base < MIN_USER_ADDR || image_base >= MAX_USER_ADDR {
        return AutoAdaptOutcome::Failed {
            reason: "客户端模块基址无效".into(),
        };
    }

    let image_end = image_base + layout.image_size;
    let rdata_start_va = image_base + layout.rdata.va;
    let rdata_end_va = rdata_start_va + layout.rdata.vsize;
    let data_min_state_rva = layout.data.va + 8;
    let data_end_rva = layout.data.va + layout.data.vsize;

    let mut found_lua: Option<(u64, u32, u64)> = None;
    let mut checked_rvas = HashSet::new();
    let mut failed_states = HashSet::new();

    for pass_idx in [0u8, 1u8] {
        let pages = spiral_page_rvas(
            layout.data,
            DEFAULT_LUA_ROOT_DATA_HINT,
            if pass_idx == 0 {
                Some(FAST_PASS_RADIUS)
            } else {
                None
            },
        );
        for page_rva in pages {
            let Some(page) = try_read(reader, image_base + page_rva, PAGE_SIZE as usize) else {
                continue;
            };
            for idx in 0..512usize {
                let state_ptr = u64_le(&page, idx * 8);
                if state_ptr < MIN_USER_ADDR
                    || state_ptr >= MAX_USER_ADDR
                    || (state_ptr & 7) != 0
                    || (state_ptr >= image_base && state_ptr < image_end)
                {
                    continue;
                }
                let state_rva = page_rva + (idx as u64) * 8;
                if state_rva < data_min_state_rva || state_rva >= data_end_rva {
                    continue;
                }
                if !checked_rvas.insert(state_rva) {
                    continue;
                }
                if pass_idx == 0 && idx >= 1 {
                    let prev_qword = u64_le(&page, (idx - 1) * 8);
                    let looks_like_root = prev_qword == 0
                        || ((prev_qword & 7) == 0
                            && prev_qword >= rdata_start_va
                            && prev_qword < rdata_end_va);
                    if !looks_like_root {
                        continue;
                    }
                }
                if failed_states.contains(&state_ptr) {
                    continue;
                }
                if let Some((seed, net_ptr)) =
                    verify_lua_state_candidate(reader, state_ptr, image_base, layout.image_size)
                {
                    found_lua = Some((state_rva - 8, seed, net_ptr));
                    break;
                }
                failed_states.insert(state_ptr);
            }
            if found_lua.is_some() {
                break;
            }
        }
        if found_lua.is_some() {
            break;
        }
    }

    let Some((lua_root_rva, seed, net_ptr)) = found_lua else {
        return AutoAdaptOutcome::NotReady {
            reason: "未在游戏数据段中定位到已初始化的 Lua 根节点（等待游戏加载完成）".into(),
        };
    };

    let asio = lookup_lua_key(reader, seed, net_ptr, "_asio_gate_client");
    if asio.is_none() || asio.unwrap().1 == 0 {
        return AutoAdaptOutcome::WaitingCharacter { lua_root_rva };
    }
    let (asio_ptr, asio_tag) = asio.unwrap();
    if asio_tag != 0x4C {
        return AutoAdaptOutcome::Failed {
            reason: format!("新版客户端 _asio_gate_client 类型异常 (tag=0x{asio_tag:x})"),
        };
    }

    let Some(obj) = try_read(reader, asio_ptr, 80) else {
        return AutoAdaptOutcome::Failed {
            reason: "新版客户端读取 _asio_gate_client native header 失败".into(),
        };
    };
    if obj[8] != 12 || u64_le(&obj, 48) < 16 {
        return AutoAdaptOutcome::Failed {
            reason: "新版客户端 _asio_gate_client 实例布局不符".into(),
        };
    }
    let native_type = u16_le(&obj, 64);
    if native_type == 0 || native_type >= 1024 {
        return AutoAdaptOutcome::Failed {
            reason: format!("新版客户端 rpc_handler native_type 异常 ({native_type})"),
        };
    }

    let Some(handler) = try_read(reader, u64_le(&obj, 72), 32) else {
        return AutoAdaptOutcome::Failed {
            reason: "新版客户端读取 rpc_handler impl 失败".into(),
        };
    };
    let Some(conn_impl) = try_read(reader, u64_le(&handler, 8), 144) else {
        return AutoAdaptOutcome::Failed {
            reason: "新版客户端读取 conn_impl 失败".into(),
        };
    };
    let Some(transform) = try_read(reader, u64_le(&conn_impl, 80), 48) else {
        return AutoAdaptOutcome::Failed {
            reason: "新版客户端读取 transform 失败".into(),
        };
    };
    let Some(wrapper) = try_read(reader, u64_le(&transform, 16), 16) else {
        return AutoAdaptOutcome::Failed {
            reason: "新版客户端读取 inbound wrapper 失败".into(),
        };
    };

    let wrapper_vt_va = u64_le(&wrapper, 0);
    if (wrapper_vt_va & 7) != 0 || wrapper_vt_va < rdata_start_va || wrapper_vt_va >= rdata_end_va {
        return AutoAdaptOutcome::Failed {
            reason: format!(
                "新版客户端 wrapper vtable 不在 .rdata 范围内 (0x{wrapper_vt_va:x})"
            ),
        };
    }
    let wrapper_vtable_rva = wrapper_vt_va - image_base;

    let Some(cipher) = try_read(reader, u64_le(&wrapper, 8), 1040) else {
        return AutoAdaptOutcome::Failed {
            reason: "新版客户端读取 inbound RC4 object 失败".into(),
        };
    };
    let rc4_vt_va = u64_le(&cipher, 0);
    if (rc4_vt_va & 7) != 0 || rc4_vt_va < rdata_start_va || rc4_vt_va >= rdata_end_va {
        return AutoAdaptOutcome::Failed {
            reason: format!("新版客户端 RC4 vtable 不在 .rdata 范围内 (0x{rc4_vt_va:x})"),
        };
    }
    let rc4_vtable_rva = rc4_vt_va - image_base;

    if let Err(reason) = validate_rc4_object_bytes(&cipher, rc4_vt_va) {
        return AutoAdaptOutcome::Failed { reason };
    }

    let rpc_rva = find_rpc_handler_type_in_rdata(reader, image_base, layout.rdata, native_type);
    if native_type != 19 && rpc_rva.is_none() {
        return AutoAdaptOutcome::Failed {
            reason: format!(
                "新版客户端未能定位 rpcHandlerType({native_type}) 的 .rdata 注册表位置"
            ),
        };
    }

    for (name, rva) in [
        ("luaRootRva", lua_root_rva),
        ("wrapperVtableRva", wrapper_vtable_rva),
        ("rc4VtableRva", rc4_vtable_rva),
    ] {
        if rva < PAGE_SIZE || rva > 0xFFFF_FFFF {
            return AutoAdaptOutcome::Failed {
                reason: format!("新版客户端 {name} 超出范围 (0x{rva:x})"),
            };
        }
    }

    let rpc_handler_type = match rpc_rva {
        Some(rva) => {
            if rva < PAGE_SIZE || rva > 0xFFFF_FFFF {
                return AutoAdaptOutcome::Failed {
                    reason: format!("新版客户端 registeredRva 超出范围 (0x{rva:x})"),
                };
            }
            Some(RpcHandlerType {
                registered_rva: format!("0x{rva:x}"),
                expected: native_type,
            })
        }
        None => None,
    };

    AutoAdaptOutcome::Adapted(ClientBuildProfile {
        id: format!("local-auto-{}", &image_sha256[..8]),
        image_sha256: image_sha256.to_string(),
        build: None,
        state_offsets: StateOffsets {
            lua_root_rva: format!("0x{lua_root_rva:x}"),
            wrapper_vtable_rva: format!("0x{wrapper_vtable_rva:x}"),
            rc4_vtable_rva: format!("0x{rc4_vtable_rva:x}"),
        },
        code_guards: Vec::new(),
        rpc_handler_type,
    })
}

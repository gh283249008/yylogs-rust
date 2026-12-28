pub mod auto_adapt;
pub mod game_data;
pub mod local_cache;
pub mod lua53;
pub mod pe64;
pub mod win_process;

#[cfg(test)]
mod tests {
    use crate::auto_adapt::{auto_adapt_from_reader, AutoAdaptOutcome};
    use crate::lua53::{lua_string_hash, MemoryReader, StateReader};
    use crate::pe64::{PeSection, PeSectionLayout};
    use std::collections::HashMap;

    struct MockMemory {
        mem: HashMap<u64, u8>,
    }

    impl MockMemory {
        fn new() -> Self {
            Self {
                mem: HashMap::new(),
            }
        }
        fn write_bytes(&mut self, addr: u64, data: &[u8]) {
            for (i, &b) in data.iter().enumerate() {
                self.mem.insert(addr + i as u64, b);
            }
        }
        fn write_u16(&mut self, addr: u64, v: u16) {
            self.write_bytes(addr, &v.to_le_bytes());
        }
        fn write_u32(&mut self, addr: u64, v: u32) {
            self.write_bytes(addr, &v.to_le_bytes());
        }
        fn write_u64(&mut self, addr: u64, v: u64) {
            self.write_bytes(addr, &v.to_le_bytes());
        }
        fn write_lua_string(&mut self, addr: u64, s: &str) {
            self.write_bytes(addr, &[0u8; 32]);
            self.mem.insert(addr + 8, 4);
            self.mem.insert(addr + 17, s.len() as u8);
            self.write_bytes(addr + 32, s.as_bytes());
        }
        fn write_lua_table(
            &mut self,
            addr: u64,
            nodes_addr: u64,
            seed: u32,
            entries: &[(&str, u64, u8)],
            str_base: &mut u64,
        ) {
            self.write_bytes(addr, &[0u8; 40]);
            self.mem.insert(addr + 8, 5);
            self.mem.insert(addr + 17, 4); // 16 slots
            self.write_u64(addr + 32, nodes_addr);
            self.write_bytes(nodes_addr, &vec![0u8; 16 * 24]);
            for &(k, val_ptr, val_tag) in entries {
                let h = (lua_string_hash(seed, k.as_bytes()) & 15) as u64;
                let n = nodes_addr + h * 24;
                let sp = *str_base;
                *str_base += 64;
                self.write_lua_string(sp, k);
                self.write_u64(n, val_ptr);
                self.mem.insert(n + 8, val_tag);
                self.mem.insert(n + 9, 0x44);
                self.write_u64(n + 16, sp);
            }
        }
    }

    impl MemoryReader for MockMemory {
        fn read_bytes(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                out.push(*self.mem.get(&(addr + i as u64))?);
            }
            Some(out)
        }
    }

    #[test]
    fn synthetic_auto_adapt_and_state_reader_roundtrip() {
        let image_base = 0x1_4000_0000u64;
        let layout = PeSectionLayout {
            image_size: 0x0900_0000,
            rdata: PeSection {
                va: 0x0500_0000,
                vsize: 0x0100_0000,
            },
            data: PeSection {
                va: 0x0700_0000,
                vsize: 0x0180_0000,
            },
        };
        let seed = 0x1234_5678u32;
        let mut m = MockMemory::new();
        let mut str_base = 0x2_0000_0000u64;

        let lua_root_rva = layout.data.va + 0x00C9_0EF8;
        let page_rva = lua_root_rva & !4095;
        m.write_bytes(image_base + page_rva, &[0u8; 4096]);
        let state_ptr = 0x2_1000_0000u64;
        m.write_u64(image_base + lua_root_rva, image_base + layout.rdata.va + 0x100);
        m.write_u64(image_base + lua_root_rva + 8, state_ptr);

        let g_ptr = 0x2_1000_1000u64;
        m.write_bytes(state_ptr, &[0u8; 64]);
        m.write_u64(state_ptr + 32, g_ptr);

        let registry = 0x2_1000_2000u64;
        m.write_bytes(g_ptr, &[0u8; 112]);
        m.write_u64(g_ptr + 64, registry);
        m.mem.insert(g_ptr + 72, 0x45);
        m.write_u32(g_ptr + 96, seed);

        let arr_ptr = 0x2_1000_3000u64;
        let globals_ptr = 0x2_1000_4000u64;
        m.write_bytes(registry, &[0u8; 40]);
        m.mem.insert(registry + 8, 5);
        m.write_u32(registry + 20, 4);
        m.write_u64(registry + 24, arr_ptr);
        m.write_bytes(arr_ptr + 16, &[0u8; 16]);
        m.write_u64(arr_ptr + 16, globals_ptr);
        m.mem.insert(arr_ptr + 24, 0x45);

        let game_tbl = 0x2_1000_5000u64;
        let net_tbl = 0x2_1000_6000u64;
        let asio_obj = 0x2_1000_7000u64;
        let cur_proto_str = 0x2_1000_7500u64;
        m.write_lua_string(cur_proto_str, "TCP");
        m.write_lua_table(globals_ptr, 0x2_1001_0000, seed, &[("G", game_tbl, 0x45)], &mut str_base);
        m.write_lua_table(game_tbl, 0x2_1002_0000, seed, &[("net", net_tbl, 0x45)], &mut str_base);
        m.write_lua_table(
            net_tbl,
            0x2_1003_0000,
            seed,
            &[
                ("_asio_gate_client", asio_obj, 0x4C),
                ("cur_protocol", cur_proto_str, 0x44),
            ],
            &mut str_base,
        );

        let handler_ptr = 0x2_1000_8000u64;
        let impl_ptr = 0x2_1000_9000u64;
        let trans_ptr = 0x2_1000_A000u64;
        let wrapper_ptr = 0x2_1000_B000u64;
        let cipher_ptr = 0x2_1000_C000u64;
        let wrapper_vt = image_base + layout.rdata.va + 0x2000;
        let rc4_vt = image_base + layout.rdata.va + 0x3000;

        m.write_bytes(asio_obj, &[0u8; 80]);
        m.mem.insert(asio_obj + 8, 12);
        m.write_u64(asio_obj + 48, 32);
        m.write_u16(asio_obj + 64, 21); // native_type = 21
        m.write_u64(asio_obj + 72, handler_ptr);

        m.write_bytes(handler_ptr, &[0u8; 32]);
        m.write_u64(handler_ptr + 8, impl_ptr);
        m.write_bytes(impl_ptr, &[0u8; 144]);
        m.write_u64(impl_ptr + 80, trans_ptr);
        m.write_bytes(trans_ptr, &[0u8; 48]);
        m.write_u64(trans_ptr + 16, wrapper_ptr);
        m.write_u64(wrapper_ptr, wrapper_vt);
        m.write_u64(wrapper_ptr + 8, cipher_ptr);

        m.write_bytes(cipher_ptr, &[0u8; 1040]);
        m.write_u64(cipher_ptr, rc4_vt);
        m.write_u32(cipher_ptr + 8, 7);
        m.write_u32(cipher_ptr + 12, 42);
        for i in 0..256u32 {
            m.write_u32(cipher_ptr + 16 + (i as u64) * 4, (i + 13) & 255);
        }

        // Write .rdata rpcHandlerType anchor
        let rpc_page = layout.rdata.va + 0x005E_C000;
        m.write_bytes(image_base + rpc_page, &[0u8; 4096 + 64]);
        let anchor_rva = rpc_page + 0x654;
        m.write_u32(image_base + anchor_rva, 21);
        m.write_bytes(
            image_base + anchor_rva + 4,
            b"dispatch_rpc\0\0\0\0getpeername\0\0\0\0\0enable_compressor",
        );

        let sha = "a".repeat(64);
        let outcome = auto_adapt_from_reader(&m, image_base, &sha, layout);
        let profile = match outcome {
            AutoAdaptOutcome::Adapted(p) => p,
            other => panic!("expected Adapted, got {other:?}"),
        };
        assert_eq!(profile.rpc_handler_type.as_ref().unwrap().expected, 21);

        // Verify round-trip with strict StateReader!
        let mut sr = StateReader::new(&m, image_base, &profile);
        let rec = sr.recover(false).expect("StateReader recovery");
        assert_eq!(rec.status, "snapshot-ready");
        assert_eq!(rec.transport_protocol.as_deref(), Some("TCP"));
        assert_eq!(rec.rc4_object.as_ref().unwrap().len(), 1040);
    }

    #[test]
    fn hardware_ethernet_filter_excludes_virtual_adapters() {
        use crate::win_process::is_virtual_adapter_name;
        assert!(!is_virtual_adapter_name(
            "Intel(R) Ethernet Controller (3) I225-V",
            "以太网"
        ));
        assert!(!is_virtual_adapter_name(
            "Realtek PCIe 2.5GbE Family Controller",
            "Ethernet"
        ));
        assert!(is_virtual_adapter_name(
            "Hyper-V Virtual Ethernet Adapter",
            "vEthernet (WSL)"
        ));
        assert!(is_virtual_adapter_name(
            "VMware Virtual Ethernet Adapter for VMnet8",
            "VMware Network Adapter VMnet8"
        ));
        assert!(is_virtual_adapter_name(
            "Wintun Userspace Tunnel",
            "Clash"
        ));
    }
}

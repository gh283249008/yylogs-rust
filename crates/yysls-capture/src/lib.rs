pub mod align_late;
pub mod block_stream;
pub mod candidates;
pub mod kcp_stream;
pub mod npcap;
pub mod ordered_cipher;
pub mod rc4;

#[cfg(test)]
mod tests {
    use crate::align_late::{align_late_state, AlignmentSearchBounds};
    use crate::block_stream::{normalize_rpc_blocks, BlockStream};
    use crate::candidates::{build_candidates, CandidateSelector, ConnectionCandidate};
    use crate::kcp_stream::{
        assemble_kcp_packets, parse_segments, parse_udp_tsv_row, unwrap_datagram, KcpEndpoint,
        KcpEnvelope, KcpStream,
    };
    use crate::npcap::{
        decode_link_frame, extract_npcap_installer_url, parse_tcp_tsv_row, ParsedTransportPacket,
        DLT_EN10MB, DLT_NULL,
    };
    use crate::ordered_cipher::{
        CipherPacket, OrderedCipher, OrderedCipherOptions, OrderedEvent,
    };
    use crate::rc4::{Rc4State, DEFAULT_RC4_VTABLE};
    use std::path::PathBuf;
    use yysls_memory::win_process::{
        ConnectionCounts, DiscoveredGame, InterfaceSelectionEntry, TcpFlow, UdpEndpoint,
        UdpRouteEntry,
    };

    #[test]
    fn rc4_step_backstep_rewind_roundtrip() {
        let mut s = Rc4State::from_key(b"yysls-test-key").unwrap();
        let start = s.clone();
        let plain = b"hello world 1234567890 rpc frame!";
        let cipher = s.crypt(plain);
        let after = s.clone();
        let dec = s.decrypt_preceding(&cipher);
        assert_eq!(dec, plain);
        assert_eq!(s, start);

        let mut rew = after.clone();
        rew.rewind(plain.len());
        assert_eq!(rew, start);
    }

    #[test]
    fn rc4_from_native_object_0x410() {
        let mut buf = vec![0u8; 0x410];
        buf[0..8].copy_from_slice(&DEFAULT_RC4_VTABLE.to_le_bytes());
        buf[8..12].copy_from_slice(&12u32.to_le_bytes());
        buf[12..16].copy_from_slice(&34u32.to_le_bytes());
        for i in 0..256u32 {
            let v = (i + 7) & 255;
            buf[16 + (i as usize) * 4..20 + (i as usize) * 4].copy_from_slice(&v.to_le_bytes());
        }
        let s = Rc4State::from_native_object(&buf, Some(DEFAULT_RC4_VTABLE)).unwrap();
        assert_eq!(s.i, 12);
        assert_eq!(s.j, 34);
        assert_eq!(s.s[0], 7);
    }

    #[test]
    fn ordered_cipher_gap_recovery_and_block_stream() {
        let key_state = Rc4State::from_key(b"ordered-stream-key").unwrap();
        // Build 4 uncompressed RPC frames
        let mut plain_stream = Vec::new();
        for m in 0..4u16 {
            let body = vec![(m & 0xff) as u8, (m >> 8) as u8, 0x0a, 0x01, 0x42];
            plain_stream.extend_from_slice(&(body.len() as u32).to_le_bytes());
            plain_stream.extend_from_slice(&body);
        }
        let mut enc_state = key_state.clone();
        let cipher = enc_state.crypt(&plain_stream);

        let mut oc = OrderedCipher::new(key_state, 1000, OrderedCipherOptions::default()).unwrap();
        let mut bs = BlockStream::new();

        // Deliver out-of-order + overlapping duplicate
        oc.push(
            CipherPacket {
                seq: 1010,
                data: cipher[10..].to_vec(),
                frame: 2,
                observed_at: "2026-12-28T00:00:02Z".into(),
            },
            2000,
        )
        .unwrap();
        oc.push(
            CipherPacket {
                seq: 1000,
                data: cipher[0..14].to_vec(),
                frame: 1,
                observed_at: "2026-12-28T00:00:01Z".into(),
            },
            2001,
        )
        .unwrap();
        let events = oc.start(2002).unwrap();
        assert_eq!(oc.overlaps, 4);

        let mut total_blocks = 0usize;
        for ev in events {
            if let OrderedEvent::Bytes(b, meta) = ev {
                let (emitted, _) = bs.push(&b, meta).unwrap();
                total_blocks += emitted.len();
            }
        }
        assert_eq!(total_blocks, 4);
        assert!(bs.aligned);
    }

    #[test]
    fn late_rc4_alignment_finds_unique_cursor() {
        let mut s = Rc4State::from_key(b"midstream-align-test").unwrap();
        let mut plain = vec![0xde, 0xad, 0xbe, 0xef]; // 4-byte discarded prefix
        for m in 1..=8u16 {
            let body = vec![m as u8, 0, 0x08, 0x01, 0x10, 0x02];
            plain.extend_from_slice(&(body.len() as u32).to_le_bytes());
            plain.extend_from_slice(&body);
        }
        let mut enc = s.clone();
        let cipher = enc.crypt(&plain);
        // Take RC4 snapshot at cursor = 25 bytes into the ciphertext
        s.advance(25);
        let snapshot = s;

        let bounds = AlignmentSearchBounds {
            min_cursor: 10,
            max_cursor: 40,
            max_prefix: 16,
            min_records: 6,
            ..Default::default()
        };
        let outcome = align_late_state(&snapshot, &cipher, &bounds, |bodies| bodies.len() == 8).unwrap();
        assert!(outcome.unique);
        let anchor = outcome.anchor.unwrap();
        assert_eq!(anchor.cursor_at_snapshot, 25);
        assert_eq!(anchor.discarded_prefix_bytes, 4);
        assert!(anchor.round_trip);
    }

    #[test]
    fn kcp_unwrap_and_reassembly_roundtrip() {
        // Build uu-ipv4 relay datagram with 2 KCP PUSH segments
        let mut pkt = vec![0u8; 10];
        pkt[4..8].copy_from_slice(&[1, 2, 3, 4]);
        pkt[8..10].copy_from_slice(&9001u16.to_be_bytes());
        for (sn, payload) in [(100u32, b"abcd".as_slice()), (101u32, b"efgh".as_slice())] {
            let mut hdr = [0u8; 24];
            hdr[0..4].copy_from_slice(&42u32.to_le_bytes());
            hdr[4] = 81;
            hdr[12..16].copy_from_slice(&sn.to_le_bytes());
            hdr[20..24].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            pkt.extend_from_slice(&hdr);
            pkt.extend_from_slice(payload);
        }
        let remote = KcpEndpoint {
            address: "1.2.3.4".into(),
            port: 9001,
        };
        let u = unwrap_datagram(&pkt, Some(&remote), Some(KcpEnvelope::UuIpv4)).unwrap();
        let segs = parse_segments(u.body).unwrap();
        assert_eq!(segs.len(), 2);

        let mut ks = KcpStream::new(42, 100, 3000);
        // Push out-of-order (101 then 100)
        assert!(ks.push(&segs[1], 1, "t1".into(), 1000).unwrap().is_empty());
        let out = ks.push(&segs[0], 2, "t2".into(), 1001).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].data, b"abcd");
        assert_eq!(out[1].data, b"efgh");
        assert_eq!(out[1].seq, 4);

        // Parse TSV row & assemble
        let line = format!(
            "1\t100.5\t0\t127.0.0.1\t5000\t127.0.0.1\t6000\t{}",
            hex::encode(&pkt)
        );
        let parsed = parse_udp_tsv_row(&line, Some(&remote), Some(KcpEnvelope::UuIpv4)).unwrap();
        let assembled = assemble_kcp_packets(&[parsed]).unwrap();
        assert_eq!(assembled.cipher, b"abcdefgh");
    }

    #[test]
    fn candidate_tier_and_pppoe_filter() {
        let f_direct = TcpFlow {
            client_address: "192.168.1.10".into(),
            client_port: 55000,
            server_address: "42.186.10.20".into(),
            server_port: 29000,
            loopback: false,
        };
        let f_loop = TcpFlow {
            client_address: "127.0.0.1".into(),
            client_port: 55001,
            server_address: "127.0.0.1".into(),
            server_port: 16000,
            loopback: true,
        };
        let game = DiscoveredGame {
            pid: 1234,
            process_start_utc: "2026-12-28T00:00:00Z".into(),
            process_start_filetime: 1,
            image_base: 0x140000000,
            module_path: PathBuf::from(r"E:\yysls\yysls.exe"),
            flows: vec![f_loop.clone(), f_direct.clone()],
            interfaces: vec![],
            interface_selection: vec![
                InterfaceSelectionEntry {
                    interface: r"\Device\NPF_{ETH1}".into(),
                    interface_index: Some(5),
                    method: "pppoe-ethernet".into(),
                    flow: f_direct.clone(),
                },
                InterfaceSelectionEntry {
                    interface: r"\Device\NPF_Loopback".into(),
                    interface_index: None,
                    method: "game-owned-loopback".into(),
                    flow: f_loop.clone(),
                },
            ],
            udp_endpoints: vec![UdpEndpoint {
                client_address: "0.0.0.0".into(),
                client_port: 61000,
            }],
            udp_routes: vec![UdpRouteEntry {
                interface: r"\Device\NPF_{ETH1}".into(),
                method: "bound-flow-route".into(),
                endpoint: UdpEndpoint {
                    client_address: "0.0.0.0".into(),
                    client_port: 61000,
                },
            }],
            connection_counts: ConnectionCounts {
                established: 2,
                ipv4: 2,
                ipv6: 0,
                loopback: 1,
            },
        };
        let list = build_candidates(&game, "TCP", None).unwrap();
        let mut sel = CandidateSelector::new();
        let first = sel.next(&list, "ctx", None).unwrap();
        assert_eq!(first.tier, 0);
        let bpf = first.candidate.capture_filter().unwrap();
        assert!(bpf.starts_with("pppoes and (tcp and src host 42.186.10.20"));
        assert!(matches!(first.candidate, ConnectionCandidate::Tcp { pppoe: true, .. }));
    }

    #[test]
    fn raw_ethernet_and_loopback_tcp_decode() {
        // Minimal IPv4 + TCP packet inside DLT_NULL
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&2u32.to_le_bytes()); // AF_INET
        let total_len: u16 = 20 + 20 + 4;
        pkt.extend_from_slice(&[
            0x45, 0x00,
            (total_len >> 8) as u8, (total_len & 0xff) as u8,
            0, 0, 0, 0, 64, 6, 0, 0,
            10, 0, 0, 1,
            10, 0, 0, 2,
        ]);
        pkt.extend_from_slice(&[
            0x71, 0x48, // sport 29000
            0xd6, 0xd8, // dport 55000
            0, 0, 0x03, 0xe8, // seq 1000
            0, 0, 0, 0,
            0x50, 0x18, // data off 20, PSH+ACK
            0, 0, 0, 0, 0, 0,
            0xaa, 0xbb, 0xcc, 0xdd,
        ]);
        let decoded = decode_link_frame(DLT_NULL, &pkt, 1, 123.4, "2026-12-28T00:00:00Z").unwrap();
        match decoded {
            ParsedTransportPacket::Tcp(t) => {
                assert_eq!(t.src, "10.0.0.1");
                assert_eq!(t.dst, "10.0.0.2");
                assert_eq!(t.sport, 29000);
                assert_eq!(t.dport, 55000);
                assert_eq!(t.seq, 1000);
                assert!(!t.is_connection_boundary());
                assert_eq!(t.data, vec![0xaa, 0xbb, 0xcc, 0xdd]);
            }
            _ => panic!("expected TCP"),
        }

        // Also test PPPoE over Ethernet
        let mut eth = vec![0u8; 14 + 8];
        eth[12] = 0x88;
        eth[13] = 0x64; // PPPoE session
        eth[20] = 0x00;
        eth[21] = 0x21; // IPv4
        eth.extend_from_slice(&pkt[4..]);
        let decoded2 = decode_link_frame(DLT_EN10MB, &eth, 2, 123.5, "2026-12-28T00:00:00Z").unwrap();
        assert!(matches!(decoded2, ParsedTransportPacket::Tcp(_)));
    }

    #[test]
    fn tsv_parser_and_npcap_url_extraction() {
        let row8 = "1\t1700000000.5\t0\t1.2.3.4\t29000\t1000\t2\tdead";
        let p = parse_tcp_tsv_row(row8, Some(0)).unwrap().unwrap();
        assert_eq!(p.data, vec![0xde, 0xad]);

        let html = r#"<a href="/dist/npcap-1.80.exe">Download Npcap 1.80</a>"#;
        assert_eq!(
            extract_npcap_installer_url(html).unwrap(),
            "https://npcap.com/dist/npcap-1.80.exe"
        );
    }

    #[test]
    fn normalize_uncompressed_blocks() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&4u32.to_le_bytes());
        raw.extend_from_slice(&[8, 0, 1, 2]);
        let norm = normalize_rpc_blocks(&raw, 1024, false).unwrap();
        assert_eq!(norm.records.len(), 1);
        assert_eq!(norm.records[0].method_index, 8);
    }
}

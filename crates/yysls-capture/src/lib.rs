pub mod align_late;
pub mod block_stream;
pub mod candidates;
pub mod kcp_stream;
mod kcp_fragments;
pub mod late_attach;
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

    #[test]
    fn midgame_tcp_late_attach_and_live_handoff() {
        use crate::late_attach::align_tcp_midstream;
        use crate::npcap::ParsedTcpPacket;

        // Simulate an already-running in-game connection where 52,341 bytes were consumed
        // before the user opens the collector mid-game!
        let mut server_rc4 = Rc4State::from_key(b"midgame-tcp-session-key").unwrap();
        server_rc4.advance(52_341);

        // Start capture mid-RPC-frame with 37 bytes of trailing garbage from a prior frame,
        // followed by 8 valid RPC records across 5 TCP packets, then 2 live post-init packets.
        let mut plain_stream = vec![0xeeu8; 37];
        for idx in 0u16..10 {
            let body = vec![(idx % 6) as u8, 0, 0x08, (idx + 1) as u8, 0x10, 0x2a];
            plain_stream.extend_from_slice(&(body.len() as u32).to_le_bytes());
            plain_stream.extend_from_slice(&body);
        }

        let mut packets = Vec::new();
        let mut seq = 0xffff_ff80u32; // also exercises 32-bit TCP sequence wraparound!
        let mut offset = 0usize;
        let mut snapshot_rc4 = None;
        let snapshot_time = 1700000105.0f64;

        for (i, chunk) in plain_stream.chunks(16).enumerate() {
            let enc = server_rc4.crypt(chunk);
            if i == 3 {
                // Take midstream RC4 memory snapshot right in the middle of buffered packets!
                snapshot_rc4 = Some(server_rc4.clone());
            }
            packets.push(ParsedTcpPacket {
                frame: (i + 1) as u64,
                time_secs: 1700000102.0 + (i as f64) * 0.9,
                observed_at: format!("2026-12-28T00:00:{:02}.000Z", i),
                iface: 0,
                src: "42.186.10.20".into(),
                sport: 29000,
                dst: "192.168.1.50".into(),
                dport: 54321,
                seq,
                syn: false,
                fin: false,
                rst: false,
                data: enc,
            });
            seq = seq.wrapping_add(chunk.len() as u32);
            offset += chunk.len();
        }
        assert!(offset == plain_stream.len());
        let snap = snapshot_rc4.unwrap();

        // Split into init buffer (first 8 packets) + live continuation (remaining packets)
        let split_at = 8;
        let init_pkts = &packets[..split_at];
        let live_pkts = &packets[split_at..];

        let aligned = align_tcp_midstream(init_pkts, &snap, snapshot_time, |bodies, min_rec| {
            bodies.len() >= min_rec
                && bodies
                    .iter()
                    .all(|b| b.len() == 6 && b[1] == 0 && b[2] == 0x08 && b[4] == 0x10 && b[5] == 0x2a)
        })
        .unwrap()
        .expect("unique midgame TCP alignment");

        assert_eq!(aligned.anchor.discarded_prefix_bytes, 37);
        assert!(aligned.anchor.round_trip);

        // Seamless zero-loss handoff: replay init_pkts then push live_pkts through OrderedCipher + BlockStream
        let mut oc = OrderedCipher::new(
            aligned.anchor.state_at_start,
            aligned.origin,
            OrderedCipherOptions::default(),
        )
        .unwrap();
        let mut blocks = BlockStream::new();
        let mut decoded_methods = Vec::new();

        for p in init_pkts {
            oc.push(
                CipherPacket {
                    seq: p.seq as u64,
                    data: p.data.clone(),
                    frame: p.frame,
                    observed_at: p.observed_at.clone(),
                },
                1000,
            )
            .unwrap();
        }
        for ev in oc.start(1000).unwrap() {
            if let OrderedEvent::Bytes(b, m) = ev {
                let (emitted, _) = blocks.push(&b, m).unwrap();
                decoded_methods.extend(emitted.into_iter().map(|e| e.body[0]));
            }
        }
        for p in live_pkts {
            oc.push(
                CipherPacket {
                    seq: p.seq as u64,
                    data: p.data.clone(),
                    frame: p.frame,
                    observed_at: p.observed_at.clone(),
                },
                2000,
            )
            .unwrap();
            for ev in oc.drain(2000).unwrap() {
                if let OrderedEvent::Bytes(b, m) = ev {
                    let (emitted, _) = blocks.push(&b, m).unwrap();
                    decoded_methods.extend(emitted.into_iter().map(|e| e.body[0]));
                }
            }
        }
        assert_eq!(decoded_methods, vec![0, 1, 2, 3, 4, 5, 0, 1, 2, 3]);
    }

    #[test]
    fn midgame_kcp_uu_late_attach_and_live_handoff() {
        use crate::candidates::KcpRelay;
        use crate::late_attach::align_kcp_midstream;
        use crate::npcap::ParsedRawUdpPacket;

        // Simulate an already-running mid-game UU KCP session (41,234 pre-consumed RC4 bytes)
        let mut server_rc4 = Rc4State::from_key(b"midgame-kcp-uu-session-key").unwrap();
        server_rc4.advance(41_234);

        let mut plain_stream = vec![0x99u8; 29];
        for idx in 0u16..10 {
            let body = vec![(idx % 5) as u8, 0, 0x08, (idx + 10) as u8, 0x10, 0x7f];
            plain_stream.extend_from_slice(&(body.len() as u32).to_le_bytes());
            plain_stream.extend_from_slice(&body);
        }

        let remote = KcpEndpoint {
            address: "42.186.10.20".into(),
            port: 29000,
        };
        let cand = ConnectionCandidate::Kcp {
            interface: r"\Device\NPF_Loopback".into(),
            endpoint: UdpEndpoint {
                client_address: "127.0.0.1".into(),
                client_port: 61000,
            },
            remote: remote.clone(),
            envelope: KcpEnvelope::UuIpv4,
            relay: Some(KcpRelay {
                address: "127.0.0.1".into(),
                port: 12345,
                client_address: "127.0.0.1".into(),
            }),
            pppoe: false,
        };

        let conv = 777u32;
        let first_sn = 500u32;
        let mut raw_udp = Vec::new();
        let mut snapshot_rc4 = None;
        let snapshot_time = 1700000204.5f64;

        for (i, chunk) in plain_stream.chunks(18).enumerate() {
            let enc = server_rc4.crypt(chunk);
            if i == 3 {
                snapshot_rc4 = Some(server_rc4.clone());
            }
            // Build UU-IPv4 10-byte envelope + 24-byte KCP header + encrypted payload
            let mut datagram = Vec::with_capacity(10 + 24 + enc.len());
            datagram.extend_from_slice(&[0, 0, 0, 0, 42, 186, 10, 20]);
            datagram.extend_from_slice(&29000u16.to_be_bytes());
            let mut kcp_hdr = vec![0u8; 24];
            kcp_hdr[0..4].copy_from_slice(&conv.to_le_bytes());
            kcp_hdr[4] = 81; // IKCP_CMD_PUSH
            kcp_hdr[12..16].copy_from_slice(&(first_sn + i as u32).to_le_bytes());
            kcp_hdr[20..24].copy_from_slice(&(enc.len() as u32).to_le_bytes());
            datagram.extend_from_slice(&kcp_hdr);
            datagram.extend_from_slice(&enc);

            raw_udp.push(ParsedRawUdpPacket {
                frame: (i + 1) as u64,
                time_secs: 1700000202.0 + (i as f64) * 0.8,
                observed_at: format!("2026-12-28T00:01:{:02}.000Z", i),
                iface: 0,
                src: "127.0.0.1".into(),
                sport: 12345,
                dst: "127.0.0.1".into(),
                dport: 61000,
                data: datagram,
            });
        }

        let snap = snapshot_rc4.unwrap();
        let split_at = 7;
        let aligned = align_kcp_midstream(
            &raw_udp[..split_at],
            &cand,
            &snap,
            snapshot_time,
            |bodies, min_rec| {
                bodies.len() >= min_rec
                    && bodies.iter().all(|b| {
                        b.len() == 6 && b[1] == 0 && b[2] == 0x08 && b[4] == 0x10 && b[5] == 0x7f
                    })
            },
        )
        .unwrap()
        .expect("unique midgame KCP alignment");

        assert_eq!(aligned.conversation, conv);
        assert_eq!(aligned.first_sequence, first_sn);
        assert_eq!(aligned.anchor.discarded_prefix_bytes, 29);

        // Seamless KCP -> OrderedCipher -> BlockStream handoff across init + live packets
        let mut ks = KcpStream::new(aligned.conversation, aligned.first_sequence, 3000);
        let mut oc = OrderedCipher::new(
            aligned.anchor.state_at_start,
            0,
            OrderedCipherOptions {
                gap_recovery: false,
                ..Default::default()
            },
        )
        .unwrap();
        let mut blocks = BlockStream::new();
        let mut decoded_methods = Vec::new();

        for raw in &raw_udp {
            let un = unwrap_datagram(&raw.data, Some(&remote), Some(KcpEnvelope::UuIpv4)).unwrap();
            for seg in parse_segments(un.body).unwrap() {
                for ch in ks.push(&seg, raw.frame, raw.observed_at.clone(), 1000).unwrap() {
                    oc.push(
                        CipherPacket {
                            seq: ch.seq,
                            data: ch.data,
                            frame: ch.frame,
                            observed_at: ch.observed_at,
                        },
                        1000,
                    )
                    .unwrap();
                    let evts = if oc.next.is_none() {
                        oc.start(1000).unwrap()
                    } else {
                        oc.drain(1000).unwrap()
                    };
                    for ev in evts {
                        if let OrderedEvent::Bytes(b, m) = ev {
                            let (emitted, _) = blocks.push(&b, m).unwrap();
                            decoded_methods.extend(emitted.into_iter().map(|e| e.body[0]));
                        }
                    }
                }
            }
        }
        assert_eq!(decoded_methods, vec![0, 1, 2, 3, 4, 0, 1, 2, 3, 4]);
    }
}

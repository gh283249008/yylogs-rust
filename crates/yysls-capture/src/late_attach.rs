//! Mid-game / late-attach RC4 stream assembly and alignment for both TCP and KCP
//! (exact pure-Rust port of `p2-session-service.cjs` lines 101-119 and `kcp-bootstrap.cjs` lines 39-54).
//! Enables opening the collector at any time while already logged into the game.

use anyhow::{bail, Result};
use std::collections::BTreeMap;

use crate::align_late::{align_late_state, AlignmentAnchor, AlignmentSearchBounds};
use crate::candidates::ConnectionCandidate;
use crate::kcp_stream::{
    assemble_kcp_packets, parse_segments, unwrap_datagram, KcpEndpoint, KcpEnvelope,
    ParsedUdpPacket,
};
use crate::npcap::{ParsedRawUdpPacket, ParsedTcpPacket};
use crate::rc4::Rc4State;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TcpFlowKey {
    pub src: String,
    pub sport: u16,
    pub dst: String,
    pub dport: u16,
}

#[derive(Debug, Clone)]
pub struct StitchedTcpRow {
    pub time_secs: f64,
    pub seq: u64,
    pub end_offset: usize,
}

#[derive(Debug, Clone)]
pub struct TcpInitGroup {
    pub flow: TcpFlowKey,
    pub origin: u64,
    pub cipher: Vec<u8>,
    pub rows: Vec<StitchedTcpRow>,
    pub duplicate_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct AlignedTcpStream {
    pub flow: TcpFlowKey,
    pub origin: u64,
    pub anchor: AlignmentAnchor,
}

#[derive(Debug, Clone)]
pub struct AlignedKcpStream {
    pub src: String,
    pub sport: u16,
    pub dst: String,
    pub dport: u16,
    pub envelope: KcpEnvelope,
    pub conversation: u32,
    pub first_sequence: u32,
    pub anchor: AlignmentAnchor,
}

#[inline]
fn unwrap_tcp_seq(seq: u32, reference: i64) -> i64 {
    let diff = seq.wrapping_sub(reference as u32) as i32;
    reference + (diff as i64)
}

/// Groups buffered TCP packets by 4-tuple, sorts with 32-bit wraparound safety,
/// verifies duplicate overlaps, and stitches contiguous ciphertext prefixes.
pub fn assemble_tcp_init_groups(packets: &[ParsedTcpPacket]) -> Vec<TcpInitGroup> {
    let mut grouped: BTreeMap<TcpFlowKey, Vec<&ParsedTcpPacket>> = BTreeMap::new();
    for p in packets {
        if p.data.is_empty() {
            continue;
        }
        let key = TcpFlowKey {
            src: p.src.clone(),
            sport: p.sport,
            dst: p.dst.clone(),
            dport: p.dport,
        };
        grouped.entry(key).or_default().push(p);
    }

    let mut out = Vec::new();
    for (flow, pkts) in grouped {
        if pkts.is_empty() {
            continue;
        }
        let ref_seq = pkts[0].seq as i64;
        let mut ordered: Vec<(i64, f64, &ParsedTcpPacket)> = pkts
            .into_iter()
            .map(|p| (unwrap_tcp_seq(p.seq, ref_seq), p.time_secs, p))
            .collect();
        ordered.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        });

        let origin_i64 = ordered[0].0;
        let origin_u32 = ordered[0].2.seq;
        let mut end = origin_i64;
        let mut cipher = Vec::new();
        let mut rows = Vec::new();
        let mut duplicate_bytes = 0usize;
        let mut had_error = false;

        for (seq, time_secs, p) in ordered {
            if seq > end {
                // Stop at first gap; if we already stitched a substantial contiguous prefix, keep it!
                if cipher.len() >= 128 {
                    break;
                }
                had_error = true;
                break;
            }
            let overlap = ((end - seq) as usize).min(p.data.len());
            if overlap > 0 {
                let start_off = (seq - origin_i64) as usize;
                if start_off + overlap > cipher.len()
                    || cipher[start_off..start_off + overlap] != p.data[..overlap]
                {
                    had_error = true;
                    break;
                }
                duplicate_bytes += overlap;
            }
            let added = &p.data[overlap..];
            if !added.is_empty() {
                cipher.extend_from_slice(added);
                end += added.len() as i64;
            }
            rows.push(StitchedTcpRow {
                time_secs,
                seq: p.seq as u64,
                end_offset: (end - origin_i64) as usize,
            });
        }

        if !had_error && cipher.len() >= 64 {
            out.push(TcpInitGroup {
                flow,
                origin: origin_u32 as u64,
                cipher,
                rows,
                duplicate_bytes,
            });
        }
    }
    out
}

fn compute_cursor_window(
    row_times_and_ends: &[(f64, usize)],
    cipher_len: usize,
    snapshot_time_secs: f64,
) -> Option<(usize, usize)> {
    if row_times_and_ends.is_empty() || cipher_len == 0 {
        return None;
    }
    let min_cursor = row_times_and_ends
        .iter()
        .filter(|(t, _)| *t < snapshot_time_secs - 3.0)
        .map(|(_, end)| *end)
        .max()
        .unwrap_or(0)
        .min(cipher_len);
    let max_cursor = row_times_and_ends
        .iter()
        .filter(|(t, _)| *t <= snapshot_time_secs + 3.0)
        .map(|(_, end)| *end)
        .max()
        .unwrap_or(cipher_len)
        .clamp(min_cursor, cipher_len);
    Some((min_cursor, max_cursor))
}

fn try_align_with_fallback<F>(
    rc4_snapshot: &Rc4State,
    cipher: &[u8],
    min_cursor: usize,
    max_cursor: usize,
    initial_max_prefix: usize,
    allow_low_record_fallback: bool,
    verify_bodies: &mut F,
) -> Result<Option<AlignmentAnchor>>
where
    F: FnMut(&[&[u8]], usize) -> bool,
{
    let mut attempts = vec![
        (initial_max_prefix, 6usize),
        (initial_max_prefix.max(4096), 6usize),
    ];
    if allow_low_record_fallback {
        attempts.push((initial_max_prefix.max(4096), 3usize));
    }
    for (max_prefix, min_records) in attempts {
        let bounds = AlignmentSearchBounds {
            min_cursor,
            max_cursor,
            max_prefix,
            min_records,
            ..Default::default()
        };
        let outcome = align_late_state(rc4_snapshot, cipher, &bounds, |bodies| {
            verify_bodies(bodies, min_records)
        });
        match outcome {
            Ok(res) if res.unique => {
                if let Some(anchor) = res.anchor {
                    if anchor.round_trip {
                        return Ok(Some(anchor));
                    }
                }
            }
            Ok(res) if res.validated_count > 1 => {
                // Ambiguous match — do not weaken constraints further
                return Ok(None);
            }
            Ok(_) => continue,
            Err(_) => continue,
        }
    }
    Ok(None)
}

/// Aligns a mid-game TCP capture buffer against a live RC4 memory snapshot.
/// `verify_bodies(bodies, min_records)` should run strict Protobuf2 schema validation.
pub fn align_tcp_midstream<F>(
    packets: &[ParsedTcpPacket],
    rc4_snapshot: &Rc4State,
    snapshot_time_secs: f64,
    verify_bodies: F,
) -> Result<Option<AlignedTcpStream>>
where
    F: FnMut(&[&[u8]], usize) -> bool,
{
    align_tcp_midstream_opts(packets, rc4_snapshot, snapshot_time_secs, true, verify_bodies)
}

/// Same as `align_tcp_midstream`, with explicit control over quiet-town `< 6` record fallback
/// so Commander 0.2.3 (`records >= 6` requirement) is prioritized when traffic is flowing.
pub fn align_tcp_midstream_opts<F>(
    packets: &[ParsedTcpPacket],
    rc4_snapshot: &Rc4State,
    snapshot_time_secs: f64,
    allow_low_record_fallback: bool,
    mut verify_bodies: F,
) -> Result<Option<AlignedTcpStream>>
where
    F: FnMut(&[&[u8]], usize) -> bool,
{
    rc4_snapshot.validate()?;
    let groups = assemble_tcp_init_groups(packets);
    let mut matches = Vec::new();
    for g in groups {
        let timeline: Vec<(f64, usize)> = g
            .rows
            .iter()
            .map(|r| (r.time_secs, r.end_offset))
            .collect();
        let Some((min_c, max_c)) = compute_cursor_window(&timeline, g.cipher.len(), snapshot_time_secs)
        else {
            continue;
        };
        if let Some(anchor) = try_align_with_fallback(
            rc4_snapshot,
            &g.cipher,
            min_c,
            max_c,
            256,
            allow_low_record_fallback,
            &mut verify_bodies,
        )? {
            matches.push(AlignedTcpStream {
                flow: g.flow,
                origin: g.origin,
                anchor,
            });
        }
    }
    if matches.len() == 1 {
        Ok(matches.into_iter().next())
    } else if matches.len() > 1 {
        bail!("TCP 有多个协议校验结果，未选择连接")
    } else {
        Ok(None)
    }
}

/// Aligns a mid-game KCP/UDP capture buffer (direct or UU relay) against a live RC4 snapshot.
pub fn align_kcp_midstream<F>(
    packets: &[ParsedRawUdpPacket],
    candidate: &ConnectionCandidate,
    rc4_snapshot: &Rc4State,
    snapshot_time_secs: f64,
    verify_bodies: F,
) -> Result<Option<AlignedKcpStream>>
where
    F: FnMut(&[&[u8]], usize) -> bool,
{
    align_kcp_midstream_opts(
        packets,
        candidate,
        rc4_snapshot,
        snapshot_time_secs,
        true,
        verify_bodies,
    )
}

/// Same as `align_kcp_midstream`, with explicit control over quiet-town `< 6` record fallback.
pub fn align_kcp_midstream_opts<F>(
    packets: &[ParsedRawUdpPacket],
    candidate: &ConnectionCandidate,
    rc4_snapshot: &Rc4State,
    snapshot_time_secs: f64,
    allow_low_record_fallback: bool,
    mut verify_bodies: F,
) -> Result<Option<AlignedKcpStream>>
where
    F: FnMut(&[&[u8]], usize) -> bool,
{
    rc4_snapshot.validate()?;
    let (expected_env, remote_ep): (KcpEnvelope, Option<&KcpEndpoint>) = match candidate {
        ConnectionCandidate::Kcp {
            envelope, remote, ..
        } => (*envelope, Some(remote)),
        _ => bail!("Expected KCP candidate"),
    };

    type RouteKey = (String, u16, String, u16, u8, u32);
    let mut groups: BTreeMap<RouteKey, Vec<ParsedUdpPacket>> = BTreeMap::new();

    for raw in packets {
        let Ok(unwrapped) = unwrap_datagram(&raw.data, remote_ep, Some(expected_env)) else {
            continue;
        };
        let Ok(segments) = parse_segments(unwrapped.body) else {
            continue;
        };
        let Some(first_seg) = segments.first() else {
            continue;
        };
        let conv = first_seg.conversation;
        let parsed = ParsedUdpPacket {
            frame: raw.frame,
            time: raw.time_secs,
            iface: raw.iface,
            src: raw.src.clone(),
            sport: raw.sport,
            dst: raw.dst.clone(),
            dport: raw.dport,
            endpoint: unwrapped.endpoint,
            envelope: unwrapped.envelope,
            segments,
        };
        if !candidate.packet_matches_udp(&parsed) {
            continue;
        }
        let env_code = match parsed.envelope {
            KcpEnvelope::Direct => 0u8,
            KcpEnvelope::UuIpv4 => 1u8,
        };
        let key = (
            parsed.src.clone(),
            parsed.sport,
            parsed.dst.clone(),
            parsed.dport,
            env_code,
            conv,
        );
        groups.entry(key).or_default().push(parsed);
    }

    let mut matches = Vec::new();
    for ((src, sport, dst, dport, _, _), pkts) in groups {
        let Ok(stream) = assemble_kcp_packets(&pkts) else {
            continue;
        };
        if stream.rows.len() < 3 || stream.cipher.len() < 64 {
            continue;
        }
        let timeline: Vec<(f64, usize)> = stream.rows.iter().map(|r| (r.time, r.end)).collect();
        let Some((min_c, max_c)) =
            compute_cursor_window(&timeline, stream.cipher.len(), snapshot_time_secs)
        else {
            continue;
        };
        if let Some(anchor) = try_align_with_fallback(
            rc4_snapshot,
            &stream.cipher,
            min_c,
            max_c,
            4096,
            allow_low_record_fallback,
            &mut verify_bodies,
        )? {
            matches.push(AlignedKcpStream {
                src,
                sport,
                dst,
                dport,
                envelope: expected_env,
                conversation: stream.conversation,
                first_sequence: stream.first_sequence,
                anchor,
            });
        }
    }

    if matches.len() == 1 {
        Ok(matches.into_iter().next())
    } else if matches.len() > 1 {
        bail!("KCP 有多个协议校验结果，未选择连接")
    } else {
        Ok(None)
    }
}

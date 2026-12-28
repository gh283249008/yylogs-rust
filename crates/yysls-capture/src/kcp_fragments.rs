//! Direct KCP envelope framing for a single already-bound flow. This module
//! only works with opaque UDP payloads. Never reconstruct a missing shard.

use std::collections::{HashMap, VecDeque};

use anyhow::{ensure, Result};

use crate::kcp_stream::{parse_segments, KcpSegment};

const LIMIT: usize = 16;

#[derive(Default)]
pub(crate) struct FragmentGroups {
    open: HashMap<u16, Group>,
    recent: VecDeque<(u16, Group)>,
}

struct Group {
    first_wall: u64,
    first_capture: u64,
    width: usize,
    size: usize,
    parts: [Option<Vec<u8>>; 3],
}

impl FragmentGroups {
    pub(crate) fn pending(&self) -> usize {
        self.open.len()
    }

    pub(crate) fn tick(&self, now: u64, capture: Option<u64>, timeout: u64) -> Result<()> {
        for group in self.open.values() {
            ensure!(
                now.saturating_sub(group.first_wall) < timeout
                    && capture.is_none_or(|t| t.saturating_sub(group.first_capture) < timeout),
                "Incomplete KCP fragment group"
            );
        }
        Ok(())
    }

    /// The caller has already checked the UDP endpoint pair, interface,
    /// envelope and the outer marker bit. None means an unknown layout.
    pub(crate) fn accept(
        &mut self,
        bytes: &[u8],
        conversation: u32,
        capture: u64,
        wall: u64,
        timeout: u64,
    ) -> Result<Option<Vec<KcpSegment>>> {
        if bytes.len() < 10 {
            return Ok(None);
        }
        let tag = u16::from_le_bytes([bytes[8], bytes[9]]);
        let width = match tag & !3 {
            0 => 984,
            64 => 736,
            128 => 488,
            _ => return Ok(None),
        };
        if bytes.len() != width + 10 {
            return Ok(None);
        }
        let id = u16::from_le_bytes([bytes[6], bytes[7]]);
        let index = (tag & 3) as usize;
        let size = (u16::from_be_bytes([bytes[4], bytes[5]]) & 0x7fff) as usize;
        let part = &bytes[10..];
        ensure!(bytes[..4] == conversation.to_le_bytes(), "KCP fragment conversation changed");
        ensure!(index < 3 && size > width && size <= width * 2, "Invalid KCP fragment geometry");
        if index == 0 {
            ensure!(
                part[..4] == conversation.to_le_bytes() && part[4] == 81
                    && part[20..24] == ((size - 24) as u32).to_le_bytes(),
                "Invalid KCP fragment PUSH header"
            );
        } else if index == 1 {
            ensure!(part[size - width..].iter().all(|&b| b == 0), "Invalid KCP fragment padding");
        }

        self.recent.retain(|(_, g)| capture.saturating_sub(g.first_capture) < timeout);
        if let Some((_, done)) = self.recent.iter().find(|(key, _)| *key == id) {
            ensure!(
                capture >= done.first_capture && done.size == size && done.width == width
                    && done.parts[index].as_deref() == Some(part),
                "Conflicting completed KCP fragment"
            );
            return Ok(Some(Vec::new()));
        }
        ensure!(self.open.len() < LIMIT || self.open.contains_key(&id), "Too many pending KCP groups");
        let group = self.open.entry(id).or_insert_with(|| Group {
            first_wall: wall,
            first_capture: capture,
            width,
            size,
            parts: [None, None, None],
        });
        ensure!(
            group.size == size && group.width == width && capture >= group.first_capture,
            "Conflicting KCP fragment metadata"
        );
        if let Some(stored) = &group.parts[index] {
            ensure!(stored.as_slice() == part, "Conflicting KCP fragment");
            return Ok(Some(Vec::new()));
        }
        group.parts[index] = Some(part.to_vec());
        let [Some(first), Some(second), Some(check)] = &group.parts else {
            return Ok(Some(Vec::new()));
        };
        // Parity is only a consistency check on two fully received data parts.
        ensure!(
            first.iter().zip(second).zip(check).all(|((&a, &b), &c)| (a ^ b) == c),
            "KCP fragment parity mismatch"
        );
        let mut joined = Vec::with_capacity(size);
        joined.extend_from_slice(first);
        joined.extend_from_slice(&second[..size - width]);
        let segments = parse_segments(&joined)?;
        if self.recent.len() >= LIMIT {
            self.recent.pop_front();
        }
        let completed = self.open.remove(&id).expect("complete group is still pending");
        self.recent.push_back((id, completed));
        Ok(Some(segments))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kcp_stream::{unwrap_datagram, KcpEnvelope, KcpStream};

    // Only synthetic payloads. The full inner length is known before splitting.
    fn frames(width: usize, n: usize, id: u16, sn: u32) -> (Vec<u8>, [Vec<u8>; 3]) {
        let mut push = vec![0u8; n];
        push[..4].copy_from_slice(&42u32.to_le_bytes());
        push[4] = 81;
        push[5] = 1;
        push[12..16].copy_from_slice(&sn.to_le_bytes());
        push[20..24].copy_from_slice(&((n - 24) as u32).to_le_bytes());
        for (i, v) in push[24..].iter_mut().enumerate() { *v = (i % 253) as u8; }
        let tag: u16 = match width { 488 => 128, 736 => 64, 984 => 0, _ => unreachable!() };
        let mut parts: [Vec<u8>; 3] = std::array::from_fn(|i| {
            let mut d = vec![0; 10 + width];
            d[..4].copy_from_slice(&42u32.to_le_bytes());
            d[4..6].copy_from_slice(&(n as u16 | 0x8000).to_be_bytes());
            d[6..8].copy_from_slice(&id.to_le_bytes());
            d[8..10].copy_from_slice(&(tag | i as u16).to_le_bytes());
            d
        });
        parts[0][10..].copy_from_slice(&push[..width]);
        parts[1][10..10 + n - width].copy_from_slice(&push[width..]);
        for i in 10..(10 + width) { parts[2][i] = parts[0][i] ^ parts[1][i]; }
        (push, parts)
    }

    fn accept(ks: &mut KcpStream, data: &[u8], at: u64, wall: u64) -> Result<Vec<KcpSegment>> {
        let d = unwrap_datagram(data, None, Some(KcpEnvelope::Direct))?;
        ks.bound_segments(&d, 0, at as f64 / 1000.0, wall)?.ok_or_else(|| anyhow::anyhow!("unknown"))
    }

    #[test]
    fn all_layouts_and_orders_preserve_the_ordinary_push_and_ignore_exact_copies() {
        for (w, n) in [(488, 814), (488, 735), (736, 1437), (984, 1968)] {
            let (original, parts) = frames(w, n, 5, u32::MAX);
            let expected = parse_segments(&original).unwrap().pop().unwrap();
            for order in [[0,1,2], [0,2,1], [1,0,2], [1,2,0], [2,0,1], [2,1,0]] {
                let mut stream = KcpStream::new(42, u32::MAX, 3000);
                for i in &order[..2] {
                    assert!(accept(&mut stream, &parts[*i], 0, 0).unwrap().is_empty());
                    assert!(accept(&mut stream, &parts[*i], 0, 1).unwrap().is_empty());
                    assert_eq!(stream.pending_len(), 1);
                }
                let rows = accept(&mut stream, &parts[order[2]], 2, 2).unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].sequence, expected.sequence);
                assert_eq!(rows[0].fragment, expected.fragment);
                assert_eq!(rows[0].data, expected.data);
                let emitted = stream.push(&rows[0], 9, "stamp".into(), 3).unwrap();
                assert_eq!(emitted.len(), 1);
                assert_eq!(emitted[0].data, original[24..]);
                assert_eq!(stream.pending_len(), 0);
                for part in &parts { assert!(accept(&mut stream, part, 3, 3).unwrap().is_empty()); }
                let (_, next) = frames(w, n, 5, 0);
                assert!(accept(&mut stream, &next[0], 10, 10).is_err());
                for part in &next {
                    for seg in accept(&mut stream, part, 3001, 3001).unwrap() {
                        assert_eq!(stream.push(&seg, 12, "stamp".into(), 3001).unwrap().len(), 1);
                    }
                }
                assert_eq!(stream.pending_len(), 0);
                assert_eq!(stream.next, u32::MAX as i64 + 2);
            }
        }
    }

    #[test]
    fn no_substitution_for_missing_shards_and_duplicates_never_extend_expiry() {
        let (_, parts) = frames(488, 814, 1, 100);
        for missing in 0..3 {
            let mut stream = KcpStream::new(42, 100, 3000);
            for (i, part) in parts.iter().enumerate() {
                if i != missing { assert!(accept(&mut stream, part, 0, 0).unwrap().is_empty()); }
            }
            assert!(accept(&mut stream, &parts[(missing + 1) % 3], 2999, 2999).unwrap().is_empty());
            assert_eq!(stream.pending_len(), 1);
            assert!(stream.tick(3000).is_err());
            assert!(accept(&mut stream, &parts[missing], 3000, 2999).is_err());
            assert_eq!(stream.offset, 0);
        }
    }

    #[test]
    fn reject_conflicts_cross_binding_and_invalid_parity() {
        let (_, parts) = frames(488, 814, 3, 100);
        for (part, index) in [(0, 0), (0, 8), (0, 10), (0, 14), (0, 30), (1, 497)] {
            let mut bad = parts[part].clone();
            bad[index] ^= if index == 8 { 3 } else { 1 };
            let mut ks = KcpStream::new(42, 100, 3000);
            assert!(accept(&mut ks, &bad, 0, 0).is_err());
            assert_eq!(ks.pending_len(), 0);
        }
        let mut ks = KcpStream::new(42, 100, 3000);
        let packet = unwrap_datagram(&parts[0], None, Some(KcpEnvelope::Direct)).unwrap();
        assert!(ks.bound_segments(&packet, 1, 0.0, 0).is_err());
        let mut relay = vec![0; 10];
        relay.extend_from_slice(&parts[0]);
        let packet = unwrap_datagram(&relay, None, Some(KcpEnvelope::UuIpv4)).unwrap();
        assert!(ks.bound_segments(&packet, 0, 0.0, 0).unwrap().is_none());
        assert_eq!(ks.pending_len(), 0);
        assert!(parse_segments(&parts[0]).is_err());
        accept(&mut ks, &parts[1], 1, 1).unwrap();
        assert!(accept(&mut ks, &parts[0], 0, 1).is_err());
        let mut changed = parts[1].clone();
        changed[11] ^= 1;
        assert!(accept(&mut ks, &changed, 2, 2).is_err());
        accept(&mut ks, &parts[0], 2, 2).unwrap();
        let mut broken = parts[2].clone();
        broken[12] ^= 1;
        assert!(accept(&mut ks, &broken, 3, 3).is_err());
        assert_eq!(ks.pending_len(), 1);
        assert_eq!(ks.offset, 0);
    }

    #[test]
    fn group_bound_and_mixed_ordinary_pushes_share_one_sequence_queue() {
        let mut ks = KcpStream::new(42, 7, 3000);
        for id in 0..16 {
            let (_, parts) = frames(488, 735, id, 7 + u32::from(id));
            accept(&mut ks, &parts[0], 0, 0).unwrap();
        }
        let (plain, overflow) = frames(488, 735, 16, 23);
        assert!(accept(&mut ks, &overflow[0], 0, 0).is_err());
        let next = accept(&mut ks, &plain, 1, 1).unwrap().pop().unwrap();
        assert!(ks.push(&next, 1, "later".into(), 1).unwrap().is_empty());
        assert_eq!(ks.pending_len(), 17);
        for id in (0..16).rev() {
            let (_, parts) = frames(488, 735, id, 7 + u32::from(id));
            accept(&mut ks, &parts[2], 1, 1).unwrap();
            let seg = accept(&mut ks, &parts[1], 2, 2).unwrap().pop().unwrap();
            let drained = ks.push(&seg, 2, "earlier".into(), 2).unwrap();
            assert_eq!(drained.len(), if id == 0 { 17 } else { 0 });
        }
        assert_eq!(ks.pending_len(), 0);
        assert_eq!(ks.next, 24);
    }

    #[test]
    fn saved_verifier_refuses_unbound_incomplete_and_cross_flow_rows() {
        use crate::kcp_stream::verify_saved_kcp;
        let (first, _) = frames(488, 735, 1, 7);
        let (_, next) = frames(488, 735, 2, 8);
        let line = |f, bytes| format!("{f}\t1\t0\t192.0.2.1\t123\t192.0.2.2\t234\t{}\n",
            hex::encode(bytes));
        let mut rows = line(1, &first);
        rows.push_str(&line(2, &next[0]));
        rows.push_str(&line(3, &next[2]));
        assert!(verify_saved_kcp(rows.as_bytes()).is_err());
        assert!(verify_saved_kcp(line(1, &next[0]).as_bytes()).is_err());
        rows.push_str(&line(4, &next[1]));
        assert!(verify_saved_kcp(rows.replacen("192.0.2.1","192.0.2.3",1).as_bytes()).is_err());
        let check = verify_saved_kcp(rows.as_bytes()).unwrap();
        assert_eq!(check["emittedPushes"], 2);
        assert_eq!(check["shards"], 3);
        assert_eq!(check["bytes"], 1422);
    }
}

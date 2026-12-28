//! Ordered TCP/KCP byte stream decryptor with bounded retransmission verification
//! and exact-byte RC4 gap recovery, matching `modules/acquisition/ordered-cipher.cjs`.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

use crate::rc4::Rc4State;

const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;
const MAX_HISTORY_BYTES: usize = 1024 * 1024;
const MAX_SKIPPED_RANGES: usize = 64;

#[derive(Debug, Clone)]
pub struct CipherPacket {
    pub seq: u64,
    pub data: Vec<u8>,
    pub frame: u64,
    pub observed_at: String,
}

#[derive(Debug, Clone)]
pub struct DecryptedChunkMeta {
    pub seq: u64,
    pub end_seq: u64,
    pub observed_at: String,
    pub frame: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportGap {
    pub index: usize,
    pub from_seq: u64,
    pub to_seq: u64,
    pub bytes: u64,
    pub waited_ms: u64,
    pub resume_frame: u64,
    pub resume_observed_at: String,
}

#[derive(Debug, Clone)]
pub enum OrderedEvent {
    Bytes(Vec<u8>, DecryptedChunkMeta),
    Gap(TransportGap),
}

#[derive(Debug, Clone)]
pub struct OrderedCipherOptions {
    pub gap_recovery: bool,
    pub gap_ms: u64,
    pub gap_pending_bytes: usize,
    pub max_skip: u64,
}

impl Default for OrderedCipherOptions {
    fn default() -> Self {
        Self {
            gap_recovery: true,
            gap_ms: 3000,
            gap_pending_bytes: 1024 * 1024,
            max_skip: 128 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone)]
struct SkippedRange {
    from: u64,
    to: u64,
}

pub struct OrderedCipher {
    state: Rc4State,
    origin: u64,
    pub next: Option<u64>,
    pub base: Option<u64>,
    pending: Vec<CipherPacket>,
    pending_bytes: usize,
    history: Vec<u8>,
    opts: OrderedCipherOptions,
    pub gap_since: Option<u64>,
    pub overlaps: usize,
    skipped_ranges: VecDeque<SkippedRange>,
    pub gap_count: usize,
    pub gap_bytes: u64,
    pub late_bytes: u64,
    pub unverified_duplicate_bytes: u64,
}

impl OrderedCipher {
    pub fn new(state: Rc4State, origin: u64, opts: OrderedCipherOptions) -> Result<Self> {
        state.validate()?;
        Ok(Self {
            state,
            origin,
            next: None,
            base: None,
            pending: Vec::new(),
            pending_bytes: 0,
            history: Vec::new(),
            opts,
            gap_since: None,
            overlaps: 0,
            skipped_ranges: VecDeque::new(),
            gap_count: 0,
            gap_bytes: 0,
            late_bytes: 0,
            unverified_duplicate_bytes: 0,
        })
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    pub fn push(&mut self, mut packet: CipherPacket, now_ms: u64) -> Result<Vec<OrderedEvent>> {
        let mut seq = packet.seq as i128;
        if let Some(next) = self.next {
            let next_i = next as i128;
            while seq < next_i - 0x8000_0000i128 {
                seq += 0x1_0000_0000i128;
            }
            while seq > next_i + 0x8000_0000i128 {
                seq -= 0x1_0000_0000i128;
            }
        }
        if seq < self.origin as i128 {
            bail!("Sequence precedes session cipher origin");
        }
        packet.seq = seq as u64;
        self.pending_bytes += packet.data.len();
        self.pending.push(packet);

        let mut events = Vec::new();
        if self.opts.gap_recovery
            && self.next.is_some()
            && self.pending_bytes > self.opts.gap_pending_bytes
        {
            self.drain_into(now_ms, &mut events)?;
            if self.pending_bytes > self.opts.gap_pending_bytes {
                self.recover_into(now_ms, &mut events)?;
            }
        }
        if self.pending_bytes > MAX_PENDING_BYTES {
            bail!("TCP pending buffer exceeds 4MiB");
        }
        Ok(events)
    }

    pub fn start(&mut self, now_ms: u64) -> Result<Vec<OrderedEvent>> {
        if self.next.is_some() || self.pending.is_empty() {
            return Ok(Vec::new());
        }
        self.pending.sort_by_key(|p| p.seq);
        let first_seq = self.pending[0].seq;
        self.next = Some(first_seq);
        self.base = Some(first_seq);
        let skip = first_seq
            .checked_sub(self.origin)
            .ok_or_else(|| anyhow::anyhow!("Sequence precedes session cipher origin"))?;
        if skip > self.opts.max_skip {
            bail!("Session sequence distance exceeds configured RC4 seek budget");
        }
        self.state.advance(skip as usize);
        let mut events = Vec::new();
        self.drain_into(now_ms, &mut events)?;
        Ok(events)
    }

    pub fn drain(&mut self, now_ms: u64) -> Result<Vec<OrderedEvent>> {
        let mut events = Vec::new();
        self.drain_into(now_ms, &mut events)?;
        Ok(events)
    }

    fn drain_into(&mut self, now_ms: u64, out: &mut Vec<OrderedEvent>) -> Result<()> {
        let Some(mut next) = self.next else {
            return Ok(());
        };
        self.pending.sort_by_key(|p| p.seq);
        while !self.pending.is_empty() {
            if self.pending[0].seq > next {
                if self.gap_since.is_none() {
                    self.gap_since = Some(now_ms);
                }
                self.next = Some(next);
                return Ok(());
            }
            let mut p = self.pending.remove(0);
            self.pending_bytes -= p.data.len();

            let base = self.base.unwrap_or(next);
            if p.seq < base && self.opts.gap_recovery {
                match self.drop_late(p) {
                    Some(rest) => p = rest,
                    None => continue,
                }
            }

            let base = self.base.unwrap_or(next);
            let overlap = p.data.len().min((next.saturating_sub(p.seq)) as usize);
            if overlap > 0 {
                if p.seq < base {
                    bail!("Late packet before initialized capture start");
                }
                let hist_off = (p.seq - base) as usize;
                let hist_end = hist_off + overlap;
                if hist_end > self.history.len()
                    || self.history[hist_off..hist_end] != p.data[..overlap]
                {
                    bail!("Conflicting or unverifiable TCP retransmission");
                }
                self.overlaps += overlap;
            }
            let add = &p.data[overlap..];
            if add.is_empty() {
                continue;
            }
            let start = next;
            self.history.extend_from_slice(add);
            next += add.len() as u64;
            if self.history.len() > MAX_HISTORY_BYTES {
                let trim = self.history.len() - MAX_HISTORY_BYTES;
                self.history.drain(0..trim);
                self.base = Some(base + trim as u64);
            }
            let plain = self.state.crypt(add);
            self.next = Some(next);
            self.gap_since = None;
            out.push(OrderedEvent::Bytes(
                plain,
                DecryptedChunkMeta {
                    seq: start,
                    end_seq: next,
                    observed_at: p.observed_at,
                    frame: p.frame,
                },
            ));
        }
        self.next = Some(next);
        Ok(())
    }

    fn drop_late(&mut self, mut p: CipherPacket) -> Option<CipherPacket> {
        loop {
            let base = self.base.unwrap_or(0);
            if p.seq >= base {
                return Some(p);
            }
            let matched_range = self
                .skipped_ranges
                .iter()
                .find(|r| p.seq >= r.from && p.seq < r.to)
                .cloned();
            let until = matched_range.as_ref().map(|r| r.to).unwrap_or(base);
            let late = (p.data.len() as u64).min(until.saturating_sub(p.seq)) as usize;
            if matched_range.is_some() {
                self.late_bytes += late as u64;
            } else {
                self.unverified_duplicate_bytes += late as u64;
            }
            if late >= p.data.len() {
                return None;
            }
            p.seq = until;
            p.data.drain(0..late);
        }
    }

    pub fn recover(&mut self, now_ms: u64) -> Result<Vec<OrderedEvent>> {
        let mut events = Vec::new();
        self.recover_into(now_ms, &mut events)?;
        Ok(events)
    }

    fn recover_into(&mut self, now_ms: u64, out: &mut Vec<OrderedEvent>) -> Result<bool> {
        if !self.opts.gap_recovery {
            bail!("Unresolved TCP gap; continuity invalid");
        }
        self.pending.sort_by_key(|p| p.seq);
        let (Some(next), Some(first)) = (self.next, self.pending.first()) else {
            return Ok(false);
        };
        if first.seq <= next {
            return Ok(false);
        }
        let target_seq = first.seq;
        let resume_frame = first.frame;
        let resume_observed_at = first.observed_at.clone();
        let bytes = target_seq - next;
        if bytes > self.opts.max_skip {
            bail!("TCP gap exceeds configured RC4 seek budget");
        }
        self.state.advance(bytes as usize);
        let waited_ms = self
            .gap_since
            .map(|since| now_ms.saturating_sub(since))
            .unwrap_or(0);
        self.skipped_ranges.push_back(SkippedRange {
            from: next,
            to: target_seq,
        });
        while self.skipped_ranges.len() > MAX_SKIPPED_RANGES {
            self.skipped_ranges.pop_front();
        }
        self.next = Some(target_seq);
        self.base = Some(target_seq);
        self.history.clear();
        self.gap_since = None;
        self.gap_count += 1;
        self.gap_bytes += bytes;

        out.push(OrderedEvent::Gap(TransportGap {
            index: self.gap_count,
            from_seq: next,
            to_seq: target_seq,
            bytes,
            waited_ms,
            resume_frame,
            resume_observed_at,
        }));
        self.drain_into(now_ms, out)?;
        Ok(true)
    }

    pub fn tick(&mut self, now_ms: u64) -> Result<Vec<OrderedEvent>> {
        let mut events = Vec::new();
        self.drain_into(now_ms, &mut events)?;
        if let Some(since) = self.gap_since {
            if now_ms.saturating_sub(since) >= self.opts.gap_ms {
                self.recover_into(now_ms, &mut events)?;
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self, now_ms: u64) -> Result<Vec<OrderedEvent>> {
        let mut events = Vec::new();
        self.drain_into(now_ms, &mut events)?;
        while !self.pending.is_empty() {
            if !self.recover_into(now_ms, &mut events)? {
                break;
            }
        }
        Ok(events)
    }
}

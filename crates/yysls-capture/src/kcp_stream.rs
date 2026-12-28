//! Passive KCP datagram unwrap, segment parser, ordered reassembly stream, and
//! initialization assembler matching `modules/acquisition/kcp-stream.cjs`.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::Ipv4Addr;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KcpEndpoint {
    pub address: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KcpEnvelope {
    #[serde(rename = "direct")]
    Direct,
    #[serde(rename = "uu-ipv4")]
    UuIpv4,
}

impl KcpEnvelope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::UuIpv4 => "uu-ipv4",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "direct" => Ok(Self::Direct),
            "uu-ipv4" => Ok(Self::UuIpv4),
            _ => bail!("Unsupported KCP envelope: {s}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UnwrappedDatagram<'a> {
    pub body: &'a [u8],
    pub endpoint: Option<KcpEndpoint>,
    pub envelope: KcpEnvelope,
}

pub fn unwrap_datagram<'a>(
    bytes: &'a [u8],
    remote: Option<&KcpEndpoint>,
    envelope: Option<KcpEnvelope>,
) -> Result<UnwrappedDatagram<'a>> {
    let is_uu = match envelope {
        Some(KcpEnvelope::UuIpv4) => true,
        Some(KcpEnvelope::Direct) => false,
        None => {
            bytes.len() >= 34
                && u32::from_be_bytes(bytes[0..4].try_into().unwrap()) == 0
                && !matches!(bytes[4], 81..=84)
        }
    };
    if is_uu {
        if bytes.len() < 34 || u32::from_be_bytes(bytes[0..4].try_into().unwrap()) != 0 {
            bail!("Invalid KCP relay header");
        }
        let address = format!("{}.{}.{}.{}", bytes[4], bytes[5], bytes[6], bytes[7]);
        let port = u16::from_be_bytes([bytes[8], bytes[9]]);
        let ep = KcpEndpoint { address, port };
        if let Some(r) = remote {
            if r.address != ep.address || r.port != ep.port {
                bail!("KCP relay endpoint changed");
            }
        }
        Ok(UnwrappedDatagram {
            body: &bytes[10..],
            endpoint: Some(ep),
            envelope: KcpEnvelope::UuIpv4,
        })
    } else {
        Ok(UnwrappedDatagram {
            body: bytes,
            endpoint: None,
            envelope: KcpEnvelope::Direct,
        })
    }
}

#[derive(Debug, Clone)]
pub struct KcpSegment {
    pub conversation: u32,
    pub command: u8,
    pub fragment: u8,
    pub sequence: u32,
    pub data: Vec<u8>,
}

pub fn parse_segments(bytes: &[u8]) -> Result<Vec<KcpSegment>> {
    let mut rows = Vec::new();
    let mut pos = 0usize;
    let mut conversation: Option<u32> = None;
    while pos < bytes.len() {
        if pos + 24 > bytes.len() {
            bail!("Truncated KCP header");
        }
        let conv = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
        let cmd = bytes[pos + 4];
        let frg = bytes[pos + 5];
        let sn = u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap());
        let length = u32::from_le_bytes(bytes[pos + 20..pos + 24].try_into().unwrap()) as usize;
        if !matches!(cmd, 81..=84)
            || pos + 24 + length > bytes.len()
            || (cmd != 81 && length != 0)
        {
            bail!("Invalid KCP segment");
        }
        if let Some(prev) = conversation {
            if prev != conv {
                bail!("Mixed KCP conversations");
            }
        } else {
            conversation = Some(conv);
        }
        rows.push(KcpSegment {
            conversation: conv,
            command: cmd,
            fragment: frg,
            sequence: sn,
            data: bytes[pos + 24..pos + 24 + length].to_vec(),
        });
        pos += 24 + length;
    }
    if rows.is_empty() {
        bail!("Empty KCP datagram");
    }
    Ok(rows)
}

#[inline]
pub fn kcp_relative(sn: u32, reference: i64) -> i64 {
    let diff = sn.wrapping_sub(reference as u32) as i32;
    reference + (diff as i64)
}

#[derive(Debug, Clone)]
pub struct KcpEmittedChunk {
    pub seq: u64,
    pub data: Vec<u8>,
    pub frame: u64,
    pub observed_at: String,
}

struct PendingKcpItem {
    data: Vec<u8>,
    frame: u64,
    observed_at: String,
}

pub struct KcpStream {
    pub conversation: u32,
    pub next: i64,
    gap_ms: u64,
    pending: HashMap<i64, PendingKcpItem>,
    history: HashMap<i64, Vec<u8>>,
    history_order: VecDeque<i64>,
    pending_bytes: usize,
    history_bytes: usize,
    pub offset: u64,
    pub gap_since: Option<u64>,
}

impl KcpStream {
    pub fn new(conversation: u32, first_sequence: u32, gap_ms: u64) -> Self {
        Self {
            conversation,
            next: first_sequence as i64,
            gap_ms,
            pending: HashMap::new(),
            history: HashMap::new(),
            history_order: VecDeque::new(),
            pending_bytes: 0,
            history_bytes: 0,
            offset: 0,
            gap_since: None,
        }
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn push(
        &mut self,
        row: &KcpSegment,
        frame: u64,
        observed_at: String,
        now_ms: u64,
    ) -> Result<Vec<KcpEmittedChunk>> {
        if row.conversation != self.conversation {
            bail!("KCP conversation changed; bind again");
        }
        if row.command != 81 {
            return Ok(Vec::new());
        }
        let seq = kcp_relative(row.sequence, self.next);
        if seq < self.next {
            match self.history.get(&seq) {
                Some(old) if old.as_slice() == row.data.as_slice() => return Ok(Vec::new()),
                _ => bail!("Conflicting or unverifiable KCP retransmission"),
            }
        }
        if let Some(old) = self.pending.get(&seq) {
            if old.data.as_slice() != row.data.as_slice() {
                bail!("Conflicting KCP overlap");
            }
            return Ok(Vec::new());
        }
        self.pending_bytes += row.data.len();
        self.pending.insert(
            seq,
            PendingKcpItem {
                data: row.data.clone(),
                frame,
                observed_at,
            },
        );
        if self.pending_bytes > 4 * 1024 * 1024 || self.pending.len() > 65536 {
            bail!("KCP pending buffer exceeds limit");
        }

        let mut emitted = Vec::new();
        while let Some(item) = self.pending.remove(&self.next) {
            self.pending_bytes -= item.data.len();
            self.history_bytes += item.data.len();
            self.history.insert(self.next, item.data.clone());
            self.history_order.push_back(self.next);
            self.next += 1;

            while self.history_bytes > 4 * 1024 * 1024 || self.history.len() > 65536 {
                if let Some(oldest) = self.history_order.pop_front() {
                    if let Some(removed) = self.history.remove(&oldest) {
                        self.history_bytes -= removed.len();
                    }
                } else {
                    break;
                }
            }

            let offset = self.offset;
            self.offset += item.data.len() as u64;
            emitted.push(KcpEmittedChunk {
                seq: offset,
                data: item.data,
                frame: item.frame,
                observed_at: item.observed_at,
            });
        }

        if self.pending.is_empty() {
            self.gap_since = None;
        } else if self.gap_since.is_none() {
            self.gap_since = Some(now_ms);
        }
        Ok(emitted)
    }

    pub fn tick(&self, now_ms: u64) -> Result<()> {
        if let Some(since) = self.gap_since {
            if now_ms.saturating_sub(since) >= self.gap_ms {
                bail!("Unresolved KCP gap; continuity invalid");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ParsedUdpPacket {
    pub frame: u64,
    pub time: f64,
    pub iface: u32,
    pub src: String,
    pub sport: u16,
    pub dst: String,
    pub dport: u16,
    pub endpoint: Option<KcpEndpoint>,
    pub envelope: KcpEnvelope,
    pub segments: Vec<KcpSegment>,
}

pub fn parse_udp_tsv_row(
    line: &str,
    remote: Option<&KcpEndpoint>,
    envelope: Option<KcpEnvelope>,
) -> Result<ParsedUdpPacket> {
    let trimmed = line.strip_prefix('\u{feff}').unwrap_or(line);
    let parts: Vec<&str> = trimmed.split('\t').collect();
    if parts.len() != 8 {
        bail!("Invalid UDP capture row");
    }
    let hex_clean: String = parts[7].chars().filter(|&c| c != ':').collect();
    if hex_clean.is_empty() || hex_clean.len() % 2 != 0 {
        bail!("Missing UDP payload");
    }
    let payload = hex::decode(&hex_clean).map_err(|_| anyhow!("Missing UDP payload"))?;
    let frame: u64 = parts[0]
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid UDP capture metadata"))?;
    let time: f64 = parts[1]
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid UDP capture metadata"))?;
    let iface: u32 = parts[2]
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid UDP capture metadata"))?;
    let src_ip: Ipv4Addr = parts[3]
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid UDP capture metadata"))?;
    let sport: u16 = parts[4]
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid UDP capture metadata"))?;
    let dst_ip: Ipv4Addr = parts[5]
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid UDP capture metadata"))?;
    let dport: u16 = parts[6]
        .trim()
        .parse()
        .map_err(|_| anyhow!("Invalid UDP capture metadata"))?;
    if frame < 1 || !time.is_finite() || time < 0.0 || sport == 0 || dport == 0 {
        bail!("Invalid UDP capture metadata");
    }

    let unwrapped = unwrap_datagram(&payload, remote, envelope)?;
    let segments = parse_segments(unwrapped.body)?;
    Ok(ParsedUdpPacket {
        frame,
        time,
        iface,
        src: src_ip.to_string(),
        sport,
        dst: dst_ip.to_string(),
        dport,
        endpoint: unwrapped.endpoint,
        envelope: unwrapped.envelope,
        segments,
    })
}

#[derive(Debug, Clone)]
pub struct AssembledKcpRow {
    pub sequence: u32,
    pub conversation: u32,
    pub time: f64,
    pub end: usize,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct AssembledKcpStream {
    pub cipher: Vec<u8>,
    pub rows: Vec<AssembledKcpRow>,
    pub first_sequence: u32,
    pub conversation: u32,
}

pub fn assemble_kcp_packets(packets: &[ParsedUdpPacket]) -> Result<AssembledKcpStream> {
    let mut pushes: Vec<(u32, u32, f64, Vec<u8>)> = Vec::new();
    for p in packets {
        for s in &p.segments {
            if s.command == 81 {
                pushes.push((s.conversation, s.sequence, p.time, s.data.clone()));
            }
        }
    }
    if pushes.is_empty() {
        bail!("No KCP stream data");
    }
    let conv = pushes[0].0;
    for p in packets {
        for s in &p.segments {
            if s.conversation != conv {
                bail!("Mixed KCP conversations");
            }
        }
    }
    let reference = pushes[0].1 as i64;
    let mut unique: BTreeMap<i64, (u32, f64, Vec<u8>)> = BTreeMap::new();
    for (_, seq, time, data) in pushes {
        let sn = kcp_relative(seq, reference);
        if let Some((_, _, old_data)) = unique.get(&sn) {
            if old_data.as_slice() != data.as_slice() {
                bail!("Conflicting KCP retransmission");
            }
        } else {
            unique.insert(sn, (seq, time, data));
        }
    }
    let mut rows = Vec::with_capacity(unique.len());
    let mut cipher = Vec::new();
    let mut last: Option<i64> = None;
    let mut end = 0usize;
    for (sn, (seq, time, data)) in unique {
        if let Some(prev) = last {
            if sn != prev + 1 {
                bail!("KCP gap in initialization");
            }
        }
        last = Some(sn);
        end += data.len();
        cipher.extend_from_slice(&data);
        rows.push(AssembledKcpRow {
            sequence: seq,
            conversation: conv,
            time,
            end,
            data,
        });
    }
    Ok(AssembledKcpStream {
        first_sequence: rows[0].sequence,
        conversation: conv,
        cipher,
        rows,
    })
}

//! RPC block_compressor Zstandard framing normalizer and streaming `BlockStream`,
//! matching `tools/normalize-rpc-blocks.cjs` and `modules/parsing/block-stream.cjs`.

use anyhow::{anyhow, bail, Result};
use ruzstd::StreamingDecoder;
use serde::{Deserialize, Serialize};
use std::io::Read;

use crate::ordered_cipher::DecryptedChunkMeta;

pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
pub const STREAM_LIMIT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedRecord {
    pub input_offset: usize,
    pub input_bytes: usize,
    pub compressed: bool,
    pub output_offset: usize,
    pub body_bytes: usize,
    pub method_index: u16,
}

#[derive(Debug, Clone)]
pub struct NormalizedBlocks {
    pub output: Vec<u8>,
    pub records: Vec<NormalizedRecord>,
    pub consumed_bytes: usize,
    pub tail_bytes: usize,
}

pub fn zstd_decompress_bounded(src: &[u8], expected_len: usize, max_len: usize) -> Result<Vec<u8>> {
    if expected_len > max_len {
        bail!("Invalid uncompressed body length: {expected_len}");
    }
    let mut decoder = StreamingDecoder::new(src)
        .map_err(|e| anyhow!("Zstd decoder init failed: {e}"))?;
    let mut out = Vec::with_capacity(expected_len.min(1024 * 1024));
    let mut chunk = [0u8; 8192];
    loop {
        let n = decoder
            .read(&mut chunk)
            .map_err(|e| anyhow!("Zstd decompress failed: {e}"))?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_len {
            bail!("Decompressed output exceeds maxBodyBytes");
        }
        out.extend_from_slice(&chunk[..n]);
    }
    if out.len() != expected_len {
        bail!(
            "Decompressed size mismatch: got {}, expected {expected_len}",
            out.len()
        );
    }
    Ok(out)
}

pub fn normalize_rpc_blocks(
    input: &[u8],
    max_body_bytes: usize,
    allow_incomplete_tail: bool,
) -> Result<NormalizedBlocks> {
    let mut pos = 0usize;
    let mut output_bytes = 0usize;
    let mut output = Vec::new();
    let mut records = Vec::new();

    while pos < input.len() {
        let start = pos;
        if input.len() - pos < 4 {
            if allow_incomplete_tail {
                break;
            }
            bail!("Incomplete block header");
        }
        let flags = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
        let compressed = (flags & 0x8000_0000) != 0;
        let n = (flags & 0x7fff_ffff) as usize;
        if n < 2 || n > max_body_bytes {
            bail!("Invalid or excessive body length at {pos}: {n}");
        }
        if input.len() - pos - 4 < n {
            if allow_incomplete_tail {
                break;
            }
            bail!("Incomplete block body");
        }
        let body_owned: Vec<u8>;
        let body: &[u8] = if compressed {
            if n < 5 {
                bail!("Compressed block too short");
            }
            let u = u32::from_le_bytes(input[pos + 4..pos + 8].try_into().unwrap()) as usize;
            if u < 2 || u > max_body_bytes {
                bail!("Invalid uncompressed body length");
            }
            body_owned = zstd_decompress_bounded(&input[pos + 8..pos + 4 + n], u, max_body_bytes)?;
            &body_owned
        } else {
            &input[pos + 4..pos + 4 + n]
        };

        let body_len_u32 = body.len() as u32;
        output.extend_from_slice(&body_len_u32.to_le_bytes());
        output.extend_from_slice(body);
        let method_index = u16::from_le_bytes([body[0], body[1]]);
        records.push(NormalizedRecord {
            input_offset: start,
            input_bytes: n + 4,
            compressed,
            output_offset: output_bytes,
            body_bytes: body.len(),
            method_index,
        });
        pos += 4 + n;
        output_bytes += 4 + body.len();
    }

    Ok(NormalizedBlocks {
        output,
        records,
        consumed_bytes: pos,
        tail_bytes: input.len() - pos,
    })
}

#[derive(Debug, Clone)]
pub struct EmittedRpcBlock {
    pub body: Vec<u8>,
    pub wire_sequence: u64,
    pub wire_bytes: usize,
    pub compressed: bool,
    pub record_ordinal: u64,
    pub observed_at: String,
    pub frame: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResyncReport {
    pub gap_index: usize,
    pub from_seq: u64,
    pub to_seq: u64,
    pub discarded_partial_bytes: usize,
    pub record_ordinal: u64,
    pub skipped_bytes: usize,
    pub wire_sequence: u64,
}

struct Fragment {
    start: u64,
    end: u64,
    meta: DecryptedChunkMeta,
}

#[derive(Clone)]
struct PendingResync {
    gap_index: usize,
    from_seq: u64,
    to_seq: u64,
    discarded_partial_bytes: usize,
    record_ordinal: u64,
}

pub struct BlockStream {
    buf: Vec<u8>,
    pub aligned: bool,
    pub wire_seq: Option<u64>,
    pub skipped: usize,
    pub records: u64,
    fragments: Vec<Fragment>,
    pub resyncs: usize,
    pub resync_skipped_bytes: usize,
    pub discarded_bytes: usize,
    pending_resync: Option<PendingResync>,
}

impl Default for BlockStream {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockStream {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            aligned: false,
            wire_seq: None,
            skipped: 0,
            records: 0,
            fragments: Vec::new(),
            resyncs: 0,
            resync_skipped_bytes: 0,
            discarded_bytes: 0,
            pending_resync: None,
        }
    }

    pub fn buf_len(&self) -> usize {
        self.buf.len()
    }

    pub fn resync(&mut self, gap_index: usize, from_seq: u64, to_seq: u64) -> usize {
        let discarded = self.buf.len();
        self.discarded_bytes += discarded;
        self.buf.clear();
        self.fragments.clear();
        self.wire_seq = None;
        self.aligned = false;
        self.resyncs += 1;
        self.pending_resync = Some(PendingResync {
            gap_index,
            from_seq,
            to_seq,
            discarded_partial_bytes: discarded,
            record_ordinal: self.records,
        });
        discarded
    }

    pub fn push(
        &mut self,
        bytes: &[u8],
        meta: DecryptedChunkMeta,
    ) -> Result<(Vec<EmittedRpcBlock>, Option<ResyncReport>)> {
        if self.wire_seq.is_none() {
            self.wire_seq = Some(meta.seq);
        }
        let start_seq = meta.seq;
        let end_seq = meta.seq + bytes.len() as u64;
        self.fragments.push(Fragment {
            start: start_seq,
            end: end_seq,
            meta,
        });
        self.buf.extend_from_slice(bytes);
        if self.buf.len() > STREAM_LIMIT_BYTES {
            bail!("Framing buffer exceeds 16MiB");
        }

        let mut resync_report = None;
        if !self.aligned {
            let max_off = 65536.min(self.buf.len().saturating_sub(3));
            for off in 0..max_off {
                if let Ok(r) = normalize_rpc_blocks(&self.buf[off..], STREAM_LIMIT_BYTES, true) {
                    if r.records.len() >= 3 && r.records.iter().all(|x| x.method_index < 128) {
                        if self.pending_resync.is_some() {
                            self.resync_skipped_bytes += off;
                        } else {
                            self.skipped = off;
                        }
                        self.buf.drain(0..off);
                        let new_wire = self.wire_seq.unwrap_or(0) + off as u64;
                        self.wire_seq = Some(new_wire);
                        self.aligned = true;
                        if let Some(pr) = self.pending_resync.take() {
                            resync_report = Some(ResyncReport {
                                gap_index: pr.gap_index,
                                from_seq: pr.from_seq,
                                to_seq: pr.to_seq,
                                discarded_partial_bytes: pr.discarded_partial_bytes,
                                record_ordinal: pr.record_ordinal,
                                skipped_bytes: off,
                                wire_sequence: new_wire,
                            });
                        }
                        break;
                    }
                }
            }
            if !self.aligned {
                if self.buf.len() > 256 * 1024 {
                    bail!("No validated server block boundary within 64KiB prefix");
                }
                return Ok((Vec::new(), None));
            }
        }

        let r = normalize_rpc_blocks(&self.buf, STREAM_LIMIT_BYTES, true)?;
        let base_wire = self.wire_seq.unwrap_or(0);
        let mut emitted = Vec::with_capacity(r.records.len());
        for b in &r.records {
            let start = base_wire + b.input_offset as u64;
            let end = start + b.input_bytes as u64;
            let completion = self
                .fragments
                .iter()
                .filter(|x| x.end > start && x.start < end)
                .max_by(|a, c| a.meta.observed_at.cmp(&c.meta.observed_at))
                .map(|x| &x.meta);
            let (observed_at, frame) = match completion {
                Some(m) => (m.observed_at.clone(), m.frame),
                None => (String::new(), 0),
            };
            let body = r.output[b.output_offset + 4..b.output_offset + 4 + b.body_bytes].to_vec();
            let ordinal = self.records;
            self.records += 1;
            emitted.push(EmittedRpcBlock {
                body,
                wire_sequence: start,
                wire_bytes: b.input_bytes,
                compressed: b.compressed,
                record_ordinal: ordinal,
                observed_at,
                frame,
            });
        }
        self.buf.drain(0..r.consumed_bytes);
        let new_wire = base_wire + r.consumed_bytes as u64;
        self.wire_seq = Some(new_wire);
        self.fragments.retain(|x| x.end > new_wire);
        Ok((emitted, resync_report))
    }
}

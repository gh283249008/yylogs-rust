//! Offline / midstream RC4 state alignment matching `tools/align-rc4-late-state.cjs`.
//! Searches bounded cursor & discarded-prefix space against a live/captured RC4 snapshot
//! and validates unique framing + protobuf schema round-trip.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::block_stream::{normalize_rpc_blocks, NormalizedBlocks};
use crate::rc4::Rc4State;

#[derive(Debug, Clone)]
pub struct AlignmentSearchBounds {
    pub min_cursor: usize,
    pub max_cursor: usize,
    pub max_prefix: usize,
    pub max_body_bytes: usize,
    pub min_records: usize,
    pub max_candidates: usize,
    pub max_probe_pairs: u64,
}

impl Default for AlignmentSearchBounds {
    fn default() -> Self {
        Self {
            min_cursor: 0,
            max_cursor: 0,
            max_prefix: 256,
            max_body_bytes: 16 * 1024 * 1024,
            min_records: 6,
            max_candidates: 32,
            max_probe_pairs: 300_000_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FramingCandidate {
    pub cursor: usize,
    pub discarded_prefix_bytes: usize,
    pub plain: Vec<u8>,
    pub normalized: NormalizedBlocks,
}

#[derive(Debug, Clone)]
pub struct CandidateSearchResult {
    pub candidates: Vec<FramingCandidate>,
    pub probes: u64,
    pub header_matches: u64,
}

pub fn find_alignment_candidates(
    snapshot: &Rc4State,
    cipher: &[u8],
    bounds: &AlignmentSearchBounds,
) -> Result<CandidateSearchResult> {
    snapshot.validate()?;
    if bounds.max_cursor < bounds.min_cursor
        || bounds.max_cursor > 64 * 1024 * 1024
        || cipher.len() > 32 * 1024 * 1024
        || bounds.min_records < 3
    {
        bail!("Search exceeds explicit memory/safety bounds");
    }
    let prefix = bounds.max_prefix.min(cipher.len().saturating_sub(10));
    let probe_pairs = ((bounds.max_cursor - bounds.min_cursor + 1) as u64) * ((prefix + 1) as u64);
    if probe_pairs > bounds.max_probe_pairs {
        bail!("Probe budget exceeded; narrow snapshot byte bounds or prefix range");
    }

    // Build contiguous keystream covering [snapshot - max_cursor .. snapshot + forward].
    let forward = cipher.len().saturating_sub(bounds.min_cursor);
    let total_key = bounds.max_cursor + forward;
    let mut key = vec![0u8; total_key];
    {
        let mut s = snapshot.clone();
        for n in (0..bounds.max_cursor).rev() {
            key[n] = s.backstep();
        }
    }
    {
        let mut s = snapshot.clone();
        for n in bounds.max_cursor..total_key {
            key[n] = s.step();
        }
    }

    let mut result = Vec::new();
    let mut probes = 0u64;
    let mut header_matches = 0u64;

    for cursor in bounds.min_cursor..=bounds.max_cursor {
        let shift = bounds.max_cursor - cursor;
        for off in 0..=prefix {
            probes += 1;
            let at = shift + off;
            if at + 6 > key.len() || off + 6 > cipher.len() {
                continue;
            }
            let b0 = cipher[off] ^ key[at];
            let b1 = cipher[off + 1] ^ key[at + 1];
            let b2 = cipher[off + 2] ^ key[at + 2];
            let b3 = cipher[off + 3] ^ key[at + 3];
            let word = u32::from_le_bytes([b0, b1, b2, b3]);
            let n = (word & 0x7fff_ffff) as usize;
            let compressed = (word & 0x8000_0000) != 0;
            if n < 2 || n > bounds.max_body_bytes || n > cipher.len() - off - 4 {
                continue;
            }
            if compressed {
                if n < 9 || at + 12 > key.len() || off + 12 > cipher.len() {
                    continue;
                }
                if (cipher[off + 8] ^ key[at + 8]) != 0x28
                    || (cipher[off + 9] ^ key[at + 9]) != 0xb5
                    || (cipher[off + 10] ^ key[at + 10]) != 0x2f
                    || (cipher[off + 11] ^ key[at + 11]) != 0xfd
                {
                    continue;
                }
            } else {
                let m0 = cipher[off + 4] ^ key[at + 4];
                let m1 = cipher[off + 5] ^ key[at + 5];
                if u16::from_le_bytes([m0, m1]) >= 128 {
                    continue;
                }
            }

            header_matches += 1;
            let mut plain = vec![0u8; cipher.len() - off];
            for i in off..cipher.len() {
                plain[i - off] = cipher[i] ^ key[shift + i];
            }
            if let Ok(normalized) = normalize_rpc_blocks(&plain, bounds.max_body_bytes, true) {
                if normalized.records.len() < bounds.min_records
                    || normalized.records.iter().any(|r| r.method_index >= 128)
                {
                    continue;
                }
                result.push(FramingCandidate {
                    cursor,
                    discarded_prefix_bytes: off,
                    plain,
                    normalized,
                });
                if result.len() > bounds.max_candidates {
                    bail!("Too many framing candidates; require tighter bounds");
                }
                break; // Earliest fully validated framing prefix suffices for this cursor.
            }
        }
    }

    Ok(CandidateSearchResult {
        candidates: result,
        probes,
        header_matches,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlignmentAnchor {
    pub cursor_at_snapshot: usize,
    pub discarded_prefix_bytes: usize,
    pub records: usize,
    pub tail_bytes: usize,
    pub state_at_start: Rc4State,
    pub state_sha256: String,
    pub normalized_sha256: String,
    pub round_trip: bool,
}

#[derive(Debug, Clone)]
pub struct AlignmentOutcome {
    pub unique: bool,
    pub probes: u64,
    pub header_matches: u64,
    pub framing_candidates: usize,
    pub validated_count: usize,
    pub anchor: Option<AlignmentAnchor>,
}

/// Runs bounded midstream alignment and calls `verify_bodies` on each framing candidate.
/// `verify_bodies` receives the slice of raw RPC record bodies (each starting with 2-byte method index).
pub fn align_late_state<F>(
    snapshot: &Rc4State,
    cipher: &[u8],
    bounds: &AlignmentSearchBounds,
    mut verify_bodies: F,
) -> Result<AlignmentOutcome>
where
    F: FnMut(&[&[u8]]) -> bool,
{
    let found = find_alignment_candidates(snapshot, cipher, bounds)?;
    let mut validated: Vec<FramingCandidate> = Vec::new();
    for cand in found.candidates {
        let bodies: Vec<&[u8]> = cand
            .normalized
            .records
            .iter()
            .map(|r| &cand.normalized.output[r.output_offset + 4..r.output_offset + 4 + r.body_bytes])
            .collect();
        if verify_bodies(&bodies) {
            validated.push(cand);
        }
    }
    let framing_candidates = validated.len();
    if validated.len() == 1 {
        let a = validated.into_iter().next().unwrap();
        let mut state_at_start = snapshot.clone();
        state_at_start.rewind(a.cursor);
        let mut round = state_at_start.clone();
        round.advance(a.cursor);
        let round_trip = round == *snapshot;
        if !round_trip {
            bail!("State reversal roundtrip failed");
        }
        let state_sha256 = state_at_start.json_sha256();
        let normalized_sha256 = hex::encode(Sha256::digest(&a.normalized.output));
        Ok(AlignmentOutcome {
            unique: true,
            probes: found.probes,
            header_matches: found.header_matches,
            framing_candidates,
            validated_count: 1,
            anchor: Some(AlignmentAnchor {
                cursor_at_snapshot: a.cursor,
                discarded_prefix_bytes: a.discarded_prefix_bytes,
                records: a.normalized.records.len(),
                tail_bytes: a.normalized.tail_bytes,
                state_at_start,
                state_sha256,
                normalized_sha256,
                round_trip,
            }),
        })
    } else {
        Ok(AlignmentOutcome {
            unique: false,
            probes: found.probes,
            header_matches: found.header_matches,
            framing_candidates,
            validated_count: validated.len(),
            anchor: None,
        })
    }
}

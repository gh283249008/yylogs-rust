//! Offline/live RC4 state primitives matching `tools/rc4-state-offline.cjs` 1:1.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_RC4_VTABLE: u64 = 0x145b7ff98;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rc4State {
    pub i: u8,
    pub j: u8,
    #[serde(rename = "S")]
    pub s: Vec<u8>,
}

impl Rc4State {
    /// Validates that `s` is a permutation of `0..=255`.
    pub fn validate(&self) -> Result<()> {
        if self.s.len() != 256 {
            bail!("State is not a permutation of 0..255 (len={})", self.s.len());
        }
        let mut seen = [false; 256];
        for &v in &self.s {
            if seen[v as usize] {
                bail!("State is not a permutation of 0..255 (duplicate {v})");
            }
            seen[v as usize] = true;
        }
        Ok(())
    }

    /// Parses the exact 0x410-byte native C++ RC4 object dumped from game memory.
    pub fn from_native_object(bytes: &[u8], expected_vtable: Option<u64>) -> Result<Self> {
        if bytes.len() != 0x410 {
            bail!(
                "Expected exact 0x410-byte native RC4 object, got 0x{:x}",
                bytes.len()
            );
        }
        let vtable = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        if let Some(exp) = expected_vtable {
            if vtable != exp {
                bail!(
                    "Unexpected RC4 object vtable: got 0x{vtable:x}, expected 0x{exp:x}"
                );
            }
        }
        let i_u32 = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let j_u32 = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        if i_u32 > 255 || j_u32 > 255 {
            bail!("Invalid RC4 indices: i={i_u32}, j={j_u32}");
        }
        let mut s = Vec::with_capacity(256);
        for n in 0..256 {
            let off = 16 + n * 4;
            let v = u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
            if v > 255 {
                bail!("State is not a permutation of 0..255 (entry {n}={v})");
            }
            s.push(v as u8);
        }
        let state = Self {
            i: i_u32 as u8,
            j: j_u32 as u8,
            s,
        };
        state.validate()?;
        Ok(state)
    }

    /// Standard RC4 KSA (for unit tests).
    pub fn from_key(key: &[u8]) -> Result<Self> {
        if key.is_empty() {
            bail!("Empty key");
        }
        let mut s: Vec<u8> = (0..=255u8).collect();
        let mut j: u8 = 0;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        Ok(Self { i: 0, j: 0, s })
    }

    #[inline(always)]
    pub fn step(&mut self) -> u8 {
        self.i = self.i.wrapping_add(1);
        let ii = self.i as usize;
        self.j = self.j.wrapping_add(self.s[ii]);
        let jj = self.j as usize;
        self.s.swap(ii, jj);
        let idx = self.s[ii].wrapping_add(self.s[jj]) as usize;
        self.s[idx]
    }

    #[inline(always)]
    pub fn backstep(&mut self) -> u8 {
        let ii = self.i as usize;
        let jj = self.j as usize;
        let idx = self.s[ii].wrapping_add(self.s[jj]) as usize;
        let k = self.s[idx];
        self.s.swap(ii, jj);
        self.j = self.j.wrapping_sub(self.s[ii]);
        self.i = self.i.wrapping_sub(1);
        k
    }

    pub fn crypt(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            out.push(b ^ self.step());
        }
        out
    }

    pub fn crypt_in_place(&mut self, data: &mut [u8]) {
        for b in data.iter_mut() {
            *b ^= self.step();
        }
    }

    pub fn advance(&mut self, count: usize) {
        for _ in 0..count {
            let _ = self.step();
        }
    }

    pub fn rewind(&mut self, count: usize) {
        for _ in 0..count {
            let _ = self.backstep();
        }
    }

    pub fn decrypt_preceding(&mut self, ciphertext: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; ciphertext.len()];
        for n in (0..ciphertext.len()).rev() {
            out[n] = ciphertext[n] ^ self.backstep();
        }
        out
    }

    pub fn json_sha256(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        hex::encode(Sha256::digest(&bytes))
    }
}

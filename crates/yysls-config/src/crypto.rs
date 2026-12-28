use anyhow::{anyhow, bail, Result};
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

/// Full lowercase hex SHA-256 digest.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// First 16 lowercase hex chars of SHA-256 (standard actor/space hash across 0.5.12).
pub fn sha256_16(data: &[u8]) -> String {
    let full = sha256_hex(data);
    full[..16].to_string()
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn parse_hex_rva(s: &str) -> Result<u64> {
    let stripped = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .ok_or_else(|| anyhow!("invalid hex RVA: {s}"))?;
    if stripped.is_empty() || stripped.len() > 8 {
        bail!("invalid hex RVA length: {s}");
    }
    let v = u64::from_str_radix(stripped, 16)?;
    if v < 4096 {
        bail!("RVA below 0x1000: {s}");
    }
    Ok(v)
}

/// Standard ASN.1 DER SubjectPublicKeyInfo prefix for Ed25519 (OID 1.3.101.112).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub fn parse_ed25519_spki_pem(pem: &str) -> Result<VerifyingKey> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body.as_bytes())
        .map_err(|e| anyhow!("invalid PEM base64: {e}"))?;
    if der.len() != 44 || der[..12] != ED25519_SPKI_PREFIX {
        bail!("unsupported Ed25519 SPKI PEM structure");
    }
    let key_bytes: [u8; 32] = der[12..44].try_into().unwrap();
    VerifyingKey::from_bytes(&key_bytes).map_err(|e| anyhow!("invalid Ed25519 key: {e}"))
}

pub fn verify_ed25519_spki_pem(pem: &str, message: &[u8], signature_b64: &str) -> Result<()> {
    let key = parse_ed25519_spki_pem(pem)?;
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(signature_b64.trim().as_bytes())
        .map_err(|e| anyhow!("invalid signature base64: {e}"))?;
    if sig_bytes.len() != 64 {
        bail!("invalid Ed25519 signature length: {}", sig_bytes.len());
    }
    let sig_arr: [u8; 64] = sig_bytes.try_into().unwrap();
    let sig = Signature::from_bytes(&sig_arr);
    key.verify(message, &sig)
        .map_err(|_| anyhow!("Ed25519 signature verification failed"))
}

/// Builds an Ed25519 SPKI PEM public key from a 32-byte seed (used for deterministic signing tests).
pub fn ed25519_spki_pem_from_seed(seed: [u8; 32]) -> String {
    let signing = SigningKey::from_bytes(&seed);
    let mut der = Vec::with_capacity(44);
    der.extend_from_slice(&ED25519_SPKI_PREFIX);
    der.extend_from_slice(signing.verifying_key().as_bytes());
    let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
    format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")
}

/// Signs `message` with a 32-byte Ed25519 seed and returns base64 signature.
pub fn sign_ed25519_seed(seed: [u8; 32], message: &[u8]) -> String {
    let signing = SigningKey::from_bytes(&seed);
    let sig = signing.sign(message);
    base64::engine::general_purpose::STANDARD.encode(sig.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_0512_ed25519_public_key() {
        let pem = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAUNsDIDsZjw6GP/vnmFGZzQVemOorlGUdbCJTc1qYSBI=\n-----END PUBLIC KEY-----\n";
        let key = parse_ed25519_spki_pem(pem).expect("valid SPKI PEM");
        assert_eq!(key.as_bytes().len(), 32);
    }

    #[test]
    fn sha256_16_matches_node() {
        assert_eq!(sha256_16(b"test"), "9f86d081884c7d65");
    }
}

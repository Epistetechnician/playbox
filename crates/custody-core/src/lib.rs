#![forbid(unsafe_code)]
//! Shared custody primitives: deterministic encodings, SHA-256 digests,
//! RFC 9162 Merkle proofs, claim ceilings, and hybrid signatures.

pub mod canonical;
pub mod claim;
pub mod merkle;
pub mod pq;
pub mod signature;
pub mod v1;

use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum CustodyError {
    #[error("{0}")]
    Malformed(String),
    #[error("serialization error: {0}")]
    Serialization(String),
}

impl From<serde_json::Error> for CustodyError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialization(value.to_string())
    }
}

pub type Result<T> = std::result::Result<T, CustodyError>;

pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}

pub fn unhex_vec(text: &str) -> Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return Err(CustodyError::Malformed(
            "hex must be ASCII and even-length".into(),
        ));
    }
    (0..text.len() / 2)
        .map(|i| {
            u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)
                .map_err(|e| CustodyError::Malformed(format!("invalid hex: {e}")))
        })
        .collect()
}

pub fn unhex<const N: usize>(text: &str) -> Result<[u8; N]> {
    unhex_vec(text)?
        .try_into()
        .map_err(|_| CustodyError::Malformed(format!("expected {} hex chars", N * 2)))
}

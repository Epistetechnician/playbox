//! Byte-compatible custody-v1 adapters for the divergent legacy schemas found
//! during the fleet inventory. These adapters intentionally preserve historical
//! bytes; they are not a single new canonical format.

use crate::canonical::{self, sha256_bytes, sha256_hex};
use crate::Result;
use serde_json::Value;

pub const PLAYBOX_GATE_BODY_DOMAIN: &[u8] = b"playbox.attested_gate.v1.body\n";
pub const PLAYBOX_GATE_SIG_DOMAIN: &[u8] = b"playbox.attested_gate.v1.sig\n";
pub const PLAYBOX_GATE_PQ_CTX: &[u8] = b"playbox.attested_gate.pq.v1";
pub const PLAYBOX_GATE_HASH_CTX: &[u8] = b"playbox.attested_gate.hash.v1";
pub const CADUCEUS_ENTRY_DOMAIN: &str = "caduceus.ledger.entry.v1";

/// BLAKE3(domain || len(part0):u64be || part0 || ...), the legacy playbox
/// record/history construction.
#[must_use]
pub fn playbox_blake3_hash_parts(domain: &str, parts: &[&[u8]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(domain.as_bytes());
    for part in parts {
        h.update(&(part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.finalize().into()
}

/// SHA-256(domain || exact-json-bytes). Callers must pass the exact legacy
/// serialization; in particular Rust struct field order is significant.
#[must_use]
pub fn sha256_domain_exact_json(domain: &[u8], exact_json: &[u8]) -> String {
    let mut bytes = Vec::with_capacity(domain.len() + exact_json.len());
    bytes.extend_from_slice(domain);
    bytes.extend_from_slice(exact_json);
    sha256_hex(&bytes)
}

#[must_use]
pub fn playbox_gate_body_digest(exact_json: &[u8]) -> String {
    sha256_domain_exact_json(PLAYBOX_GATE_BODY_DOMAIN, exact_json)
}

#[must_use]
pub fn playbox_gate_sig_message(bundle_digest_hex: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(PLAYBOX_GATE_SIG_DOMAIN.len() + bundle_digest_hex.len());
    out.extend_from_slice(PLAYBOX_GATE_SIG_DOMAIN);
    out.extend_from_slice(bundle_digest_hex.as_bytes());
    out
}

/// formasec/kernel v1 component, spec, policy, and receipt digest: SHA-256 over
/// compact key-sorted UTF-8 JSON, equivalent to Python `ensure_ascii=False`.
pub fn formasec_digest(value: &Value) -> Result<String> {
    canonical::digest_json(value)
}

/// formasec receipt identity: digest of the receipt object with `id` removed.
pub fn formasec_receipt_id(receipt: &Value) -> Result<String> {
    let mut obj = receipt
        .as_object()
        .cloned()
        .ok_or_else(|| crate::CustodyError::Malformed("receipt must be an object".into()))?;
    obj.remove("id");
    formasec_digest(&Value::Object(obj))
}

/// caduceus ledger entry digest. This strict profile rejects floats and uses
/// ASCII-escaped canonical JSON under `sha256(domain || 0x00 || canonical)`.
pub fn caduceus_entry_digest(seq: u64, kind: &str, prev: &str, body: &Value) -> Result<String> {
    canonical::domain_digest_json(
        CADUCEUS_ENTRY_DOMAIN,
        &serde_json::json!({"seq": seq, "kind": kind, "prev": prev, "body": body}),
    )
}

/// formasec execution-journal v1 entry hash: SHA-256(prev_hex || compact
/// key-sorted JSON body), with no domain separator.
pub fn formasec_journal_hash(prev_hex: &str, body: &Value) -> Result<String> {
    let mut bytes = prev_hex.as_bytes().to_vec();
    bytes.extend_from_slice(&canonical::canonical_json_bytes(body)?);
    Ok(sha256_hex(&bytes))
}

/// holdout-ledger v1 initial head: SHA-256("ledger/v1/n={n}/delta={delta}").
#[must_use]
pub fn holdout_initial_head(n: usize, delta: &str) -> [u8; 32] {
    sha256_bytes(format!("ledger/v1/n={n}/delta={delta}").as_bytes())
}

/// holdout-ledger v1 rolling update: SHA-256(head || compact-json([bits,verdict])).
pub fn holdout_chain_update(head: &[u8; 32], bits_and_verdict: &Value) -> Result<[u8; 32]> {
    let body = canonical::canonical_json_bytes(bits_and_verdict)?;
    let mut bytes = Vec::with_capacity(32 + body.len());
    bytes.extend_from_slice(head);
    bytes.extend_from_slice(&body);
    Ok(sha256_bytes(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gate_adapter_uses_exact_bytes_and_domain() {
        assert_eq!(
            playbox_gate_sig_message("ab"),
            b"playbox.attested_gate.v1.sig\nab".to_vec()
        );
        assert_eq!(playbox_gate_body_digest(b"{}").len(), 64);
    }

    #[test]
    fn formasec_receipt_id_removes_id_before_digesting() {
        let r = json!({"a": 1, "id": "x"});
        assert_eq!(
            formasec_receipt_id(&r).unwrap(),
            formasec_digest(&json!({"a": 1})).unwrap()
        );
    }
}

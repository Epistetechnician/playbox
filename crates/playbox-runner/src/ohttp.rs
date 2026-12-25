//! RFC 9458-style Oblivious HTTP (OHTTP) wire encapsulation and RFC 9292 Binary HTTP (BHTTP)
//! serialization with constant-size zero-byte wire padding.
//!
//! # Wire Format
//!
//! ## BHTTP Known-Length Request (RFC 9292 Section 3.4 & 3.8)
//! - Framing Indicator: varint `0x00` (Known-Length Request)
//! - Request Control Data: length-prefixed `method`, `scheme`, `authority`, `path`
//! - Known-Length Field Section: byte-length-prefixed sequence of `(name, value)` pairs
//! - Known-Length Content: byte-length-prefixed body bytes
//! - Known-Length Trailers: `0x00` (empty)
//! - Padding: trailing `0x00` bytes up to the target bucket multiple (any non-zero trailing byte
//!   fails closed on decode).
//!
//! ## OHTTP Encapsulated Request (RFC 9458-style, `application/ohttp-req`)
//! - `[0]`         `key_id: u8`
//! - `[1..3]`      `kem_id: u16` (BE) = `0x0020` (X25519)
//! - `[3..5]`      `kdf_id: u16` (BE) = `0xFF01` (BLAKE3-KDF)
//! - `[5..7]`      `aead_id: u16` (BE) = `0xFF01` (BLAKE3-XOF-EtM-256)
//! - `[7..39]`     `enc: [u8; 32]` (ephemeral X25519 public key)
//! - `[39..N-32]`  `ciphertext` (stream-encrypted padded BHTTP plaintext, same byte length)
//! - `[N-32..N]`   `tag: [u8; 32]` (keyed BLAKE3 MAC over header || enc || len || ciphertext)
//!
//! Total fixed envelope overhead is [`OHTTP_ENVELOPE_OVERHEAD`] (71 bytes). When encapsulated via
//! [`encapsulate_bhttp_request`] with `pad_to_bucket_bytes > 0`, the BHTTP plaintext is padded with
//! zero bytes such that the **entire encrypted wire body** has length equal to an exact multiple of
//! `pad_to_bucket_bytes`, defeating packet-size fingerprinting at the OHTTP relay and network layer.

use anyhow::{anyhow, bail, Result};
use x25519_dalek::{PublicKey, StaticSecret};

/// RFC 9458 media type for encapsulated OHTTP requests.
pub const OHTTP_MEDIA_TYPE: &str = "application/ohttp-req";

/// RFC 9180 DHKEM(X25519) KEM identifier.
pub const OHTTP_KEM_X25519: u16 = 0x0020;
/// BLAKE3 transcript KDF identifier (private-use range).
pub const OHTTP_KDF_BLAKE3: u16 = 0xFF01;
/// BLAKE3-XOF Encrypt-then-MAC (256-bit tag) AEAD identifier (private-use range).
pub const OHTTP_AEAD_BLAKE3_STREAM: u16 = 0xFF01;

/// Fixed 7-byte OHTTP header: `key_id(1) || kem_id(2) || kdf_id(2) || aead_id(2)`.
pub const OHTTP_HEADER_LEN: usize = 7;
/// Ephemeral X25519 public key length in bytes.
pub const OHTTP_ENC_LEN: usize = 32;
/// Keyed BLAKE3 authentication tag length in bytes.
pub const OHTTP_TAG_LEN: usize = 32;
/// Total fixed byte overhead of an OHTTP envelope (`7 + 32 + 32 = 71`).
pub const OHTTP_ENVELOPE_OVERHEAD: usize = OHTTP_HEADER_LEN + OHTTP_ENC_LEN + OHTTP_TAG_LEN;

const BHTTP_KNOWN_LENGTH_REQUEST: u64 = 0x00;

/// Structured HTTP request serialized inside RFC 9292 Binary HTTP (BHTTP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BhttpRequest {
    pub method: String,
    pub scheme: String,
    pub authority: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Draw 32 bytes of OS randomness without unsafe code or extra crate dependencies.
fn random_bytes_32() -> Result<[u8; 32]> {
    let mut b = [0u8; 32];
    let mut f = std::fs::File::open("/dev/urandom")
        .map_err(|e| anyhow!("failed to open /dev/urandom for OHTTP keygen: {e}"))?;
    std::io::Read::read_exact(&mut f, &mut b)
        .map_err(|e| anyhow!("failed to read OS entropy for OHTTP keygen: {e}"))?;
    Ok(b)
}

/// Generate a fresh X25519 gateway keypair `(secret, public_bytes)`.
///
/// # Errors
///
/// Fails if OS randomness cannot be read.
pub fn generate_keypair() -> Result<(StaticSecret, [u8; 32])> {
    let secret = StaticSecret::from(random_bytes_32()?);
    let public = PublicKey::from(&secret).to_bytes();
    Ok((secret, public))
}

/// Parse a 64-character hex-encoded 32-byte X25519 public key.
///
/// # Errors
///
/// Fails if the string is not exactly 64 valid ASCII hex characters.
pub fn parse_pubkey_hex(hex: &str) -> Result<[u8; 32]> {
    let s = hex.trim();
    if s.len() != 64 {
        bail!(
            "OHTTP gateway public key hex must be exactly 64 hex chars (32 bytes), got {} chars",
            s.len()
        );
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[2 * i])
            .ok_or_else(|| anyhow!("invalid hex byte in OHTTP gateway public key"))?;
        let lo = hex_nibble(bytes[2 * i + 1])
            .ok_or_else(|| anyhow!("invalid hex byte in OHTTP gateway public key"))?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

/// Encode a 32-byte X25519 public key as lowercase 64-character hex.
#[must_use]
pub fn encode_pubkey_hex(pubkey: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in pubkey {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// RFC 9000 Section 16 / RFC 9292 variable-length integer encoder.
fn encode_varint(val: u64, out: &mut Vec<u8>) -> Result<()> {
    if val < (1 << 6) {
        out.push(val as u8);
    } else if val < (1 << 14) {
        let v = (val as u16) | 0x4000;
        out.extend_from_slice(&v.to_be_bytes());
    } else if val < (1 << 30) {
        let v = (val as u32) | 0x8000_0000;
        out.extend_from_slice(&v.to_be_bytes());
    } else if val < (1 << 62) {
        let v = val | 0xC000_0000_0000_0000;
        out.extend_from_slice(&v.to_be_bytes());
    } else {
        bail!("BHTTP varint overflow: {val}");
    }
    Ok(())
}

/// RFC 9000 Section 16 / RFC 9292 variable-length integer decoder.
fn decode_varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let Some(&first) = buf.get(*pos) else {
        bail!("truncated BHTTP varint");
    };
    let prefix = first >> 6;
    let len = 1usize << prefix;
    if *pos + len > buf.len() {
        bail!("truncated BHTTP varint (need {len} bytes)");
    }
    let val = match len {
        1 => u64::from(first & 0x3F),
        2 => {
            let b = [first & 0x3F, buf[*pos + 1]];
            u64::from(u16::from_be_bytes(b))
        }
        4 => {
            let b = [first & 0x3F, buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]];
            u64::from(u32::from_be_bytes(b))
        }
        8 => {
            let b = [
                first & 0x3F,
                buf[*pos + 1],
                buf[*pos + 2],
                buf[*pos + 3],
                buf[*pos + 4],
                buf[*pos + 5],
                buf[*pos + 6],
                buf[*pos + 7],
            ];
            u64::from_be_bytes(b)
        }
        _ => unreachable!(),
    };
    *pos += len;
    Ok(val)
}

fn encode_bytes(data: &[u8], out: &mut Vec<u8>) -> Result<()> {
    encode_varint(u64::try_from(data.len())?, out)?;
    out.extend_from_slice(data);
    Ok(())
}

fn decode_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let len = usize::try_from(decode_varint(buf, pos)?)
        .map_err(|_| anyhow!("BHTTP length exceeds usize"))?;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| anyhow!("BHTTP length overflow"))?;
    if end > buf.len() {
        bail!("truncated BHTTP byte slice (need {len} bytes)");
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

fn decode_utf8(buf: &[u8], pos: &mut usize) -> Result<String> {
    let bytes = decode_bytes(buf, pos)?;
    std::str::from_utf8(bytes)
        .map(std::string::ToString::to_string)
        .map_err(|_| anyhow!("invalid UTF-8 in BHTTP field"))
}

/// Encode `req` into RFC 9292 Known-Length Request bytes, adding zero-byte padding so that
/// `encoded.len() + wire_overhead` is a multiple of `pad_to_bucket_bytes` (when non-zero).
fn encode_bhttp_inner(
    req: &BhttpRequest,
    pad_to_bucket_bytes: usize,
    wire_overhead: usize,
) -> Result<Vec<u8>> {
    if req.method.is_empty() {
        bail!("BHTTP request method must not be empty");
    }
    let mut field_section = Vec::new();
    for (k, v) in &req.headers {
        encode_bytes(k.as_bytes(), &mut field_section)?;
        encode_bytes(v.as_bytes(), &mut field_section)?;
    }

    let mut out = Vec::with_capacity(
        64 + req.method.len()
            + req.scheme.len()
            + req.authority.len()
            + req.path.len()
            + field_section.len()
            + req.body.len(),
    );
    // Framing Indicator = 0x00 (Known-Length Request).
    encode_varint(BHTTP_KNOWN_LENGTH_REQUEST, &mut out)?;
    // Request Control Data.
    encode_bytes(req.method.as_bytes(), &mut out)?;
    encode_bytes(req.scheme.as_bytes(), &mut out)?;
    encode_bytes(req.authority.as_bytes(), &mut out)?;
    encode_bytes(req.path.as_bytes(), &mut out)?;
    // Known-Length Field Section (Headers).
    encode_bytes(&field_section, &mut out)?;
    // Known-Length Content (Body).
    encode_bytes(&req.body, &mut out)?;
    // Known-Length Trailers (empty).
    encode_varint(0, &mut out)?;

    // RFC 9292 Section 3.8: zero-byte padding to constant bucket multiple.
    if pad_to_bucket_bytes > 0 {
        let total = out
            .len()
            .checked_add(wire_overhead)
            .ok_or_else(|| anyhow!("BHTTP padding length overflow"))?;
        let rem = total % pad_to_bucket_bytes;
        let pad_len = if rem == 0 {
            0
        } else {
            pad_to_bucket_bytes - rem
        };
        out.resize(out.len() + pad_len, 0u8);
    }

    Ok(out)
}

/// Serialize an HTTP request into RFC 9292 Binary HTTP (BHTTP) with zero-byte wire padding up to
/// an exact multiple of `pad_to_bucket_bytes` (or unpadded when `pad_to_bucket_bytes == 0`).
///
/// # Errors
///
/// Fails if `req.method` is empty or any field exceeds varint bounds.
pub fn encode_bhttp_request(req: &BhttpRequest, pad_to_bucket_bytes: usize) -> Result<Vec<u8>> {
    encode_bhttp_inner(req, pad_to_bucket_bytes, 0)
}

/// Deserialize an RFC 9292 Binary HTTP (BHTTP) Known-Length Request, stripping trailing zero-byte
/// padding and failing closed on any non-zero trailing byte or truncation.
///
/// # Errors
///
/// Fails if the framing indicator is unsupported, fields are truncated/non-UTF-8, or any trailing
/// padding byte is non-zero.
pub fn decode_bhttp_request(wire: &[u8]) -> Result<BhttpRequest> {
    let mut pos = 0usize;
    let framing = decode_varint(wire, &mut pos)?;
    if framing != BHTTP_KNOWN_LENGTH_REQUEST {
        bail!("unsupported BHTTP framing indicator 0x{framing:02x} (expected 0x00)");
    }

    let method = decode_utf8(wire, &mut pos)?;
    if method.is_empty() {
        bail!("empty BHTTP method");
    }
    let scheme = decode_utf8(wire, &mut pos)?;
    let authority = decode_utf8(wire, &mut pos)?;
    let path = decode_utf8(wire, &mut pos)?;

    let field_bytes = decode_bytes(wire, &mut pos)?;
    let mut fpos = 0usize;
    let mut headers = Vec::new();
    while fpos < field_bytes.len() {
        let name = decode_utf8(field_bytes, &mut fpos)?;
        let val = decode_utf8(field_bytes, &mut fpos)?;
        headers.push((name, val));
    }

    let body = decode_bytes(wire, &mut pos)?.to_vec();

    // Known-Length Trailers section (skip valid trailers if present).
    let trailer_bytes = decode_bytes(wire, &mut pos)?;
    let mut tpos = 0usize;
    while tpos < trailer_bytes.len() {
        let _ = decode_utf8(trailer_bytes, &mut tpos)?;
        let _ = decode_utf8(trailer_bytes, &mut tpos)?;
    }

    // RFC 9292 Section 3.8: all remaining bytes MUST be 0x00 padding.
    if wire[pos..].iter().any(|&b| b != 0) {
        bail!("malformed BHTTP padding: non-zero trailing byte");
    }

    Ok(BhttpRequest {
        method,
        scheme,
        authority,
        path,
        headers,
        body,
    })
}

fn build_header(key_id: u8) -> [u8; OHTTP_HEADER_LEN] {
    let kem = OHTTP_KEM_X25519.to_be_bytes();
    let kdf = OHTTP_KDF_BLAKE3.to_be_bytes();
    let aead = OHTTP_AEAD_BLAKE3_STREAM.to_be_bytes();
    [key_id, kem[0], kem[1], kdf[0], kdf[1], aead[0], aead[1]]
}

fn derive_ohttp_keys(
    header: &[u8; OHTTP_HEADER_LEN],
    enc: &[u8; OHTTP_ENC_LEN],
    gateway_pubkey: &[u8; 32],
    shared_secret: &[u8; 32],
) -> ([u8; 32], [u8; 32]) {
    let mut kdf = blake3::Hasher::new_derive_key("playbox.ohttp.v1.kdf");
    kdf.update(header);
    kdf.update(enc);
    kdf.update(gateway_pubkey);
    kdf.update(shared_secret);
    let prk = *kdf.finalize().as_bytes();

    let mut enc_h = blake3::Hasher::new_keyed(&prk);
    enc_h.update(b"enc-stream-v1");
    let enc_key = *enc_h.finalize().as_bytes();

    let mut mac_h = blake3::Hasher::new_keyed(&prk);
    mac_h.update(b"auth-tag-v1");
    let mac_key = *mac_h.finalize().as_bytes();

    (enc_key, mac_key)
}

fn apply_keystream(
    enc_key: &[u8; 32],
    header: &[u8; OHTTP_HEADER_LEN],
    enc: &[u8; OHTTP_ENC_LEN],
    data: &[u8],
) -> Vec<u8> {
    let mut xof = blake3::Hasher::new_keyed(enc_key);
    xof.update(header);
    xof.update(enc);
    let mut reader = xof.finalize_xof();
    let mut out = vec![0u8; data.len()];
    reader.fill(&mut out);
    for (o, &d) in out.iter_mut().zip(data.iter()) {
        *o ^= d;
    }
    out
}

fn compute_auth_tag(
    mac_key: &[u8; 32],
    header: &[u8; OHTTP_HEADER_LEN],
    enc: &[u8; OHTTP_ENC_LEN],
    ciphertext: &[u8],
) -> [u8; OHTTP_TAG_LEN] {
    let mut mac = blake3::Hasher::new_keyed(mac_key);
    mac.update(header);
    mac.update(enc);
    mac.update(&(ciphertext.len() as u64).to_be_bytes());
    mac.update(ciphertext);
    *mac.finalize().as_bytes()
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Encapsulate `plaintext` for an OHTTP gateway holding `gateway_pubkey` using ephemeral-static
/// X25519 ECDH, BLAKE3 transcript KDF, BLAKE3-XOF stream encryption, and Encrypt-then-MAC
/// authentication.
///
/// # Errors
///
/// Fails if OS randomness cannot be read or the X25519 shared secret is non-contributory.
pub fn encapsulate_ohttp(
    gateway_pubkey: &[u8; 32],
    key_id: u8,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let eph_secret = StaticSecret::from(random_bytes_32()?);
    let eph_public = PublicKey::from(&eph_secret);
    let gw_public = PublicKey::from(*gateway_pubkey);
    let shared = eph_secret.diffie_hellman(&gw_public);
    if !shared.was_contributory() {
        bail!("non-contributory X25519 shared secret during OHTTP encapsulation");
    }

    let header = build_header(key_id);
    let enc = eph_public.to_bytes();
    let (enc_key, mac_key) = derive_ohttp_keys(&header, &enc, gateway_pubkey, shared.as_bytes());
    let ciphertext = apply_keystream(&enc_key, &header, &enc, plaintext);
    let tag = compute_auth_tag(&mac_key, &header, &enc, &ciphertext);

    let mut wire = Vec::with_capacity(OHTTP_ENVELOPE_OVERHEAD + ciphertext.len());
    wire.extend_from_slice(&header);
    wire.extend_from_slice(&enc);
    wire.extend_from_slice(&ciphertext);
    wire.extend_from_slice(&tag);
    Ok(wire)
}

/// Decapsulate an OHTTP wire envelope using the gateway's X25519 `gateway_secret`.
/// Verifies ciphersuite IDs, X25519 contributory property, and the 256-bit authentication tag in
/// constant time before decrypting. Returns `(key_id, plaintext)`.
///
/// # Errors
///
/// Fails closed on truncation, unknown ciphersuite IDs, non-contributory public keys, or tag mismatch.
pub fn decapsulate_ohttp(gateway_secret: &StaticSecret, wire: &[u8]) -> Result<(u8, Vec<u8>)> {
    if wire.len() < OHTTP_ENVELOPE_OVERHEAD {
        bail!(
            "truncated OHTTP envelope: got {} bytes, need at least {OHTTP_ENVELOPE_OVERHEAD}",
            wire.len()
        );
    }

    let mut header = [0u8; OHTTP_HEADER_LEN];
    header.copy_from_slice(&wire[..OHTTP_HEADER_LEN]);
    let key_id = header[0];
    let kem_id = u16::from_be_bytes([header[1], header[2]]);
    let kdf_id = u16::from_be_bytes([header[3], header[4]]);
    let aead_id = u16::from_be_bytes([header[5], header[6]]);
    if kem_id != OHTTP_KEM_X25519
        || kdf_id != OHTTP_KDF_BLAKE3
        || aead_id != OHTTP_AEAD_BLAKE3_STREAM
    {
        bail!(
            "unsupported OHTTP ciphersuite (kem=0x{kem_id:04x}, kdf=0x{kdf_id:04x}, aead=0x{aead_id:04x})"
        );
    }

    let mut enc = [0u8; OHTTP_ENC_LEN];
    enc.copy_from_slice(&wire[OHTTP_HEADER_LEN..OHTTP_HEADER_LEN + OHTTP_ENC_LEN]);

    let tag_offset = wire.len() - OHTTP_TAG_LEN;
    let ciphertext = &wire[OHTTP_HEADER_LEN + OHTTP_ENC_LEN..tag_offset];
    let mut got_tag = [0u8; OHTTP_TAG_LEN];
    got_tag.copy_from_slice(&wire[tag_offset..]);

    let eph_public = PublicKey::from(enc);
    let shared = gateway_secret.diffie_hellman(&eph_public);
    if !shared.was_contributory() {
        bail!("non-contributory X25519 ephemeral key in OHTTP envelope");
    }

    let gw_pubkey = PublicKey::from(gateway_secret).to_bytes();
    let (enc_key, mac_key) = derive_ohttp_keys(&header, &enc, &gw_pubkey, shared.as_bytes());
    let expected_tag = compute_auth_tag(&mac_key, &header, &enc, ciphertext);
    if !ct_eq_32(&expected_tag, &got_tag) {
        bail!("OHTTP authentication tag verification failed");
    }

    let plaintext = apply_keystream(&enc_key, &header, &enc, ciphertext);
    Ok((key_id, plaintext))
}

/// Serialize `req` as zero-padded BHTTP and encapsulate it into an `application/ohttp-req` wire
/// blob whose **total encrypted byte length** is an exact multiple of `pad_to_bucket_bytes` (when
/// `pad_to_bucket_bytes > 0`).
///
/// # Errors
///
/// Fails if BHTTP encoding or OHTTP encapsulation fails.
pub fn encapsulate_bhttp_request(
    req: &BhttpRequest,
    gateway_pubkey: &[u8; 32],
    key_id: u8,
    pad_to_bucket_bytes: usize,
) -> Result<Vec<u8>> {
    let bhttp = encode_bhttp_inner(req, pad_to_bucket_bytes, OHTTP_ENVELOPE_OVERHEAD)?;
    encapsulate_ohttp(gateway_pubkey, key_id, &bhttp)
}

/// Decapsulate an `application/ohttp-req` wire blob and decode the inner padded BHTTP request.
///
/// # Errors
///
/// Fails closed if OHTTP authentication fails or the inner BHTTP message is malformed.
pub fn decapsulate_bhttp_request(
    gateway_secret: &StaticSecret,
    wire: &[u8],
) -> Result<(u8, BhttpRequest)> {
    let (key_id, plaintext) = decapsulate_ohttp(gateway_secret, wire)?;
    let req = decode_bhttp_request(&plaintext)?;
    Ok((key_id, req))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egress::{EgressConfig, EgressUpstream, Proxy};
    use crate::membrane::MembraneEgressConfig;
    use crate::secrets::SecretStore;
    use std::net::Ipv4Addr;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn bhttp_round_trip_and_zero_byte_bucket_padding() {
        let req = BhttpRequest {
            method: "POST".into(),
            scheme: "https".into(),
            authority: "api.example.com".into(),
            path: "/v1/messages?stream=true".into(),
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("authorization".into(), "Bearer secret-tok".into()),
            ],
            body: br#"{"prompt":"hello world"}"#.to_vec(),
        };

        let padded = encode_bhttp_request(&req, 4096).unwrap();
        assert_eq!(padded.len(), 4096);
        assert_eq!(padded.len() % 4096, 0);
        // Trailing bytes are actual zero-byte wire padding.
        assert!(padded[padded.len() - 64..].iter().all(|&b| b == 0));

        let decoded = decode_bhttp_request(&padded).unwrap();
        assert_eq!(decoded, req);

        // Non-zero trailing padding byte must fail closed.
        let mut corrupt = padded;
        let last = corrupt.len() - 1;
        corrupt[last] = 0x01;
        assert!(decode_bhttp_request(&corrupt).is_err());
    }

    #[test]
    fn ohttp_round_trip_fresh_ephemeral_and_every_byte_tamper_fails_closed() {
        let (gw_secret, gw_pubkey) = generate_keypair().unwrap();
        let req = BhttpRequest {
            method: "POST".into(),
            scheme: "http".into(),
            authority: "127.0.0.1:8080".into(),
            path: "/v1/messages".into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: b"sensitive agent prompt".to_vec(),
        };

        let wire1 = encapsulate_bhttp_request(&req, &gw_pubkey, 7, 512).unwrap();
        let wire2 = encapsulate_bhttp_request(&req, &gw_pubkey, 7, 512).unwrap();
        assert_eq!(wire1.len(), 512);
        assert_eq!(wire2.len(), 512);
        // Fresh ephemeral X25519 keys make identical requests unlinkable.
        assert_ne!(wire1, wire2);

        let (key_id, dec) = decapsulate_bhttp_request(&gw_secret, &wire1).unwrap();
        assert_eq!(key_id, 7);
        assert_eq!(dec, req);

        // Flipping ANY single byte anywhere in header, ephemeral pubkey, ciphertext, or tag fails closed.
        for idx in 0..wire1.len() {
            let mut tampered = wire1.clone();
            tampered[idx] ^= 0x01;
            assert!(
                decapsulate_bhttp_request(&gw_secret, &tampered).is_err(),
                "tampering at byte {idx} was not rejected"
            );
        }

        // Wrong gateway secret fails closed.
        let (other_secret, _) = generate_keypair().unwrap();
        assert!(decapsulate_bhttp_request(&other_secret, &wire1).is_err());
    }

    struct RawHttpReq {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    async fn read_raw_http(stream: &mut TcpStream) -> Result<RawHttpReq> {
        let mut buf = Vec::with_capacity(4096);
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let mut chunk = [0u8; 2048];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                bail!("unexpected eof");
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = std::str::from_utf8(&buf[..header_end])?;
        let mut lines = head.split("\r\n");
        let req_line = lines.next().ok_or_else(|| anyhow!("missing req line"))?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let lower = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if lower == "content-length" {
                    content_len = val.parse().unwrap_or(0);
                }
                headers.push((lower, val));
            }
        }
        let mut body = buf[header_end + 4..].to_vec();
        while body.len() < content_len {
            let mut chunk = vec![0u8; (content_len - body.len()).min(8192)];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                bail!("truncated body");
            }
            body.extend_from_slice(&chunk[..n]);
        }
        Ok(RawHttpReq {
            method,
            target,
            headers,
            body,
        })
    }

    #[tokio::test]
    async fn live_loopback_ohttp_relay_and_gateway_e2e_constant_size_and_tamper_closed() {
        // 1. Setup temporary secret store for the egress proxy.
        let sec_dir = std::env::temp_dir().join(format!(
            "playbox-ohttp-e2e-{}-{}",
            std::process::id(),
            encode_pubkey_hex(&random_bytes_32().unwrap())[..16].to_string()
        ));
        std::fs::create_dir_all(&sec_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sec_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let tok_path = sec_dir.join("llm_tok");
        std::fs::write(&tok_path, "pbx-ohttp-secret-777\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let secrets = SecretStore::new(sec_dir.clone());

        // 2. Generate OHTTP Gateway X25519 keypair.
        let (gw_secret, gw_pubkey) = generate_keypair().unwrap();
        let gw_pubkey_hex = encode_pubkey_hex(&gw_pubkey);

        // 3. Spin up real loopback OHTTP Gateway.
        let gw_listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let _ = std::fs::remove_dir_all(&sec_dir);
                return;
            }
            Err(e) => panic!("bind gateway: {e}"),
        };
        let gw_port = gw_listener.local_addr().unwrap().port();
        let gw_decapsulated: Arc<Mutex<Vec<BhttpRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let gw_outer_headers: Arc<Mutex<Vec<Vec<(String, String)>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let gw_dec_bg = Arc::clone(&gw_decapsulated);
        let gw_hdr_bg = Arc::clone(&gw_outer_headers);
        let gw_secret_arc = Arc::new(gw_secret);
        tokio::spawn(async move {
            while let Ok((mut s, _)) = gw_listener.accept().await {
                let dec_log = Arc::clone(&gw_dec_bg);
                let hdr_log = Arc::clone(&gw_hdr_bg);
                let sk = Arc::clone(&gw_secret_arc);
                tokio::spawn(async move {
                    let Ok(raw) = read_raw_http(&mut s).await else {
                        return;
                    };
                    hdr_log.lock().unwrap().push(raw.headers.clone());
                    match decapsulate_bhttp_request(&sk, &raw.body) {
                        Ok((_kid, bhttp)) => {
                            let resp_json = format!(
                                r#"{{"ok":true,"method":{:?},"path":{:?},"body_len":{}}}"#,
                                bhttp.method,
                                bhttp.path,
                                bhttp.body.len()
                            );
                            dec_log.lock().unwrap().push(bhttp);
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_json}",
                                resp_json.len()
                            );
                            let _ = s.write_all(resp.as_bytes()).await;
                        }
                        Err(_) => {
                            let body = r#"{"error":"ohttp_decapsulate_failed"}"#;
                            let resp = format!(
                                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = s.write_all(resp.as_bytes()).await;
                        }
                    }
                    let _ = s.shutdown().await;
                });
            }
        });

        // 4. Spin up real loopback OHTTP Relay (forwards opaque ciphertext to Gateway without client identity).
        let relay_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let relay_port = relay_listener.local_addr().unwrap().port();
        let relay_seen_headers: Arc<Mutex<Vec<Vec<(String, String)>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let relay_seen_bodies: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let r_hdr_bg = Arc::clone(&relay_seen_headers);
        let r_body_bg = Arc::clone(&relay_seen_bodies);
        tokio::spawn(async move {
            let fwd_client = reqwest::Client::new();
            while let Ok((mut s, _)) = relay_listener.accept().await {
                let hdr_log = Arc::clone(&r_hdr_bg);
                let body_log = Arc::clone(&r_body_bg);
                let client = fwd_client.clone();
                tokio::spawn(async move {
                    let Ok(raw) = read_raw_http(&mut s).await else {
                        return;
                    };
                    hdr_log.lock().unwrap().push(raw.headers.clone());
                    body_log.lock().unwrap().push(raw.body.clone());

                    let ct = raw
                        .headers
                        .iter()
                        .find(|(k, _)| k == "content-type")
                        .map(|(_, v)| v.as_str())
                        .unwrap_or("");
                    if raw.method != "POST" || raw.target != "/ohttp" || ct != OHTTP_MEDIA_TYPE {
                        let _ = s
                            .write_all(
                                b"HTTP/1.1 415 Unsupported Media Type\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        let _ = s.shutdown().await;
                        return;
                    }

                    // Relay strips all client context and forwards ONLY the opaque OHTTP blob to Gateway.
                    let gw_resp = client
                        .post(format!("http://127.0.0.1:{gw_port}/gateway"))
                        .header("content-type", OHTTP_MEDIA_TYPE)
                        .body(raw.body)
                        .send()
                        .await
                        .unwrap();
                    let status = gw_resp.status().as_u16();
                    let resp_body = gw_resp.bytes().await.unwrap();
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&resp_body).await;
                    let _ = s.shutdown().await;
                });
            }
        });

        // 5. Start Playbox egress Proxy with real OHTTP encapsulation enabled (4096-byte constant buckets).
        let preset = EgressUpstream::aiproxy_preset(
            "llm",
            "http://127.0.0.1:9", // never contacted directly; traffic goes via OHTTP relay -> gateway
            "llm_tok",
        );
        let cfg = EgressConfig {
            upstreams: vec![preset],
            log_file: None,
            max_log_bytes: None,
            membrane: Some(MembraneEgressConfig {
                budget_millibits_per_epoch: 16_000,
                cost_per_request_millibits: 1_000,
                pad_to_bucket_bytes: 4096,
                max_jitter_ms: 0,
                ohttp_relay: Some(format!("http://127.0.0.1:{relay_port}/ohttp")),
                ohttp_gateway_pubkey_hex: Some(gw_pubkey_hex),
            }),
        };

        let proxy = Proxy::start(&cfg, &secrets, &["llm".to_string()])
            .await
            .unwrap();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 6. Send 3 differently-sized prompts through the proxy.
        let prompts = vec![
            r#"{"prompt":"hi"}"#.to_string(),
            format!(r#"{{"prompt":"{}"}}"#, "A".repeat(420)),
            format!(r#"{{"prompt":"{}"}}"#, "B".repeat(1900)),
        ];
        for prompt in &prompts {
            let r = client
                .post(format!("{}/v1/messages", proxy.base_url("llm")))
                .header("content-type", "application/json")
                .header("anthropic-version", "2023-06-01")
                .body(prompt.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status().as_u16(), 200);
        }

        // 7. Verify Relay invariants:
        //    - Received ONLY fixed-size 4096-byte `application/ohttp-req` ciphertext blobs across all 3 sizes.
        //    - Never saw plaintext prompts, auth tokens, or original path.
        let r_hdrs = relay_seen_headers.lock().unwrap().clone();
        let r_bodies = relay_seen_bodies.lock().unwrap().clone();
        assert_eq!(r_hdrs.len(), 3);
        assert_eq!(r_bodies.len(), 3);
        for (i, (hdrs, blob)) in r_hdrs.iter().zip(r_bodies.iter()).enumerate() {
            assert_eq!(
                blob.len(),
                4096,
                "request {i} OHTTP wire blob must be constant 4096-byte bucket"
            );
            assert!(hdrs
                .iter()
                .any(|(k, v)| k == "content-type" && v == OHTTP_MEDIA_TYPE));
            assert!(!hdrs.iter().any(|(k, _)| k == "authorization"));
            assert!(!hdrs.iter().any(|(k, _)| k == "x-api-key"));
            assert!(!hdrs.iter().any(|(k, _)| k == "x-playbox-membrane-ctx"));
            let as_lossy = String::from_utf8_lossy(blob);
            assert!(!as_lossy.contains("pbx-ohttp-secret-777"));
            assert!(!as_lossy.contains("AAAAAAAAAAAA"));
            assert!(!as_lossy.contains("BBBBBBBBBBBB"));
            assert!(!as_lossy.contains("/v1/messages"));
        }

        // 8. Verify Gateway invariants:
        //    - Decapsulated the exact original method, path, headers, and body for all 3 requests.
        //    - Never saw client-identifying headers in the outer relay->gateway HTTP request.
        let decs = gw_decapsulated.lock().unwrap().clone();
        let gw_hdrs = gw_outer_headers.lock().unwrap().clone();
        assert_eq!(decs.len(), 3);
        for (dec, expected_body) in decs.iter().zip(prompts.iter()) {
            assert_eq!(dec.method, "POST");
            assert_eq!(dec.path, "/v1/messages");
            assert_eq!(dec.body, expected_body.as_bytes());
            assert!(dec
                .headers
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer pbx-ohttp-secret-777"));
            assert!(dec
                .headers
                .iter()
                .any(|(k, v)| k == "anthropic-version" && v == "2023-06-01"));
        }
        for outer in &gw_hdrs {
            assert!(!outer.iter().any(|(k, _)| k == "authorization"));
            assert!(!outer.iter().any(|(k, _)| k == "x-forwarded-for"));
            assert!(!outer.iter().any(|(k, _)| k == "x-real-ip"));
        }

        // 9. Verify tampering with any byte of the captured OHTTP ciphertext fails closed at the Gateway.
        for tamper_pos in [0usize, 10, 100, 4095] {
            let mut tampered = r_bodies[0].clone();
            tampered[tamper_pos] ^= 0x80;
            let resp = client
                .post(format!("http://127.0.0.1:{relay_port}/ohttp"))
                .header("content-type", OHTTP_MEDIA_TYPE)
                .body(tampered)
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status().as_u16(),
                400,
                "tampered byte at {tamper_pos} must fail closed at gateway"
            );
        }

        let _ = std::fs::remove_dir_all(&sec_dir);
    }
}

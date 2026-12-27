//! Playbox × Tessera Live Encrypted OHTTP Predicate-Only Query Plane (`sovereign_ohttp_query`).
//!
//! Pure stdin/stdout/env filter (zero ambient filesystem authority) supporting 4 modes:
//! 1. Default in-process E2E demo:
//!    `sovereign_ohttp_query --lake-dir <dir> --key-file <path> [--state-key <k>] [--min-sources <n>] [--min-mdl <bits>] [--lake-query-bin <path>]`
//! 2. Persistent gateway X25519 keypair generation (JSON `{sk_hex, pk_hex}` on stdout):
//!    `sovereign_ohttp_query --init-gateway-key`
//! 3. Client encapsulation of a predicate JSON query to raw 512-byte RFC 9458 bytes on stdout:
//!    `sovereign_ohttp_query --encapsulate-json <json> --gw-pk-hex <hex>`
//! 4. Gateway decapsulation of raw RFC 9458 wire bytes from stdin (key via `SOVEREIGN_OHTTP_SK_HEX` env) -> predicate JSON:
//!    `sovereign_ohttp_query --decapsulate-stdin --lake-dir <dir> --key-file <path> [--lake-query-bin <path>]`

#![deny(unsafe_code)]

use std::env;
use std::io::{self, Read, Write};
use std::process::{Command, ExitCode};

use playbox_runner::ohttp::{
    decapsulate_bhttp_request, encapsulate_bhttp_request, encode_pubkey_hex, generate_keypair,
    parse_pubkey_hex, BhttpRequest,
};
use x25519_dalek::StaticSecret;

const OHTTP_BUCKET_BYTES: usize = 512;
const MAX_OHTTP_WIRE_BYTES: usize = 65_536;
const MAX_STATE_KEY_BYTES: usize = 128;
const MIN_SOURCES_MIN: u64 = 1;
const MIN_SOURCES_MAX: u64 = 10_000;
const MIN_MDL_MAX: f64 = 1e6;

fn validate_state_key(k: &str) -> Result<&str, String> {
    if k.is_empty() {
        return Err("state_key must not be empty".to_string());
    }
    if k.len() > MAX_STATE_KEY_BYTES {
        return Err(format!(
            "state_key exceeds maximum length of {MAX_STATE_KEY_BYTES} bytes"
        ));
    }
    if k.starts_with('-') {
        return Err("state_key must not start with '-'".to_string());
    }
    if !k
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-' | b'.'))
    {
        return Err(
            "state_key contains disallowed characters (allowed: [A-Za-z0-9_:-.])".to_string(),
        );
    }
    Ok(k)
}

fn validate_min_sources(n: u64) -> Result<u64, String> {
    if !(MIN_SOURCES_MIN..=MIN_SOURCES_MAX).contains(&n) {
        return Err(format!(
            "min_sources {n} out of allowed range {MIN_SOURCES_MIN}..={MIN_SOURCES_MAX}"
        ));
    }
    Ok(n)
}

fn validate_min_mdl(v: f64) -> Result<f64, String> {
    if !v.is_finite() || !(0.0..=MIN_MDL_MAX).contains(&v) {
        return Err(format!(
            "min_mdl {v} must be finite and within 0.0..={MIN_MDL_MAX}"
        ));
    }
    Ok(v)
}

fn run_predicate_query(
    lake_query_bin: &str,
    lake_dir: &str,
    key_file: &str,
    decoded_body: &[u8],
    wire_len: usize,
) -> ExitCode {
    let parsed: serde_json::Value = match serde_json::from_slice(decoded_body) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("invalid decapsulated query JSON: {e}");
            return ExitCode::from(2);
        }
    };
    let q_state_key = match parsed.get("state_key") {
        Some(v) => match v.as_str() {
            Some(s) => s,
            None => {
                eprintln!("invalid state_key: expected string");
                return ExitCode::from(2);
            }
        },
        None => "frontier::ai_agents",
    };
    let q_state_key = match validate_state_key(q_state_key) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("invalid state_key: {e}");
            return ExitCode::from(2);
        }
    };
    let q_min_src_val = match parsed.get("min_sources") {
        Some(v) => match v.as_u64() {
            Some(n) => n,
            None => {
                eprintln!("invalid min_sources: expected unsigned integer");
                return ExitCode::from(2);
            }
        },
        None => 2,
    };
    let q_min_src = match validate_min_sources(q_min_src_val) {
        Ok(n) => n.to_string(),
        Err(e) => {
            eprintln!("invalid min_sources: {e}");
            return ExitCode::from(2);
        }
    };
    let q_min_mdl_val = match parsed.get("min_mdl") {
        Some(v) => match v.as_f64() {
            Some(f) => f,
            None => {
                eprintln!("invalid min_mdl: expected number");
                return ExitCode::from(2);
            }
        },
        None => 1.5,
    };
    let q_min_mdl = match validate_min_mdl(q_min_mdl_val) {
        Ok(f) => f.to_string(),
        Err(e) => {
            eprintln!("invalid min_mdl: {e}");
            return ExitCode::from(2);
        }
    };

    let out = match Command::new(lake_query_bin)
        .env_remove("SOVEREIGN_OHTTP_SK_HEX")
        .args([
            "--lake-dir",
            lake_dir,
            "--key-file",
            key_file,
            "--state-key",
            q_state_key,
            "--min-sources",
            &q_min_src,
            "--min-mdl",
            &q_min_mdl,
            "--predicate-only",
        ])
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("failed to run lake_query ({lake_query_bin}): {e}");
            return ExitCode::from(1);
        }
    };
    if !out.status.success() {
        eprintln!(
            "lake_query predicate failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return ExitCode::from(2);
    }

    let attestation: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("invalid predicate attestation JSON: {e}");
            return ExitCode::from(2);
        }
    };

    #[allow(clippy::manual_is_multiple_of)]
    let constant_size_ok = wire_len > 0 && wire_len % OHTTP_BUCKET_BYTES == 0;
    let resp_obj = serde_json::json!({
        "ohttp_bucket_bytes": OHTTP_BUCKET_BYTES,
        "ohttp_wire_request_bytes": wire_len,
        "ohttp_constant_size_ok": constant_size_ok,
        "predicate_only": true,
        "attestation": attestation,
    });
    let serialized = serde_json::to_string_pretty(&resp_obj).expect("serialize response");
    if serialized.contains("\"summary\"") || serialized.contains("\"matched_clusters\"") {
        eprintln!("predicate-only invariant violated: raw event field leaked!");
        return ExitCode::from(3);
    }
    println!("{serialized}");
    ExitCode::SUCCESS
}

fn encapsulate_query_bytes(query_json_bytes: &[u8], gw_pk: &[u8; 32]) -> Result<Vec<u8>, String> {
    let req = BhttpRequest {
        method: "POST".to_string(),
        scheme: "https".to_string(),
        authority: "sovereign.local".to_string(),
        path: "/lake/predicate".to_string(),
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: query_json_bytes.to_vec(),
    };
    let wire_req = encapsulate_bhttp_request(&req, gw_pk, 1, OHTTP_BUCKET_BYTES)
        .map_err(|e| format!("OHTTP encapsulate failed: {e}"))?;
    #[allow(clippy::manual_is_multiple_of)]
    if wire_req.is_empty() || wire_req.len() % OHTTP_BUCKET_BYTES != 0 {
        return Err(
            "OHTTP wire request must be exact multiple of constant bucket size".to_string(),
        );
    }
    Ok(wire_req)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mut lake_dir = String::new();
    let mut key_file = String::new();
    let mut state_key = String::from("frontier::ai_agents");
    let mut min_sources = String::from("2");
    let mut min_mdl = String::from("1.5");
    let mut lake_query_bin =
        env::var("LAKE_QUERY_BIN").unwrap_or_else(|_| "lake_query".to_string());
    let mut init_gw = false;
    let mut enc_json = String::new();
    let mut gw_pk_hex = String::new();
    let mut dec_stdin = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--init-gateway-key" => {
                init_gw = true;
                i += 1;
            }
            "--encapsulate-json" if i + 1 < args.len() => {
                enc_json = args[i + 1].clone();
                i += 2;
            }
            "--gw-pk-hex" if i + 1 < args.len() => {
                gw_pk_hex = args[i + 1].clone();
                i += 2;
            }
            "--decapsulate-stdin" => {
                dec_stdin = true;
                i += 1;
            }
            "--lake-dir" if i + 1 < args.len() => {
                lake_dir = args[i + 1].clone();
                i += 2;
            }
            "--key-file" if i + 1 < args.len() => {
                key_file = args[i + 1].clone();
                i += 2;
            }
            "--state-key" if i + 1 < args.len() => {
                state_key = args[i + 1].clone();
                i += 2;
            }
            "--min-sources" if i + 1 < args.len() => {
                min_sources = args[i + 1].clone();
                i += 2;
            }
            "--min-mdl" if i + 1 < args.len() => {
                min_mdl = args[i + 1].clone();
                i += 2;
            }
            "--lake-query-bin" if i + 1 < args.len() => {
                lake_query_bin = args[i + 1].clone();
                i += 2;
            }
            _ => i += 1,
        }
    }

    // Mode 2: Emit fresh X25519 gateway keypair JSON on stdout (caller persists with 0600 mode).
    if init_gw {
        let (sk, pk) = match generate_keypair() {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("OHTTP keygen failed: {e}");
                return ExitCode::from(1);
            }
        };
        println!(
            "{}",
            serde_json::json!({
                "sk_hex": encode_pubkey_hex(&sk.to_bytes()),
                "pk_hex": encode_pubkey_hex(&pk),
            })
        );
        return ExitCode::SUCCESS;
    }

    // Mode 3: Client encapsulation -> raw constant-size 512-byte RFC 9458 bytes on stdout.
    if !enc_json.is_empty() {
        let gw_pk = match parse_pubkey_hex(&gw_pk_hex) {
            Ok(k) => k,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        };
        let wire_req = match encapsulate_query_bytes(enc_json.as_bytes(), &gw_pk) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        };
        if let Err(e) = io::stdout().write_all(&wire_req) {
            eprintln!("stdout write failed: {e}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    if lake_dir.is_empty() || key_file.is_empty() {
        eprintln!(
            "usage: sovereign_ohttp_query --lake-dir <dir> --key-file <path> [...] | --init-gateway-key | --encapsulate-json <json> --gw-pk-hex <hex> | --decapsulate-stdin --lake-dir <dir> --key-file <path>"
        );
        return ExitCode::from(1);
    }

    // Mode 4: Gateway decapsulation from stdin (secret key supplied via SOVEREIGN_OHTTP_SK_HEX env).
    if dec_stdin {
        let sk_hex = match env::var("SOVEREIGN_OHTTP_SK_HEX") {
            Ok(s) if !s.trim().is_empty() => s,
            _ => {
                eprintln!("SOVEREIGN_OHTTP_SK_HEX env var is required with --decapsulate-stdin");
                return ExitCode::from(1);
            }
        };
        let sk_bytes = match parse_pubkey_hex(&sk_hex) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("invalid gateway secret key hex: {e}");
                return ExitCode::from(1);
            }
        };
        let gw_sk = StaticSecret::from(sk_bytes);
        let mut wire_req = Vec::new();
        if let Err(e) = io::stdin()
            .take((MAX_OHTTP_WIRE_BYTES + 1) as u64)
            .read_to_end(&mut wire_req)
        {
            eprintln!("failed reading wire request from stdin: {e}");
            return ExitCode::from(2);
        }
        if wire_req.len() > MAX_OHTTP_WIRE_BYTES {
            eprintln!("wire request exceeds maximum size of {MAX_OHTTP_WIRE_BYTES} bytes");
            return ExitCode::from(2);
        }
        #[allow(clippy::manual_is_multiple_of)]
        if wire_req.is_empty() || wire_req.len() % OHTTP_BUCKET_BYTES != 0 {
            eprintln!(
                "wire request length {} is not a positive multiple of {} bytes",
                wire_req.len(),
                OHTTP_BUCKET_BYTES
            );
            return ExitCode::from(2);
        }
        let (_key_id, decoded) = match decapsulate_bhttp_request(&gw_sk, &wire_req) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("OHTTP decapsulate failed: {e}");
                return ExitCode::from(2);
            }
        };
        return run_predicate_query(
            &lake_query_bin,
            &lake_dir,
            &key_file,
            &decoded.body,
            wire_req.len(),
        );
    }

    // Mode 1: In-process E2E demo.
    let validated_state_key = match validate_state_key(&state_key) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("invalid --state-key: {e}");
            return ExitCode::from(2);
        }
    };
    let parsed_min_sources = match min_sources
        .parse::<u64>()
        .map_err(|e| format!("{e}"))
        .and_then(validate_min_sources)
    {
        Ok(n) => n,
        Err(e) => {
            eprintln!("invalid --min-sources: {e}");
            return ExitCode::from(2);
        }
    };
    let parsed_min_mdl = match min_mdl
        .parse::<f64>()
        .map_err(|e| format!("{e}"))
        .and_then(validate_min_mdl)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("invalid --min-mdl: {e}");
            return ExitCode::from(2);
        }
    };
    let (gw_sk, gw_pk) = match generate_keypair() {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("OHTTP keygen failed: {e}");
            return ExitCode::from(1);
        }
    };
    let query_json = serde_json::json!({
        "state_key": validated_state_key,
        "min_sources": parsed_min_sources,
        "min_mdl": parsed_min_mdl,
    });
    let wire_req = match encapsulate_query_bytes(
        &serde_json::to_vec(&query_json).expect("serialize query"),
        &gw_pk,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    let (_key_id, decoded) = match decapsulate_bhttp_request(&gw_sk, &wire_req) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("OHTTP decapsulate failed: {e}");
            return ExitCode::from(2);
        }
    };
    run_predicate_query(
        &lake_query_bin,
        &lake_dir,
        &key_file,
        &decoded.body,
        wire_req.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_state_key_accepts_safe_keys() {
        assert_eq!(
            validate_state_key("frontier::ai_agents").unwrap(),
            "frontier::ai_agents"
        );
        assert_eq!(validate_state_key("a").unwrap(), "a");
        assert_eq!(
            validate_state_key("ns.v1:key-name_42").unwrap(),
            "ns.v1:key-name_42"
        );
        let max_len = "a".repeat(MAX_STATE_KEY_BYTES);
        assert_eq!(validate_state_key(&max_len).unwrap(), max_len);
    }

    #[test]
    fn validate_state_key_rejects_injection_and_invalid_bytes() {
        assert!(validate_state_key("").is_err());
        assert!(validate_state_key("--json").is_err());
        assert!(validate_state_key("-x").is_err());
        assert!(validate_state_key("foo bar").is_err());
        assert!(validate_state_key("foo\nbar").is_err());
        assert!(validate_state_key("foo\0bar").is_err());
        assert!(validate_state_key("foo\x1b[31m").is_err());
        assert!(validate_state_key("foo/bar").is_err());
        assert!(validate_state_key("foo;id").is_err());
        assert!(validate_state_key(&"a".repeat(MAX_STATE_KEY_BYTES + 1)).is_err());
    }

    #[test]
    fn validate_numeric_bounds() {
        assert_eq!(validate_min_sources(1).unwrap(), 1);
        assert_eq!(validate_min_sources(10_000).unwrap(), 10_000);
        assert!(validate_min_sources(0).is_err());
        assert!(validate_min_sources(10_001).is_err());
        assert!(validate_min_sources(u64::MAX).is_err());

        assert_eq!(validate_min_mdl(0.0).unwrap(), 0.0);
        assert_eq!(validate_min_mdl(1.5).unwrap(), 1.5);
        assert_eq!(validate_min_mdl(1e6).unwrap(), 1e6);
        assert!(validate_min_mdl(-0.001).is_err());
        assert!(validate_min_mdl(1e6 + 1.0).is_err());
        assert!(validate_min_mdl(f64::NAN).is_err());
        assert!(validate_min_mdl(f64::INFINITY).is_err());
        assert!(validate_min_mdl(f64::NEG_INFINITY).is_err());
    }

    #[test]
    fn ohttp_encapsulate_decapsulate_round_trip() {
        let (gw_sk, gw_pk) = generate_keypair().expect("keygen");
        let payload = serde_json::json!({
            "state_key": "frontier::ai_agents",
            "min_sources": 3,
            "min_mdl": 2.25,
        });
        let payload_bytes = serde_json::to_vec(&payload).expect("serialize");
        let wire = encapsulate_query_bytes(&payload_bytes, &gw_pk).expect("encapsulate");
        assert!(!wire.is_empty());
        assert_eq!(wire.len() % OHTTP_BUCKET_BYTES, 0);
        assert!(wire.len() <= MAX_OHTTP_WIRE_BYTES);

        let (_key_id, decoded) = decapsulate_bhttp_request(&gw_sk, &wire).expect("decapsulate");
        let decoded_json: serde_json::Value =
            serde_json::from_slice(&decoded.body).expect("parse decoded json");
        assert_eq!(decoded_json, payload);
    }
}

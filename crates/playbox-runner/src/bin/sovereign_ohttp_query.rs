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
    let q_state_key = parsed["state_key"]
        .as_str()
        .unwrap_or("frontier::ai_agents");
    let q_min_src = parsed["min_sources"].as_u64().unwrap_or(2).to_string();
    let q_min_mdl = parsed["min_mdl"].as_f64().unwrap_or(1.5).to_string();

    let out = match Command::new(lake_query_bin)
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
        String::from("/Users/shaanp/Documents/GitHub/tessera/target/release/lake_query");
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
        if let Err(e) = io::stdin().read_to_end(&mut wire_req) {
            eprintln!("failed reading wire request from stdin: {e}");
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
    let (gw_sk, gw_pk) = match generate_keypair() {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("OHTTP keygen failed: {e}");
            return ExitCode::from(1);
        }
    };
    let query_json = serde_json::json!({
        "state_key": state_key,
        "min_sources": min_sources.parse::<u16>().unwrap_or(2),
        "min_mdl": min_mdl.parse::<f64>().unwrap_or(1.5),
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

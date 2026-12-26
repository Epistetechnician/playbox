//! Playbox × Tessera Live Encrypted OHTTP Predicate-Only Query Plane (`sovereign_ohttp_query`).
//!
//! Demonstrates the Phase 2 (`H3`) bridge without duplicating TCB cryptography:
//! 1. Client encapsulates a blind-index predicate query (`POST https://sovereign.local/lake/predicate`)
//!    inside an RFC 9458-style `X25519 + BLAKE3` OHTTP envelope padded to exact 512-byte BHTTP buckets.
//! 2. Relay forwards only the opaque constant-size ciphertext bytes.
//! 3. Gateway decapsulates, runs `tessera`'s `lake_query --predicate-only --key-file ...`,
//!    and returns ONLY the boolean/threshold predicate attestation (zero plaintext titles/URLs leaked!).

#![deny(unsafe_code)]

use std::env;
use std::process::{Command, ExitCode};

use playbox_runner::ohttp::{
    decapsulate_bhttp_request, encapsulate_bhttp_request, generate_keypair, BhttpRequest,
};

const OHTTP_BUCKET_BYTES: usize = 512;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mut lake_dir = String::new();
    let mut key_file = String::new();
    let mut state_key = String::from("frontier::ai_agents");
    let mut min_sources = String::from("2");
    let mut min_mdl = String::from("1.5");
    let mut lake_query_bin =
        String::from("/Users/shaanp/Documents/GitHub/tessera/target/release/lake_query");

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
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

    if lake_dir.is_empty() || key_file.is_empty() {
        eprintln!(
            "usage: sovereign_ohttp_query --lake-dir <dir> --key-file <path> [--state-key <k>] [--min-sources <n>] [--min-mdl <bits>] [--lake-query-bin <path>]"
        );
        return ExitCode::from(1);
    }

    // 1. Gateway generates X25519 keypair; client encapsulates padded BHTTP query.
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
    let req = BhttpRequest {
        method: "POST".to_string(),
        scheme: "https".to_string(),
        authority: "sovereign.local".to_string(),
        path: "/lake/predicate".to_string(),
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: serde_json::to_vec(&query_json).expect("serialize query"),
    };
    let wire_req = match encapsulate_bhttp_request(&req, &gw_pk, 1, OHTTP_BUCKET_BYTES) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("OHTTP encapsulate failed: {e}");
            return ExitCode::from(1);
        }
    };
    assert_eq!(
        wire_req.len() % OHTTP_BUCKET_BYTES,
        0,
        "OHTTP wire request must be exact multiple of constant bucket size"
    );

    // 2. Gateway decapsulates opaque wire envelope and verifies integrity.
    let (_key_id, decoded) = match decapsulate_bhttp_request(&gw_sk, &wire_req) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("OHTTP decapsulate failed: {e}");
            return ExitCode::from(2);
        }
    };
    let parsed: serde_json::Value = match serde_json::from_slice(&decoded.body) {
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

    // 3. Invoke Tessera's predicate-only blind-index verifier (zero plaintext summaries!).
    let out = match Command::new(&lake_query_bin)
        .args([
            "--lake-dir",
            &lake_dir,
            "--key-file",
            &key_file,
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

    let attestation: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse predicate attestation");

    // 4. Verify predicate-only contract: never expose raw summaries!
    let resp_obj = serde_json::json!({
        "ohttp_bucket_bytes": OHTTP_BUCKET_BYTES,
        "ohttp_wire_request_bytes": wire_req.len(),
        "ohttp_constant_size_ok": wire_req.len() % OHTTP_BUCKET_BYTES == 0,
        "predicate_only": true,
        "attestation": attestation,
    });
    let serialized = serde_json::to_string_pretty(&resp_obj).expect("serialize response");
    assert!(
        !serialized.contains("\"summary\"") && !serialized.contains("\"matched_clusters\""),
        "predicate-only invariant violated: raw event field leaked!"
    );
    println!("{serialized}");
    ExitCode::SUCCESS
}

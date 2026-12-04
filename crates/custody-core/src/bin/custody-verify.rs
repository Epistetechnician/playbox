#![forbid(unsafe_code)]

use custody_core::{canonical, merkle, signature, unhex, unhex_vec};
use serde_json::{json, Value};
use std::io::Read;

fn usage() -> &'static str {
    "usage: custody-verify <command> [options] < input.json\n\
     commands:\n\
       digest-json [--ascii|--strict-ascii]\n\
       canonical-json [--ascii|--strict-ascii]\n\
       digest-cbor\n\
       verify-formasec-receipt\n\
       merkle-root\n\
       verify-inclusion\n\
       verify-consistency\n\
       verify-dual"
}

fn stdin_text() -> Result<String, String> {
    let mut s = String::new();
    std::io::stdin()
        .read_to_string(&mut s)
        .map_err(|e| format!("reading stdin: {e}"))?;
    Ok(s)
}

fn parse_json() -> Result<Value, String> {
    serde_json::from_str(&stdin_text()?).map_err(|e| format!("parsing stdin JSON: {e}"))
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn hash_field(doc: &Value, name: &str) -> Result<[u8; 32], String> {
    unhex::<32>(
        doc.get(name)
            .and_then(Value::as_str)
            .ok_or(format!("missing {name}"))?,
    )
    .map_err(err)
}

fn hashes_field(doc: &Value, name: &str) -> Result<Vec<[u8; 32]>, String> {
    merkle::hashes_from_json_hex(doc.get(name).ok_or(format!("missing {name}"))?)
        .ok_or(format!("invalid {name}"))
}

fn bool_out(fields: Value, valid: bool) -> (String, i32) {
    let mut obj = fields.as_object().cloned().unwrap_or_default();
    obj.insert("valid".into(), Value::Bool(valid));
    (
        serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into()),
        if valid { 0 } else { 1 },
    )
}

fn run() -> Result<(String, i32), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(usage().into());
    };
    let ascii = args.iter().any(|a| a == "--ascii" || a == "--strict-ascii");
    let strict = args.iter().any(|a| a == "--strict-ascii");
    match cmd {
        "digest-json" => {
            let v = parse_json()?;
            let d = if strict {
                canonical::digest_json_strict_ascii(&v)
            } else if ascii {
                canonical::digest_json_ascii(&v)
            } else {
                canonical::digest_json(&v)
            }
            .map_err(err)?;
            Ok((d, 0))
        }
        "canonical-json" => {
            let v = parse_json()?;
            let b = if strict {
                canonical::canonical_json_strict_ascii_bytes(&v)
            } else if ascii {
                canonical::canonical_json_ascii_bytes(&v)
            } else {
                canonical::canonical_json_bytes(&v)
            }
            .map_err(err)?;
            String::from_utf8(b).map(|s| (s, 0)).map_err(err)
        }
        "digest-cbor" => {
            let v = parse_json()?;
            canonical::digest_cbor(&v).map(|d| (d, 0)).map_err(err)
        }
        "verify-formasec-receipt" => {
            let v = parse_json()?;
            let mut obj = v.as_object().cloned().ok_or("receipt must be an object")?;
            let claimed = obj
                .remove("id")
                .and_then(|x| x.as_str().map(str::to_owned))
                .ok_or("receipt missing string id")?;
            let computed = canonical::digest_json(&Value::Object(obj)).map_err(err)?;
            Ok(bool_out(
                json!({"computed_id": computed, "claimed_id": claimed}),
                computed == claimed,
            ))
        }
        "merkle-root" => {
            let text = stdin_text()?;
            let leaves = if let Ok(v) = serde_json::from_str::<Value>(&text) {
                merkle::hashes_from_json_hex(&v).ok_or("invalid JSON hash array")?
            } else {
                let mut out = Vec::new();
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    out.push(unhex::<32>(line.trim()).map_err(err)?);
                }
                out
            };
            Ok((custody_core::hex(&merkle::root(&leaves)), 0))
        }
        "verify-inclusion" => {
            let doc = parse_json()?;
            let leaf = hash_field(&doc, "leaf")?;
            let root = hash_field(&doc, "root")?;
            let proof = hashes_field(&doc, "proof")?;
            let index = doc
                .get("index")
                .and_then(Value::as_u64)
                .ok_or("missing index")?;
            let size = doc
                .get("size")
                .and_then(Value::as_u64)
                .ok_or("missing size")?;
            let valid = merkle::verify_inclusion(index, size, &leaf, &proof, &root);
            Ok(bool_out(json!({}), valid))
        }
        "verify-consistency" => {
            let doc = parse_json()?;
            let first_root = hash_field(&doc, "first_root")?;
            let second_root = hash_field(&doc, "second_root")?;
            let proof = hashes_field(&doc, "proof")?;
            let first = doc
                .get("first")
                .and_then(Value::as_u64)
                .ok_or("missing first")?;
            let second = doc
                .get("second")
                .and_then(Value::as_u64)
                .ok_or("missing second")?;
            let valid =
                merkle::verify_consistency(first, second, &first_root, &second_root, &proof);
            Ok(bool_out(json!({}), valid))
        }
        "verify-dual" => {
            let doc = parse_json()?;
            let get = |name: &str| -> Result<Vec<u8>, String> {
                unhex_vec(
                    doc.get(name)
                        .and_then(Value::as_str)
                        .ok_or(format!("missing {name}"))?,
                )
                .map_err(err)
            };
            let msg = get("message_hex")?;
            let ed_msg = if doc.get("ed25519_message_hex").is_some() {
                get("ed25519_message_hex")?
            } else {
                msg.clone()
            };
            let pq_msg = if doc.get("mldsa65_message_hex").is_some() {
                get("mldsa65_message_hex")?
            } else {
                msg
            };
            let ctx = if let Some(s) = doc.get("mldsa65_context").and_then(Value::as_str) {
                s.as_bytes().to_vec()
            } else {
                get("mldsa65_context_hex")?
            };
            let ed_ok = signature::verify_ed25519(
                &get("ed25519_pubkey_hex")?,
                &ed_msg,
                &get("ed25519_sig_hex")?,
            );
            let pq_ok = signature::verify_mldsa65(
                &get("mldsa65_pubkey_hex")?,
                &pq_msg,
                &get("mldsa65_sig_hex")?,
                &ctx,
            );
            Ok(bool_out(
                json!({"ed25519_verified": ed_ok, "mldsa65_verified": pq_ok}),
                ed_ok && pq_ok,
            ))
        }
        _ => Err(usage().into()),
    }
}

fn main() {
    let exact_bytes = std::env::args().nth(1).as_deref() == Some("canonical-json");
    match run() {
        Ok((out, code)) => {
            if exact_bytes {
                use std::io::Write as _;
                print!("{out}");
                if let Err(e) = std::io::stdout().flush() {
                    eprintln!("custody-verify: writing stdout: {e}");
                    std::process::exit(2);
                }
            } else {
                println!("{out}");
            }
            std::process::exit(code);
        }
        Err(e) => {
            eprintln!("custody-verify: {e}");
            std::process::exit(2);
        }
    }
}

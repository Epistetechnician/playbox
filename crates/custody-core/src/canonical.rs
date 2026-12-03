//! Canonical JSON and deterministic CBOR digesting.
//!
//! JSON profile: compact separators, object keys in explicit lexicographic order,
//! UTF-8 output. `strict_ascii` additionally rejects floats and escapes every
//! non-ASCII character as `\uXXXX`, matching Caduceus's ledger profile.

use crate::{hex, CustodyError, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const STRICT_JSON_DEPTH: usize = 32;

fn validate_json(value: &Value, depth: usize, strict: bool) -> Result<()> {
    if strict && depth > STRICT_JSON_DEPTH {
        return Err(CustodyError::Malformed(
            "JSON document nesting too deep".into(),
        ));
    }
    match value {
        Value::Number(n) if strict && n.as_u64().is_none() && n.as_i64().is_none() => Err(
            CustodyError::Malformed("floats are not allowed in strict digested documents".into()),
        ),
        Value::Array(items) => {
            for item in items {
                validate_json(item, depth + 1, strict)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for item in map.values() {
                validate_json(item, depth + 1, strict)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn python_float_json(f: f64) -> Result<Vec<u8>> {
    if !f.is_finite() {
        return Err(CustodyError::Malformed(
            "non-finite numbers cannot be canonically encoded".into(),
        ));
    }
    if f == 0.0 {
        return Ok(if f.is_sign_negative() {
            b"-0.0".to_vec()
        } else {
            b"0.0".to_vec()
        });
    }
    let scientific = format!("{f:e}");
    let (mantissa, exp_text) = scientific
        .split_once('e')
        .ok_or_else(|| CustodyError::Serialization("invalid float rendering".into()))?;
    let exp: i32 = exp_text
        .parse()
        .map_err(|_| CustodyError::Serialization("invalid float exponent".into()))?;
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches('-');
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if !(-4..16).contains(&exp) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let sign = if exp < 0 { '-' } else { '+' };
        out.push('e');
        out.push(sign);
        out.push_str(&format!("{:02}", exp.abs()));
    } else if exp >= 0 {
        let before = exp as usize + 1;
        if digits.len() <= before {
            out.push_str(&digits);
            out.push_str(&"0".repeat(before - digits.len()));
            out.push_str(".0");
        } else {
            out.push_str(&digits[..before]);
            out.push('.');
            out.push_str(&digits[before..]);
        }
    } else {
        out.push_str("0.");
        out.push_str(&"0".repeat((-exp - 1) as usize));
        out.push_str(&digits);
    }
    Ok(out.into_bytes())
}

fn encode_json(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i != 0 {
                    out.push(b',');
                }
                encode_json(item, out)?;
            }
            out.push(b']');
        }
        Value::Object(map) => {
            out.push(b'{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            for (i, key) in keys.iter().enumerate() {
                if i != 0 {
                    out.push(b',');
                }
                out.extend_from_slice(&serde_json::to_vec(key)?);
                out.push(b':');
                encode_json(&map[*key], out)?;
            }
            out.push(b'}');
        }
        Value::Number(n) => {
            if n.as_u64().is_some() || n.as_i64().is_some() {
                out.extend_from_slice(&serde_json::to_vec(n)?);
            } else {
                let raw = n.to_string();
                if raw.contains(['.', 'e', 'E']) {
                    let Some(f) = n.as_f64() else {
                        return Err(CustodyError::Malformed(
                            "decimal number cannot be represented as a float".into(),
                        ));
                    };
                    out.extend_from_slice(&python_float_json(f)?);
                } else {
                    // arbitrary_precision preserves exact decimal spelling for integers beyond u64/i64.
                    out.extend_from_slice(raw.as_bytes());
                }
            }
        }
        _ => out.extend_from_slice(&serde_json::to_vec(value)?),
    }
    Ok(())
}

pub fn canonical_json_bytes(value: &Value) -> Result<Vec<u8>> {
    validate_json(value, 0, false)?;
    let mut out = Vec::new();
    encode_json(value, &mut out)?;
    Ok(out)
}

pub fn escape_nonascii_utf8(bytes: &[u8]) -> Result<Vec<u8>> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|_| CustodyError::Malformed("canonical JSON is not UTF-8".into()))?;
    let mut out = String::with_capacity(raw.len());
    let mut units = [0u16; 2];
    for ch in raw.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut units) {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    Ok(out.into_bytes())
}

pub fn canonical_json_ascii_bytes(value: &Value) -> Result<Vec<u8>> {
    escape_nonascii_utf8(&canonical_json_bytes(value)?)
}

pub fn canonical_json_strict_ascii_bytes(value: &Value) -> Result<Vec<u8>> {
    validate_json(value, 0, true)?;
    canonical_json_ascii_bytes(value)
}

pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&sha256_bytes(bytes))
}

pub fn digest_json(value: &Value) -> Result<String> {
    Ok(sha256_hex(&canonical_json_bytes(value)?))
}

pub fn digest_json_ascii(value: &Value) -> Result<String> {
    Ok(sha256_hex(&canonical_json_ascii_bytes(value)?))
}

pub fn digest_json_strict_ascii(value: &Value) -> Result<String> {
    Ok(sha256_hex(&canonical_json_strict_ascii_bytes(value)?))
}

pub fn domain_digest_json(domain: &str, value: &Value) -> Result<String> {
    let mut bytes = domain.as_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(&canonical_json_strict_ascii_bytes(value)?);
    Ok(sha256_hex(&bytes))
}

fn type_and_len(major: u8, len: u64, out: &mut Vec<u8>) {
    let head = major << 5;
    if len < 24 {
        out.push(head | len as u8);
    } else if len <= u8::MAX as u64 {
        out.extend([head | 24, len as u8]);
    } else if len <= u16::MAX as u64 {
        out.push(head | 25);
        out.extend((len as u16).to_be_bytes());
    } else if len <= u32::MAX as u64 {
        out.push(head | 26);
        out.extend((len as u32).to_be_bytes());
    } else {
        out.push(head | 27);
        out.extend(len.to_be_bytes());
    }
}

fn encode_cbor(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Null => out.push(0xf6),
        Value::Bool(false) => out.push(0xf4),
        Value::Bool(true) => out.push(0xf5),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                type_and_len(0, u, out);
            } else if let Some(i) = n.as_i64() {
                if i >= 0 {
                    type_and_len(0, i as u64, out);
                } else {
                    type_and_len(1, (-(i + 1)) as u64, out);
                }
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(CustodyError::Malformed(
                        "non-finite numbers cannot be encoded as CBOR".into(),
                    ));
                }
                let h = half::f16::from_f64(f);
                if h.is_finite() && h.to_f64() == f {
                    out.push(0xf9);
                    out.extend(h.to_be_bytes());
                } else if (f as f32) as f64 == f {
                    out.push(0xfa);
                    out.extend((f as f32).to_be_bytes());
                } else {
                    out.push(0xfb);
                    out.extend(f.to_be_bytes());
                }
            } else {
                return Err(CustodyError::Malformed("unsupported JSON number".into()));
            }
        }
        Value::String(s) => {
            type_and_len(3, s.len() as u64, out);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            type_and_len(4, items.len() as u64, out);
            for item in items {
                encode_cbor(item, out)?;
            }
        }
        Value::Object(map) => {
            let mut pairs = Vec::with_capacity(map.len());
            for (key, item) in map {
                let mut k = Vec::new();
                type_and_len(3, key.len() as u64, &mut k);
                k.extend_from_slice(key.as_bytes());
                let mut v = Vec::new();
                encode_cbor(item, &mut v)?;
                pairs.push((k, v));
            }
            // RFC 7049 canonical ordering: shorter encoded key first, then byte-wise order.
            pairs.sort_by(|(ka, _), (kb, _)| ka.len().cmp(&kb.len()).then_with(|| ka.cmp(kb)));
            type_and_len(5, pairs.len() as u64, out);
            for (k, v) in pairs {
                out.extend_from_slice(&k);
                out.extend_from_slice(&v);
            }
        }
    }
    Ok(())
}

pub fn canonical_cbor_bytes(value: &Value) -> Result<Vec<u8>> {
    validate_json(value, 0, false)?;
    let mut out = Vec::new();
    encode_cbor(value, &mut out)?;
    Ok(out)
}

pub fn digest_cbor(value: &Value) -> Result<String> {
    Ok(sha256_hex(&canonical_cbor_bytes(value)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_digest_matches_python_compact_sorted_utf8_profile() {
        // python: sha256(json.dumps({"b":1,"a":[True,None,"x"]}, sort_keys=True,
        // separators=(",", ":"), ensure_ascii=False).encode()).hexdigest()
        let v = json!({"b": 1, "a": [true, null, "x"]});
        assert_eq!(
            canonical_json_bytes(&v).unwrap(),
            br#"{"a":[true,null,"x"],"b":1}"#
        );
        assert_eq!(
            digest_json(&v).unwrap(),
            "54a65415ad370228851a1da4b31b6fd42dc58b19a50d35cae759325f7388ce64"
        );
        let spelling: Value = serde_json::from_str(r#"{"n":1.50}"#).unwrap();
        assert_eq!(canonical_json_bytes(&spelling).unwrap(), br#"{"n":1.5}"#);
        let exponent: Value = serde_json::from_str(r#"{"n":8.2e-05}"#).unwrap();
        assert_eq!(
            canonical_json_bytes(&exponent).unwrap(),
            br#"{"n":8.2e-05}"#
        );
    }

    #[test]
    fn ascii_profile_escapes_unicode_and_rejects_floats_when_strict() {
        let v = json!({"x": "é"});
        assert_eq!(
            canonical_json_ascii_bytes(&v).unwrap(),
            br#"{"x":"\u00e9"}"#
        );
        assert!(canonical_json_strict_ascii_bytes(&json!({"x": 1.5})).is_err());
        assert!(canonical_json_strict_ascii_bytes(&json!({"x": 1})).is_ok());
    }

    #[test]
    fn cbor_is_deterministic_and_canonical_ordered() {
        let v = json!({"aa": 1, "b": 2, "arr": [true, null, -1]});
        let got = canonical_cbor_bytes(&v).unwrap();
        let expect = vec![
            0xa3, 0x61, b'b', 0x02, 0x62, b'a', b'a', 0x01, 0x63, b'a', b'r', b'r', 0x83, 0xf5,
            0xf6, 0x20,
        ];
        assert_eq!(got, expect);
        assert_eq!(digest_cbor(&v).unwrap(), sha256_hex(&expect));
        assert_eq!(
            canonical_cbor_bytes(&json!({"n": 1.5})).unwrap(),
            vec![0xa1, 0x61, b'n', 0xf9, 0x3e, 0x00]
        );
    }
}

//! NVIDIA GPU verdicts. Adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/attest/nras.rs

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{ECDSA_P384_SHA384_FIXED, UnparsedPublicKey};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::http::{Clock, Http};

pub const NRAS_ATTEST_URL: &str = "https://nras.attestation.nvidia.com/v3/attest/gpu";
pub const NRAS_JWKS_URL: &str = "https://nras.attestation.nvidia.com/.well-known/jwks.json";

const OVERALL_CLAIM: &str = "x-nvidia-overall-att-result";

const MAX_NBF_WAIT_SECONDS: u64 = 5;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GpuVerdict {
    pub kid: String,
    pub gpus: usize,
}

fn b64(part: &str, what: &str) -> Result<Vec<u8>, String> {
    URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|e| format!("NRAS token: {what} is not base64url: {e}"))
}

fn json_object(bytes: &[u8], what: &str) -> Result<serde_json::Map<String, Value>, String> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(format!("NRAS token: {what} is not a JSON object")),
        Err(e) => Err(format!("NRAS token: {what} is not JSON: {e}")),
    }
}

fn jwks_point(jwks: &[u8], kid: &str) -> Result<Vec<u8>, String> {
    let doc: Value =
        serde_json::from_slice(jwks).map_err(|e| format!("NRAS JWKS is not JSON: {e}"))?;
    let keys = doc
        .get("keys")
        .and_then(Value::as_array)
        .ok_or("NRAS JWKS has no keys array")?;
    let mut found = keys
        .iter()
        .filter(|k| k.get("kid").and_then(Value::as_str) == Some(kid));
    let key = found
        .next()
        .ok_or_else(|| format!("NRAS JWKS has no key with the token's kid {kid:?}"))?;
    if found.next().is_some() {
        return Err(format!("NRAS JWKS has more than one key with kid {kid:?}"));
    }
    let field = |name: &str| key.get(name).and_then(Value::as_str);
    if field("kty") != Some("EC") {
        return Err(format!("NRAS JWKS key {kid:?} is not kty EC"));
    }
    if field("crv") != Some("P-384") {
        return Err(format!("NRAS JWKS key {kid:?} is not crv P-384"));
    }
    if key.get("alg").is_some() && field("alg") != Some("ES384") {
        return Err(format!("NRAS JWKS key {kid:?} is not for alg ES384"));
    }
    if key.get("use").is_some() && field("use") != Some("sig") {
        return Err(format!("NRAS JWKS key {kid:?} is not for use sig"));
    }
    let coord = |name: &str| -> Result<Vec<u8>, String> {
        let s = field(name).ok_or_else(|| format!("NRAS JWKS key {kid:?} has no {name}"))?;
        let v = URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|e| format!("NRAS JWKS key {kid:?}: {name} is not base64url: {e}"))?;
        if v.len() != 48 {
            return Err(format!("NRAS JWKS key {kid:?}: {name} is not 48 bytes"));
        }
        Ok(v)
    };
    let mut point = Vec::with_capacity(97);
    point.push(0x04);
    point.extend(coord("x")?);
    point.extend(coord("y")?);
    Ok(point)
}

fn authenticate_es384_jwt(token: &str, jwks: &[u8]) -> Result<(String, Value), String> {
    let parts: Vec<&str> = token.split('.').collect();
    let [h, c, s] = parts[..] else {
        return Err("NRAS token: not three dot-separated parts".into());
    };
    let header = json_object(&b64(h, "header")?, "header")?;
    match header.get("alg").and_then(Value::as_str) {
        Some("ES384") => {}
        _ => return Err("NRAS token: alg is not ES384".into()),
    }
    if header.contains_key("crit") {
        return Err("NRAS token: header carries crit extensions".into());
    }
    let kid = header
        .get("kid")
        .and_then(Value::as_str)
        .ok_or("NRAS token: header has no kid")?
        .to_string();
    let point = jwks_point(jwks, &kid)?;
    let sig = b64(s, "signature")?;
    if sig.len() != 96 {
        return Err("NRAS token: signature is not 96 bytes".into());
    }
    let signed = &token[..h.len() + 1 + c.len()];
    UnparsedPublicKey::new(&ECDSA_P384_SHA384_FIXED, &point)
        .verify(signed.as_bytes(), &sig)
        .map_err(|_| format!("NRAS token: signature does not verify under kid {kid:?}"))?;
    let claims = json_object(&b64(c, "payload")?, "payload")?;
    Ok((kid, Value::Object(claims)))
}

enum TimeError {
    ExpMissingOrMalformed,
    Expired,
    NbfMalformed,
    NotYetValid { nbf: u64, now: u64 },
}

impl TimeError {
    fn message(self) -> String {
        match self {
            Self::ExpMissingOrMalformed => {
                "NRAS token: exp is missing or not a non-negative integer".into()
            }
            Self::Expired => "NRAS token: expired (exp has passed)".into(),
            Self::NbfMalformed => "NRAS token: nbf is not a non-negative integer".into(),
            Self::NotYetValid { nbf, now } => {
                format!("NRAS token: nbf is in the future (nbf={nbf}, now={now})")
            }
        }
    }
}

fn check_time(claims: &Value, now: u64) -> Result<(), TimeError> {
    let exp = claims
        .get("exp")
        .and_then(Value::as_u64)
        .ok_or(TimeError::ExpMissingOrMalformed)?;
    if exp <= now {
        return Err(TimeError::Expired);
    }
    if let Some(nbf) = claims.get("nbf") {
        let nbf = nbf.as_u64().ok_or(TimeError::NbfMalformed)?;
        if nbf > now {
            return Err(TimeError::NotYetValid { nbf, now });
        }
    }
    Ok(())
}

fn check_live_time(claims: &Value, clock: &dyn Clock) -> Result<(), TimeError> {
    match check_time(claims, clock.now_unix()) {
        Err(TimeError::NotYetValid { nbf, now })
            if nbf - now <= MAX_NBF_WAIT_SECONDS
                && clock.wait_for_time_advance(Duration::from_secs(nbf - now)) =>
        {
            check_time(claims, clock.now_unix())
        }
        result => result,
    }
}

fn gpu_tokens(answer: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    answer
        .get(1)
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| "NRAS attest answer has no per-GPU tokens".to_string())
}

fn check_nonce(claims: &Value, nonce_hex: &str) -> Result<(), String> {
    match claims.get("eat_nonce").and_then(Value::as_str) {
        Some(n) if n.eq_ignore_ascii_case(nonce_hex) => Ok(()),
        _ => Err("NRAS token: eat_nonce is not the request nonce".into()),
    }
}

fn check_gpu(
    name: &str,
    token: &str,
    overall: &Value,
    jwks: &[u8],
    nonce_hex: &str,
) -> Result<(), String> {
    let digest = overall
        .pointer(&format!("/submods/{name}/1/1"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("NRAS verdict does not cover {name}"))?;
    if !digest.eq_ignore_ascii_case(&hex::encode(Sha256::digest(token.as_bytes()))) {
        return Err(format!("NRAS verdict covers a different token for {name}"));
    }
    let (_, claims) = authenticate_es384_jwt(token, jwks)?;
    check_nonce(&claims, nonce_hex)?;
    if claims.get("dbgstat").and_then(Value::as_str) != Some("disabled") {
        return Err(format!("{name} allows debugging"));
    }
    if claims.get("secboot") != Some(&Value::Bool(true)) {
        return Err(format!("{name} did not boot securely"));
    }
    if claims.get("measres").and_then(Value::as_str) != Some("success") {
        return Err(format!("{name} measurements do not match NVIDIA's"));
    }
    Ok(())
}

pub fn verify(
    http: &dyn Http,
    clock: &dyn Clock,
    nvidia_payload: &str,
    nonce_hex: &str,
) -> Result<GpuVerdict, String> {
    let nonce = crate::json::top_level_string(nvidia_payload.as_bytes(), "nonce")
        .ok_or("GPU evidence is not a JSON object with exactly one string nonce")?;
    if !nonce.eq_ignore_ascii_case(nonce_hex) {
        return Err("GPU evidence nonce does not match the request nonce".into());
    }
    let resp = http
        .post_json(NRAS_ATTEST_URL, nvidia_payload.as_bytes())
        .map_err(|e| format!("NRAS attest: {e}"))?;
    if resp.status != 200 {
        return Err(format!("NRAS attest returned status {}", resp.status));
    }
    let answer: Value = serde_json::from_slice(&resp.body)
        .map_err(|e| format!("NRAS attest answer is not JSON: {e}"))?;
    let token = answer
        .pointer("/0/1")
        .and_then(Value::as_str)
        .ok_or("NRAS attest answer has no overall token at [0][1]")?;
    let jwks = http
        .get(NRAS_JWKS_URL)
        .map_err(|e| format!("NRAS JWKS: {e}"))?;
    if jwks.status != 200 {
        return Err(format!("NRAS JWKS returned status {}", jwks.status));
    }
    let (kid, claims) = authenticate_es384_jwt(token, &jwks.body)?;
    check_live_time(&claims, clock).map_err(TimeError::message)?;
    check_nonce(&claims, nonce_hex)?;
    if claims.get(OVERALL_CLAIM) != Some(&Value::Bool(true)) {
        return Err(format!("NRAS verdict: {OVERALL_CLAIM} is not true"));
    }
    let gpus = gpu_tokens(&answer)?;
    let covered = claims
        .get("submods")
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
    if covered != gpus.len() {
        return Err("NRAS verdict and per-GPU tokens name different GPUs".into());
    }
    for (name, t) in gpus {
        let t = t
            .as_str()
            .ok_or_else(|| format!("NRAS token for {name} is not a string"))?;
        check_gpu(name, t, &claims, &jwks.body, nonce_hex)?;
    }
    Ok(GpuVerdict {
        kid,
        gpus: gpus.len(),
    })
}

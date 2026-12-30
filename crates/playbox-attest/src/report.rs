//! The provider's attestation report and what each entry must bind. Adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/attest/report.rs

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::tdx::Event;

#[derive(Debug, Clone, Deserialize)]
pub struct ReportResponse {
    pub gateway_attestation: Option<Evidence>,
    pub model_attestations: Option<Vec<Evidence>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Evidence {
    #[serde(default)]
    pub intel_quote: String,
    #[serde(default)]
    pub dstack_attestation: Option<String>,
    pub signing_address: String,
    pub signing_algo: String,
    pub tls_cert_fingerprint: Option<String>,
    pub nvidia_payload: Option<String>,
    pub info: Option<serde_json::Value>,
    pub model_name: Option<String>,
    #[serde(default)]
    pub event_log: Option<serde_json::Value>,
}

impl Evidence {
    pub fn events(&self) -> Result<Vec<Event>, String> {
        let raw = self.event_log.as_ref().ok_or("entry has no event_log")?;
        match raw {
            serde_json::Value::String(s) => serde_json::from_str(s),
            other => Vec::<Event>::deserialize(other),
        }
        .map_err(|e| format!("event_log: {e}"))
    }

    #[must_use]
    pub fn app_name(&self) -> Option<String> {
        self.info
            .as_ref()?
            .get("app_name")?
            .as_str()
            .map(|s| s.chars().filter(|c| !c.is_control()).take(80).collect())
    }
}

#[must_use]
pub fn report_url(base: &str, model: &str, nonce: &[u8; 32]) -> String {
    let model: String = url::form_urlencoded::byte_serialize(model.as_bytes()).collect();
    format!(
        "{}/attestation/report?model={model}&nonce={}&signing_algo=ed25519&provider=near&include_tls_fingerprint=true",
        base.trim_end_matches('/'),
        hex::encode(nonce)
    )
}

pub fn hex32(s: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(s).map_err(|_| "expected 64 hex digits".to_string())?;
    <[u8; 32]>::try_from(bytes.as_slice())
        .map_err(|_| format!("expected 32 bytes, got {}", bytes.len()))
}

pub fn ed25519_key(e: &Evidence) -> Result<[u8; 32], String> {
    if e.signing_algo != "ed25519" {
        return Err(format!("signing_algo is {:?}, not ed25519", e.signing_algo));
    }
    hex32(&e.signing_address).map_err(|err| format!("ed25519 signing_address: {err}"))
}

pub fn check_report_data(
    report_data: &[u8; 64],
    e: &Evidence,
    nonce: &[u8; 32],
) -> Result<(), String> {
    if report_data[32..64] != nonce[..] {
        return Err("report_data does not embed the request nonce".into());
    }
    let key = ed25519_key(e)?;
    let expected: [u8; 32] = match &e.tls_cert_fingerprint {
        Some(fp) => {
            let fp = hex32(fp).map_err(|err| format!("tls_cert_fingerprint: {err}"))?;
            let mut h = Sha256::new();
            h.update(key);
            h.update(fp);
            h.finalize().into()
        }
        None => key,
    };
    if report_data[0..32] != expected {
        return Err(
            "report_data does not bind the signing key and TLS certificate fingerprint".into(),
        );
    }
    Ok(())
}

pub fn app_compose(info: Option<&serde_json::Value>) -> Result<String, String> {
    let tcb = info
        .and_then(|i| i.get("tcb_info"))
        .ok_or("info has no tcb_info (app_compose)")?;
    let parsed;
    let tcb = match tcb {
        serde_json::Value::String(s) => {
            parsed = serde_json::from_str::<serde_json::Value>(s)
                .map_err(|e| format!("info.tcb_info is not JSON: {e}"))?;
            &parsed
        }
        other => other,
    };
    tcb.get("app_compose")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "info.tcb_info has no app_compose string".to_string())
}

pub fn mr_config_compose(mr_config_id: &[u8; 48]) -> Result<[u8; 32], String> {
    if mr_config_id[0] != 0x01 {
        return Err(format!(
            "mr_config_id starts with {:02x}, not 01 (compose hash)",
            mr_config_id[0]
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&mr_config_id[1..33]);
    Ok(out)
}

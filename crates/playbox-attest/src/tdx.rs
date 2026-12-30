//! Intel TDX quotes. Adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/attest/tdx.rs

use dcap_qvl::QuoteCollateralV3;
use dcap_qvl::quote::Quote;
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256, Sha384};

use crate::http::{Http, HttpResponse};

pub const INTEL_PCS: &str = "https://api.trustedservices.intel.com";
pub const INTEL_ROOT_CA_CRL_URL: &str =
    "https://certificates.trustedservices.intel.com/IntelSGXRootCA.der";

const PCK_CERT_CHAIN: u16 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcsUrls {
    pub pck_crl: String,
    pub tcb_info: String,
    pub qe_identity: String,
    pub root_ca_crl: String,
}

pub fn pcs_urls(fmspc: &[u8; 6], ca: &str) -> PcsUrls {
    PcsUrls {
        pck_crl: format!("{INTEL_PCS}/sgx/certification/v4/pckcrl?ca={ca}&encoding=der"),
        tcb_info: format!(
            "{INTEL_PCS}/tdx/certification/v4/tcb?fmspc={}&update=standard",
            hex::encode_upper(fmspc)
        ),
        qe_identity: format!("{INTEL_PCS}/tdx/certification/v4/qe/identity?update=standard"),
        root_ca_crl: INTEL_ROOT_CA_CRL_URL.to_string(),
    }
}

pub fn percent_decode(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
                .ok_or("malformed percent escape")?;
            let hex = std::str::from_utf8(hex).map_err(|_| "malformed percent escape")?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| "malformed percent escape")?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "percent-decoded value is not UTF-8".to_string())
}

fn parse_tdx(quote: &[u8]) -> Result<Quote, String> {
    let q = Quote::parse(quote).map_err(|e| format!("cannot parse quote: {e:#}"))?;
    if q.report.as_td10().is_none() {
        return Err("not a TDX quote".to_string());
    }
    Ok(q)
}

fn get_ok(http: &dyn Http, url: &str) -> Result<HttpResponse, String> {
    let r = http.get(url)?;
    if !(200..300).contains(&r.status) {
        return Err(format!("{url}: HTTP {}", r.status));
    }
    Ok(r)
}

fn issuer_chain(r: &HttpResponse, url: &str, names: &[&str]) -> Result<String, String> {
    let value = names
        .iter()
        .find_map(|n| r.header(n))
        .ok_or_else(|| format!("{url}: missing {} header", names[0]))?;
    percent_decode(value).map_err(|e| format!("{url}: {} header: {e}", names[0]))
}

#[derive(Deserialize)]
struct TcbInfoResponse<'a> {
    #[serde(rename = "tcbInfo", borrow)]
    tcb_info: &'a RawValue,
    signature: String,
}

#[derive(Deserialize)]
struct QeIdentityResponse<'a> {
    #[serde(rename = "enclaveIdentity", borrow)]
    enclave_identity: &'a RawValue,
    signature: String,
}

fn signature(hex_sig: &str, url: &str) -> Result<Vec<u8>, String> {
    hex::decode(hex_sig).map_err(|_| format!("{url}: signature is not hex"))
}

pub fn fetch_collateral(http: &dyn Http, quote: &[u8]) -> Result<QuoteCollateralV3, String> {
    let q = parse_tdx(quote)?;
    let cert_type = q.inner_cert_type();
    if cert_type != PCK_CERT_CHAIN {
        return Err(format!(
            "unsupported PCK certification data type {cert_type}"
        ));
    }
    let pck_chain = String::from_utf8(q.inner_cert_data().to_vec())
        .map_err(|_| "PCK certificate chain in the quote is not UTF-8".to_string())?;
    let fmspc = dcap_qvl::intel::quote_fmspc(&q).map_err(|e| format!("quote FMSPC: {e:#}"))?;
    let ca = dcap_qvl::intel::quote_ca(&q).map_err(|e| format!("quote PCK CA: {e:#}"))?;
    let u = pcs_urls(&fmspc, ca.as_id_str());

    let r = get_ok(http, &u.pck_crl)?;
    let pck_crl_issuer_chain = issuer_chain(&r, &u.pck_crl, &["SGX-PCK-CRL-Issuer-Chain"])?;
    let pck_crl = r.body;

    let r = get_ok(http, &u.tcb_info)?;
    let tcb_info_issuer_chain = issuer_chain(
        &r,
        &u.tcb_info,
        &["TCB-Info-Issuer-Chain", "SGX-TCB-Info-Issuer-Chain"],
    )?;
    let tcb: TcbInfoResponse =
        serde_json::from_slice(&r.body).map_err(|e| format!("{}: {e}", u.tcb_info))?;
    let tcb_info = tcb.tcb_info.get().to_string();
    let tcb_info_signature = signature(&tcb.signature, &u.tcb_info)?;

    let r = get_ok(http, &u.qe_identity)?;
    let qe_identity_issuer_chain =
        issuer_chain(&r, &u.qe_identity, &["SGX-Enclave-Identity-Issuer-Chain"])?;
    let qe: QeIdentityResponse =
        serde_json::from_slice(&r.body).map_err(|e| format!("{}: {e}", u.qe_identity))?;
    let qe_identity = qe.enclave_identity.get().to_string();
    let qe_identity_signature = signature(&qe.signature, &u.qe_identity)?;

    let root_ca_crl = get_ok(http, &u.root_ca_crl)?.body;

    Ok(QuoteCollateralV3 {
        pck_crl_issuer_chain,
        root_ca_crl,
        pck_crl,
        tcb_info_issuer_chain,
        tcb_info,
        tcb_info_signature,
        qe_identity_issuer_chain,
        qe_identity,
        qe_identity_signature,
        pck_certificate_chain: Some(pck_chain),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdxClaims {
    pub tcb_status: String,
    pub advisory_ids: Vec<String>,
    pub report_data: [u8; 64],
    pub mr_config_id: [u8; 48],
    pub mr_td: [u8; 48],
    pub rtmr: [[u8; 48]; 4],
}

pub fn verify_quote(
    quote: &[u8],
    collateral: &QuoteCollateralV3,
    now_unix: u64,
) -> Result<TdxClaims, String> {
    parse_tdx(quote)?;
    let v = dcap_qvl::verify::ring::verify(quote, collateral, now_unix)
        .map_err(|e| format!("TDX quote verification failed: {e:#}"))?;
    let td = v
        .report
        .as_td10()
        .ok_or_else(|| "not a TDX quote".to_string())?;
    Ok(TdxClaims {
        tcb_status: v.status,
        advisory_ids: v.advisory_ids,
        report_data: td.report_data,
        mr_config_id: td.mr_config_id,
        mr_td: td.mr_td,
        rtmr: [td.rt_mr0, td.rt_mr1, td.rt_mr2, td.rt_mr3],
    })
}

impl TdxClaims {
    #[must_use]
    pub fn os_measurement(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.mr_td);
        for r in &self.rtmr[..3] {
            h.update(r);
        }
        format!("tdx:{}", hex::encode(h.finalize()))
    }
}

pub fn verify(http: &dyn Http, quote: &[u8], now_unix: u64) -> Result<TdxClaims, String> {
    let collateral = fetch_collateral(http, quote)?;
    verify_quote(quote, &collateral, now_unix)
}

pub fn check_tcb(status: &str, allow_out_of_date: bool) -> Result<(), String> {
    match status {
        "UpToDate" => Ok(()),
        "OutOfDate" if allow_out_of_date => Ok(()),
        "OutOfDate" => Err(
            "the machine's Intel security updates are out of date (set allow_tcb_out_of_date to accept)"
                .into(),
        ),
        other => Err(format!("TDX TCB status {other:?} is not accepted")),
    }
}

const RUNTIME_EVENT: u32 = 0x0800_0001;

#[derive(Debug, Clone, Deserialize)]
pub struct Event {
    imr: u32,
    event_type: u32,
    event: String,
    event_payload: String,
}

/// The software hash the guest measured into RTMR3 itself, unlike `mr_config_id`, which the machine's operator sets. Layout: <https://github.com/Dstack-TEE/dstack/blob/master/attestation.md>
pub fn measured_compose(rtmr3: &[u8; 48], events: &[Event]) -> Result<[u8; 32], String> {
    let mut acc = [0u8; 48];
    let mut compose = None;
    let mut booted = false;
    for e in events.iter().filter(|e| e.imr == 3) {
        if e.event_type != RUNTIME_EVENT {
            return Err("event log: unexpected event type in RTMR3".into());
        }
        let payload = hex::decode(&e.event_payload)
            .map_err(|_| "event log: payload is not hex".to_string())?;
        let mut d = Sha384::new();
        d.update(e.event_type.to_le_bytes());
        d.update(b":");
        d.update(e.event.as_bytes());
        d.update(b":");
        d.update(&payload);
        let mut next = Sha384::new();
        next.update(acc);
        next.update(d.finalize());
        acc = next.finalize().into();
        match e.event.as_str() {
            "compose-hash" => {
                if booted || compose.is_some() {
                    return Err("event log: compose-hash is repeated or late".into());
                }
                compose = Some(
                    <[u8; 32]>::try_from(payload.as_slice())
                        .map_err(|_| "event log: compose-hash is not 32 bytes".to_string())?,
                );
            }
            "boot-mr-done" => booted = true,
            _ => {}
        }
    }
    if &acc != rtmr3 {
        return Err("event log does not replay to the quote's RTMR3".into());
    }
    compose.ok_or_else(|| "event log has no compose-hash".to_string())
}

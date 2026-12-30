//! Checks that a model API runs a known build inside genuine confidential hardware, and that each answer came from it. Adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/attest.rs
//! What differs, and what this does not cover: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md

pub use rustls;
pub mod http;
pub mod json;
pub mod nras;
pub mod pin;
pub mod receipt;
pub mod report;
pub mod session;
pub mod snp;
mod snp_roots;
pub mod tdx;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use http::{Clock, Exchange, FixedClock, Http, Recorder, Replay};
use report::{Evidence, ReportResponse};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Gateway,
    Model,
}

impl Role {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Gateway => "gateway",
            Role::Model => "model",
        }
    }
}

/// One build the host's owner trusts: the software (`compose`) together with the firmware and kernel it ran on (`os`). Why both: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub role: Role,
    pub compose: String,
    pub os: String,
}

impl Build {
    pub fn validate(&self) -> Result<(), String> {
        let lower_hex = |s: &str, n: usize| {
            s.len() == n && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        if !lower_hex(&self.compose, 64) {
            return Err(format!(
                "compose {:?} is not 64 lowercase hex digits",
                self.compose
            ));
        }
        let ok = match self.os.split_once(':') {
            Some(("tdx", h)) => lower_hex(h, 64),
            Some(("snp", h)) => lower_hex(h, 96),
            _ => false,
        };
        if !ok {
            return Err(format!(
                "os {:?} is not tdx:<64 hex> or snp:<96 hex>",
                self.os
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Policy {
    pub trust: BTreeSet<Build>,
    pub allow_tcb_out_of_date: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub model: String,
    #[serde(flatten)]
    pub build: Build,
    pub is_trusted: bool,
    pub app_name: Option<String>,
    pub status: String,
    pub gpus: usize,
    pub signing_key: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attested {
    pub fingerprints: BTreeSet<[u8; 32]>,
    pub gateway_keys: BTreeSet<[u8; 32]>,
    pub model_keys: BTreeMap<String, BTreeSet<[u8; 32]>>,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Refused(String),
    #[error("{}", untrusted_message(.0))]
    Untrusted(BTreeSet<Build>),
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Self::Refused(s)
    }
}

fn untrusted_message(builds: &BTreeSet<Build>) -> String {
    let list: Vec<String> = builds
        .iter()
        .map(|b| format!("{} compose {} on {}", b.role.as_str(), b.compose, b.os))
        .collect();
    format!(
        "genuine hardware, but running builds not in `trust`: {}",
        list.join("; ")
    )
}

impl Attested {
    #[must_use]
    pub fn untrusted(&self) -> BTreeSet<Build> {
        self.entries
            .iter()
            .filter(|e| !e.is_trusted)
            .map(|e| e.build.clone())
            .collect()
    }

    pub fn require_trusted(self) -> Result<Self, Error> {
        let unknown = self.untrusted();
        if unknown.is_empty() {
            Ok(self)
        } else {
            Err(Error::Untrusted(unknown))
        }
    }
}

struct Inspector<'a> {
    http: &'a dyn Http,
    clock: &'a dyn Clock,
    policy: &'a Policy,
}

struct Cpu {
    report_data: [u8; 64],
    compose: [u8; 32],
    os: String,
    status: String,
}

impl Inspector<'_> {
    fn model(
        &self,
        base_url: &str,
        model: &str,
        nonce: &[u8; 32],
        out: &mut Attested,
    ) -> Result<(), String> {
        let resp = self
            .http
            .get(&report::report_url(base_url, model, nonce))
            .map_err(|e| format!("attestation report request failed: {e}"))?;
        if resp.status != 200 {
            return Err(format!("attestation report returned HTTP {}", resp.status));
        }
        let parsed: ReportResponse = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("attestation report is not a valid report: {e}"))?;
        let gateway = parsed
            .gateway_attestation
            .ok_or("attestation report has no gateway_attestation")?;
        let models = parsed
            .model_attestations
            .filter(|m| !m.is_empty())
            .ok_or("attestation report has no model_attestations")?;

        let fp = gateway
            .tls_cert_fingerprint
            .as_deref()
            .ok_or("gateway: no tls_cert_fingerprint")
            .map_err(str::to_string)
            .and_then(report::hex32)
            .map_err(|e| format!("gateway: {e}"))?;
        let (entry, key) = self
            .entry(model, Role::Gateway, &gateway, nonce, 0)
            .map_err(|e| format!("gateway: {e}"))?;
        out.fingerprints.insert(fp);
        out.gateway_keys.insert(key);
        out.entries.push(entry);

        for (i, e) in models.iter().enumerate() {
            let at = |err: String| format!("model_attestations[{i}]: {err}");
            if let Some(name) = e.model_name.as_deref()
                && name != model
            {
                return Err(at(format!(
                    "it is for {name:?}, not the requested {model:?}"
                )));
            }
            let payload = e
                .nvidia_payload
                .as_deref()
                .ok_or_else(|| at("no nvidia_payload (GPU evidence)".into()))?;
            let gpu = nras::verify(self.http, self.clock, payload, &hex::encode(nonce))
                .map_err(|err| at(format!("GPU attestation: {err}")))?;
            let (entry, key) = self
                .entry(model, Role::Model, e, nonce, gpu.gpus)
                .map_err(at)?;
            out.model_keys
                .entry(model.to_string())
                .or_default()
                .insert(key);
            out.entries.push(entry);
        }
        Ok(())
    }

    fn entry(
        &self,
        model: &str,
        role: Role,
        e: &Evidence,
        nonce: &[u8; 32],
        gpus: usize,
    ) -> Result<(Entry, [u8; 32]), String> {
        let cpu = self.cpu(e)?;
        report::check_report_data(&cpu.report_data, e, nonce)?;
        let shown: [u8; 32] =
            Sha256::digest(report::app_compose(e.info.as_ref())?.as_bytes()).into();
        if shown != cpu.compose {
            return Err("the attested compose hash does not match app_compose".into());
        }
        let key = report::ed25519_key(e)?;
        let build = Build {
            role,
            compose: hex::encode(cpu.compose),
            os: cpu.os,
        };
        Ok((
            Entry {
                model: model.to_string(),
                is_trusted: self.policy.trust.contains(&build),
                build,
                app_name: e.app_name(),
                status: cpu.status,
                gpus,
                signing_key: hex::encode(key),
            },
            key,
        ))
    }

    fn cpu(&self, e: &Evidence) -> Result<Cpu, String> {
        match e.dstack_attestation.as_deref() {
            Some(raw) => match snp::decode_dstack_attestation(raw)? {
                snp::DstackEvidence::Tdx { quote } => self.tdx(&quote, e),
                snp::DstackEvidence::SevSnp(s) => {
                    let c = snp::verify(self.http, &s, self.clock.now_unix())
                        .map_err(|err| format!("SEV-SNP report: {err}"))?;
                    let tcb: Vec<String> = c
                        .reported_tcb
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect();
                    Ok(Cpu {
                        report_data: c.report_data,
                        compose: c.compose_hash,
                        os: format!("snp:{}", hex::encode(c.measurement)),
                        status: format!("amd {} {}", c.product, tcb.join(" ")),
                    })
                }
            },
            None if !e.intel_quote.is_empty() => {
                let quote = hex::decode(&e.intel_quote)
                    .map_err(|_| "intel_quote is not hex".to_string())?;
                self.tdx(&quote, e)
            }
            None => Err("no CPU evidence (neither dstack_attestation nor intel_quote)".into()),
        }
    }

    fn tdx(&self, quote: &[u8], e: &Evidence) -> Result<Cpu, String> {
        let c = tdx::verify(self.http, quote, self.clock.now_unix())
            .map_err(|err| format!("TDX quote: {err}"))?;
        tdx::check_tcb(&c.tcb_status, self.policy.allow_tcb_out_of_date)?;
        let compose = tdx::measured_compose(&c.rtmr[3], &e.events()?)?;
        if report::mr_config_compose(&c.mr_config_id)? != compose {
            return Err(
                "mr_config_id and the guest's own measurement name different software".into(),
            );
        }
        let mut status = format!("intel {}", c.tcb_status);
        if !c.advisory_ids.is_empty() {
            status = format!("{status} ({})", c.advisory_ids.join(", "));
        }
        Ok(Cpu {
            report_data: c.report_data,
            compose,
            os: c.os_measurement(),
            status,
        })
    }
}

pub const EVIDENCE_SCHEMA: &str = "playbox.inference_evidence.v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Recording {
    pub schema: String,
    pub base_url: String,
    pub recorded_at: u64,
    pub nonces: Vec<(String, String)>,
    pub exchanges: Vec<Exchange>,
}

impl Recording {
    /// Runs every check again on saved evidence, offline, as of the time it was recorded. NVIDIA's keys come from the recording: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md
    pub fn verify(&self, policy: &Policy) -> Result<Attested, Error> {
        self.verify_at(policy, self.recorded_at)
    }

    pub fn verify_at(&self, policy: &Policy, now_unix: u64) -> Result<Attested, Error> {
        if self.schema != EVIDENCE_SCHEMA {
            return Err(Error::Refused(format!("not a {EVIDENCE_SCHEMA} file")));
        }
        if self.nonces.is_empty() {
            return Err(Error::Refused("the evidence covers no models".into()));
        }
        let mut out = Attested::default();
        let http = Replay(&self.exchanges);
        let inspector = Inspector {
            http: &http,
            clock: &FixedClock(now_unix),
            policy,
        };
        for (model, nonce) in &self.nonces {
            let nonce = report::hex32(nonce)?;
            inspector
                .model(&self.base_url, model, &nonce, &mut out)
                .map_err(|e| format!("model {model}: {e}"))?;
        }
        Ok(out)
    }
}

/// Attests each model with a fresh nonce. Blocking; the result still lists untrusted builds, see [`Attested::require_trusted`]. Nonces: https://docs.rs/getrandom
pub fn attest(
    http: &dyn Http,
    clock: &dyn Clock,
    base_url: &str,
    models: &BTreeSet<String>,
    policy: &Policy,
) -> Result<(Attested, Recording), Error> {
    if models.is_empty() {
        return Err(Error::Refused("no models to attest".into()));
    }
    let recorder = Recorder::new(http);
    let inspector = Inspector {
        http: &recorder,
        clock,
        policy,
    };
    let mut out = Attested::default();
    let mut nonces = Vec::new();
    for model in models {
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|e| format!("random nonce: {e}"))?;
        nonces.push((model.clone(), hex::encode(nonce)));
        inspector
            .model(base_url, model, &nonce, &mut out)
            .map_err(|e| format!("model {model}: {e}"))?;
    }
    let recorded_at = clock.now_unix();
    Ok((
        out,
        Recording {
            schema: EVIDENCE_SCHEMA.into(),
            base_url: base_url.into(),
            recorded_at,
            nonces,
            exchanges: recorder.into_exchanges(),
        },
    ))
}

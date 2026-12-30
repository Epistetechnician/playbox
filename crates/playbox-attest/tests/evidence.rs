//! Real production evidence recorded by nearai-red-sandbox, replayed offline, then tampered with. Source: https://github.com/nearai/nearai-red-sandbox/tree/d06d403/tests/fixtures/near-prod

use std::collections::BTreeSet;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use playbox_attest::{Build, Error, Policy, Recording, Role};
use serde_json::Value;

const TDX: &str = include_str!("fixtures/near-tdx-2026-10-29.json");
const SNP: &str = include_str!("fixtures/near-snp-2026-12-18.json");

fn load(s: &str) -> Recording {
    serde_json::from_str(s).unwrap()
}

fn trusting(r: &Recording) -> Policy {
    let seen = r.verify(&Policy::default()).unwrap();
    Policy {
        trust: seen.entries.into_iter().map(|e| e.build).collect(),
        allow_tcb_out_of_date: false,
    }
}

fn edit(r: &mut Recording, url_part: &str, f: impl FnOnce(&mut Value)) {
    let x = r
        .exchanges
        .iter_mut()
        .find(|x| x.url.contains(url_part))
        .unwrap();
    let mut v: Value = serde_json::from_slice(&STANDARD.decode(&x.body_b64).unwrap()).unwrap();
    f(&mut v);
    x.body_b64 = STANDARD.encode(serde_json::to_vec(&v).unwrap());
}

fn refused(r: &Recording) -> String {
    match r.verify(&Policy::default()) {
        Err(Error::Refused(m)) => m,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn real_evidence_verifies_and_nothing_is_trusted_by_default() {
    for (raw, tee) in [(TDX, "tdx:"), (SNP, "snp:")] {
        let r = load(raw);
        let seen = r.verify(&Policy::default()).unwrap();
        assert_eq!(seen.entries.len(), 2);
        assert_eq!(seen.entries[0].build.role, Role::Gateway);
        assert_eq!(seen.entries[1].build.role, Role::Model);
        assert!(seen.entries[1].build.os.starts_with(tee));
        assert!(seen.entries[1].gpus > 0);
        assert!(seen.entries.iter().all(|e| e.build.validate().is_ok()));
        assert_eq!(seen.fingerprints.len(), 1);
        assert_eq!(seen.gateway_keys.len(), 1);
        assert!(matches!(seen.require_trusted(), Err(Error::Untrusted(b)) if b.len() == 2));
        assert!(r.verify(&trusting(&r)).unwrap().require_trusted().is_ok());
    }
}

#[test]
fn trust_needs_the_role_the_software_and_the_os_together() {
    for raw in [TDX, SNP] {
        let r = load(raw);
        let good = trusting(&r);
        for change in [
            |b: &mut Build| b.os = format!("tdx:{}", "0".repeat(64)),
            |b: &mut Build| b.compose = "0".repeat(64),
            |b: &mut Build| {
                b.role = match b.role {
                    Role::Gateway => Role::Model,
                    Role::Model => Role::Gateway,
                }
            },
        ] {
            let trust: BTreeSet<Build> = good
                .trust
                .iter()
                .cloned()
                .map(|mut b| {
                    change(&mut b);
                    b
                })
                .collect();
            let p = Policy {
                trust,
                ..Policy::default()
            };
            assert!(r.verify(&p).unwrap().require_trusted().is_err());
        }
    }
}

#[test]
fn a_forged_report_is_refused() {
    let gw = "/gateway_attestation";
    let m0 = "/model_attestations/0";
    let cases: [(&str, String, Value, &str); 8] = [
        (
            TDX,
            format!("{gw}/tls_cert_fingerprint"),
            "11".repeat(32).into(),
            "bind",
        ),
        (
            TDX,
            format!("{gw}/signing_address"),
            "11".repeat(32).into(),
            "bind",
        ),
        (
            TDX,
            format!("{m0}/signing_address"),
            "11".repeat(32).into(),
            "bind",
        ),
        (
            SNP,
            format!("{m0}/signing_address"),
            "11".repeat(32).into(),
            "bind",
        ),
        (
            TDX,
            format!("{m0}/model_name"),
            "other/model".into(),
            "requested",
        ),
        (TDX, format!("{gw}/signing_algo"), "ecdsa".into(), "ed25519"),
        (
            TDX,
            format!("{gw}/event_log"),
            Value::Array(vec![]),
            "RTMR3",
        ),
        (TDX, format!("{m0}/nvidia_payload"), "{}".into(), "nonce"),
    ];
    for (raw, at, value, why) in cases {
        let mut r = load(raw);
        edit(&mut r, "/attestation/report", |v| {
            *v.pointer_mut(&at).unwrap() = value;
        });
        let e = refused(&r);
        assert!(e.contains(why), "{at}: {e}");
    }
}

#[test]
fn other_software_cannot_borrow_a_quote() {
    for raw in [TDX, SNP] {
        let mut r = load(raw);
        edit(&mut r, "/attestation/report", |v| {
            let info = &mut v["model_attestations"][0]["info"];
            info["tcb_info"] = serde_json::json!({"app_compose": "services: {evil: {}}"});
        });
        let e = refused(&r);
        assert!(e.contains("app_compose"), "{e}");
    }
}

#[test]
fn flipping_any_sampled_quote_bit_is_refused() {
    let good = load(TDX);
    for at in [60usize, 190, 240, 380, 420, 520, 600, 700, 900] {
        let mut r = good.clone();
        edit(&mut r, "/attestation/report", |v| {
            let q = &mut v["gateway_attestation"]["intel_quote"];
            let mut b = q.as_str().unwrap().as_bytes().to_vec();
            b[at * 2] = if b[at * 2] == b'0' { b'1' } else { b'0' };
            *q = String::from_utf8(b).unwrap().into();
        });
        let e = refused(&r);
        assert!(e.contains("TDX quote"), "byte {at}: {e}");
    }
}

#[test]
fn a_replayed_nonce_is_refused() {
    let mut r = load(TDX);
    let old = r.nonces[0].1.clone();
    let new = "ab".repeat(32);
    r.nonces[0].1.clone_from(&new);
    for x in &mut r.exchanges {
        x.url = x.url.replace(&old, &new);
    }
    assert!(refused(&r).contains("nonce"));
}

#[test]
fn a_gpu_verdict_for_another_gpu_or_missing_gpu_is_refused() {
    let mut r = load(SNP);
    edit(&mut r, "nras.attestation.nvidia.com/v3", |v| {
        let m = v[1].as_object_mut().unwrap();
        let k = m.keys().next().unwrap().clone();
        m.remove(&k);
    });
    assert!(refused(&r).contains("different GPUs"));

    let mut r = load(SNP);
    edit(&mut r, "nras.attestation.nvidia.com/v3", |v| {
        let m = v[1].as_object_mut().unwrap();
        let vals: Vec<Value> = m.values().cloned().collect();
        for (i, slot) in m.values_mut().enumerate() {
            *slot = vals[(i + 1) % vals.len()].clone();
        }
    });
    let e = refused(&r);
    assert!(e.contains("different token"), "{e}");
}

#[test]
fn old_evidence_is_refused_at_a_later_time() {
    for raw in [TDX, SNP] {
        let r = load(raw);
        let later = r.recorded_at + 7 * 24 * 3600;
        assert!(r.verify_at(&Policy::default(), later).is_err());
    }
}

#[test]
fn the_recorded_files_that_the_secret_scan_skips_have_not_changed() {
    use sha2::{Digest, Sha256};
    for (raw, want) in [
        (
            TDX,
            "bcc30dd05c6ed8c8ba2fe634de504be5e2e928e5f8d9b3f68bb265720aadeb66",
        ),
        (
            SNP,
            "4b8a8175b56369e78931af5e86fb3e40e5bb2a37393bcc60467bcea714135974",
        ),
    ] {
        assert_eq!(hex::encode(Sha256::digest(raw)), want);
    }
}

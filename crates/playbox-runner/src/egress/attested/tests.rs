use super::super::{EgressConfig, Proxy};
use super::*;
use crate::secrets::SecretStore;
use ed25519_dalek::{Signer as _, SigningKey};
use playbox_attest::pin::spki_sha256;
use playbox_attest::rustls::{self, pki_types::PrivateKeyDer};
use playbox_attest::session::Source;
use playbox_attest::{Attested, Entry, Error, Recording, Role, EVIDENCE_SCHEMA};
use std::io::Write as _;
use std::sync::atomic::AtomicUsize;
use tokio::io::AsyncReadExt;

const MODEL: &str = "org/model";
const SECRET: &str = "fake-key-for-tests";
const ANSWER: &str = r#"{"id":"chat-1","choices":[{"text":"hello"}]}"#;
const EVENTS: [&str; 3] = [
    "data: {\"id\":\"chat-1\",\"d\":\"one\"}\n\n",
    "data: {\"id\":\"chat-1\",\"d\":\"two\"}\n\n",
    "data: [DONE]\n\n",
];

#[derive(Clone, Copy, PartialEq)]
enum Receipt {
    Good,
    WrongAnswer,
    WrongKey,
}

struct Server {
    port: u16,
    fp: [u8; 32],
    roots: Arc<rustls::RootCertStore>,
    seen: Arc<Mutex<Vec<String>>>,
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

async fn server(receipt: Receipt, sse: bool, status: u16) -> Server {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = ck.cert.der().clone();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let fp = spki_sha256(&cert).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert],
            PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let last = Arc::new(Mutex::new([0u8; 32]));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, log, last) = (acceptor.clone(), log.clone(), last.clone());
            tokio::spawn(async move {
                let Ok(mut s) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = Vec::new();
                let (head, body) = loop {
                    let mut b = [0u8; 4096];
                    let n = s.read(&mut b).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&b[..n]);
                    let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..at]).to_lowercase();
                    let want = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |n| n.parse::<usize>().unwrap());
                    if buf.len() >= at + 4 + want {
                        break (head, buf[at + 4..].to_vec());
                    }
                };
                log.lock().unwrap().push(head.clone());
                let events = EVENTS.concat();
                let answer = if sse { events.as_str() } else { ANSWER };
                let (code, kind, out) = if head.starts_with("get /v1/signature/") {
                    let req = hex(&*last.lock().unwrap());
                    let resp = match receipt {
                        Receipt::WrongAnswer => hex(&sha(b"other")),
                        _ => hex(&sha(answer.as_bytes())),
                    };
                    let text = format!("{MODEL}:{req}:{resp}");
                    let k = match receipt {
                        Receipt::WrongKey => SigningKey::from_bytes(&[8; 32]),
                        _ => key(),
                    };
                    let r = serde_json::json!({
                        "text": text,
                        "signature": hex(&k.sign(text.as_bytes()).to_bytes()),
                        "signing_address": hex(&k.verifying_key().to_bytes()),
                        "signing_algo": "ed25519",
                    });
                    (200, "application/json", r.to_string())
                } else {
                    *last.lock().unwrap() = sha(&body);
                    let kind = if sse {
                        "text/event-stream"
                    } else {
                        "application/json"
                    };
                    (status, kind, answer.to_string())
                };
                let head = format!("HTTP/1.1 {code} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", out.len());
                let _ = s.write_all(head.as_bytes()).await;
                for part in out.split_inclusive("\n\n") {
                    let _ = s.write_all(part.as_bytes()).await;
                    let _ = s.flush().await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let _ = s.shutdown().await;
            });
        }
    });
    Server {
        port,
        fp,
        roots: Arc::new(roots),
        seen,
    }
}

struct Fake {
    fps: Vec<[u8; 32]>,
    trusted: bool,
    calls: AtomicUsize,
}

impl Source for Fake {
    fn attest(
        &self,
        s: &Settings,
        _: tokio::runtime::Handle,
    ) -> std::result::Result<(Attested, Recording), Error> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let k = key().verifying_key().to_bytes();
        let a = Attested {
            fingerprints: BTreeSet::from([self.fps[n.min(self.fps.len() - 1)]]),
            gateway_keys: BTreeSet::new(),
            model_keys: [(MODEL.to_string(), BTreeSet::from([k]))].into(),
            entries: vec![Entry {
                model: MODEL.into(),
                build: Build {
                    role: Role::Model,
                    compose: "0".repeat(64),
                    os: format!("tdx:{}", "0".repeat(64)),
                },
                is_trusted: self.trusted,
                app_name: None,
                status: "test".into(),
                gpus: 1,
                signing_key: hex(&k),
            }],
        };
        Ok((
            a,
            Recording {
                schema: EVIDENCE_SCHEMA.into(),
                base_url: s.base_url.clone(),
                recorded_at: n as u64,
                nonces: vec![],
                exchanges: vec![],
            },
        ))
    }
}

struct Rig {
    proxy: Proxy,
    server: Server,
    fake: Arc<Fake>,
    dir: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn upstream(port: u16, stream: bool) -> EgressUpstream {
    serde_json::from_value(serde_json::json!({
        "name": "near", "base": format!("https://localhost:{port}"),
        "auth_header": "authorization", "auth_prefix": "Bearer ", "secret": "k",
        "allow_paths": ["/v1/chat/completions"],
        "attest": {"provider": "nearai", "models": [MODEL], "stream": stream},
    }))
    .unwrap()
}

async fn rig_with(server: Server, stream: bool, trusted: bool, fps: Vec<[u8; 32]>) -> Result<Rig> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = std::env::temp_dir().join(format!("pb-attest-{}", super::super::random_hex_16()?));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("k"))?
        .write_all(SECRET.as_bytes())?;
    let u = upstream(server.port, stream);
    let log = dir.join("log/egress.jsonl");
    let fake = Arc::new(Fake {
        fps,
        trusted,
        calls: AtomicUsize::new(0),
    });
    let settings = u.attest.as_ref().unwrap().settings(&u, Some(&log))?;
    let session = Session::with_source(settings.clone(), fake.clone(), server.roots.clone());
    sessions()
        .lock()
        .unwrap()
        .insert(settings, Arc::new(session));
    let cfg = EgressConfig {
        upstreams: vec![u],
        log_file: Some(log),
        max_log_bytes: None,
        membrane: None,
    };
    let proxy = Proxy::start(&cfg, &SecretStore::new(dir.clone()), &["near".into()]).await?;
    Ok(Rig {
        proxy,
        server,
        fake,
        dir,
    })
}

async fn rig(receipt: Receipt, stream: bool) -> Rig {
    let s = server(receipt, stream, 200).await;
    let fp = s.fp;
    rig_with(s, stream, true, vec![fp]).await.unwrap()
}

async fn ask(r: &Rig, model: &str) -> (u16, String) {
    let c = reqwest::Client::builder().no_proxy().build().unwrap();
    let resp = c
        .post(format!("{}/v1/chat/completions", r.proxy.base_url("near")))
        .header("authorization", "Bearer guest")
        .header("content-type", "application/json")
        .body(format!(r#"{{"model":"{model}","messages":[]}}"#))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap_or_default())
}

async fn last(r: &Rig) -> EgressLogEntry {
    for _ in 0..200 {
        if let Some(e) = r.proxy.entries().pop() {
            return e;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nothing was logged");
}

// REQ: BOX-10 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_signed_answer_is_passed_on_and_logged_with_its_evidence() {
    let r = rig(Receipt::Good, false).await;
    assert_eq!(ask(&r, MODEL).await, (200, ANSWER.to_string()));
    let e = last(&r).await;
    let a = e.attested.clone().unwrap();
    assert!(a.verified && e.denied.is_none());
    assert_eq!(a.signer.as_deref(), Some("model"));
    let file = r.dir.join(format!(
        "log/inference-evidence/{}.json",
        a.evidence_sha256.unwrap()
    ));
    assert!(file.is_file());
    let seen = r.server.seen.lock().unwrap().join("\n");
    assert_eq!(
        seen.matches(&format!("authorization: bearer {SECRET}"))
            .count(),
        2
    );
    assert!(!seen.contains("bearer guest"));
    let log = std::fs::read_to_string(r.dir.join("log/egress.jsonl")).unwrap();
    assert!(!log.contains(SECRET) && !log.contains("hello"));
}

// REQ: BOX-10 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn an_answer_without_a_valid_receipt_never_reaches_the_task() {
    for bad in [Receipt::WrongAnswer, Receipt::WrongKey] {
        let r = rig(bad, false).await;
        let (status, body) = ask(&r, MODEL).await;
        assert_eq!(status, 502);
        assert!(!body.contains("hello"), "{body}");
        let e = last(&r).await;
        assert_eq!(e.denied.as_deref(), Some("answer_not_verified"));
        assert!(!e.attested.unwrap().verified);
    }
}

// REQ: BOX-10 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_server_with_an_unattested_key_never_sees_the_prompt_or_the_secret() {
    let s = server(Receipt::Good, false, 200).await;
    let r = rig_with(s, false, true, vec![[1; 32]]).await.unwrap();
    assert_eq!(ask(&r, MODEL).await.0, 502);
    assert_eq!(
        last(&r).await.denied.as_deref(),
        Some("provider_not_attested")
    );
    assert!(r.server.seen.lock().unwrap().is_empty());
    let calls = r.fake.calls.load(Ordering::SeqCst);
    assert_eq!(calls, 4);
    assert_eq!(ask(&r, MODEL).await.0, 502);
    assert_eq!(r.fake.calls.load(Ordering::SeqCst), calls);
}

#[tokio::test]
async fn a_rotated_key_is_accepted_once_it_is_attested() {
    let s = server(Receipt::Good, false, 200).await;
    let fps = vec![[1; 32], s.fp];
    let r = rig_with(s, false, true, fps).await.unwrap();
    assert_eq!(ask(&r, MODEL).await, (200, ANSWER.to_string()));
    assert_eq!(r.fake.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_task_does_not_start_on_an_untrusted_build() {
    let s = server(Receipt::Good, false, 200).await;
    let fp = s.fp;
    let Err(e) = rig_with(s, false, false, vec![fp]).await else {
        panic!("started");
    };
    assert!(format!("{e:#}").contains("not in `trust`"), "{e:#}");
}

#[tokio::test]
async fn only_listed_models_are_sent() {
    let r = rig(Receipt::Good, false).await;
    assert_eq!(ask(&r, "other/model").await.0, 403);
    assert_eq!(
        ask(&r, &format!(r#"{MODEL}","model":"{MODEL}"#)).await.0,
        403
    );
    assert!(r.server.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_error_answer_is_passed_on_but_not_marked_verified() {
    let s = server(Receipt::Good, false, 429).await;
    let fp = s.fp;
    let r = rig_with(s, false, true, vec![fp]).await.unwrap();
    assert_eq!(ask(&r, MODEL).await.0, 429);
    let e = last(&r).await;
    assert_eq!(e.status, 429);
    assert!(!e.attested.unwrap().verified);
}

// REQ: BOX-10 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_stream_ends_early_and_stops_the_upstream_when_its_receipt_is_wrong() {
    let good = rig(Receipt::Good, true).await;
    assert_eq!(ask(&good, MODEL).await, (200, EVENTS.concat()));
    assert!(last(&good).await.attested.unwrap().verified);

    let bad = rig(Receipt::WrongAnswer, true).await;
    let (status, body) = ask(&bad, MODEL).await;
    assert_eq!(status, 200);
    assert!(!body.contains("[DONE]"), "{body}");
    assert_eq!(
        last(&bad).await.denied.as_deref(),
        Some("answer_not_verified")
    );
    let (status, body) = ask(&bad, MODEL).await;
    assert_eq!(status, 502);
    assert!(body.contains("stopped_after_unverified_answer"), "{body}");
}

#[tokio::test]
async fn evidence_expires_and_is_renewed() {
    let s = server(Receipt::Good, false, 200).await;
    let u = upstream(s.port, false);
    let mut settings = u.attest.as_ref().unwrap().settings(&u, None).unwrap();
    settings.max_age = Duration::from_millis(200);
    let fake = Arc::new(Fake {
        fps: vec![s.fp],
        trusted: true,
        calls: AtomicUsize::new(0),
    });
    let session = Session::with_source(settings, fake.clone(), s.roots.clone());
    session.ensure().await.unwrap();
    session.ensure().await.unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    tokio::time::sleep(Duration::from_millis(250)).await;
    session.ensure().await.unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn unsafe_attest_settings_are_refused() {
    let base = serde_json::to_value(upstream(443, false)).unwrap();
    let load = |v: serde_json::Value| {
        EgressConfig::from_json_bytes(&serde_json::to_vec(&serde_json::json!([v])).unwrap())
    };
    assert!(load(base.clone()).is_ok());
    for (at, bad) in [
        ("/insecure_http", serde_json::json!(true)),
        ("/base", serde_json::json!("http://localhost")),
        ("/allow_paths", serde_json::json!(["/v1/*"])),
        (
            "/allow_paths",
            serde_json::json!(["/v1/chat/completions", "/v1/embeddings"]),
        ),
        ("/attest/models", serde_json::json!([])),
        ("/attest/max_age_secs", serde_json::json!(0)),
        ("/attest/provider", serde_json::json!("other")),
        (
            "/attest/trust",
            serde_json::json!([{"role": "model", "compose": "zz", "os": "tdx:zz"}]),
        ),
    ] {
        let mut v = base.clone();
        *v.pointer_mut(at).unwrap() = bad;
        assert!(load(v).is_err(), "accepted {at}");
    }
    let mut v = base;
    v["attest"]["typo"] = serde_json::json!(1);
    assert!(load(v).is_err());
}

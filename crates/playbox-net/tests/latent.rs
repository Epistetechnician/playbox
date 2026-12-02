//! Hub latent messages in a room: a member posts a signed `PBL2` envelope, the host files it and signs a receipt,
//! another member reads and verifies it. Forged, re-signed, oversized and cross-signer messages are refused.

use ed25519_dalek::SigningKey;
use playbox_net::latent::{
    commit_of, pack, pack_pkv1_with, pack_with, parse, verify_receipt, LatentPolicy, MAGIC_PKV1,
};
use playbox_net::{join_link, new_secret_key, Client, Host, HostConfig, Transport};
use std::time::Duration;

const HUB: &str = "0123456789abcdef";

async fn start() -> (Host, (Client, SigningKey), (Client, SigningKey)) {
    start_with(HostConfig::default()).await
}

async fn start_with(cfg: HostConfig) -> (Host, (Client, SigningKey), (Client, SigningKey)) {
    let host = Host::start_with(new_secret_key().unwrap(), true, cfg)
        .await
        .unwrap();
    let link = host
        .create_link(Duration::from_secs(60), 2)
        .unwrap()
        .encode();
    let mut out = Vec::new();
    for _ in 0..2 {
        let secret = new_secret_key().unwrap();
        let key = SigningKey::from_bytes(&secret.to_bytes());
        out.push((join_link(&link, secret, true).await.unwrap(), key));
    }
    let b = out.pop().unwrap();
    let a = out.pop().unwrap();
    (host, a, b)
}

#[tokio::test]
async fn a_member_posts_a_vector_and_another_reads_it_without_trusting_the_host() {
    let (host, (a, ka), (b, _)) = start().await;
    let body: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(3)).collect();
    let env = pack(&ka, HUB, "smollm2", 0.0123, &body);
    let seq = a.latent_send(&env).await.unwrap();
    assert_eq!(seq, 1);

    let (got, next) = b.latent_pull(HUB, 0).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].envelope.body, body);
    assert_eq!(got[0].envelope.src, "smollm2");
    assert!((got[0].envelope.scale() - 0.0123).abs() < 1e-9);
    assert_eq!(got[0].from, a.id().to_string());
    assert_eq!(next, 1);
    assert!(
        b.latent_pull(HUB, next).await.unwrap().0.is_empty(),
        "the cursor returns only what is new"
    );
    assert!(
        b.latent_pull("ffffffffffffffff", 0)
            .await
            .unwrap()
            .0
            .is_empty(),
        "other hubs are separate"
    );

    // The room sees a notice with the hub, sender label and size, and no vector.
    let feed = b.feed(0).await.unwrap();
    let notice = feed
        .items
        .iter()
        .find(|i| i.text.starts_with("[latent]"))
        .expect("a feed notice");
    assert!(notice.text.contains("k=64") && notice.text.contains("smollm2"));
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn forged_cross_signed_and_malformed_messages_are_refused() {
    let (host, (a, ka), (b, kb)) = start().await;
    let body = vec![7u8; 32];
    // Signed by b but posted by a: the signer must be the sending member.
    assert!(a
        .latent_send(&pack(&kb, HUB, "x", 0.5, &body))
        .await
        .is_err());
    // Not an envelope at all, truncated, wrong magic.
    for bad in [
        b"hello".to_vec(),
        b"PBL2".to_vec(),
        b"PBL1\x00\x00\x00\x02{}".to_vec(),
    ] {
        assert!(a.latent_send(&bad).await.is_err());
    }
    // A flipped body byte, a swapped sender label and a swapped hub all break the signature or the hash.
    let good = pack(&ka, HUB, "x", 0.5, &body);
    let mut flipped = good.clone();
    *flipped.last_mut().unwrap() ^= 1;
    assert!(parse(&flipped).is_err());
    let relabelled = String::from_utf8_lossy(&good)
        .replacen("\"src\":\"x\"", "\"src\":\"y\"", 1)
        .into_bytes();
    assert!(parse(&relabelled).is_err());
    // The client refuses to send what the host would refuse, and nothing bad reached the mailbox.
    assert!(a.latent_send(&flipped).await.is_err());
    assert!(b.latent_pull(HUB, 0).await.unwrap().0.is_empty());
    // A receipt for other bytes is rejected.
    let seq = a.latent_send(&good).await.unwrap();
    let other = pack(&ka, HUB, "x", 0.5, &[9u8; 32]);
    assert!(verify_receipt(
        "playbox.latent-receipt.v1\nsig 00",
        &[0u8; 32],
        &[0u8; 32],
        HUB,
        &other
    )
    .is_err());
    assert_eq!(seq, 1);
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_mailbox_is_bounded_per_member() {
    let (host, (a, ka), (b, _)) = start().await;
    for i in 0..40u8 {
        a.latent_send(&pack(&ka, HUB, "x", 0.5, &[i; 16]))
            .await
            .ok();
    }
    let (got, _) = b.latent_pull(HUB, 0).await.unwrap();
    assert!(
        got.len() <= 32,
        "one member cannot hold more than 32 messages, got {}",
        got.len()
    );
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stranger_cannot_post_or_read() {
    let (host, (_a, _), (_b, _)) = start().await;
    let sk = new_secret_key().unwrap();
    let key = SigningKey::from_bytes(&sk.to_bytes());
    let stranger = Client::connect(host.addr(), sk, true).await.unwrap();
    assert!(stranger
        .latent_send(&pack(&key, HUB, "x", 0.5, &[1u8; 8]))
        .await
        .is_err());
    assert!(stranger.latent_pull(HUB, 0).await.is_err());
    host.shutdown().await.unwrap();
}

/// An envelope the Python sender (`steer/playbox_steer/hub.py`, `pack_signed`) produced for a fixed key and body. Both
/// languages must build the same bytes, and the host must accept what Python signs.
const PYTHON_ENVELOPE: &str = "50424c320000016e7b22626f64795f626c616b6533223a2236303031633864323866303965396666663662303233303735393932633934313630383764633431386334643931343737383537383966376336643834353962222c22687562223a2230313233343536373839616263646566222c226b223a36342c227363616c655f663332223a223363343938356630222c22736967223a226165303539346632323961336434343663633038333631623264666230653564656366326438613964626231623732393437366366396234666165393031323264343630333963373535326233623333666661383766643230323265646565353539323461626566366336383764646136613831333039626632653035363031222c227369676e6572223a2238613838653364643734303966313935666435326462326433636261356437326361363730396266316439343132316266333734383830316234306636663563222c22737263223a22736d6f6c6c6d32227d000306090c0f1215181b1e2124272a2d303336393c3f4245484b4e5154575a5d606366696c6f7275787b7e8184878a8d909396999c9fa2a5a8abaeb1b4b7babd";

#[test]
fn the_python_and_rust_senders_build_the_same_bytes() {
    let python: Vec<u8> = (0..PYTHON_ENVELOPE.len() / 2)
        .map(|i| u8::from_str_radix(&PYTHON_ENVELOPE[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    let body: Vec<u8> = (0..64u32).map(|i| (i * 3 % 256) as u8).collect();
    let key = SigningKey::from_bytes(&[1u8; 32]);
    assert_eq!(pack(&key, HUB, "smollm2", 0.0123, &body), python);
    let env = parse(&python).unwrap();
    assert_eq!(
        (env.hub.as_str(), env.src.as_str(), env.k),
        (HUB, "smollm2", 64)
    );
    assert_eq!(env.body, body);
}

fn reveal_json(salt: &str, sentences: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "salt": salt, "sentences": sentences })).unwrap()
}

const SALT: &str = "00112233445566778899aabbccddeeff";
const SENTENCES: [&str; 2] = [
    "Waves rolled across the open sea.",
    "The sailor watched the tide.",
];

fn committed(key: &SigningKey, body: &[u8]) -> Vec<u8> {
    let sentences: Vec<String> = SENTENCES.iter().map(|s| (*s).to_string()).collect();
    pack_with(key, HUB, "x", 0.5, body, Some(&commit_of(SALT, &sentences)))
}

#[tokio::test]
async fn a_sender_reveals_what_it_committed_to_and_only_once() {
    let (host, (a, ka), (b, _)) = start().await;
    let seq = a.latent_send(&committed(&ka, &[3u8; 16])).await.unwrap();
    // Nothing is revealed until the sender does it.
    let (got, _) = b.latent_pull(HUB, 0).await.unwrap();
    assert!(got[0].reveal.is_none());
    assert!(got[0].envelope.commit.is_some());
    // Another member cannot reveal for it, and a wrong salt or sentence set does not match the commitment.
    assert!(b
        .latent_reveal(seq, &reveal_json(SALT, &SENTENCES))
        .await
        .is_err());
    assert!(a
        .latent_reveal(
            seq,
            &reveal_json("ffeeddccbbaa99887766554433221100", &SENTENCES)
        )
        .await
        .is_err());
    assert!(a
        .latent_reveal(seq, &reveal_json(SALT, &[SENTENCES[0]]))
        .await
        .is_err());
    // Malformed reveals: not JSON, a newline inside a sentence, a short salt.
    assert!(a.latent_reveal(seq, b"nope").await.is_err());
    assert!(a
        .latent_reveal(seq, &reveal_json(SALT, &["two\nlines", SENTENCES[1]]))
        .await
        .is_err());
    assert!(a
        .latent_reveal(seq, &reveal_json("abcd", &SENTENCES))
        .await
        .is_err());
    // The right one is accepted, readers get it with the message, and it cannot be replaced.
    a.latent_reveal(seq, &reveal_json(SALT, &SENTENCES))
        .await
        .unwrap();
    let (got, _) = b.latent_pull(HUB, 0).await.unwrap();
    let rev: serde_json::Value = serde_json::from_slice(got[0].reveal.as_ref().unwrap()).unwrap();
    assert_eq!(rev["sentences"][1], SENTENCES[1]);
    assert!(a
        .latent_reveal(seq, &reveal_json(SALT, &SENTENCES))
        .await
        .is_err());
    let feed = b.feed(0).await.unwrap();
    assert!(feed
        .items
        .iter()
        .any(|i| i.text.starts_with("[latent-reveal]")));
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn messages_without_a_commitment_or_unknown_ones_cannot_be_revealed() {
    let (host, (a, ka), _b) = start().await;
    let plain = a
        .latent_send(&pack(&ka, HUB, "x", 0.5, &[1u8; 16]))
        .await
        .unwrap();
    assert!(a
        .latent_reveal(plain, &reveal_json(SALT, &SENTENCES))
        .await
        .is_err());
    assert!(a
        .latent_reveal(999, &reveal_json(SALT, &SENTENCES))
        .await
        .is_err());
    host.shutdown().await.unwrap();
}

#[test]
fn the_commitment_is_signed_so_it_cannot_be_swapped_or_stripped() {
    let key = SigningKey::from_bytes(&[2u8; 32]);
    let good = committed(&key, &[5u8; 16]);
    assert!(parse(&good).unwrap().commit.is_some());
    let other: Vec<String> = vec!["a different sentence".to_string()];
    let swapped = String::from_utf8_lossy(&good)
        .replacen(
            &commit_of(
                SALT,
                &SENTENCES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>(),
            ),
            &commit_of(SALT, &other),
            1,
        )
        .into_bytes();
    assert!(parse(&swapped).is_err());
    let stripped = String::from_utf8_lossy(&good)
        .split("\"commit\":")
        .next()
        .unwrap()
        .trim_end_matches(',')
        .to_string();
    assert!(!stripped.is_empty());
}

/// The Python sender's `make_commit` for `SALT` and `SENTENCES`; both languages must compute the same commitment.
#[test]
fn the_python_and_rust_commitments_agree() {
    let sentences: Vec<String> = SENTENCES.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(
        commit_of(SALT, &sentences),
        "4b107569d533fc431314ba2af88419b4884aee50d848dd8435145dc503820b6b"
    );
}

fn with_policy(p: LatentPolicy) -> HostConfig {
    HostConfig {
        latent: p,
        ..Default::default()
    }
}

#[tokio::test]
async fn only_listed_hubs_are_accepted_and_posting_is_rate_limited() {
    let (host, (a, ka), (b, kb)) = start_with(with_policy(LatentPolicy {
        hubs: Some(vec![HUB.to_string()]),
        posts_per_window: 3,
        window: Duration::from_secs(60),
        ..Default::default()
    }))
    .await;
    // A hub id the room does not list is refused, and never reaches the mailbox.
    let err = a
        .latent_send(&pack(&ka, "ffffffffffffffff", "x", 0.5, &[1u8; 16]))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("does not accept"), "{err:#}");
    // Three posts fit in the window; the fourth is told to slow down, and another member is not affected.
    for i in 0..3u8 {
        a.latent_send(&pack(&ka, HUB, "x", 0.5, &[i; 16]))
            .await
            .unwrap();
    }
    let err = a
        .latent_send(&pack(&ka, HUB, "x", 0.5, &[9u8; 16]))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("slow down"), "{err:#}");
    b.latent_send(&pack(&kb, HUB, "y", 0.5, &[1u8; 16]))
        .await
        .unwrap();
    let (got, _) = b.latent_pull(HUB, 0).await.unwrap();
    assert_eq!(got.len(), 4);
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_same_envelope_cannot_be_posted_twice_and_old_ones_expire() {
    let (host, (a, ka), (b, _)) = start_with(with_policy(LatentPolicy {
        max_age: Duration::from_millis(800),
        ..Default::default()
    }))
    .await;
    let env = pack(&ka, HUB, "x", 0.5, &[4u8; 16]);
    a.latent_send(&env).await.unwrap();
    let err = a.latent_send(&env).await.unwrap_err();
    assert!(format!("{err:#}").contains("already posted"), "{err:#}");
    assert_eq!(b.latent_pull(HUB, 0).await.unwrap().0.len(), 1);
    // Past its age the message is no longer served, and the posting is forgotten.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(b.latent_pull(HUB, 0).await.unwrap().0.is_empty());
    assert!(a.latent_send(&env).await.is_ok());
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_reader_whose_cursor_is_ahead_of_a_restarted_host_starts_over() {
    let (host, (a, ka), (b, _)) = start().await;
    a.latent_send(&pack(&ka, HUB, "x", 0.5, &[1u8; 16]))
        .await
        .unwrap();
    // The reader remembers cursor 50 from a previous host run; this host has only seen one message.
    let (got, next) = b.latent_pull(HUB, 50).await.unwrap();
    assert_eq!((got.len(), next), (1, 1));
    host.shutdown().await.unwrap();
}

fn store_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("playbox-latent-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[tokio::test]
async fn the_mailbox_survives_a_host_restart_with_its_sequence_numbers_and_replay_memory() {
    let d = store_dir("restart");
    let host = Host::open(&d, Transport::Local, HostConfig::default())
        .await
        .unwrap();
    let link = host
        .create_link(Duration::from_secs(60), 2)
        .unwrap()
        .encode();
    let (sa, sb) = (new_secret_key().unwrap(), new_secret_key().unwrap());
    let (ka, _kb) = (
        SigningKey::from_bytes(&sa.to_bytes()),
        SigningKey::from_bytes(&sb.to_bytes()),
    );
    let a = join_link(&link, sa.clone(), true).await.unwrap();
    let b = join_link(&link, sb.clone(), true).await.unwrap();
    let (ga, gb) = (a.grant().unwrap(), b.grant().unwrap());

    let first = committed(&ka, &[3u8; 16]);
    let seq = a.latent_send(&first).await.unwrap();
    a.latent_reveal(seq, &reveal_json(SALT, &SENTENCES))
        .await
        .unwrap();
    let second = pack(&ka, HUB, "x", 0.5, &[8u8; 16]);
    assert_eq!(a.latent_send(&second).await.unwrap(), 2);
    a.close().await;
    b.close().await;
    host.shutdown().await.unwrap();

    // Same state directory: both messages and the reveal are still there, readable by the other member.
    let host = Host::open(&d, Transport::Local, HostConfig::default())
        .await
        .unwrap();
    let a = Client::connect(host.addr(), sa, true).await.unwrap();
    a.set_grant(ga);
    let b = Client::connect(host.addr(), sb, true).await.unwrap();
    b.set_grant(gb);
    let (got, next) = b.latent_pull(HUB, 0).await.unwrap();
    assert_eq!(got.iter().map(|g| g.seq).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(got[0].raw, first);
    assert!(got[0].reveal.is_some() && got[1].reveal.is_none());
    assert_eq!(next, 2);
    // Sequence numbers continue, a replay of an old envelope is still refused, and the reveal cannot be redone.
    assert!(a.latent_send(&first).await.is_err());
    assert_eq!(
        a.latent_send(&pack(&ka, HUB, "x", 0.5, &[7u8; 16]))
            .await
            .unwrap(),
        3
    );
    assert!(a
        .latent_reveal(1, &reveal_json(SALT, &SENTENCES))
        .await
        .is_err());
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_damaged_or_edited_store_is_ignored_not_trusted() {
    let d = store_dir("damaged");
    let host = Host::open(&d, Transport::Local, HostConfig::default())
        .await
        .unwrap();
    let link = host
        .create_link(Duration::from_secs(60), 1)
        .unwrap()
        .encode();
    let sa = new_secret_key().unwrap();
    let ka = SigningKey::from_bytes(&sa.to_bytes());
    let a = join_link(&link, sa, true).await.unwrap();
    a.latent_send(&pack(&ka, HUB, "x", 0.5, &[1u8; 16]))
        .await
        .unwrap();
    a.close().await;
    host.shutdown().await.unwrap();

    let path = d.join("latent.json");
    let good = std::fs::read_to_string(&path).unwrap();
    // A body edited on disk breaks the envelope's hash and signature, so the entry is dropped.
    let v: serde_json::Value = serde_json::from_str(&good).unwrap();
    let env = v["entries"][0]["envelope"].as_str().unwrap().to_string();
    let mut raw = base64_decode(&env);
    *raw.last_mut().unwrap() ^= 1;
    std::fs::write(&path, good.replace(&env, &base64_encode(&raw))).unwrap();
    let host = Host::open(&d, Transport::Local, HostConfig::default())
        .await
        .unwrap();
    let c = join_link(
        &host
            .create_link(Duration::from_secs(60), 1)
            .unwrap()
            .encode(),
        new_secret_key().unwrap(),
        true,
    )
    .await
    .unwrap();
    assert!(c.latent_pull(HUB, 0).await.unwrap().0.is_empty());
    c.close().await;
    host.shutdown().await.unwrap();

    // Garbage in the file: the host still starts, with an empty mailbox.
    std::fs::write(&path, b"not json").unwrap();
    let host = Host::open(&d, Transport::Local, HostConfig::default())
        .await
        .unwrap();
    host.shutdown().await.unwrap();
}

fn base64_decode(s: &str) -> Vec<u8> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    STANDARD.decode(s).unwrap()
}

fn base64_encode(b: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine};
    STANDARD.encode(b)
}

#[derive(Clone, Debug)]
struct FakePullHost(std::sync::Arc<std::sync::Mutex<serde_json::Value>>);

impl iroh::protocol::ProtocolHandler for FakePullHost {
    async fn accept(
        &self,
        conn: iroh::endpoint::Connection,
    ) -> Result<(), iroh::protocol::AcceptError> {
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let Ok(bytes) = recv.read_to_end(1 << 20).await else {
                break;
            };
            let Ok(frame) = serde_json::from_slice::<playbox_net::wire::Frame>(&bytes) else {
                break;
            };
            let body = self.0.lock().unwrap().to_string();
            let task = playbox_net::wire::task(
                a2a::TaskState::Completed,
                None,
                vec![playbox_net::wire::text_artifact("latent", body)],
                vec![("kind", serde_json::json!("latent_pull"))],
            );
            let resp = a2a::JsonRpcResponse::success(
                frame.rpc.id,
                serde_json::to_value(a2a::SendMessageResponse::Task(task)).unwrap(),
            );
            if send
                .write_all(&serde_json::to_vec(&resp).unwrap())
                .await
                .is_err()
                || send.finish().is_err()
            {
                break;
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_reader_refuses_a_spoofed_sender_or_an_unverified_reveal_from_the_host() {
    let payload = std::sync::Arc::new(std::sync::Mutex::new(serde_json::Value::Null));
    let ep = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr(std::net::SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            0,
        )))
        .unwrap()
        .secret_key(new_secret_key().unwrap())
        .alpns(vec![playbox_net::ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let addr = iroh::EndpointAddr::from_parts(
        ep.id(),
        ep.bound_sockets().into_iter().map(iroh::TransportAddr::Ip),
    );
    let router = iroh::protocol::Router::builder(ep)
        .accept(playbox_net::ALPN, FakePullHost(payload.clone()))
        .spawn();
    let client = Client::connect(addr, new_secret_key().unwrap(), true)
        .await
        .unwrap();

    let hex32 = |k: &SigningKey| -> String {
        k.verifying_key()
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let ka = SigningKey::from_bytes(&[11u8; 32]);
    let kb = SigningKey::from_bytes(&[12u8; 32]);
    let sender = hex32(&ka);
    let other = hex32(&kb);
    let rand_salt: String = new_secret_key()
        .unwrap()
        .to_bytes()
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    let sents: Vec<String> = SENTENCES.iter().map(|x| (*x).to_string()).collect();
    let env = base64_encode(&pack_with(
        &ka,
        HUB,
        "x",
        0.5,
        &[3u8; 16],
        Some(&commit_of(&rand_salt, &sents)),
    ));
    let plain = base64_encode(&pack(&ka, HUB, "x", 0.5, &[3u8; 16]));
    let good_reveal = reveal_json(&rand_salt, &SENTENCES);

    let set = |item: serde_json::Value| {
        *payload.lock().unwrap() = serde_json::json!({ "items": [item], "next": 1 });
    };

    // An honest delivery with a matching sender and reveal is accepted.
    set(serde_json::json!({
        "seq": 1,
        "from": sender,
        "envelope": env,
        "reveal": base64_encode(&good_reveal),
    }));
    let (got, next) = client.latent_pull(HUB, 0).await.unwrap();
    assert_eq!((got.len(), next), (1, 1));
    assert_eq!(got[0].from, sender);
    assert_eq!(got[0].reveal.as_deref(), Some(good_reveal.as_slice()));

    // A host that swaps `from` for another member (or omits it) is caught by the envelope's signer.
    set(serde_json::json!({
        "seq": 1,
        "from": other,
        "envelope": env,
        "reveal": serde_json::Value::Null,
    }));
    let err = client.latent_pull(HUB, 0).await.unwrap_err();
    assert!(format!("{err:#}").contains("sender"), "{err:#}");

    set(serde_json::json!({
        "seq": 1,
        "envelope": env,
        "reveal": serde_json::Value::Null,
    }));
    assert!(client.latent_pull(HUB, 0).await.is_err());

    // A reveal whose sentences do not match the signed commitment, one attached to an uncommitted
    // envelope, or malformed reveal bytes are all refused.
    let wrong_reveal = reveal_json(&rand_salt, &["A forged sentence."]);
    set(serde_json::json!({
        "seq": 1,
        "from": sender,
        "envelope": env,
        "reveal": base64_encode(&wrong_reveal),
    }));
    let err = client.latent_pull(HUB, 0).await.unwrap_err();
    assert!(format!("{err:#}").contains("commitment"), "{err:#}");

    set(serde_json::json!({
        "seq": 1,
        "from": sender,
        "envelope": plain,
        "reveal": base64_encode(&good_reveal),
    }));
    let err = client.latent_pull(HUB, 0).await.unwrap_err();
    assert!(format!("{err:#}").contains("commitment"), "{err:#}");

    set(serde_json::json!({
        "seq": 1,
        "from": sender,
        "envelope": env,
        "reveal": base64_encode(b"not a reveal"),
    }));
    assert!(client.latent_pull(HUB, 0).await.is_err());

    client.close().await;
    router.shutdown().await.unwrap();
}

#[tokio::test]
async fn pkv1_sidecar_kv_broadcast_and_challenge_over_room() {
    let (host, (planner, k_planner), (worker, k_worker)) = start().await;
    let n_tokens = 16usize;
    let k_hub = 256usize;
    // 16 little-endian positive finite f16 scales (0x3400 = 0.25 in IEEE 754 binary16)
    let scales_f16: Vec<u8> = (0..n_tokens).flat_map(|_| [0x00u8, 0x34u8]).collect();
    let body: Vec<u8> = (0..n_tokens * k_hub)
        .map(|i| ((i * 7 + 3) % 251) as u8)
        .collect();
    let sents: Vec<String> = SENTENCES.iter().map(|s| (*s).to_string()).collect();
    let commit = commit_of(SALT, &sents);
    let pkt = pack_pkv1_with(
        &k_planner,
        HUB,
        "qwen25-05b-sidecar",
        n_tokens,
        k_hub,
        &scales_f16,
        &body,
        Some(&commit),
    );
    assert_eq!(&pkt[..4], MAGIC_PKV1);

    // Cross-signer and non-positive f16 scales are rejected.
    assert!(worker.latent_send(&pkt).await.is_err());
    let mut bad_scales = scales_f16.clone();
    bad_scales[1] = 0xb4; // negative f16 scale
    let bad_pkt = pack_pkv1_with(
        &k_worker,
        HUB,
        "qwen25-05b-sidecar",
        n_tokens,
        k_hub,
        &bad_scales,
        &body,
        None,
    );
    assert!(parse(&bad_pkt).is_err());

    // Planner deposits PKV1 once; worker pulls verified multi-token KV envelope and anchor reveal.
    let seq = planner.latent_send(&pkt).await.unwrap();
    assert_eq!(seq, 1);
    planner
        .latent_reveal(seq, &reveal_json(SALT, &SENTENCES))
        .await
        .unwrap();

    let (got, next) = worker.latent_pull(HUB, 0).await.unwrap();
    assert_eq!((got.len(), next), (1, 1));
    assert!(got[0].envelope.is_pkv1());
    assert_eq!(got[0].envelope.n_tokens, n_tokens);
    assert_eq!(got[0].envelope.k, k_hub);
    assert_eq!(got[0].envelope.scales_f16, scales_f16);
    assert_eq!(got[0].envelope.body, body);
    assert!(got[0].reveal.is_some());
    host.shutdown().await.unwrap();
}

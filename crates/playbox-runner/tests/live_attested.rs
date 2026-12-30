//! Sends one real request to NEAR AI through the attested proxy. Ignored by default because it needs the internet. How to run it: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md#testing-against-the-real-service

use playbox_attest::http::{NetHttp, SystemClock};
use playbox_runner::egress::{EgressConfig, Proxy};
use playbox_runner::secrets::SecretStore;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

// REQ: BOX-10 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
#[ignore = "uses the internet"]
async fn the_live_service_attests_and_signs() {
    let model = std::env::var("PLAYBOX_LIVE_MODEL").unwrap_or("moonshotai/kimi-k3.1-pro".into());
    let dir = std::env::temp_dir().join(format!("pb-live-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let keys = std::env::var("PLAYBOX_LIVE_SECRETS").map(PathBuf::from);
    let real_key = keys.is_ok();
    let keys = keys.unwrap_or_else(|_| {
        let mut f = std::fs::OpenOptions::new();
        let mut f = f
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("near_key"))
            .unwrap();
        std::io::Write::write_all(&mut f, b"not-a-real-key").unwrap();
        dir.clone()
    });
    let mut cfg = EgressConfig::from_json_bytes(
        serde_json::json!({"log_file": dir.join("log/egress.jsonl"), "upstreams": [{
            "name": "near", "base": "https://cloud-api.near.ai", "auth_header": "authorization",
            "auth_prefix": "Bearer ", "secret": "near_key", "allow_paths": ["/v1/chat/completions"],
            "attest": {"provider": "nearai", "models": [model]},
        }]})
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let up = &cfg.upstreams[0];
    let s = up.attest.as_ref().unwrap().settings(up, None).unwrap();
    let rt = tokio::runtime::Handle::current();
    let (seen, _) = tokio::task::spawn_blocking(move || {
        let http = NetHttp::new(rt).unwrap();
        playbox_attest::attest(&http, &SystemClock, &s.base_url, &s.models, &s.policy).unwrap()
    })
    .await
    .unwrap();
    cfg.upstreams[0].attest.as_mut().unwrap().trust = seen.untrusted();

    let proxy = Proxy::start(&cfg, &SecretStore::new(keys), &["near".into()])
        .await
        .unwrap();
    let resp = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{}/v1/chat/completions", proxy.base_url("near")))
        .header("content-type", "application/json")
        .body(
            serde_json::json!({"model": model, "max_tokens": 8,
                "messages": [{"role": "user", "content": "Say hi."}]})
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    if real_key {
        assert_eq!(status, 200, "{body}");
        let log = proxy.entries();
        assert!(log[0].attested.as_ref().unwrap().verified);
    } else {
        assert_eq!(status, 401, "{body}");
    }
}

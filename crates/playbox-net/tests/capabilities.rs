//! Capabilities end to end: a member calls what the owner offers, once, within bounds, with the owner's approval where required,
//! and the result is in the audit log. Uses `ProcessRunner` (no isolation) so the tests need no Docker; the commands are harmless.

use playbox_net::capabilities::{Capability, Effect, EffectPolicy, ParamRule, State};
use playbox_net::{join_link, new_secret_key, Client, Host, HostConfig};
use playbox_runner::{Isolation, Limits, ProcessRunner};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("playbox-caps-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

async fn room(name: &str, caps: Vec<Capability>) -> (Host, Client, std::path::PathBuf) {
    let policy = EffectPolicy {
        unattended: caps.iter().map(|c| c.name.clone()).collect(),
        ..Default::default()
    };
    room_with(name, caps, policy).await
}

fn approval_id(h: &Host, call: &str) -> String {
    let c = h.pending_calls().into_iter().find(|c| c.id == call);
    c.unwrap().approval.unwrap().id
}

async fn room_with(
    name: &str,
    caps: Vec<Capability>,
    policy: EffectPolicy,
) -> (Host, Client, std::path::PathBuf) {
    let dir = tmp(name);
    let log = dir.join("audit.log");
    let cfg = HostConfig {
        min_isolation: Isolation::None,
        runner: Some(Arc::new(ProcessRunner)),
        limits: Limits {
            allowed_secrets: vec![],
            ..Default::default()
        },
        audit_log: Some(log.clone()),
        capabilities: caps,
        capability_effects: policy,
        ..Default::default()
    };
    let host = Host::start_with(new_secret_key().unwrap(), true, cfg)
        .await
        .unwrap();
    let link = host
        .create_link(Duration::from_secs(60), 5)
        .unwrap()
        .encode();
    let c = join_link(&link, new_secret_key().unwrap(), true)
        .await
        .unwrap();
    (host, c, log)
}

fn greet(approval: bool) -> Capability {
    Capability {
        name: "greet".into(),
        argv: vec!["echo".into(), "hello".into(), "{who}".into()],
        params: BTreeMap::from([(
            "who".into(),
            ParamRule {
                allowed: Some(vec!["world".into(), "room".into()]),
                max_len: None,
            },
        )]),
        approval,
        image: None,
        timeout_secs: Some(10),
        mem_mib: None,
        mount_repo: false,
        effect: None,
    }
}

// REQ: CAP-6
#[tokio::test]
async fn a_call_runs_in_the_sandbox_and_its_result_hash_is_in_the_audit_log() {
    let (_h, c, log) = room("basic", vec![greet(false)]).await;
    let offer = c.capabilities().await.unwrap();
    assert_eq!(offer[0]["name"], "greet");
    assert!(
        !offer.to_string().contains("echo"),
        "the command is the owner's, not shown to members"
    );

    let call = c
        .call_capability_wait(
            "greet",
            args(&[("who", "world")]),
            "c1",
            Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert_eq!(call.state, State::Done);
    let o = call.outcome.unwrap();
    assert_eq!((o.exit_code, o.stdout.trim()), (Some(0), "hello world"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains(&o.result_hash),
        "the audit log must hold the result hash"
    );
    assert!(text.contains("capability_call") && text.contains("capability_result"));
}

// REQ: CAP-3
#[tokio::test]
async fn a_repeated_call_id_runs_once() {
    let marker = tmp("once").join("count");
    let cap = Capability {
        name: "count".into(),
        argv: vec![
            "sh".into(),
            "-c".into(),
            format!("echo x >> {}; echo ok", marker.display()),
        ],
        params: BTreeMap::new(),
        approval: false,
        image: None,
        timeout_secs: Some(10),
        mem_mib: None,
        mount_repo: false,
        effect: None,
    };
    let (_h, c, _) = room("once", vec![cap]).await;
    for _ in 0..4 {
        c.call_capability("count", BTreeMap::new(), "same")
            .await
            .unwrap();
    }
    let done = c
        .call_capability_wait("count", BTreeMap::new(), "same", Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(done.state, State::Done);
    // A late retry of a finished call returns it and runs nothing.
    c.call_capability("count", BTreeMap::new(), "same")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap().lines().count(),
        1,
        "the command must have run exactly once"
    );
}

// REQ: CAP-1, CAP-2
#[tokio::test]
async fn bounds_grants_and_id_reuse_are_enforced() {
    let (_h, c, _) = room("bounds", vec![greet(false)]).await;
    let refused = |e: anyhow::Error| format!("{e:#}");
    assert!(refused(
        c.call_capability("greet", args(&[("who", "mallory")]), "b1")
            .await
            .unwrap_err()
    )
    .contains("allows"));
    assert!(refused(
        c.call_capability("greet", args(&[]), "b2")
            .await
            .unwrap_err()
    )
    .contains("missing"));
    assert!(refused(
        c.call_capability("greet", args(&[("who", "world"), ("x", "y")]), "b3")
            .await
            .unwrap_err()
    )
    .contains("takes no argument"));
    assert!(refused(
        c.call_capability("nope", args(&[]), "b4")
            .await
            .unwrap_err()
    )
    .contains("not authorized"));
    assert!(refused(
        c.call_capability("greet", args(&[("who", "world")]), "bad id!")
            .await
            .unwrap_err()
    )
    .contains("call_id"));
    c.call_capability("greet", args(&[("who", "world")]), "b5")
        .await
        .unwrap();
    assert!(refused(
        c.call_capability("greet", args(&[("who", "room")]), "b5")
            .await
            .unwrap_err()
    )
    .contains("different request"));
    assert!(
        refused(c.poll_capability("nobody-has-this").await.unwrap_err()).contains("no such call")
    );
}

// REQ: CAP-1, GRANT-2
#[tokio::test]
async fn a_member_can_narrow_their_grant_so_a_capability_is_no_longer_allowed() {
    let (_h, c, _) = room("narrow", vec![greet(false)]).await;
    c.attenuate(r#"check all req_host($h), [""].contains($h);"#)
        .unwrap();
    let e = format!(
        "{:#}",
        c.call_capability("greet", args(&[("who", "world")]), "n1")
            .await
            .unwrap_err()
    );
    assert!(e.contains("not authorized"), "{e}");
}

// REQ: CAP-4
#[tokio::test]
async fn a_call_that_needs_approval_waits_for_the_owner() {
    let (h, c, log) = room("approval", vec![greet(true)]).await;
    let call = c
        .call_capability("greet", args(&[("who", "world")]), "a1")
        .await
        .unwrap();
    assert_eq!(call.state, State::AwaitingApproval);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        c.poll_capability("a1").await.unwrap().state,
        State::AwaitingApproval,
        "nothing runs before approval"
    );
    assert_eq!(h.pending_calls().len(), 1);

    h.decide_call(&approval_id(&h, "a1"), true).unwrap();
    let done = c
        .call_capability_wait(
            "greet",
            args(&[("who", "world")]),
            "a1",
            Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert_eq!(done.outcome.unwrap().stdout.trim(), "hello world");

    c.call_capability("greet", args(&[("who", "room")]), "a2")
        .await
        .unwrap();
    h.decide_call("a2", false).unwrap();
    assert_eq!(c.poll_capability("a2").await.unwrap().state, State::Denied);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.matches("capability_decision").count() == 2);
    assert!(
        h.decide_call("a2", true).is_err(),
        "a decided call cannot be decided again"
    );
}

// REQ: CAP-5
#[tokio::test]
async fn a_member_revoked_while_waiting_for_approval_gets_no_last_run() {
    let dir = tmp("revoked-waiting");
    let marker = dir.join("ran");
    let cap = Capability {
        name: "touch".into(),
        argv: vec![
            "sh".into(),
            "-c".into(),
            format!("touch {}", marker.display()),
        ],
        params: BTreeMap::new(),
        approval: true,
        image: None,
        timeout_secs: Some(10),
        mem_mib: None,
        mount_repo: false,
        effect: None,
    };
    let (h, c, log) = room("revoked-waiting", vec![cap]).await;
    c.call_capability("touch", BTreeMap::new(), "w1")
        .await
        .unwrap();
    assert_eq!(h.pending_calls().len(), 1);

    let code = approval_id(&h, "w1");
    assert!(h.revoke_member(&c.id()));
    let err = h.decide_call(&code, true).unwrap_err();
    assert!(format!("{err:#}").contains("not run"), "{err:#}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !marker.exists(),
        "the owner's yes does not run a revoked member's call"
    );
    assert!(h.pending_calls().is_empty());
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains("capability_refused"),
        "the refusal is in the audit log"
    );
}

// REQ: CAP-5
#[tokio::test]
async fn a_member_revoked_while_a_call_runs_stops_it() {
    let dir = tmp("revoked-running");
    let marker = dir.join("finished");
    let cap = Capability {
        name: "slow".into(),
        argv: vec![
            "sh".into(),
            "-c".into(),
            format!("sleep 6; touch {}", marker.display()),
        ],
        params: BTreeMap::new(),
        approval: false,
        image: None,
        timeout_secs: Some(20),
        mem_mib: None,
        mount_repo: false,
        effect: None,
    };
    let (h, c, log) = room("revoked-running", vec![cap]).await;
    c.call_capability("slow", BTreeMap::new(), "r1")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(h.revoke_member(&c.id()));
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(
        !marker.exists(),
        "a revoked member's running call is stopped, not left to finish"
    );
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("capability_cancelled"), "{text}");
}

fn append(marker: &std::path::Path) -> Capability {
    let mut c = greet(false);
    c.name = "append".into();
    c.argv = vec![
        "sh".into(),
        "-c".into(),
        format!("echo $0 >> {}", marker.display()),
        "{who}".into(),
    ];
    c
}

fn runs(marker: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(marker)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

// REQ: CAP-10 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn untagged_and_self_declared_read_only_capabilities_wait_for_the_owner() {
    let marker = tmp("untagged").join("ran");
    let untagged = append(&marker);
    let mut claims = append(&marker);
    claims.name = "claims".into();
    claims.effect = Some(Effect::ReadOnly);
    let (h, c, _) = room_with(
        "untagged",
        vec![untagged, claims, greet(false)],
        EffectPolicy {
            read_only: ["greet".to_string()].into(),
            ..Default::default()
        },
    )
    .await;
    let offer = c.capabilities().await.unwrap();
    for (i, name, effect) in [
        (0, "append", "mutating"),
        (1, "claims", "mutating"),
        (2, "greet", "read_only"),
    ] {
        assert_eq!(offer[i]["name"], name);
        assert_eq!(offer[i]["effect"], effect);
        assert_eq!(offer[i]["approval"], effect == "mutating");
    }
    for name in ["append", "claims"] {
        let call = c
            .call_capability(name, args(&[("who", "world")]), name)
            .await
            .unwrap();
        assert_eq!(call.state, State::AwaitingApproval, "{name}");
        assert!(call.approval.is_none(), "the approval id is the owner's");
    }
    let done = c
        .call_capability_wait(
            "greet",
            args(&[("who", "world")]),
            "r1",
            Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert_eq!(done.state, State::Done);
    assert_eq!(h.pending_calls().len(), 2);
    assert!(runs(&marker).is_empty());
}

// REQ: CAP-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn an_approval_runs_one_exact_call_once() {
    let marker = tmp("exact").join("ran");
    let (h, c, log) = room_with("exact", vec![append(&marker)], EffectPolicy::default()).await;
    let ask = |id: &'static str, who: &'static str| {
        c.call_capability("append", args(&[("who", who)]), id)
    };
    ask("x1", "world").await.unwrap();
    ask("x2", "room").await.unwrap();
    let (first, second) = (approval_id(&h, "x1"), approval_id(&h, "x2"));
    assert_ne!(first, second);

    h.decide_call(&first, true).unwrap();
    let changed = ask("x1", "room").await.unwrap_err();
    assert!(format!("{changed:#}").contains("different request"));
    c.call_capability_wait(
        "append",
        args(&[("who", "world")]),
        "x1",
        Duration::from_secs(20),
    )
    .await
    .unwrap();
    assert!(h.decide_call(&first, true).is_err(), "replayed");
    ask("x3", "world").await.unwrap();
    assert!(
        h.decide_call(&first, true).is_err(),
        "the same arguments under a new call id need a new approval"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(runs(&marker), ["world"]);
    assert_eq!(h.pending_calls().len(), 2);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains(&first) && text.contains("capability_decision"));
}

// REQ: CAP-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_member_cannot_approve_and_a_call_id_is_not_an_approval() {
    let marker = tmp("approver").join("ran");
    let (h, c, _) = room_with("approver", vec![append(&marker)], EffectPolicy::default()).await;
    let link = h.create_link(Duration::from_secs(60), 1).unwrap().encode();
    let other = join_link(&link, new_secret_key().unwrap(), true)
        .await
        .unwrap();
    c.call_capability("append", args(&[("who", "world")]), "same")
        .await
        .unwrap();
    let code = approval_id(&h, "same");
    for member in [&c, &other] {
        let _ = member.say(&format!("approve {code}"), None).await;
        let _ = member.say(&format!("/approve {code}"), None).await;
        for op in ["cap_approve", "cap_decide", "approve"] {
            let echo = playbox_net::wire::Op::Echo { text: "hi".into() };
            let mut sent = json!({"message": echo.message(vec![])});
            assert!(member
                .call_raw("SendMessage", sent.clone())
                .await
                .unwrap()
                .error
                .is_none());
            *sent.pointer_mut("/message/parts/0/data/playbox").unwrap() =
                json!({"op": op, "call_id": "same", "id": code, "approve": true});
            let reply = member.call_raw("SendMessage", sent).await.unwrap();
            let why = reply.error.expect("no such member operation").message;
            assert!(why.contains("bad playbox operation"), "{why}");
        }
    }
    assert_eq!(
        c.poll_capability("same").await.unwrap().state,
        State::AwaitingApproval
    );

    h.decide_call(&code, false).unwrap();
    other
        .call_capability("append", args(&[("who", "room")]), "same")
        .await
        .unwrap();
    assert!(h.decide_call(&code, true).is_err(), "another member's call");
    assert!(h.decide_call("same", true).is_err(), "a call id");
    assert!(h
        .decide_call(&format!("{}/same", other.id()), true)
        .is_err());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(runs(&marker).is_empty());
}

// REQ: CAP-10 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn the_unattended_opt_out_is_in_the_audit_log() {
    let (h, c, log) = room("optout", vec![greet(false)]).await;
    c.call_capability_wait(
        "greet",
        args(&[("who", "world")]),
        "u1",
        Duration::from_secs(20),
    )
    .await
    .unwrap();
    h.update_policy(&json!({"capability_approvals": {"greet": true}}))
        .unwrap();
    let call = c
        .call_capability("greet", args(&[("who", "world")]), "u2")
        .await
        .unwrap();
    assert_eq!(call.state, State::AwaitingApproval);
    let entries = playbox_net::audit::tail(&log, 100).unwrap();
    let of = |event: &str| -> Vec<serde_json::Value> {
        entries
            .iter()
            .filter(|e| e["event"] == event)
            .map(|e| e["f"].clone())
            .collect()
    };
    let policy = of("capability_policy");
    assert_eq!(policy[0]["capabilities"][0]["unattended"], true);
    assert_eq!(policy[1]["capabilities"][0]["unattended"], false);
    let calls = of("capability_call");
    assert_eq!(calls[0]["approval"], "unattended");
    assert_eq!(calls[0]["effect"], "mutating");
    assert_eq!(calls[1]["approval"], "owner");
}

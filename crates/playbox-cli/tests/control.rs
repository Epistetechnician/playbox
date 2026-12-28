//! A running `playbox up --state DIR` publishes itself for the hub: a record plus a private socket that mints a join link.
#![cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn ask(sock: &std::path::Path, line: &str) -> String {
    let mut s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    writeln!(s, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    out.trim().to_string()
}

#[test]
fn a_host_publishes_itself_and_mints_links_for_the_hub() {
    let d = std::env::temp_dir().join(format!("pbctl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let (state, hosting, home) = (d.join("state"), d.join("hosting"), d.join("home"));
    std::fs::create_dir_all(&state).unwrap();
    let mut host = Command::new(env!("CARGO_BIN_EXE_playbox"))
        .args(["up", "--local", "--console", "--state"])
        .arg(&state)
        .env("PLAYBOX_HOME", &home)
        .env("PLAYBOX_HOSTING_DIR", &hosting)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(30);
    let record = loop {
        let found = std::fs::read_dir(&hosting).ok().and_then(|r| {
            r.flatten()
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|x| x == "json"))
        });
        if let Some(p) = found {
            break p;
        }
        assert!(Instant::now() < end, "the host never published itself");
        std::thread::sleep(Duration::from_millis(200));
    };
    let rec: serde_json::Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    let sock = std::path::PathBuf::from(rec["sock"].as_str().unwrap());
    assert_eq!(
        rec["name"],
        d.file_name().unwrap().to_string_lossy().as_ref(),
        "a state directory called `state` names the room after its folder"
    );
    assert_eq!(rec["id"].as_str().unwrap().len(), 16);
    assert!(
        !std::fs::read_to_string(&record)
            .unwrap()
            .contains("playbox://"),
        "a record never holds a link"
    );
    assert_eq!(
        std::fs::metadata(&hosting).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(ask(&sock, "ping"), "ok");
    let (a, b) = (ask(&sock, "link"), ask(&sock, "link"));
    assert!(
        a.starts_with("playbox://") && b.starts_with("playbox://") && a != b,
        "each ask mints a fresh link"
    );
    assert!(
        ask(&sock, "link not-a-guest-id").starts_with("error:"),
        "a bad guest id is refused"
    );
    assert_eq!(ask(&sock, "calls"), "[]", "no call is waiting for approval");
    assert!(ask(&sock, "approve nope").starts_with("error:"));
    assert!(ask(&sock, "deny nope").starts_with("error:"));
    assert!(ask(&sock, "approve").starts_with("error:"));
    assert_eq!(ask(&sock, "members"), "[]", "nobody has joined");
    assert!(ask(&sock, "revoke").starts_with("error:"));
    assert!(ask(&sock, "revoke not-an-id").starts_with("error:"));
    // A well-formed key that never joined (the public key of the all-zero seed).
    assert_eq!(
        ask(
            &sock,
            "revoke 3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29"
        ),
        "error: not a current member"
    );
    assert!(ask(&sock, "rm -rf /").starts_with("error:"));
    writeln!(host.stdin.as_mut().unwrap(), "quit").unwrap();
    let _ = host.wait();
    assert!(
        !record.exists() && !sock.exists(),
        "a host that quits cleans up after itself"
    );
    let _ = std::fs::remove_dir_all(&d);
}

struct Room {
    host: std::process::Child,
    dir: std::path::PathBuf,
}

impl Drop for Room {
    fn drop(&mut self) {
        let _ = self.host.kill();
        let _ = self.host.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// REQ: CAP-10, CAP-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test(flavor = "multi_thread")]
async fn the_owner_flags_and_approval_ids_work_on_a_real_host() {
    use playbox_net::capabilities::State;
    let dir = std::env::temp_dir().join(format!("pbcap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let caps = dir.join("caps.json");
    std::fs::write(
        &caps,
        r#"[{"name": "plain", "argv": ["echo", "plain"], "approval": false, "effect": "read_only"},
            {"name": "look", "argv": ["echo", "look"]},
            {"name": "nightly", "argv": ["echo", "nightly"]}]"#,
    )
    .unwrap();
    let up = |extra: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_playbox"));
        c.args(["up", "--local", "--console", "--runtime", "process"])
            .arg("--state")
            .arg(dir.join("state"))
            .arg("--capabilities")
            .arg(&caps)
            .args(extra)
            .env("PLAYBOX_ALLOW_UNSAFE_RUNNER", "1")
            .env("PLAYBOX_HOME", dir.join("home"))
            .env("PLAYBOX_HOSTING_DIR", dir.join("hosting"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    };
    let typo = up(&["--unattended-cap", "nightyl"]).output().unwrap();
    assert!(!typo.status.success(), "a name the room does not offer");

    let host = up(&["--read-only-cap", "look", "--unattended-cap", "nightly"])
        .spawn()
        .unwrap();
    let room = Room {
        host,
        dir: dir.clone(),
    };
    let end = Instant::now() + Duration::from_secs(30);
    let sock = loop {
        let found = std::fs::read_dir(dir.join("hosting")).ok().and_then(|r| {
            r.flatten()
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|x| x == "sock"))
        });
        if let Some(p) = found.filter(|p| UnixStream::connect(p).is_ok()) {
            break p;
        }
        assert!(Instant::now() < end, "the host never published itself");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let guest = playbox_net::join_link(
        &ask(&sock, "link"),
        playbox_net::new_secret_key().unwrap(),
        true,
    )
    .await
    .unwrap();
    let wait = Duration::from_secs(20);
    for name in ["look", "nightly"] {
        let call = guest
            .call_capability_wait(name, Default::default(), name, wait)
            .await
            .unwrap();
        assert_eq!(call.state, State::Done, "{name}");
    }
    let call = guest
        .call_capability("plain", Default::default(), "p1")
        .await
        .unwrap();
    assert_eq!(call.state, State::AwaitingApproval);
    let calls: serde_json::Value = serde_json::from_str(&ask(&sock, "calls")).unwrap();
    let id = calls[0]["approval_id"].as_str().unwrap();
    assert!(ask(&sock, "approve p1").starts_with("error:"));
    assert_eq!(ask(&sock, &format!("approve {id}")), "ok approved p1");
    assert!(ask(&sock, &format!("approve {id}")).starts_with("error:"));
    let done = guest
        .call_capability_wait("plain", Default::default(), "p1", wait)
        .await
        .unwrap();
    assert_eq!(done.outcome.unwrap().stdout.trim(), "plain");
    drop(room);
}

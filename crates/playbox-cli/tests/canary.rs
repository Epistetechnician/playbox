use playbox_net::{audit::Audit, canary};
use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

fn trace(state: &std::path::Path, file: Option<&std::path::Path>, input: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_playbox"));
    cmd.arg("canary-trace").arg("--state").arg(state);
    cmd.args(file);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

// REQ: BOX-9 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[test]
fn the_command_names_the_member_and_fails_when_there_is_no_match() {
    let dir = std::env::temp_dir().join(format!("pbx-canary-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let no_key = trace(&dir, None, "x");
    assert!(!no_key.status.success());
    assert!(String::from_utf8_lossy(&no_key.stderr).contains("no canary key"));

    let key = [5u8; 32];
    let signer = playbox_core::store::load_or_create_key(&dir.join("signer.key")).unwrap();
    std::fs::write(dir.join(canary::KEY_FILE), "05".repeat(32)).unwrap();
    let host_key: String = signer
        .verifying_key()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let log = Audit::open(&dir.join("audit.log"), signer).unwrap();
    log.record(
        "host_start",
        None,
        serde_json::json!({ "host_key": host_key }),
    );
    for m in ["ann", "bob"] {
        log.record_private("canary_planted", None, serde_json::json!({ "member": m }));
    }

    let leak = format!("found this: {}", canary::token(&key, "bob"));
    let hit = trace(&dir, None, &leak);
    assert!(hit.status.success(), "{hit:?}");
    assert_eq!(String::from_utf8_lossy(&hit.stdout), "bob\n");
    let file = dir.join("leak.txt");
    std::fs::write(&file, &leak).unwrap();
    assert_eq!(trace(&dir, Some(&file), "").stdout, b"bob\n");

    let miss = trace(&dir, None, &canary::token(&key, "cat"));
    assert!(!miss.status.success());
    assert!(miss.stdout.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

use std::io::Write;
use std::process::{Command, Stdio};

fn run(args: &[&str], input: &str) -> (i32, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_custody-verify"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8(out.stdout).unwrap(),
    )
}

#[test]
fn cli_digest_and_formasec_receipt_parity_vectors() {
    let (code, digest) = run(&["digest-json"], r#"{"b":1,"a":[true,null,"x"]}"#);
    assert_eq!(code, 0);
    assert_eq!(
        digest.trim(),
        "54a65415ad370228851a1da4b31b6fd42dc58b19a50d35cae759325f7388ce64"
    );

    let receipt =
        r#"{"a":1,"id":"015abd7f5cc57a2dd94b7590f04ad8084273905ee33ec5cebeae62276a97f862"}"#;
    let (code, out) = run(&["verify-formasec-receipt"], receipt);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(r#""valid":true"#));
    let tampered = receipt.replace("015a", "0000");
    let (code, out) = run(&["verify-formasec-receipt"], &tampered);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains(r#""valid":false"#));
}

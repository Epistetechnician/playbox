//! `playbox inference verify` on real recorded evidence. Source: https://github.com/nearai/nearai-red-sandbox/tree/d06d403/tests/fixtures/near-prod

use std::process::{Command, Output};

const EVIDENCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../playbox-attest/tests/fixtures/near-tdx-2026-10-29.json"
);

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_playbox"))
        .args(["inference", "verify"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn saved_evidence_is_listed_then_judged_against_the_trust_list() {
    let out = run(&[EVIDENCE, "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let entries = v["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);

    let base = v["base_url"].as_str().unwrap().strip_suffix("/v1").unwrap();
    let mut trust: Vec<_> = entries
        .iter()
        .map(|e| serde_json::json!({"role": e["role"], "compose": e["compose"], "os": e["os"]}))
        .collect();
    let dir = std::env::temp_dir().join(format!("pb-inference-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("egress.json");
    let judge = |trust: &[serde_json::Value]| {
        let c = serde_json::json!([{
            "name": "near", "base": base, "auth_header": "authorization", "auth_prefix": "Bearer ",
            "secret": "k", "allow_paths": ["/v1/chat/completions"],
            "attest": {"provider": "nearai", "models": [entries[0]["model"]], "trust": trust},
        }]);
        std::fs::write(&cfg, c.to_string()).unwrap();
        run(&[EVIDENCE, "--egress", cfg.to_str().unwrap()])
    };
    let all = judge(&trust);
    assert!(
        all.status.success(),
        "{}",
        String::from_utf8_lossy(&all.stderr)
    );
    let dropped = trust.pop().unwrap();
    let some = judge(&trust);
    assert!(!some.status.success());
    let err = String::from_utf8_lossy(&some.stderr);
    assert!(err.contains(dropped["compose"].as_str().unwrap()), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

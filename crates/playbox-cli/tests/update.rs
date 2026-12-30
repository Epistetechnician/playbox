//! `playbox update` end to end against a release directory served over file:// (no network): check, update, tamper, signature, rollback.

use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_playbox");

fn platform() -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    format!("{os}-{arch}")
}

fn sh(dir: &Path, script: &str) {
    assert!(
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .current_dir(dir)
            .status()
            .unwrap()
            .success(),
        "{script}"
    );
}

struct Scratch(PathBuf);

impl Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fresh(name: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("playbox-update-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

/// A release directory holding version `v`: a fake `playbox` that reports it, `release.json` and `SHA256SUMS`.
fn release(root: &Path, v: &str) -> PathBuf {
    let rel = root.join("release");
    std::fs::create_dir_all(&rel).unwrap();
    let stage = root.join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(
        stage.join("playbox"),
        format!("#!/bin/sh\necho 'playbox {v} (fake)'\n"),
    )
    .unwrap();
    let asset = format!("playbox-{}.tar.gz", platform());
    sh(
        &stage,
        &format!(
            "chmod 755 playbox && tar -czf {} playbox",
            rel.join(&asset).display()
        ),
    );
    std::fs::write(
        root.join("CHANGELOG.md"),
        format!("## [Unreleased]\n\n## [{v}] - 2026-01-01\n\n- the fake release\n"),
    )
    .unwrap();
    let out = Command::new(BIN)
        .args([
            "release",
            "manifest",
            v,
            rel.to_str().unwrap(),
            "--changelog",
            root.join("CHANGELOG.md").to_str().unwrap(),
            "--out",
            rel.join("release.json").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    sums(&rel);
    sign(root, &rel);
    rel
}

/// The test release key, made once per test root. `run` passes its public half unless a test chooses another.
fn test_key(root: &Path) -> (PathBuf, String) {
    let keyfile = root.join("testkey");
    if !keyfile.exists() {
        let k = Command::new(BIN)
            .args(["release", "keygen", keyfile.to_str().unwrap()])
            .output()
            .unwrap();
        std::fs::write(
            root.join("testkey.pub"),
            String::from_utf8_lossy(&k.stdout).trim(),
        )
        .unwrap();
    }
    (
        keyfile,
        std::fs::read_to_string(root.join("testkey.pub")).unwrap(),
    )
}

fn sign(root: &Path, rel: &Path) {
    let (keyfile, _) = test_key(root);
    let s = Command::new(BIN)
        .args([
            "release",
            "sign",
            rel.join("SHA256SUMS").to_str().unwrap(),
            "--key",
            keyfile.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(s.status.success(), "{}", String::from_utf8_lossy(&s.stderr));
}

fn sums(rel: &Path) {
    let mut lines = vec![];
    for n in [
        format!("playbox-{}.tar.gz", platform()),
        "release.json".into(),
    ] {
        let h: String = Sha256::digest(std::fs::read(rel.join(&n)).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        lines.push(format!("{h}  {n}\n"));
    }
    std::fs::write(rel.join("SHA256SUMS"), lines.concat()).unwrap();
}

/// An "installed" playbox: a copy of the real binary in its own directory, so the update may replace it.
fn install(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("playbox");
    let staged = bin.join("playbox.install");
    std::fs::copy(BIN, &staged).unwrap();
    std::fs::rename(&staged, &exe).unwrap();
    // Linux refuses to run it while another test's new process still holds the copy open: https://github.com/golang/go/issues/22315
    let started = Instant::now();
    while let Err(e) = Command::new(&exe).arg("--version").output() {
        assert!(
            e.kind() == ErrorKind::ExecutableFileBusy
                && started.elapsed() < Duration::from_secs(10),
            "{e}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    exe
}

fn run(exe: &Path, rel: &Path, args: &[&str]) -> Output {
    let mut a: Vec<String> = args.iter().map(ToString::to_string).collect();
    if !a.iter().any(|x| x == "--pubkey" || x == "--no-test-key") {
        a.extend(["--pubkey".into(), test_key(rel.parent().unwrap()).1]);
    }
    a.retain(|x| x != "--no-test-key");
    Command::new(exe)
        .arg("update")
        .args(a)
        .env("PLAYBOX_BASE_URL", format!("file://{}", rel.display()))
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn version_of(exe: &Path) -> String {
    String::from_utf8_lossy(&Command::new(exe).arg("--version").output().unwrap().stdout)
        .trim()
        .to_string()
}

// REQ: REL-1
#[test]
fn check_reports_and_exits_10_when_newer_and_0_when_current() {
    let root = fresh("check");
    let exe = install(&root);
    let rel = release(&root, "9.9.9");
    let o = run(&exe, &rel, &["--check"]);
    assert_eq!(o.status.code(), Some(10), "{}", text(&o));
    assert!(
        text(&o).contains("9.9.9") && text(&o).contains("the fake release"),
        "{}",
        text(&o)
    );
    let j = run(&exe, &rel, &["--json"]);
    let v: serde_json::Value = serde_json::from_slice(&j.stdout).unwrap();
    assert_eq!(v["update_available"], true);
    assert_eq!(v["latest"], "9.9.9");
    assert_eq!(v["protocol"], 1);

    let same_root = fresh("same");
    let same = release(&same_root, env!("CARGO_PKG_VERSION"));
    let o = run(&exe, &same, &["--check"]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert!(text(&o).contains("up to date"));
}

// REQ: REL-3, REL-4
#[test]
fn update_swaps_the_binary_keeps_the_old_one_and_rollback_restores_it() {
    let root = fresh("swap");
    let exe = install(&root);
    let before = std::fs::read(&exe).unwrap();
    let rel = release(&root, "9.9.9");
    let o = run(&exe, &rel, &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(version_of(&exe).contains("9.9.9"), "{}", version_of(&exe));
    assert_eq!(
        std::fs::read(exe.with_file_name("playbox.prev")).unwrap(),
        before,
        "the old binary is kept"
    );
    assert!(
        !exe.with_file_name(".playbox.new").exists(),
        "no staging file left behind"
    );

    // Roll back with a real binary, since the swapped-in fake does not understand `update`.
    let root2 = fresh("rollback");
    let real = install(&root2);
    std::fs::write(
        real.with_file_name("playbox.prev"),
        "#!/bin/sh\necho 'playbox 0.0.1 (kept)'\n",
    )
    .unwrap();
    sh(&root2, "chmod 755 bin/playbox.prev");
    let o = Command::new(&real)
        .args(["update", "--rollback"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(version_of(&real).contains("0.0.1"));
}

// REQ: REL-1, REL-3
#[test]
fn a_tampered_archive_or_manifest_is_refused_and_nothing_changes() {
    let root = fresh("tamper");
    let exe = install(&root);
    let before = std::fs::read(&exe).unwrap();
    let rel = release(&root, "9.9.9");
    let asset = rel.join(format!("playbox-{}.tar.gz", platform()));
    let mut b = std::fs::read(&asset).unwrap();
    b.push(0);
    std::fs::write(&asset, b).unwrap();
    let o = run(&exe, &rel, &[]);
    assert!(!o.status.success());
    assert!(text(&o).contains("checksum mismatch"), "{}", text(&o));
    assert_eq!(std::fs::read(&exe).unwrap(), before);

    let root2 = fresh("tamper2");
    let rel = release(&root2, "9.9.9");
    let j = std::fs::read_to_string(rel.join("release.json"))
        .unwrap()
        .replace("the fake release", "something else");
    std::fs::write(rel.join("release.json"), j).unwrap();
    let o = run(&exe, &rel, &[]);
    assert!(!o.status.success());
    assert!(
        text(&o).contains("release.json does not match SHA256SUMS"),
        "{}",
        text(&o)
    );

    // Even --check must verify SHA256SUMS + sig + release.json hash before displaying untrusted manifest notes.
    let c = run(&exe, &rel, &["--check"]);
    assert!(!c.status.success());
    assert!(!text(&c).contains("something else"), "{}", text(&c));

    // Omitting release.json from SHA256SUMS (even when re-signed) must fail closed, not skip the check.
    let omit_root = fresh("omit_manifest");
    let omit_rel = release(&omit_root, "9.9.9");
    let filtered: String = std::fs::read_to_string(omit_rel.join("SHA256SUMS"))
        .unwrap()
        .lines()
        .filter(|l| !l.ends_with("release.json"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(omit_rel.join("SHA256SUMS"), filtered).unwrap();
    sign(&omit_root, &omit_rel);
    let o = run(&exe, &omit_rel, &[]);
    assert!(!o.status.success());
    assert!(
        text(&o).contains("release.json is not in SHA256SUMS"),
        "{}",
        text(&o)
    );
}

// REQ: REL-2, REL-3
#[test]
fn a_signed_release_needs_the_matching_key() {
    let root = fresh("signed");
    let exe = install(&root);
    let rel = release(&root, "9.9.9");
    let (_, pubkey) = test_key(&root);

    let other = fresh("otherkey");
    let k2 = Command::new(BIN)
        .args(["release", "keygen", other.join("k").to_str().unwrap()])
        .output()
        .unwrap();
    let wrong = String::from_utf8_lossy(&k2.stdout).trim().to_string();
    let o = run(&exe, &rel, &["--pubkey", &wrong]);
    assert!(!o.status.success());
    assert!(text(&o).contains("BAD SIGNATURE"), "{}", text(&o));

    // The key built into the binary (release.pub) is the maintainer's, not the test's.
    let o = run(&exe, &rel, &["--no-test-key"]);
    assert!(!o.status.success());
    assert!(
        text(&o).contains("any key this build trusts"),
        "{}",
        text(&o)
    );
    assert!(
        version_of(&exe).contains(env!("CARGO_PKG_VERSION")),
        "a refused update changes nothing"
    );

    let o = run(&exe, &rel, &["--pubkey", &pubkey]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(version_of(&exe).contains("9.9.9"));

    // A key is pinned but the release carries no signature, or the checksum list changed after signing.
    let uroot = fresh("unsigned");
    let unsigned = release(&uroot, "9.9.9");
    std::fs::remove_file(unsigned.join("SHA256SUMS.sig")).unwrap();
    let root2 = fresh("inst2");
    let exe2 = install(&root2);
    let o = run(&exe2, &unsigned, &[]);
    assert!(!o.status.success());
    assert!(text(&o).contains("not signed"), "{}", text(&o));

    let troot = fresh("resigned");
    let tampered = release(&troot, "9.9.9");
    let mut sums = std::fs::read_to_string(tampered.join("SHA256SUMS")).unwrap();
    sums.push_str("0000  extra\n");
    std::fs::write(tampered.join("SHA256SUMS"), sums).unwrap();
    let root3 = fresh("inst3");
    let o = run(&install(&root3), &tampered, &[]);
    assert!(!o.status.success());
    assert!(text(&o).contains("BAD SIGNATURE"), "{}", text(&o));
}

#[test]
fn it_never_updates_a_build_directory_binary() {
    let root = fresh("builddir");
    let rel = release(&root, "9.9.9");
    let o = Command::new(BIN)
        .arg("update")
        .env("PLAYBOX_BASE_URL", format!("file://{}", rel.display()))
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("build directory"), "{}", text(&o));
}

// REQ: REL-5
#[test]
fn prepare_and_check_agree_on_a_fresh_workspace() {
    let root = fresh("prepare");
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace.package]\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("CHANGELOG.md"), "# Changelog\n\n## [Unreleased]\n\n### Added\n- one\n\n## [0.1.0] - 2026-01-01\n\n- first\n").unwrap();
    let c = root.join("CHANGELOG.md");
    let t = root.join("Cargo.toml");
    let (c, t) = (c.to_str().unwrap(), t.to_str().unwrap());
    let bad = Command::new(BIN)
        .args([
            "release",
            "check",
            "0.2.0",
            "--changelog",
            c,
            "--cargo-toml",
            t,
        ])
        .output()
        .unwrap();
    assert!(
        !bad.status.success(),
        "a tag before prepare must fail the gate"
    );
    let p = Command::new(BIN)
        .args([
            "release",
            "prepare",
            "0.2.0",
            "--changelog",
            c,
            "--cargo-toml",
            t,
        ])
        .current_dir(&*root)
        .output()
        .unwrap();
    assert!(p.status.success(), "{}", text(&p));
    assert!(std::fs::read_to_string(t)
        .unwrap()
        .contains("version = \"0.2.0\""));
    let ok = Command::new(BIN)
        .args([
            "release",
            "check",
            "0.2.0",
            "--changelog",
            c,
            "--cargo-toml",
            t,
        ])
        .output()
        .unwrap();
    assert!(ok.status.success(), "{}", text(&ok));
    let n = Command::new(BIN)
        .args(["release", "notes", "0.2.0", "--changelog", c])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&n.stdout).contains("- one"));
    let again = Command::new(BIN)
        .args([
            "release",
            "prepare",
            "0.1.5",
            "--changelog",
            c,
            "--cargo-toml",
            t,
        ])
        .current_dir(&*root)
        .output()
        .unwrap();
    assert!(!again.status.success(), "going backwards is refused");
}

#[test]
fn hybrid_mldsa65_release_signing_and_update_verification() {
    let root = fresh("pq");
    let exe = install(&root);
    let rel = release(&root, "9.9.9");
    let (ed_keyfile, ed_pub) = test_key(&root);

    let pq_keyfile = root.join("testkey.pq");
    let pk_out = Command::new(BIN)
        .args(["release", "pq-keygen", pq_keyfile.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        pk_out.status.success(),
        "{}",
        String::from_utf8_lossy(&pk_out.stderr)
    );
    let pq_pub = String::from_utf8_lossy(&pk_out.stdout).trim().to_string();

    // Requiring --pq-pubkey before SHA256SUMS.pq.sig exists fails closed.
    let missing = run(&exe, &rel, &["--pubkey", &ed_pub, "--pq-pubkey", &pq_pub]);
    assert!(!missing.status.success());
    assert!(
        text(&missing).contains("ML-DSA-65 signature"),
        "{}",
        text(&missing)
    );

    // Dual-sign SHA256SUMS with Ed25519 + ML-DSA-65.
    let signed = Command::new(BIN)
        .args([
            "release",
            "sign",
            rel.join("SHA256SUMS").to_str().unwrap(),
            "--key",
            ed_keyfile.to_str().unwrap(),
            "--pq-key",
            pq_keyfile.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        signed.status.success(),
        "{}",
        String::from_utf8_lossy(&signed.stderr)
    );

    // Offline `release verify` succeeds for valid hybrid signatures and rejects tampered PQ sig.
    let ver = Command::new(BIN)
        .args([
            "release",
            "verify",
            rel.join("SHA256SUMS").to_str().unwrap(),
            "--pubkey",
            &ed_pub,
            "--pq-pubkey",
            &pq_pub,
        ])
        .output()
        .unwrap();
    assert!(ver.status.success(), "{}", text(&ver));

    // Tampered ML-DSA-65 signature is rejected even when Ed25519 signature is valid.
    let pq_sig_path = rel.join("SHA256SUMS.pq.sig");
    let orig_pq_sig = std::fs::read_to_string(&pq_sig_path).unwrap();
    let flipped = if let Some(rest) = orig_pq_sig.strip_prefix('0') {
        format!("f{rest}")
    } else if let Some(rest) = orig_pq_sig.get(1..) {
        format!("0{rest}")
    } else {
        "0".to_string()
    };
    std::fs::write(&pq_sig_path, flipped).unwrap();
    let bad = run(&exe, &rel, &["--pubkey", &ed_pub, "--pq-pubkey", &pq_pub]);
    assert!(!bad.status.success());
    assert!(text(&bad).contains("BAD PQ SIGNATURE"), "{}", text(&bad));

    // Restored signature updates cleanly.
    std::fs::write(&pq_sig_path, orig_pq_sig).unwrap();
    let ok = run(&exe, &rel, &["--pubkey", &ed_pub, "--pq-pubkey", &pq_pub]);
    assert!(ok.status.success(), "{}", text(&ok));
    assert!(version_of(&exe).contains("9.9.9"), "{}", version_of(&exe));

    // Explicit --pubkey without --pq-pubkey overrides built-in maintainer pins (even when release.pq.pub is pinned).
    let root2 = fresh("pq_override");
    let exe2 = install(&root2);
    let rel2 = release(&root2, "9.9.9");
    let (_, ed_pub2) = test_key(&root2);
    let ok2 = run(&exe2, &rel2, &["--pubkey", &ed_pub2]);
    assert!(ok2.status.success(), "{}", text(&ok2));
}

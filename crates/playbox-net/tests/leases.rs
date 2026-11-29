//! Work leases, closed search spaces, and frontier invalidation end to end over a real host + guests.

use playbox_net::{join_link, new_secret_key, Client, Host, HostConfig, Transport};
use std::time::Duration;

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("playbox-lease-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

async fn join(host: &Host) -> Client {
    let link = host
        .create_link(Duration::from_secs(60), 5)
        .unwrap()
        .encode();
    join_link(&link, new_secret_key().unwrap(), true)
        .await
        .unwrap()
}

#[tokio::test]
async fn exclusive_leases_owner_checks_and_space_closure_over_wire() {
    let host = Host::start_with(new_secret_key().unwrap(), true, HostConfig::default())
        .await
        .unwrap();
    let (a, b) = (join(&host).await, join(&host).await);

    // Guest A claims a lemma lease anchored to frontier f0.
    let c1 = a
        .lease_claim(
            "lemma/parity-lower-bound",
            Some("feat/parity"),
            Some("f0"),
            Some(300),
            Some("switching lemma"),
        )
        .await
        .unwrap();
    assert_eq!(c1["renewed"], false);
    assert_eq!(c1["lease"]["scope"], "lemma/parity-lower-bound");

    // Guest B cannot claim the same scope or branch, nor renew/release A's lease.
    let conflict = b
        .lease_claim(
            "lemma/parity-lower-bound",
            Some("feat/other"),
            Some("f0"),
            Some(300),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        conflict.to_string().contains("already leased"),
        "{conflict}"
    );
    assert!(b
        .lease_claim(
            "lemma/other",
            Some("feat/parity"),
            Some("f0"),
            Some(300),
            None
        )
        .await
        .is_err());
    assert!(b
        .lease_renew("lemma/parity-lower-bound", Some(300))
        .await
        .is_err());
    assert!(b
        .lease_release("lemma/parity-lower-bound", None, None, None, None)
        .await
        .is_err());

    // Guest A can renew its own lease.
    let ren = a
        .lease_renew("lemma/parity-lower-bound", Some(600))
        .await
        .unwrap();
    assert_eq!(ren["lease"]["ttl_secs"], 600);

    // Closing the search space supersedes the active lease and blocks future claims.
    let closed = b
        .space_close(
            "lemma/parity-lower-bound",
            "disproved",
            "counterexample n=5",
            Some("f0"),
        )
        .await
        .unwrap();
    assert_eq!(closed["closed"]["verdict"], "disproved");
    assert_eq!(closed["invalidated"].as_array().unwrap().len(), 1);

    let retry = a
        .lease_claim(
            "lemma/parity-lower-bound",
            None,
            Some("f0"),
            Some(300),
            None,
        )
        .await
        .unwrap_err();
    assert!(retry.to_string().contains("is closed"), "{retry}");
    assert!(retry.to_string().contains("disproved"), "{retry}");

    // Feed carries structured lease_claimed and space_closed events.
    let feed = a.feed(0).await.unwrap();
    let events: Vec<&str> = feed
        .items
        .iter()
        .filter_map(|i| i.meta.as_ref()?.get("event")?.as_str())
        .collect();
    assert!(events.contains(&"lease_claimed"));
    assert!(events.contains(&"space_closed"));

    host.shutdown().await.unwrap();
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[tokio::test]
async fn frontier_advance_invalidates_stale_leases_blocks_push_and_persists_across_restart() {
    let dir = tmp("persist-frontier");
    let repo = tmp("repo-frontier");
    playbox_git::init(&repo, "main").await.unwrap();
    std::fs::write(repo.join("f.txt"), "v0\n").unwrap();
    git(&repo, &["add", "f.txt"]);
    git(&repo, &["commit", "-m", "init"]);
    let f0 = playbox_git::rev_parse(&repo, "HEAD").await.unwrap();

    let cfg = HostConfig {
        repo: Some(repo.clone()),
        ..Default::default()
    };
    let host = Host::open(&dir, Transport::Local, cfg).await.unwrap();
    let (a, b) = (join(&host).await, join(&host).await);

    // Seed frontier f0, then both agents claim different scopes on f0.
    host.advance_frontier(&f0, None, None, false, Some("seed"))
        .unwrap();
    a.lease_claim("lemma/a", Some("feat/a"), Some(&f0), Some(300), None)
        .await
        .unwrap();
    b.lease_claim("lemma/b", Some("feat/b"), Some(&f0), Some(300), None)
        .await
        .unwrap();

    // Advance frontier to f1 with feat/a winning -> feat/b's lease is invalidated.
    let adv = host
        .advance_frontier(
            "f1-new-frontier",
            Some("feat/a"),
            Some("lemma/a"),
            true,
            Some("lemma/a merged"),
        )
        .unwrap();
    assert_eq!(adv["completed"].as_array().unwrap().len(), 1);
    assert_eq!(adv["invalidated"].as_array().unwrap().len(), 1);

    // Guest B cannot renew its invalidated lease and cannot push its stale branch.
    assert!(b.lease_renew("lemma/b", Some(300)).await.is_err());

    let ws_b = tmp("ws-b");
    git(
        std::env::temp_dir().as_path(),
        &["clone", repo.to_str().unwrap(), ws_b.to_str().unwrap()],
    );
    git(&ws_b, &["checkout", "-b", "feat/b"]);
    std::fs::write(ws_b.join("b.txt"), "stale\n").unwrap();
    git(&ws_b, &["add", "b.txt"]);
    git(&ws_b, &["commit", "-m", "stale work"]);
    let bundle = playbox_git::bundle_create(&ws_b, "feat/b").await.unwrap();
    let push_err = b.push("feat/b", &bundle).await.unwrap_err();
    assert!(
        push_err.to_string().to_lowercase().contains("invalidated"),
        "expected stale branch push to be blocked, got: {push_err}"
    );

    host.shutdown().await.unwrap();

    // Reopen host from the same state dir: frontier, closed spaces, and invalidated history persist.
    let cfg2 = HostConfig {
        repo: Some(repo.clone()),
        ..Default::default()
    };
    let host2 = Host::open(&dir, Transport::Local, cfg2).await.unwrap();
    let snap = host2.lease_list(true);
    assert_eq!(snap["frontier"]["frontier"], "f1-new-frontier");
    assert_eq!(snap["closed"].as_array().unwrap().len(), 1);
    assert_eq!(snap["closed"][0]["scope"], "lemma/a");
    host2.shutdown().await.unwrap();

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&ws_b);
}

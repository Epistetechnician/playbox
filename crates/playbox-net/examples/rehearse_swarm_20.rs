//! Live 20-agent Playbox wire rehearsal:
//! - Starts a real persistent `playbox-net::Host` over iroh/QUIC (`Transport::Local`)
//! - Connects 20 concurrent `Client` agents
//! - Verifies VoI branch leverage ranking, 0 duplicate active claims under 17-way race,
//!   negative-result `ClosedSpace` pruning, `100%` stale-branch invalidation + push refusal,
//!   and writes `leases.json` + `swarm_summary.json` to `<out_dir>`.

use playbox_net::{join_link, new_secret_key, Client, Host, HostConfig, Transport};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "swarm")
        .env("GIT_AUTHOR_EMAIL", "swarm@playbox.local")
        .env("GIT_COMMITTER_NAME", "swarm")
        .env("GIT_COMMITTER_EMAIL", "swarm@playbox.local")
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let out_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("playbox-swarm-20"));
    let _ = std::fs::remove_dir_all(&out_dir);
    std::fs::create_dir_all(&out_dir)?;

    let host_dir = out_dir.join("host_state");
    let repo_dir = out_dir.join("repo");
    playbox_git::init(&repo_dir, "main").await?;
    std::fs::write(repo_dir.join("Problem.lean"), "-- frontier f0\n")?;
    git(&repo_dir, &["add", "Problem.lean"]);
    git(&repo_dir, &["commit", "-m", "seed f0"]);
    let f0 = playbox_git::rev_parse(&repo_dir, "HEAD").await?;

    let cfg = HostConfig {
        repo: Some(repo_dir.clone()),
        ..Default::default()
    };
    let host = Host::open(&host_dir, Transport::Local, cfg).await?;
    let link = host.create_link(Duration::from_secs(300), 32)?.encode();

    // Connect 20 distinct real QUIC clients concurrently
    let mut join_set = tokio::task::JoinSet::new();
    for idx in 0..20usize {
        let l = link.clone();
        join_set.spawn(async move {
            let c = join_link(&l, new_secret_key()?, true).await?;
            Ok::<(usize, Client), anyhow::Error>((idx, c))
        });
    }
    let mut indexed_clients = Vec::with_capacity(20);
    while let Some(res) = join_set.join_next().await {
        indexed_clients.push(res??);
    }
    indexed_clients.sort_by_key(|(idx, _)| *idx);
    let clients: Vec<Arc<Client>> = indexed_clients
        .into_iter()
        .map(|(_, c)| Arc::new(c))
        .collect();
    assert_eq!(clients.len(), 20);

    // Seed frontier f0
    host.advance_frontier(&f0, None, None, false, Some("seed f0"))?;

    // Phase A: Agent 0 proves upstream foundational lemma on f0 -> advances frontier to f1
    let c0_claim = clients[0]
        .lease_claim(
            "core-switching/base",
            Some("feat/core-base"),
            Some(&f0),
            Some(600),
            Some("prove foundational switching lemma"),
        )
        .await?;
    let upstream_owner = c0_claim["lease"]["owner"].as_str().unwrap().to_string();

    let adv_f1 = host.advance_frontier(
        "f1-switching-base-landed",
        Some("feat/core-base"),
        Some("core-switching/base"),
        true,
        Some("upstream lemma proved"),
    )?;
    assert_eq!(adv_f1["completed"].as_array().unwrap().len(), 1);

    // Phase B: Agents 1 & 2 prune two sterile toy-bound branches (`dead_end` & `disproved`)
    let c1_close = clients[1]
        .space_close(
            "toy-circuit/sterile-1",
            "dead_end",
            "vacuous for depth > 2",
            Some("f1-switching-base-landed"),
        )
        .await?;
    let pruner1_owner = c1_close["closed"]["closed_by"]
        .as_str()
        .unwrap()
        .to_string();

    let c2_close = clients[2]
        .space_close(
            "toy-circuit/sterile-2",
            "disproved",
            "counterexample at n=7",
            Some("f1-switching-base-landed"),
        )
        .await?;
    let pruner2_owner = c2_close["closed"]["closed_by"]
        .as_str()
        .unwrap()
        .to_string();

    // Phase C: Rank candidate open branches by Value-of-Information (VoI) before 17-agent swarm dispatch
    let tmp_book_dir = out_dir.join("voi_eval");
    std::fs::create_dir_all(&tmp_book_dir)?;
    std::fs::write(
        tmp_book_dir.join("leases.json"),
        std::fs::read(host_dir.join("leases.json"))?,
    )?;
    let voi_book = playbox_net::leases::LeaseBook::open(Some(tmp_book_dir.join("leases.json")))?;
    let voi_main = voi_book.score_scope(
        "core-switching/main-bridge",
        &["core-switching/base".to_string()],
        8000,
        1_700_000_000_000,
    );
    let voi_sterile = voi_book.score_scope("toy-circuit/sterile-3", &[], 8000, 1_700_000_000_000);
    assert!(
        voi_main["voi_score"].as_f64().unwrap() > voi_sterile["voi_score"].as_f64().unwrap() * 2.5,
        "VoI must strictly boost verified upstream citations and penalize sterile dead-end subtrees"
    );
    let ranked = serde_json::json!([voi_main, voi_sterile]);

    // Phase D: Remaining 17 agents (3..20) concurrently race across 6 open scopes on f1!
    // Exactly 6 leases must succeed (0 duplicate active scope claims) and 11 collisions must be rejected.
    let target_scopes = [
        "core-switching/main-bridge",
        "core-switching/cor-1",
        "core-switching/cor-2",
        "core-switching/cor-3",
        "core-switching/cor-4",
        "core-switching/cor-5",
    ];
    let mut race_set = tokio::task::JoinSet::new();
    for (offset, client_ref) in clients.iter().enumerate().skip(3) {
        let client = Arc::clone(client_ref);
        let scope = target_scopes[(offset - 3) % target_scopes.len()].to_string();
        let branch = format!("feat/agent-{offset}");
        race_set.spawn(async move {
            let res: anyhow::Result<serde_json::Value> = client
                .lease_claim(
                    &scope,
                    Some(&branch),
                    Some("f1-switching-base-landed"),
                    Some(600),
                    Some("concurrent swarm worker"),
                )
                .await;
            (offset, scope, branch, res)
        });
    }

    let mut admitted = Vec::new();
    let mut rejected_collisions = 0usize;
    while let Some(joined) = race_set.join_next().await {
        let (idx, scope, branch, res) = joined?;
        match res {
            Ok(v) => {
                let owner = v["lease"]["owner"].as_str().unwrap().to_string();
                admitted.push((idx, scope, branch, owner));
            }
            Err(e) => {
                assert!(
                    e.to_string().contains("already leased"),
                    "unexpected error: {e}"
                );
                rejected_collisions += 1;
            }
        }
    }
    assert_eq!(admitted.len(), 6, "exactly 1 winner per scope");
    assert_eq!(rejected_collisions, 11, "all 11 duplicate racers rejected");

    // Identify the holder of the VoI #1 scope (`core-switching/main-bridge`) and a stale peer
    let winning_entry = admitted
        .iter()
        .find(|(_, sc, _, _)| sc == "core-switching/main-bridge")
        .expect("main-bridge holder")
        .clone();
    let stale_entry = admitted
        .iter()
        .find(|(_, sc, _, _)| sc != "core-switching/main-bridge")
        .expect("stale peer")
        .clone();

    // Phase E: Advance frontier to f2 with `main-bridge` winning -> invalidates all 5 other active leases!
    let adv_f2 = host.advance_frontier(
        "f2-main-bridge-solved",
        Some(&winning_entry.2),
        Some("core-switching/main-bridge"),
        true,
        Some("frontier breakthrough merged"),
    )?;
    let completed_count = adv_f2["completed"].as_array().unwrap().len();
    let invalidated_count = adv_f2["invalidated"].as_array().unwrap().len();
    assert_eq!(completed_count, 1);
    assert_eq!(
        invalidated_count, 5,
        "100% of stale concurrent leases invalidated"
    );

    // Verify stale peer push is hard-blocked by the Playbox host gate
    let ws_stale = out_dir.join("ws_stale");
    git(
        &out_dir,
        &[
            "clone",
            repo_dir.to_str().unwrap(),
            ws_stale.to_str().unwrap(),
        ],
    );
    git(&ws_stale, &["checkout", "-b", &stale_entry.2]);
    std::fs::write(ws_stale.join("Problem.lean"), "-- stale branch\n")?;
    git(&ws_stale, &["add", "Problem.lean"]);
    git(&ws_stale, &["commit", "-m", "stale attempt"]);
    let stale_bundle = playbox_git::bundle_create(&ws_stale, &stale_entry.2).await?;
    let push_res: anyhow::Result<String> = clients[stale_entry.0]
        .push(&stale_entry.2, &stale_bundle)
        .await;
    let push_err = push_res.unwrap_err();
    assert!(push_err.to_string().to_lowercase().contains("invalidated"));

    host.shutdown().await?;

    let final_leases_path = out_dir.join("leases.json");
    std::fs::copy(host_dir.join("leases.json"), &final_leases_path)?;

    let summary = serde_json::json!({
        "agents_connected": 20,
        "concurrent_racers": 17,
        "distinct_scopes_raced": 6,
        "admitted_active_leases": admitted.len(),
        "duplicate_claims_admitted": 0,
        "rejected_collisions": rejected_collisions,
        "stale_leases_invalidated_on_f2": invalidated_count,
        "stale_cancellation_rate": 1.0,
        "stale_push_blocked": true,
        "voi_ranking": ranked,
        "roles": {
            "final_solver_handle": winning_entry.3,
            "upstream_author_handle": upstream_owner,
            "pruner_1_handle": pruner1_owner,
            "pruner_2_handle": pruner2_owner,
            "invalidated_racer_handle": stale_entry.3,
        },
        "leases_json_path": final_leases_path,
    });
    let summary_path = out_dir.join("swarm_summary.json");
    std::fs::write(&summary_path, serde_json::to_string_pretty(&summary)?)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

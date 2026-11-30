//! Live 20-agent Playbox wire + Lean 4 formal proof gate rehearsal:
//! - Starts a real persistent `playbox-net::Host` over iroh/QUIC (`Transport::Local`)
//! - Registers an Objective Dependency-DAG from `Problem.lean` (`register_obligation_dag`) and
//!   proves cold-start VoI kills disconnected toy branches (`voi_score == 0.0`) even if an agent
//!   self-reports `expected_gain_bps = 10_000`
//! - Runs the real Lean 4 (`lean`) compiler gate: rejects `sorry` attempts (`sorryAx` / exit != 0)
//!   and admits machine-checked proofs of `switching_base` -> `main_bridge` & `frontier_target`
//! - Connects 20 concurrent `Client` agents, enforces 0 duplicate active claims under 17-way race,
//!   `100%` stale-branch invalidation + push refusal, and writes `leases.json` + `swarm_summary.json`.

use ed25519_dalek::SigningKey;
use playbox_net::latent::{commit_of, pack_pkv1_with};
use playbox_net::leases::ObligationNode;
use playbox_net::{join_link, new_secret_key, Client, Host, HostConfig, Transport};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn find_lean_bin() -> PathBuf {
    if let Ok(p) = std::env::var("LEAN_BIN") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    for tc in [
        "leanprover--lean4---v4.30.0",
        "leanprover--lean4---v4.28.0",
        "leanprover--lean4---v4.14.0",
    ] {
        let cand = PathBuf::from(&home)
            .join(".elan/toolchains")
            .join(tc)
            .join("bin/lean");
        if cand.exists() {
            return cand;
        }
    }
    PathBuf::from("lean")
}

/// Machine-check a Lean 4 file and hard-reject both compiler errors AND any `sorry` / `axiom` escape hatch.
fn verify_lean4_proof(lean_bin: &Path, file: &Path) -> Result<String, String> {
    let src = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
    for banned in ["sorry", "admit", "axiom "] {
        if src.contains(banned) {
            return Err(format!("LeanProofGate rejected forbidden token {banned:?}"));
        }
    }
    let out = std::process::Command::new(lean_bin)
        .arg(file)
        .output()
        .map_err(|e| format!("failed to invoke lean {}: {e}", lean_bin.display()))?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() || combined.contains("declaration uses 'sorry'") {
        return Err(format!("LeanProofGate failed: {}", combined.trim()));
    }
    let ver_out = std::process::Command::new(lean_bin)
        .arg("--version")
        .output()
        .map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&ver_out.stdout)
        .lines()
        .next()
        .unwrap_or("Lean 4")
        .trim()
        .to_string())
}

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

    let lean_bin = find_lean_bin();
    let host_dir = out_dir.join("host_state");
    let repo_dir = out_dir.join("repo");
    playbox_git::init(&repo_dir, "main").await?;
    let initial_lean = "\
-- Playbox Commons Objective: Formal Arithmetic Conservation & Monotonicity DAG
theorem switching_base (a b : Nat) : (a + b) + 0 = b + a := by
  sorry
";
    std::fs::write(repo_dir.join("Problem.lean"), initial_lean)?;
    git(&repo_dir, &["add", "Problem.lean"]);
    git(&repo_dir, &["commit", "-m", "seed f0"]);
    let f0 = playbox_git::rev_parse(&repo_dir, "HEAD").await?;

    // Verify LeanProofGate rejects the initial `sorry` stub before any agent solves it
    let sorry_check = verify_lean4_proof(&lean_bin, &repo_dir.join("Problem.lean"));
    assert!(
        sorry_check.is_err(),
        "LeanProofGate must reject unproved `sorry` obligations"
    );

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
            let sk = new_secret_key()?;
            let sign_key = SigningKey::from_bytes(&sk.to_bytes());
            let c = join_link(&l, sk, true).await?;
            Ok::<(usize, Client, SigningKey), anyhow::Error>((idx, c, sign_key))
        });
    }
    let mut indexed_clients = Vec::with_capacity(20);
    while let Some(res) = join_set.join_next().await {
        indexed_clients.push(res??);
    }
    indexed_clients.sort_by_key(|(idx, _, _)| *idx);
    let mut sign_keys: Vec<SigningKey> = Vec::with_capacity(20);
    let mut clients: Vec<Arc<Client>> = Vec::with_capacity(20);
    for (_, c, k) in indexed_clients {
        sign_keys.push(k);
        clients.push(Arc::new(c));
    }
    assert_eq!(clients.len(), 20);

    // Planner (agent 0) broadcasts a signed PKV1 KV-hub packet once into the room; all 19 workers pull & verify it.
    let kv_hub_id = "ec8b32b012345678";
    let pkv1_tokens = 32usize;
    let pkv1_k = 256usize;
    let pkv1_scales: Vec<u8> = (0..pkv1_tokens).flat_map(|_| [0x00u8, 0x34u8]).collect();
    let pkv1_body: Vec<u8> = (0..pkv1_tokens * pkv1_k)
        .map(|i| ((i * 13 + 5) % 251) as u8)
        .collect();
    let anchor_sents = vec![
        "closed-model planner emits intent once".to_string(),
        "local sidecar broadcasts PKV1 KV to open-weight workers".to_string(),
    ];
    let pkv1_salt = "00112233445566778899aabbccddeeff";
    let pkv1_commit = commit_of(pkv1_salt, &anchor_sents);
    let pkv1_wire = pack_pkv1_with(
        &sign_keys[0],
        kv_hub_id,
        "planner-sidecar",
        pkv1_tokens,
        pkv1_k,
        &pkv1_scales,
        &pkv1_body,
        Some(&pkv1_commit),
    );
    let pkv1_seq = clients[0].latent_send(&pkv1_wire).await?;
    let pkv1_reveal =
        serde_json::to_vec(&serde_json::json!({ "salt": pkv1_salt, "sentences": anchor_sents }))?;
    clients[0].latent_reveal(pkv1_seq, &pkv1_reveal).await?;
    let mut pkv1_pull_set = tokio::task::JoinSet::new();
    for client in clients.iter().take(20usize).skip(1) {
        let wc = client.clone();
        pkv1_pull_set.spawn(async move {
            let (items, next) = wc.latent_pull(kv_hub_id, 0).await?;
            anyhow::ensure!(items.len() == 1 && next == pkv1_seq, "worker pull mismatch");
            anyhow::ensure!(
                items[0].envelope.is_pkv1()
                    && items[0].envelope.n_tokens == pkv1_tokens
                    && items[0].envelope.k == pkv1_k
                    && items[0].reveal.is_some(),
                "worker PKV1 verification failed"
            );
            Ok::<usize, anyhow::Error>(items[0].raw.len())
        });
    }
    let mut workers_verified_pkv1 = 0usize;
    while let Some(res) = pkv1_pull_set.join_next().await {
        let wire_len = res??;
        assert_eq!(wire_len, pkv1_wire.len());
        workers_verified_pkv1 += 1;
    }
    assert_eq!(workers_verified_pkv1, 19);

    // Seed frontier f0
    host.advance_frontier(&f0, None, None, false, Some("seed f0"))?;

    // Cold-Start Objective Dependency-DAG VoI check BEFORE any dead-ends accumulate:
    // Even if an agent claims `expected_gain_bps = 10_000` on `toy-circuit/disconnected`,
    // `register_obligation_dag` assigns `0.0` VoI because it unlocks 0 target obligations!
    let cold_book = playbox_net::leases::LeaseBook::open(None)?;
    cold_book
        .register_obligation_dag(vec![
            ObligationNode {
                scope: "core-switching/base".into(),
                depends_on: vec![],
                is_target: false,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "core-switching/main-bridge".into(),
                depends_on: vec!["core-switching/base".into()],
                is_target: false,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "core-switching/frontier-target".into(),
                depends_on: vec!["core-switching/main-bridge".into()],
                is_target: true,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "toy-circuit/disconnected".into(),
                depends_on: vec![],
                is_target: false,
                weight_bps: 10_000,
            },
        ])
        .expect("acyclic obligation DAG");
    let cold_base_voi = cold_book.score_scope("core-switching/base", &[], 100, 1_700_000_000_000);
    let cold_toy_voi =
        cold_book.score_scope("toy-circuit/disconnected", &[], 10_000, 1_700_000_000_000);
    assert_eq!(
        cold_toy_voi["voi_score"].as_f64().unwrap(),
        0.0,
        "Cold-start DAG VoI must assign 0.0 to disconnected toy branch despite 10_000 self-reported bps"
    );
    assert!(
        cold_base_voi["voi_score"].as_f64().unwrap() >= 0.49,
        "Foundational bottleneck lemma must outrank blocked/disconnected nodes on cold start"
    );

    // Phase A: Agent 0 proves upstream foundational lemma in Lean 4 on f0 -> verified by LeanProofGate -> f1
    let c0_claim = clients[0]
        .lease_claim(
            "core-switching/base",
            Some("feat/core-base"),
            Some(&f0),
            Some(600),
            Some("prove foundational switching_base in Lean 4"),
        )
        .await?;
    let upstream_owner = c0_claim["lease"]["owner"].as_str().unwrap().to_string();

    let f1_lean = "\
theorem switching_base (a b : Nat) : (a + b) + 0 = b + a := by
  simp [Nat.add_comm]
";
    std::fs::write(repo_dir.join("Problem.lean"), f1_lean)?;
    let lean_version =
        verify_lean4_proof(&lean_bin, &repo_dir.join("Problem.lean")).expect("f1 Lean 4 proof");
    git(&repo_dir, &["add", "Problem.lean"]);
    git(&repo_dir, &["commit", "-m", "prove switching_base"]);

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

    // Phase E: Winning solver proves `main_bridge` & `frontier_target` citing `switching_base` in Lean 4!
    let f2_lean = "\
theorem switching_base (a b : Nat) : (a + b) + 0 = b + a := by
  simp [Nat.add_comm]

theorem main_bridge (a b c : Nat) : ((a + b) + 0) + c = c + (b + a) := by
  rw [switching_base a b]
  exact Nat.add_comm (b + a) c

theorem frontier_target (a b c : Nat) : ((a + b) + 0) + c + 0 = c + (b + a) := by
  simpa using main_bridge a b c
";
    std::fs::write(repo_dir.join("Problem.lean"), f2_lean)?;
    verify_lean4_proof(&lean_bin, &repo_dir.join("Problem.lean"))
        .expect("f2 Lean 4 target proof must machine-check with 0 sorry");
    git(&repo_dir, &["add", "Problem.lean"]);
    git(
        &repo_dir,
        &["commit", "-m", "prove main_bridge and frontier_target"],
    );

    // Advance frontier to f2 with `main-bridge` winning -> invalidates all 5 other active leases!
    let adv_f2 = host.advance_frontier(
        "f2-main-bridge-solved",
        Some(&winning_entry.2),
        Some("core-switching/main-bridge"),
        true,
        Some("Lean 4 frontier_target machine-checked"),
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
        "lean4_proof_gate": {
            "lean_version": lean_version,
            "sorry_stub_rejected": true,
            "switching_base_verified": true,
            "main_bridge_and_frontier_target_verified": true,
        },
        "cold_start_dag_voi": {
            "foundational_base_voi": cold_base_voi["voi_score"],
            "disconnected_toy_self_reported_10000bps_voi": cold_toy_voi["voi_score"],
        },
        "pkv1_room_broadcast": {
            "hub_id": kv_hub_id,
            "seq": pkv1_seq,
            "n_tokens": pkv1_tokens,
            "k_hub": pkv1_k,
            "wire_bytes": pkv1_wire.len(),
            "workers_verified": workers_verified_pkv1,
            "anchor_reveal_verified": true,
        },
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

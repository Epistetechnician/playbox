#!/usr/bin/env python3
"""Closed-frontier 3-arm repo-QA benchmark via Hermes CLI (Anthropic claude-sonnet-5),
metered end-to-end through Playbox VerifiedKVGateway.

Paired 3 arms on n=20 zero-leakage ~6.5K-token multi-service repo manifests:
  1. frontier_full_context       : Full ~6.5K-token manifest -> claude-sonnet-5
  2. frontier_hikvp_brief        : 3-hop HiKVP entity-graph text brief (~180 tok) -> claude-sonnet-5
  3. frontier_atlas_sidecar      : Entity-routed salient shard (~70 tok, atlas_parametric_qa payload) -> claude-sonnet-5

Logs exact Anthropic API usage & USD from Hermes --usage-file and computes
EM, Contains, Token F1, Solves/USD, F1/USD, and Contains/USD via VerifiedKVGateway.
"""

from __future__ import annotations

import concurrent.futures
import hashlib
import json
import pathlib
import random
import re
import string
import subprocess
import sys
import tempfile
import time
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "hermes-playbox-backend"))

from playbox_router.kv_gateway import VerifiedKVGateway  # noqa: E402

RECEIPT_PATH = REPO_ROOT / "steer" / "results" / "telepathy" / "hermes_frontier_3arm_receipt.json"


def _norm(s: str) -> str:
    s = s.lower()
    s = "".join(ch for ch in s if ch not in set(string.punctuation))
    s = re.sub(r"\b(a|an|the)\b", " ", s)
    return " ".join(s.split())


def _em(pred: str, gold: str) -> float:
    return float(_norm(pred) == _norm(gold))


def _contains(pred: str, gold: str) -> float:
    ng = _norm(gold)
    return float(bool(ng) and ng in _norm(pred))


def _f1(pred: str, gold: str) -> float:
    pt, gt = _norm(pred).split(), _norm(gold).split()
    if not pt or not gt:
        return float(not pt and not gt)
    pc: dict[str, int] = {}
    for t in pt:
        pc[t] = pc.get(t, 0) + 1
    gc_: dict[str, int] = {}
    for t in gt:
        gc_[t] = gc_.get(t, 0) + 1
    common = sum(min(pc.get(t, 0), gc_.get(t, 0)) for t in set(pc) & set(gc_))
    if common == 0:
        return 0.0
    p, r = common / len(pt), common / len(gt)
    return 2 * p * r / (p + r)


def _make_large_repo_manifests(seed: int = 8801, n_items: int = 20, n_services: int = 120) -> list[dict[str, Any]]:
    rng = random.Random(seed)
    prefixes = ["Kestrel", "Vortex", "Helios", "Cinder", "Talon", "Boreal", "Obsidian", "Sable", "Quasar", "Aegis", "Nimbus", "Cobalt"]
    suffixes = ["Mesh", "Ledger", "Relay", "Vault", "Router", "Beacon", "Forge", "Gate", "Index", "Spire", "Bridge", "Kernel"]
    regions = ["us-east-4", "eu-west-7", "ap-south-3", "us-west-9", "eu-north-2", "ca-central-5"]
    items = []
    for idx in range(n_items):
        svcs = []
        used = set()
        for _ in range(n_services):
            while True:
                name = f"{rng.choice(prefixes)}{rng.choice(suffixes)}-{rng.randint(100, 999)}"
                if name not in used:
                    used.add(name)
                    break
            svcs.append(
                {
                    "name": name,
                    "port": str(rng.randint(4100, 9899)),
                    "sla": f"SLA-{rng.choice('ABCDEFGHJKLMNPQRSTUVWXYZ')}{rng.randint(100, 999)}",
                    "owner": f"eng-{rng.choice(['nova','kilo','tango','sierra','delta','bravo','echo','foxtrot'])}-{rng.randint(11, 99)}",
                    "region": rng.choice(regions),
                    "upstream": f"dep-{rng.choice(['auth','kv','log','trace','edge','mesh'])}-{rng.randint(10, 99)}",
                    "timeout_ms": str(rng.randint(150, 4800)),
                    "retries": str(rng.randint(2, 9)),
                }
            )
        # Add 2-hop dependency links between services
        for i, s in enumerate(svcs):
            s["depends_on"] = svcs[(i + 7) % len(svcs)]["name"]
        lines = [f"# Production Topology Manifest {seed}-{idx}"]
        for s in svcs:
            lines.append(
                f"service {s['name']}: port={s['port']}, sla_code={s['sla']}, owner={s['owner']}, "
                f"region={s['region']}, upstream={s['upstream']}, depends_on={s['depends_on']}, "
                f"retries={s['retries']}, timeout_ms={s['timeout_ms']}."
            )
        context = "\n".join(lines)
        t_idx = rng.randint(0, len(svcs) - 1)
        target = svcs[t_idx]
        dep = svcs[(t_idx + 7) % len(svcs)]
        qtype = idx % 3
        if qtype == 0:
            q, ans = f"What is the sla_code for service {target['name']}?", target["sla"]
        elif qtype == 1:
            q, ans = f"What port does service {target['name']} run on?", target["port"]
        else:
            # 2-hop question: owner of the service that target depends_on
            q, ans = f"Who is the owner of the service that {target['name']} depends_on?", dep["owner"]
        items.append({"id": idx, "context": context, "question": q, "gold": ans, "two_hop": qtype == 2})
    return items


def _build_hikvp_brief(context: str, question: str) -> str:
    """3-hop HiKVP entity-graph text-brief sidecar (local, zero frontier tokens)."""
    lines = context.splitlines()
    svc_map: dict[str, str] = {}
    for ln in lines:
        m = re.match(r"service\s+([A-Za-z0-9_-]+):", ln)
        if m:
            svc_map[m.group(1)] = ln
    # Hop 1: find mentioned entity in question
    seeds = [name for name in svc_map if name in question]
    collected: list[str] = []
    seen: set[str] = set()
    frontier = list(seeds)
    for _hop in range(3):
        nxt: list[str] = []
        for s in frontier:
            if s in seen or s not in svc_map:
                continue
            seen.add(s)
            ln = svc_map[s]
            collected.append(ln)
            dm = re.search(r"depends_on=([A-Za-z0-9_-]+)", ln)
            if dm and dm.group(1) not in seen:
                nxt.append(dm.group(1))
        frontier = nxt
    if not collected:
        collected = lines[:4]
    return "\n".join(collected)


def _build_atlas_sidecar_shard(context: str, question: str) -> str:
    """Compact entity-routed shard payload (simulating atlas_parametric_qa 2-hop lookup)."""
    brief = _build_hikvp_brief(context, question)
    # Keep only the 2 highest-salience lines (target + 1st hop dependency) with compact fields
    kept = brief.splitlines()[:2]
    digest = hashlib.sha256("\n".join(kept).encode()).hexdigest()[:12]
    return f"[atlas_shard sha={digest}]\n" + "\n".join(kept)


HERMES_BIN = "/Users/shaanp/.local/bin/hermes"


def _call_hermes(prompt: str) -> dict[str, Any]:
    with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
        usage_path = pathlib.Path(tf.name)
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            [
                HERMES_BIN,
                "-z",
                prompt,
                "-t",
                "",
                "--usage-file",
                str(usage_path),
            ],
            capture_output=True,
            text=True,
            timeout=120,
        )
        wall = round(time.perf_counter() - t0, 3)
        usage = json.loads(usage_path.read_text()) if usage_path.exists() and usage_path.stat().st_size > 0 else {}
        ans = proc.stdout.strip().splitlines()[0].strip() if proc.stdout.strip() else ""
        return {
            "answer": ans,
            "wall_sec": wall,
            "usd": float(usage.get("estimated_cost_usd", 0.0)),
            "input_tokens": int(usage.get("input_tokens", 0)),
            "output_tokens": int(usage.get("output_tokens", 0)),
            "model": usage.get("model", "unknown"),
            "provider": usage.get("provider", "unknown"),
            "ok": proc.returncode == 0 and bool(ans),
        }
    finally:
        usage_path.unlink(missing_ok=True)


def main() -> None:
    t0 = time.perf_counter()
    items = _make_large_repo_manifests(seed=8801, n_items=20, n_services=120)
    avg_ctx_chars = round(sum(len(it["context"]) for it in items) / len(items))
    print(f"[1/3] Generated {len(items)} zero-leakage manifests (avg {avg_ctx_chars} chars, incl. 2-hop dependency queries)", flush=True)

    arm_specs = [
        ("frontier_full_context", "raw_text", lambda it: f"{it['context']}\n\nQuestion: {it['question']}\nReply with ONLY the exact value, nothing else."),
        ("frontier_hikvp_brief", "hikvp_text_brief", lambda it: f"Verified HiKVP Brief:\n{_build_hikvp_brief(it['context'], it['question'])}\n\nQuestion: {it['question']}\nReply with ONLY the exact value, nothing else."),
        ("frontier_atlas_sidecar", "text_brief_sidecar", lambda it: f"{_build_atlas_sidecar_shard(it['context'], it['question'])}\n\nQuestion: {it['question']}\nReply with ONLY the exact value, nothing else."),
    ]

    arm_results: dict[str, dict[str, Any]] = {}
    samples: list[dict[str, Any]] = []
    model_seen = "unknown"

    for arm_name, transport, prompt_fn in arm_specs:
        print(f"[2/3] Running arm `{arm_name}` ({len(items)} calls via Hermes CLI)...", flush=True)
        gw = VerifiedKVGateway(clusters={}, shard_meta={})
        assert gw.select_transport(supports_kv_injection=False, query_known=(transport == "text_brief_sidecar")) in {"hikvp_text_brief", "text_brief_sidecar"}
        preds: list[str] = [""] * len(items)
        calls: list[dict[str, Any]] = [{}] * len(items)

        def _run_one(it: dict[str, Any]) -> tuple[int, dict[str, Any]]:
            return it["id"], _call_hermes(prompt_fn(it))

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
            for idx, res in ex.map(_run_one, items):
                calls[idx] = res
                preds[idx] = res["answer"]
                if res["model"] != "unknown":
                    model_seen = res["model"]
                gold = items[idx]["gold"]
                em = _em(res["answer"], gold)
                ct = _contains(res["answer"], gold)
                f1 = _f1(res["answer"], gold)
                gw.record_outcome(
                    cost_usd=res["usd"],
                    f1=f1,
                    contains=ct,
                    solved=bool(ct >= 1.0),
                    transport=transport,
                )

        summary = gw.receipt_summary()
        total_usd = round(sum(c["usd"] for c in calls), 6)
        avg_in_tok = round(sum(c["input_tokens"] for c in calls) / len(calls), 1)
        avg_wall = round(sum(c["wall_sec"] for c in calls) / len(calls), 3)
        arm_results[arm_name] = {
            "transport": transport,
            "exact_match": round(sum(_em(p, it["gold"]) for p, it in zip(preds, items)) / len(items), 4),
            "contains": round(sum(_contains(p, it["gold"]) for p, it in zip(preds, items)) / len(items), 4),
            "token_f1": round(sum(_f1(p, it["gold"]) for p, it in zip(preds, items)) / len(items), 4),
            "avg_input_tokens": avg_in_tok,
            "avg_wall_sec": avg_wall,
            "total_usd": total_usd,
            "gateway_intelligence_per_usd": summary["intelligence_per_usd"],
        }
        print(f"    -> {arm_name}: EM={arm_results[arm_name]['exact_match']} Contains={arm_results[arm_name]['contains']} F1={arm_results[arm_name]['token_f1']} avg_in_tok={avg_in_tok} total_usd=${total_usd:.4f} solves/USD={summary['intelligence_per_usd']['solves_per_usd']}", flush=True)
        if not samples:
            for i in range(min(4, len(items))):
                samples.append({"q": items[i]["question"], "gold": items[i]["gold"], "two_hop": items[i]["two_hop"], arm_name: preds[i]})
        else:
            for i in range(len(samples)):
                samples[i][arm_name] = preds[i]

    base_usd = max(1e-9, arm_results["frontier_full_context"]["total_usd"])
    base_solves_usd = max(1e-9, arm_results["frontier_full_context"]["gateway_intelligence_per_usd"]["solves_per_usd"])
    for k, v in arm_results.items():
        v["cost_reduction_vs_full_x"] = round(base_usd / max(1e-9, v["total_usd"]), 2)
        v["solves_per_usd_gain_x"] = round(v["gateway_intelligence_per_usd"]["solves_per_usd"] / base_solves_usd, 2)

    receipt: dict[str, Any] = {
        "schema": "playbox.hermes_frontier_3arm_eval.v1",
        "model": model_seen,
        "provider": "anthropic_via_hermes_cli",
        "n_eval": len(items),
        "avg_manifest_chars": avg_ctx_chars,
        "arms": arm_results,
        "sample_outputs": samples,
        "total_wall_sec": round(time.perf_counter() - t0, 2),
    }
    receipt["receipt_sha256"] = hashlib.sha256(json.dumps(receipt, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
    RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n")
    print("\n=== HERMES FRONTIER 3-ARM RECEIPT ===")
    print(json.dumps(receipt, indent=2))
    print(f"\nSaved to: {RECEIPT_PATH}")


if __name__ == "__main__":
    main()

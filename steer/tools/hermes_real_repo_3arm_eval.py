#!/usr/bin/env python3
"""Unstructured Real-Repo Multi-File Codebase 3-Arm Eval via Hermes CLI (claude-sonnet-5),
metered end-to-end through VerifiedKVGateway.

Uses REAL source files from the playbox repository (~80KB multi-file Python codebase):
  - steer/playbox_steer/l4_echelon_hub.py
  - challenge/f3/room_gate.py
  - hermes-playbox-backend/playbox_router/kv_gateway.py

Compares 3 paired arms on 12 real implementation/contract questions:
  1. frontier_full_repo_bundle  : Full multi-file source code (~20K tok) -> claude-sonnet-5
  2. frontier_hikvp_code_graph  : Local Python AST 2-hop symbol+call graph -> claude-sonnet-5
  3. frontier_atlas_code_shard  : Compact SHA-bound top-2 AST node shard -> claude-sonnet-5
"""

from __future__ import annotations

import ast
import concurrent.futures
import hashlib
import json
import pathlib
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

HERMES_BIN = "/Users/shaanp/.local/bin/hermes"
RECEIPT_PATH = REPO_ROOT / "steer" / "results" / "telepathy" / "hermes_real_repo_3arm_receipt.json"

REPO_FILES = [
    REPO_ROOT / "steer" / "playbox_steer" / "l4_echelon_hub.py",
    REPO_ROOT / "challenge" / "f3" / "room_gate.py",
    REPO_ROOT / "hermes-playbox-backend" / "playbox_router" / "kv_gateway.py",
]

REAL_REPO_QUESTIONS: list[dict[str, str]] = [
    {"q": "In l4_echelon_hub.py, what is the default value of q_steps in _pure_gemm_polar_thin?", "gold": "6"},
    {"q": "In l4_echelon_hub.py, what is the 4-byte ASCII magic header stored in MAGIC_PKV1?", "gold": "PKV1"},
    {"q": "In l4_echelon_hub.py, what is the default value of max_token_norm in ContinualTransceiverSidecar.__init__?", "gold": "100.0"},
    {"q": "In l4_echelon_hub.py, what is the default value of lam_rel in _solve_ridge?", "gold": "1e-2"},
    {"q": "In l4_echelon_hub.py, what is the default value of delta_r in KVSpokeDecoder.add_orthogonal_bank?", "gold": "64"},
    {"q": "In l4_echelon_hub.py, what is the default value of hidden in _ResidualMLP.__init__?", "gold": "256"},
    {"q": "In room_gate.py, what is the integer value of MAX_BYTES?", "gold": "200000"},
    {"q": "In room_gate.py, what function computes the AST equivalence hash key from Python source bytes?", "gold": "ast_equivalence_key"},
    {"q": "In kv_gateway.py, what transport string does VerifiedKVGateway.select_transport return when supports_kv_injection is True?", "gold": "pkv1"},
    {"q": "In kv_gateway.py, what transport string does VerifiedKVGateway.select_transport return when supports_kv_injection is False and query_known is False?", "gold": "hikvp_text_brief"},
    {"q": "In kv_gateway.py, what transport string does VerifiedKVGateway.select_transport return when supports_kv_injection is False and query_known is True?", "gold": "text_brief_sidecar"},
    {"q": "In kv_gateway.py, what is the default value of top_clusters in VerifiedKVGateway.route?", "gold": "2"},
]


def _norm(s: str) -> str:
    s = s.lower().replace("_", "").replace(",", "")
    s = "".join(ch for ch in s if ch not in set(string.punctuation) - {".", "-"})
    return " ".join(s.split())


def _contains(pred: str, gold: str) -> float:
    p, g = _norm(pred), _norm(gold)
    if g in p:
        return 1.0
    # numeric equivalence (e.g., 0.01 vs 1e-2, 200000 vs 200_000)
    try:
        if abs(float(p.split()[0]) - float(g)) < 1e-9:
            return 1.0
    except (ValueError, IndexError):
        return 0.0
    return 0.0


def _build_ast_index(files: list[pathlib.Path]) -> list[dict[str, Any]]:
    nodes: list[dict[str, Any]] = []
    for fp in files:
        src = fp.read_text()
        lines = src.splitlines()
        tree = ast.parse(src)
        for node in ast.walk(tree):
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                seg = "\n".join(lines[node.lineno - 1 : min(node.end_lineno or node.lineno, node.lineno + 60)])
                calls = {n.func.id for n in ast.walk(node) if isinstance(n, ast.Call) and isinstance(n.func, ast.Name)}
                nodes.append({"file": fp.name, "name": node.name, "code": seg, "calls": calls})
            elif isinstance(node, ast.Assign):
                for tgt in node.targets:
                    if isinstance(tgt, ast.Name) and tgt.id.isupper():
                        seg = "\n".join(lines[max(0, node.lineno - 2) : (node.end_lineno or node.lineno) + 1])
                        nodes.append({"file": fp.name, "name": tgt.id, "code": seg, "calls": set()})
    return nodes


def _retrieve_ast_graph(index: list[dict[str, Any]], question: str, max_nodes: int = 4, expand_hops: bool = True) -> str:
    q_toks = set(re.findall(r"[A-Za-z_][A-Za-z0-9_]{2,}", question))
    scored = []
    for n in index:
        sc = 0
        if n["name"] in question:
            sc += 20
        if n["file"] in question:
            sc += 5
        for t in q_toks:
            if t in n["name"]:
                sc += 6
            elif t in n["code"]:
                sc += 1
        scored.append((sc, n))
    scored.sort(key=lambda x: x[0], reverse=True)
    picked = [n for sc, n in scored[:max_nodes] if sc > 0]
    if expand_hops and picked:
        picked_names = {n["name"] for n in picked}
        callees = set().union(*(n["calls"] for n in picked))
        for n in index:
            if n["name"] in callees and n["name"] not in picked_names:
                picked.append(n)
                picked_names.add(n["name"])
                if len(picked) >= max_nodes + 2:
                    break
    return "\n\n".join(f"# {n['file']}::{n['name']}\n{n['code']}" for n in picked)


def _call_hermes(prompt: str) -> dict[str, Any]:
    with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
        usage_path = pathlib.Path(tf.name)
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            [HERMES_BIN, "-z", prompt, "-t", "", "--usage-file", str(usage_path)],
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
        }
    finally:
        usage_path.unlink(missing_ok=True)


def main() -> None:
    t0 = time.perf_counter()
    full_bundle = "\n\n".join(f"# === FILE: {fp.name} ===\n{fp.read_text()}" for fp in REPO_FILES)
    ast_index = _build_ast_index(REPO_FILES)
    print(f"[1/3] Loaded {len(REPO_FILES)} real playbox files ({len(full_bundle)} chars, {len(ast_index)} AST nodes)", flush=True)

    arm_specs = [
        ("frontier_full_repo_bundle", "raw_text", lambda q: f"{full_bundle}\n\nQuestion: {q}\nReply with ONLY the exact value/identifier, nothing else."),
        ("frontier_hikvp_code_graph", "hikvp_text_brief", lambda q: f"Verified HiKVP AST Code Graph:\n{_retrieve_ast_graph(ast_index, q, max_nodes=3, expand_hops=True)}\n\nQuestion: {q}\nReply with ONLY the exact value/identifier, nothing else."),
        ("frontier_atlas_code_shard", "text_brief_sidecar", lambda q: (lambda s: f"[atlas_code_shard sha={hashlib.sha256(s.encode()).hexdigest()[:12]}]\n{s}\n\nQuestion: {q}\nReply with ONLY the exact value/identifier, nothing else.")(_retrieve_ast_graph(ast_index, q, max_nodes=2, expand_hops=False))),
    ]

    arm_results: dict[str, Any] = {}
    samples: list[dict[str, Any]] = []
    model_seen = "unknown"

    for arm_name, transport, prompt_fn in arm_specs:
        print(f"[2/3] Running `{arm_name}` ({len(REAL_REPO_QUESTIONS)} real codebase queries via Hermes CLI)...", flush=True)
        gw = VerifiedKVGateway(clusters={}, shard_meta={})
        preds = [""] * len(REAL_REPO_QUESTIONS)
        calls = [{}] * len(REAL_REPO_QUESTIONS)

        def _run(i_item: tuple[int, dict[str, str]]) -> tuple[int, dict[str, Any]]:
            return i_item[0], _call_hermes(prompt_fn(i_item[1]["q"]))

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
            for idx, res in ex.map(_run, enumerate(REAL_REPO_QUESTIONS)):
                calls[idx] = res
                preds[idx] = res["answer"]
                if res["model"] != "unknown":
                    model_seen = res["model"]
                ct = _contains(res["answer"], REAL_REPO_QUESTIONS[idx]["gold"])
                gw.record_outcome(cost_usd=res["usd"], f1=ct, contains=ct, solved=bool(ct >= 1.0), transport=transport)

        summary = gw.receipt_summary()
        total_usd = round(sum(c["usd"] for c in calls), 6)
        avg_in_tok = round(sum(c["input_tokens"] for c in calls) / len(calls), 1)
        arm_results[arm_name] = {
            "transport": transport,
            "accuracy": round(sum(_contains(p, q["gold"]) for p, q in zip(preds, REAL_REPO_QUESTIONS)) / len(REAL_REPO_QUESTIONS), 4),
            "avg_input_tokens": avg_in_tok,
            "avg_wall_sec": round(sum(c["wall_sec"] for c in calls) / len(calls), 3),
            "total_usd": total_usd,
            "gateway_intelligence_per_usd": summary["intelligence_per_usd"],
        }
        print(f"    -> {arm_name}: acc={arm_results[arm_name]['accuracy']} avg_in_tok={avg_in_tok} total_usd=${total_usd:.4f} solves/USD={summary['intelligence_per_usd']['solves_per_usd']}", flush=True)
        if not samples:
            for i in range(4):
                samples.append({"q": REAL_REPO_QUESTIONS[i]["q"], "gold": REAL_REPO_QUESTIONS[i]["gold"], arm_name: preds[i]})
        else:
            for i in range(4):
                samples[i][arm_name] = preds[i]

    base_usd = max(1e-9, arm_results["frontier_full_repo_bundle"]["total_usd"])
    base_solves_usd = max(1e-9, arm_results["frontier_full_repo_bundle"]["gateway_intelligence_per_usd"]["solves_per_usd"])
    for v in arm_results.values():
        v["cost_reduction_vs_full_x"] = round(base_usd / max(1e-9, v["total_usd"]), 2)
        v["solves_per_usd_gain_x"] = round(v["gateway_intelligence_per_usd"]["solves_per_usd"] / base_solves_usd, 2)

    receipt: dict[str, Any] = {
        "schema": "playbox.hermes_real_repo_3arm_eval.v1",
        "model": model_seen,
        "provider": "anthropic_via_hermes_cli",
        "repo_files": [fp.name for fp in REPO_FILES],
        "full_bundle_chars": len(full_bundle),
        "n_eval": len(REAL_REPO_QUESTIONS),
        "arms": arm_results,
        "sample_outputs": samples,
        "total_wall_sec": round(time.perf_counter() - t0, 2),
    }
    receipt["receipt_sha256"] = hashlib.sha256(json.dumps(receipt, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
    RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n")
    print("\n=== HERMES REAL-REPO 3-ARM RECEIPT ===")
    print(json.dumps(receipt, indent=2))
    print(f"\nSaved to: {RECEIPT_PATH}")


if __name__ == "__main__":
    main()

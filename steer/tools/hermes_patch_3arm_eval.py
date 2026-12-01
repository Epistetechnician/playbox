#!/usr/bin/env python3
"""End-to-End Bug-Fix Patch Generation & Test-Verification 3-Arm Eval via Hermes CLI (claude-sonnet-5),
metered by VerifiedKVGateway.

Injects 8 real functional bugs into copies of the 86KB playbox multi-file Python codebase
(`l4_echelon_hub.py`, `room_gate.py`, `kv_gateway.py`), asks `claude-sonnet-5` to emit an exact
replacement line/block fix, applies the patch in isolation, and verifies via real Python/AST
execution assertions (pass/fail!).

Compares 3 paired arms:
  1. frontier_full_repo_bundle : Full 86KB multi-file codebase (~39K tok) -> claude-sonnet-5
  2. frontier_hikvp_code_graph : AtlasCodeShard 2-hop AST call graph     -> claude-sonnet-5
  3. frontier_atlas_code_shard : AtlasCodeShard top-2 SHA-bound AST shard -> claude-sonnet-5
"""

from __future__ import annotations

import concurrent.futures
import hashlib
import json
import pathlib
import subprocess
import sys
import tempfile
import time
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "hermes-playbox-backend"))

from playbox_atlas.code_shard import AtlasCodeShard  # noqa: E402
from playbox_router.kv_gateway import VerifiedKVGateway  # noqa: E402

HERMES_BIN = "/Users/shaanp/.local/bin/hermes"
RECEIPT_PATH = REPO_ROOT / "steer" / "results" / "telepathy" / "hermes_patch_3arm_receipt.json"

REPO_FILES = [
    REPO_ROOT / "steer" / "playbox_steer" / "l4_echelon_hub.py",
    REPO_ROOT / "challenge" / "f3" / "room_gate.py",
    REPO_ROOT / "hermes-playbox-backend" / "playbox_router" / "kv_gateway.py",
]

# Each task injects a real functional bug (`orig` -> `buggy`) into one of the 3 real files,
# describes the failing test symptom, and verifies the model's generated patch by executing `check_py`.
BUG_TASKS: list[dict[str, str]] = [
    {
        "id": "kv_transport_closed_unknown",
        "file": "kv_gateway.py",
        "orig": '        return "text_brief_sidecar" if query_known else "hikvp_text_brief"',
        "buggy": '        return "hikvp_text_brief" if query_known else "text_brief_sidecar"',
        "symptom": "Test failure in VerifiedKVGateway.select_transport: when supports_kv_injection=False and query_known=False, it returned 'text_brief_sidecar' instead of 'hikvp_text_brief' (and vice versa when query_known=True).",
        "check_py": "assert ns['VerifiedKVGateway'].select_transport(supports_kv_injection=False, query_known=False) == 'hikvp_text_brief' and ns['VerifiedKVGateway'].select_transport(supports_kv_injection=False, query_known=True) == 'text_brief_sidecar'",
    },
    {
        "id": "kv_transport_open_weights",
        "file": "kv_gateway.py",
        "orig": '        if supports_kv_injection:\n            return "pkv1"',
        "buggy": '        if supports_kv_injection:\n            return "raw_text"',
        "symptom": "Test failure in VerifiedKVGateway.select_transport: when supports_kv_injection=True, it returned 'raw_text' instead of 'pkv1'.",
        "check_py": "assert ns['VerifiedKVGateway'].select_transport(supports_kv_injection=True) == 'pkv1'",
    },
    {
        "id": "kv_solves_per_usd_formula",
        "file": "kv_gateway.py",
        "orig": '                "solves_per_usd": round(self._solves_total / denom, 4),',
        "buggy": '                "solves_per_usd": round(denom / max(1, self._solves_total), 4),',
        "symptom": "Test failure in VerifiedKVGateway.receipt_summary: solves_per_usd is inverted (computing denom/solves instead of self._solves_total/denom rounded to 4 decimals).",
        "check_py": "g = ns['VerifiedKVGateway']({}, {}); g.record_outcome(cost_usd=0.05, f1=1.0, contains=1.0, solved=True); assert g.receipt_summary()['intelligence_per_usd']['solves_per_usd'] == 20.0",
    },
    {
        "id": "kv_record_outcome_cost_clamp",
        "file": "kv_gateway.py",
        "orig": "        self._cost_usd_total += max(0.0, float(cost_usd))",
        "buggy": "        self._cost_usd_total += float(cost_usd)",
        "symptom": "Test failure in VerifiedKVGateway.record_outcome: negative cost_usd values reduce _cost_usd_total instead of being clamped to 0.0 via max(0.0, float(cost_usd)).",
        "check_py": "g = ns['VerifiedKVGateway']({}, {}); g.record_outcome(cost_usd=1.0); g.record_outcome(cost_usd=-5.0); assert g.receipt_summary()['intelligence_per_usd']['total_cost_usd'] == 1.0",
    },
    {
        "id": "room_gate_max_bytes",
        "file": "room_gate.py",
        "orig": "MAX_BYTES = 200_000",
        "buggy": "MAX_BYTES = 20_000",
        "symptom": "Test failure in room_gate.py: valid 50KB candidates are rejected because MAX_BYTES is 20_000 instead of 200_000.",
        "check_py": "assert ns['MAX_BYTES'] == 200_000",
    },
    {
        "id": "room_gate_size_comparison",
        "file": "room_gate.py",
        "orig": "    if size > MAX_BYTES:",
        "buggy": "    if size >= MAX_BYTES:",
        "symptom": "Test failure in room_gate.screen: a candidate of exact size == MAX_BYTES is rejected; the check should only reject when size > MAX_BYTES.",
        "check_py": "assert 'if size > MAX_BYTES:' in patched_src and 'if size >= MAX_BYTES:' not in patched_src",
    },
    {
        "id": "pkv1_magic_header",
        "file": "l4_echelon_hub.py",
        "orig": 'MAGIC_PKV1 = b"PKV1"',
        "buggy": 'MAGIC_PKV1 = b"PKV0"',
        "symptom": "Test failure in l4_echelon_hub.py: HubKVPacket serialization fails protocol check because MAGIC_PKV1 is b'PKV0' instead of b'PKV1'.",
        "check_py": "assert 'MAGIC_PKV1 = b\"PKV1\"' in patched_src or \"MAGIC_PKV1 = b'PKV1'\" in patched_src",
    },
    {
        "id": "sidecar_default_max_norm",
        "file": "l4_echelon_hub.py",
        "orig": "    def __init__(self, hub: UniversalKVHub, max_token_norm: float = 100.0) -> None:",
        "buggy": "    def __init__(self, hub: UniversalKVHub, max_token_norm: float = 10.0) -> None:",
        "symptom": "Test failure in ContinualTransceiverSidecar.__init__: default max_token_norm is 10.0, clipping normal tokens; it must default to 100.0.",
        "check_py": "assert 'max_token_norm: float = 100.0' in patched_src",
    },
]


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
        return {
            "raw": proc.stdout.strip(),
            "wall_sec": wall,
            "usd": float(usage.get("estimated_cost_usd", 0.0)),
            "input_tokens": int(usage.get("input_tokens", 0)),
            "output_tokens": int(usage.get("output_tokens", 0)),
            "model": usage.get("model", "unknown"),
        }
    finally:
        usage_path.unlink(missing_ok=True)


def _apply_and_verify_patch(buggy_src: str, task: dict[str, str], model_output: str) -> bool:
    """Parse JSON {"old": ..., "new": ...} from model output, apply to buggy_src, and run check_py."""
    text = model_output.strip()
    if "```" in text:
        parts = text.split("```")
        for p in parts:
            p = p.strip()
            if p.startswith("json"):
                p = p[4:].strip()
            if p.startswith("{") and p.endswith("}"):
                text = p
                break
    try:
        start = text.index("{")
        end = text.rindex("}") + 1
        patch = json.loads(text[start:end])
        old_s = str(patch["old"])
        new_s = str(patch["new"])
    except (ValueError, KeyError, json.JSONDecodeError):
        return False

    if old_s not in buggy_src:
        return False
    patched_src = buggy_src.replace(old_s, new_s, 1)

    ns: dict[str, Any] = {}
    if task["file"] == "kv_gateway.py" or task["file"] == "room_gate.py":
        try:
            if task["file"] == "kv_gateway.py":
                exec(compile(patched_src, task["file"], "exec"), ns)
            elif "ns['MAX_BYTES']" in task["check_py"]:
                exec(compile(patched_src, task["file"], "exec"), ns)
        except Exception:
            return False

    try:
        exec(task["check_py"], {"ns": ns, "patched_src": patched_src})
        return True
    except AssertionError:
        return False
    except Exception:
        return False


def _make_prompt(context_block: str, task: dict[str, str]) -> str:
    return (
        f"{context_block}\n\n"
        f"Bug Report ({task['file']}): {task['symptom']}\n"
        "Return ONLY a JSON object with exact keys \"old\" (the exact buggy substring from the code above) "
        "and \"new\" (the exact fixed replacement substring). No markdown, no explanation."
    )


def main() -> None:
    t0 = time.perf_counter()
    base_sources = {fp.name: fp.read_text(encoding="utf-8") for fp in REPO_FILES}
    print(f"[1/3] Loaded {len(REPO_FILES)} real playbox files ({sum(len(v) for v in base_sources.values())} chars), {len(BUG_TASKS)} bug-fix tasks", flush=True)

    arm_names = [
        ("frontier_full_repo_bundle", "raw_text"),
        ("frontier_hikvp_code_graph", "hikvp_text_brief"),
        ("frontier_atlas_code_shard", "text_brief_sidecar"),
    ]
    arm_results: dict[str, Any] = {}
    model_seen = "unknown"

    for arm_name, transport in arm_names:
        print(f"[2/3] Running `{arm_name}` ({len(BUG_TASKS)} test-verified bug-fix tasks via Hermes CLI)...", flush=True)
        gw = VerifiedKVGateway(clusters={}, shard_meta={})
        passed_flags = [False] * len(BUG_TASKS)
        calls: list[dict[str, Any]] = [{}] * len(BUG_TASKS)

        def _run_task(i_task: tuple[int, dict[str, str]]) -> tuple[int, bool, dict[str, Any]]:
            idx, task = i_task
            buggy_sources = dict(base_sources)
            assert task["orig"] in buggy_sources[task["file"]], f"orig missing for {task['id']}"
            buggy_sources[task["file"]] = buggy_sources[task["file"]].replace(task["orig"], task["buggy"], 1)

            if arm_name == "frontier_full_repo_bundle":
                ctx = "\n\n".join(f"# === FILE: {k} ===\n{v}" for k, v in buggy_sources.items())
            else:
                with tempfile.TemporaryDirectory() as td:
                    tpaths = []
                    for fname, fsrc in buggy_sources.items():
                        tp = pathlib.Path(td) / fname
                        tp.write_text(fsrc, encoding="utf-8")
                        tpaths.append(tp)
                    shard = AtlasCodeShard.from_files(tpaths, root=pathlib.Path(td))
                    res_s = shard.retrieve(
                        f"{task['file']} {task['symptom']}",
                        max_nodes=3 if arm_name == "frontier_hikvp_code_graph" else 2,
                        expand_hops=(arm_name == "frontier_hikvp_code_graph"),
                    )
                    ctx = res_s["brief"]

            call = _call_hermes(_make_prompt(ctx, task))
            ok = _apply_and_verify_patch(buggy_sources[task["file"]], task, call["raw"])
            return idx, ok, call

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
            for idx, ok, call in ex.map(_run_task, enumerate(BUG_TASKS)):
                passed_flags[idx] = ok
                calls[idx] = call
                if call["model"] != "unknown":
                    model_seen = call["model"]
                gw.record_outcome(cost_usd=call["usd"], f1=float(ok), contains=float(ok), solved=ok, transport=transport)

        summary = gw.receipt_summary()
        total_usd = round(sum(c["usd"] for c in calls), 6)
        avg_in_tok = round(sum(c["input_tokens"] for c in calls) / len(calls), 1)
        pass_rate = round(sum(passed_flags) / len(BUG_TASKS), 4)
        arm_results[arm_name] = {
            "transport": transport,
            "tasks_passed": sum(passed_flags),
            "tasks_total": len(BUG_TASKS),
            "pass_rate": pass_rate,
            "per_task_pass": {BUG_TASKS[i]["id"]: passed_flags[i] for i in range(len(BUG_TASKS))},
            "avg_input_tokens": avg_in_tok,
            "avg_wall_sec": round(sum(c["wall_sec"] for c in calls) / len(calls), 3),
            "total_usd": total_usd,
            "gateway_intelligence_per_usd": summary["intelligence_per_usd"],
        }
        print(
            f"    -> {arm_name}: pass={sum(passed_flags)}/{len(BUG_TASKS)} ({pass_rate}) "
            f"avg_in_tok={avg_in_tok} total_usd=${total_usd:.4f} solves/USD={summary['intelligence_per_usd']['solves_per_usd']}",
            flush=True,
        )

    base_usd = max(1e-9, arm_results["frontier_full_repo_bundle"]["total_usd"])
    base_solves_usd = max(1e-9, arm_results["frontier_full_repo_bundle"]["gateway_intelligence_per_usd"]["solves_per_usd"])
    for v in arm_results.values():
        v["cost_reduction_vs_full_x"] = round(base_usd / max(1e-9, v["total_usd"]), 2)
        v["solves_per_usd_gain_x"] = round(v["gateway_intelligence_per_usd"]["solves_per_usd"] / base_solves_usd, 2)

    receipt: dict[str, Any] = {
        "schema": "playbox.hermes_patch_3arm_eval.v1",
        "model": model_seen,
        "provider": "anthropic_via_hermes_cli",
        "repo_files": [fp.name for fp in REPO_FILES],
        "n_tasks": len(BUG_TASKS),
        "arms": arm_results,
        "total_wall_sec": round(time.perf_counter() - t0, 2),
    }
    receipt["receipt_sha256"] = hashlib.sha256(json.dumps(receipt, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
    RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n")
    print("\n=== HERMES BUG-FIX PATCH 3-ARM RECEIPT ===")
    print(json.dumps(receipt, indent=2))
    print(f"\nSaved to: {RECEIPT_PATH}")


if __name__ == "__main__":
    main()

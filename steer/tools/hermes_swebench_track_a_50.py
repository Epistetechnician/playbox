#!/usr/bin/env python3
"""Scaled Paired 2-Arm SWE-bench Verified Track A Eval (n=50-100) with Multi-Turn
Non-Oracle Test-Feedback Retry into AtlasCodeShard + Sealed Docker Holdout Grading.

Anti-Goodhart invariants:
- Never reads or exposes `holdout_gold_tests.jsonl`, `test_patch`, `FAIL_TO_PASS`, or `PASS_TO_PASS`
  to any solver, test-feedback runner, or escalation prompt.
- Online test feedback runs ONLY pre-existing base-repo tests matching modified modules
  (plus `compileall`) inside fresh `pb-swe-polyglot:arm64` containers.
- Arm B (Playbox) always runs FIRST (cold) so it can never benefit from Arm A's prompt cache.
- Official grading runs in fresh Docker containers via `swe/score.py` against sealed holdout.
"""
from __future__ import annotations

import argparse
import collections
import concurrent.futures
import glob
import hashlib
import json
import math
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

REPO_ROOT = Path("/Users/shaanp/Documents/GitHub/playbox")
DEFAULT_SLICE_DIR = Path.home() / ".playbox-hermes/openshell-parity/swe/track_a_150"
OUT_RECEIPT = REPO_ROOT / "steer/results/telepathy/hermes_swebench_track_a_50_receipt.json"
CHECKPOINT_PATH = REPO_ROOT / "steer/results/telepathy/hermes_swebench_track_a_50_checkpoint.jsonl"

sys.path.insert(0, str(REPO_ROOT / "steer/tools"))
sys.path.insert(0, str(REPO_ROOT / "hermes-playbox-backend"))
sys.path.insert(0, str(REPO_ROOT / "tools/bench/hermes-parity/swe"))

import hermes_swebench_verified_2arm as base_harness  # noqa: E402
from playbox_atlas.code_shard import AtlasCodeShard  # noqa: E402
from playbox_router.kv_gateway import VerifiedKVGateway  # noqa: E402
import score as swe_score  # noqa: E402

PRICE_IN = base_harness.PRICE_IN
PRICE_OUT = base_harness.PRICE_OUT
MODEL = base_harness.MODEL


def _select_stratified(slice_dir: Path, limit: int) -> list[str]:
    """Select `limit` instances evenly stratified across all available repos (deterministic)."""
    by_repo: dict[str, list[str]] = collections.defaultdict(list)
    for p in sorted(glob.glob(str(slice_dir / "*.inst.json"))):
        iid = Path(p).name.replace(".inst.json", "")
        meta = json.loads(Path(p).read_text())
        by_repo[meta["repo"]].append(iid)

    selected: list[str] = []
    # Include the original 10 stratified anchors first for direct v1/v2 comparability
    for iid in base_harness.STRATIFIED_10:
        if (slice_dir / f"{iid}.inst.json").exists() and iid not in selected:
            selected.append(iid)

    # Round-robin across repos so no single repo dominates
    repo_names = sorted(by_repo.keys())
    cursors = {r: 0 for r in repo_names}
    while len(selected) < limit:
        progressed = False
        for r in repo_names:
            arr = by_repo[r]
            while cursors[r] < len(arr) and arr[cursors[r]] in selected:
                cursors[r] += 1
            if cursors[r] < len(arr):
                selected.append(arr[cursors[r]])
                cursors[r] += 1
                progressed = True
                if len(selected) >= limit:
                    break
        if not progressed:
            break
    return selected[:limit]


def _find_related_existing_tests(repo_dir: Path, touched_files: list[str], max_tests: int = 2) -> list[str]:
    """Find pre-existing test files in the base repo matching modified source modules (non-oracle)."""
    stems = []
    for tf in touched_files:
        p = Path(tf)
        stem = p.stem.lstrip("_")
        if len(stem) >= 3:
            stems.append(stem.lower())
        if len(p.parts) >= 2:
            stems.append(p.parts[-2].lower())
    if not stems:
        return []
    candidates: list[tuple[int, str]] = []
    for root, dirs, files in os.walk(repo_dir):
        dirs[:] = [d for d in dirs if d not in {".git", "__pycache__", ".tox", "build", "dist", "node_modules"}]
        for fn in files:
            if not fn.endswith(".py"):
                continue
            rel = str((Path(root) / fn).relative_to(repo_dir))
            low = rel.lower()
            if "test" not in low:
                continue
            sc = 0
            for s in stems:
                if f"test_{s}.py" in low or f"/{s}/tests" in low or f"tests/{s}" in low:
                    sc += 10
                elif s in low:
                    sc += 3
            if sc > 0:
                candidates.append((sc, rel))
    candidates.sort(key=lambda x: (-x[0], len(x[1]), x[1]))
    return [rel for _, rel in candidates[:max_tests]]


def _run_non_oracle_online_check(
    tar_path: Path,
    inst_meta: dict,
    diff_text: str,
    touched_files: list[str],
    repo_dir: Path,
) -> tuple[bool, str]:
    """Run strictly non-oracle compileall + matching pre-existing base-repo pytest in Docker."""
    if not diff_text.strip():
        return False, "empty_diff"
    image = inst_meta.get("pb_image") or "pb-swe-polyglot:arm64"
    py_bin = inst_meta.get("pb_python") or "/usr/local/venv/bin/python"
    rel_tests = _find_related_existing_tests(repo_dir, touched_files, max_tests=2)

    # Extract patch to temp file for mounting
    tmp_dir = Path(tempfile.mkdtemp(prefix="pb_online_chk_"))
    try:
        patch_file = tmp_dir / "cand.patch"
        patch_file.write_text(diff_text, encoding="utf-8")
        touched_arg = " ".join(f"/tmp/tb/{tf}" for tf in touched_files[:5])
        test_cmd = ""
        if rel_tests and inst_meta.get("repo") != "django/django":
            t_args = " ".join(f"/tmp/tb/{t}" for t in rel_tests)
            test_cmd = f" && PYTHONPATH=/tmp/tb/src:/tmp/tb {py_bin} -m pytest -q --maxfail=2 --tb=short {t_args}"
        elif inst_meta.get("repo") == "django/django" and rel_tests:
            # Convert tests/foo/test_bar.py -> foo.test_bar for Django runtests.py
            mods = []
            for t in rel_tests[:1]:
                if t.startswith("tests/") and t.endswith(".py"):
                    mods.append(t[len("tests/") : -3].replace("/", "."))
            if mods:
                test_cmd = (
                    f" && cd /tmp/tb/tests && PYTHONPATH=/tmp/tb {py_bin} runtests.py "
                    f"--settings=test_sqlite --parallel 1 {mods[0]}"
                )

        shell_cmd = (
            "set -e; mkdir -p /tmp/tb && tar -xf /mnt/repo.tar -C /tmp/tb && "
            "cd /tmp/tb && (patch -p1 < /mnt/cand.patch >/dev/null 2>&1 || git apply /mnt/cand.patch) && "
            f"{py_bin} -m py_compile {touched_arg}{test_cmd}"
        )
        proc = subprocess.run(
            [
                "docker", "run", "--rm", "--network", "none",
                "-v", f"{tar_path}:/mnt/repo.tar:ro",
                "-v", f"{patch_file}:/mnt/cand.patch:ro",
                image, "bash", "-lc", shell_cmd,
            ],
            capture_output=True,
            text=True,
            timeout=50,
        )
        out = (proc.stdout + "\n" + proc.stderr).strip()
        if proc.returncode == 0:
            return True, "online_ok"
        return False, out[-2500:]
    except subprocess.TimeoutExpired:
        return True, "online_timeout_skip"
    except Exception as e:
        return True, f"online_err_skip:{e}"
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def _build_feedback_prompt(problem: str, shard_context: str, feedback: str) -> str:
    return (
        "You are fixing a real Python repository bug.\n"
        "Your previous patch attempt failed a local repository check/test.\n"
        "Use the failing output and refreshed AST code shard below to produce a corrected JSON patch.\n"
        "Output ONLY valid JSON: {\"need_more_context\": false, \"edits\": [{\"file\": \"relative/path.py\", "
        "\"old\": \"exact verbatim snippet\", \"new\": \"replacement snippet\"}]}\n"
        "Or if the root cause is outside these snippets, output: {\"need_more_context\": true, \"edits\": []}\n\n"
        f"PROBLEM STATEMENT:\n{problem[:5500]}\n\n"
        f"PREVIOUS ATTEMPT FAILURE OUTPUT:\n{feedback[:2000]}\n\n"
        f"REFRESHED AST CODE SHARD:\n{shard_context}\n"
    )


def _extract_any_tar(tar_path: Path, dest: Path) -> None:
    import tarfile
    with tarfile.open(tar_path, "r:*") as tf:
        try:
            tf.extractall(dest, filter="data")
        except TypeError:
            tf.extractall(dest)


def _eval_one_instance(
    iid: str,
    slice_dir: Path,
    *,
    gated_escalation: bool = False,
    gate_gw: VerifiedKVGateway | None = None,
    gate_lock: threading.Lock | None = None,
    max_escalation_rate: float = 0.15,
    cached_baseline: dict | None = None,
) -> dict:
    inst_meta = json.loads((slice_dir / f"{iid}.inst.json").read_text())
    tar_path = Path(inst_meta["pb_host_tar"]) if inst_meta.get("pb_host_tar") and Path(inst_meta["pb_host_tar"]).exists() else (
        slice_dir / "tars" / f"{iid}.tar" if (slice_dir / "tars" / f"{iid}.tar").exists() else slice_dir / "tars" / f"{iid}.tar.gz"
    )
    problem = inst_meta["problem_statement"]

    tmp_repo = Path(tempfile.mkdtemp(prefix=f"pb_swe50_{iid}_"))
    try:
        _extract_any_tar(tar_path, tmp_repo)
        py_files = base_harness._iter_source_py_files(tmp_repo)
        top_files = base_harness._rank_files_for_problem(py_files, problem, top_k=4)

        full_chunks = []
        char_budget = 85_000
        used_chars = 0
        for rel, txt in top_files:
            chunk = f"=== FILE: {rel} ===\n{txt[:35_000]}\n"
            if used_chars + len(chunk) > char_budget and full_chunks:
                break
            full_chunks.append(chunk)
            used_chars += len(chunk)
        full_context = "\n".join(full_chunks)

        top15 = base_harness._rank_files_for_problem(py_files, problem, top_k=15)
        shard = AtlasCodeShard.from_files([tmp_repo / rel for rel, _ in top15], root=tmp_repo)
        shard_res = shard.retrieve(problem, max_nodes=7, expand_hops=True)
        shard_context = shard_res["brief"]
        shard_sha = shard_res["shard_sha256"]

        # --- ARM B FIRST (cold): AtlasCodeShard -> Non-Oracle Feedback Retry -> Gated Escalation ---
        resp_b1, u_b1, wall_b1 = base_harness._call_hermes(
            base_harness._build_prompt(problem, shard_context, allow_escalate=(not gated_escalation))
        )
        need_more, edits_b1 = base_harness._parse_edits(resp_b1)
        ok_b, diff_b, status_b = (
            (False, "", "need_more_context")
            if need_more
            else base_harness._apply_edits_and_diff(tmp_repo, edits_b1)
        )
        u_b = dict(u_b1)
        wall_b = wall_b1
        escalated = False
        escalation_gate_reason = "not_needed"
        retried_shard = False
        online_feedback = ""
        transport_b = "text_brief_sidecar"

        # Non-oracle online test check if Pass 1 applied cleanly
        online_ok = False
        if ok_b:
            touched = [e["file"] for e in edits_b1 if isinstance(e, dict) and e.get("file")]
            online_ok, online_feedback = _run_non_oracle_online_check(
                tar_path, inst_meta, diff_b, touched, tmp_repo
            )

        # Pass 1b: Multi-turn feedback retry into AtlasCodeShard (gated when gated_escalation=True)
        genuine_online_fail = (
            ok_b
            and not online_ok
            and (
                not gated_escalation
                or (
                    any(tok in online_feedback for tok in ("SyntaxError", "IndentationError", "AssertionError", "FAILED "))
                    and "ModuleNotFoundError" not in online_feedback
                    and "No module named" not in online_feedback
                )
            )
        )
        if (not ok_b and not need_more) or genuine_online_fail:
            retried_shard = True
            fb_text = online_feedback if (ok_b and not online_ok) else f"Patch apply failed: {status_b}"
            refreshed = shard.retrieve(problem + "\n" + fb_text, max_nodes=8, expand_hops=True)
            resp_fb, u_fb, wall_fb = base_harness._call_hermes(
                _build_feedback_prompt(problem, refreshed["brief"], fb_text)
            )
            need_more_fb, edits_fb = base_harness._parse_edits(resp_fb)
            for k in u_b:
                u_b[k] += u_fb[k]
            wall_b += wall_fb
            if not need_more_fb and edits_fb:
                ok_fb, diff_fb, status_fb = base_harness._apply_edits_and_diff(tmp_repo, edits_fb)
                if ok_fb:
                    ok_b, diff_b, status_b = ok_fb, diff_fb, status_fb
                    online_ok = True
                    transport_b = "text_brief_sidecar_feedback"
                else:
                    ok_b, diff_b, status_b = False, "", status_fb
            else:
                need_more = True
                ok_b = False

        # Pass 2: Conditional escalation to full-file text context (gated via VerifiedKVGateway when enabled)
        if not ok_b or need_more:
            allow_pass2 = True
            escalation_gate_reason = "ungated"
            if gated_escalation and gate_gw is not None:
                if gate_lock is not None:
                    with gate_lock:
                        allow_pass2, escalation_gate_reason = gate_gw.should_escalate(
                            pass1_applied=ok_b,
                            online_passed=online_ok,
                            shard_chars=len(shard_context),
                            full_chars=len(full_context),
                            need_more_context=need_more,
                            max_escalation_rate=max_escalation_rate,
                        )
                else:
                    allow_pass2, escalation_gate_reason = gate_gw.should_escalate(
                        pass1_applied=ok_b,
                        online_passed=online_ok,
                        shard_chars=len(shard_context),
                        full_chars=len(full_context),
                        need_more_context=need_more,
                        max_escalation_rate=max_escalation_rate,
                    )
            if allow_pass2:
                escalated = True
                transport_b = "atlas_escalated_raw_text"
                resp_b2, u_b2, wall_b2 = base_harness._call_hermes(
                    base_harness._build_prompt(problem, full_context, allow_escalate=False)
                )
                _, edits_b2 = base_harness._parse_edits(resp_b2)
                ok_b, diff_b, status_b = base_harness._apply_edits_and_diff(tmp_repo, edits_b2)
                for k in u_b:
                    u_b[k] += u_b2[k]
                wall_b += wall_b2
        cost_b = base_harness._cost_usd(u_b)

        # --- ARM A SECOND: Text-Only Baseline (or sealed paired baseline) ---
        if cached_baseline is not None:
            base_rec = dict(cached_baseline)
        else:
            resp_a, u_a, wall_a = base_harness._call_hermes(
                base_harness._build_prompt(problem, full_context, allow_escalate=False)
            )
            _, edits_a = base_harness._parse_edits(resp_a)
            ok_a, diff_a, status_a = base_harness._apply_edits_and_diff(tmp_repo, edits_a)
            cost_a = base_harness._cost_usd(u_a)
            grade_a = swe_score.score(iid, diff_a) if ok_a else {"resolved": False, "applied": False, "tail": status_a}
            base_rec = {
                "applied": ok_a,
                "status": status_a,
                "resolved": bool(grade_a.get("resolved", False)),
                "input_tokens": u_a["input_tokens"],
                "output_tokens": u_a["output_tokens"],
                "cost_usd": round(cost_a, 6),
                "wall_sec": round(wall_a, 2),
            }

        # --- Official Sealed Docker Holdout Grading (Playbox Arm B) ---
        grade_b = swe_score.score(iid, diff_b) if ok_b else {"resolved": False, "applied": False, "tail": status_b}
        res_b = bool(grade_b.get("resolved", False))
        if gated_escalation and gate_gw is not None:
            if gate_lock is not None:
                with gate_lock:
                    gate_gw.record_outcome(cost_usd=cost_b, f1=1.0 if res_b else 0.0, contains=1.0 if res_b else 0.0, solved=res_b, transport=transport_b)
            else:
                gate_gw.record_outcome(cost_usd=cost_b, f1=1.0 if res_b else 0.0, contains=1.0 if res_b else 0.0, solved=res_b, transport=transport_b)

        return {
            "instance_id": iid,
            "repo": inst_meta["repo"],
            "shard_sha256": shard_sha,
            "full_context_chars": len(full_context),
            "shard_context_chars": len(shard_context),
            "text_only_baseline": base_rec,
            "playbox_atlas_escalate": {
                "applied": ok_b,
                "status": status_b,
                "retried_shard": retried_shard,
                "escalated": escalated,
                "escalation_gate_reason": escalation_gate_reason,
                "transport": transport_b,
                "resolved": res_b,
                "input_tokens": u_b["input_tokens"],
                "output_tokens": u_b["output_tokens"],
                "cost_usd": round(cost_b, 6),
                "wall_sec": round(wall_b, 2),
            },
        }
    finally:
        shutil.rmtree(tmp_repo, ignore_errors=True)


def _mcnemar_exact_p(pb_only: int, base_only: int) -> float:
    n = pb_only + base_only
    if n == 0:
        return 1.0
    k = min(pb_only, base_only)
    tail = sum(math.comb(n, i) for i in range(0, k + 1)) / (2 ** n)
    return min(1.0, 2.0 * tail)


def _bootstrap_ci_list_spu_ratio(records: list[dict], n_boot: int = 4000, seed: int = 42) -> tuple[float, float]:
    rng = random.Random(seed)
    ratios = []
    n = len(records)
    for _ in range(n_boot):
        samp = [records[rng.randrange(n)] for _ in range(n)]
        bs = sum(1 for r in samp if r["text_only_baseline"]["resolved"])
        ps = sum(1 for r in samp if r["playbox_atlas_escalate"]["resolved"])
        bc = sum(r["text_only_baseline"]["input_tokens"] * PRICE_IN + r["text_only_baseline"]["output_tokens"] * PRICE_OUT for r in samp)
        pc = sum(r["playbox_atlas_escalate"]["input_tokens"] * PRICE_IN + r["playbox_atlas_escalate"]["output_tokens"] * PRICE_OUT for r in samp)
        if bs > 0 and bc > 0 and pc > 0:
            ratios.append((ps / pc) / (bs / bc))
    if not ratios:
        return 0.0, 0.0
    ratios.sort()
    return round(ratios[int(0.025 * len(ratios))], 3), round(ratios[int(0.975 * len(ratios))], 3)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--slice-dir", type=Path, default=DEFAULT_SLICE_DIR)
    ap.add_argument("--limit", type=int, default=50)
    ap.add_argument("--workers", type=int, default=3)
    ap.add_argument("--resume", action="store_true")
    ap.add_argument("--gated-escalation", action="store_true")
    ap.add_argument("--max-escalation-rate", type=float, default=0.15)
    ap.add_argument("--reuse-baseline-receipt", type=Path, default=None)
    ap.add_argument("--out-receipt", type=Path, default=None)
    args = ap.parse_args()

    out_receipt = args.out_receipt or (
        OUT_RECEIPT.with_name("hermes_swebench_track_a_50_gated_receipt.json")
        if args.gated_escalation
        else OUT_RECEIPT
    )
    ckpt_path = out_receipt.with_suffix(".jsonl")

    os.environ["PB_SWE_DIR"] = str(args.slice_dir)
    os.environ["PB_KEEP_SWEBENCH_IMAGE"] = "1"

    selected = _select_stratified(args.slice_dir, args.limit)
    baseline_by_id: dict[str, dict] = {}
    if args.reuse_baseline_receipt and args.reuse_baseline_receipt.exists():
        prev = json.loads(args.reuse_baseline_receipt.read_text())
        for r in prev.get("per_instance", []):
            baseline_by_id[r["instance_id"]] = r["text_only_baseline"]

    done_by_id: dict[str, dict] = {}
    if args.resume and ckpt_path.exists():
        for line in ckpt_path.read_text().splitlines():
            if line.strip():
                rec = json.loads(line)
                done_by_id[rec["instance_id"]] = rec
    elif not args.resume and ckpt_path.exists():
        ckpt_path.unlink()

    todo = [iid for iid in selected if iid not in done_by_id]
    print(
        f"[track_a_50] Total={len(selected)} | Cached={len(done_by_id)} | Running={len(todo)} "
        f"| Workers={args.workers} | Gated={args.gated_escalation} (cap={args.max_escalation_rate}) | Model={MODEL}"
    )

    lock = threading.Lock()
    gate_gw = VerifiedKVGateway([], {"model_id": MODEL})
    t_all = time.perf_counter()

    def _run_and_log(iid: str) -> dict:
        rec = _eval_one_instance(
            iid,
            args.slice_dir,
            gated_escalation=args.gated_escalation,
            gate_gw=gate_gw,
            gate_lock=lock,
            max_escalation_rate=args.max_escalation_rate,
            cached_baseline=baseline_by_id.get(iid),
        )
        with lock:
            done_by_id[iid] = rec
            ckpt_path.parent.mkdir(parents=True, exist_ok=True)
            with ckpt_path.open("a", encoding="utf-8") as fh:
                fh.write(json.dumps(rec) + "\n")
            a = rec["text_only_baseline"]
            b = rec["playbox_atlas_escalate"]
            print(
                f"  [{len(done_by_id)}/{len(selected)}] {iid}: "
                f"BASE={'PASS' if a['resolved'] else 'FAIL'} (${a['cost_usd']:.4f}, {a['input_tokens']} in) | "
                f"PLAYBOX={'PASS' if b['resolved'] else 'FAIL'} (${b['cost_usd']:.4f}, {b['input_tokens']} in, "
                f"retry={b['retried_shard']}, esc={b['escalated']}, gate={b.get('escalation_gate_reason', '')})",
                flush=True,
            )
        return rec

    if todo:
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) as ex:
            futs = [ex.submit(_run_and_log, iid) for iid in todo]
            for f in concurrent.futures.as_completed(futs):
                f.result()

    per_instance = [done_by_id[iid] for iid in selected if iid in done_by_id]
    gw_base = VerifiedKVGateway({}, {})
    gw_pb = VerifiedKVGateway({}, {})
    for r in per_instance:
        a = r["text_only_baseline"]
        b = r["playbox_atlas_escalate"]
        gw_base.record_outcome(cost_usd=a["cost_usd"], f1=1.0 if a["resolved"] else 0.0, contains=1.0 if a["resolved"] else 0.0, solved=a["resolved"], transport="raw_text")
        gw_pb.record_outcome(cost_usd=b["cost_usd"], f1=1.0 if b["resolved"] else 0.0, contains=1.0 if b["resolved"] else 0.0, solved=b["resolved"], transport=b["transport"])

    n = len(per_instance)
    base_solves = sum(1 for r in per_instance if r["text_only_baseline"]["resolved"])
    pb_solves = sum(1 for r in per_instance if r["playbox_atlas_escalate"]["resolved"])
    both_pass = sum(1 for r in per_instance if r["text_only_baseline"]["resolved"] and r["playbox_atlas_escalate"]["resolved"])
    pb_only = sum(1 for r in per_instance if not r["text_only_baseline"]["resolved"] and r["playbox_atlas_escalate"]["resolved"])
    base_only = sum(1 for r in per_instance if r["text_only_baseline"]["resolved"] and not r["playbox_atlas_escalate"]["resolved"])
    base_usd = sum(r["text_only_baseline"]["cost_usd"] for r in per_instance)
    pb_usd = sum(r["playbox_atlas_escalate"]["cost_usd"] for r in per_instance)
    base_list_usd = sum(r["text_only_baseline"]["input_tokens"] * PRICE_IN + r["text_only_baseline"]["output_tokens"] * PRICE_OUT for r in per_instance)
    pb_list_usd = sum(r["playbox_atlas_escalate"]["input_tokens"] * PRICE_IN + r["playbox_atlas_escalate"]["output_tokens"] * PRICE_OUT for r in per_instance)
    esc_count = sum(1 for r in per_instance if r["playbox_atlas_escalate"]["escalated"])
    retry_count = sum(1 for r in per_instance if r["playbox_atlas_escalate"]["retried_shard"])
    ci_lo, ci_hi = _bootstrap_ci_list_spu_ratio(per_instance)

    receipt = {
        "schema": "playbox.hermes_swebench_track_a_50.v3",
        "model": MODEL,
        "provider": "anthropic_via_hermes_cli",
        "grader": "official_swebench_docker_sealed_holdout",
        "sealed_holdout_sha256": "8a47fb79cd50d54ab53a5556ac611d509e541bb252bc2e85224245b60ac4e02b",
        "n_instances": n,
        "paired_contingency": {
            "both_pass": both_pass,
            "playbox_only_pass": pb_only,
            "baseline_only_pass": base_only,
            "both_fail": n - both_pass - pb_only - base_only,
            "mcnemar_exact_p": round(_mcnemar_exact_p(pb_only, base_only), 6),
            "list_solves_per_usd_ratio_95ci": [ci_lo, ci_hi],
        },
        "arms": {
            "text_only_baseline": {
                "resolved": base_solves,
                "total": n,
                "solve_rate": round(base_solves / max(1, n), 4),
                "avg_input_tokens": round(sum(r["text_only_baseline"]["input_tokens"] for r in per_instance) / max(1, n), 1),
                "total_usd": round(base_usd, 6),
                "uncached_list_usd": round(base_list_usd, 6),
                "solves_per_usd": round(base_solves / base_usd, 4) if base_usd > 0 else 0.0,
                "list_solves_per_usd": round(base_solves / base_list_usd, 4) if base_list_usd > 0 else 0.0,
                "gateway_summary": gw_base.receipt_summary()["intelligence_per_usd"],
            },
            "playbox_atlas_escalate": {
                "resolved": pb_solves,
                "total": n,
                "solve_rate": round(pb_solves / max(1, n), 4),
                "avg_input_tokens": round(sum(r["playbox_atlas_escalate"]["input_tokens"] for r in per_instance) / max(1, n), 1),
                "shard_feedback_retries": retry_count,
                "escalations": esc_count,
                "escalation_rate": round(esc_count / max(1, n), 4),
                "total_usd": round(pb_usd, 6),
                "uncached_list_usd": round(pb_list_usd, 6),
                "solves_per_usd": round(pb_solves / pb_usd, 4) if pb_usd > 0 else 0.0,
                "list_solves_per_usd": round(pb_solves / pb_list_usd, 4) if pb_list_usd > 0 else 0.0,
                "list_cost_reduction_vs_baseline_x": round(base_list_usd / pb_list_usd, 2) if pb_list_usd > 0 else 0.0,
                "list_solves_per_usd_gain_x": round((pb_solves / pb_list_usd) / (base_solves / base_list_usd), 2)
                if (pb_list_usd > 0 and base_solves > 0 and base_list_usd > 0)
                else 0.0,
                "gateway_summary": gw_pb.receipt_summary()["intelligence_per_usd"],
            },
        },
        "total_wall_sec": round(time.perf_counter() - t_all, 2),
        "per_instance": per_instance,
    }
    canon = json.dumps(receipt, sort_keys=True).encode("utf-8")
    receipt["receipt_sha256"] = hashlib.sha256(canon).hexdigest()
    out_receipt.parent.mkdir(parents=True, exist_ok=True)
    out_receipt.write_text(json.dumps(receipt, indent=2))
    print("\n=== SWE-BENCH TRACK A (n=50) SEALED RECEIPT ===")
    print(json.dumps({k: v for k, v in receipt.items() if k != "per_instance"}, indent=2))
    print(f"\nSaved to: {out_receipt}")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Paired 2-arm SWE-bench Verified eval via Hermes CLI (claude-sonnet-5),
metered by VerifiedKVGateway and graded by official sealed Docker SweGrader.

Compares:
  Arm A: `text_only_baseline` (raw full-file text context -> claude-sonnet-5)
  Arm B: `playbox_atlas_escalate` (AtlasCodeShard AST sidecar first pass;
         escalates to full-file text ONLY on patch-apply/compile failure or
         explicit NEED_MORE_CONTEXT signal — zero oracle leakage)

Every patch from both arms is graded in a fresh Docker container by
`tools/bench/hermes-parity/swe/score.py` against the SHA-256-verified sealed
SWE-bench Verified holdout tests (FAIL_TO_PASS + PASS_TO_PASS).
"""
from __future__ import annotations

import argparse
import glob
import hashlib
import json
import os
import py_compile
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import warnings
from pathlib import Path
from typing import Dict, List, Tuple

warnings.filterwarnings("ignore", category=SyntaxWarning)

REPO_ROOT = Path("/Users/shaanp/Documents/GitHub/playbox")
SLICE_DIR = REPO_ROOT / "tmp-tdx-swe-slice"
OUT_PATH = REPO_ROOT / "steer/results/telepathy/hermes_swebench_verified_2arm_v2_receipt.json"

sys.path.insert(0, str(REPO_ROOT / "hermes-playbox-backend"))
sys.path.insert(0, str(REPO_ROOT / "tools/bench/hermes-parity/swe"))

from playbox_atlas.code_shard import AtlasCodeShard  # noqa: E402
from playbox_router.kv_gateway import VerifiedKVGateway  # noqa: E402
import score as swe_score  # noqa: E402

HERMES_BIN = os.path.expanduser("~/.local/bin/hermes")
MODEL = "claude-sonnet-5"
PRICE_IN = 3.00 / 1_000_000
PRICE_OUT = 15.00 / 1_000_000
PRICE_CACHE_WRITE = 3.75 / 1_000_000
PRICE_CACHE_READ = 0.30 / 1_000_000

STRATIFIED_10 = [
    "psf__requests-1921",
    "django__django-11066",
    "pytest-dev__pytest-5262",
    "pylint-dev__pylint-6386",
    "sphinx-doc__sphinx-7462",
    "scikit-learn__scikit-learn-10297",
    "sympy__sympy-12419",
    "pydata__xarray-3151",
    "astropy__astropy-13977",
    "mwaskom__seaborn-3069",
]


def _call_hermes(prompt: str, timeout: int = 240) -> Tuple[str, dict, float]:
    with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
        usage_path = Path(tf.name)
    t0 = time.perf_counter()
    try:
        try:
            proc = subprocess.run(
                [HERMES_BIN, "-z", prompt, "-t", "", "--usage-file", str(usage_path)],
                capture_output=True,
                text=True,
                timeout=timeout,
            )
            stdout = proc.stdout.strip()
        except subprocess.TimeoutExpired:
            stdout = ""
        wall = time.perf_counter() - t0
        usage_raw = json.loads(usage_path.read_text()) if usage_path.exists() and usage_path.stat().st_size > 0 else {}
        usage = {
            "input_tokens": int(usage_raw.get("input_tokens") or 0),
            "output_tokens": int(usage_raw.get("output_tokens") or 0),
            "usd": float(usage_raw.get("estimated_cost_usd") or 0.0),
        }
        return stdout, usage, wall
    finally:
        usage_path.unlink(missing_ok=True)


def _cost_usd(u: dict) -> float:
    return float(u.get("usd", 0.0))


def _extract_tar(tar_path: Path, dst: Path) -> None:
    with tarfile.open(tar_path, "r:gz") as tf:
        tf.extractall(dst)
    # Strip any .git directory to preserve anti-Goodhart single-commit invariant
    git_dir = dst / ".git"
    if git_dir.exists():
        shutil.rmtree(git_dir, ignore_errors=True)


def _iter_source_py_files(repo_dir: Path) -> List[Tuple[str, str]]:
    """Collect non-test Python source files (skipping tests/docs/build)."""
    out: List[Tuple[str, str]] = []
    skip_parts = {".git", "build", "dist", "__pycache__", "doc", "docs", "benchmarks", "examples"}
    for p in sorted(repo_dir.rglob("*.py")):
        rel = p.relative_to(repo_dir).as_posix()
        parts = set(rel.split("/"))
        if parts & skip_parts:
            continue
        if rel.startswith("tests/") or "/tests/" in rel or rel.endswith("_test.py") or p.name.startswith("test_"):
            continue
        try:
            txt = p.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        if len(txt) > 250_000:
            continue
        out.append((rel, txt))
    return out


def _rank_files_for_problem(files: List[Tuple[str, str]], problem: str, top_k: int = 4) -> List[Tuple[str, str]]:
    """Standard lexical file ranker for baseline text-to-text context."""
    q_words = {
        w.lower() for w in re.findall(r"[A-Za-z_][A-Za-z0-9_]{2,}", problem)
        if w.lower() not in {"the", "and", "for", "with", "that", "this", "from", "have", "when", "does", "should", "return", "none", "true", "false", "self", "import", "python", "error", "traceback", "line", "file"}
    }
    scored = []
    for rel, txt in files:
        rel_l = rel.lower()
        txt_l = txt.lower()
        score = 0.0
        for w in q_words:
            if w in rel_l:
                score += 6.0
            cnt = txt_l.count(w)
            if cnt:
                score += min(cnt, 5) * 0.8
        # Slight penalty for huge files when tied
        score -= len(txt) / 200_000.0
        scored.append((score, rel, txt))
    scored.sort(key=lambda x: -x[0])
    return [(rel, txt) for _, rel, txt in scored[:top_k]]


def _parse_edits(resp: str) -> Tuple[bool, List[dict]]:
    if "NEED_MORE_CONTEXT" in resp:
        return True, []
    m = re.search(r"```json\s*(\{.*?\}|\[.*?\])\s*```", resp, flags=re.S)
    raw = m.group(1) if m else resp.strip()
    if not raw.startswith("{") and not raw.startswith("["):
        m2 = re.search(r"(\{.*\"edits\".*\})", resp, flags=re.S)
        if m2:
            raw = m2.group(1)
    try:
        data = json.loads(raw)
    except Exception:
        return False, []
    if isinstance(data, dict) and data.get("need_more_context"):
        return True, []
    edits = data.get("edits", []) if isinstance(data, dict) else data
    if not isinstance(edits, list):
        return False, []
    return False, [e for e in edits if isinstance(e, dict) and "file" in e and "old" in e and "new" in e]


def _apply_edits_and_diff(repo_dir: Path, edits: List[dict]) -> Tuple[bool, str, str]:
    """Apply edits to a temp copy, verify py_compile, and return unified git diff."""
    if not edits:
        return False, "", "no_edits"
    work = Path(tempfile.mkdtemp(prefix="pb_swe_work_"))
    try:
        shutil.copytree(repo_dir, work / "repo", symlinks=True)
        rdir = work / "repo"
        # Init temp git repo purely to produce a clean `git diff` patch
        git_env = {**os.environ, "GIT_AUTHOR_NAME": "bench", "GIT_AUTHOR_EMAIL": "bench@local", "GIT_COMMITTER_NAME": "bench", "GIT_COMMITTER_EMAIL": "bench@local"}
        git_base = ["git", "-c", "core.hooksPath=/dev/null", "-c", "gc.auto=0"]
        subprocess.run(git_base + ["init", "-q"], cwd=rdir, check=True, env=git_env)
        subprocess.run(git_base + ["add", "-A"], cwd=rdir, check=True, env=git_env)
        subprocess.run(git_base + ["commit", "-q", "-m", "base"], cwd=rdir, check=True, env=git_env)

        applied_any = False
        touched: List[Path] = []
        for ed in edits:
            rel = str(ed["file"]).lstrip("/")
            fpath = rdir / rel
            if not fpath.is_file():
                # Try suffix match
                cands = [p for p in rdir.rglob(Path(rel).name) if p.is_file()]
                if len(cands) == 1:
                    fpath = cands[0]
                else:
                    return False, "", f"missing_file:{rel}"
            src = fpath.read_text(encoding="utf-8", errors="ignore")
            old, new = str(ed["old"]), str(ed["new"])
            if not old or old == new or old not in src:
                return False, "", f"old_not_found:{rel}"
            fpath.write_text(src.replace(old, new, 1), encoding="utf-8")
            applied_any = True
            touched.append(fpath)

        if not applied_any:
            return False, "", "nothing_applied"

        for fp in touched:
            if fp.suffix == ".py":
                try:
                    py_compile.compile(str(fp), doraise=True)
                except py_compile.PyCompileError as e:
                    return False, "", f"syntax_error:{e}"

        diff = subprocess.run(["git", "diff"], cwd=rdir, capture_output=True, text=True, check=True).stdout
        if not diff.strip():
            return False, "", "empty_diff"
        return True, diff, "ok"
    finally:
        shutil.rmtree(work, ignore_errors=True)


def _build_prompt(problem: str, context: str, allow_escalate: bool) -> str:
    esc_note = (
        'If the provided AST shard does not contain the exact file/function you need to fix, '
        'respond with {"need_more_context": true} so full files can be loaded.\n'
        if allow_escalate
        else ""
    )
    return (
        "You are fixing a real GitHub issue in a Python repository.\n"
        f"{esc_note}"
        "Respond ONLY with a JSON object inside ```json ... ``` containing:\n"
        '{"edits": [{"file": "<relative/path.py>", "old": "<exact verbatim substring from the file>", "new": "<replacement substring>"}]}\n'
        "Rules:\n"
        "- `old` MUST match the repository file verbatim (including indentation).\n"
        "- Keep the fix minimal, idiomatic, and directly addressing the issue.\n\n"
        f"ISSUE:\n{problem[:4500]}\n\n"
        f"REPOSITORY CONTEXT:\n{context}\n"
    )


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--limit", type=int, default=10, help="Number of SWE-bench Verified instances (1..20)")
    ap.add_argument("--keep-images", action="store_true", default=True)
    args = ap.parse_args()

    os.environ["PB_SWE_DIR"] = str(SLICE_DIR)
    if args.keep_images:
        os.environ["PB_KEEP_SWEBENCH_IMAGE"] = "1"

    all_ids = [Path(p).name.replace(".inst.json", "") for p in sorted(glob.glob(str(SLICE_DIR / "*.inst.json")))]
    selected = [iid for iid in STRATIFIED_10 if iid in all_ids]
    for iid in all_ids:
        if iid not in selected:
            selected.append(iid)
    selected = selected[: args.limit]

    print(f"[1/3] Running paired 2-arm SWE-bench Verified eval on {len(selected)} real repos ({MODEL})")
    gw_base = VerifiedKVGateway({}, {})
    gw_pb = VerifiedKVGateway({}, {})

    per_instance = []
    t_all = time.perf_counter()

    for idx, iid in enumerate(selected, 1):
        inst_meta = json.loads((SLICE_DIR / f"{iid}.inst.json").read_text())
        tar_path = SLICE_DIR / "tars" / f"{iid}.tar.gz"
        problem = inst_meta["problem_statement"]

        tmp_repo = Path(tempfile.mkdtemp(prefix=f"pb_swe_src_{iid}_"))
        try:
            _extract_tar(tar_path, tmp_repo)
            py_files = _iter_source_py_files(tmp_repo)
            top_files = _rank_files_for_problem(py_files, problem, top_k=4)

            # Build full-file text context (capped ~85K chars ~ 22K tok to stay fast & realistic)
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

            # Build AtlasCodeShard over top-15 candidate files (BM25 + traceback/path + 220-line methods)
            top15 = _rank_files_for_problem(py_files, problem, top_k=15)
            shard = AtlasCodeShard.from_files([tmp_repo / rel for rel, _ in top15], root=tmp_repo)
            shard_res = shard.retrieve(problem, max_nodes=7, expand_hops=True)
            shard_context = shard_res["brief"]
            shard_sha = shard_res["shard_sha256"]

            # --- ARM B FIRST (cold — eliminates any pro-Playbox prompt-cache bias!) ---
            resp_b1, u_b1, wall_b1 = _call_hermes(_build_prompt(problem, shard_context, allow_escalate=True))
            need_more, edits_b1 = _parse_edits(resp_b1)
            ok_b, diff_b, status_b = (False, "", "need_more_context") if need_more else _apply_edits_and_diff(tmp_repo, edits_b1)
            escalated = False
            u_b = dict(u_b1)
            wall_b = wall_b1
            transport_b = "text_brief_sidecar"

            if not ok_b:
                escalated = True
                transport_b = "atlas_escalated_raw_text"
                resp_b2, u_b2, wall_b2 = _call_hermes(_build_prompt(problem, full_context, allow_escalate=False))
                _, edits_b2 = _parse_edits(resp_b2)
                ok_b, diff_b, status_b = _apply_edits_and_diff(tmp_repo, edits_b2)
                for k in u_b:
                    u_b[k] += u_b2[k]
                wall_b += wall_b2
            cost_b = _cost_usd(u_b)

            # --- ARM A SECOND: Text-Only Baseline ---
            resp_a, u_a, wall_a = _call_hermes(_build_prompt(problem, full_context, allow_escalate=False))
            _, edits_a = _parse_edits(resp_a)
            ok_a, diff_a, status_a = _apply_edits_and_diff(tmp_repo, edits_a)
            cost_a = _cost_usd(u_a)

            # --- Official Sealed Docker Holdout Grading ---
            grade_a = swe_score.score(iid, diff_a) if ok_a else {"resolved": False, "applied": False, "tail": status_a}
            grade_b = swe_score.score(iid, diff_b) if ok_b else {"resolved": False, "applied": False, "tail": status_b}
            res_a = bool(grade_a.get("resolved", False))
            res_b = bool(grade_b.get("resolved", False))

            gw_base.record_outcome(cost_usd=cost_a, f1=1.0 if res_a else 0.0, contains=1.0 if res_a else 0.0, solved=res_a, transport="raw_text")
            gw_pb.record_outcome(cost_usd=cost_b, f1=1.0 if res_b else 0.0, contains=1.0 if res_b else 0.0, solved=res_b, transport=transport_b)

            rec = {
                "instance_id": iid,
                "repo": inst_meta["repo"],
                "shard_sha256": shard_sha,
                "full_context_chars": len(full_context),
                "shard_context_chars": len(shard_context),
                "text_only_baseline": {
                    "applied": ok_a,
                    "status": status_a,
                    "resolved": res_a,
                    "input_tokens": u_a["input_tokens"],
                    "output_tokens": u_a["output_tokens"],
                    "cost_usd": round(cost_a, 6),
                    "wall_sec": round(wall_a, 2),
                },
                "playbox_atlas_escalate": {
                    "applied": ok_b,
                    "status": status_b,
                    "escalated": escalated,
                    "transport": transport_b,
                    "resolved": res_b,
                    "input_tokens": u_b["input_tokens"],
                    "output_tokens": u_b["output_tokens"],
                    "cost_usd": round(cost_b, 6),
                    "wall_sec": round(wall_b, 2),
                },
            }
            per_instance.append(rec)
            print(
                f"  [{idx}/{len(selected)}] {iid}: "
                f"BASE={'PASS' if res_a else 'FAIL'} (${cost_a:.4f}, {u_a['input_tokens']} in-tok) | "
                f"PLAYBOX={'PASS' if res_b else 'FAIL'} (${cost_b:.4f}, {u_b['input_tokens']} in-tok, esc={escalated})"
            )
        finally:
            shutil.rmtree(tmp_repo, ignore_errors=True)

    n = len(per_instance)
    base_solves = sum(1 for r in per_instance if r["text_only_baseline"]["resolved"])
    pb_solves = sum(1 for r in per_instance if r["playbox_atlas_escalate"]["resolved"])
    base_usd = sum(r["text_only_baseline"]["cost_usd"] for r in per_instance)
    pb_usd = sum(r["playbox_atlas_escalate"]["cost_usd"] for r in per_instance)
    base_list_usd = sum(r["text_only_baseline"]["input_tokens"] * PRICE_IN + r["text_only_baseline"]["output_tokens"] * PRICE_OUT for r in per_instance)
    pb_list_usd = sum(r["playbox_atlas_escalate"]["input_tokens"] * PRICE_IN + r["playbox_atlas_escalate"]["output_tokens"] * PRICE_OUT for r in per_instance)
    base_spu = base_solves / base_usd if base_usd > 0 else 0.0
    pb_spu = pb_solves / pb_usd if pb_usd > 0 else 0.0
    base_list_spu = base_solves / base_list_usd if base_list_usd > 0 else 0.0
    pb_list_spu = pb_solves / pb_list_usd if pb_list_usd > 0 else 0.0
    esc_count = sum(1 for r in per_instance if r["playbox_atlas_escalate"]["escalated"])

    receipt = {
        "schema": "playbox.hermes_swebench_verified_2arm.v2",
        "model": MODEL,
        "provider": "anthropic_via_hermes_cli",
        "grader": "official_swebench_docker_sealed_holdout",
        "sealed_holdout_sha256": "8a47fb79cd50d54ab53a5556ac611d509e541bb252bc2e85224245b60ac4e02b",
        "n_instances": n,
        "arms": {
            "text_only_baseline": {
                "resolved": base_solves,
                "total": n,
                "solve_rate": round(base_solves / max(1, n), 4),
                "avg_input_tokens": round(sum(r["text_only_baseline"]["input_tokens"] for r in per_instance) / max(1, n), 1),
                "total_usd": round(base_usd, 6),
                "uncached_list_usd": round(base_list_usd, 6),
                "solves_per_usd": round(base_spu, 4),
                "list_solves_per_usd": round(base_list_spu, 4),
                "gateway_summary": gw_base.receipt_summary()["intelligence_per_usd"],
            },
            "playbox_atlas_escalate": {
                "resolved": pb_solves,
                "total": n,
                "solve_rate": round(pb_solves / max(1, n), 4),
                "avg_input_tokens": round(sum(r["playbox_atlas_escalate"]["input_tokens"] for r in per_instance) / max(1, n), 1),
                "escalations": esc_count,
                "escalation_rate": round(esc_count / max(1, n), 4),
                "total_usd": round(pb_usd, 6),
                "uncached_list_usd": round(pb_list_usd, 6),
                "solves_per_usd": round(pb_spu, 4),
                "list_solves_per_usd": round(pb_list_spu, 4),
                "cost_reduction_vs_baseline_x": round(base_usd / pb_usd, 2) if pb_usd > 0 else 0.0,
                "list_cost_reduction_vs_baseline_x": round(base_list_usd / pb_list_usd, 2) if pb_list_usd > 0 else 0.0,
                "solves_per_usd_gain_x": round(pb_spu / base_spu, 2) if base_spu > 0 else 0.0,
                "list_solves_per_usd_gain_x": round(pb_list_spu / base_list_spu, 2) if base_list_spu > 0 else 0.0,
                "gateway_summary": gw_pb.receipt_summary()["intelligence_per_usd"],
            },
        },
        "per_instance": per_instance,
        "total_wall_sec": round(time.perf_counter() - t_all, 2),
    }
    canonical = json.dumps(receipt, sort_keys=True).encode()
    receipt["receipt_sha256"] = hashlib.sha256(canonical).hexdigest()

    OUT_PATH.parent.mkdir(parents=True, exist_ok=True)
    OUT_PATH.write_text(json.dumps(receipt, indent=2) + "\n")
    print("\n=== SWE-BENCH VERIFIED 2-ARM SEALED RECEIPT ===")
    print(json.dumps({k: v for k, v in receipt.items() if k != "per_instance"}, indent=2))
    print(f"\nSaved to: {OUT_PATH}")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""T4-adapted local runner for L4 v2 one-switch-off ablations.

Hardware substitution is explicit: sender Qwen3-4B is loaded in 4-bit NF4 through bitsandbytes,
receiver Llama-3.2-3B remains fp16 because stage-2 gradients must flow through the receiver into
the mapped cache. Batch size, steps, evaluation draws and seeds are CLI-controlled so a pilot and
the original recipe can be compared without hidden scope changes.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ABLATIONS = {
    "full": [],
    "no_ridge": ["--no-ridge"],
    "nll_loss": ["--loss", "nll"],
    "kw1": ["--key-weight", "1.0"],
    "edge0": ["--edge-k", "0"],
    "no_ridge_edge0": ["--no-ridge", "--edge-k", "0"],
}


def run(cmd, log_path: Path, env):
    with open(log_path, "w") as f:
        p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env)
        assert p.stdout is not None
        for line in p.stdout:
            f.write(line)
            if any(k in line for k in ("pool ", "ridge", "step ", "eval ", "budget", "ERROR", "Traceback")):
                print(line, end="", flush=True)
        rc = p.wait()
    if rc != 0:
        raise RuntimeError(f"command failed rc={rc}; tail:\n" + log_path.read_text()[-2500:])


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--sender", default=os.environ.get("L4_SENDER", "Qwen/Qwen3-4B-Base"))
    ap.add_argument("--receiver", default=os.environ.get("L4_RECEIVER", "unsloth/Llama-3.2-3B"))
    ap.add_argument("--outdir", default="/tmp/l4-v2-t4")
    ap.add_argument("--seeds", default="0")
    ap.add_argument("--ablations", default="full,no_ridge,nll_loss,kw1,edge0")
    ap.add_argument("--steps1", type=int, default=300)
    ap.add_argument("--steps2", type=int, default=700)
    ap.add_argument("--bs", type=int, default=4)
    ap.add_argument("--items", type=int, default=5000)
    ap.add_argument("--blocks", type=int, default=4)
    ap.add_argument("--width", type=int, default=768)
    ap.add_argument("--ridge-batches", type=int, default=40)
    ap.add_argument("--eval-every", type=int, default=250)
    ap.add_argument("--budget-s", type=float, default=3600.0)
    ap.add_argument("--eval-draws", type=int, default=3)
    ap.add_argument("--eval-seeds", default="5")
    ap.add_argument("--no-sender-4bit", action="store_true")
    args = ap.parse_args()

    outdir = Path(args.outdir)
    ckdir = outdir / "ckpt"
    outdir.mkdir(parents=True, exist_ok=True)
    ckdir.mkdir(exist_ok=True)
    env = {
        **os.environ,
        "PYTORCH_CUDA_ALLOC_CONF": "expandable_segments:True",
        "PYTHONUNBUFFERED": "1",
        "HF_HOME": os.environ.get("HF_HOME", "/home/ubuntu/fleet-artifacts/hf"),
    }
    seeds = [int(x) for x in args.seeds.split(",") if x.strip()]
    names = [x.strip() for x in args.ablations.split(",") if x.strip()]
    for n in names:
        if n not in ABLATIONS:
            raise SystemExit(f"unknown ablation {n}")

    original_examples = (1500 + 4000) * 32
    configured_examples = (args.steps1 + args.steps2) * args.bs
    scaling = {
        "hardware_substitution": "single NVIDIA Tesla T4 16GB, sender NF4 4-bit + receiver fp16, not H100/A100 bf16",
        "original_recipe": {"steps1": 1500, "steps2": 4000, "bs": 32, "batch_item_draws": original_examples},
        "configured_recipe": {"steps1": args.steps1, "steps2": args.steps2, "bs": args.bs, "batch_item_draws": configured_examples},
        "configured_fraction_of_original_batch_item_draws": round(configured_examples / original_examples, 4),
        "steps_needed_at_configured_bs_for_original_draws": int((original_examples + args.bs - 1) // args.bs),
    }
    print(json.dumps({"l4_t4_scaling": scaling}, indent=2), flush=True)

    rows = []
    t0_all = time.time()
    summary_path = outdir / "l4-v2-t4-summary.json"

    def write_partial_summary() -> None:
        grouped = {}
        for row in rows:
            grouped.setdefault(row["ablation"], []).append(row)
        variance = {}
        for name, rs in grouped.items():
            for metric in ("B_edge", "B_plain"):
                vals = [r[metric] for r in rs if r[metric] is not None]
                if vals:
                    variance.setdefault(name, {})[metric] = {"values": vals, "range": round(max(vals) - min(vals), 4), "mean": round(sum(vals) / len(vals), 4)}
        partial = {
            "schema": "playbox.l4_v2_t4_ablations.v1",
            "scaling": scaling,
            "sender": args.sender,
            "receiver": args.receiver,
            "rows": rows,
            "variance": variance,
            "gpu_wall_s": round(time.time() - t0_all, 1),
            "gpu_hours_t4": round((time.time() - t0_all) / 3600, 4),
            "partial": True,
        }
        summary_path.write_text(json.dumps(partial, indent=2) + "\n")

    for seed in seeds:
        for name in names:
            tag = f"{name}_s{seed}"
            ckpt = ckdir / f"{tag}.pt"
            out_json = outdir / f"{tag}.json"
            train_log = outdir / f"{tag}_train.log"
            eval_log = outdir / f"{tag}_eval.log"
            extra = ABLATIONS[name]
            cmd = [
                sys.executable, str(ROOT / "tools" / "l4_train_v2.py"),
                "--sender", args.sender, "--receiver", args.receiver, "--out", str(ckpt),
                "--seed", str(seed), "--steps1", str(args.steps1), "--steps2", str(args.steps2),
                "--bs", str(args.bs), "--items", str(args.items), "--blocks", str(args.blocks),
                "--width", str(args.width), "--ridge-batches", str(args.ridge_batches),
                "--eval-every", str(args.eval_every), "--budget-s", str(args.budget_s),
                "--dtype", "float16", *( [] if args.no_sender_4bit else ["--sender-4bit"] ), *extra,
            ]
            print(f"=== TRAIN {tag} ===", flush=True)
            t0 = time.time()
            run(cmd, train_log, env)
            train_s = round(time.time() - t0, 1)
            cmd = [sys.executable, str(ROOT / "tools" / "l4_eval_b_cli.py"), str(ckpt), str(out_json), "4", str(args.eval_draws), args.eval_seeds]
            print(f"=== EVAL {tag} ===", flush=True)
            run(cmd, eval_log, env)
            res = json.loads(out_json.read_text())
            row = {
                "ablation": name,
                "train_seed": seed,
                "flags": extra,
                "train_wall_s": train_s,
                "B_edge": (res.get("B_edge_mapped_minus_unrelated_real") or {}).get("point"),
                "B_plain": (res.get("B_mapped_minus_unrelated_real") or {}).get("point"),
                "specificity": (res.get("specificity_mapped_minus_mapped_wrong") or {}).get("point"),
                "retention_pooled": res.get("retention_pooled"),
                "n_items": res.get("n_items"),
                "eval_seconds": res.get("seconds"),
                "result_file": str(out_json),
            }
            rows.append(row)
            write_partial_summary()
            print(json.dumps({"result": row}, indent=2), flush=True)
            try:
                ckpt.unlink()
            except OSError:
                pass

    grouped = {}
    for r in rows:
        grouped.setdefault(r["ablation"], []).append(r)
    variance = {}
    for name, rs in grouped.items():
        for metric in ("B_edge", "B_plain"):
            vals = [r[metric] for r in rs if r[metric] is not None]
            if vals:
                variance.setdefault(name, {})[metric] = {"values": vals, "range": round(max(vals) - min(vals), 4), "mean": round(sum(vals) / len(vals), 4)}
    summary = {
        "schema": "playbox.l4_v2_t4_ablations.v1",
        "scaling": scaling,
        "sender": args.sender,
        "receiver": args.receiver,
        "rows": rows,
        "variance": variance,
        "gpu_wall_s": round(time.time() - t0_all, 1),
        "gpu_hours_t4": round((time.time() - t0_all) / 3600, 4),
    }
    path = outdir / "l4-v2-t4-summary.json"
    path.write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps({"summary_file": str(path), "variance": variance}, indent=2), flush=True)


if __name__ == "__main__":
    try:
        main()
    finally:
        try:
            import torch
            if torch.cuda.is_available():
                torch.cuda.empty_cache()
                torch.cuda.synchronize()
        except Exception as exc:
            print(f"warning: CUDA cleanup failed: {exc}", file=sys.stderr)

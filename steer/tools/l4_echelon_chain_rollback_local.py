"""Local Apple Silicon (MPS/CPU) 5-Hop Continual Chain + Atomic Adversarial Rollback.

Zero cloud cost ($0.00): runs on local cached Qwen/Qwen2.5-1.5B-Instruct (L=28, kd=256)
to verify:
  1. 5 sequential continual hops with expandable_nullspace (delta_r=64, steps=35, lr=4e-2)
     promoting under DualAnytimeGate (plasticity_ratio >= 0.85, replay_kl <= 0.02, anchor_leak < 1e-6)
  2. Poisoned adversarial update rejected with 0.0 max-abs weight drift (rollback_verified=True)

Seals receipt to: steer/results/telepathy/l4_echelon_chain_rollback_local_receipt.json
"""
from __future__ import annotations

import gc
import hashlib
import json
import sys
import time
from pathlib import Path
from typing import Any

import numpy as np
import torch
from transformers import AutoModelForCausalLM, AutoTokenizer

STEER = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(STEER))

from playbox_steer import l4_swat as S
from playbox_steer.l4_echelon_hub import DualAnytimeGate, UniversalKVHub, continual_adapt_spoke
from playbox_steer.l4_echelon_real_bench import _extract_aligned_pre_rope_kv, _load_real_prose_corpus


def main() -> None:
    t0 = time.perf_counter()
    extract_device = torch.device("mps" if torch.backends.mps.is_available() else "cpu")
    hub_device = torch.device("cpu")  # FP64 SVD/solve in expandable_nullspace runs cleanly on CPU
    model_id = "Qwen/Qwen2.5-1.5B-Instruct"

    print(f"[1/4] Loading {model_id} on {extract_device} + extracting 96 docs...", flush=True)
    docs, _ = _load_real_prose_corpus(96)
    tok = AutoTokenizer.from_pretrained(model_id, local_files_only=True, trust_remote_code=True)
    model = AutoModelForCausalLM.from_pretrained(
        model_id, dtype=torch.float16, local_files_only=True, trust_remote_code=True
    ).to(extract_device).eval()

    enc = tok(docs, return_offsets_mapping=True, truncation=True, max_length=64, add_special_tokens=False)
    ref_ids = [ids[:32] for ids in enc["input_ids"]]
    ref_off = [np.asarray(off[:32], dtype=np.int64) for off in enc["offset_mapping"]]

    grab = S.GrabB(model)
    ks, vs = [], []
    for i in range(0, len(docs), 8):
        kb, vb = _extract_aligned_pre_rope_kv(
            model, grab, tok, docs[i : i + 8], ref_off[i : i + 8], n_grid=32, device=str(extract_device)
        )
        ks.append(kb.cpu().float())
        vs.append(vb.cpu().float())
        del kb, vb
    k_all = torch.cat(ks, dim=0)
    v_all = torch.cat(vs, dim=0)
    del model, grab, ks, vs
    gc.collect()
    if extract_device.type == "mps":
        torch.mps.empty_cache()
    print(f"      Extracted K={tuple(k_all.shape)} in {time.perf_counter() - t0:.1f}s", flush=True)

    print("[2/4] Fitting UniversalKVHub...", flush=True)
    n_depth_bands, k_band = 7, 128
    hub = UniversalKVHub(
        k_hub=n_depth_bands * k_band,
        n_groups=n_depth_bands,
        n_depth_bands=n_depth_bands,
        k_per_band=k_band,
        separate_kv_bands=True,
    ).to(hub_device)
    train_kv = (k_all[:32].to(hub_device), v_all[:32].to(hub_device))
    hub.fit_ridge_spokes({"qwen25_15b": train_kv, "qwen25_15b_ref": train_kv}, ridge_lam=1e-2)

    n_hops, delta_r, steps, lr = 5, 64, 35, 4e-2
    print(f"[3/4] Running {n_hops}-hop continual chain (delta_r={delta_r}, steps={steps}, lr={lr})...", flush=True)
    gate = DualAnytimeGate(max_replay_kl=0.02, min_plasticity_ratio=0.85, max_orth_leak=1e-6)
    task_a = (k_all[:8].to(hub_device), v_all[:8].to(hub_device))
    hops: list[dict[str, Any]] = []
    for hop in range(n_hops):
        ht0 = time.perf_counter()
        s = 32 + hop * 12
        e = min(s + 12, k_all.shape[0])
        task_b = (k_all[s:e].to(hub_device), v_all[s:e].to(hub_device))
        rec = continual_adapt_spoke(
            hub,
            "qwen25_15b",
            task_a,
            task_b,
            mode="expandable_nullspace",
            delta_r=delta_r,
            steps=steps,
            lr=lr,
            rank=16,
            gate=gate,
        )
        row = {
            "hop": hop + 1,
            "verdict": rec.verdict,
            "promoted": bool(rec.promoted),
            "plasticity_ratio": round(float(rec.plasticity_ratio), 4),
            "replay_kl_proxy": round(float(rec.replay_kl), 6),
            "fp32_pre_polar_anchor_leak_frob": float(rec.max_orth_leak),
            "skipped_nonfinite": int(rec.skipped_nonfinite),
            "wall_sec": round(time.perf_counter() - ht0, 2),
        }
        hops.append(row)
        print(f"      hop {hop + 1}/{n_hops}: {row}", flush=True)

    print("[4/4] Running adversarial poisoned update + verifying 0.0-drift atomic rollback...", flush=True)
    before_sd = {k: v.detach().clone() for k, v in hub.decoders["qwen25_15b"].state_dict().items()}
    poison_b = (
        torch.randn_like(k_all[32:40].to(hub_device)) * 25.0,
        torch.randn_like(v_all[32:40].to(hub_device)) * 25.0,
    )
    adv_rec = continual_adapt_spoke(
        hub,
        "qwen25_15b",
        task_a,
        poison_b,
        mode="expandable_nullspace",
        delta_r=delta_r,
        steps=10,
        lr=lr,
        rank=16,
        gate=gate,
        unconstrained_task_b_gain=1e6,
    )
    after_sd = hub.decoders["qwen25_15b"].state_dict()
    keys_match = set(before_sd.keys()) == set(after_sd.keys())
    max_drift = (
        max(float((after_sd[k] - before_sd[k]).abs().max().item()) for k in before_sd)
        if keys_match
        else float("inf")
    )
    rollback = {
        "verdict": adv_rec.verdict,
        "promoted": bool(adv_rec.promoted),
        "plasticity_ratio": round(float(adv_rec.plasticity_ratio), 4),
        "replay_kl_proxy": round(float(adv_rec.replay_kl), 6),
        "state_dict_keys_match": keys_match,
        "post_rollback_max_abs_weight_drift": max_drift,
        "rollback_verified": (not adv_rec.promoted) and keys_match and (max_drift == 0.0),
    }
    print(f"      adversarial_rollback: {rollback}", flush=True)

    res = {
        "schema": "playbox.l4_echelon.chain_rollback_local.v1",
        "hardware": {"provider": "local", "device": str(extract_device), "ram_gb": 36},
        "model": model_id,
        "config": {"n_hops": n_hops, "delta_r": delta_r, "steps": steps, "lr": lr},
        "chain_hops": hops,
        "hops_promoted": sum(1 for h in hops if h["promoted"]),
        "max_replay_kl_proxy": max(h["replay_kl_proxy"] for h in hops),
        "max_anchor_leak_frob": max(h["fp32_pre_polar_anchor_leak_frob"] for h in hops),
        "adversarial_rollback": rollback,
        "wall_sec": round(time.perf_counter() - t0, 2),
    }
    out_path = STEER / "results" / "telepathy" / "l4_echelon_chain_rollback_local_receipt.json"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    blob = json.dumps(res, indent=2, sort_keys=True)
    res["receipt_sha256"] = hashlib.sha256(blob.encode()).hexdigest()
    out_path.write_text(json.dumps(res, indent=2, sort_keys=True) + "\n")
    print(f"\nSealed receipt -> {out_path} (sha256={res['receipt_sha256']})")


if __name__ == "__main__":
    main()

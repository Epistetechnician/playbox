"""Runpod H100 80GB E2E Breakthrough Benchmark:
  1. Live GPU PKV1 KV-injection over a real `playbox-net` QUIC room:
     Llama-3.1-8B planner -> Member.broadcast_pkv1 (Ed25519 + BLAKE3 PKV1)
     -> real `playbox` QUIC room -> Qwen2.5-32B worker Member.pull_pkv1_for_worker
     -> live `past_key_values` continuation + greedy generation receipt.
  2. 5-task sequential continual-learning chain + 6th adversarial rollback test
     on Qwen2.5-32B proving bounded forgetting (replay_kl_proxy <= 0.02,
     anchor leak < 1e-6) and automatic zero-drift rollback on poisoned updates.

Seals receipt to: /root/out/l4_echelon_e2e_room_and_chain_receipt.json
"""
from __future__ import annotations

import copy
import gc
import hashlib
import json
import os
import shutil
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


def _canonical_sha256(obj: dict[str, Any]) -> str:
    payload = json.dumps(obj, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def run_e2e_room_and_chain(
    n_train: int = 256,
    n_eval: int = 16,
    n_grid: int = 64,
    biorth_steps: int = 24,
    n_depth_bands: int = 8,
    k_band: int = 512,
    delta_r: int = 128,
    kl_steps: int = 80,
    n_kl_train: int = 128,
    n_chain_tasks: int = 5,
    playbox_bin: str | None = None,
) -> dict[str, Any]:
    os.environ["PYTORCH_CUDA_ALLOC_CONF"] = "expandable_segments:True"
    sys.path.insert(0, "/root/svc")

    import torch
    from huggingface_hub import snapshot_download
    from transformers import AutoModelForCausalLM, AutoTokenizer

    from playbox_steer import l4_swat as S
    from playbox_steer import l4_swat_v2 as V
    from playbox_steer.l4_echelon_hub import (
        ContinualTransceiverSidecar,
        DualAnytimeGate,
        UniversalKVHub,
        continual_adapt_spoke,
    )
    from playbox_steer.l4_echelon_real_bench import (
        _eval_receiver_continuation,
        _extract_aligned_pre_rope_kv,
        _load_real_prose_corpus,
    )
    from playbox_steer.latent_room import Member, Room, new_key

    t0 = time.perf_counter()
    device = "cuda"
    dtype = torch.bfloat16
    gpu_name = torch.cuda.get_device_name(0)
    total_vram_gb = round(torch.cuda.get_device_properties(0).total_memory / (1024**3), 2)
    print(f"[0/5] Running on {gpu_name} ({total_vram_gb} GiB VRAM)", flush=True)

    pbx_path = Path(playbox_bin or shutil.which("playbox") or "/root/playbox/target/release/playbox")
    if not pbx_path.exists():
        raise FileNotFoundError(f"playbox binary not found at {pbx_path}")
    print(f"  using real playbox binary: {pbx_path}", flush=True)

    repos = {
        "llama31_8b": "NousResearch/Hermes-3-Llama-3.1-8B",
        "qwen25_32b": "Qwen/Qwen2.5-32B-Instruct",
    }
    local_paths: dict[str, str] = {}
    for key, repo_id in repos.items():
        local_paths[key] = snapshot_download(
            repo_id,
            cache_dir="/root/hf-cache",
            allow_patterns=["*.json", "*.safetensors", "*.txt", "*.model", "merges*", "vocab*"],
        )
        print(f"  resolved {key} -> {local_paths[key]}", flush=True)

    tok32 = AutoTokenizer.from_pretrained(local_paths["qwen25_32b"], local_files_only=True)
    raw_train, raw_val = _load_real_prose_corpus(min_chars=500)
    if len(raw_train) < n_train * 2:
        val_set = set(raw_val)
        seen = set(raw_train)
        for p in S.wiki_texts("wikitext-103-raw-v1", "train", min_chars=500):
            if p not in val_set and p not in seen:
                raw_train.append(p)
                seen.add(p)
            if len(raw_train) >= n_train * 2:
                break

    def _split_doc(doc: str) -> tuple[str, str]:
        cut = int(len(doc) * 0.62)
        sp = doc.find(" ", cut)
        cut = sp if sp != -1 else cut
        return doc[:cut].strip(), doc[cut:].strip()

    train_ctx_all = [_split_doc(d)[0] for d in raw_train if len(_split_doc(d)[0]) >= 260]
    eval_pairs_all = [_split_doc(d) for d in raw_val]
    eval_pairs_all = [(c, q) for c, q in eval_pairs_all if len(c) >= 240 and len(q) >= 120]

    trimmed_train_ctx: list[str] = []
    for c in train_ctx_all:
        ids = tok32(c, add_special_tokens=False).input_ids
        if len(ids) >= n_grid:
            trimmed_train_ctx.append(tok32.decode(ids[:n_grid], skip_special_tokens=True))
        if len(trimmed_train_ctx) >= n_train:
            break

    eval_pairs: list[tuple[str, str]] = []
    for c, q in eval_pairs_all:
        ids = tok32(c, add_special_tokens=False).input_ids
        if len(ids) >= n_grid:
            eval_pairs.append((tok32.decode(ids[:n_grid], skip_special_tokens=True), q))
        if len(eval_pairs) >= n_eval:
            break
    eval_ctx = [c for c, _ in eval_pairs]
    _, ref_train_offs = S.encode_many(tok32, trimmed_train_ctx, max_len=256)
    _, ref_eval_offs = S.encode_many(tok32, eval_ctx, max_len=256)
    print(f"[1/5] Corpus ready: {len(trimmed_train_ctx)} train, {len(eval_pairs)} eval (n_grid={n_grid})", flush=True)

    train_kv_cpu: dict[str, tuple[torch.Tensor, torch.Tensor]] = {}
    eval_kv_cpu: dict[str, tuple[torch.Tensor, torch.Tensor]] = {}
    model_dims: dict[str, dict[str, int]] = {}

    def _extract_chunked(model, g, tok, ctxs, offs, bs=32):
        ks, vs = [], []
        for i in range(0, len(ctxs), bs):
            ck, cv = _extract_aligned_pre_rope_kv(
                model, g, tok, ctxs[i : i + bs], offs[i : i + bs], n_grid, device=device
            )
            ks.append(ck.cpu())
            vs.append(cv.cpu())
            del ck, cv
            torch.cuda.empty_cache()
        return torch.cat(ks, dim=0), torch.cat(vs, dim=0)

    for mid in ("llama31_8b", "qwen25_32b"):
        t_m0 = time.perf_counter()
        print(f"  loading {mid}...", flush=True)
        tok = AutoTokenizer.from_pretrained(local_paths[mid], local_files_only=True)
        model = AutoModelForCausalLM.from_pretrained(
            local_paths[mid], dtype=dtype, device_map="cuda", local_files_only=True
        ).eval()
        g = S.GrabB(model)
        d = S.kv_dims(model)
        model_dims[mid] = {"L": d["L"], "H": d["H"], "d": d["d"], "kd": d["H"] * d["d"], "emb": d["emb"]}
        tk, tv = _extract_chunked(model, g, tok, trimmed_train_ctx, ref_train_offs, bs=32)
        ek, ev = _extract_chunked(model, g, tok, eval_ctx, ref_eval_offs, bs=16)
        train_kv_cpu[mid] = (tk, tv)
        eval_kv_cpu[mid] = (ek, ev)
        print(f"    {mid} extracted in {time.perf_counter() - t_m0:.1f}s, K={tuple(tk.shape)}", flush=True)
        g.close()
        del model, g, tok, tk, tv, ek, ev
        gc.collect()
        torch.cuda.empty_cache()

    print("[2/5] Fitting UniversalKVHub (8B <-> 32B)...", flush=True)
    t_fit0 = time.perf_counter()
    hub = UniversalKVHub(
        k_hub=n_depth_bands * k_band,
        n_groups=n_depth_bands,
        n_depth_bands=n_depth_bands,
        k_per_band=k_band,
        separate_kv_bands=True,
    )
    train_kv_gpu = {m: (k.to(device), v.to(device)) for m, (k, v) in train_kv_cpu.items()}
    ridge_r2 = hub.fit_ridge_spokes(train_kv_gpu, ridge_lam=1e-2)
    biorth_res = hub.train_spokes_biorth(train_kv_gpu, steps=biorth_steps, lr=1.5e-2, key_weight=2.0, rank=16, batch_size=128)
    del train_kv_gpu
    torch.cuda.empty_cache()
    fit_wall_s = time.perf_counter() - t_fit0
    print(f"  hub fit done in {fit_wall_s:.1f}s, ridge_r2={ridge_r2}", flush=True)

    print("[3/5] Loading Qwen2.5-32B for Live QUIC Room PKV1 E2E...", flush=True)
    # Keep 8B encoder on CPU so m32 (65.4 GiB) + dec32 fit comfortably in 80 GiB VRAM
    hub.encoders.cpu()
    for mid in list(hub.decoders.keys()):
        if mid != "qwen25_32b":
            hub.decoders[mid].cpu()
    torch.cuda.empty_cache()

    tok32_loaded = AutoTokenizer.from_pretrained(local_paths["qwen25_32b"], local_files_only=True)
    m32 = AutoModelForCausalLM.from_pretrained(
        local_paths["qwen25_32b"], dtype=dtype, device_map="cuda", local_files_only=True
    ).eval()
    g32 = S.GrabB(m32)
    d32 = S.kv_dims(m32)

    # --- EXP 1: Live GPU PKV1 KV-injection over a REAL playbox-net QUIC room ---
    print("[4/5] Running Exp 1: Live 8B -> playbox-net QUIC room -> 32B PKV1 KV-injection...", flush=True)
    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=250.0)
    kv_eval_8 = (eval_kv_cpu["llama31_8b"][0], eval_kv_cpu["llama31_8b"][1])

    room_dir = Path(tempfile.mkdtemp(prefix="pbx_e2e_room_"))
    room_stats: dict[str, Any] = {
        "packets_sent": 0,
        "packets_received": 0,
        "anchor_reveals_verified": 0,
        "total_wire_bytes": 0,
        "broadcast_pull_wall_s": 0.0,
    }
    try:
        planner_key, planner_pub = new_key(room_dir / "planner.key")
        worker_key, worker_pub = new_key(room_dir / "worker.key")
        room = Room(pbx_path, room_dir / "host_home", extra=["--latent-hub", hub.hub_id_hash])
        try:
            planner_member = Member(pbx_path, room_dir / "planner_home", room.new_link(), room_dir / "planner.key")
            worker_member = Member(pbx_path, room_dir / "worker_home", room.new_link(), room_dir / "worker.key")
            try:
                cursor = 0

                def _map_8b_over_quic_room_to_32b(_contexts, _offs, real_rk_rv):
                    nonlocal cursor
                    sk, sv = kv_eval_8
                    pks, pvs = [], []
                    t_r0 = time.perf_counter()
                    for b in range(sk.shape[0]):
                        seq, pkt_sent, _z_rev = sidecar.broadcast_to_room(
                            planner_member,
                            planner_key,
                            "llama31_8b",
                            (sk[b : b + 1], sv[b : b + 1]),
                        )
                        room_stats["packets_sent"] += 1
                        room_stats["total_wire_bytes"] += len(pkt_sent.to_bytes())
                        decoded, cursor = sidecar.pull_and_decode_from_room(
                            worker_member,
                            "qwen25_32b",
                            since=cursor,
                            trusted_signers={planner_pub},
                        )
                        assert len(decoded) == 1, f"expected 1 packet from room, got {len(decoded)}"
                        rx_seq, _rx_pkt, (pk_b, pv_b) = decoded[0]
                        assert rx_seq == seq
                        room_stats["packets_received"] += 1
                        room_stats["anchor_reveals_verified"] += 1
                        pks.append(pk_b)
                        pvs.append(pv_b)
                    room_stats["broadcast_pull_wall_s"] = round(time.perf_counter() - t_r0, 3)
                    return torch.cat(pks, dim=0).to(device), torch.cat(pvs, dim=0).to(device)

                eval_quic_8b_to_32b = _eval_receiver_continuation(
                    m32, g32, d32, tok32_loaded, eval_pairs, n_grid,
                    edge_k=4, mapped_kv_fn=_map_8b_over_quic_room_to_32b, device=device,
                )
            finally:
                planner_member.close()
                worker_member.close()
        finally:
            room.close()
    finally:
        shutil.rmtree(room_dir, ignore_errors=True)

    print(f"  Exp 1 QUIC room E2E: {eval_quic_8b_to_32b}, room_stats={room_stats}", flush=True)

    # --- EXP 2: 5-task sequential continual chain + 6th adversarial rollback ---
    print(f"[5/5] Running Exp 2: {n_chain_tasks}-task continual chain + adversarial rollback...", flush=True)
    g32.close()
    del m32, g32
    gc.collect()
    torch.cuda.empty_cache()
    hub.encoders["qwen25_32b"].to(device)
    hub.decoders["qwen25_32b"].to(device)

    k_all, v_all = train_kv_cpu["qwen25_32b"]
    n_docs_total = k_all.shape[0]
    anchor_k, anchor_v = k_all[:32].to(device), v_all[:32].to(device)
    replay_k, replay_v = k_all[32:64].to(device), v_all[32:64].to(device)

    # Partition remaining docs into n_chain_tasks sequential domain-shifted tasks
    rem_start = 64
    chunk = max(16, (n_docs_total - rem_start) // n_chain_tasks)
    chain_hops: list[dict[str, Any]] = []
    gate = DualAnytimeGate(max_replay_kl=0.02, min_plasticity_ratio=0.85)

    for hop_idx in range(n_chain_tasks):
        s_i = rem_start + hop_idx * chunk
        e_i = min(n_docs_total, s_i + chunk)
        task_k, task_v = k_all[s_i:e_i].to(device), v_all[s_i:e_i].to(device)
        t_h0 = time.perf_counter()
        res = continual_adapt_spoke(
            hub,
            "qwen25_32b",
            task_a_anchors=(anchor_k, anchor_v),
            task_b_caches=(task_k, task_v),
            mode="expandable_nullspace",
            delta_r=delta_r,
            lr=4e-2,
            steps=40,
            gate=gate,
        )
        hop_rec = {
            "hop": hop_idx + 1,
            "n_task_docs": int(task_k.shape[0]),
            "verdict": res.verdict,
            "promoted": res.promoted,
            "plasticity_ratio": round(res.plasticity_ratio, 4),
            "replay_kl_proxy": round(res.replay_kl, 6),
            "fp32_pre_polar_anchor_leak_frob": res.max_orth_leak,
            "skipped_nonfinite": res.skipped_nonfinite,
            "wall_sec": round(time.perf_counter() - t_h0, 2),
        }
        chain_hops.append(hop_rec)
        print(f"  hop {hop_idx + 1}/{n_chain_tasks}: {hop_rec}", flush=True)

    # 6th hop: Adversarial / poisoned update (starved rank delta_r=1 + sign-inverted target) -> must REJECT & rollback
    pre_adv_state = {k: v.detach().clone() for k, v in hub.encoders["qwen25_32b"].state_dict().items()}
    adv_k, adv_v = (-k_all[rem_start : rem_start + 16] * 5.0).to(device), (-v_all[rem_start : rem_start + 16] * 5.0).to(device)
    adv_res = continual_adapt_spoke(
        hub,
        "qwen25_32b",
        task_a_anchors=(anchor_k, anchor_v),
        task_b_caches=(adv_k, adv_v),
        mode="saturated_q",
        delta_r=1,
        lr=4e-2,
        steps=10,
        gate=gate,
    )
    max_rollback_drift = max(
        float((hub.encoders["qwen25_32b"].state_dict()[k] - pre_adv_state[k]).abs().max().item())
        for k in pre_adv_state
    )
    adversarial_rollback = {
        "verdict": adv_res.verdict,
        "promoted": adv_res.promoted,
        "plasticity_ratio": round(adv_res.plasticity_ratio, 4),
        "replay_kl_proxy": round(adv_res.replay_kl, 6),
        "post_rollback_max_abs_weight_drift": max_rollback_drift,
        "rollback_verified": (not adv_res.promoted) and (max_rollback_drift == 0.0),
    }
    print(f"  adversarial rollback: {adversarial_rollback}", flush=True)

    receipt: dict[str, Any] = {
        "schema": "playbox.l4_echelon_e2e_room_and_chain.v1",
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "gpu": gpu_name,
        "total_vram_gib": total_vram_gb,
        "peak_vram_gib": round(torch.cuda.max_memory_allocated() / (1024**3), 2),
        "total_wall_sec": round(time.perf_counter() - t0, 2),
        "exp1_live_quic_room_pkv1_8b_to_32b": {
            "eval": eval_quic_8b_to_32b,
            "room_stats": room_stats,
        },
        "exp2_continual_chain_qwen25_32b": {
            "n_hops": n_chain_tasks,
            "delta_r": delta_r,
            "all_hops_promoted": all(h["promoted"] for h in chain_hops),
            "max_replay_kl_proxy": max(h["replay_kl_proxy"] for h in chain_hops),
            "max_anchor_leak_frob": max(h["fp32_pre_polar_anchor_leak_frob"] for h in chain_hops),
            "min_plasticity_ratio": min(h["plasticity_ratio"] for h in chain_hops),
            "hops": chain_hops,
            "adversarial_rollback": adversarial_rollback,
        },
    }
    receipt["receipt_sha256"] = _canonical_sha256(receipt)
    out_path = Path("/root/out/l4_echelon_e2e_room_and_chain_receipt.json")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(receipt, indent=2) + "\n")
    print(f"SEALED RECEIPT -> {out_path} (sha256={receipt['receipt_sha256']})", flush=True)
    return receipt


if __name__ == "__main__":
    run_e2e_room_and_chain()

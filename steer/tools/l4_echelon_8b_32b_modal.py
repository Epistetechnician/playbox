"""Modal H100/A100-80GB Benchmark: 8B-32B NullSpace-Echelon KV Hub & 4096-token 20-Worker Fan-Out.

Uses models pre-cached on Modal volume `arc-membrane-hf-cache` (/vol/hub):
  - Qwen/Qwen2.5-0.5B-Instruct          (0.5B Transceiver Sidecar, L=24, kd=128)
  - NousResearch/Hermes-3-Llama-3.1-8B  (8B Llama-3.1 family, L=32, kd=1024)
  - Qwen/Qwen2.5-32B-Instruct           (32.7B Qwen-2.5 family, L=64, kd=1024)
  + O(1) zero-drift 4th-model spoke onboarding (HuggingFaceTB/SmolLM2-135M)

Seals receipt to: steer/results/telepathy/l4_echelon_8b_32b_modal_receipt.json
"""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import Any

import modal

STEER = Path(__file__).resolve().parents[1]
app = modal.App("playbox-l4-echelon-8b-32b")
vol = modal.Volume.from_name("arc-membrane-hf-cache", create_if_missing=False)

image = (
    modal.Image.debian_slim(python_version="3.12")
    .pip_install(
        "torch>=2.5,<2.8",
        "transformers>=4.51,<4.60",
        "accelerate>=1.0",
        "numpy<2.2",
        "safetensors",
        "huggingface_hub",
        "datasets",
    )
    .add_local_dir(STEER / "playbox_steer", "/root/svc/playbox_steer", ignore=["__pycache__", "*.pyc"])
)


@app.function(
    image=image,
    gpu=["H200", "H100"],
    volumes={"/vol": vol},
    memory=65536,
    timeout=3600,
)
def run_8b_32b_echelon(
    n_train: int = 512,
    n_eval: int = 20,
    n_grid: int = 64,
    biorth_steps: int = 24,
    n_depth_bands: int = 8,
    k_band: int = 512,
    delta_r: int = 128,
    kl_steps: int = 120,
    n_kl_train: int = 192,
) -> dict[str, Any]:
    import gc
    import os
    import sys
    import time

    os.environ["PYTORCH_CUDA_ALLOC_CONF"] = "expandable_segments:True"
    os.environ["HF_HOME"] = "/vol"
    os.environ["HF_HUB_CACHE"] = "/vol/hub"
    sys.path.insert(0, "/root/svc")

    import torch
    from huggingface_hub import snapshot_download
    from transformers import AutoModelForCausalLM, AutoTokenizer

    from playbox_steer import l4_swat as S
    from playbox_steer import l4_swat_v2 as V
    from playbox_steer.l4_echelon_hub import (
        ContinualTransceiverSidecar,
        DualAnytimeGate,
        HubKVPacket,
        UniversalKVHub,
        continual_adapt_spoke,
    )
    from playbox_steer.l4_echelon_real_bench import (
        _canonical_sha256,
        _eval_receiver_continuation,
        _extract_aligned_pre_rope_kv,
        _load_real_prose_corpus,
    )

    t0 = time.perf_counter()
    device = "cuda"
    dtype = torch.bfloat16
    gpu_name = torch.cuda.get_device_name(0)
    total_vram_gb = round(torch.cuda.get_device_properties(0).total_memory / (1024**3), 2)
    print(f"[0/6] Running on {gpu_name} ({total_vram_gb} GiB VRAM)", flush=True)

    repos = {
        "qwen25_05b": "Qwen/Qwen2.5-0.5B-Instruct",
        "llama31_8b": "NousResearch/Hermes-3-Llama-3.1-8B",
        "qwen25_32b": "Qwen/Qwen2.5-32B-Instruct",
        "smollm2_135m": "HuggingFaceTB/SmolLM2-135M",
    }
    local_paths: dict[str, str] = {}
    for key, repo_id in repos.items():
        local_paths[key] = snapshot_download(
            repo_id,
            cache_dir="/vol/hub",
            allow_patterns=["*.json", "*.safetensors", "*.txt", "*.model", "merges*", "vocab*"],
        )
        print(f"  resolved {key} -> {local_paths[key]}", flush=True)

    # Build canonical n_grid character spans using Qwen2.5-32B tokenizer (0 VRAM)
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

    train_pairs_all = [_split_doc(d) for d in raw_train[: n_train * 4]]
    r_ids_tr, r_offs_tr = S.encode_many(tok32, [c for c, _ in train_pairs_all], max_len=256)
    c_ids_tr, _ = S.encode_many(tok32, [" " + q for _, q in train_pairs_all], max_len=96)
    valid_tr = [i for i in range(len(train_pairs_all)) if len(r_ids_tr[i]) >= n_grid and len(c_ids_tr[i]) >= 32][:n_train]
    assert len(valid_tr) >= n_train, f"Need >= {n_train} valid train docs, got {len(valid_tr)}"
    train_contexts = [train_pairs_all[i][0] for i in valid_tr]
    ref_offs_tr = [r_offs_tr[i][:n_grid] for i in valid_tr]
    trimmed_train_ctx = [train_contexts[b][: int(ref_offs_tr[b][-1, 1])] for b in range(len(valid_tr))]
    kl_r_ids = torch.tensor([r_ids_tr[i][:n_grid] for i in valid_tr[:n_kl_train]], dtype=torch.long)
    kl_c_ids = torch.tensor([c_ids_tr[i][:32] for i in valid_tr[:n_kl_train]], dtype=torch.long)

    eval_pairs_all = [_split_doc(d) for d in raw_val[: n_eval * 5]]
    r_eval_ids, r_eval_offs = S.encode_many(tok32, [c for c, _ in eval_pairs_all], max_len=256)
    c_eval_ids, _ = S.encode_many(tok32, [" " + q for _, q in eval_pairs_all], max_len=96)
    keep_ev = [i for i in range(len(eval_pairs_all)) if len(r_eval_ids[i]) >= n_grid and len(c_eval_ids[i]) >= 16][:n_eval]
    eval_pairs = [eval_pairs_all[i] for i in keep_ev]
    eval_r_offs_grid = [r_eval_offs[i][:n_grid] for i in keep_ev]
    trimmed_eval_ctx = [eval_pairs[b][0][: int(eval_r_offs_grid[b][-1, 1])] for b in range(len(eval_pairs))]
    print(f"[1/6] Corpus ready: {len(trimmed_train_ctx)} train docs, {len(eval_pairs)} eval docs", flush=True)

    def _load_gpu(path: str):
        tok = AutoTokenizer.from_pretrained(path, local_files_only=True)
        m = AutoModelForCausalLM.from_pretrained(path, dtype=dtype, local_files_only=True).eval().to(device)
        for p in m.parameters():
            p.requires_grad_(False)
        return m, tok, S.kv_dims(m)

    def _extract_batched(m, grab, tok, ctxs, offs, bs: int = 8):
        ks, vs = [], []
        for i in range(0, len(ctxs), bs):
            ak, av = _extract_aligned_pre_rope_kv(m, grab, tok, ctxs[i : i + bs], offs[i : i + bs], n_grid, device)
            ks.append(ak.cpu())
            vs.append(av.cpu())
            grab.k.clear()
            grab.v.clear()
        return torch.cat(ks, dim=0), torch.cat(vs, dim=0)

    model_dims: dict[str, dict[str, int]] = {}
    kv_train: dict[str, tuple[torch.Tensor, torch.Tensor]] = {}

    # --- Sequential Extraction 1: Qwen2.5-0.5B Sidecar + 4096-tok sidecar forward ---
    print("[2/6] Extracting Qwen2.5-0.5B-Instruct KV + 4096-tok sidecar forward...", flush=True)
    m05, tok05, d05 = _load_gpu(local_paths["qwen25_05b"])
    model_dims["qwen25_05b"] = d05
    g05 = S.GrabB(m05)
    kv_train["qwen25_05b"] = _extract_batched(m05, g05, tok05, trimmed_train_ctx, ref_offs_tr, bs=16)
    kv_eval_05 = _extract_aligned_pre_rope_kv(m05, g05, tok05, trimmed_eval_ctx, eval_r_offs_grid, n_grid, device)
    kv_eval_05 = (kv_eval_05[0].cpu(), kv_eval_05[1].cpu())
    g05.k.clear()
    g05.v.clear()

    ctx_gen = torch.Generator(device=device).manual_seed(0)
    ctx_4k_ids = torch.randint(10, 8000, (1, 4096), dtype=torch.long, device=device, generator=ctx_gen)
    ctx_4k_att = torch.ones_like(ctx_4k_ids)
    # Warmup
    with torch.no_grad():
        m05(input_ids=ctx_4k_ids[:, :64], attention_mask=ctx_4k_att[:, :64], use_cache=False)
    g05.k.clear()
    g05.v.clear()
    torch.cuda.synchronize()
    t_05_4k = time.perf_counter()
    with torch.no_grad():
        m05(input_ids=ctx_4k_ids, attention_mask=ctx_4k_att, use_cache=False)
        sk_4k_05, sv_4k_05 = g05.stack()
        sk_4k_05_cpu, sv_4k_05_cpu = sk_4k_05.float().cpu(), sv_4k_05.float().cpu()
    torch.cuda.synchronize()
    q05_forward_4k_s = time.perf_counter() - t_05_4k
    g05.close()
    del m05, sk_4k_05, sv_4k_05
    gc.collect()
    torch.cuda.empty_cache()

    # --- Sequential Extraction 2: NousResearch/Hermes-3-Llama-3.1-8B ---
    print("[3/6] Extracting NousResearch/Hermes-3-Llama-3.1-8B KV...", flush=True)
    m8, tok8, d8 = _load_gpu(local_paths["llama31_8b"])
    model_dims["llama31_8b"] = d8
    g8 = S.GrabB(m8)
    kv_train["llama31_8b"] = _extract_batched(m8, g8, tok8, trimmed_train_ctx, ref_offs_tr, bs=16)
    kv_eval_8 = _extract_aligned_pre_rope_kv(m8, g8, tok8, trimmed_eval_ctx, eval_r_offs_grid, n_grid, device)
    kv_eval_8 = (kv_eval_8[0].cpu(), kv_eval_8[1].cpu())
    g8.close()
    del m8
    gc.collect()
    torch.cuda.empty_cache()

    # --- Sequential Extraction 3: SmolLM2-135M (for 4th-model O(1) onboarding check) ---
    msmol, toksmol, dsmol = _load_gpu(local_paths["smollm2_135m"])
    gsmol = S.GrabB(msmol)
    kv_train_smol = _extract_batched(msmol, gsmol, toksmol, trimmed_train_ctx, ref_offs_tr, bs=16)
    gsmol.close()
    del msmol
    gc.collect()
    torch.cuda.empty_cache()

    # --- Sequential Extraction 4: Qwen/Qwen2.5-32B-Instruct ---
    print("[4/6] Loading Qwen/Qwen2.5-32B-Instruct (64 layers, 32.7B params) & extracting KV...", flush=True)
    m32, tok32_loaded, d32 = _load_gpu(local_paths["qwen25_32b"])
    model_dims["qwen25_32b"] = d32
    g32 = S.GrabB(m32)
    kv_train["qwen25_32b"] = _extract_batched(m32, g32, tok32_loaded, trimmed_train_ctx, ref_offs_tr, bs=8)

    domain_texts = [
        (
            f"Theorem {idx}: In Lean 4 dependent type theory, inductive switching families over width-{8 + idx} DNF formulas "
            f"satisfy restricted decision-tree depth <= {16 + idx} with tail probability <= 2^(-{12 + idx}) under k-wise independence. "
            * 2
        )
        for idx in range(24)
    ]
    d_ids_l, d_offs_l = S.encode_many(tok32_loaded, domain_texts, max_len=256)
    d_offs_grid = [o[:n_grid] for o in d_offs_l if len(o) >= n_grid][:20]
    d_ctxs = [domain_texts[i][: int(d_offs_grid[i][-1, 1])] for i in range(len(d_offs_grid))]
    dk32, dv32 = _extract_batched(m32, g32, tok32_loaded, d_ctxs, d_offs_grid, bs=4)

    # Park m32 (~65.4 GiB bf16) in host RAM during spoke training so H100 has ~76 GiB free VRAM!
    m32.cpu()
    torch.cuda.empty_cache()

    # Fit 3-tier Depth-Grouped UniversalKVHub (0.5B + 8B Llama + 32B Qwen) ON H100 CUDA Tensor Cores
    print(
        f"[5/6] Fitting Depth-Grouped UniversalKVHub({n_depth_bands} bands x k={k_band}, separate_kv_bands=True) "
        f"+ BiOrthNullSpaceOptimizer on {len(trimmed_train_ctx)} docs ({len(trimmed_train_ctx) * n_grid} tokens)...",
        flush=True,
    )
    kv_train_gpu = {
        mid: (kv_train[mid][0].to(device), kv_train[mid][1].to(device))
        for mid in ("qwen25_05b", "llama31_8b", "qwen25_32b")
    }
    del kv_train
    gc.collect()
    hub = UniversalKVHub(
        n_depth_bands=n_depth_bands,
        k_per_band=k_band,
        separate_kv_bands=True,
        variance_restore_max_gain=1.35,
        hidden=256,
        hub_id="playbox-8b-32b-echelon-v1",
    )
    kv_train_fit = {
        mid: (kv_train_gpu[mid][0][:, :, 1:, :], kv_train_gpu[mid][1][:, :, 1:, :])
        for mid in ("qwen25_05b", "llama31_8b", "qwen25_32b")
    }
    t_fit0 = time.perf_counter()
    ridge_res = hub.fit_ridge_spokes(kv_train_fit, ridge_lam=2e-3)
    biorth_res = hub.train_spokes_biorth(
        kv_train_fit, steps=biorth_steps, lr=1.5e-2, key_weight=2.0, rank=16, batch_size=128
    )
    fit_wall_s = time.perf_counter() - t_fit0
    assert biorth_res["skipped_nonfinite"] == 0, f"Expected 0 non-finite batches, got {biorth_res}"
    print(f"    -> Hub fit + {biorth_steps} BiOrth steps finished in {fit_wall_s:.2f}s (0 skipped batches)", flush=True)

    # Verify O(1) 4th-model spoke onboarding with 0.0 drift on 0.5B / 8B / 32B spokes
    snap_before = {
        mid: {k: v.detach().clone() for k, v in hub.decoders[mid].state_dict().items()}
        for mid in ("qwen25_05b", "llama31_8b", "qwen25_32b")
    }
    r2_smol = hub.fit_new_model_spoke(
        "smollm2_135m",
        (kv_train_smol[0][:, :, 1:, :].to(device), kv_train_smol[1][:, :, 1:, :].to(device)),
        hub_latents=ridge_res["hub_latents"].to(device),
        ridge_lam=2e-3,
    )
    max_existing_drift = max(
        float((hub.decoders[mid].state_dict()[k] - snap_before[mid][k]).abs().max().item())
        for mid in ("qwen25_05b", "llama31_8b", "qwen25_32b")
        for k in snap_before[mid]
    )
    del kv_train_smol, snap_before
    gc.collect()

    max_spoke_smax = max(
        float(torch.linalg.svdvals(p.detach().float())[0].item())
        for dec in hub.decoders.values()
        for blk in dec.res_blocks
        for p in (blk.w_in.weight, blk.w_out.weight)
    )

    # --- Stage-2 BiOrth Teacher-KL Distillation on 32B Receiver + Expandable NullSpace-Echelon (+delta_r=64) ---
    print(f"[6/6] Stage-2 BiOrth Teacher-KL ({kl_steps} steps on {n_kl_train} train docs) + NullSpace-Echelon (+delta_r={delta_r})...", flush=True)
    ridge_r2_map = {k: round(v, 4) for k, v in ridge_res["r2_by_model"].items()}
    task_a_32b_cpu = (kv_train_gpu["qwen25_32b"][0][:32].cpu(), kv_train_gpu["qwen25_32b"][1][:32].cpu())
    with torch.no_grad():
        z_kl_8b = hub.encode("llama31_8b", (kv_train_gpu["llama31_8b"][0][:n_kl_train], kv_train_gpu["llama31_8b"][1][:n_kl_train])).cpu()
        z_kl_05b = hub.encode("qwen25_05b", (kv_train_gpu["qwen25_05b"][0][:n_kl_train], kv_train_gpu["qwen25_05b"][1][:n_kl_train])).cpu()
    del kv_train_gpu, kv_train_fit, ridge_res
    # Park non-32B spokes on CPU so m32 (65.4 GiB) + dec32 fit comfortably in 80 GiB H100
    hub.encoders.cpu()
    for mid in list(hub.decoders.keys()):
        if mid != "qwen25_32b":
            hub.decoders[mid].cpu()
    gc.collect()
    torch.cuda.empty_cache()

    # Bring m32 back onto GPU for Stage-2 Teacher-KL distillation + held-out WikiText eval + 4096-token timing!
    m32.to(device)
    torch.cuda.empty_cache()

    # Pre-extract real 32B context KV & teacher logits on raw_train docs ONLY (zero overlap with raw_val!)
    kl_rk_list, kl_rv_list, kl_tlogits_list = [], [], []
    with torch.no_grad():
        for i0 in range(0, n_kl_train, 8):
            rb = kl_r_ids[i0 : i0 + 8].to(device)
            cb = kl_c_ids[i0 : i0 + 8].to(device)
            rm_b = torch.ones_like(rb, dtype=torch.bool)
            cm_b = torch.ones_like(cb, dtype=torch.bool)
            m32(input_ids=rb, attention_mask=rm_b.long(), use_cache=False)
            rk_b, rv_b = g32.stack()
            g32.k.clear()
            g32.v.clear()
            bt_b = {"r_ids": rb, "r_mask": rm_b, "c_ids": cb, "c_mask": cm_b}
            ctx_m, ids_b, in_m, _ = V.with_edge(bt_b, 4)
            t_logits_b = V.logits_with(m32, (rk_b, rv_b), ctx_m, ids_b, in_m, d32)
            kl_rk_list.append(rk_b.cpu())
            kl_rv_list.append(rv_b.cpu())
            kl_tlogits_list.append(t_logits_b.cpu())
    kl_rk = torch.cat(kl_rk_list, dim=0)
    kl_rv = torch.cat(kl_rv_list, dim=0)
    kl_tlogits = torch.cat(kl_tlogits_list, dim=0)
    del kl_rk_list, kl_rv_list, kl_tlogits_list
    torch.cuda.empty_cache()

    t_kl0 = time.perf_counter()
    kl_res = hub.distill_receiver_spoke_kl(
        receiver_id="qwen25_32b",
        receiver_model=m32,
        receiver_dims=d32,
        sender_latents=[z_kl_8b, z_kl_05b],
        real_kv=(kl_rk, kl_rv),
        r_ids=kl_r_ids,
        c_ids=kl_c_ids,
        teacher_logits=kl_tlogits,
        logits_with_fn=V.logits_with,
        with_edge_fn=V.with_edge,
        masked_kl_fn=V.masked_kl,
        edge_k=4,
        steps=kl_steps,
        batch_size=4,
        grad_accum=2,
        lr=1.5e-2,
        rank=16,
        mse_weight=0.02,
    )
    kl_wall_s = time.perf_counter() - t_kl0
    assert kl_res["skipped_nonfinite"] == 0, f"Expected 0 non-finite Stage-2 KL batches, got {kl_res}"
    print(f"    -> Stage-2 KL BiOrth ({kl_steps} steps) finished in {kl_wall_s:.2f}s (loss {kl_res['losses'][0]:.4f} -> {kl_res['losses'][-1]:.4f}, 0 skipped)", flush=True)
    del z_kl_8b, z_kl_05b, kl_rk, kl_rv, kl_tlogits
    torch.cuda.empty_cache()

    if total_vram_gb < 100.0:
        m32.cpu()
        torch.cuda.empty_cache()
    hub.encoders["qwen25_32b"].to(device)
    gate_32b = DualAnytimeGate(max_replay_kl=0.02, min_plasticity_ratio=0.85, max_orth_leak=1e-5)
    adapt_32b = continual_adapt_spoke(
        hub=hub,
        model_id="qwen25_32b",
        task_a_anchors=(task_a_32b_cpu[0].to(device), task_a_32b_cpu[1].to(device)),
        task_b_caches=(dk32.to(device), dv32.to(device)),
        mode="expandable_nullspace",
        delta_r=delta_r,
        anchor_tail_damp=28.0,
        steps=28,
        lr=2.5e-2,
        rank=16,
        gate=gate_32b,
    )
    del task_a_32b_cpu, dk32, dv32
    gc.collect()
    torch.cuda.empty_cache()
    if total_vram_gb < 100.0:
        m32.to(device)
        torch.cuda.empty_cache()
    # Move encoders & 0.5B/8B spokes back to GPU for held-out eval
    hub.encoders.to(device)
    for mid in ("qwen25_05b", "llama31_8b"):
        hub.decoders[mid].to(device)

    # Evaluate held-out WikiText continuation NLL directly inside Qwen2.5-32B-Instruct!
    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=2000.0)
    kv_eval_8_gpu = (kv_eval_8[0].to(device), kv_eval_8[1].to(device))
    kv_eval_05_gpu = (kv_eval_05[0].to(device), kv_eval_05[1].to(device))

    def _map_llama8_to_qwen32(_ctxs, _r_offs, _real_rk_rv, _kv8=kv_eval_8_gpu):
        pk, pv = hub.translate("llama31_8b", "qwen25_32b", _kv8)
        return pk.to(device), pv.to(device)

    eval_llama8_to_qwen32 = _eval_receiver_continuation(
        m32, g32, d32, tok32_loaded, eval_pairs, n_grid, edge_k=4, mapped_kv_fn=_map_llama8_to_qwen32, device=device
    )
    g32.k.clear()
    g32.v.clear()

    wire_stats: dict[str, Any] = {}

    def _map_q05_pkv1_to_qwen32(_ctxs, _r_offs, real_rk_rv, _kv05=kv_eval_05_gpu):
        sk, sv = _kv05
        pks, pvs = [], []
        total_pkt_bytes = 0
        for b in range(sk.shape[0]):
            pkt_obj, z_rev = sidecar.encode_planner_intent("qwen25_05b", (sk[b : b + 1], sv[b : b + 1]))
            blob = pkt_obj.to_bytes()
            total_pkt_bytes += len(blob)
            pkt_rx = HubKVPacket.from_bytes(blob)
            assert sidecar.verify_anchor_challenge(pkt_rx, z_rev)
            dk, dv = sidecar.decode_for_worker("qwen25_32b", pkt_rx)
            pks.append(dk)
            pvs.append(dv)
        pk, pv = torch.cat(pks, dim=0), torch.cat(pvs, dim=0)
        raw_recv_bytes = real_rk_rv[0].numel() * 2 + real_rk_rv[1].numel() * 2
        wire_stats["pkv1_bytes_total"] = total_pkt_bytes
        wire_stats["raw_receiver_32b_kv_bf16_bytes"] = raw_recv_bytes
        wire_stats["compression_ratio_vs_32b_bf16_kv"] = round(raw_recv_bytes / max(1, total_pkt_bytes), 2)
        return pk.to(device), pv.to(device)

    eval_q05_pkv1_to_qwen32 = _eval_receiver_continuation(
        m32, g32, d32, tok32_loaded, eval_pairs, n_grid, edge_k=4, mapped_kv_fn=_map_q05_pkv1_to_qwen32, device=device
    )
    g32.k.clear()
    g32.v.clear()
    del kv_eval_8_gpu, kv_eval_05_gpu
    torch.cuda.empty_cache()

    # --- 4096-Token 20-Worker Qwen2.5-32B Broadcast Benchmark on CUDA ---
    n_workers = 20
    # Close GrabB hooks during raw prefill timing so hook dict overhead doesn't penalize text baseline!
    g32.close()
    torch.cuda.empty_cache()

    # Warmup 32B prefill
    with torch.no_grad():
        m32(input_ids=ctx_4k_ids[:, :128], attention_mask=ctx_4k_att[:, :128], use_cache=True)
    torch.cuda.synchronize()

    # Baseline: 20 Qwen2.5-32B workers each prefilling a 4096-token Lean/repo context
    t_text_4k0 = time.perf_counter()
    with torch.no_grad():
        for _ in range(n_workers):
            out_prefill = m32(input_ids=ctx_4k_ids, attention_mask=ctx_4k_att, use_cache=True)
            del out_prefill
    torch.cuda.synchronize()
    text_prefill_20w_4k_s = time.perf_counter() - t_text_4k0

    # Echelon Sidecar Broadcast: 1x Qwen2.5-0.5B forward + PKV1 wire packet + 20x CUDA spoke decode into 32B KV
    dec32_cuda = hub.decoders["qwen25_32b"].to(device).eval()
    torch.cuda.synchronize()
    t_pkt0 = time.perf_counter()
    with torch.no_grad():
        pkt_4k, z_rev_4k = sidecar.encode_planner_intent("qwen25_05b", (sk_4k_05_cpu.to(device), sv_4k_05_cpu.to(device)))
        blob_4k = pkt_4k.to_bytes()
        for _ in range(n_workers):
            pkt_w = HubKVPacket.from_bytes(blob_4k)
            z_w = sidecar.dequantize_packet(pkt_w).to(device, non_blocking=True)
            _k32, _v32 = dec32_cuda(z_w)
            del _k32, _v32
    torch.cuda.synchronize()
    sidecar_broadcast_20w_4k_s = q05_forward_4k_s + (time.perf_counter() - t_pkt0)

    # Modal H100 ($3.95/hr) cost per 1,000 20-worker broadcasts
    h100_usd_per_sec = 3.95 / 3600.0
    cost_1k_text_usd = text_prefill_20w_4k_s * 1000.0 * h100_usd_per_sec
    cost_1k_echelon_usd = sidecar_broadcast_20w_4k_s * 1000.0 * h100_usd_per_sec
    raw_32b_4k_kv_bytes = 64 * 2 * 4096 * 1024 * 2  # 64 layers * (K,V) * 4096 * 1024 * 2 bytes = 1,073,741,824 B (1 GiB!)

    peak_vram_gb = round(torch.cuda.max_memory_allocated() / (1024**3), 2)
    total_wall_s = time.perf_counter() - t0

    receipt: dict[str, Any] = {
        "schema": "playbox.l4_echelon_8b_32b_modal.v1",
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "gpu": gpu_name,
        "total_vram_gib": total_vram_gb,
        "peak_vram_gib": peak_vram_gb,
        "dtype": "torch.bfloat16",
        "models": {mid: {"hf_id": repos[mid], **model_dims[mid]} for mid in ("qwen25_05b", "llama31_8b", "qwen25_32b")},
        "hub_training": {
            "k_hub": hub.k_hub,
            "n_depth_bands": n_depth_bands,
            "k_per_band": k_band,
            "separate_kv_bands": True,
            "n_groups": n_depth_bands,
            "n_train_docs": len(trimmed_train_ctx),
            "n_grid_tokens": n_grid,
            "n_aligned_token_vectors": len(trimmed_train_ctx) * n_grid,
            "ridge_r2": ridge_r2_map,
            "biorth_skipped_nonfinite_batches": biorth_res["skipped_nonfinite"] + kl_res["skipped_nonfinite"],
            "biorth_max_residual_smax": round(max_spoke_smax, 6),
            "stage2_kl_steps": kl_steps,
            "stage2_kl_loss_start": round(kl_res["losses"][0], 4),
            "stage2_kl_loss_end": round(kl_res["losses"][-1], 4),
            "stage2_kl_wall_sec": round(kl_wall_s, 3),
            "fit_wall_sec": round(fit_wall_s, 3),
        },
        "fourth_model_o1_onboarding": {
            "hf_id": repos["smollm2_135m"],
            "held_in_r2": round(r2_smol, 4),
            "existing_05b_8b_32b_spokes_max_abs_drift": max_existing_drift,
        },
        "heldout_wikitext_eval_into_qwen25_32b": {
            "llama31_8b_to_qwen25_32b": eval_llama8_to_qwen32,
            "qwen25_05b_sidecar_pkv1_to_qwen25_32b": {
                **eval_q05_pkv1_to_qwen32,
                **wire_stats,
            },
        },
        "continual_nullspace_adaptation_qwen25_32b": {
            "expand_rank_delta_r": delta_r,
            "verdict": adapt_32b.verdict,
            "promoted": adapt_32b.promoted,
            "fp32_pre_polar_anchor_leak_frob": adapt_32b.max_orth_leak,
            "replay_kl_proxy": adapt_32b.replay_kl,
            "plasticity_ratio": adapt_32b.plasticity_ratio,
            "skipped_nonfinite": adapt_32b.skipped_nonfinite,
        },
        "swarm_broadcast_20_workers_4096tok_qwen25_32b": {
            "n_workers": n_workers,
            "context_tokens": 4096,
            "pkv1_wire_bytes": len(blob_4k),
            "raw_32b_bf16_kv_bytes": raw_32b_4k_kv_bytes,
            "wire_compression_vs_raw_32b_kv_x": round(raw_32b_4k_kv_bytes / max(1, len(blob_4k)), 2),
            "text_reprefill_20_workers_sec": round(text_prefill_20w_4k_s, 4),
            "sidecar_pkv1_broadcast_20_workers_sec": round(sidecar_broadcast_20w_4k_s, 4),
            "wall_speedup_x": round(text_prefill_20w_4k_s / max(1e-6, sidecar_broadcast_20w_4k_s), 2),
            "est_usd_per_1k_broadcasts_text_h100": round(cost_1k_text_usd, 3),
            "est_usd_per_1k_broadcasts_echelon_h100": round(cost_1k_echelon_usd, 3),
        },
        "total_wall_sec": round(total_wall_s, 2),
        "est_modal_run_cost_usd": round(total_wall_s * h100_usd_per_sec, 3),
    }
    receipt["receipt_sha256"] = _canonical_sha256(receipt)
    return receipt


@app.local_entrypoint()
def main():
    res = run_8b_32b_echelon.remote()
    out = STEER / "results/telepathy/l4_echelon_8b_32b_modal_receipt.json"
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(res, indent=2) + "\n")
    print(json.dumps(res, indent=2))

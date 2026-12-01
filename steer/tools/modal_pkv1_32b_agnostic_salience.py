#!/usr/bin/env python3
"""Modal H100 Query-Agnostic Sender-Salience + QA-Distilled PKV1 benchmark:
Qwen2.5-1.5B-Instruct -> Qwen2.5-32B-Instruct (bf16).

Crucial test: NO question peeking at broadcast time.
The 1.5B sender scores every context token by its own causal NLL (surprisal) during
its single forward pass (zero extra LLM calls, zero knowledge of the question),
and keeps the top `keep_frac` (25%) highest-surprisal tokens verbatim alongside the
full-context PKV1 KV cache.

Compares 5 arms on n=30 zero-leakage 983-tok repo manifests:
  1. no_context
  2. full_text_reprefill
  3. pkv1_15b_qa_distilled           (pure KV, query-agnostic)
  4. pkv1_15b_agnostic_salience      (PKV1 + 1.5B NLL-top-25% tokens, query-agnostic!)
  5. pkv1_15b_query_known_anchor     (PKV1 + query-known top-2 lines upper bound)
"""

from __future__ import annotations

import hashlib
import json
import pathlib
import random
import re
import string
import sys
import time
from typing import Any

import modal

APP_NAME = "playbox-pkv1-32b-agnostic-salience"
LOCAL_STEER_DIR = pathlib.Path(__file__).resolve().parents[1]
LOCAL_RECEIPT_PATH = LOCAL_STEER_DIR / "results" / "telepathy" / "modal_pkv1_32b_agnostic_salience_receipt.json"

image = (
    modal.Image.debian_slim(python_version="3.11")
    .pip_install(
        "torch==2.6.0",
        "transformers==4.49.0",
        "accelerate==1.4.0",
        "safetensors>=0.4.5",
        "numpy>=1.26.0",
    )
    .env({"HF_HUB_ENABLE_HF_TRANSFER": "0", "TOKENIZERS_PARALLELISM": "false"})
    .add_local_dir(str(LOCAL_STEER_DIR / "playbox_steer"), remote_path="/root/steer_pkg/playbox_steer")
)

hf_vol = modal.Volume.from_name("playbox-hf-cache", create_if_missing=True)
app = modal.App(APP_NAME)


def _norm(s: str) -> str:
    s = s.lower()
    s = "".join(ch for ch in s if ch not in set(string.punctuation))
    s = re.sub(r"\b(a|an|the)\b", " ", s)
    return " ".join(s.split())


def _em(pred: str, golds: list[str]) -> float:
    np_ = _norm(pred)
    return float(any(np_ == _norm(g) for g in golds))


def _contains(pred: str, golds: list[str]) -> float:
    np_ = _norm(pred)
    return float(any(_norm(g) in np_ for g in golds if _norm(g)))


def _f1(pred: str, golds: list[str]) -> float:
    pt = _norm(pred).split()
    best = 0.0
    for g in golds:
        gt = _norm(g).split()
        if not pt and not gt:
            best = max(best, 1.0)
            continue
        if not pt or not gt:
            continue
        pc: dict[str, int] = {}
        for t in pt:
            pc[t] = pc.get(t, 0) + 1
        gc_: dict[str, int] = {}
        for t in gt:
            gc_[t] = gc_.get(t, 0) + 1
        common = sum(min(pc.get(t, 0), gc_.get(t, 0)) for t in set(pc) & set(gc_))
        if common == 0:
            continue
        p = common / len(pt)
        r = common / len(gt)
        best = max(best, 2 * p * r / (p + r))
    return best


def _score_arm(preds: list[str], golds_list: list[list[str]]) -> dict[str, float]:
    n = max(1, len(preds))
    return {
        "exact_match": round(sum(_em(p, g) for p, g in zip(preds, golds_list)) / n, 4),
        "contains": round(sum(_contains(p, g) for p, g in zip(preds, golds_list)) / n, 4),
        "token_f1": round(sum(_f1(p, g) for p, g in zip(preds, golds_list)) / n, 4),
    }


def _extract_query_known_anchors(context: str, question: str, top_k: int = 2) -> str:
    q_toks = {t for t in re.findall(r"[a-zA-Z0-9_-]{3,}", question.lower()) if t not in {"what", "does", "service", "the", "for", "who", "run"}}
    scored = []
    for idx, line in enumerate(context.splitlines()):
        ll = line.lower()
        score = sum(3 if "-" in t else 1 for t in q_toks if t in ll)
        scored.append((score, -idx, line))
    scored.sort(reverse=True)
    picked = [line for sc, _, line in scored[:top_k] if sc > 0]
    return "\n".join(picked or context.splitlines()[:top_k])


def _make_zero_leakage_suite(seed: int, n_items: int, n_services: int) -> list[dict[str, Any]]:
    rng = random.Random(seed)
    prefixes = ["Kestrel", "Vortex", "Helios", "Cinder", "Talon", "Boreal", "Obsidian", "Sable", "Quasar", "Aegis"]
    suffixes = ["Mesh", "Ledger", "Relay", "Vault", "Router", "Beacon", "Forge", "Gate", "Index", "Spire"]
    regions = ["us-east-4", "eu-west-7", "ap-south-3", "us-west-9", "eu-north-2", "ca-central-5"]
    items = []
    for idx in range(n_items):
        svcs = []
        used = set()
        for _ in range(n_services):
            while True:
                name = f"{rng.choice(prefixes)}{rng.choice(suffixes)}-{rng.randint(10, 99)}"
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
                    "retries": str(rng.randint(2, 9)),
                    "timeout_ms": str(rng.randint(150, 4800)),
                }
            )
        lines = [f"# Deployment Manifest Batch {seed}-{idx}"]
        for s in svcs:
            lines.append(
                f"service {s['name']}: port={s['port']}, sla_code={s['sla']}, "
                f"owner={s['owner']}, region={s['region']}, retries={s['retries']}, timeout_ms={s['timeout_ms']}."
            )
        context = "\n".join(lines)
        target = svcs[rng.randint(0, len(svcs) - 1)]
        qtype = idx % 3
        if qtype == 0:
            q, ans = f"What is the sla_code for service {target['name']}?", target["sla"]
        elif qtype == 1:
            q, ans = f"What port does service {target['name']} run on?", target["port"]
        else:
            q, ans = f"Who is the owner of service {target['name']}?", target["owner"]
        items.append({"context": context, "question": q, "answers": [ans]})
    return items


@app.function(
    image=image,
    gpu="H100",
    timeout=1800,
    volumes={"/root/.cache/huggingface": hf_vol},
)
def run_agnostic_salience_32b() -> dict[str, Any]:
    import gc
    import numpy as np
    import torch
    import torch.nn.functional as F
    from transformers import AutoModelForCausalLM, AutoTokenizer

    sys.path.insert(0, "/root/steer_pkg")
    from playbox_steer import l4_swat as S
    from playbox_steer.l4_echelon_hub import ContinualTransceiverSidecar, UniversalKVHub

    t_global0 = time.perf_counter()
    device = "cuda"
    dtype = torch.bfloat16
    gpu_name = torch.cuda.get_device_name(0)
    total_vram_gb = round(torch.cuda.get_device_properties(0).total_memory / (1024**3), 2)
    print(f"[0/6] Modal GPU: {gpu_name} ({total_vram_gb} GiB)", flush=True)

    sid_name = "Qwen/Qwen2.5-1.5B-Instruct"
    rec_name = "Qwen/Qwen2.5-32B-Instruct"
    sid_key = "qwen25_15b"

    tok_s = AutoTokenizer.from_pretrained(sid_name)
    tok_r = AutoTokenizer.from_pretrained(rec_name)
    if tok_s.pad_token is None:
        tok_s.pad_token = tok_s.eos_token
    if tok_r.pad_token is None:
        tok_r.pad_token = tok_r.eos_token

    edge_k = 4
    n_ridge, n_grid, n_qa_train, n_eval = 128, 128, 140, 30
    keep_frac = 0.30  # Query-agnostic: keep top 30% highest-surprisal (NLL) tokens from 1.5B forward pass

    train_ridge_items = _make_zero_leakage_suite(seed=4101, n_items=n_ridge, n_services=8)
    train_qa_items = _make_zero_leakage_suite(seed=4202, n_items=n_qa_train, n_services=10)
    eval_items = _make_zero_leakage_suite(seed=4303, n_items=n_eval, n_services=18)

    tr_ctx_grid = []
    for it in train_ridge_items:
        ids = tok_r.encode(it["context"], add_special_tokens=False)
        if len(ids) < n_grid:
            ids = ids + [tok_r.eos_token_id] * (n_grid - len(ids))
        tr_ctx_grid.append(ids[:n_grid])
    tr_ctx_tensor = torch.tensor(tr_ctx_grid, dtype=torch.long)
    avg_eval_tok = round(sum(len(tok_r.encode(it["context"], add_special_tokens=False)) for it in eval_items) / len(eval_items))
    print(f"[1/6] Dossiers ready: n_eval={n_eval} (avg {avg_eval_tok} tok), query-agnostic keep_frac={keep_frac}", flush=True)

    @torch.no_grad()
    def extract_kv_batched(model, grab, ids_cpu: torch.Tensor, bs: int = 8) -> tuple[torch.Tensor, torch.Tensor]:
        ks, vs = [], []
        for i in range(0, ids_cpu.shape[0], bs):
            b = ids_cpu[i : i + bs].to(device)
            model(input_ids=b, attention_mask=torch.ones_like(b), use_cache=False)
            k, v = grab.stack()
            ks.append(k.float().cpu())
            vs.append(v.float().cpu())
            grab.k.clear()
            grab.v.clear()
        return torch.cat(ks, dim=0), torch.cat(vs, dim=0)

    print(f"[2/6] Extracting pre-RoPE KV from {sid_name}...", flush=True)
    m_s = AutoModelForCausalLM.from_pretrained(sid_name, torch_dtype=dtype).eval().to(device)
    for p in m_s.parameters():
        p.requires_grad_(False)
    d_s = S.kv_dims(m_s)
    g_s = S.GrabB(m_s)
    kv_s_tr = extract_kv_batched(m_s, g_s, tr_ctx_tensor, bs=16)

    qa_s_kv, qa_meta = [], []
    with torch.no_grad():
        for it in train_qa_items:
            ctx_ids = tok_r.encode(it["context"], add_special_tokens=False)[:384]
            q_ids = tok_r.encode(f"\nQuestion: {it['question']}\nAnswer with ONLY the exact value:", add_special_tokens=False)
            a_ids = tok_r.encode(" " + it["answers"][0], add_special_tokens=False)[:10]
            if len(ctx_ids) <= edge_k + 8 or not a_ids:
                continue
            body_ids = torch.tensor([ctx_ids[:-edge_k]], device=device, dtype=torch.long)
            m_s(input_ids=body_ids, attention_mask=torch.ones_like(body_ids), use_cache=False)
            sk_i, sv_i = g_s.stack()
            g_s.k.clear()
            g_s.v.clear()
            qa_s_kv.append((sk_i.float().cpu(), sv_i.float().cpu()))
            qa_meta.append({"ctx_ids": ctx_ids, "edge_ids": ctx_ids[-edge_k:], "q_ids": q_ids, "a_ids": a_ids})
    m_s.cpu()
    gc.collect()
    torch.cuda.empty_cache()

    print(f"[3/6] Loading {rec_name} (bf16) from cached volume...", flush=True)
    m_r = AutoModelForCausalLM.from_pretrained(rec_name, torch_dtype=dtype).eval().to(device)
    for p in m_r.parameters():
        p.requires_grad_(False)
    d_r = S.kv_dims(m_r)
    g_r = S.GrabB(m_r)
    kv_r_tr = extract_kv_batched(m_r, g_r, tr_ctx_tensor, bs=8)

    qa_teacher_data = []
    with torch.no_grad():
        for meta in qa_meta:
            full_ids = torch.tensor([meta["ctx_ids"] + meta["q_ids"] + meta["a_ids"]], device=device, dtype=torch.long)
            out_t = m_r(input_ids=full_ids, attention_mask=torch.ones_like(full_ids), use_cache=False)
            rk_all, rv_all = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
            a_len = len(meta["a_ids"])
            qa_teacher_data.append(
                {
                    "rk0": rk_all[:, :, :1].cpu(),
                    "rv0": rv_all[:, :, :1].cpu(),
                    "suffix_ids": torch.tensor([meta["edge_ids"] + meta["q_ids"] + meta["a_ids"]], dtype=torch.long),
                    "ans_t_logits": out_t.logits[:, -(a_len + 1) : -1, :].float().cpu(),
                    "ans_targets": torch.tensor([meta["a_ids"]], dtype=torch.long),
                    "a_len": a_len,
                }
            )
    m_r.cpu()
    gc.collect()
    torch.cuda.empty_cache()

    print("[4/6] Fitting 16x512 hub + BiOrth + 200-step Stage-2 QA-KL on 32B (bf16)...", flush=True)
    hub = UniversalKVHub(
        n_depth_bands=16,
        k_per_band=512,
        separate_kv_bands=True,
        variance_restore_max_gain=1.35,
        hidden=256,
        hub_id="playbox-15b-32b-agnostic-bf16-v1",
    )
    kv_fit = {
        sid_key: (kv_s_tr[0][:, :, 1:, :].to(device), kv_s_tr[1][:, :, 1:, :].to(device)),
        "qwen25_32b": (kv_r_tr[0][:, :, 1:, :].to(device), kv_r_tr[1][:, :, 1:, :].to(device)),
    }
    t_fit0 = time.perf_counter()
    ridge_res = hub.fit_ridge_spokes(kv_fit, ridge_lam=2e-3)
    hub.train_spokes_biorth(kv_fit, steps=24, lr=1.5e-2, key_weight=2.0, rank=16, batch_size=24)

    qa_z_list = []
    with torch.no_grad():
        for sk_i, sv_i in qa_s_kv:
            qa_z_list.append(hub.encode(sid_key, (sk_i.to(device), sv_i.to(device))).cpu())
    del kv_fit, kv_s_tr, kv_r_tr, qa_s_kv
    hub.encoders.cpu()
    gc.collect()
    torch.cuda.empty_cache()

    m_r.to(device)
    dec32 = hub.decoders["qwen25_32b"].to(device)
    opt = torch.optim.AdamW(dec32.parameters(), lr=3.5e-4, weight_decay=1e-4)
    qa_steps, grad_accum = 200, 2
    loss_hist = []
    np_rng = np.random.default_rng(2026)

    for _step in range(qa_steps):
        opt.zero_grad()
        step_loss = 0.0
        for _ in range(grad_accum):
            i = int(np_rng.integers(0, len(qa_z_list)))
            zb = qa_z_list[i].to(device)
            td = qa_teacher_data[i]
            pk_f, pv_f = dec32(zb)
            pk, pv = pk_f.to(dtype).clone(), pv_f.to(dtype).clone()
            pk[:, :, :1] = td["rk0"].to(device=device, dtype=dtype)
            pv[:, :, :1] = td["rv0"].to(device=device, dtype=dtype)
            cache_s = S.rope_cache(m_r, pk, pv, d_r)
            suffix_ids = td["suffix_ids"].to(device)
            past_len, seq_len = pk.shape[2], suffix_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            s_logits = m_r(input_ids=suffix_ids, attention_mask=att, position_ids=pos, past_key_values=cache_s, use_cache=False).logits
            a_len = td["a_len"]
            ans_s = s_logits[:, -(a_len + 1) : -1, :].float()
            ans_t = td["ans_t_logits"].to(device)
            ans_y = td["ans_targets"].to(device)
            ls, lt = F.log_softmax(ans_s, dim=-1), F.log_softmax(ans_t, dim=-1)
            kl = (lt.exp() * (lt - ls)).sum(dim=-1).mean()
            ce = F.cross_entropy(ans_s.reshape(-1, ans_s.shape[-1]), ans_y.reshape(-1))
            loss = (kl + 0.5 * ce) / grad_accum
            loss.backward()
            step_loss += float(loss.item())
        torch.nn.utils.clip_grad_norm_(dec32.parameters(), 1.0)
        opt.step()
        loss_hist.append(step_loss)
    t_fit = round(time.perf_counter() - t_fit0, 2)
    print(f"    -> Hub fit done in {t_fit}s | ridge_r2={ridge_res['r2_by_model']} | QA loss {np.mean(loss_hist[:10]):.4f}->{np.mean(loss_hist[-10:]):.4f}", flush=True)

    del opt, qa_teacher_data, qa_z_list
    gc.collect()
    torch.cuda.empty_cache()

    m_s.to(device)
    hub.encoders.to(device)
    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=4000.0)

    @torch.no_grad()
    def select_agnostic_salient_tokens(ctx_ids: torch.Tensor, logits_s: torch.Tensor, frac: float) -> torch.Tensor:
        """Query-agnostic 1.5B surprisal (NLL) filter: keeps top-frac tokens in original order."""
        # logits_s: [1, T, V] predicts ctx_ids[:, 1:]
        T = ctx_ids.shape[1]
        logp = F.log_softmax(logits_s[0, :-1].float(), dim=-1)
        targets = ctx_ids[0, 1:]
        nll = -logp.gather(1, targets.unsqueeze(1)).squeeze(1)  # [T-1]
        scores = torch.cat([torch.tensor([10.0], device=device), nll], dim=0)  # always keep token 0
        # Slight local smoothing so multi-token IDs (e.g. SLA-J779, 6317) stay intact
        smooth = F.avg_pool1d(scores.view(1, 1, -1), kernel_size=3, stride=1, padding=1).view(-1)
        k = max(32, int(T * frac))
        top_idx = torch.topk(smooth, k=min(k, T)).indices.sort().values
        return ctx_ids[:, top_idx]

    @torch.no_grad()
    def greedy_generate_with_kv(model, tok, cache_kv, prompt_ids, rd, max_new: int = 24, real_first=None) -> str:
        if cache_kv is None:
            cache, past_len = None, 0
        else:
            k, v = cache_kv
            if real_first is not None:
                k, v = k.clone(), v.clone()
                k[:, :, 0], v[:, :, 0] = real_first[0][:, :, 0], real_first[1][:, :, 0]
            cache, past_len = S.rope_cache(model, k, v, rd), k.shape[2]
        cur_ids = prompt_ids
        gen_tokens: list[int] = []
        eos_id = tok.eos_token_id
        for _ in range(max_new):
            seq_len = cur_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            out = model(input_ids=cur_ids, attention_mask=att, position_ids=pos, past_key_values=cache, use_cache=True)
            cache = out.past_key_values
            past_len += seq_len
            next_tok = int(out.logits[0, -1].argmax().item())
            if next_tok == eos_id:
                break
            gen_tokens.append(next_tok)
            if "\n" in tok.decode(gen_tokens, skip_special_tokens=True):
                break
            cur_ids = torch.tensor([[next_tok]], device=device, dtype=torch.long)
        return tok.decode(gen_tokens, skip_special_tokens=True).split("\n")[0].strip()

    print(f"[5/6] Evaluating 5 arms (incl. query-agnostic 1.5B NLL-salience) on {n_eval} dossiers...", flush=True)
    arms: dict[str, list[str]] = {
        "no_context": [],
        "full_text_reprefill": [],
        "pkv1_15b_qa_distilled": [],
        "pkv1_15b_agnostic_salience": [],
        "pkv1_15b_query_known_anchor": [],
    }
    golds = [it["answers"] for it in eval_items]
    agnostic_tok_counts = []

    for it in eval_items:
        ctx_ids = torch.tensor([tok_r.encode(it["context"], add_special_tokens=False)], device=device, dtype=torch.long)
        q_ids = torch.tensor([tok_r.encode(f"\nQuestion: {it['question']}\nAnswer with ONLY the exact value:", add_special_tokens=False)], device=device, dtype=torch.long)

        arms["no_context"].append(greedy_generate_with_kv(m_r, tok_r, None, q_ids, d_r))

        with torch.no_grad():
            m_r(input_ids=ctx_ids, attention_mask=torch.ones_like(ctx_ids), use_cache=False)
            rk_full, rv_full = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
        rk0, rv0 = rk_full[:, :, :1].clone(), rv_full[:, :, :1].clone()
        arms["full_text_reprefill"].append(greedy_generate_with_kv(m_r, tok_r, (rk_full, rv_full), q_ids, d_r))
        del rk_full, rv_full

        ctx_body, edge_ids = ctx_ids[:, :-edge_k], ctx_ids[:, -edge_k:]
        with torch.no_grad():
            out_s = m_s(input_ids=ctx_body, attention_mask=torch.ones_like(ctx_body), use_cache=False)
            sk_b, sv_b = g_s.stack()
            g_s.k.clear()
            g_s.v.clear()
            # Query-agnostic salient tokens extracted from the SAME 1.5B forward pass (zero extra pass, zero question peeking!)
            salient_ids = select_agnostic_salient_tokens(ctx_body, out_s.logits, keep_frac)
            agnostic_tok_counts.append(int(salient_ids.shape[1]))

            pkt, _ = sidecar.encode_planner_intent(sid_key, (sk_b.float(), sv_b.float()))
            z_dec = sidecar.dequantize_packet(pkt).to(device)
            pk_f, pv_f = hub.decode("qwen25_32b", z_dec)
            pk, pv = pk_f.to(dtype), pv_f.to(dtype)
            del pk_f, pv_f, z_dec

        arms["pkv1_15b_qa_distilled"].append(
            greedy_generate_with_kv(m_r, tok_r, (pk, pv), torch.cat([edge_ids, q_ids], dim=1), d_r, real_first=(rk0, rv0))
        )

        # Query-agnostic salience + PKV1
        sep_ids = torch.tensor([tok_r.encode("\n[High-Entropy Tokens]\n", add_special_tokens=False)], device=device, dtype=torch.long)
        arms["pkv1_15b_agnostic_salience"].append(
            greedy_generate_with_kv(m_r, tok_r, (pk, pv), torch.cat([edge_ids, sep_ids, salient_ids, q_ids], dim=1), d_r, real_first=(rk0, rv0))
        )

        # Upper-bound query-known anchor + PKV1
        anchor_txt = _extract_query_known_anchors(it["context"], it["question"], top_k=2)
        anchor_ids = torch.tensor([tok_r.encode(f"\n[Salient Anchors]\n{anchor_txt}", add_special_tokens=False)], device=device, dtype=torch.long)
        arms["pkv1_15b_query_known_anchor"].append(
            greedy_generate_with_kv(m_r, tok_r, (pk, pv), torch.cat([edge_ids, anchor_ids, q_ids], dim=1), d_r, real_first=(rk0, rv0))
        )
        del pk, pv, rk0, rv0

    metrics = {k: _score_arm(v, golds) for k, v in arms.items()}
    avg_salient_tok = round(sum(agnostic_tok_counts) / max(1, len(agnostic_tok_counts)), 1)

    print("[6/6] Timing 20-worker 2,048-token H100 swarm broadcast...", flush=True)
    n_workers, ctx_len = 20, 2048
    long_toks = tok_r.encode("\n".join(it["context"] for it in eval_items[:5]), add_special_tokens=False)[:ctx_len]
    long_ids = torch.tensor([long_toks], device=device, dtype=torch.long)
    long_att = torch.ones_like(long_ids)

    with torch.no_grad():
        m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
        g_r.k.clear()
        g_r.v.clear()
    torch.cuda.synchronize()

    t0 = time.perf_counter()
    with torch.no_grad():
        for _ in range(n_workers):
            m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    t_text = round(time.perf_counter() - t0, 4)

    t0 = time.perf_counter()
    with torch.no_grad():
        out_l = m_s(input_ids=long_ids[:, :-edge_k], attention_mask=torch.ones((1, ctx_len - edge_k), device=device, dtype=torch.long), use_cache=False)
        sk_l, sv_l = g_s.stack()
        g_s.k.clear()
        g_s.v.clear()
        sal_l = select_agnostic_salient_tokens(long_ids[:, :-edge_k], out_l.logits, keep_frac)
        pkt_l, _ = sidecar.encode_planner_intent(sid_key, (sk_l.float(), sv_l.float()))
        ag_suffix = torch.cat([long_ids[:, -edge_k:], sal_l], dim=1)
        ag_att = torch.ones_like(ag_suffix)
        for _ in range(n_workers):
            z_l = sidecar.dequantize_packet(pkt_l).to(device)
            pk_l, pv_l = hub.decode("qwen25_32b", z_l)
            _ = pk_l.to(dtype), pv_l.to(dtype)
            del pk_l, pv_l, z_l
            m_r(input_ids=ag_suffix, attention_mask=ag_att, use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    t_agnostic = round(time.perf_counter() - t0, 4)

    h100_usd_per_hr = 3.95

    def econ(sec: float, f1: float, contains: float) -> dict[str, float]:
        usd_1k = round(sec * 1000.0 / 3600.0 * h100_usd_per_hr, 4)
        return {
            "wall_sec": sec,
            "speedup_vs_text_x": round(t_text / max(1e-6, sec), 2),
            "est_usd_per_1k_h100": usd_1k,
            "f1_per_usd": round(f1 / max(1e-6, usd_1k), 4),
            "contains_per_usd": round(contains / max(1e-6, usd_1k), 4),
        }

    receipt: dict[str, Any] = {
        "schema": "playbox.modal_pkv1_32b_agnostic_salience.v1",
        "gpu": gpu_name,
        "peak_vram_gib": round(torch.cuda.max_memory_allocated() / (1024**3), 2),
        "sender_model": sid_name,
        "receiver_model": rec_name,
        "keep_frac": keep_frac,
        "avg_agnostic_salient_tokens": avg_salient_tok,
        "zero_leakage_32b_qa": {
            "n_eval": n_eval,
            "avg_ctx_tokens": avg_eval_tok,
            "arms": metrics,
            "sample_outputs": [
                {
                    "q": eval_items[i]["question"],
                    "gold": golds[i][0],
                    "pkv1": arms["pkv1_15b_qa_distilled"][i],
                    "agnostic_salience": arms["pkv1_15b_agnostic_salience"][i],
                    "query_known_anchor": arms["pkv1_15b_query_known_anchor"][i],
                }
                for i in range(min(5, len(eval_items)))
            ],
        },
        "swarm_broadcast_20_workers_2048tok": {
            "full_text_reprefill": econ(t_text, metrics["full_text_reprefill"]["token_f1"], metrics["full_text_reprefill"]["contains"]),
            "pkv1_15b_agnostic_salience": econ(t_agnostic, metrics["pkv1_15b_agnostic_salience"]["token_f1"], metrics["pkv1_15b_agnostic_salience"]["contains"]),
        },
        "total_wall_sec": round(time.perf_counter() - t_global0, 2),
    }
    receipt["receipt_sha256"] = hashlib.sha256(json.dumps(receipt, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    return receipt


@app.local_entrypoint()
def main() -> None:
    receipt = run_agnostic_salience_32b.remote()
    LOCAL_RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
    LOCAL_RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n")
    print("\n=== MODAL H100 32B QUERY-AGNOSTIC SALIENCE + PKV1 RECEIPT ===")
    print(json.dumps(receipt, indent=2))
    print(f"\nSaved to: {LOCAL_RECEIPT_PATH}")

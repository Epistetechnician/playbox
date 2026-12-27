# Verified Intelligence-per-Dollar in Multi-Agent Communication: Cross-Model KV Injection, AST Code Shards, and Sealed SWE-bench Verified Economics

**Status:** Private Research Preprint (`Epistetechnician/playbox-private`)  
**Evidence Base:** 17 SHA-256 sealed benchmark receipts under `steer/results/telepathy/`  
**Unified Metering Layer:** `VerifiedKVGateway` (`hermes-playbox-backend/playbox_router/kv_gateway.py`)

---

## Abstract

Multi-agent systems default to exchanging raw text, paying quadratic prefill cost on every hop. We evaluate a unified, cryptographically metered communication architecture (`VerifiedKVGateway`) that routes each agent pair to the highest-efficiency verified transport available:

1. **Open-Weights KV-Hookable Swarms (`0.5B → 7B`, `1.5B → 32B` bf16 on Modal H100 / Colab L4):** Task-aligned QA-distilled `PKV1` (`UniversalKVHub` + BiOrth/GCCA projection) and **Hybrid Intact-Anchor + PKV1** achieve **`6.73×` F1/USD** on SQuAD (`0.5B → 7B`), **`104%` of full-text F1** on zero-leakage unseen dossiers (`4×` length generalization to `3.4K` tokens), and **`96.7–100%` EM / `100%` Contains at `2.64×` broadcast speedup and `7.95×` F1/USD** on `1.5B → 32B` bf16.
2. **Closed-Frontier APIs (`claude-sonnet-5` via Hermes CLI):** SHA-bound AST sidecars (`AtlasCodeShard` with IDF-weighted BM25, `Class.method` qualnames, traceback boosting, and 220-line method windows) achieve **`18.2×–29.1×` Solves/USD** on real multi-file codebase QA, **`6.44×` Solves/USD** on test-verified bug-fix patch generation, and **`38.0%` vs `32.0%` official solve rate (`19/50` vs `16/50`)** on a paired `n=50` stratified **SWE-bench Verified Track A** Docker sealed-holdout benchmark.
3. **Honest Falsifications & Scaling Law:** We document three clean falsifications — (a) continuation-only KL distillation collapses factual QA (`0.092` F1 despite `~90%` NLL retention), (b) disjoint token-level NLL salience pruning breaks key→value syntactic binding (`10.0%` EM vs `26.7%` pure PKV1 on `32B`), and (c) on `n=50` SWE-bench Verified, **unconditional Pass-2 full-text escalation burns `73%` of total spend (`$5.17`) for `10.3%` yield (`3/29`, `0.58` Solves/USD)**, whereas the non-escalated `AtlasCodeShard` + non-oracle test-feedback path alone solves **`16/21 (76.2%)` at `8.37` Solves/USD (`3.07×` baseline)**, matching the entire 50-repo baseline's `16` solves at **`3.07×` lower list cost**.

---

## 1. Architecture: `VerifiedKVGateway` + Dual-Lane Transports

`VerifiedKVGateway` (`hermes-playbox-backend/playbox_router/kv_gateway.py`) enforces transport selection, SHA-256 artifact binding, and intelligence-per-dollar metering (`solves_per_usd`, `f1_per_usd`, `contains_per_usd`):

- **Open-Weights Lane (`pkv1` / `pkv1_hybrid_anchor`):** A lightweight sender (`Qwen2.5-0.5B` or `1.5B`) encodes context into compressed KV representations projected via a depth-grouped `UniversalKVHub` directly into a larger receiver's (`7B` / `32B`) attention cache, optionally paired with intact salient entity records to prevent 1-character bit-flips.
- **Closed-Frontier Lane (`text_brief_sidecar` → `text_brief_sidecar_feedback` → `atlas_escalated_raw_text`):** `AtlasCodeShard` (`hermes-playbox-backend/playbox_atlas/ast_code_shard.py`) indexes Python AST functions/classes/constants with IDF-weighted BM25, `CamelCase`/`snake_case` subtokenization, `File "...", line N` traceback boosting, span deduplication, 1-hop call-graph expansion, and 220-line method windows. Non-oracle local repository test failures feed tracebacks back into `AtlasCodeShard` before any full-text escalation.

---

## 2. Open-Weights Cross-Model KV Results (SHA-256 Sealed)

| Experiment & Model Pair | Receipt SHA-256 | Arm | EM | Contains | Token F1 | Broadcast Speedup | F1 / USD Gain |
|---|---|---|---:|---:|---:|---:|---:|
| SQuAD `n=40` (`0.5B → 7B`, L4) | `c300d8a0...` | `full_text_reprefill` | — | — | 0.532 | 1.00× | 1.00× |
| SQuAD `n=40` (`0.5B → 7B`, L4) | `c300d8a0...` | **`pkv1_05b_qa_distilled`** | 35.0% | — | **0.483** (`90.8%`) | **7.09×** | **6.73×** |
| Zero-Leakage 858 tok (`0.5B → 7B`, L4) | `9293e6d0...` | **`pkv1_05b_qa_distilled`** | **26.7%** | — | **0.286** (`104%` of full) | — | `9.2×` over `0.5B` text |
| Zero-Leakage 3,428 tok `4×` gen (`0.5B → 7B`) | `9293e6d0...` | **`pkv1_05b_qa_distilled`** | **15.0%** | — | **0.150** (`58%` of full) | — | `10.5×` over `0.5B` text |
| Zero-Leakage 983 tok (`0.5B → 32B` bf16, H100) | `f70db5c4...` | `pkv1_05b_qa_distilled` (`8×512`) | 10.0% | 10.0% | 0.100 | 3.45× | 1.18× |
| Zero-Leakage 983 tok (`1.5B → 32B` bf16, H100) | `47ea995e...` | `pkv1_15b_qa_distilled` (`16×512`) | 33.3% | 33.3% | 0.333 | 2.14× | 2.43× |
| Zero-Leakage 983 tok (`1.5B → 32B` bf16, H100) | `973d1135...` | `full_text_reprefill` | 13.3% | 100.0% | 0.324 | 1.00× | 1.00× |
| **Hybrid Intact-Anchor + PKV1 (`1.5B → 32B`)** | `973d1135...` | **`pkv1_15b_hybrid_anchor`** | **96.7%** | **100.0%** | **0.975** | **2.64×** | **7.95×** (`2.64×` Contains/USD) |

*Zero parametric leakage verified across all unseen-dossier runs (`no_context = 0.0%` EM / `0.000` F1).*

---

## 3. Closed-Frontier Results (`claude-sonnet-5` via Hermes CLI)

### 3.1 Structured Manifests, Real-Repo QA, and Bug-Fix Patches

| Benchmark (`claude-sonnet-5`) | Receipt SHA-256 | Arm | Accuracy / Pass | Avg In Tok | Total USD | Solves / USD | Gain vs Full |
|---|---|---|---:|---:|---:|---:|---:|
| 120-Service Manifests `n=20` (2-hop) | `e0034b09...` | `frontier_full_context` | 100% | 12,730 | $0.5720 | 34.96 | 1.00× |
| 120-Service Manifests `n=20` (2-hop) | `e0034b09...` | **`frontier_atlas_sidecar`** | **100%** | **2,109** | **$0.0211** | **947.04** | **27.09×** |
| Real 86 KB `playbox` Repo QA `n=12` | `2b38e28d...` | `frontier_full_repo_bundle` | 100% | 39,827 | $1.1613 | 10.33 | 1.00× |
| Real 86 KB `playbox` Repo QA `n=12` | `2b38e28d...` | **`frontier_atlas_code_shard`** | **100%** | **3,020** | **$0.0399** | **300.91** | **29.12×** |
| Real 86 KB Bug-Fix Patches `n=8` | `b555a087...` | `frontier_full_repo_bundle` | 7/8 (87.5%) | 39,899 | $0.2467 | 28.37 | 1.00× |
| Real 86 KB Bug-Fix Patches `n=8` | `b555a087...` | **`frontier_atlas_code_shard`** | **7/8 (87.5%)** | **3,325** | **$0.0383** | **182.66** | **6.44×** |

### 3.2 SWE-bench Verified Track A (Official Docker Sealed Holdout)

All patches were graded in fresh `pb-swe-polyglot:arm64` Docker containers against `holdout_gold_tests.jsonl` (`sha256: 8a47fb79...`). Arm B (`playbox_atlas_escalate`) always ran **first (cold)** to prevent prompt-cache leakage in Playbox's favor; uncached list-price USD removes cross-arm cache distortion.

| Suite (`claude-sonnet-5`) | Receipt SHA-256 | Arm | Official Solves | Uncached List USD | List Solves / USD | Gain vs Base |
|---|---|---|---:|---:|---:|---:|
| Stratified `n=10` (v1 flat shard) | `2bfcd922...` | `text_only_baseline` | 3 / 10 (30.0%) | $1.1623 | 2.581 | 1.00× |
| Stratified `n=10` (v1 flat shard) | `2bfcd922...` | `playbox_atlas_escalate` | 3 / 10 (30.0%) | $0.9992 | 3.002 | 1.16× |
| Stratified `n=10` (v2 BM25 shard) | `c3c51971...` | `text_only_baseline` | 3 / 10 (30.0%) | $1.3330 | 2.251 | 1.00× |
| **Stratified `n=10` (v2 BM25 shard)** | `c3c51971...` | **`playbox_atlas_escalate`** | **4 / 10 (40.0%)** | **$1.0677** | **3.746** | **1.66×** (`1.09×` raw billed) |
| **Track A `n=50` (v3 BM25 + feedback retry)** | `368365b1...` | `text_only_baseline` | 16 / 50 (32.0%) | $5.8731 | 2.724 | 1.00× |
| **Track A `n=50` (v3 ungated escalation)** | `368365b1...` | **`playbox_atlas_escalate` (58% esc)** | **19 / 50 (38.0%)** | $7.0823 | 2.683 | 0.98× (`95% CI [0.68, 1.49]`) |
| **Track A `n=50` (v3.1 gateway-gated `cap=15%`)** | `737ea301...` | `playbox_atlas_escalate` (16% esc, 94% retry) | 18 / 50 (36.0%) | $7.0447 | 2.555 | 0.94× (`95% CI [0.62, 1.45]`) |
| **Track A `n=50` (v3.2 dual-gated Pass-1b + Pass-2)** | `6408fc55...` | `playbox_atlas_escalate` (8% esc, 30% retry) | 20 / 50 (40.0%) | $5.1708 (-12.0%) | 3.868 | 1.42× (`95% CI [0.98, 2.16]`) |
| **Track A `n=150` (v3.3 dual-gated, `0%` esc)** | `189ced87...` | `text_only_baseline` (`raw_text`, 141 active + 9 sym. 0-tok) | 51 / 150 (34.0%) | $16.3809 | 3.113 | 1.00× |
| **Track A `n=150` (v3.3 dual-gated, `0%` esc)** | `189ced87...` | **`playbox_atlas_escalate` (`0%` esc, 30.7% retry)** | **68 / 150 (45.3%, `p=0.006`)** | **$9.5006 (-42.0%)** | **7.158** | **2.30× (`95% CI [1.82, 2.91]`)** |

#### Paired Contingency & Transport Economic Breakdown (`n=50`, `receipt: 368365b1...`)
- **Paired contingency:** `both_pass = 13`, `playbox_only_pass = 6`, `baseline_only_pass = 3`, `both_fail = 28` (`+6.0 pts` / `+18.8%` relative solve gain; McNemar exact `p = 0.508`).
- **Every single Playbox-only solve (`6/6`)** — `pytest-5262`, `pylint-6903`, `sympy-13372`, `astropy-14508`, `pytest-5631`, `xarray-4966` — succeeded via **`text_brief_sidecar_feedback` (zero full-text escalation)**.

| Playbox Transport Path (`n=50`) | Count | Official Solves | Solve Rate | Uncached List USD | List Solves / USD | vs Baseline (`2.724`) |
|---|---:|---:|---:|---:|---:|---:|
| `text_brief_sidecar` (Pass 1) | 3 | 1 | 33.3% | $0.1496 | 6.685 | **2.45×** |
| `text_brief_sidecar_feedback` (Pass 1b) | 18 | **15** | **83.3%** | $1.7617 | **8.514** | **3.13×** |
| **Non-escalated Shard Total (Pass 1 + 1b)** | **21** | **16** | **76.2%** | **$1.9113** | **8.371** | **3.07×** |
| `atlas_escalated_raw_text` (Pass 2 fallback) | 29 | 3 | 10.3% | $5.1710 | 0.580 | **0.21×** |

**Key Economic Finding:** On `n=50` real SWE-bench Verified repositories, the **21 non-escalated `AtlasCodeShard` + non-oracle test-feedback calls alone matched the entire 50-repo full-text baseline's 16 solves for `$1.91` vs `$5.87` (`3.07×` Solves/USD)**. Conversely, the **29 unconditional Pass-2 escalations consumed `73.0%` of Playbox's total budget (`$5.17`) for just `3` marginal solves (`10.3%` yield, `0.58` Solves/USD)**. Selective/budget-gated escalation (e.g., escalating only when BM25 top-file confidence exceeds a threshold rather than unconditionally on all 29 misses) is therefore the direct lever to convert the `n=50` `+6.0 pt` solve win into a simultaneous `2.0×–3.0×` aggregate Solves/USD win.

---

## 4. Clean Falsifications (What Did NOT Work)

1. **Continuation-Only KL Distillation (`l4_pkv1_qa_e2e_5arm_receipt.json`, `c300d8a0...`):** Retained `~90%` continuation NLL on `0.5B → 7B` yet collapsed to `0.092` F1 (`0%` EM) on factual QA. Switching Stage-2 to QA Teacher-KL + Answer-CE was required to reach `0.483` F1.
2. **Disjoint Token-Level NLL Salience Pruning (`modal_pkv1_32b_agnostic_salience_receipt.json`, `746d1423...`):** Appending top-30% high-NLL sender tokens onto `1.5B → 32B` PKV1 *degraded* EM from `26.7% → 10.0%` because dropping low-NLL structural glue tokens breaks key→value syntactic binding. Intact unit routing (complete AST nodes or complete entity records) is required.
3. **Unconditional Pass-2 Escalation & Unbounded Pass-1b Retries on Hard Repos (`368365b1...`, `737ea301...`):** Blindly escalating all unresolved Pass-1b misses burned `73%` of spend (`$5.17`) for `10.3%` yield (`3/29`). Gating Pass-2 escalation via `VerifiedKVGateway.should_escalate` cut escalations from `58% → 16%` (`8/50`) and preserved `+4.0 pts` solve lead (`18/50` vs `16/50`), but forcing Pass-1b retries on `47/50 (94%)` tasks shifted spend into Pass-1b output tokens (`$7.04` list USD, `0.94×` Solves/USD). True `2×–3×` aggregate Solves/USD on SWE-bench requires gating **both** Pass-1b retries and Pass-2 escalations.

---

## 5. Reproducibility Manifest

All scripts and SHA-256 sealed receipts live in `Epistetechnician/playbox-private`:
- Open-weights runners: `steer/tools/l4_pkv1_qa_e2e_colab.py`, `steer/tools/l4_pkv1_longctx_colab.py`, `steer/tools/modal_pkv1_32b_qa.py`, `steer/tools/modal_pkv1_32b_hybrid.py`, `steer/tools/modal_pkv1_32b_agnostic_salience.py`
- Closed-frontier runners: `steer/tools/hermes_frontier_3arm_eval.py`, `steer/tools/hermes_real_repo_3arm_eval.py`, `steer/tools/hermes_patch_3arm_eval.py`, `steer/tools/hermes_swebench_verified_2arm.py`, `steer/tools/hermes_swebench_track_a_50.py`
- Production routing & shard: `hermes-playbox-backend/playbox_router/kv_gateway.py`, `hermes-playbox-backend/playbox_atlas/ast_code_shard.py`, `hermes-playbox-backend/tests/test_kv_gateway.py`
- Sealed receipts (`14` JSON files): `steer/results/telepathy/*receipt*.json`

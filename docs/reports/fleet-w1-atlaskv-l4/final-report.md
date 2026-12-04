# Fleet W1 AtlasKV/L4 final report (Tesla T4 continuation)

Date: 2026-12-03. Branch: `fleet/w1-playbox-atlaskv-l4`. Hardware substitution is explicit in every measurement: **one NVIDIA Tesla T4 16 GB**, fp16 CUDA for AtlasKV, not the H100 assumed by the original plan.

## Verdict

**KILL gate triggered**: the dense-model scaling point is below 60% exact recall.

AtlasKV did not pass: the best corrected-corpus dense-model result is 44.7%, below 85%, with 0 poison leaks. The result is a measured scaling/extraction null rather than a pass. All AtlasKV numbers below are single-Tesla-T4 fp16 measurements.

## Claim verification levels

The requested maximum ceiling is `CrossAgentReproduction`, but this continuation does **not** claim that level. Claims use these levels:

| level | meaning here |
|---|---|
| DirectT4Continuation | measured in this continuation session on the single Tesla T4 |
| PreservedT4Artifact | measured in the interrupted prior fleet session on the same T4 harness and committed as JSON |
| PriorA100Artifact | pre-existing full-scale L4 evidence committed in the repo; not a T4 reproduction |
| StaticVerification | Lean/Rust/Python checks run in this continuation |

## AtlasCodeShard corpus and protocol

- Repositories: **57 / 57** (go 14, javascript 17, rust 13, typescript 13); eval queries **114**; train examples **404**; KB triples **1400**.
- Train/eval file overlap: **0**; cluster cap **16 triples/file** (explicitly not whole-repository coverage).
- Exact matching is strict for paths; line scoring extracts the first emitted integer. Poison/quarantine records are dropped before KV encoding.
- Signed artifact verification: adapter and shard manifests were PQ-verified; byte tampering was rejected in each completed learned-arm run.

## AtlasKV results

| model | slots | arm | exact recall | path | line | target-file retrieval | poison leaks | KV-slot compression | online-token compression |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|
| Qwen/Qwen3-1.7B-Base | 32 | learned resampler | 40.4% (46/114) | 75.4% | 5.3% | 99.1% | 0 | 14.724× | 2277.64× |
| Qwen/Qwen3-1.7B-Base | 32 | plaintext ceiling | 85.1% (97/114) | 71.9% | 98.2% | 99.1% | 0 | — | — |
| Qwen/Qwen3-1.7B-Base | 32 | avg-pool null | 0.0% (0/114) | 0.0% | 0.0% | 99.1% | 0 | 14.724× | 2277.64× |
| Qwen/Qwen3-1.7B-Base | 64 | learned resampler | 44.7% (51/114) | 82.5% | 7.0% | 99.1% | 0 | 7.439× | 2277.64× |
| Qwen/Qwen3-1.7B-Base | 64 | avg-pool null | 1.8% (2/114) | 0.0% | 3.5% | 99.1% | 0 | 7.58× | 2277.64× |
| Qwen/Qwen3-4B-Base | 64 | learned resampler | 22.8% (26/114) | 42.1% | 3.5% | 99.1% | 0 | 7.439× | 2277.64× |
| Qwen/Qwen3-4B-Base | 64 | plaintext ceiling | 89.5% (102/114) | 79.0% | 100.0% | 99.1% | 0 | — | — |
| Qwen/Qwen3-4B-Base | 64 | avg-pool null | 2.6% (3/114) | 1.8% | 3.5% | 99.1% | 0 | 7.58× | 2277.64× |

Verification: slots32 and Qwen3-4B rows are DirectT4Continuation; the Qwen3-1.7B slots64 learned/null rows are PreservedT4Artifact. The plaintext ceiling is slot-independent because it feeds the same selected cluster plaintext before any KV compression.

### Slot and model scaling

- Slots 32→64 on Qwen3-1.7B: exact recall 40.4% → 44.7% (+4.39 pts), but KV-slot compression falls 14.724× → 7.439×.
- Paired per-query comparison: both correct 45, only slots32 correct 1, only slots64 correct 6, neither 62. The slot gain is small and mostly in path recall.
- Qwen3-1.7B→Qwen3-4B at slots64: exact recall 44.7% → 22.8% (-21.93 pts). Using nominal parameter classes, the two-point empirical slope is -17.76 exact-recall pts per parameter doubling; this is a measured two-point scaling relation, not a fitted universal law.
- The 4B point uses the prescribed T4 adaptation (batch size 2 plus adapter activation checkpointing) versus batch size 8 at 1.7B; epochs, examples, data ordering seed, and evaluation are unchanged, but optimizer-step count and memory pressure are not identical.
- Paired per-query model comparison at slots64: both correct 24, only Qwen3-1.7B correct 27, only Qwen3-4B correct 2, neither 61. The larger dense model loses more previously correct queries than it gains.
- Qwen3-4B plaintext ceiling: 89.5% overall (path 79.0%, line 100.0%).

### Plaintext ceiling versus compressed recall

For Qwen3-1.7B, the plaintext upper reference is 85.1% overall: path 71.9%, line 98.2%. Thus line facts are almost always extractable when visible as text (98.2%), but compressed line recall is only 7.0% even at slots64. Retrieval is not the bottleneck (99.1% target-file retrieval).

The plaintext path ceiling is much lower than the line ceiling because strict repo-qualified path copying remains difficult even with visible evidence; this part of the path gap is not solely compression loss.
In the compressed slots64 arms, wrong line answers are still numeric rather than format refusals: Qwen3-1.7B had 53 wrong line answers and 0 without any number; Qwen3-4B had 55 wrong line answers and 0 without any number. The compressed-line failure is factual extraction, not refusal to emit a line number.

Compression interpretation is deliberately split: **online-token compression** is about 2277.64× because only the short query is tokenized online, but **KV-slot compression** is only 14.724× at slots32 and 7.439× at slots64. The 100× PASS-gate compression number is therefore met only under the online-token definition, not under the stricter KV-slot memory definition.

### Negative/null results

- Naive average pooling: slots32 **0/114** exact (DirectT4Continuation); slots64 **2/114** exact (PreservedT4Artifact), with 0 poison leaks in both.
- Even the best learned dense-model arm remains far below the plaintext ceiling and below the 85% PASS gate.
- Qwen3-4B naive average pooling: **3/114** exact (2.6%), 0 poison leaks.
- No cap/rank/generalization ablation was run; those remain open rather than silently omitted.

## L4 v2 evidence and T4 scaling null

### T4 reproduction constraint

Exact ridge fitting for Qwen3-4B→Llama-3.2-3B is a precise hardware/scaling null on this machine: each of four groups is approximately an 18,432×14,336 map; fp64 Gram matrices require GiB-scale memory per group and CPU accumulation is hundreds of TFLOPs before the solve. The original recipe is `(1500+4000)×32=176,000` batch-item draws. The preserved T4 smoke measured about 1.04 s/step at batch size 2, implying **about 25.4 T4 GPU-hours per training seed** merely to match the original draw count, before evaluation. A 4-seed multi-ablation parity matrix is hundreds of T4-hours and was not silently shrunk.

The 50-step T4 smoke validated only the NF4-sender/fp16-receiver pipeline and throughput; its negative retention is undertraining, not a scientific ablation result. Consequently, the full-scale ablation tables below are **PriorA100Artifact**, not T4 reproduction.

### Full v2 seed variance (prior A100 evidence)

| seed | B_edge pts | edge retention | B_plain cache-only pts | plain retention |
|---|---:|---:|---:|---:|
| 0 | 26.63 | 86.2% | 16.63 | 76.2% |
| 1 | 25.72 | 85.3% | 8.18 | 67.8% |
| 2 | 27.04 | 86.6% | 20.03 | 79.6% |
| 3 | 27.07 | 86.6% | 7.91 | 67.5% |

Range: edge **1.35 pts** across 4 seeds; plain cache-only **12.12 pts**. The edge path meets the ≤2-pt stability criterion, but cache-only does not.

### Seed-0 one-switch-off ablations (prior A100 evidence)

| condition | B_edge pts (95% CI) | B_plain cache-only pts (95% CI) | specificity pts |
|---|---:|---:|---:|
| full v2 | 26.63 (25.46–27.92) | 16.63 (15.02–18.39) | 46.03 |
| no_ridge | 28.59 (27.41–29.87) | 24.07 (22.77–25.31) | 38.68 |
| nll_loss | 20.69 (19.10–22.14) | -3.81 (-5.85–-1.67) | 56.17 |
| kw1 | 24.83 (23.66–26.15) | 17.16 (15.85–18.59) | 44.37 |

Reading: KL distillation is the dominant load-bearing switch (NLL collapses cache-only B to −3.81 pts). Removing the 4.2 GB ridge prior improves seed-0 cache-only performance rather than hurting it. Doubling key weight has a modest edge-path benefit. The `edge0` training ablation was not run in the prior evidence; edge effects are instead isolated by comparing edge and plain evaluation paths plus edge-only controls.

### `no_ridge` replication and cache-only variance (prior A100 evidence)

| seed | B_edge pts | edge retention | B_plain cache-only pts | plain retention |
|---|---:|---:|---:|---:|
| 0 | 28.59 | 88.1% | 24.07 | 83.6% |
| 1 | 28.51 | 88.1% | 21.50 | 81.1% |
| 2 | 28.84 | 88.4% | 28.03 | 87.6% |

Range: edge **0.33 pts** across seeds 0–2; plain cache-only **6.53 pts**. `no_ridge` improves mean cache-only performance and edge stability, but it does not prove the ≤2-pt cache-only variance target. Because the three existing cache-only values already span 6.53 pts, adding a fourth seed cannot retroactively bring that 3-seed range under 2 pts. The untested plausible fix is `no_ridge_edge0`—removing ridge and training without edge tokens—but testing it at recipe parity on the T4 is the hundreds-of-hours workload above. No weakened reduced-step substitute is claimed as a test of that fix.

## GPU-hours ledger

| experiment | T4 GPU-hours |
|---|---:|
| Qwen3-1.7B slots32 (this continuation) | 0.2524 |
| Qwen3-1.7B slots64 (preserved prior run) | 0.2335 |
| Qwen3-4B slots64 (this continuation) | 0.5332 |
| L4 T4 50-step smoke (preserved prior run) | 0.0219 |
| **Total logged experiment GPU time** | **1.0410** |

Wall-clock GPU-hours are measured by each harness and include model loading/encoding/evaluation inside the run process; they are not cloud-dollar spend.

## Verification

StaticVerification in this continuation:

- `lake build`: green; Lean sorry scan: **0** matches.
- `cargo fmt --all --check`: green.
- `cargo clippy --workspace --all-targets -- -D warnings`: green.
- `cargo test --workspace --no-fail-fast`: green after tagging the Docker Hub `alpine:3` image through the public ECR mirror; the initial 429 pull failure was environmental and reproduced the known flake.
- `pytest hermes-playbox-backend/tests -q`: 42 passed.
- focused Atlas tests: 6 passed; `steer/tests/test_l4_v2.py`: 7 passed; `ui/tests/test_hub.py`: passed with approval tests skipped because `playbox-mcp` was not in that invocation environment.

## Remaining scope freeze / open items

- Dense-model AtlasKV scaling triggered the KILL gate at the measured 1.7B–4B points; scope is frozen to the originally specified MoE / 1.7B–4B regime. Do not chase the 85% gate by weakening exact matching or compression accounting.
- Full-recipe L4 T4 ablations are infeasible on this hardware. Any future claim needs either larger GPUs or an explicitly preregistered reduced recipe, not post-hoc scaling.
- `no_ridge_edge0` remains the unresolved cache-only variance-fix hypothesis.


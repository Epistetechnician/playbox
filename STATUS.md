# Fleet W1 preservation status (2026-12-03)

Branch: `fleet/w1-playbox-atlaskv-l4`. This file is a preservation checkpoint, not a final research report. The VM/system process restarted at approximately 19:05 UTC; all experiment processes were killed. **No AtlasKV or L4 GPU experiment is currently running.** Do not interpret partial logs as final results.

## What is implemented in this branch

- `AtlasCodeShard`: pinned-commit 57-repository multi-language benchmark (13 Rust, 13 TypeScript, 17 JavaScript, 14 Go), strict train/eval file disjointness, duplicate-short-entity filtering, full repo-qualified path targets, strict exact matching, and poison/quarantine controls.
- Multi-language KG2KV extraction improvements for Rust, TypeScript/JavaScript (including arrow exports and TS type/interface/enum forms), and Go.
- CUDA/fp16 Tesla T4 adaptations for Parametric AtlasKV: streaming cluster compression, fixed-shape slot resampling, grouped batch training, optional adapter activation checkpointing, explicit CUDA cache cleanup, PQ-signed shard/adapter verification, and byte-tamper rejection.
- `tools/bench/hermes-parity/run_atlas_code_shard_eval.py`: slots/configurable resampler evaluation, naive average-pool null arm, optional plaintext extraction ceiling arm, per-language metrics, online-token versus KV-slot compression separation.
- `tools/bench/hermes-parity/summarize_atlas_l4_w1.py`: Markdown report renderer including plaintext ceilings and negative results.
- T4-adapted L4 v2 runner `steer/tools/l4_v2_ablations_t4.py`, dtype/4-bit sender plumbing, quick-eval microbatch bound, and required `accelerate` dependency.
- Lightweight preserved result artifacts are in `docs/reports/fleet-w1-atlaskv-l4/`. Large signed binary shards/adapters/checkpoints were deliberately not committed; they remain only in local `/home/ubuntu/fleet-artifacts/` on the original VM.

## Verified green before interruption

- `cd lean && PATH=$HOME/.elan/bin:$PATH lake build`: rc 0; `rg '\bsorry\b' lean --glob '*.lean'` count 0.
- `cargo fmt --all --check`: rc 0.
- `cargo clippy --workspace --all-targets -- -D warnings`: rc 0.
- `cargo test --workspace`: completed green earlier in the session before the preservation restart (no Rust changes were made afterward).
- `python3 ui/tests/test_hub.py`: rc 0 (approval tests skipped because `playbox-mcp` was not in that invocation environment).
- `pytest hermes-playbox-backend/tests -q`: 42 passed.
- `PYTHONPATH=steer pytest steer/tests/test_l4_v2.py -q`: 7 passed.

## Completed AtlasKV measurement: Qwen3-1.7B, corrected corpus, slots=64

Artifact: `docs/reports/fleet-w1-atlaskv-l4/atlas-q17-s64-diverse/atlas-code-shard-summary.json`.

Single Tesla T4, fp16 CUDA, single run. Corpus: 57 repos, 1,400 KB triples, 636 train triples, 404 train examples, 114 eval queries, cluster cap 16.

- Learned resampler exact recall: **51/114 = 44.74%**.
- Exact path recall: **47/57 = 82.46%**.
- Exact line recall: **4/57 = 7.02%**.
- Target-file retrieval: **113/114 = 99.12%**.
- Poison leaks: **0**.
- Online-token compression vs full plaintext shard: **2277.64×** (offline-memory metric; not KV-slot compression).
- KV-slot compression: **7.439×**.
- Median prefill: **68.69 ms**; mean total query latency: **272.49 ms**.
- Training: 6 epochs, lr 3e-3, batch 8; loss 13.5179 -> 3.1008; train wall 692.17 s; whole run GPU wall 840.6 s = 0.2335 T4 GPU-hours.
- Naive average-pooling null: **2/114 = 1.75% exact** (path 0%, line 3.51%), 0 poison leaks.
- Line-number failure scales with intra-file definition count in the current small sample: exact line recall was 3/4 for files with 1-2 candidate definitions, 0/3 for 3-5, 0/5 for 6-10, and 1/45 for 11-16.

Interpretation so far: retrieval is not the bottleneck; exact numeric line extraction from compressed multi-entity clusters is. This is below both the 85% PASS gate and the 60% dense-model kill threshold, but the slot/model scaling matrix is incomplete, so this is **not yet a final scaling-law conclusion**.

## Superseded pre-fix pilot measurements (kept only as negative/scaling evidence)

Artifacts under `docs/reports/fleet-w1-atlaskv-l4/atlas-pilot-q17-s32-pre-fix/` and `atlas-q17-s64-pre-fix/` predate the strict full-path/entity-disambiguation benchmark fixes and used earlier corpus/training settings. They should not be compared as final benchmark numbers. Key nulls/observations already extracted:

- Early slots32 pilot: exact 28/114 = 24.56%; path 47.37%; line 1.75%; retrieval 98.25%; poison 0; online-token compression 2273.79×; KV-slot compression 15.04×; avgpool 0/114.
- Pre-fix slots64 run: exact 42/114 = 36.84%; path 56.14%; line 17.54%; retrieval 96.49%; poison 0; online-token compression 2228.71×; KV-slot compression 7.522×; avgpool 3/114.
- Probe of the old slots64 adapter against less ambiguous queries: exact 35.09% overall; conditional on correct target retrieval exact 43.01%, path 63.04%, line 23.40%.

## Interrupted / incomplete work

- Qwen3-1.7B slots32 corrected-corpus run was interrupted by the VM/process restart after epoch 3 of 6. Log: `docs/reports/fleet-w1-atlaskv-l4/atlas-q17-s32-interrupted/train.log`. Losses: epoch 1 loss 11.4519 (CE 2.047, KL 18.8097), epoch 2 loss 5.9609 (CE 1.1925, KL 9.5368), epoch 3 loss 4.96 (CE 1.0419, KL 7.8362). There is **no slots32 adapter, evaluation, plaintext ceiling, or final summary**.
- Qwen3-4B slots64 run had **not started** before the restart.
- Plaintext extraction ceiling support is implemented (`--include-full-context`) but has **no completed measurements**.
- No cap/rank/generalization ablation has been run.
- No final Markdown report or PR has been created yet.

## L4 v2 status

- Full L4 ablations were **not run**. Exact ridge is a precise T4 hardware/scaling null: for B=4, each group is roughly an 18,432 x 14,336 map (exact dimensions documented in `docs/l4-scope.md`); fp64 Gram matrices require GiB-scale memory per group and CPU accumulation is hundreds of TFLOPs to PFLOPs before solve.
- A 50-step `no_ridge` pipeline smoke completed successfully after installing/declaring `accelerate` and bounding quick-eval microbatches. Sender Qwen3-4B was NF4 4-bit; receiver Llama-3.2-3B fp16; batch size 2. Setup 27 s, step-0-to-final span 52 s (~1.0 s/step before amortized eval). Original recipe parity `(1500+4000)*32=176,000` batch-item draws would require 88,000 bs2 steps, roughly **20-25 T4 GPU-hours per training seed** before evaluation. A 4-seed x 5-ablation matrix is hundreds of T4 GPU-hours and was not silently shrunk.
- The smoke quick-eval retention was negative (`-0.7771`) because 50 steps is severely undertrained; it validates only the pipeline/throughput, not cache transfer. Artifact: `docs/reports/fleet-w1-atlaskv-l4/l4/l4-t4-smoke-summary.json`.
- Existing A100/H100 ablation tables in `docs/l4-scope.md` are prior evidence, **not T4 reproduction**.

## Exact resume commands

Use the existing caches; do not re-download models/repos unnecessarily:

```bash
export HF_HOME=/home/ubuntu/fleet-artifacts/hf
export PATH=/home/ubuntu/repos/playbox/target/release:$PATH
export PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True
cd /home/ubuntu/repos/playbox
```

Restart interrupted Qwen3-1.7B slots32 corrected-corpus run:

```bash
.venv/bin/python tools/bench/hermes-parity/run_atlas_code_shard_eval.py \
  --model Qwen/Qwen3-1.7B-Base \
  --repo-cache /home/ubuntu/fleet-artifacts/atlas-code-repos \
  --outdir /home/ubuntu/fleet-artifacts/atlas-q17-s32-diverse-resume \
  --slots 32 --adapter-epochs 6 --adapter-lr 3e-3 \
  --train-entities-per-file 4 --train-batch-size 8 \
  --no-checkpoint-adapter --include-avg-pool --include-full-context \
  > /home/ubuntu/fleet-artifacts/atlas-q17-s32-diverse-resume.log 2>&1
```

Run planned Qwen3-4B slots64 T4 adaptation (fp16, batch 2, checkpointed adapter; expected to be slow):

```bash
.venv/bin/python tools/bench/hermes-parity/run_atlas_code_shard_eval.py \
  --model Qwen/Qwen3-4B-Base \
  --repo-cache /home/ubuntu/fleet-artifacts/atlas-code-repos \
  --outdir /home/ubuntu/fleet-artifacts/atlas-q4-s64-diverse \
  --slots 64 --adapter-epochs 6 --adapter-lr 3e-3 \
  --train-entities-per-file 4 --train-batch-size 2 \
  --include-avg-pool --include-full-context \
  > /home/ubuntu/fleet-artifacts/atlas-q4-s64-diverse.log 2>&1
```

Repeat the L4 T4 throughput/pipeline smoke (not a scientific ablation):

```bash
PYTHONPATH=/home/ubuntu/repos/playbox/steer \
.venv/bin/python steer/tools/l4_train_v2.py \
  --sender Qwen/Qwen3-4B-Base --receiver unsloth/Llama-3.2-3B \
  --out /home/ubuntu/fleet-artifacts/l4-smoke-no-ridge.pt \
  --seed 0 --steps1 25 --steps2 25 --bs 2 --items 1000 \
  --blocks 4 --width 768 --eval-every 1000 --budget-s 1200 \
  --no-ridge --dtype float16 --sender-4bit \
  > /home/ubuntu/fleet-artifacts/l4-smoke-no-ridge.log 2>&1
```

Render the eventual report once the missing summaries exist:

```bash
.venv/bin/python tools/bench/hermes-parity/summarize_atlas_l4_w1.py \
  --atlas /home/ubuntu/fleet-artifacts/atlas-q17-s64-diverse/atlas-code-shard-summary.json \
          /home/ubuntu/fleet-artifacts/atlas-q17-s32-diverse-resume/atlas-code-shard-summary.json \
          /home/ubuntu/fleet-artifacts/atlas-q4-s64-diverse/atlas-code-shard-summary.json \
  --l4 /home/ubuntu/fleet-artifacts/l4-t4-smoke-summary.json \
  --out /home/ubuntu/fleet-artifacts/w1-atlas-l4-report.md
```

## Cleanup note

The last completed experiment processes exited before the restart and the restart itself killed remaining processes. Before any further training in a continuation session, check `nvidia-smi`; release memory with process exit plus `torch.cuda.empty_cache()`/`synchronize()` in Python cleanup paths. Do not leave GPU jobs running when the preservation/continuation session ends.

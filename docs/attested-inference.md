# Attested inference

A task can call a model API so that prompts go only to confidential hardware running software you chose to trust, and the task gets only
answers signed by it. This is an option on a [BOX-7 egress upstream](box7-egress-proxy-plan.md). The one provider supported today is
NEAR AI.

## Set it up

1. Write the egress config, with an empty trust list:

```json
[{
  "name": "near",
  "base": "https://cloud-api.near.ai",
  "auth_header": "authorization",
  "auth_prefix": "Bearer ",
  "secret": "near_key",
  "allow_paths": ["/v1/chat/completions"],
  "attest": { "provider": "nearai", "models": ["moonshotai/kimi-k3.1-pro"], "trust": [] }
}]
```

2. Ask what the provider is running. This sends no key and no prompt:

```bash
playbox inference check --egress egress.json near
```

It checks the hardware evidence, then prints each build that is not in `trust`, ready to paste in. A build is a pair: `compose` is the
hash of the software configuration, and `os` is the measured firmware and kernel (for AMD, the measured launch image). Listing one is
your decision to trust it. The check shows that it runs on genuine hardware, not that it is honest software.

3. Paste in the builds you accept and start the room with `--egress egress.json --allow-egress near`.

When the provider updates its software, tasks that use the upstream fail to start and the error names the new build. Run `check` again
and decide.

| `attest` field | Meaning | Default |
|---|---|---|
| `models` | Exact names a task may use | required |
| `trust` | Builds you accept, each `{role, compose, os}` | none |
| `max_age_secs` | How long evidence is used before a fresh check (60 to 86400) | 3600 |
| `allow_tcb_out_of_date` | Accept Intel machines that lack security updates | false |
| `stream` | Pass the answer on as it arrives (see below) | false |
| `evidence_dir` | Where evidence is saved | `inference-evidence` beside the egress log |

## What is checked

Before a task starts, and again whenever the evidence is older than `max_age_secs`:

- The CPU evidence of the gateway and of every model server is signed by Intel or AMD and answers a fresh random number.
- Each GPU passed NVIDIA's check for the same random number, with debugging off and secure boot on.
- The software and system measurements are in `trust`. On Intel machines the software hash is the one the guest measured itself, not only
  the one the machine's operator declared.
- The gateway's TLS key is part of its evidence.

For each request:

- The TLS connection must use an attested key. The key and prompt are sent only after that. An unknown key triggers up to three new
  checks, then a refusal.
- The model must be listed in `models`.
- The provider's receipt must be signed by an attested key and cover the exact bytes sent and received. Otherwise the task gets a 502 and
  not the answer.

By default the whole answer is held until its receipt checks out, so a streaming client sees it all at once. With `"stream": true` the
answer is passed on as it arrives, except the last piece. If the receipt then fails, the connection closes without that piece and the
upstream stops working for the rest of the task, but the task has already read the rest. Error answers are not signed. They are passed on
and logged as not verified.

## Evidence

Each line of the egress log for such a request has an `attested` object: the model, hashes of the request and answer, the signing key, and
the hash of the evidence it relied on. The evidence is saved under that hash (about 1 MB each, the newest 64 are kept). Check one offline
with:

```bash
playbox inference verify inference-evidence/HASH.json --egress egress.json
```

`playbox gate verify --json` reports how many logged requests were verified as `egress_attested`.

## Limits

- It does not say the software is safe. `compose` names container images, and `os` is what we observed running. Neither was rebuilt from
  source here.
- The provider's software sees prompts in the clear inside the confidential machine. What it does with them depends on that software.
- NEAR AI has signed production receipts with the gateway's key, not the model server's. Such a receipt shows that the attested gateway
  passed on this answer. That it came from the attested model server then rests on the gateway's software. The log's `signer` field says
  which one signed.
- GPU and CPU evidence are tied by the shared random number only, so a machine could present GPUs that are attached to another one.
- AMD firmware versions are shown but not compared with a minimum.
- Offline checks use the time and the NVIDIA keys stored in the file. Someone who can edit the file could replace both, so an offline check
  is only as good as where the file has been kept. The live check fetches NVIDIA's keys itself.
- Physical attacks on confidential hardware are out of scope.

## Testing against the real service

This attests NEAR AI for real and sends one request through the proxy. Without a key it expects a 401:

```bash
cargo test -p playbox-runner --test live_attested -- --ignored
```

To check a signed answer too, set `PLAYBOX_LIVE_SECRETS` to a secrets directory that holds your key as `near_key`.

## Origin

The verifier is adapted from [nearai-red-sandbox](https://github.com/nearai/nearai-red-sandbox) (Apache 2.0). Playbox adds the system
measurement, the guest's own software measurement, the per-GPU checks, a trust list that you own instead of one compiled in, evidence you can
check again later, and withholding answers that have no valid receipt.

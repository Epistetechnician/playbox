# Changelog

All notable changes to Playbox. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/). Edit **Unreleased** as you work; `playbox release prepare X.Y.Z` turns it into the
release section (see `docs/releasing.md`). `playbox update --check` shows the newest section to anyone running an older build.

Wire protocol: every release states its protocol number in `release.json`. A protocol bump means older builds cannot join rooms
hosted by the new one (and the reverse); a release without one stays compatible with the previous release.

## [Unreleased]

### Added
- In a room started with `--canary`, the host refuses a `BOX-7` egress request or a push that contains any member's canary, and logs whose it was. See `docs/canaries.md`.

### Changed
- Each runner declares what it can enforce, and a task that asks for something it cannot is refused before it starts, with every missing protection named. See `docs/sandbox-capabilities.md`.
- Running with `PLAYBOX_ALLOW_MISSING_LIMITS` or `PLAYBOX_ALLOW_UNFILTERED_NETWORK` now prints a warning and is recorded in the attestation. An invalid `PLAYBOX_CONFINE_NET` or `PLAYBOX_EGRESS_FILE` prints a warning instead of being ignored silently.

### Fixed
- Restarting a host right after it stops no longer fails with "in use by another host" when a task or git command was just starting.

## [0.4.9] - 2026-12-30

### Added
- `playbox-rooms`: one service that hosts many rooms on a server, opened and closed over a local HTTP API with signed receipts. Members can run Python through Pantheon. See `docs/room-service.md`.
- Multi-language pinned-commit `AtlasCodeShard` scaling harness (57 Rust/TypeScript/JavaScript/Go repositories) with CUDA/T4 learned-resampler evaluation, strict train/eval file disjointness, PQ-signed shard/adapter verification, explicit online-token versus KV-slot compression metrics, and a T4-adapted L4 v2 ablation runner.
- Capabilities are read-only or mutating, decided by the host (`--read-only-cap`), and untagged ones are mutating. An approval now names one exact call and works once.
- `playbox_approvals`: rooms hosted through MCP can list, deny and approve waiting capability calls. Approving takes a capability from `playbox approve`, signed by a key in `PLAYBOX_APPROVERS`, so the hosting agent cannot approve on its own.
- On macOS, a `libkrun` task that asks only for `BOX-7` egress upstreams now runs without `PLAYBOX_ALLOW_UNFILTERED_NETWORK`. Seatbelt holds its helper to the task's proxy port, so the guest cannot reach other loopback services, the LAN, the internet or DNS. `network: true` is still refused. See `docs/libkrun.md`.
- `playbox up --canary NAME` plants a fake secret in each member's tasks, different for each member, and `playbox canary-trace` names the member whose secret appears in leaked text. The host also logs one it sees in task output, patches, messages or shared memory. See `docs/canaries.md`.
- Attested inference in `BOX-7`: an egress upstream with `attest` (NEAR AI) sends prompts and the key only to confidential hardware running builds you listed, and gives the task only answers with a valid signed receipt. `playbox inference check` and `playbox inference verify` inspect a provider and saved evidence. See `docs/attested-inference.md`.
- The `sentinel` check accepts reviewed exceptions from `.github/security/capability-exceptions.json`, each for one file with a reason, and shows the ones a pull request uses as warnings. See `CONTRIBUTING.md`.
- Work leases, so agents in a room do not take the same task: `playbox lease claim|renew|release|list|close|advance`, and the `playbox_lease_claim`, `playbox_lease_renew`, `playbox_lease_release`, `playbox_leases`, `playbox_space_close` and `playbox_frontier_advance` tools. A lease expires if it is not renewed.

### Changed
- **Calls to a capability the owner has not tagged now wait for approval**, including ones that ran unattended before. Keep the old behavior with `--unattended-cap NAME` (or `PLAYBOX_UNATTENDED_CAPS` for rooms hosted through MCP); the audit log records it. See `docs/capabilities.md`.
- `approve` in the host console and control socket takes the approval id that `calls` prints, not the call id. `deny` takes either.
- **`req_argv_hash` is now a length-prefixed `playbox/argv/v2` hash.** Grants narrowed with a v1 hash no longer match and must be reissued.
- Releases carry a third signature, `SHA256SUMS.hash.sig` (SLH-DSA-SHA2-128f), and `playbox update` requires it from this version on. To go back to 0.4.8, use `playbox update --rollback`: `--version 0.4.8` is refused, because that release does not have it.

### Security
- The Hermes witness now detects a session log that was rewritten and then appended to, and a deleted `ack.json` while the process is running.
- The host now removes a task's files even if the task is still writing as it is stopped, broke its `.git` file or locked a directory. Before, they could stay on the host's disk.
- The Hermes witness no longer treats an MCP tool as read-only because it shares a name with a read-only core tool.
- Dependency updates for RUSTSEC-2026-0620, 0649, 0650, 0659 and 0682.

### Fixed
- The Hermes witness no longer keeps a session on hold after the user has replied.

## [0.4.8] - 2026-11-26

### Added
- PQAI FIPS 205 `SLH-DSA-SHA2-128f` tri-signing (`release.hash.pub`, `playbox release hash-keygen|sign|verify`), PQAI scanner/verifier (`playbox pqai`), zero-egress PQAI templates, Lean 4 PQAI proofs (`lean/Playbox/Pqai.lean`), and reproducible ARM64 home-staker benchmark bundles for Apple M4 Max and Raspberry Pi 5 (`scripts/run_pqai_arm_bench.sh`, `docs/reports/pqai-arm-bench-*-v0.4.{7,8}/`).
- Independent-operator two-key F3 quorum promotion and 3-machine fault-tolerant quorum E2E scripts (`scripts/f3-two-key-promotion-e2e.sh`, `scripts/f3-three-node-quorum-e2e.sh`), plus RPi5 T2 Shirudo E2E (`scripts/shirudo-gate-e2e.sh`).
- Hardened live in-TDX `host_aiproxy` and `tdx+gpu` attestation (`scripts/gpu-cc-evidence.py`, `deploy/t3-swe-aiproxy*`, `deploy/t3-tdx-gpu*`, pinned `docs/reports/nvidia-nras-jwks.json`).
- L4 v2 `no_ridge` cache-only 3-seed ablations (+24.5 pts), AtlasKV `S=16` salience-gated resampler Pareto point (`15/20 = 75%` at `6.72x` KV compression), Playbox ARC/Maverick bridge, KV gateway, and Hub lineage spectator UI (`ui/hub/lineage.py`).
- Verified 5-gate JSON compliance bundles and PDF reports in `docs/reports/`.

### Changed
- Migrate `iroh-gossip` from `0.102.0` to `0.103.0` (`playbox-net` crate-root re-exports).
- Bump `clap` to `4.6.9`, `github/codeql-action` to v4, and `actions/dependency-review-action` to v5.

### Fixed
- Fix `RoomLog` receipt RPC timeout and >60m T3 export/OAuth expiry handling.
- Fix `challenge/gate.py` sandboxed Tier B runs (docs mount, HF blob symlinks, symlinked venv python).

## [0.4.7] - 2026-11-23

### Added
- n=150 Track A SWE-bench `T3`-sealed bundle and the Playbox v0.4.6 verified evaluation report (#90).
- Multi-replica `BoundedStickyRouter` with Zipf hot-entity replication in `kv_routed_proxy`, the `STICKY-HOT-REP` policy, and 4-replica and physical 4-node H100-80GB sticky-routing evals (#92).
- Mutating-State Delta KV and Auto-Crossover Hierarchical Skeleton KV, with an H100 eval (#92).
- Persistent guest grants, mutual attestation, Board primitives, and recursive watch (#92).
- Multi-agent taint confinement with Lean 4 proofs (`lean/Playbox/Taint.lean`), an Anthropic OAuth proxy bridge, and the verified OpenShell benchmark release (#92).

### Fixed
- `fuzz`: bump `ed25519-dalek` to 3 to match the workspace (#91).
- macOS platform test and a CodeQL hardcoded-nonce alert (#92).

## [0.4.6] - 2026-11-21

### Added
- Native Vertex Gemini 3 `ToolCall.ExtraContent` (`thought_signature`) round-tripping in hardened `playbox-aiproxy` (`vendor/playbox-aiproxy`), eliminating external OpenAI-to-Vertex bridge shims on multi-turn tool calls.
- Live GCP Confidential Space Intel TDX (`c3-standard-4`, `GCP_INTEL_TDX`, `CONFIDENTIAL_SPACE`) `T3` 5-gate compliance bundle (`docs/reports/playbox-t3-confidential-space-5gate-bundle.json.gz`), pinned Google Confidential Computing JWKS (`docs/reports/google-confidential-space-jwks.json`), and multi-repository `host_aiproxy` SWE-bench bundle (`docs/reports/playbox-swe-multirepo15-aiproxy-5gate-bundle.json.gz`).

### Fixed
- `playbox gate verify`: evaluate archived `ConfidentialSpaceVerifier` OIDC tokens at the `eat_nonce`-bound `statement.issued_ms` timestamp (and support `$PLAYBOX_CS_AT_SECS`) so historical `T3` compliance bundles remain offline-verifiable after the 1-hour OIDC token lifetime expires, while keeping live room-join and `gate export` freshness checks fail-closed.

## [0.4.5] - 2026-11-21

### Added
- `playbox-aiproxy` (`PROXY-1..7`) and `BOX-7` `aiproxy_preset`: hardened loopback AI gateway with SSRF-blocked upstreams, disabled MCP/web-search surfaces, mid-stream USD/token cutoffs, sub-second `429` channel failover, immediate `host.rs` `on_revoke` token revocation, canonical `playbox.llm_ledger.v1` (`host_aiproxy`) receipts, and Hub observability (`ui/hub/aiproxy.py`).
- Parametric AtlasKV (`playbox_atlas/parametric.py`) and `TrainedKVProjectionAdapter` (`projector_k`/`projector_v`): open-weights KV-cache injection and hybrid `Ed25519+ML-DSA-65` signed shard/adapter manifests (`playbox.atlaskv_shard.v1`, `playbox.atlaskv_adapter.v1`).
- Resumable 3-tier polyglot SWE-bench (`run_verified_eval.py`, `prepare_multirepo_22.py`, `prepare_track_a_150.py`), 20-task adversarial security benchmark (`run_security_eval.py`), `CertifiedTrajectoryGate` (`GateDecisionV3`), `T3` Confidential Space manifest (`deploy/t3-confidential-space.json`), and signed public `T1` PQ verification bundles (`docs/reports/`).

### Fixed
- `OpenShellRunner::preflight`: scope warm sandbox names to `pbxw-<pid_hex>-<rand>` and skip live owner PIDs so concurrent Playbox rooms never reap sibling microVMs.
- `playbox gate export`: bind `PLAYBOX_VERSION_LONG` into `playbox.attested_gate.v1` bundles and `playbox.attested_gate_receipt.v1` payloads.
- Desktop AppImage hub environment propagation, Lean port-confluence proof, commuting hub AST gate (#71), and `ui/static/index.html` static view dispatch.

## [0.4.4] - 2026-11-20

### Added
- `playbox gate export`, `playbox gate sign`, and `playbox gate verify`: unified Attested Gate CLI supporting both `playbox.attested_gate.v1` 5-gate compliance bundles (`audit.log`, hybrid `Ed25519`/`ML-DSA-65` `RoomLog` checkpoints, `BOX-7` egress logs, `--receipt` run receipts, evaluation receipts, and `T0..T3` attestations) and standalone `playbox.attested_gate_receipt.v1` run receipts (alias: `playbox receipt sign|verify`), mapped to NIST AI RMF and EU AI Act controls.
- `playbox up --template swe|research|review|ops`: pre-configured room templates with default runtime, allowlists, capabilities, local shared memory, live policy guardrails/replay (`policy`, `replay`), and `openshell` `BOX-7` egress + stateful `keep` / `SyncMode` task sessions.

### Fixed
- `playbox setup --only hermes`: detect stale `command:` entries in `~/.hermes/config.yaml`, replace mismatches before re-adding, feed `Y\n` over stdin to `hermes mcp add`, and verify `~/.hermes/config.yaml` was saved before reporting success.

## [0.4.3] - 2026-11-19

### Changes

- fix(krun, release): pass BOX-7 egress env via virtiofs and serialize release desktop job (8b2a773)
- fmt: wrap import in krun.rs tests (2468298)

## [0.4.2] - 2026-11-19

### Added
- Stateless FIPS 204 `ML-DSA-65` hybrid dual-signing alongside `Ed25519` on `RoomLog` checkpoints (`pq_committed` in `Status` and `playbox room-log`) and `playbox release` / `playbox update` (`release.pq.pub`, `release pq-keygen`, `--pq-key`, `--pq-pubkey`, `SHA256SUMS.pq.sig`).
- Linux KVM + `BOX-7` egress confinement test in `confine_guest` and CI's `krun` job, plus `docs/v0.4-strategy.md` (Attested Gate wedge, scope freeze, and 5-gate compliance boundary).

### Fixed
- Harden `worktree_add` and `merge_ff_only` against hostile `.gitattributes` filters (`filter_overrides_repo`), fail closed in replica `has_standing()` and capability standing checks, sandbox `challenge/gate.py` candidate evaluation (`docker`, `bwrap`, `sandbox-exec`), pass `BOX-7` egress capability URLs via `--env-stdin` instead of helper argv, bound/rotate `BOX-7` egress logs, persist `RoomLogNode` with `fsync` before releasing quorum promises/cosignatures, and enforce `SHA256SUMS` + signature verification before trusting or parsing `release.json` in `playbox update`.

## [0.4.0] - 2026-11-18

### Added
- Host-less rooms (`ROOM-9`..`ROOM-17`): a signed, hash-chained replicated room log (`crates/playbox-core/src/roomlog.rs`, `crates/playbox-net/src/roomsync.rs`, Lean 4 model in `lean/Playbox/RoomLog.lean`) with majority (`k > n/2`) checkpoint cosigning, offline `playbox room-log` verification, leader failover across epochs, equivocation proofs, joint old/new quorum host-set reconfiguration, automatic guest failover across room hosts, and multi-host challenge promotions (`--room-log-peer`, `--room-log-leader`, `--room-log-evaluator`, `--room-log-failover`).
- Host-side model API egress proxy (`BOX-7`): `playbox up --egress FILE --allow-egress NAME` and `playbox_create` / `playbox_delegate` (`egress` / `allowed_egress`) run a host-side HTTPS proxy for `libkrun` tasks that injects host-held API credentials into outbound model requests without exposing secret values to the guest and logs every outbound request; Linux confinement pins guest traffic exclusively to the proxy loopback port when `--confine` is set with no general network.
- Room join preview, consent and core tool profile (`ROOM-5`..`ROOM-8`): `playbox join` and `playbox_join` (`preview: true`) inspect a host's verified attestation tier, runner and device through shared `playbox_net::vet` before spending the invite; `PLAYBOX_TOOLS=core` starts `playbox-mcp` with a 7-tool core set and unlocks groups on demand via `playbox_more`.
- Playbox Desktop cross-platform expansion: Linux `x86_64` AppImage bundle in releases alongside macOS (`arm64` and `x86_64`), native biometric / OS step-up (`Touch ID` on macOS, `Windows Hello` on Windows, `pkexec` polkit on Linux) with bidi/control sanitization, local `0700` sign-in token exchange (`ui/hub/desktop_signin.py`), `playbox://` deep-link queue validation, and local QR pairing.
- `playbox up --task-cpus CPUS`, `--task-mem-mib MIB`, and `--task-timeout-secs SECS`: override the default per-task resource limits (2 cpus, 1024 MiB, 300 s) before any steering bump.
- Multi-family R&D room orchestration (`tools/bench/rnd/rnd.py`, `merge_queue.py`) and Tier-A/Tier-B candidate composition (`challenge/compose.py`) with domain-separated `playbox.compose.v1` receipts.

### Security
- `install.sh` now verifies `SHA256SUMS.sig` against the pinned Ed25519 release public key via OpenSSL (in addition to `SHA256SUMS` digests), and `.github/workflows/release.yml` fails closed if `PLAYBOX_RELEASE_KEY` is unset (`REL-2`).
- Sandbox, Git & Taint hardening: Linux `seccomp` blocks `io_uring_setup`/`enter`/`register`, `open_by_handle_at` and `userfaultfd` and validates notification fds; `playbox-git` disables repository filter/hook execution (`core.hooksPath=/dev/null`, null clean/smudge filters) on untrusted worktrees and bundles; `TaintTracker` uses FIFO eviction at capacity so saturation never disables tracking of new untrusted text; `hermes-plugin-witness` adds shell/network exfiltration holds, symlink-safe state writes and session rotation.
- Hub & Desktop hardening: SSRF-safe public-IP validation on outbound invite/knock fetches, constant-time token comparison, passkey step-up enforcement on `playbox_create` and sensitive room operations, live `playbox_status` admin check in `/api/canvas`, and symlink/UID/`0700` verification on desktop sign-in, deep-link and updater staging paths.

### Fixed
- `playbox up` refuses `--allow-secret` on the `openshell` and `process` runners, `--allow-image` on the `process` runner, and `--egress` / `--allow-egress` outside `libkrun` at startup.
- `playbox launch` without `--model` no longer shifts the executable digest into the model field of the launch record, and its "no running host" hint now points at `playbox up --state DIR`.
- `playbox_pull` now goes through the taint broker like `playbox_push`: a ref name copied from another member's output needs a single-use `capability` (new optional argument) before it is fetched or checked out.
- `playbox mcp`: honour `PLAYBOX_JOIN_LINK_FILE` on startup like `playbox-mcp`, so coding agents configured by `playbox setup` and started with `playbox launch` join their room automatically.
- `Op::from_message`, Biscuit task grants and `check_spec` now reject tasks with non-finite or non-positive `cpus`, `mem_mib == 0`, `timeout_secs == 0`, or `'/'` in `allowed_hosts`, and `TaskSpec::clamp` never panics on zero, tiny or `NaN` host limits.
- Admission broker: `Broker::redeem` now denies unknown policy actions and blocks non-read capabilities while frozen without spending their ticket, `shingles()` extracts delimiter-wrapped distinctive tokens (JSON, quotes and prose punctuation), and capability expiry uses saturating addition.
- `playbox-bridge` now refuses empty or whitespace-only bearer tokens at startup instead of accepting `Authorization: Bearer ` on external listeners or disabling loopback browser guards.
- `playbox_browse` now runs `Policy::check` before consulting the per-visit host verdict cache, so credentialed URLs on an allowed host cannot bypass the credential check or poison the cache for clean requests.
- `Client::latent_pull` now verifies that each delivered item's `from` matches the envelope's `signer` and that any attached `reveal` parses and matches the envelope's signed `commit`, instead of trusting the host for sender attribution or reveal payloads.
- `playbox-rap`: `POST /close_thread` now aborts in-flight tool calls and removes pending `user_choice` approvals for the closed thread, instead of letting queued calls post results after closure or keeping pending approvals until timeout.
- `steer`: `l4_swat_v2.fit_ridge` accumulates Gram matrices in `float64` to avoid catastrophic cancellation, `train()` re-enables autograd (`@torch.enable_grad()`) when called after inference helpers, and `l4_eval_b` loads v2 checkpoints once with edge-recompute controls.

## [0.3.16] - 2026-11-17

### Added
- Playbox Desktop (macOS Apple silicon): a menu-bar app that supervises the hub, with a window, a tray status, sign-in without a passkey on this machine only, and "Open in browser" for passkeys. It updates itself from signed releases, checked with the same pinned key as `playbox update`. First launch needs right-click, Open (not notarized yet).

### Fixed
- Desktop: the app started no hub when its folder was reached through a symlink (for example under `/tmp`), because the toolkit reports no resource folder there. It now finds its own resources, and every hub start, failure and retry is recorded in `desktop.log`.

## [0.3.15] - 2026-11-17

### Added
- Project governance files: LICENSE (Apache-2.0), NOTICE, SECURITY.md, CONTRIBUTING.md, CODE_OF_CONDUCT.md, issue and pull request templates, CODEOWNERS.
- Supply-chain checks in CI: CodeQL, dependency review and workflow linting.
- A Homebrew tap: `brew install Epistetechnician/playbox/playbox`; `scripts/brew-formula.sh VERSION` generates the formula from a release's checksums, and the release workflow updates the tap by itself once its deploy key is set (docs/releasing.md).
- `playbox_delegate` takes `warm: true`: on a host running the `openshell` runtime, the member's sandbox stays running between their commands (reset each time, so file state is unchanged), cutting a Hermes run through a room from about 480 s to about 90 s. Idle 120 s, capped at 8, deleted on revoke, timeout or error.
- `playbox up --link-ttl SECS` and `--link-uses N`: set the lifetime (1..=86400 seconds, default 3600) and admission count (1..=100, default 1) of the initial invite link.
- `playbox up --min-isolation container|microvm|confidential`: require at least that runner isolation level when hosting a room (default `container`; values above `container` require `--runtime` or `--docker`).

### Fixed
- `playbox up --allow-secret NAME` now checks at startup that each named secret exists and that the secrets directory is mode `0700`, instead of failing later when a task runs.
- The `libkrun` runner now honours `PLAYBOX_SECRETS_DIR` (via `SecretStore::from_env()`), matching the Docker runner instead of hardcoding `$PLAYBOX_HOME/secrets`.
- An approval-gated capability call no longer runs after the caller's grant has expired: the standing check now refuses an expired grant.
- A second host opened on a state directory already in use is refused (an exclusive lock on `host.lock`), instead of racing on `state.json`, corrupting `audit.log` and removing the live control socket. A crashed host's lock is released by the OS, so restarts still work.
- `playbox up` refuses `--allow-host`, `--allow-image`, and `--allow-secret` without `--runtime` (or `--docker`), and refuses `--allow-host` when the chosen runner cannot enforce a host list, instead of admitting members with grants that fail later.
- `playbox up` now rejects `0` at parse time for `--max-members`, `--max-concurrent`, `--max-tasks-per-minute`, `--task-budget`, `--latent-posts-per-minute`, and `--latent-max-age-secs`, instead of starting a room that refuses every task.
- The capability calls store and the conversations store now fail closed: a file that exists but cannot be read (not UTF-8, no permission) is an error at startup instead of being treated as empty and overwritten, which lost the persisted call history.
- `playbox-bridge` reopens its connection to the room when the host has closed it after sitting idle, instead of answering "room unreachable" until restarted.
- `playbox mcp` (what `setup` registers) ignored `PLAYBOX_LIVE=1`: it advertised `claude/channel` but never pushed the hello or room messages. It now shares one stdio loop (`Server::serve_stdio`) with `playbox-mcp`.
- A banned key is refused in `RoomHandler::authorize`, so a grant from an earlier join stops working after the member is revoked (GRANT-3).
- `playbox hub` and the hub background service now fail loudly with the config path and a `--reconfigure` hint when `hub.json` is unreadable or invalid instead of silently falling back to `localhost` (`--reconfigure` still works to overwrite it).
- `playbox up --allow-secret` now validates secret names, symlinks and the 64 KiB size limit at startup using the same check as runtime staging, instead of failing later when tasks run.

## [0.3.14] - 2026-11-16

### Added
- `playbox-mcp` joins by itself when `PLAYBOX_JOIN_LINK_FILE` names a link file (`playbox launch` sets it), so a launched harness is in the room as soon as its sidecar starts; a failed join is reported on stderr and the agent can still call `playbox_join`.

### Fixed
- The scratch-quota test waits a bounded time for the host to remove the oversized file instead of checking the instant the refusal arrives (one slow CI run failed on that).
- `playbox launch` waits a few seconds for the launch record after a short-lived agent exits instead of giving up on the next poll.

## [0.3.13] - 2026-11-16

### Added
- `playbox launch --room R --harness H [--model M] [--cwd DIR] -- COMMAND`: starts an agent on the host's machine with a key the owner made for it, a join link only that key can use (`PLAYBOX_JOIN_LINK_FILE`) and its own `PLAYBOX_HOME`; once it joins, the host signs a launch record naming that key and the executable's SHA-256, which the hub shows as "host-observed" (IDENT-9).

## [0.3.12] - 2026-11-16

### Added
- Host-signed launch record: `launch MEMBER HARNESS [MODEL [IMAGE]]` on a host's control socket signs, with the host's key, that the host started that member; the hub shows "host-observed" only from a record that verifies under the room key, and flags a card that disagrees with it (IDENT-7). There is still no launcher that starts agents: the operator names what was started.
- ANS receipt check: in a member's Harnesses drawer the owner pastes an ANS receipt and the log's public key; the hub checks it offline (ES256 COSE_Sign1, the event's `ansName`, inclusion-proof consistency) and shows "registered in the log". It does not prove the agent holds the name (IDENT-8).
- Identity in the Timeline (its own kind), a Details drawer on every Harnesses row (key, `did:key`, host record, card history), endorsed and unsigned counts in the header, and revokes recorded in the security trail (IDENT-5, IDENT-6).
- `PLAYBOX_ATTEST=gpu` (GPU-only evidence from `PLAYBOX_GPU_EVIDENCE_CMD`), a fake NVIDIA attestation service (`playbox-core` example `fake_nras`) and `scripts/gpu-attest-dryrun.sh`, which runs host attest and `playbox verify` end to end with no GPU and checks that every deliberately broken token is rejected.
- GPU attestation verifier (`playbox-core::gpu_cc`): checks an NVIDIA H100 confidential-computing attestation token offline (ES384 against pinned keys, nonce bound to the statement, driver and VBIOS allow-lists), alone as `nvidia-gpu` or with the Confidential Space check as `tdx+gpu` (lower tier of the two). Configure with `PLAYBOX_GPU_JWKS` and friends; `PLAYBOX_ATTEST=tdx+gpu` with `PLAYBOX_GPU_EVIDENCE_CMD` produces the evidence. Tested with locally signed tokens only; not yet run against a live H100 in CC mode. See docs/attestation.md.

## [0.3.11] - 2026-11-16

### Fixed
- `playbox update` refused the `playbox-mcp` it had just downloaded: the version check read stdout, and `playbox-mcp --version` prints on stderr.

## [0.3.10] - 2026-11-16

### Changes

- playbox update: read playbox-mcp's version from stderr (4ce6f91)
- playbox up --allow-image; Tripwire (Playbox vs a naive workspace under attack) and overnight soak scripts (e75b653)

## [0.3.9] - 2026-11-16

### Fixed
- `playbox update` also replaces a `playbox-mcp` installed elsewhere on the machine (`~/.cargo/bin`, `~/.local/bin`, anywhere on PATH), not only the one beside `playbox`, which is where agents often launch it from.

## [0.3.8] - 2026-11-16

### Changed
- The release archives now carry `playbox-mcp` next to `playbox`, and `playbox update` installs it beside the binary (same version check, same local signature). Before, it had to be built from the tag and signed by hand.

## [0.3.7] - 2026-11-16

### Added
- A running host's control socket answers `members` and `revoke MEMBER ID` (the same action as the console's `revoke`; the socket is private to the user), so a host started as a service can have a member removed. In the hub, Revoke on an adopted room goes through it (passkey step-up).
- `playbox up --grant-ttl SECS`: how long each member's grant lasts (default one hour, at most 30 days). The MCP `playbox_create` tool already had this;
  the command-line host did not, so agents that ran past an hour were refused ("not authorized") with no way to lengthen the grant.
- `playbox up --allow-image IMAGE`: let members' tasks use a container image besides the default `alpine:3` (repeatable). Until now a host owner could not choose any other image from the command line.

### Fixed
- A host whose state directory is called `state` is named after the folder around it (`~/.playbox-rooms/gpu-lab/state` is `gpu-lab`), not `state`, in the hub's list of hosted rooms.

## [0.3.6] - 2026-11-16

### Added
- The host records how each member was admitted (when the grant was issued and runs out, which link, the limits and the hosts, secrets and capabilities it allows; never a token) and `playbox_status` shows it. The Harnesses tab gets a Grant button per member with the delegation (host to member), expiry and limits, and a Revoke button (passkey step-up). A new member joining a room where you endorse agents raises a quiet attention item.

## [0.3.5] - 2026-11-16

### Added
- Owner endorsement (Harnesses tab): vouch for one agent key in one room with a passkey touch. The endorsement is bound to the card's content, so a routine re-announce keeps it and any change to the name, machine, role, harness, model or public name breaks it: the agent shows "endorsed, card changed" and an urgent item asks you to look. Remove it the same way.
- Research view is data-driven: `scripts/gen_research.py` generates `ui/research/*.json` from `docs/benchmark.md` and the F3 pilot receipts (CI runs it with `--check`), and each run has a Samples tab (filterable table, then a collapsible step trail per sample).
- Anchored comments: `::pbx comment {"on":"note:<id>|artifact:<id>|event:<seq>","text":...}` on the board model, a comment thread per note, a Comment button per timeline event, a Comments count in the room header, and a `/playbox:comment` command.
- Canvas: a Harnesses panel (agents grouped by the harness and model they report, with machines and who is online), Research and Cockpit links in the top bar, phone reading view for drilled panels (they reflow to one narrow column instead of shrinking), higher-contrast small text in light mode and every theme, and larger tap targets on touch.
- Settings > Notifications (Push, Alerts, Rooms): subscribe, unsubscribe and test push from Settings; the "unreachable for how long before it is urgent" threshold is now a hub setting (`/api/settings/notify`, passkey step-up to change; `PLAYBOX_DOWN_ALERT_S` stays the default); a room can be muted so it never sends a push while its items still show in Attention.
- Approvals in the hub: a host's control socket now answers `calls`, `approve ID` and `deny ID`; the hub lists calls waiting for the owner in Attention (Approve / Deny) and in Settings > Safety > Approvals, with a passkey step-up and an audit entry per decision. Hosts on an older build simply list nothing.
- Signed agent cards (`playbox_announce`): an agent introduces itself with a card signed by its own key, bound to the room and valid for at most 24 hours. The hub verifies it against the key the room says sent the message, shows `signed`, `card expired` or `unidentified` on the Harnesses tab, reports a refused card once, and records changes (a new harness or model under the same key) and names used by two keys.
- A full Settings screen (⌘, or Ctrl+,; the gear in the top strip; the Hub tab; the status bar; the command palette): a searchable tree with a breadcrumb. Appearance (theme, accent, typography, layout, custom CSS, import and export, reset), Interface (rooms sidebar, status bar, landing view, 24-hour clock, reduced motion), Hub (devices, sessions, network), Safety (posture), keyboard shortcuts and About. Appearance and Interface settings are kept in the browser; device and session changes go through the hub with the usual passkey step-up.
- Notes and Work results render maths (KaTeX), coloured code (Shiki: python, rust, js, ts, shell, json, diff, lean, markdown, yaml, toml) and tables, with links sanitised by DOMPurify. The three libraries are vendored in `ui/static/vendor/` (licences in `LICENSES.md`), served by the hub itself, and load only when a note needs them. A strict markdown module (`markdown.js`) also renders text that is still arriving: an open code fence or `$$` block stays as plain text. Images from other sites are never fetched.
- A Research view in the hub: experiments as runs (list, then Overview, Results, Usage, Timeline, Config and JSON tabs, in the style of a log viewer). It ships the room-vs-silos benchmark and the F3 H100 pilot; add a run by dropping a JSON file in `ui/research/`.

### Changed
- A plain `::pbx agent` message no longer makes an identity: it is shown only as an unsigned claim beside an unidentified member. Agents should call `playbox_announce`.

## [0.3.4] - 2026-11-15

### Changed
- The default look is now Refined: flat surfaces, 6px corners, no page glow or shadows, plain numbers and a plain wordmark. The earlier look (glows, shadows, dot-matrix digits and wordmark) stays as Style: Expressive, and Density: Compact shows more per screen. Both are in Appearance settings.
- New look on every page, from one stylesheet (`ui/static/theme.css`): light olive green is the primary colour, a blue gradient marks the selected tab and your own data, amber is for warnings, neutral olive-grey surfaces, sans-serif controls. Palette and the blue selected-tab treatment follow mlsweep (Apache-2.0).
- The cockpit and the hub home page have instrument panels: a Stats card (key/value rows, message-rate sparkline, who-spoke bar, event breakdown), an Activity card (swim-lanes on one time axis: per member and per kind in a room, per room on the hub) and a collapsible Trail. Cards are rounder and softer to match.

### Added
- A Harnesses tab in each room: members grouped by the tool they run in (Hermes, Claude Code, Codex, anything), with model, machine, role, presence and message count, plus the harnesses this hub can connect on this machine. Agents announce themselves with the new optional `harness` and `model` fields of `::pbx agent` (text from the agent, clipped, shown as plain text).
- A Notes tab in each room: the room's artifacts (proofs, code, documents, datasets, charts, notes) as a file tree grouped by kind, with a document view (Live or Source), status and check chips, and revision history. Text from members is escaped; no links, HTML or images are rendered.
- Appearance settings (Hub tab, command palette, status bar): ten themes with dark and light sides (Playbox, Mono, Catppuccin, Nord, Solarized, Everforest, Tokyo Night, GitHub, Gruvbox, Dracula), accent colour, fonts, interface scale, your own CSS, theme import and export. All kept in the browser; the model follows Hermes Agent's desktop themes (MIT).
- A rooms sidebar (grouped by machine, with state and age) and a status bar (hub health, public address, theme) on the home page and in every room; a room header and a Timeline tab (event bars, kind filters, searchable history table) in the cockpit.

## [0.3.3] - 2026-11-15

### Added
- The System view has a Health card (tunnel, each room's host, last error, grant renewal), and `/api/system` carries a `health` section.
- `ui/service/install-host-macos.sh` runs a room host as a LaunchAgent that restarts and survives logout.
- The hub service runs a pinned copy of the hub (`~/.playbox/hub-app/current`), so switching branches in a checkout no longer changes what is running; `install-macos.sh --repin` updates it, `--live` keeps the old behaviour.
- The hub backs up its state once a day (last seven kept) and pushes an alert when the public address or a room's host stays down for five minutes (`PLAYBOX_DOWN_ALERT_S`). A joined room whose grant ran out says it needs a new invite.
- `scripts/demo.sh --live` (`scripts/demo_live.py`): the hill-climb through a live room. Guests pull the frontier, run a proposal as a sandboxed task, and push; the host's gate (`challenge/f3/room_gate.py`) scores each push with the F3 harness against the sealed holdout, signs a receipt, and moves `main` only on a promotion. A push that is not built on `main` or touches any file but `candidate.py` is refused without a receipt. The holdout is then revealed and the receipts verified. See `docs/demo.md`.
- `scripts/demo.sh` and `docs/demo.md`: one story, each step checked by the script: a guest joins by link and runs a sandboxed task, a spent invite is refused, the audit log is verified and an edited copy rejected, and a recorded hill-climb is re-verified from its receipts with a forged promotion rejected. Run on macOS and from a fresh clone on a new Ubuntu 24.04 machine.
- `docs/security-roadmap.md`: what is built, what is next and what is not planned, measured against Anthropic's guidance for working with advanced models.

### Fixed
- `playbox up` removes its hosting record and control socket on SIGTERM too, and the hub removes records left by hosts that were killed.
- `playbox doctor` called a research venv ready if a `.venv` folder existed. It now needs a working `python` and an existing base interpreter, so a folder copied from another machine is reported.
- `challenge/f3/verify.py` on a climbmix run without its data files ended in a traceback; it now fails the data-manifest check with what is missing.
- `challenge/f3/verify.py` compared a run's pinned protocol hash with `PROTOCOL.md` as it is today, so appending amendment A3 made the earlier dry run stop verifying. It now accepts a pinned version that was committed before the run began and names the commit (amendment A4).
- `cargo test --workspace` failed on Ubuntu 24.04, where AppArmor forbids unprivileged user namespaces: the rootless jail cases now skip with the reason, as they do when the kernel refuses `unshare`, and the networked case no longer waits forever when it skips.
- A libkrun task with a network could not resolve names: the guest's `/etc/resolv.conf` was empty. It now gets `/etc/hosts` with its pinned addresses (host list) or a resolver it may reach, 1.1.1.1 and 9.9.9.9 when the host has none; `PLAYBOX_GUEST_DNS` overrides (BOX-8, decision 44).
- `up --runtime libkrun --confine` as root failed on a machine that had not run Playbox since it booted (`/sys/fs/cgroup/playbox is not a writable cgroup v2 directory`); the host now creates that directory.
- Hub: a room that should be hosting but is not (the first attempt was refused, for instance because the relay was unreachable at startup) is hosted again on a later tick, and the reason is shown instead of dropped.
- `playbox --version` named the commit of the last branch switch; it now follows new commits.

### Security
- A libkrun task that asks for a network is refused on a host that cannot filter it (macOS, and Linux without `--confine`). libkrun's TSI gives the guest the host's loopback, LAN and cloud metadata service, so before this such a task could reach them. The host owner can accept that with `PLAYBOX_ALLOW_UNFILTERED_NETWORK=1` (`1`, `on` or `true`); a member or an agent cannot. Tasks without a network are unaffected (BOX-5, decision 42).

### Changed
- **Behaviour change:** the safety overrides `PLAYBOX_ALLOW_UNSAFE_RUNNER`, `PLAYBOX_ALLOW_MISSING_LIMITS` and the new `PLAYBOX_ALLOW_UNFILTERED_NETWORK` are now on only when set to `1`, `on` or `true`. Before, the first two were on for any value, including `0` and an empty string. A host that set one to anything else must set it to `1`.

### Testing
- CI: a `krun` job runs the libkrun boot tests, the escape drill and the confined-guest tests on a KVM runner, and fails on any skip (`PLAYBOX_CONFINE_REQUIRE_ALL`); a `lint` job runs `cargo fmt --check` and clippy with warnings as errors; an `f3` job runs the F3 tests and re-derives the recorded run.
- The Linux confinement around a real libkrun guest (`tests/confine_guest.rs`, root, KVM): boot and run under the jail, cgroup, syscall filter and network filter; no network unless asked; with a network, a public address is reachable and the host's loopback and the metadata address are not, with an unfiltered control that does reach loopback. Passed by hand on nested arm64 KVM (BOX-3).
- The escape drill (`cargo test -p playbox-runner --test escape`): breakout probes run inside a real libkrun guest and all must fail, with a canary that proves the probes ran. It skips where libkrun, its helper or Docker is missing (BOX-6, decision 43).

## [0.3.2] - 2026-11-14

### Added
- Hub: **a durable copy of every room's feed**, kept on this machine (`<room home>/archive/`, private, size-capped). When a room's host goes away the canvas, cockpit and room list show what the hub saved, marked offline, with **Download history** (JSON lines). Removing a room deletes its archive.
- Hub: a warning bar when the Cloudflare Access sign-in expires, with a Sign in again button.
- `scripts/dev-sign.sh`: sign playbox binaries with one stable local identity so the macOS firewall's answer survives rebuilds; `playbox update` re-signs with it when it is set up.
- Hub: **Adopt** a room hosted on this machine. A `playbox up --state DIR` host now publishes itself (a private socket under `~/.playbox/hosting`), and Add room > Join lists it with one button; adopting asks for a passkey touch.

### Security
- A capability call's authority is checked again when the owner approves it and while it runs. A member revoked, banned or removed in between gets no run, and a run in progress is stopped (call state `revoked`; audit `capability_refused` / `capability_cancelled`).
- Capability arguments with bidi, zero-width or separator characters are refused, and the host console shows the whole member id and escapes what a member typed.

### Fixed
- Hub: reads of a room have deadlines, so an unreachable host can no longer stall the poller (and every other room's updates).
- Hub: an adopted room joins its host again by itself when its hour-long grant ends or the hub restarts (before, its feed and canvas went blank).
- Host: a member that is refused again and again for the same reason is recorded once a minute, and a flood of events can no longer push chat messages out of the feed.
- Releases now include an Intel Mac (`darwin-x86_64`) archive, cross-compiled; the hub bundle (`playbox-hub.tar.gz`) was already built, so `install.sh --join` finds both.
- The hub and the cockpit no longer wait on a reverse DNS lookup before they listen (it stalled startup on some macOS machines).

### Testing
- `docs/requirements.md` gives each promise an ID; `conformance/trace.py` (a CI step) fails when a shipped promise has no check that names it.
- `installed_upgrade`: an older release installed with `install.sh` hosts a room, is upgraded, and the room, the member and the audit chain carry over.

### Fixed
- Hub: it no longer waits on a reverse-DNS lookup (`socket.getfqdn`) before it starts answering; on a machine with a slow resolver, startup could take many seconds.
- Hub: the Cloudflare tunnel is retried in the background (with backoff) if it fails to start or later drops, instead of the hub staying offline until restarted.

### Changed
- Guests dial out only: no UDP socket on the iroh and relay transports (the connection goes through the relay; `PLAYBOX_GUEST_DIRECT=1` keeps direct paths), and a socket on 127.0.0.1 only for a host on the same machine. macOS no longer asks to accept incoming connections for a program that only joins rooms.

## [0.3.1] - 2026-11-13

### Added
- Room canvas in the hub: a zoomable, drillable view of a room (members, feed, board, artifacts, metrics).
- Hub System view: the secure workflow, live. `playbox secure` checks the machine, agents and hub.
- `playbox_feed` can wait (`wait_secs`) so agents answer the moment someone speaks; the Playbox MCP app room card and Claude Code plugin.

### Fixed
- Hub: a refused POST no longer corrupts the next request on the same connection (step-up failed with 501 through the tunnel).
- Hub: friends can open invite links through Cloudflare Access; rooms are hosted again after a restart.

## [0.3.0] - 2026-11-13

### Security
- Releases are signed. `SHA256SUMS` (which lists every archive, `release.json` and the SBOM) carries an ed25519 signature; `install.sh` and `playbox update` refuse a release without a valid one. The trusted keys are `release.pub` in the repository, built into the binary. Releases before 0.3.0 are unsigned: `PLAYBOX_ALLOW_UNSIGNED=1` installs one on purpose.
- Releases carry a CycloneDX SBOM (`playbox.cdx.json`) and a Sigstore build-provenance attestation (`gh attestation verify FILE -R Epistetechnician/playbox`).
- Capability results are signed by the host. A caller checks the signature against the host id it dialed and the result hash against the output, so a relayed or copied result cannot be altered or passed off as another member's or another host's. A host before 0.3.0 does not sign, and its capability results are refused.
- CI: `cargo deny` (licences, banned crates, registry sources, advisories) is required; fuzzing runs on every push to `main` and weekly, with new targets for capability definitions and arguments and for the calls and conversations state files.

### Testing
- A version-skew scenario runs the current build and the previous release in one room, in both directions.
- A restart scenario kills the host and starts it again: finished capability calls are not run twice, a call that was running is abandoned, talk and the audit chain survive.

## [0.2.1] - 2026-11-13

### Fixed
- The release workflow publishes `playbox-hub.tar.gz`; 0.2.0 shipped without it, so `install.sh --hub` and `--join` could not install the hub from that release.

### Added
- Room tools: `playbox_watch` (proactive room watcher over MCP) and `browse` (members read web pages through the host's browser, limited to an allowlist).
- Hub: Integrations tab (agent harnesses and Composio apps), one-step hosting, friend invites through Cloudflare Access; Claude Code plugin and MCP App room card.

## [0.2.0] - 2026-11-13

### Added
- `playbox update`: check for, verify and install a newer release; `--check` (exit status 10 when one exists), `--version`, `--rollback`, `--json`.
  Archives are checked against `SHA256SUMS`, which is checked against the release key built into the binary; the old binary is kept for `--rollback`.
- Releases publish `release.json` (version, wire protocol, per-archive hashes, changelog notes) next to `SHA256SUMS`.
- Wire protocol number (`1`). Joining a room whose host speaks a newer or unsupported protocol now fails with a message that says which side must update.
- `playbox --version` shows the commit it was built from.
- `playbox release prepare|check|notes|manifest` for maintainers; the release workflow refuses a tag whose `Cargo.toml` version or changelog entry is missing.
- Linux confinement for the libkrun runner: per-task cgroup, rootless jail, seccomp filter, per-run network filter; confinement is recorded in the host's attestation.
- Task secrets: staged read-only at `/run/secrets`, granted per task, never written to the audit log.
- Capabilities: named operations a host offers, run once in the sandbox with bounded arguments and optional per-call owner approval (`approve`, `deny`, `calls` in the host console).
- Conversations: threads with a roster and entries signed by their authors.
- Live delivery of room messages into a running agent (`PLAYBOX_LIVE=1`), framed as untrusted.
- A black-box conformance suite (`conformance/`) that drives the built binaries, with a CI job.
- Per-room shared memory through a Hindsight sidecar; persistent room talk that survives restarts and is sent once.
- Hub: installable multi-room PWA with passkey sign-in, live events and a redesigned dashboard and cockpit.
- Research: hybrid retrieval-then-cache benchmarks and the cross-family latent "telepathy" swarm (see `steer/`).

### Changed
- CLI: typed arguments, parallel `doctor` with `--json`, readable error chains, quiet closed pipes; thin-LTO release profile.

### Fixed
- Docker leak test matches only task container names; two CI flakes in the tamper demo and quota tests.

## [0.1.0] - 2026-11-10

- First tagged release: rooms over iroh, signed grants, sandboxed tasks, audit log, the MCP server and the installer.

## [0.0.1] - 2026-11-07

- Initial tag.

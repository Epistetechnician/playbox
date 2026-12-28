# Capabilities: named operations a host offers to members

A host owner lists operations in a JSON file and starts the room with `playbox up --runtime docker --capabilities caps.json`.
A member sees the names and parameters (not the commands) and calls them; each call runs once in the host's sandbox.

```json
[{
  "name": "run-tests",
  "argv": ["cargo", "test", "{filter}"],
  "params": {"filter": {"allowed": ["unit", "integration"], "max_len": 16}},
  "approval": true,
  "image": "rust:1.93",
  "timeout_secs": 600
}]
```

## Read-only or mutating

Every capability is one or the other, and the host decides which. **Untagged means mutating, and each call to a mutating capability waits
for the owner.**

| Owner starts the room with | Effect | Each call |
|---|---|---|
| nothing | mutating | waits for approval |
| `--read-only-cap NAME` | read-only | runs at once |
| `--unattended-cap NAME` | still mutating | runs at once; the audit log says `unattended` |

Both flags repeat or take a comma-separated list, and a name the room does not offer is an error. A definition may carry an `effect`, but it
is only a claim: `"mutating"` is honored over `--read-only-cap`, and `"read_only"`, a misspelling or anything else is not enough to skip
approval. `"approval": true` wins over both flags. The tag is the owner's statement; Playbox does not inspect what the command does.

In the built-in templates only `git_status`, `secret_scan`, `health_check` and `status` are read-only. The rest need approval.

A room an agent hosts through MCP takes the same two lists from the server's environment, `PLAYBOX_READ_ONLY_CAPS` and
`PLAYBOX_UNATTENDED_CAPS`, so the agent cannot set them by a tool argument, and `playbox_policy` refuses to turn an approval off. Waiting
calls there are approved as described [below](#rooms-hosted-through-mcp). The variables match by name, so
do not list a name unless you trust whatever the agent defines under it.

**Upgrading.** Rooms, grants, capability files and stored calls load unchanged, but a capability that ran without approval now waits for it.
`"approval": false` in the file does not opt out, because it is also the default. Restart with `--unattended-cap NAME` to keep the old
behavior, or turn approval off for a running room in the hub's policy card (this lasts until the restart).

## Approving a call

`calls` in `up --console` lists each waiting call with an approval id. `approve APPROVAL_ID` runs it. The id is a blake3 hash over the member,
call id, capability name, arguments digest, capability definition, expiry and a random nonce, so it cannot stand for another member's call,
other arguments or an edited command. It works once and lasts 15 minutes from the call; an approved call that is still queued then does not
start. A call id or `member/id` is enough to `deny` but not to `approve`. No member operation approves a call.

### Rooms hosted through MCP

The hosting agent can list and deny waiting calls but cannot approve one: that takes a signature by a key the server was started with.

1. Run `playbox approver-key` and start the server with `PLAYBOX_APPROVERS` set to the public key it prints.
2. `playbox_approvals` lists each waiting call: `runs` (approval id, member, full command, image) and an `approve_command`.
   `playbox_status` shows how many are waiting.
3. Read the command, then run `approve_command` in your own terminal. It prints a capability that is good for 5 minutes and one use.
4. The agent passes it back as `playbox_approvals approval_id=… capability=…`, and the call runs. `deny=true` refuses a call and needs no
   capability.

The signature covers the whole `runs` text, so an agent that shows you one call cannot use your approval for another. Three refused
capabilities freeze approvals, and the other guarded tools, until the server restarts. Without `PLAYBOX_APPROVERS` calls can only be denied or
expire. An agent that can read your approver key can sign for you: `playbox approve` uses `~/.playbox/approver.key` by default, so if the
agent has a shell as your user, keep the key on another machine or account and pass it with `--key`. `playbox-rap` does not ask about these
calls through `user_choice`; use `playbox approve`.

What is enforced, and where:

| Property | How |
|---|---|
| Only granted members | the grant lists `cap/NAME` in the same allow-list as hosts and secrets; a member can narrow it offline, never widen it |
| Bounded arguments | every parameter is declared; values outside `allowed`, over `max_len`, with control characters, or (when unlisted) starting with `-` are refused at submission. Values are separate argv entries and are substituted in one pass, so a value cannot add words, flags or placeholders |
| Not the owner's authority | the command runs through the host's runner (microVM or container) in an empty scratch directory with the capability's image, memory and time |
| Exactly once | the call is written to `calls.json` before it runs; the same `(member, call_id)` with the same request returns the same call; a different request under the same id is refused; after a restart a running call becomes `abandoned` and is never re-run |
| Owner approval | a mutating call, or one with `"approval": true`, waits (the member's authority is checked again when the call starts and while it runs: a member revoked in between gets no run, and a run in progress is stopped); the owner uses `approve APPROVAL_ID` / `deny ID` in `up --console` (`calls` lists them), or a signed capability in a room hosted through MCP; unanswered calls expire after 15 minutes |
| Verifiable result | `result_hash` is blake3 over a canonical encoding (sorted keys) of call id, name, arguments, exit code, timeout flag and output; the same hash is in the audit log (`capability_result`), as are `capability_policy` (each capability's tag and whether it is unattended, at start and on change), `capability_call` (with `effect` and `approval`: `owner`, `unattended` or `not_required`) and `capability_decision` (with the approval id) |
| Host-signed result | The host signs (ed25519, its endpoint key, which is its id) `playbox.cap-result.v1`, its id, the member, call id, capability, request hash, state and `result_hash`. The caller verifies that against the host id it dialed and recomputes `result_hash` from the output, so a relayed or stored result cannot be altered, moved to another member or call, or attributed to another host. Hosts before 0.3.0 do not sign; their results are refused |
| Untrusted output | the MCP tool registers stdout and stderr as untrusted text in the witness tracker, like a remote task's output |

Members: `playbox_capabilities` lists, `playbox_capability_call name=… args={…} call_id=…` calls. Pass your own `call_id` so a retry
after a dropped connection cannot run the command twice.

Limits: 8 open calls and 256 stored calls per member, 16 arguments, output clipped to 64 KiB. Not built: arguments as Biscuit checks
(today the bounds are the host's definition, enforced by the host, not carried in the token). Results are signed by the host key (see above).

Cost of the tag for a read-only call, against the version before it (Apple silicon laptop shared with other work, release build, 2026-12-28,
median of 20 runs each, order alternated): recording a call takes 21.4 µs instead of 21.3 µs, and a whole host-side call with a runner that does
nothing takes 318 µs instead of 293 µs, about 25 µs or 9% more. A real sandbox start is not included. The benchmark writes the audit log to
stderr (discarded) and polls for the result, so part of the difference may be lock contention with the poller; the cause was not isolated.
Repeat with `cargo run --release -p playbox-net --example capability_overhead 2>/dev/null`.

The Lean model in `lean/Playbox/Grants.lean` covers grants: attenuation, expiry, revocation and resource limits. It has no notion of
capability effects or approvals, so nothing in this file is proved there; tests check it.

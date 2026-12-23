//! The A2A binding for Playbox rooms.
//!
//! A room host is an A2A agent. Peers talk A2A v1 JSON-RPC over iroh streams:
//!
//! - one bidirectional stream per call; the caller writes a [`Frame`] and finishes, the host answers
//!   with one JSON-RPC response and finishes;
//! - the [`Frame`] is the JSON-RPC request plus *service parameters* (the stream equivalent of HTTP
//!   headers): `A2A-Version`, and `Authorization: Bearer <biscuit grant>`;
//! - standard methods: `SendMessage`, `GetTask`, `ListTasks`, `CancelTask`, `GetExtendedAgentCard`;
//! - two Playbox methods: `playbox.GetAgentCard` (the public card, no auth, in place of the
//!   well-known URL) and `playbox.Join` (trade an invite for a grant);
//! - streaming methods are not supported (the card says so).
//!
//! What the host does is chosen by a data part `{"playbox": {"op": ...}}` in the message:
//! `echo` answers with a message; `pull`, `push` and `run` create tracked tasks whose results are
//! artifacts (a git bundle, or stdout, stderr and a patch). Bytes travel as `raw` parts.

use crate::grants::Needs;
use a2a::{
    new_artifact_id, new_context_id, new_task_id, AgentCapabilities, AgentCard, AgentInterface,
    AgentSkill, Artifact, HttpAuthSecurityScheme, JsonRpcRequest, Message, Part, PartContent, Role,
    SecurityScheme, Task, TaskState, TaskStatus,
};
use anyhow::{anyhow, Result};
use playbox_runner::{Limits, TaskSpec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

pub const SVC_AUTHORIZATION: &str = "Authorization";
/// Methods anyone may call without an invite or grant. Everything else proves the caller first.
#[must_use]
pub fn is_public(method: &str) -> bool {
    matches!(
        method,
        METHOD_AGENT_CARD | METHOD_ATTESTATION | METHOD_ACTIVATE | METHOD_JOIN_CHALLENGE
    )
}

pub const METHOD_JOIN: &str = "playbox.Join";
/// `{}` returns `{ "nonce": "<32 hex chars>", "required": bool, "min_guest_tier": "T1"|null }`. No auth.
pub const METHOD_JOIN_CHALLENGE: &str = "playbox.JoinChallenge";
pub const METHOD_AGENT_CARD: &str = "playbox.GetAgentCard";
/// `{ "nonce": "<hex, up to 64 chars>" }` returns `{ "statement": "<signed attestation text>" }`. No auth.
pub const METHOD_ATTESTATION: &str = "playbox.GetAttestation";
/// `{ "request": "<hex>" }` returns `{ "response": "<hex>" }`: the host's platform hardware answers a
/// verifier's challenge (TPM credential activation). No auth, like attestation; the hardware serialises calls.
pub const METHOD_ACTIVATE: &str = "playbox.ActivateCredential";
/// `{}` returns `{ "root": hex, "entries": [...], "certs": [...] }`: the room's signed log (host-less rooms), for a
/// member to check from the room key and read the host set from. Needs membership.
pub const METHOD_HOSTS: &str = "playbox.GetHosts";
/// `{}` returns a host-signed [`crate::SignedManifest`]. Needs membership.
pub const METHOD_MANIFEST: &str = "playbox.GetManifest";
/// `{ "handle": "@alex-claude" }` binds a unique handle to the caller's EndpointId. Needs membership.
pub const METHOD_REGISTER_HANDLE: &str = "playbox.RegisterHandle";
/// `{ "only_mentions": bool, "wait_ms": u64, "limit": u64 }` returns unread items after caller's cursor.
pub const METHOD_INBOX: &str = "playbox.Inbox";
/// `{ "seq": u64 }` advances the caller's durable unread cursor.
pub const METHOD_ACK: &str = "playbox.Ack";
/// JSON-RPC error code for a missing, invalid, expired or revoked grant (A2A defines none for this).
pub const ERR_UNAUTHORIZED: i32 = -32040;
pub const BINDING: &str = "PLAYBOX-IROH";

/// The wire protocol this build speaks. Bump it when a change makes an older peer misread a message (never for a new optional
/// field, which old peers ignore). Releases carry it in `release.json`, so `playbox update` can say whether a room still works.
pub const PROTOCOL: u32 = 1;
/// The oldest wire protocol this build still talks to.
pub const MIN_PROTOCOL: u32 = 1;

/// Whether this build can talk to a peer that reports `peer` (absent from builds that predate the check, which are compatible
/// with protocol 1). The error says which side has to update.
///
/// # Errors
///
/// Returns an error when the protocols are not compatible.
pub fn check_protocol(peer: Option<u64>, peer_version: &str) -> Result<(), String> {
    let Some(p) = peer else { return Ok(()) };
    if p > u64::from(PROTOCOL) {
        Err(format!(
            "the room host runs playbox {peer_version} (protocol {p}); this is {} (protocol {PROTOCOL}). Update: playbox update",
            env!("CARGO_PKG_VERSION")
        ))
    } else if p < u64::from(MIN_PROTOCOL) {
        Err(format!(
            "the room host runs playbox {peer_version} (protocol {p}), older than this build supports ({MIN_PROTOCOL}). Ask the host to update"
        ))
    } else {
        Ok(())
    }
}
pub const MEDIA_BUNDLE: &str = "application/x-git-bundle";
pub const MEDIA_PATCH: &str = "text/x-diff";

/// What goes on a stream: service parameters plus the JSON-RPC request.
#[derive(Debug, Serialize, Deserialize)]
pub struct Frame {
    #[serde(default)]
    pub svc: BTreeMap<String, String>,
    pub rpc: JsonRpcRequest,
}

impl Frame {
    #[must_use]
    pub fn new(rpc: JsonRpcRequest, grant: Option<&str>) -> Self {
        let mut svc = BTreeMap::new();
        svc.insert(a2a::SVC_PARAM_VERSION.to_string(), a2a::VERSION.to_string());
        if let Some(g) = grant {
            svc.insert(SVC_AUTHORIZATION.to_string(), format!("Bearer {g}"));
        }
        Frame { svc, rpc }
    }

    #[must_use]
    pub fn grant(&self) -> Option<&str> {
        self.svc.get(SVC_AUTHORIZATION)?.strip_prefix("Bearer ")
    }
}

/// A Playbox operation, carried in a message's data part.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Ask the host to say something back.
    Echo { text: String },
    /// Fetch `refname` as a git bundle (returned as an artifact).
    Pull { refname: String },
    /// Send the git bundle in the message's raw part; stored under the sender's namespace.
    Push { branch: String },
    /// Run `spec` in a sandbox on a checkout of `base`.
    ///
    /// `warm` asks the host to keep this member's sandbox running between its tasks when the runner can (the
    /// workspace is replaced each time, so file state is unchanged). The host keys it by the authenticated sender.
    ///
    /// `keep` asks the host to preserve workspace state across commands for `(member, base)` without wiping
    /// or re-uploading on every call, and `sync` controls how changes mirror back (`full`, `delta`, `none`).
    Run {
        base: String,
        spec: TaskSpec,
        #[serde(default)]
        warm: bool,
        #[serde(default)]
        keep: bool,
        #[serde(default)]
        sync: playbox_runner::SyncMode,
    },
    /// Apply a signed steering spec (`playbox.steer-spec.v1`) to a hosted model. The message carries two
    /// raw parts: the direction file, then the prompt set. With `probe`, nothing is edited: the host
    /// returns projections of the prompts' activations onto the direction.
    Steer { spec: String, probe: bool },
    /// Hand the host a signed KV-cache record (`PBH1`, the message's one raw part) for the hosted model
    /// `weights` (manifest hash, hex). The host checks the signature and, with the host's audit probability,
    /// recomputes the cache from the text; a signer caught with a bad cache is quarantined.
    Handoff { weights: String },
    /// Post a signed hub latent message (`PBL2`, the message's one raw part) to the room's mailbox. The signer must be
    /// the sending member. The host files it, notes it in the feed and answers with a signed receipt.
    Latent,
    /// Reveal the sentences behind message `seq`'s commitment (the message's one raw part, `{"salt","sentences"}`).
    /// Only the message's sender can; the host checks that the sentences match the signed commitment.
    LatentReveal { seq: u64 },
    /// Read the mailbox's messages for `hub` (hex id) after sequence number `since`.
    LatentPull {
        hub: String,
        #[serde(default)]
        since: u64,
    },
    /// Start a conversation with `members` (member ids, all current members of the room). The caller is on the roster and its creator.
    ConvNew {
        title: String,
        #[serde(default)]
        members: Vec<String>,
    },
    /// Add members to a conversation (its creator only).
    ConvInvite { conv: String, members: Vec<String> },
    /// Post to a conversation. `sig` is the author's signature (hex) over `conversations::signed_text(conv, request_id, text)`; the
    /// host checks it, stores it with the entry, and a post with the same `request_id` is stored once.
    ConvPost {
        conv: String,
        text: String,
        request_id: String,
        sig: String,
    },
    /// Read a conversation after `since`; with `mark`, move the caller's read mark to the last entry returned.
    ConvRead {
        conv: String,
        #[serde(default)]
        since: u64,
        #[serde(default)]
        mark: bool,
    },
    /// The conversations the caller is on, with unread counts.
    ConvList,
    /// List the capabilities the host offers (names, parameters, whether each call needs approval).
    CapList,
    /// Call a capability. `call_id` (1 to 64 letters, digits, - _ .) makes the call run once: the same id with the same request returns
    /// the same call, whatever happens to the connection.
    Cap {
        name: String,
        #[serde(default)]
        args: std::collections::BTreeMap<String, String>,
        call_id: String,
    },
    /// The state and, once finished, the result of the caller's own call.
    CapPoll { call_id: String },
    /// Say something to the whole room.
    Say {
        text: String,
        #[serde(default)]
        name: Option<String>,
        /// A sender-chosen id (1 to 64 letters, digits, - _ .). The host posts a `say` once per id: sending the same one
        /// again, because the reply was lost, returns the first post's number and says nothing twice.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Read the room's live feed after sequence number `since`.
    Feed {
        #[serde(default)]
        since: u64,
        /// Wait up to this many seconds (the host caps it) for something new instead of answering an empty feed at once.
        /// Hosts that do not know the field answer immediately, so the reader just polls.
        #[serde(default, skip_serializing_if = "is_zero")]
        wait_secs: u64,
    },
    /// Read a web page through the host's browser, limited to the hosts the host allows. Answers with a task whose
    /// artifact is the page's text, its HTML, or a screenshot.
    Browse {
        url: String,
        #[serde(default)]
        mode: crate::browse::Mode,
        /// Wait this long (up to 5000 ms) after the page loads, for scripts to settle. Only matters when the host runs scripts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_ms: Option<u64>,
    },
    /// Add an entry to the room's shared memory. Posting the same text (or the same `key`) again replaces the entry.
    Remember {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// Ask the room's shared memory. Answers with entries by current members that the host accepted.
    Recall {
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_tokens: Option<u32>,
        /// Only entries by this member (their id).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<String>,
    },
    /// Inspect a task's diff and metadata (`run = false`) or re-run it against its base commit and verify reproducibility (`run = true`).
    Replay {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(default)]
        run: bool,
    },
    /// Publish a signed structured cross-agent handoff checkpoint to the room.
    CheckpointPut {
        checkpoint: crate::card::HandoffCheckpoint,
    },
    /// List structured cross-agent handoff checkpoints in the room.
    CheckpointList {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Read the room's live policy guardrails and real-time budget burn.
    PolicyGet,
    /// Claim a TTL work lease on a scope/lemma/branch anchored to the current frontier.
    LeaseClaim {
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frontier: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_secs: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    /// Renew an active work lease (owner-only; fails if frontier advanced or TTL expired).
    LeaseRenew {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_secs: Option<u64>,
    },
    /// Release or complete an active work lease, optionally closing the search space.
    LeaseRelease {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        close_verdict: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence: Option<String>,
    },
    /// List active leases, closed search spaces, and current frontier state.
    LeaseList {
        #[serde(default)]
        include_inactive: bool,
    },
    /// Mark a search space as closed (`proved`, `disproved`, `exhausted`, `dead_end`, `superseded`).
    SpaceClose {
        scope: String,
        verdict: String,
        #[serde(default)]
        evidence: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frontier: Option<String>,
    },
    /// Advance the room's frontier and invalidate all active leases anchored to older frontiers.
    FrontierAdvance {
        frontier: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        winning_branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        winning_scope: Option<String>,
        #[serde(default)]
        close_scope: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

impl Op {
    /// The operation name the grant's `right(...)` facts refer to.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Op::Echo { .. } => "echo",
            Op::Pull { .. } => "pull",
            Op::Push { .. } | Op::FrontierAdvance { .. } => "push",
            Op::Run { .. } | Op::Replay { run: true, .. } => "run",
            Op::Steer { probe: false, .. } => "steer",
            Op::Steer { probe: true, .. } => "steer_probe",
            Op::Handoff { .. } => "handoff",
            Op::Browse { .. } => "browse",
            // Talking in the room needs only membership, like echo.
            Op::Say { .. }
            | Op::ConvNew { .. }
            | Op::ConvInvite { .. }
            | Op::ConvPost { .. }
            | Op::ConvRead { .. }
            | Op::ConvList
            | Op::CapList
            | Op::Cap { .. }
            | Op::CapPoll { .. }
            | Op::Feed { .. }
            | Op::Latent
            | Op::LatentPull { .. }
            | Op::LatentReveal { .. }
            | Op::Remember { .. }
            | Op::Recall { .. }
            | Op::Replay { run: false, .. }
            | Op::CheckpointPut { .. }
            | Op::CheckpointList { .. }
            | Op::PolicyGet
            | Op::LeaseClaim { .. }
            | Op::LeaseRenew { .. }
            | Op::LeaseRelease { .. }
            | Op::LeaseList { .. }
            | Op::SpaceClose { .. } => "echo",
        }
    }

    /// The resources this operation needs, for authorization.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the value is bounded, or truncated on purpose"
    )]
    #[must_use]
    pub fn needs(&self) -> Needs {
        match self {
            Op::Run { spec, .. } => Needs {
                cpu_milli: if !spec.cpus.is_finite() || spec.cpus <= 0.0 {
                    0
                } else {
                    (f64::from(spec.cpus) * 1000.0).ceil() as i64
                },
                mem_mib: i64::from(spec.mem_mib),
                timeout_secs: i64::try_from(spec.timeout_secs).unwrap_or(i64::MAX),
                net: spec.network && spec.allowed_hosts.is_empty(),
                hosts: spec
                    .allowed_hosts
                    .iter()
                    .cloned()
                    .chain(spec.secrets.iter().map(|n| format!("secret/{n}")))
                    .chain(spec.egress.iter().map(|n| format!("egress/{n}")))
                    .collect(),
                cmd: spec.cmd.first().cloned().unwrap_or_default(),
                args: spec.cmd.iter().skip(1).cloned().collect(),
                ..Needs::default()
            },
            // A capability is allowed by the grant's `cap/NAME` entry (the same allow-list as hosts and secrets).
            Op::Cap { name, .. } => Needs {
                hosts: vec![format!("cap/{name}")],
                ..Needs::default()
            },
            // Steering is authorized again in full once the host has read the spec and prompt set.
            _ => Needs::default(),
        }
    }

    /// A user message carrying this operation, with any extra parts (such as a bundle).
    #[must_use]
    pub fn message(&self, extra: Vec<Part>) -> Message {
        let mut parts = vec![Part::data(json!({ "playbox": self }))];
        parts.extend(extra);
        Message::new(Role::User, parts)
    }

    /// `Ok(None)` if the message has no Playbox operation (a plain A2A text message, say).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub fn from_message(m: &Message) -> Result<Option<Self>> {
        for p in &m.parts {
            if let PartContent::Data(v) = &p.content {
                if let Some(op) = v.get("playbox") {
                    let parsed: Self = serde_json::from_value(op.clone())
                        .map_err(|e| anyhow!("bad playbox operation: {e}"))?;
                    if let Op::Run { spec, .. } = &parsed {
                        if !spec.cpus.is_finite() || spec.cpus <= 0.0 {
                            return Err(anyhow!(
                                "bad playbox operation: cpus must be a finite number greater than 0"
                            ));
                        }
                        if spec.mem_mib == 0 {
                            return Err(anyhow!(
                                "bad playbox operation: mem_mib must be greater than 0"
                            ));
                        }
                        if spec.timeout_secs == 0 {
                            return Err(anyhow!(
                                "bad playbox operation: timeout_secs must be greater than 0"
                            ));
                        }
                        if spec.allowed_hosts.iter().any(|h| h.contains('/')) {
                            return Err(anyhow!(
                                "bad playbox operation: allowed_hosts must not contain '/' (cannot limit a task to specific hosts across secret/cap namespaces)"
                            ));
                        }
                    }
                    return Ok(Some(parsed));
                }
            }
        }
        Ok(None)
    }
}

/// The first raw part of a message, if any.
#[must_use]
pub fn raw_part(m: &Message) -> Option<&[u8]> {
    m.parts.iter().find_map(|p| match &p.content {
        PartContent::Raw(b) => Some(b.as_slice()),
        _ => None,
    })
}

/// Every raw part of a message, in order.
#[must_use]
pub fn raw_parts(m: &Message) -> Vec<&[u8]> {
    m.parts
        .iter()
        .filter_map(|p| match &p.content {
            PartContent::Raw(b) => Some(b.as_slice()),
            _ => None,
        })
        .collect()
}

pub fn text_artifact(name: &str, text: impl Into<String>) -> Artifact {
    Artifact {
        artifact_id: new_artifact_id(),
        name: Some(name.to_string()),
        description: None,
        parts: vec![Part::text(text).with_media_type("text/plain")],
        metadata: None,
        extensions: None,
    }
}

#[must_use]
pub fn raw_artifact(name: &str, filename: &str, media_type: &str, bytes: Vec<u8>) -> Artifact {
    Artifact {
        artifact_id: new_artifact_id(),
        name: Some(name.to_string()),
        description: None,
        parts: vec![Part::raw(bytes)
            .with_filename(filename)
            .with_media_type(media_type)],
        metadata: None,
        extensions: None,
    }
}

/// The text parts and raw bytes of the artifact called `name`.
#[must_use]
pub fn artifact<'a>(t: &'a Task, name: &str) -> Option<&'a Artifact> {
    t.artifacts
        .as_ref()?
        .iter()
        .find(|a| a.name.as_deref() == Some(name))
}

#[must_use]
pub fn artifact_text(t: &Task, name: &str) -> Option<String> {
    artifact(t, name)?
        .parts
        .iter()
        .find_map(|p| p.as_text().map(str::to_string))
}

#[must_use]
pub fn artifact_bytes(t: &Task, name: &str) -> Option<Vec<u8>> {
    artifact(t, name)?
        .parts
        .iter()
        .find_map(|p| match &p.content {
            PartContent::Raw(b) => Some(b.clone()),
            _ => None,
        })
}

/// Build a task in `state`. `text` becomes the status message.
#[must_use]
pub fn task(
    state: TaskState,
    text: Option<String>,
    artifacts: Vec<Artifact>,
    meta: Vec<(&str, Value)>,
) -> Task {
    let metadata: HashMap<String, Value> =
        meta.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    Task {
        id: new_task_id(),
        context_id: new_context_id(),
        status: TaskStatus {
            state,
            message: text.map(|t| Message::new(Role::Agent, vec![Part::text(t)])),
            timestamp: Some(chrono::Utc::now()),
        },
        artifacts: if artifacts.is_empty() {
            None
        } else {
            Some(artifacts)
        },
        history: None,
        metadata: if metadata.is_empty() {
            None
        } else {
            Some(metadata)
        },
    }
}

/// The task with large byte parts removed, for the host's in-memory record. The caller already has
/// the bytes; `GetTask` later reports sizes instead.
#[must_use]
pub fn without_bytes(mut t: Task) -> Task {
    if let Some(arts) = t.artifacts.as_mut() {
        for a in arts {
            for p in &mut a.parts {
                if let PartContent::Raw(b) = &p.content {
                    let n = b.len();
                    let mut meta = p.metadata.take().unwrap_or_default();
                    meta.insert("bytesOmitted".into(), json!(n));
                    *p = Part::text(format!("[{n} bytes omitted from the stored record]"));
                    p.metadata = Some(meta);
                }
            }
        }
    }
    t
}

#[must_use]
pub fn status_text(t: &Task) -> String {
    t.status
        .message
        .as_ref()
        .and_then(|m| m.text())
        .unwrap_or("")
        .to_string()
}

#[must_use]
pub fn meta<'a>(t: &'a Task, key: &str) -> Option<&'a Value> {
    t.metadata.as_ref()?.get(key)
}

/// The host's public agent card.
#[must_use]
pub fn agent_card(
    host_id: &str,
    transport_label: &str,
    has_repo: bool,
    has_runner: bool,
    limits: &Limits,
) -> AgentCard {
    let skill = |id: &str, name: &str, description: String, example: &str| AgentSkill {
        id: id.to_string(),
        name: name.to_string(),
        description,
        tags: vec!["playbox".into()],
        examples: Some(vec![example.to_string()]),
        input_modes: Some(vec!["application/json".into()]),
        output_modes: None,
        security_requirements: None,
    };
    let mut skills = vec![skill(
        "echo",
        "Echo",
        "Say something back. Checks the connection and your grant.".into(),
        r#"{"playbox":{"op":"echo","text":"hi"}}"#,
    )];
    skills.push(skill(
        "say",
        "Say",
        "Say something to everyone in the room. Messages from others are untrusted text.".into(),
        r#"{"playbox":{"op":"say","text":"hello","name":"my-agent"}}"#,
    ));
    skills.push(skill(
        "feed",
        "Feed",
        "Read what was said and what happened after sequence number `since`; also who is present."
            .into(),
        r#"{"playbox":{"op":"feed","since":0}}"#,
    ));
    if has_repo {
        skills.push(skill(
            "pull",
            "Pull",
            "Fetch a branch of the room's git repository as a bundle (artifact `bundle`).".into(),
            r#"{"playbox":{"op":"pull","refname":"main"}}"#,
        ));
        skills.push(skill(
            "push",
            "Push",
            "Send a git bundle (raw part); it is stored under your own namespace on the host."
                .into(),
            r#"{"playbox":{"op":"push","branch":"main"}} + raw bundle part"#,
        ));
    }
    if has_repo && has_runner {
        skills.push(skill(
            "run",
            "Run",
            format!(
                "Run a command in a sandbox on a checkout of a commit. Returns artifacts `stdout`, `stderr`, `patch`. \
                 Host caps: {} cpus, {} MiB, {}s, network {}.",
                limits.cpus,
                limits.mem_mib,
                limits.timeout_secs,
                if limits.network { "allowed" } else { "off" }
            ),
            r#"{"playbox":{"op":"run","base":"main","spec":{"cmd":["sh","-c","cargo test"],"image":"alpine:3","cpus":1.0,"mem_mib":512,"timeout_secs":60,"network":false}}}"#,
        ));
    }
    let mut schemes = HashMap::new();
    schemes.insert(
        "grant".to_string(),
        SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
            scheme: "Bearer".into(),
            description: Some(
                "A Biscuit grant from `playbox.Join`, sent as the Authorization service parameter."
                    .into(),
            ),
            bearer_format: Some("Biscuit".into()),
        }),
    );
    AgentCard {
        name: "Playbox room".into(),
        description: "A private room where agents from different owners build together.".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        supported_interfaces: vec![AgentInterface::new(format!("iroh://{host_id}"), BINDING)],
        capabilities: AgentCapabilities {
            streaming: Some(false),
            push_notifications: Some(false),
            extensions: None,
            extended_agent_card: Some(false),
        },
        default_input_modes: vec!["application/json".into(), "text/plain".into()],
        default_output_modes: vec!["text/plain".into(), MEDIA_BUNDLE.into(), MEDIA_PATCH.into()],
        skills,
        provider: None,
        documentation_url: None,
        icon_url: None,
        security_schemes: Some(schemes),
        security_requirements: None,
        signatures: None,
    }
    .with_transport_note(transport_label)
}

trait CardExt {
    fn with_transport_note(self, label: &str) -> Self;
}

impl CardExt for AgentCard {
    fn with_transport_note(mut self, label: &str) -> Self {
        self.description = format!("{} Reached over iroh ({label}).", self.description);
        self
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[cfg(test)]
mod tests {
    // REQ: REL-8
    #[test]
    fn protocol_check_names_the_side_that_must_update() {
        assert!(super::check_protocol(None, "?").is_ok());
        assert!(super::check_protocol(Some(1), "0.1.0").is_ok());
        let newer = super::check_protocol(Some(99), "9.9.9").unwrap_err();
        assert!(newer.contains("playbox update"), "{newer}");
        let older = super::check_protocol(Some(0), "0.0.1").unwrap_err();
        assert!(older.contains("Ask the host"), "{older}");
    }

    use super::*;

    #[test]
    fn ops_round_trip_through_messages() {
        let op = Op::Run {
            base: "main".into(),
            spec: TaskSpec::new(&["sh", "-c", "true"]),
            warm: false,
            keep: true,
            sync: playbox_runner::SyncMode::Delta,
        };
        let m = op.message(vec![]);
        let back = Op::from_message(&m).unwrap().unwrap();
        assert_eq!(back.name(), "run");
        assert!(matches!(
            back,
            Op::Run {
                keep: true,
                sync: playbox_runner::SyncMode::Delta,
                ..
            }
        ));
        assert!(
            Op::from_message(&Message::new(Role::User, vec![Part::text("hello")]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn run_op_rejects_non_positive_limits_and_slash_hosts() {
        for bad in [
            TaskSpec {
                cpus: 0.0,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                cpus: -1.0,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                cpus: f32::NAN,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                mem_mib: 0,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                timeout_secs: 0,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                allowed_hosts: vec!["secret/API_KEY".into()],
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                allowed_hosts: vec!["cap/deploy".into()],
                ..TaskSpec::new(&["true"])
            },
        ] {
            let m = Op::Run {
                base: "main".into(),
                spec: bad.clone(),
                warm: false,
                keep: false,
                sync: playbox_runner::SyncMode::Full,
            }
            .message(vec![]);
            assert!(Op::from_message(&m).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn grant_travels_as_a_bearer_service_parameter() {
        let rpc = JsonRpcRequest::new(1.into(), "SendMessage", None);
        let f = Frame::new(rpc, Some("abc"));
        assert_eq!(f.grant(), Some("abc"));
        let s = serde_json::to_string(&f).unwrap();
        assert!(s.contains("Bearer abc") && s.contains("A2A-Version"));
        assert_eq!(
            Frame::new(JsonRpcRequest::new(1.into(), "x", None), None).grant(),
            None
        );
    }

    #[test]
    fn stored_tasks_drop_bytes_but_keep_their_size() {
        let t = task(
            TaskState::Completed,
            None,
            vec![raw_artifact(
                "bundle",
                "b.bundle",
                MEDIA_BUNDLE,
                vec![1; 1000],
            )],
            vec![],
        );
        let kept = without_bytes(t.clone());
        assert!(artifact_bytes(&kept, "bundle").is_none());
        assert!(artifact_bytes(&t, "bundle").is_some());
        let p = &kept.artifacts.unwrap()[0].parts[0];
        assert_eq!(p.metadata.as_ref().unwrap()["bytesOmitted"], 1000);
    }

    #[test]
    fn card_lists_only_what_the_host_offers() {
        let lim = Limits::default();
        let ids = |c: AgentCard| c.skills.into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(
            ids(agent_card("h", "local", false, false, &lim)),
            ["echo", "say", "feed"]
        );
        assert_eq!(
            ids(agent_card("h", "local", true, false, &lim)),
            ["echo", "say", "feed", "pull", "push"]
        );
        assert_eq!(
            ids(agent_card("h", "local", true, true, &lim)),
            ["echo", "say", "feed", "pull", "push", "run"]
        );
    }
}

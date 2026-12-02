//! A member's connection to a room host.

use crate::bind::{bind, bind_chosen, Bind};
use crate::grants;
use crate::keys::random_bytes;
use crate::link::Link;
use crate::sync::LockExt;
use crate::wire::{self, Op};
use crate::{
    browse, capabilities, chat, conversations, shared_memory, Transport, TransportChoice, ALPN,
    CONNECT_ATTEMPTS, CONNECT_ATTEMPT_TIMEOUT, MAX_FRAME, MAX_UNAUTHENTICATED_REQUEST,
};
use a2a::{
    GetTaskRequest, JsonRpcRequest, JsonRpcResponse, ListTasksResponse, Part, SendMessageRequest,
    SendMessageResponse, Task, TaskState,
};
use anyhow::{anyhow, bail, Context, Result};
use iroh::{endpoint::Connection, Endpoint, EndpointAddr, EndpointId, SecretKey};
use playbox_core::attest::{self, PlatformProvider, PlatformVerifier, Tier, Verified};
use playbox_runner::{TaskOutput, TaskSpec};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicI64, Ordering},
        Mutex,
    },
    time::Duration,
};

/// What the host requires from a joining guest before spending the invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinChallenge {
    /// Fresh hex nonce issued by the host for this peer (empty if an older host does not support challenges).
    pub nonce: String,
    /// Whether the host requires a signed guest attestation statement.
    pub required: bool,
    /// Minimum tier required by the host, if any.
    pub min_guest_tier: Option<Tier>,
}

/// Result of a successful `playbox.Join`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinOutcome {
    pub member_id: String,
    pub grant: String,
    /// Epoch seconds when the grant expires, if reported by the host.
    pub expires: Option<i64>,
    /// Verified guest attestation tier reported by the host, if mutual attestation was performed.
    pub guest_verified_tier: Option<String>,
    /// Verified guest device (`kind:fp`) reported by the host, if any.
    pub guest_device: Option<String>,
    /// Whether the host newly pinned this guest's hardware device key.
    pub guest_device_newly_pinned: bool,
}

/// The full result of a task run on the host.
#[derive(Debug, Clone)]
pub struct TaskRun {
    /// The A2A task id; use it with [`Client::get_task`].
    pub task_id: String,
    pub runner: String,
    pub output: TaskOutput,
    /// Everything the command changed, as a git patch. Empty when the host keeps results in a
    /// versioned workspace instead.
    pub patch: Vec<u8>,
    /// Workspace hosts only: the host-side branch holding this member's work, the commit this task
    /// created (if it changed anything), and the paths it touched.
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub changed: Vec<String>,
}

/// Why a `say` did not complete: the host said no (final), or no answer came (the message may have been posted).
enum SayError {
    Refused(anyhow::Error),
    Transport(anyhow::Error),
}

/// Lower-case hex of `b`.
fn hex_id(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The host set of a room as a member can prove it (see [`Client::room_hosts`]). `hosts` is empty when the room
/// keeps no replicated log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomHosts {
    pub root: [u8; 32],
    pub epoch: u64,
    pub k: usize,
    pub hosts: Vec<EndpointId>,
    /// Entries committed, and entries the host holds.
    pub committed: u64,
    pub len: u64,
}

pub struct Client {
    pub(crate) endpoint: Endpoint,
    /// Where the host was reached, so a closed connection can be reopened.
    addr: EndpointAddr,
    conn: Connection,
    grant: Mutex<Option<String>>,
    next_id: AtomicI64,
    transport: Transport,
    /// Whether this connection has had a request accepted with an invite or grant, so the host will
    /// take a large request on it.
    warm: std::sync::atomic::AtomicBool,
}

impl Client {
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn connect(
        addr: EndpointAddr,
        secret: SecretKey,
        transport: impl Into<Transport>,
    ) -> Result<Self> {
        let transport = transport.into();
        // A host on this machine (its link lists a loopback address) is dialled over loopback first, so this process never listens on the
        // network. Reaching a host on another machine, whose loopback address means nothing here, fails fast and falls through.
        if transport == Transport::Local && !bind_chosen() {
            let local: Vec<_> = addr
                .ip_addrs()
                .filter(|a| a.ip().is_loopback())
                .map(|a| iroh::TransportAddr::Ip(*a))
                .collect();
            if !local.is_empty() {
                let near = EndpointAddr::from_parts(addr.id, local);
                if let Ok(c) = Self::dial(
                    near,
                    addr.clone(),
                    secret.clone(),
                    &transport,
                    Bind::GuestLoopback,
                    1,
                    Duration::from_secs(3),
                )
                .await
                {
                    return Ok(c);
                }
            }
        }
        Self::dial(
            addr.clone(),
            addr,
            secret,
            &transport,
            Bind::Guest,
            CONNECT_ATTEMPTS,
            CONNECT_ATTEMPT_TIMEOUT,
        )
        .await
    }

    /// Connect to `target`, remembering `addr` (the host's full address) so a closed connection can be reopened the usual way.
    async fn dial(
        target: EndpointAddr,
        addr: EndpointAddr,
        secret: SecretKey,
        transport: &Transport,
        how: Bind,
        attempts: u32,
        timeout: Duration,
    ) -> Result<Self> {
        let (endpoint, _) = bind(secret, transport, how).await?;
        // A handshake that never completes is retried on the same endpoint: in practice a stuck
        // first attempt is far more common than a host that is really unreachable.
        let mut last = anyhow!("no connection attempt was made");
        let mut conn = None;
        for _ in 0..attempts {
            match tokio::time::timeout(timeout, endpoint.connect(target.clone(), ALPN)).await {
                Ok(Ok(c)) => {
                    conn = Some(c);
                    break;
                }
                Ok(Err(e)) => last = e.into(),
                Err(_) => last = anyhow!("timed out after {}s", timeout.as_secs()),
            }
        }
        let conn = conn
            .ok_or_else(|| last.context(format!("could not connect after {attempts} attempts")))?;
        Ok(Self {
            endpoint,
            addr,
            conn,
            grant: Mutex::new(None),
            next_id: AtomicI64::new(1),
            transport: transport.clone(),
            warm: Default::default(),
        })
    }

    /// The addresses this client's own sockets are bound to: empty when it dials out only through a relay, loopback only for a host on this machine.
    pub fn bound_sockets(&self) -> Vec<std::net::SocketAddr> {
        self.endpoint.bound_sockets()
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Whether the connection to the host has been closed. A host closes an authenticated connection that sat
    /// idle for 15 minutes, so a long-lived member will see this and should [`Client::reconnect`].
    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }

    /// A new connection to the same host as the same member, with the same grant. The host key is the one this
    /// client already reached, so the connection is authenticated to the same host; whether that host is still
    /// running the software a caller vetted is for the caller to check again.
    ///
    /// # Errors
    ///
    /// Returns an error if the host cannot be reached.
    pub async fn reconnect(&self) -> Result<Client> {
        self.sibling(self.addr.clone()).await
    }

    /// A signed agent card for this member, bound to the host it is connected to (see [`crate::card`]). `ttl_ms` is at most 24 hours.
    ///
    /// # Errors
    ///
    /// Returns a message if the card is invalid (empty name, bad lifetime).
    pub fn signed_card(&self, f: &crate::card::Fields, ttl_ms: u64) -> Result<String, String> {
        let sk = self.endpoint.secret_key().clone();
        crate::card::build(
            &self.conn.remote_id().to_string(),
            self.endpoint.id().as_bytes(),
            f,
            crate::chat::now_ms(),
            ttl_ms,
            |m| sk.sign(m).to_bytes(),
        )
    }

    /// A signed operator card (`::pbx operator ...`) for this member, bound to the host room it is connected to.
    pub fn signed_operator_card(
        &self,
        f: &crate::card::OperatorFields,
        ttl_ms: u64,
    ) -> Result<String, String> {
        let sk = self.endpoint.secret_key().clone();
        crate::card::build_operator(
            &self.conn.remote_id().to_string(),
            self.endpoint.id().as_bytes(),
            f,
            crate::chat::now_ms(),
            ttl_ms,
            |m| sk.sign(m).to_bytes(),
        )
    }

    /// Connect to `addr` and attach a previously persisted member `grant` without spending a new invite.
    ///
    /// # Errors
    ///
    /// Returns an error if the host cannot be reached.
    pub async fn resume(
        addr: EndpointAddr,
        secret: SecretKey,
        transport: impl Into<Transport>,
        grant: String,
    ) -> Result<Self> {
        let client = Self::connect(addr, secret, transport).await?;
        client.set_grant(grant);
        Ok(client)
    }

    /// The transport this client uses.
    #[must_use]
    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Where this client reached its host.
    #[must_use]
    pub fn host_addr(&self) -> &EndpointAddr {
        &self.addr
    }

    /// Where this client reached its host.
    #[must_use]
    pub fn addr(&self) -> &EndpointAddr {
        &self.addr
    }

    /// The id of the host this client is connected to.
    pub fn host_id(&self) -> EndpointId {
        self.conn.remote_id()
    }

    /// Open a connection to another host of the same room (a replica), as the same member: the same
    /// identity key and the same grant, which any host that knows the room's public key accepts.
    /// The caller should vet the new host (`verify_host`) before sending it anything.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn sibling(&self, addr: EndpointAddr) -> Result<Client> {
        let c = Client::connect(
            addr,
            self.endpoint.secret_key().clone(),
            self.transport.clone(),
        )
        .await?;
        if let Some(g) = self.grant() {
            c.set_grant(g);
        }
        Ok(c)
    }

    /// Another host of the room that accepts this member's grant: the first of `candidates` (other than the host
    /// this client is on) that can be reached and takes the grant. The caller should vet it (`verify_host`) with
    /// the policy it used at join before sending it anything.
    ///
    /// # Errors
    ///
    /// Fails if no candidate can be reached or none accepts the grant; the error lists why.
    pub async fn failover(&self, candidates: &[EndpointAddr]) -> Result<Client> {
        let mut why = Vec::new();
        for c in candidates {
            if c.id == self.host_id() {
                continue;
            }
            match self.sibling(c.clone()).await {
                Ok(fresh) => match fresh.echo("failover").await {
                    Ok(_) => return Ok(fresh),
                    Err(e) => why.push(format!("{}: grant refused: {e:#}", c.id.fmt_short())),
                },
                Err(e) => why.push(format!("{}: {e:#}", c.id.fmt_short())),
            }
        }
        bail!("no other host took over ({})", why.join("; "))
    }

    /// The room's host set as of the log's committed point, read from the connected host and checked from the
    /// room key: every entry's signature and chain, and each certificate's `k` cosignatures. `pinned` is the room
    /// key the caller recorded earlier; the host's reply naming another key is refused. With no `pinned` the
    /// reply's key is trusted as far as the host is, and is returned so the caller can pin it.
    ///
    /// # Errors
    ///
    /// Fails if the host cannot be asked, the key differs from `pinned`, or the log does not check.
    pub async fn room_hosts(&self, pinned: Option<[u8; 32]>) -> Result<RoomHosts> {
        use playbox_core::roomlog::{unhex, RoomLog, SignedCheckpoint};
        let v = self.call(wire::METHOD_HOSTS, json!({})).await?;
        let root = v["root"]
            .as_str()
            .and_then(unhex::<32>)
            .ok_or_else(|| anyhow!("the host sent no room key"))?;
        if pinned.is_some_and(|p| p != root) {
            bail!("the host's room key is not the one this member joined with");
        }
        let mut entries = Vec::new();
        for e in v["entries"].as_array().into_iter().flatten() {
            entries.push(
                playbox_core::roomlog::text::entry_from_json(e)
                    .ok_or_else(|| anyhow!("malformed log entry"))?,
            );
        }
        let mut f = RoomLog::follower(root);
        f.accept_all(entries)
            .map_err(|e| anyhow!("the host's room log does not check: {e}"))?;
        let Some(log) = f.into_log() else {
            return Ok(RoomHosts {
                root,
                ..RoomHosts::default()
            });
        };
        let mut certs = Vec::new();
        for c in v["certs"].as_array().into_iter().flatten() {
            if let Some(sc) = crate::roomsync::cert_from_json(c) {
                let mut fresh = SignedCheckpoint::new(sc.cp.clone());
                log.merge(&mut fresh, &sc);
                certs.push(fresh);
            }
        }
        let committed = log.committed(&certs);
        let cfg = log.committed_config(&certs);
        Ok(RoomHosts {
            root,
            epoch: cfg.epoch,
            k: cfg.k,
            hosts: cfg
                .hosts
                .iter()
                .filter_map(|h| EndpointId::from_bytes(h).ok())
                .collect(),
            committed,
            len: log.len(),
        })
    }

    /// The grant this client presents, if it has joined.
    ///
    /// # Panics
    ///
    /// Panics if the internal lock is poisoned, which only happens after another thread panicked while holding it.
    pub fn grant(&self) -> Option<String> {
        self.grant.lock_recover().clone()
    }

    /// # Panics
    ///
    /// Panics if the internal lock is poisoned, which only happens after another thread panicked while holding it.
    pub fn set_grant(&self, grant: String) {
        *self.grant.lock_recover() = Some(grant);
    }

    /// Narrow this client's grant with extra Biscuit checks. Works offline and cannot be undone.
    /// Example: `check if operation("pull");`
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub fn attenuate(&self, checks: &str) -> Result<()> {
        let g = self.grant().ok_or_else(|| anyhow!("not joined"))?;
        self.set_grant(grants::attenuate(&g, checks)?);
        Ok(())
    }

    /// One JSON-RPC call with this client's grant, returning the whole response (including any error code).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn call_raw(&self, method: &str, params: Value) -> Result<JsonRpcResponse> {
        let body = self.frame_bytes(method, params)?;
        // The host reads only a small first request from a connection that has not proved itself. If
        // this one is large and nothing has been accepted on the connection yet, say something small first.
        if body.len() > MAX_UNAUTHENTICATED_REQUEST
            && !self.warm.load(Ordering::Relaxed)
            && !wire::is_public(method)
        {
            let ping = Op::Echo {
                text: "warm-up".into(),
            }
            .message(vec![]);
            let req = SendMessageRequest {
                message: ping,
                configuration: None,
                metadata: None,
                tenant: None,
            };
            let small = self.frame_bytes(a2a::methods::SEND_MESSAGE, serde_json::to_value(req)?)?;
            let resp = self
                .exchange(&small, a2a::methods::SEND_MESSAGE)
                .await
                .context("proving this connection before a large request")?;
            if let Some(e) = resp.error {
                bail!(
                    "could not prove this connection before a large request: {}",
                    e.message
                );
            }
        }
        self.exchange(&body, method).await
    }

    fn frame_bytes(&self, method: &str, params: Value) -> Result<Vec<u8>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = wire::Frame::new(
            JsonRpcRequest::new(id.into(), method, Some(params)),
            self.grant().as_deref(),
        );
        Ok(serde_json::to_vec(&frame)?)
    }

    /// Send one already-built request and read the response.
    async fn exchange(&self, body: &[u8], method: &str) -> Result<JsonRpcResponse> {
        let (mut send, mut recv) = self.conn.open_bi().await?;
        send.write_all(body).await?;
        send.finish()?;
        let resp: JsonRpcResponse =
            serde_json::from_slice(&recv.read_to_end(MAX_FRAME).await?).context("bad response")?;
        if resp.error.is_none() && !wire::is_public(method) {
            self.warm.store(true, Ordering::Relaxed);
        }
        Ok(resp)
    }

    /// One JSON-RPC call with this client's grant; returns the `result`, or the error's message.
    /// The typed helpers below use it; call it directly for A2A methods that have no helper.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let resp = self.call_raw(method, params).await?;
        match (resp.result, resp.error) {
            (_, Some(e)) => Err(anyhow!("{}", e.message)),
            (Some(r), None) => Ok(r),
            (None, None) => Err(anyhow!("empty response")),
        }
    }

    /// Send a Playbox operation as an A2A message.
    async fn send(&self, op: &Op, extra: Vec<Part>) -> Result<SendMessageResponse> {
        let req = SendMessageRequest {
            message: op.message(extra),
            configuration: None,
            metadata: None,
            tenant: None,
        };
        Ok(serde_json::from_value(
            self.call(a2a::methods::SEND_MESSAGE, serde_json::to_value(req)?)
                .await?,
        )?)
    }

    /// A task result that must have completed; otherwise the host's reason.
    pub(crate) async fn send_task(&self, what: &str, op: &Op, extra: Vec<Part>) -> Result<Task> {
        match self
            .send(op, extra)
            .await
            .map_err(|e| anyhow!("{what} refused: {e:#}"))?
        {
            SendMessageResponse::Task(t) if t.status.state == TaskState::Completed => Ok(t),
            SendMessageResponse::Task(t) => bail!("{what} refused: {}", wire::status_text(&t)),
            SendMessageResponse::Message(m) => {
                bail!("unexpected message instead of a task: {:?}", m.text())
            }
        }
    }

    /// Ask the host whether mutual guest attestation is required before joining, and fetch a fresh nonce.
    /// Older hosts that do not implement `playbox.JoinChallenge` are treated as requiring no guest attestation.
    ///
    /// # Errors
    ///
    /// Returns an error if the transport fails.
    pub async fn join_challenge(&self) -> Result<JoinChallenge> {
        match self.call(wire::METHOD_JOIN_CHALLENGE, json!({})).await {
            Ok(r) => {
                let nonce = r
                    .get("nonce")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let required = r.get("required").and_then(Value::as_bool).unwrap_or(false);
                let min_guest_tier = r
                    .get("min_guest_tier")
                    .and_then(Value::as_str)
                    .and_then(|s| Tier::parse(s).ok());
                Ok(JoinChallenge {
                    nonce,
                    required,
                    min_guest_tier,
                })
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.to_ascii_lowercase().contains("method not found") || msg.contains("-32601") {
                    Ok(JoinChallenge {
                        nonce: String::new(),
                        required: false,
                        min_guest_tier: None,
                    })
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Build a signed guest attestation statement for `nonce` using this client's connection key
    /// and an optional hardware `provider`.
    ///
    /// # Errors
    ///
    /// Returns an error if signing fails.
    pub fn sign_guest_attestation(
        &self,
        nonce: &str,
        provider: Option<&dyn PlatformProvider>,
    ) -> Result<String> {
        let key = ed25519_dalek::SigningKey::from_bytes(&self.endpoint.secret_key().to_bytes());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let m = attest::measure_self(
            "guest",
            &format!(
                "role=guest;version={};protocol={}",
                env!("CARGO_PKG_VERSION"),
                wire::PROTOCOL
            ),
        );
        if let Some(p) = provider {
            match attest::new_platform_statement(&key, nonce, "", now, m.clone(), p) {
                Ok(stmt) => return Ok(stmt),
                Err(e) => {
                    eprintln!("playbox: guest platform attestation failed, falling back to plain statement: {e}");
                }
            }
        }
        attest::new_statement(&key, nonce, "", now, m)
            .sign(&key)
            .map_err(|e| anyhow!("signing guest attestation: {e}"))
    }

    /// Present the invite (and mutual guest attestation if required by the host) using an explicit
    /// hardware `provider`. Returns the full [`JoinOutcome`].
    ///
    /// # Errors
    ///
    /// Returns an error if the host refuses the join or attestation.
    pub async fn join_with_provider(
        &self,
        invite: &str,
        provider: Option<&dyn PlatformProvider>,
    ) -> Result<JoinOutcome> {
        let challenge = self.join_challenge().await?;
        let mut params = json!({
            "invite": invite,
            "protocol": wire::PROTOCOL,
            "version": env!("CARGO_PKG_VERSION"),
        });
        if challenge.required {
            let stmt = self.sign_guest_attestation(&challenge.nonce, provider)?;
            params["attestation"] = json!(stmt);
        }
        let r = self
            .call(wire::METHOD_JOIN, params)
            .await
            .map_err(|e| anyhow!("join refused: {e:#}"))?;
        wire::check_protocol(
            r.get("protocol").and_then(Value::as_u64),
            r.get("version").and_then(Value::as_str).unwrap_or("?"),
        )
        .map_err(|e| anyhow!("{e}"))?;
        let grant = r
            .get("grant")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("join response has no grant"))?
            .to_string();
        self.set_grant(grant.clone());
        let ga = r.get("guest_attestation");
        Ok(JoinOutcome {
            member_id: r
                .get("member")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            grant,
            expires: r.get("expires").and_then(Value::as_i64),
            guest_verified_tier: ga
                .and_then(|g| g.get("verified_tier"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            guest_device: ga
                .and_then(|g| g.get("device"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            guest_device_newly_pinned: ga
                .and_then(|g| g.get("device_newly_pinned"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// Present the invite, auto-detecting local platform hardware if the host requires guest attestation,
    /// and return the full [`JoinOutcome`].
    ///
    /// # Errors
    ///
    /// Returns an error if the host refuses the join or attestation.
    pub async fn join_details(&self, invite: &str) -> Result<JoinOutcome> {
        let detected = playbox_core::platform::detect(&playbox_core::store::home())
            .ok()
            .flatten();
        self.join_with_provider(invite, detected.as_deref()).await
    }

    /// Present the invite; returns this client's member id.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn join(&self, invite: &str) -> Result<String> {
        Ok(self.join_details(invite).await?.member_id)
    }

    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn echo(&self, text: &str) -> Result<String> {
        match self
            .send(
                &Op::Echo {
                    text: text.to_string(),
                },
                vec![],
            )
            .await
            .map_err(|e| anyhow!("echo refused: {e:#}"))?
        {
            SendMessageResponse::Message(m) => Ok(m.text().unwrap_or_default().to_string()),
            SendMessageResponse::Task(t) => bail!("echo refused: {}", wire::status_text(&t)),
        }
    }

    /// Say something to the room. `name` is a label for display; the member id is the identity.
    ///
    /// The message carries a fresh request id, and if the connection fails before an answer arrives the same message is sent
    /// again, up to three times, on a new connection to the same host. The host posts a request id once, so a lost reply
    /// never says it twice. A refusal from the host (rate limit, empty text) is final and is not retried.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn say(&self, text: &str, name: Option<&str>) -> Result<u64> {
        let id = hex_id(&random_bytes()?[..12]);
        let mut last = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200 << attempt)).await;
            }
            let outcome = if attempt == 0 {
                self.say_with_id(&id, text, name).await
            } else {
                match self.sibling(self.addr.clone()).await {
                    Ok(c) => c.say_with_id(&id, text, name).await,
                    Err(e) => Err(SayError::Transport(e)),
                }
            };
            match outcome {
                Ok(seq) => return Ok(seq),
                Err(SayError::Refused(e)) => return Err(e),
                Err(SayError::Transport(e)) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("say failed")))
            .context("the room did not answer; the message may or may not have been posted")
    }

    /// [`Client::say`] with an id the caller chooses (1 to 64 letters, digits, - _ .), sent once on this connection. A caller
    /// that reconnects itself resends the same id and the host posts the message once.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn say_with_id_once(
        &self,
        request_id: &str,
        text: &str,
        name: Option<&str>,
    ) -> Result<u64> {
        self.say_with_id(request_id, text, name)
            .await
            .map_err(|e| match e {
                SayError::Refused(e) | SayError::Transport(e) => e,
            })
    }

    async fn say_with_id(
        &self,
        request_id: &str,
        text: &str,
        name: Option<&str>,
    ) -> std::result::Result<u64, SayError> {
        let op = Op::Say {
            text: text.to_string(),
            name: name.map(str::to_string),
            request_id: Some(request_id.to_string()),
        };
        let req = SendMessageRequest {
            message: op.message(vec![]),
            configuration: None,
            metadata: None,
            tenant: None,
        };
        let params = serde_json::to_value(req).map_err(|e| SayError::Refused(e.into()))?;
        // Failing to get any answer is a transport problem and may be retried; an answer that says no is final.
        let resp = self
            .call_raw(a2a::methods::SEND_MESSAGE, params)
            .await
            .map_err(SayError::Transport)?;
        if let Some(e) = resp.error {
            return Err(SayError::Refused(anyhow!("say refused: {}", e.message)));
        }
        let result = resp
            .result
            .ok_or_else(|| SayError::Transport(anyhow!("empty response")))?;
        let reply: SendMessageResponse =
            serde_json::from_value(result).map_err(|e| SayError::Refused(e.into()))?;
        let v: Value = match reply {
            SendMessageResponse::Message(m) => serde_json::from_str(m.text().unwrap_or("{}"))
                .map_err(|e| SayError::Refused(e.into()))?,
            SendMessageResponse::Task(t) => {
                return Err(SayError::Refused(anyhow!(
                    "say refused: {}",
                    wire::status_text(&t)
                )))
            }
        };
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            return Err(SayError::Refused(anyhow!("{e}")));
        }
        Ok(v.get("seq").and_then(Value::as_u64).unwrap_or(0))
    }

    /// What was said and what happened after `since`, and who is present.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn feed(&self, since: u64) -> Result<chat::Feed> {
        let v = self
            .reply_json(
                &Op::Feed {
                    since,
                    wait_secs: 0,
                },
                "feed",
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// Fetch and verify the host's signed Room Manifest (goal, `/commands`, schedules, budget).
    ///
    /// # Errors
    ///
    /// Returns an error if the RPC fails or the host's Ed25519 signature does not verify.
    pub async fn manifest(&self) -> Result<crate::manifest::SignedManifest> {
        let v = self.call(wire::METHOD_MANIFEST, json!({})).await?;
        let signed: crate::manifest::SignedManifest = serde_json::from_value(v)?;
        signed.verify(&self.addr.id)?;
        Ok(signed)
    }

    /// Register a unique `@handle` bound to this client's verified EndpointId.
    ///
    /// # Errors
    ///
    /// Returns an error if the handle is invalid, reserved, or already claimed by another member.
    pub async fn register_handle(&self, handle: &str) -> Result<String> {
        let v = self
            .call(wire::METHOD_REGISTER_HANDLE, json!({ "handle": handle }))
            .await?;
        v.get("handle")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("host did not return registered handle"))
    }

    /// Read unread feed items after this member's durable cursor on the host.
    ///
    /// # Errors
    ///
    /// Returns an error if the RPC fails.
    pub async fn inbox(
        &self,
        only_mentions: bool,
        limit: usize,
        wait_ms: u64,
    ) -> Result<chat::Feed> {
        let v = self
            .call(
                wire::METHOD_INBOX,
                json!({
                    "only_mentions": only_mentions,
                    "limit": limit,
                    "wait_ms": wait_ms,
                }),
            )
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// Advance this member's durable unread cursor on the host to `seq`.
    ///
    /// # Errors
    ///
    /// Returns an error if the RPC fails.
    pub async fn ack(&self, seq: u64) -> Result<u64> {
        let v = self.call(wire::METHOD_ACK, json!({ "seq": seq })).await?;
        Ok(v.get("cursor").and_then(Value::as_u64).unwrap_or(seq))
    }

    /// [`Client::feed`], but when nothing is new the host holds the request open for up to `wait_secs` (it caps this) and answers
    /// the moment something arrives. A host that predates this answers at once, so callers should still pace their loop.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn feed_wait(&self, since: u64, wait_secs: u64) -> Result<chat::Feed> {
        let v = self
            .reply_json(&Op::Feed { since, wait_secs }, "feed")
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// Add an entry to the room's shared memory. The same text (or `key`) from you replaces the entry, so a retry is safe.
    ///
    /// # Errors
    ///
    /// Returns an error if the room has no shared memory, the entry is refused, or the host cannot be reached.
    pub async fn remember(
        &self,
        text: &str,
        key: Option<&str>,
    ) -> Result<shared_memory::Remembered> {
        self.remember_with_provenance(text, key, None, None).await
    }

    /// Add an entry to the room's shared memory with optional task/commit provenance.
    pub async fn remember_with_provenance(
        &self,
        text: &str,
        key: Option<&str>,
        task_id: Option<&str>,
        commit: Option<&str>,
    ) -> Result<shared_memory::Remembered> {
        let op = Op::Remember {
            text: text.to_string(),
            key: key.map(str::to_string),
            task_id: task_id.map(str::to_string),
            commit: commit.map(str::to_string),
        };
        let v = self.reply_json(&op, "remember").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("remember refused: {e}");
        }
        Ok(serde_json::from_value(v)?)
    }

    /// Inspect a recorded task's diff/metadata (`run = false`) or re-run it against its base commit and verify reproducibility (`run = true`).
    pub async fn replay(&self, task_id: Option<&str>, run: bool) -> Result<Value> {
        let op = Op::Replay {
            task_id: task_id.map(str::to_string),
            run,
        };
        let v = self.reply_json(&op, "replay").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("replay refused: {e}");
        }
        Ok(v)
    }

    /// Sign and publish a structured cross-agent handoff checkpoint to the room.
    pub async fn checkpoint_put(&self, mut cp: crate::card::HandoffCheckpoint) -> Result<Value> {
        let sk = self.endpoint.secret_key().clone();
        cp.room = self.host_id().to_string();
        if cp.issued_ms == 0 {
            cp.issued_ms = chat::now_ms();
        }
        cp.sign_with(self.id().as_bytes(), |m| sk.sign(m).to_bytes())
            .map_err(|e| anyhow!("{e}"))?;
        let op = Op::CheckpointPut { checkpoint: cp };
        let v = self.reply_json(&op, "checkpoint").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("checkpoint refused: {e}");
        }
        Ok(v)
    }

    /// List structured cross-agent handoff checkpoints in the room.
    pub async fn checkpoint_list(&self, id: Option<&str>) -> Result<Value> {
        let op = Op::CheckpointList {
            id: id.map(str::to_string),
        };
        let v = self.reply_json(&op, "checkpoints").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("checkpoints refused: {e}");
        }
        Ok(v)
    }

    /// Read the room's live policy guardrails and real-time budget burn.
    pub async fn policy(&self) -> Result<Value> {
        let v = self.reply_json(&Op::PolicyGet, "policy").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("policy refused: {e}");
        }
        Ok(v)
    }

    /// Claim a TTL work lease on `scope`, anchored to the current frontier.
    pub async fn lease_claim(
        &self,
        scope: &str,
        branch: Option<&str>,
        frontier: Option<&str>,
        ttl_secs: Option<u64>,
        summary: Option<&str>,
    ) -> Result<Value> {
        let op = Op::LeaseClaim {
            scope: scope.to_string(),
            branch: branch.map(str::to_string),
            frontier: frontier.map(str::to_string),
            ttl_secs,
            summary: summary.map(str::to_string),
        };
        let v = self.reply_json(&op, "lease_claim").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("lease claim refused: {e}");
        }
        Ok(v)
    }

    /// Renew an active work lease by scope, id, or branch.
    pub async fn lease_renew(&self, target: &str, ttl_secs: Option<u64>) -> Result<Value> {
        let op = Op::LeaseRenew {
            target: target.to_string(),
            ttl_secs,
        };
        let v = self.reply_json(&op, "lease_renew").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("lease renew refused: {e}");
        }
        Ok(v)
    }

    /// Release or complete an active work lease, optionally closing the search space.
    pub async fn lease_release(
        &self,
        target: &str,
        outcome: Option<&str>,
        reason: Option<&str>,
        close_verdict: Option<&str>,
        evidence: Option<&str>,
    ) -> Result<Value> {
        let op = Op::LeaseRelease {
            target: target.to_string(),
            outcome: outcome.map(str::to_string),
            reason: reason.map(str::to_string),
            close_verdict: close_verdict.map(str::to_string),
            evidence: evidence.map(str::to_string),
        };
        let v = self.reply_json(&op, "lease_release").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("lease release refused: {e}");
        }
        Ok(v)
    }

    /// List active leases, closed search spaces, and current frontier state.
    pub async fn lease_list(&self, include_inactive: bool) -> Result<Value> {
        let op = Op::LeaseList { include_inactive };
        let v = self.reply_json(&op, "lease_list").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("lease list refused: {e}");
        }
        Ok(v)
    }

    /// Mark a search space closed (`proved`, `disproved`, `exhausted`, `dead_end`, `superseded`).
    pub async fn space_close(
        &self,
        scope: &str,
        verdict: &str,
        evidence: &str,
        frontier: Option<&str>,
    ) -> Result<Value> {
        let op = Op::SpaceClose {
            scope: scope.to_string(),
            verdict: verdict.to_string(),
            evidence: evidence.to_string(),
            frontier: frontier.map(str::to_string),
        };
        let v = self.reply_json(&op, "space_close").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("space close refused: {e}");
        }
        Ok(v)
    }

    /// Advance the room's frontier and invalidate all active leases anchored to older frontiers.
    pub async fn advance_frontier(
        &self,
        frontier: &str,
        winning_branch: Option<&str>,
        winning_scope: Option<&str>,
        close_scope: bool,
        note: Option<&str>,
    ) -> Result<Value> {
        let op = Op::FrontierAdvance {
            frontier: frontier.to_string(),
            winning_branch: winning_branch.map(str::to_string),
            winning_scope: winning_scope.map(str::to_string),
            close_scope,
            note: note.map(str::to_string),
        };
        let v = self.reply_json(&op, "frontier_advance").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("frontier advance refused: {e}");
        }
        Ok(v)
    }

    /// Ask the room's shared memory. Only entries the host accepted, by members who are still in the room.
    ///
    /// # Errors
    ///
    /// Returns an error if the room has no shared memory, the query is refused, or the host cannot be reached.
    pub async fn recall(
        &self,
        query: &str,
        max_tokens: Option<u32>,
        author: Option<&str>,
    ) -> Result<Vec<shared_memory::Hit>> {
        let op = Op::Recall {
            query: query.to_string(),
            max_tokens,
            author: author.map(str::to_string),
        };
        let v = self.reply_json(&op, "recall").await?;
        if let Some(e) = v.get("error").and_then(Value::as_str) {
            bail!("recall refused: {e}");
        }
        Ok(
            serde_json::from_value(v.get("hits").cloned().unwrap_or(Value::Null))
                .unwrap_or_default(),
        )
    }

    /// Start a conversation with `members` (their ids, as `members()` lists them).
    ///
    /// # Errors
    ///
    /// Returns an error if the host refuses: an unknown member, a bad title, too few or too many people.
    pub async fn conv_new(&self, title: &str, members: &[String]) -> Result<Value> {
        let v = self
            .reply_json(
                &Op::ConvNew {
                    title: title.to_string(),
                    members: members.to_vec(),
                },
                "conversation",
            )
            .await?;
        conv_field(&v, "conversation")
    }

    /// Add members to a conversation you created.
    ///
    /// # Errors
    ///
    /// Returns an error if the host refuses.
    pub async fn conv_invite(&self, conv: &str, members: &[String]) -> Result<Value> {
        let v = self
            .reply_json(
                &Op::ConvInvite {
                    conv: conv.to_string(),
                    members: members.to_vec(),
                },
                "conversation",
            )
            .await?;
        conv_field(&v, "conversation")
    }

    /// The conversations you are on, with unread counts.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn conversations(&self) -> Result<Value> {
        let v = self.reply_json(&Op::ConvList, "conversations").await?;
        Ok(v.get("conversations").cloned().unwrap_or(Value::Null))
    }

    /// Read a conversation after `since`; `mark` moves your read mark. What others wrote is untrusted text.
    ///
    /// # Errors
    ///
    /// Returns an error if you are not on the roster.
    pub async fn conv_read(&self, conv: &str, since: u64, mark: bool) -> Result<Value> {
        let v = self
            .reply_json(
                &Op::ConvRead {
                    conv: conv.to_string(),
                    since,
                    mark,
                },
                "conversation",
            )
            .await?;
        conv_field(&v, "conversation")
    }

    /// Post to a conversation, signed with your key. Retried on a new connection if no answer arrives; the host stores a post once
    /// per request id, so a retry cannot post twice. Returns the stored entry (with its sequence number).
    ///
    /// # Errors
    ///
    /// Returns an error if the host refuses or never answers.
    pub async fn conv_say(&self, conv: &str, text: &str) -> Result<Value> {
        let rid = hex_id(&random_bytes()?[..12]);
        let sig = hex_id(
            &self
                .endpoint
                .secret_key()
                .sign(&conversations::signed_text(conv, &rid, text))
                .to_bytes(),
        );
        let op = Op::ConvPost {
            conv: conv.to_string(),
            text: text.to_string(),
            request_id: rid,
            sig,
        };
        let mut last = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200 << attempt)).await;
            }
            let sent = if attempt == 0 {
                self.reply_json(&op, "post").await
            } else {
                match self.sibling(self.addr.clone()).await {
                    Ok(c) => c.reply_json(&op, "post").await,
                    Err(e) => Err(e),
                }
            };
            match sent {
                Ok(v) => return conv_field(&v, "entry"),
                // The host answered no: final. Anything else may be the connection.
                Err(e) if format!("{e:#}").contains("refused") => return Err(e),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("post failed")))
            .context("the room did not answer; the post may or may not have been stored")
    }

    /// The capabilities the host offers: names, parameters and whether each call needs the owner's approval.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn capabilities(&self) -> Result<Value> {
        let v = self.reply_json(&Op::CapList, "capabilities").await?;
        Ok(v.get("capabilities").cloned().unwrap_or(Value::Null))
    }

    /// Start a capability call. `call_id` makes it run once however many times it is sent; the answer is the call as the host
    /// records it (`awaiting_approval`, `running`, or already `done`).
    ///
    /// # Errors
    ///
    /// Returns an error if the host refuses (no grant for the capability, arguments outside its bounds, an id reused for a
    /// different request).
    pub async fn call_capability(
        &self,
        name: &str,
        args: std::collections::BTreeMap<String, String>,
        call_id: &str,
    ) -> Result<capabilities::Call> {
        let op = Op::Cap {
            name: name.to_string(),
            args,
            call_id: call_id.to_string(),
        };
        let v = self.reply_json(&op, "capability call").await?;
        call_of(&v, self.host_id())
    }

    /// The state of your own call.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no such call.
    pub async fn poll_capability(&self, call_id: &str) -> Result<capabilities::Call> {
        let v = self
            .reply_json(
                &Op::CapPoll {
                    call_id: call_id.to_string(),
                },
                "capability poll",
            )
            .await?;
        call_of(&v, self.host_id())
    }

    /// Call a capability and wait up to `wait` for it to finish. A connection that drops mid-wait is not a failure of the call: the
    /// same id is polled again on a new connection.
    ///
    /// # Errors
    ///
    /// As [`Client::call_capability`]; also when `wait` passes with the call still open (the call is not cancelled, poll it later).
    pub async fn call_capability_wait(
        &self,
        name: &str,
        args: std::collections::BTreeMap<String, String>,
        call_id: &str,
        wait: Duration,
    ) -> Result<capabilities::Call> {
        let mut call = self.call_capability(name, args, call_id).await?;
        let until = std::time::Instant::now() + wait;
        while matches!(
            call.state,
            capabilities::State::Running | capabilities::State::AwaitingApproval
        ) {
            if std::time::Instant::now() > until {
                bail!(
                    "call {call_id} is still {:?}; poll it again later",
                    call.state
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            call = self.poll_capability(call_id).await?;
        }
        Ok(call)
    }

    async fn reply_json(&self, op: &Op, what: &str) -> Result<Value> {
        match self
            .send(op, vec![])
            .await
            .map_err(|e| anyhow!("{what} refused: {e:#}"))?
        {
            SendMessageResponse::Message(m) => Ok(serde_json::from_str(m.text().unwrap_or("{}"))?),
            SendMessageResponse::Task(t) => bail!("{what} refused: {}", wire::status_text(&t)),
        }
    }

    /// The host's public agent card.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn agent_card(&self) -> Result<a2a::AgentCard> {
        Ok(serde_json::from_value(
            self.call(wire::METHOD_AGENT_CARD, Value::Null).await?,
        )?)
    }

    /// Ask the host to attest to what it runs, and check the answer.
    ///
    /// The statement must be signed by the key this connection already authenticated, must echo a
    /// fresh nonce, and the tier it *achieves* (see [`playbox_core::attest`]) must reach `min`.
    /// `verifiers` check platform evidence; with none, the achieved tier is T0.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn verify_host(
        &self,
        min: Tier,
        verifiers: &[&dyn PlatformVerifier],
    ) -> Result<Verified> {
        let nonce: String = random_bytes()?[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let r = self
            .call(wire::METHOD_ATTESTATION, json!({ "nonce": nonce }))
            .await?;
        let text = r
            .get("statement")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("no statement in response"))?;
        let mut v = attest::verify(text, verifiers)
            .map_err(|e| anyhow!("host attestation invalid: {e}"))?;
        if v.statement.subject != *self.conn.remote_id().as_bytes() {
            bail!("host attestation is for a different key than the one this connection authenticated");
        }
        if v.statement.nonce != nonce {
            bail!("host attestation does not answer our nonce (replayed?)");
        }
        // Only now, with the host's identity and freshness settled, put its hardware to the test.
        if let Some(ch) = v.challenge.clone() {
            let req: String = ch.payload.iter().map(|b| format!("{b:02x}")).collect();
            match self
                .call(wire::METHOD_ACTIVATE, json!({ "request": req }))
                .await
            {
                Ok(r) => {
                    let h = r
                        .get("response")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let bytes: Vec<u8> = (0..h.len() / 2)
                        .map(|i| u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap_or(0))
                        .collect();
                    v.complete_challenge(&bytes);
                }
                Err(e) => v.notes.push(format!(
                    "host could not answer the hardware challenge: {e:#}"
                )),
            }
        }
        if v.achieved < min {
            bail!(
                "host achieves {} but {} was required ({})",
                v.achieved,
                min,
                v.notes.join("; ")
            );
        }
        Ok(v)
    }

    /// A task this member created earlier (byte payloads are not kept; see [`wire::without_bytes`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn get_task(&self, id: &str) -> Result<Task> {
        Ok(serde_json::from_value(
            self.call(
                a2a::methods::GET_TASK,
                serde_json::to_value(GetTaskRequest {
                    id: id.into(),
                    history_length: None,
                    tenant: None,
                })?,
            )
            .await?,
        )?)
    }

    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn list_tasks(&self) -> Result<Vec<Task>> {
        let r: ListTasksResponse =
            serde_json::from_value(self.call(a2a::methods::LIST_TASKS, json!({})).await?)?;
        Ok(r.tasks)
    }

    /// Read a page through the room host's browser. The host allows only the hosts its operator listed.
    ///
    /// # Errors
    ///
    /// Returns an error if the room has no browser, the URL is not allowed, or the visit fails.
    pub async fn browse(
        &self,
        url: &str,
        mode: browse::Mode,
        wait_ms: Option<u64>,
    ) -> Result<browse::Browsed> {
        let t = self
            .send_task(
                "browse",
                &Op::Browse {
                    url: url.to_string(),
                    mode,
                    wait_ms,
                },
                vec![],
            )
            .await?;
        let m = |k: &str| wire::meta(&t, k).cloned().unwrap_or(Value::Null);
        Ok(browse::Browsed {
            url: m("url").as_str().unwrap_or_default().to_string(),
            title: m("title").as_str().unwrap_or_default().to_string(),
            status: m("status").as_u64().and_then(|s| u16::try_from(s).ok()),
            text: wire::artifact_text(&t, "text"),
            html: wire::artifact_text(&t, "html"),
            screenshot: wire::artifact_bytes(&t, "screenshot"),
            blocked: m("blocked")
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            requests: m("requests").as_u64().unwrap_or(0) as usize,
            timed_out: m("timed_out").as_bool().unwrap_or(false),
            truncated: m("truncated").as_bool().unwrap_or(false),
        })
    }

    /// Fetch `refname` from the room; returns its commit id and a git bundle.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn pull(&self, refname: &str) -> Result<(String, Vec<u8>)> {
        let t = self
            .send_task(
                "pull",
                &Op::Pull {
                    refname: refname.to_string(),
                },
                vec![],
            )
            .await?;
        let head = wire::meta(&t, "head")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let bundle =
            wire::artifact_bytes(&t, "bundle").ok_or_else(|| anyhow!("pull returned no bundle"))?;
        Ok((head, bundle))
    }

    /// Send a bundle holding `branch`. Returns the ref it was stored under on the host.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub async fn push(&self, branch: &str, bundle: &[u8]) -> Result<String> {
        let part = Part::raw(bundle.to_vec())
            .with_filename("push.bundle")
            .with_media_type(wire::MEDIA_BUNDLE);
        let t = self
            .send_task(
                "push",
                &Op::Push {
                    branch: branch.to_string(),
                },
                vec![part],
            )
            .await?;
        Ok(wire::meta(&t, "reference")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Run a task on a checkout of `base`; returns the runner name, its output and the patch.
    /// A command that exits non-zero or times out still returns `Ok`; check `exit_code` / `timed_out`.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn run_task(
        &self,
        base: &str,
        spec: TaskSpec,
    ) -> Result<(String, TaskOutput, Vec<u8>)> {
        let r = self.run_task_full(base, spec).await?;
        Ok((r.runner, r.output, r.patch))
    }

    /// Like [`Client::run_task`], with the task id and workspace commit details.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the value is bounded, or truncated on purpose"
    )]
    pub async fn run_task_full(&self, base: &str, spec: TaskSpec) -> Result<TaskRun> {
        self.run_task_with(base, spec, false).await
    }

    /// Like [`Client::run_task_full`]; with `warm`, the host may keep this member's sandbox running between tasks
    /// (when its runner can), so the next command skips the sandbox start. Each task still gets a fresh checkout.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the value is bounded, or truncated on purpose"
    )]
    pub async fn run_task_with(&self, base: &str, spec: TaskSpec, warm: bool) -> Result<TaskRun> {
        self.run_task_session(base, spec, warm, false, playbox_runner::SyncMode::Full)
            .await
    }

    /// Like [`Client::run_task_with`], with optional stateful workspace persistence (`keep`) and sync mode (`sync`).
    /// When `keep` is true, the host retains the member's sandbox and worktree across commands against `base`
    /// instead of wiping and re-uploading on every command.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the value is bounded, or truncated on purpose"
    )]
    pub async fn run_task_session(
        &self,
        base: &str,
        spec: TaskSpec,
        warm: bool,
        keep: bool,
        sync: playbox_runner::SyncMode,
    ) -> Result<TaskRun> {
        let op = Op::Run {
            base: base.to_string(),
            spec,
            warm: warm || keep,
            keep,
            sync,
        };
        let t = match self
            .send(&op, vec![])
            .await
            .map_err(|e| anyhow!("task refused: {e:#}"))?
        {
            SendMessageResponse::Task(t) => t,
            SendMessageResponse::Message(m) => {
                bail!("unexpected message instead of a task: {:?}", m.text())
            }
        };
        let exit_code = wire::meta(&t, "exitCode")
            .and_then(Value::as_i64)
            .map(|c| c as i32);
        let timed_out = wire::meta(&t, "timedOut")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ran = t.status.state == TaskState::Completed || exit_code.is_some() || timed_out;
        if !ran {
            bail!("task refused: {}", wire::status_text(&t));
        }
        let text = |k: &str| {
            wire::meta(&t, k)
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        Ok(TaskRun {
            task_id: t.id.clone(),
            runner: text("runner").unwrap_or_default(),
            output: TaskOutput {
                exit_code,
                timed_out,
                stdout: wire::artifact_text(&t, "stdout").unwrap_or_default(),
                stderr: wire::artifact_text(&t, "stderr").unwrap_or_default(),
                policy_digest: text("policyDigest"),
                secrets_used: wire::meta(&t, "secretsUsed")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default(),
            },
            patch: wire::artifact_bytes(&t, "patch").unwrap_or_default(),
            branch: text("branch"),
            commit: text("commit"),
            changed: wire::meta(&t, "changed")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub async fn close(self) {
        self.conn.close(0u32.into(), b"bye");
        self.endpoint.close().await;
    }
}

/// Parse a link, connect, and join in one step.
/// `transport` may be a [`Transport`], or a bool where `true` forces local and `false` follows the link.
///
/// # Errors
///
/// Returns an error if the operation fails; the error carries the cause.
pub async fn join_link(
    link: &str,
    secret: SecretKey,
    transport: impl Into<TransportChoice>,
) -> Result<Client> {
    let link = Link::parse(link)?;
    let transport = transport.into().resolve(link.transport.as_ref());
    let client = Client::connect(link.addr, secret, transport).await?;
    client.join(&link.invite).await?;
    Ok(client)
}

fn conv_field(v: &Value, field: &str) -> Result<Value> {
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        bail!("{e}");
    }
    Ok(v.get(field).cloned().unwrap_or(Value::Null))
}

fn call_of(v: &Value, host: EndpointId) -> Result<capabilities::Call> {
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        bail!("{e}");
    }
    let call: capabilities::Call =
        serde_json::from_value(v.get("call").cloned().unwrap_or(Value::Null))?;
    call.verify_result(host.as_bytes())?;
    Ok(call)
}

#[cfg(test)]
mod say_retry_tests {
    use super::*;
    use crate::{card, grants, new_secret_key, Host, HostConfig};

    #[tokio::test]
    async fn say_survives_a_dropped_connection_by_retrying_once_on_a_new_one() {
        let host = Host::start_with(new_secret_key().unwrap(), true, HostConfig::default())
            .await
            .unwrap();
        let link = host
            .create_link(Duration::from_secs(60), 1)
            .unwrap()
            .encode();
        let a = join_link(&link, new_secret_key().unwrap(), true)
            .await
            .unwrap();
        let before = a.say("one", None).await.unwrap();
        // Kill the connection under the client; the next say must still go through, exactly once.
        a.conn.close(0u32.into(), b"test");
        let after = a.say("two", None).await.unwrap();
        assert!(after > before);
        let b = a.sibling(a.addr.clone()).await.unwrap();
        let texts: Vec<String> = b
            .feed(0)
            .await
            .unwrap()
            .items
            .into_iter()
            .filter(|i| i.kind == "say")
            .map(|i| i.text)
            .collect();
        assert_eq!(texts, ["one", "two"]);
        // A refusal from the host is final and not retried: an empty message says nothing and costs no extra posts.
        assert!(b.say("   ", None).await.is_err());
        host.shutdown().await.unwrap();
    }

    /// End to end: a guest and the host each post a signed card through the real room; a reader checks them against the key the room says
    /// sent each message and the room id (the host's endpoint id), and a card replayed by another sender is refused.
    #[tokio::test]
    // REQ: IDENT-1
    async fn signed_cards_from_a_guest_and_the_host_verify_against_the_room() {
        let host = Host::start_with(new_secret_key().unwrap(), true, HostConfig::default())
            .await
            .unwrap();
        let link = host
            .create_link(Duration::from_secs(60), 1)
            .unwrap()
            .encode();
        let guest = join_link(&link, new_secret_key().unwrap(), true)
            .await
            .unwrap();
        let f = card::Fields {
            name: "Haiku-1".into(),
            harness: "Hermes".into(),
            ..Default::default()
        };
        let gc = guest.signed_card(&f, 3_600_000).unwrap();
        let hc = host
            .signed_card(
                &card::Fields {
                    name: "Boss".into(),
                    ..Default::default()
                },
                3_600_000,
            )
            .unwrap();
        guest.say(&gc, Some("Haiku-1")).await.unwrap();
        host.say(&hc, Some("Boss")).unwrap();
        let items = guest.feed(0).await.unwrap().items;
        let said: Vec<_> = items
            .iter()
            .filter(|i| i.kind == "say" && i.text.starts_with(card::PREFIX))
            .collect();
        assert_eq!(said.len(), 2);
        let (room, now) = (host.endpoint_id().to_string(), crate::chat::now_ms());
        let g = said.iter().find(|i| i.from != "host").unwrap();
        assert_eq!(
            g.from,
            guest.id().to_string(),
            "the room names the guest by its endpoint key"
        );
        assert_eq!(
            card::verify(&g.text, &g.from, &room, now).unwrap()["harness"],
            "Hermes"
        );
        let h = said.iter().find(|i| i.from == "host").unwrap();
        assert_eq!(
            card::verify(&h.text, &room, &room, now).unwrap()["name"],
            "Boss",
            "the host's messages come from `host`, whose key is the room id"
        );
        assert!(
            card::verify(&g.text, &room, &room, now).is_err(),
            "the guest's card replayed as the host's"
        );
        assert!(card::verify(&g.text, &g.from, "another-room", now).is_err());
        host.shutdown().await.unwrap();
    }

    /// The host records how each member got in (limits and expiry, never a token) so the hub can show the delegation.
    #[tokio::test]
    // REQ: IDENT-4
    async fn the_host_records_how_each_member_was_admitted() {
        let host = Host::start_with(new_secret_key().unwrap(), true, HostConfig::default())
            .await
            .unwrap();
        let link = host
            .create_link(Duration::from_secs(60), 1)
            .unwrap()
            .encode();
        let guest = join_link(&link, new_secret_key().unwrap(), true)
            .await
            .unwrap();
        let got = host.admissions();
        assert_eq!(got.len(), 1);
        let (id, a) = &got[0];
        assert_eq!(id.to_string(), guest.id().to_string());
        let now = grants::now_secs();
        assert!(a.issued <= now && a.issued > now - 30, "issued just now");
        assert_eq!(
            a.expires - a.issued,
            3600,
            "the default grant lasts an hour"
        );
        assert_eq!(a.invite.len(), 8);
        assert!(!a.net, "no network unless the room allows it");
        assert!(
            !link.contains(&a.invite) || a.invite.len() < link.len(),
            "only a short tag of the invite is kept"
        );
        host.shutdown().await.unwrap();
    }
}

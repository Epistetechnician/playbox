//! A running `playbox up` that keeps its room's identity (`--state DIR`) publishes itself on this machine so the hub can adopt it:
//! a record `<hosting dir>/<id>.json` and a private control socket `<hosting dir>/<id>.sock`. The hosting directory is
//! `$PLAYBOX_HOSTING_DIR`, else `~/.playbox/hosting`, and is created `0700`; only this user can reach the socket.
//!
//! The socket speaks one line each way: `ping` answers `ok`; `link [GUEST ID]` answers a fresh single-use join link (or `error: ...`);
//! `calls` answers a JSON list of calls waiting for owner approval; `approve ID` / `deny ID` (ID is `member/id` or the call id) decide one (`ok ...` or `error: ...`).
//! `members` answers a JSON list of member ids; `revoke MEMBER ID` revokes that member's grant and bars the key, like the console's `revoke`.
//! The record never holds a link or a key. Both files are removed when the host stops; a record whose socket does not answer is stale.

use anyhow::{Context, Result};
use playbox_net::Host;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where hosts publish themselves.
pub fn hosting_dir() -> PathBuf {
    std::env::var_os("PLAYBOX_HOSTING_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".playbox")
                .join("hosting")
        })
}

#[cfg(unix)]
pub struct Published {
    sock: PathBuf,
    record: PathBuf,
}

#[cfg(unix)]
impl Drop for Published {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock);
        let _ = std::fs::remove_file(&self.record);
    }
}

/// Publish this host. `root` is the room's root public key in hex; the first 16 characters name the files.
#[cfg(unix)]
pub fn publish(
    root: &str,
    state: &Path,
    repo: Option<&Path>,
) -> Result<(Published, tokio::net::UnixListener)> {
    use std::os::unix::fs::PermissionsExt;
    let id = &root[..16.min(root.len())];
    let dir = hosting_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let (sock, record) = (
        dir.join(format!("{id}.sock")),
        dir.join(format!("{id}.json")),
    );
    let _ = std::fs::remove_file(&sock);
    let listener = tokio::net::UnixListener::bind(&sock)
        .with_context(|| format!("bind {}", sock.display()))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    let abs = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .into_owned()
    };
    // A state directory is usually called `state` inside a folder named after the room (`~/.playbox-rooms/gpu-lab/state`): name the room after the folder.
    let leaf = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let abs_state = std::fs::canonicalize(state).unwrap_or_else(|_| state.to_path_buf());
    let name = match leaf(&abs_state) {
        Some(n) if n == "state" => abs_state.parent().and_then(leaf).unwrap_or(n),
        Some(n) => n,
        None => "room".to_string(),
    };
    let started_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let rec = serde_json::json!({"id": id, "name": name, "state": abs(state), "repo": repo.map(abs), "sock": sock.to_string_lossy(), "pid": std::process::id(), "started_ms": started_ms});
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        let rnd = playbox_net::random_bytes()?;
        let tmp = dir.join(format!(
            ".{id}-{}.json.tmp",
            playbox_core::record::hex(&rnd[..12])
        ));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        if let Err(e) = f.write_all(&serde_json::to_vec_pretty(&rec)?) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        drop(f);
        if let Err(e) = std::fs::rename(&tmp, &record) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
    }
    Ok((Published { sock, record }, listener))
}

/// The `HARNESS MODEL IMAGE` words of a `launch` line, after the member id. A client writes `-` for an empty field so the
/// fields stay in place; a missing or `-` field reads as empty.
#[cfg(unix)]
pub(crate) fn launch_fields<'a>(
    w: &mut impl Iterator<Item = &'a str>,
) -> (&'a str, &'a str, &'a str) {
    let mut next = || match w.next() {
        Some("-") | None => "",
        Some(s) => s,
    };
    let harness = next();
    let model = next();
    let image = next();
    (harness, model, image)
}

/// Answer control connections for as long as the host runs. Never returns.
#[cfg(unix)]
pub async fn serve(
    host: &Host,
    listener: &tokio::net::UnixListener,
    link_opts: impl Fn(Option<&str>) -> Result<playbox_net::LinkOpts>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let (rd, mut wr) = stream.into_split();
        let mut line = String::new();
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            BufReader::new(rd.take(16384)).read_line(&mut line),
        )
        .await;
        if !matches!(got, Ok(Ok(n)) if n > 0) {
            continue;
        }
        let trimmed = line.trim();
        let (cmd, rest_raw) = match trimmed.split_once(char::is_whitespace) {
            Some((c, r)) => (Some(c), r.trim()),
            None if !trimmed.is_empty() => (Some(trimmed), ""),
            None => (None, ""),
        };
        let mut w = rest_raw.split_whitespace();
        let reply = match (cmd, w.next()) {
            (Some("ping"), _) => "ok".to_string(),
            (Some("link"), who) => match link_opts(who)
                .and_then(|o| host.create_link_with(Duration::from_secs(3600), 1, o))
            {
                Ok(l) => l.encode(),
                Err(e) => format!("error: {e:#}").replace('\n', " "),
            },
            (Some("calls"), _) => {
                // Same escaping as the console: the arguments read as what will run.
                let list: Vec<_> = host
                    .pending_calls()
                    .into_iter()
                    .map(|c| {
                        let args: std::collections::BTreeMap<_, _> = c
                            .args
                            .iter()
                            .map(|(k, v)| {
                                (
                                    playbox_net::capabilities::display_safe(k),
                                    playbox_net::capabilities::display_safe(v),
                                )
                            })
                            .collect();
                        serde_json::json!({"id": c.id, "member": c.member, "name": c.name, "args": args, "created_ms": c.created_ms, "request_hash": c.request_hash, "approval_id": c.approval.as_ref().map(|a| &a.id), "expires_ms": c.approval.as_ref().map(|a| a.expires_ms)})
                    })
                    .collect();
                serde_json::Value::Array(list).to_string()
            }
            (Some(verb @ ("approve" | "deny")), Some(id)) => {
                match host.decide_call(id, verb == "approve") {
                    Ok(c) => format!("ok {verb}d {}", c.id),
                    Err(e) => format!("error: {e:#}").replace('\n', " "),
                }
            }
            (Some("members"), _) => {
                // Who is in the room, as the host sees it: the ids `revoke` takes.
                let list: Vec<String> = host.members().iter().map(ToString::to_string).collect();
                serde_json::json!(list).to_string()
            }
            (Some("revoke"), Some(id)) => match id.parse::<playbox_net::EndpointId>() {
                // The same action as `revoke` in the host console: the socket is private to this user, as the console is.
                Ok(id) if host.revoke_member(&id) => format!("ok revoked {id}"),
                Ok(_) => "error: not a current member".to_string(),
                Err(e) => format!("error: not a member id: {e}"),
            },
            (Some("launch"), Some(id)) => {
                // `launch MEMBER HARNESS [MODEL [IMAGE]]` (`-` for an empty field): the host records that it started this member, signed, in the room's own history.
                let (harness, model, image) = launch_fields(&mut w);
                match id.parse::<playbox_net::EndpointId>() {
                    Ok(id) => match host
                        .signed_launch(&id, harness, model, image)
                        .and_then(|t| host.say(&t, None))
                    {
                        Ok(_) => format!("ok launch recorded for {id}"),
                        Err(e) => format!("error: {e}"),
                    },
                    Err(e) => format!("error: not a member id: {e}"),
                }
            }
            (Some("policy"), _) => host.policy_snapshot().to_string(),
            (Some("policy_set"), _) => match serde_json::from_str::<serde_json::Value>(rest_raw) {
                Ok(v) => match host.update_policy(&v) {
                    Ok(snap) => snap.to_string(),
                    Err(e) => format!("error: {e:#}").replace('\n', " "),
                },
                Err(e) => format!("error: bad policy json: {e}").replace('\n', " "),
            },
            (Some("memory"), _) => host.memory_snapshot().to_string(),
            (Some("memory_act"), _) => match serde_json::from_str::<serde_json::Value>(rest_raw) {
                Ok(v) => match host.memory_action(&v).await {
                    Ok(res) => res.to_string(),
                    Err(e) => format!("error: {e:#}").replace('\n', " "),
                },
                Err(e) => format!("error: bad memory json: {e}").replace('\n', " "),
            },
            (Some("replay"), tid) => {
                let run = matches!(w.next(), Some("run" | "true" | "1"));
                match host.replay(tid, run).await {
                    Ok(res) => res.to_string(),
                    Err(e) => format!("error: {e:#}").replace('\n', " "),
                }
            }
            (Some("handoffs"), tid) => host.checkpoint_list(tid).to_string(),
            _ => "error: ping | link [GUEST ID] | calls | approve APPROVAL_ID | deny ID | members | revoke MEMBER ID | launch MEMBER HARNESS [MODEL [IMAGE]] | policy | policy_set JSON | memory | memory_act JSON | replay [TASK_ID [run]] | handoffs [ID]".to_string(),
        };
        let _ = wr.write_all(format!("{reply}\n").as_bytes()).await;
    }
}

//! The NVIDIA `OpenShell` runner: runs tasks in `OpenShell` sandboxes via the `openshell` CLI
//! (<https://github.com/NVIDIA/OpenShell>).
//!
//! Modes:
//! - Ephemeral (`Runner::run`) and warm stateless (`Runner::run_warm`): every task starts from a clean
//!   checkout of `base` in `/sandbox`; warm sandboxes skip `sandbox create` between commands for the same member.
//! - Stateful session (`Runner::run_session`): keeps `/sandbox` intact across commands for the same
//!   `(authenticated member, base_commit)` so iterative agent loops skip both full-repo re-uploads and
//!   edit-command replay. [`SyncMode::Delta`] mirrors only changed/deleted files back to the host;
//!   [`SyncMode::None`] skips mirroring on read-only steps; [`SyncMode::Full`] mirrors the entire tree.
//! - Host-side `BOX-7` model API egress (`with_egress`): binds a per-task capability-scoped reverse proxy
//!   on the host, opens only that proxy endpoint in `network_policies`, injects capability URLs via an
//!   immediately-unlinked `0600` env file (never in `/proc/cmdline`), and injects credentials host-side.
//!
//! Known gaps, deliberately not papered over:
//! - `OpenShell` policies carry no CPU, memory or timeout limits. The flags are passed, but its VM
//!   driver ignores them, so `preflight` fails closed unless `PLAYBOX_ALLOW_MISSING_LIMITS` is set
//!   (same rule as the Docker runner). Timeouts are enforced here by killing the CLI and deleting
//!   the sandbox.
//! - Network is per host: a task's `allowed_hosts` (plus any host-managed `BOX-7` proxy endpoint) become
//!   `network_policies`; unrestricted network is refused.
//! - Isolation is reported as `Container`, the weakest claim that holds across its drivers.
//!   Tested against `OpenShell` 0.1.6 with the local VM driver (`tests/openshell.rs`, needs a gateway).

use super::{
    capabilities, check_run, egress, parse_image_id, run_child, secrets::SecretStore, Isolation,
    Runner, SandboxPolicy, SyncMode, TaskOutput, TaskSpec,
};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use std::{
    collections::{BTreeMap, HashMap},
    net::Ipv4Addr,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command};

const BIN: &str = "openshell";
const SETUP_TIMEOUT: Duration = Duration::from_secs(180);

pub struct OpenShellRunner {
    policy: SandboxPolicy,
    /// `openshell --version`, read by `preflight`.
    version: std::sync::OnceLock<String>,
    /// One warm sandbox per session key (see [`Runner::run_warm`] and [`Runner::run_session`]).
    warm: tokio::sync::Mutex<HashMap<String, Warm>>,
    /// Host-held credentials used by the `BOX-7` egress proxy (never placed in the sandbox).
    secrets: SecretStore,
    /// Named model-API upstreams proxied on the host (`BOX-7`).
    egress: Option<egress::EgressConfig>,
}

/// File metadata fingerprint `(size_bytes, mtime_secs)` for delta sync inside a stateful session.
type FileIndex = BTreeMap<String, (u64, i64)>;

/// A sandbox kept running between one session's tasks.
struct Warm {
    name: String,
    /// Image, resources and policy digest it was created with; a task that differs gets a new sandbox.
    shape: String,
    /// When `Some(commit)`, `/sandbox` retains state from `commit` across calls (no reset/re-upload).
    session_base: Option<String>,
    /// Last synced file index inside `/sandbox` for [`SyncMode::Delta`].
    file_index: FileIndex,
    idle_since: std::time::Instant,
}

/// A warm sandbox idle this long is deleted, and at most this many are kept (the oldest goes first).
const WARM_IDLE: Duration = Duration::from_secs(600);
const WARM_MAX: usize = 8;
const WARM_PREFIX: &str = "pbxw-";

impl OpenShellRunner {
    #[must_use]
    pub fn new(policy: SandboxPolicy) -> Self {
        Self {
            policy,
            version: std::sync::OnceLock::new(),
            warm: tokio::sync::Mutex::new(HashMap::new()),
            secrets: SecretStore::from_env(),
            egress: None,
        }
    }

    #[must_use]
    pub fn with_secrets(mut self, store: SecretStore) -> Self {
        self.secrets = store;
        self
    }

    #[must_use]
    pub fn with_egress(mut self, cfg: egress::EgressConfig) -> Self {
        self.egress = Some(cfg);
        self
    }

    /// Tighten or update a warm sandbox's live `OpenShell` network policy without restarting it.
    /// Returns `Ok(true)` if a warm sandbox existed for `session` and was updated, `Ok(false)` if none existed.
    ///
    /// # Errors
    ///
    /// Fails if `hosts` contains an invalid host entry or `openshell policy set` fails.
    pub async fn update_policy(&self, session: &str, hosts: &[String]) -> Result<bool> {
        let policy_text = policy_yaml(hosts)?;
        let target = self.warm.lock().await.get(session).map(|w| w.name.clone());
        let Some(name) = target else {
            return Ok(false);
        };
        let dir = tempdir()?;
        let policy_path = dir.join("policy.yaml");
        tokio::fs::write(&policy_path, &policy_text).await?;
        let policy_str = policy_path.to_str().context("temp path")?.to_string();
        let res = cli(
            &["policy", "set", &name, "--policy", &policy_str],
            &[],
            Duration::from_secs(30),
        )
        .await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let (out, timed_out) = res?;
        if timed_out {
            bail!("openshell policy set timed out");
        }
        ok(&out, "policy set")?;
        if let Some(w) = self.warm.lock().await.get_mut(session) {
            if let Some((prefix, _)) = w.shape.rsplit_once('|') {
                w.shape = format!("{prefix}|{}", digest(&policy_text));
            }
        }
        Ok(true)
    }
}

/// A destination parsed from `host` or `host:port` (port 443 by default). Strict, because the values
/// are written into a YAML policy: anything outside plain DNS names and IPs is refused, so a peer cannot
/// inject policy text or a wildcard.
fn parse_host(h: &str) -> Result<(String, u16)> {
    let (name, port) = match h.rsplit_once(':') {
        Some((n, p)) => (
            n,
            p.parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .with_context(|| format!("bad port in {h:?}"))?,
        ),
        None => (h, 443),
    };
    validate_hostname(name)?;
    Ok((name.to_ascii_lowercase(), port))
}

fn validate_hostname(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 253
        && name
            .split('.')
            .all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-'))
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if !ok {
        bail!("invalid host {name:?}: use a plain DNS name or IPv4 address, optionally `:port`");
    }
    Ok(())
}

/// The `OpenShell` policy for one task. Pure, so it can be tested and hashed. With no hosts there are no
/// `network_policies`, so the sandbox's default-deny applies; with hosts, exactly those destinations
/// (any binary) are allowed and everything else stays denied.
///
/// `/dev/null` is permitted read-write (and `/dev/zero`, `/dev/urandom` read-only) so ordinary shell
/// redirections (`>/dev/null 2>&1`) and Python/git tooling work under Landlock hard enforcement.
///
/// # Errors
///
/// Returns an error if any host is invalid.
pub fn policy_yaml(hosts: &[String]) -> Result<String> {
    policy_yaml_with_endpoints(hosts, &[])
}

/// Like [`policy_yaml`], adding host-chosen `(host, port)` endpoints (such as the `BOX-7` egress proxy)
/// alongside any grant-allowed `hosts`. Every endpoint is strictly validated before emission.
///
/// # Errors
///
/// Returns an error if any host or port is invalid.
pub fn policy_yaml_with_endpoints(hosts: &[String], extra: &[(String, u16)]) -> Result<String> {
    let mut y = String::from(
        "version: 1\n\
         filesystem_policy:\n  include_workdir: false\n  read_only: [/usr, /lib, /bin, /sbin, /etc, /dev/zero, /dev/urandom]\n  read_write: [/sandbox, /tmp, /dev/null]\n\
         landlock:\n  compatibility: hard_requirement\n\
         process:\n  run_as_user: sandbox\n  run_as_group: sandbox\n",
    );
    let mut parsed = hosts
        .iter()
        .map(|h| parse_host(h))
        .collect::<Result<Vec<_>>>()?;
    for (h, p) in extra {
        validate_hostname(h)?;
        if *p == 0 {
            bail!("bad port 0 for host {h:?}");
        }
        parsed.push((h.to_ascii_lowercase(), *p));
    }
    if !parsed.is_empty() {
        parsed.sort();
        parsed.dedup();
        y.push_str(
            "network_policies:\n  playbox_hosts:\n    name: playbox-hosts\n    endpoints:\n",
        );
        for (h, p) in parsed {
            y.push_str(&format!("      - host: \"{h}\"\n        port: {p}\n"));
        }
        y.push_str("    binaries:\n      - path: \"/**\"\n");
    }
    Ok(y)
}

fn digest(policy: &str) -> String {
    blake3::hash(policy.as_bytes()).to_hex().to_string()
}

/// `OpenShell` takes Kubernetes-style quantities.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is bounded, or truncated on purpose; the value is clamped to be non-negative first"
)]
fn cpu_arg(cpus: f32) -> String {
    format!("{}m", ((cpus * 1000.0).round() as u32).max(1))
}

fn mem_arg(mem_mib: u32) -> String {
    format!("{mem_mib}Mi")
}

fn random_hex(n: usize) -> Result<String> {
    let mut b = vec![0u8; n];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn random_name() -> Result<String> {
    // OpenShell names are at most 19 characters
    Ok(format!("playbox-{}", random_hex(5)?))
}

fn warm_name() -> Result<String> {
    // OpenShell names are at most 19 characters: `pbxw-` (5) + `<pid_hex>` (<=6) + `-` (1) + `<6hex>` (6) <= 18.
    Ok(format!(
        "{WARM_PREFIX}{:x}-{}",
        std::process::id(),
        random_hex(3)?
    ))
}

fn warm_owner_alive(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(WARM_PREFIX) else {
        return false;
    };
    let Some((pid_hex, _)) = rest.split_once('-') else {
        return false;
    };
    let Ok(pid) = u32::from_str_radix(pid_hex, 16) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    match std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
    {
        Ok(out) => {
            out.status.success()
                || String::from_utf8_lossy(&out.stderr)
                    .to_ascii_lowercase()
                    .contains("operation not permitted")
        }
        Err(_) => false,
    }
}

async fn delete_sandbox(name: &str) {
    let _ = cli(&["sandbox", "delete", name], &[], Duration::from_secs(60)).await;
}

async fn cli(
    args: &[&str],
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Result<(TaskOutput, bool)> {
    let mut c = Command::new(BIN);
    c.args(args);
    for (k, v) in envs {
        c.env(k, v);
    }
    run_child(c, timeout).await
}

fn ok(out: &TaskOutput, what: &str) -> Result<()> {
    if out.exit_code != Some(0) {
        bail!("openshell {what} failed: {}", out.stderr.trim());
    }
    Ok(())
}

/// Validate a relative workspace path coming from an untrusted sandbox archive or file listing.
/// Rejects absolute paths, `..`, NUL/control bytes, backslashes, and any `.git` component.
/// Validate a relative sandbox path (public for fuzzing and security regression tests).
///
/// # Errors
///
/// Fails if the path is empty, absolute, contains `..`, NUL/control bytes, backslashes, or `.git`.
pub fn validate_rel_path(raw: &str) -> Result<String> {
    if raw.contains(['\0', '\n', '\r', '\\']) {
        bail!("forbidden character in sandbox path {raw:?}");
    }
    let mut s = raw;
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    let s = s.trim_end_matches('/');
    if s.is_empty() || s == "." {
        bail!("empty sandbox path {raw:?}");
    }
    if s.starts_with('/') {
        bail!("absolute sandbox path {raw:?} refused");
    }
    let mut parts = Vec::new();
    for comp in Path::new(s).components() {
        match comp {
            Component::Normal(c) => {
                let cs = c
                    .to_str()
                    .ok_or_else(|| anyhow!("non-utf8 sandbox path {raw:?}"))?;
                if cs.eq_ignore_ascii_case(".git") {
                    bail!("sandbox path {raw:?} touches reserved .git component");
                }
                parts.push(cs);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("unsafe sandbox path traversal in {raw:?}");
            }
        }
    }
    if parts.is_empty() {
        bail!("empty normalized sandbox path {raw:?}");
    }
    Ok(parts.join("/"))
}

/// Verify that a symlink at `entry_rel` pointing to `target` stays strictly inside the workspace root
/// and does not reference `.git`. Returns the normalized workspace-relative resolved target path
/// (or `""` when resolving to the workspace root itself).
fn resolve_symlink_target(entry_rel: &str, target: &str) -> Result<String> {
    if target.is_empty() || target.starts_with('/') || target.contains(['\0', '\n', '\r', '\\']) {
        bail!("unsafe symlink target {target:?} for {entry_rel:?}");
    }
    let mut depth: Vec<&str> = entry_rel
        .rsplit_once('/')
        .map(|(p, _)| p.split('/').collect())
        .unwrap_or_default();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if depth.pop().is_none() {
                    bail!("symlink {entry_rel:?} -> {target:?} escapes workspace root");
                }
            }
            c if c.eq_ignore_ascii_case(".git") => {
                bail!("symlink {entry_rel:?} -> {target:?} references .git");
            }
            c => depth.push(c),
        }
    }
    Ok(depth.join("/"))
}

/// Verify that a symlink at `entry_rel` pointing to `target` stays strictly inside the workspace root
/// and does not reference `.git`.
///
/// # Errors
///
/// Fails if the symlink target is absolute, contains control characters or backslashes, escapes the
/// workspace root, or references `.git`.
pub fn validate_symlink_target(entry_rel: &str, target: &str) -> Result<()> {
    resolve_symlink_target(entry_rel, target).map(|_| ())
}

fn cstr_field(bytes: &[u8]) -> Result<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end])
        .map(str::to_string)
        .context("non-utf8 tar header field")
}

fn parse_tar_size(field: &[u8]) -> Result<u64> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        // GNU base-256 extension
        let mut n = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            n = n
                .checked_shl(8)
                .ok_or_else(|| anyhow!("tar size overflow"))?
                | u64::from(b);
        }
        return Ok(n);
    }
    let s = cstr_field(field)?;
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    if t.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(t, 8).with_context(|| format!("invalid tar octal size {t:?}"))
}

fn parse_pax_records(
    data: &[u8],
    path: &mut Option<String>,
    linkpath: &mut Option<String>,
) -> Result<()> {
    let mut i = 0;
    while i < data.len() {
        let sp = data[i..]
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| anyhow!("malformed PAX record: missing length delimiter"))?;
        let len_str = std::str::from_utf8(&data[i..i + sp])
            .context("malformed PAX record: non-utf8 length")?;
        let rec_len = len_str
            .parse::<usize>()
            .context("malformed PAX record: invalid length")?;
        if rec_len <= sp + 1 || i.checked_add(rec_len).is_none_or(|end| end > data.len()) {
            bail!("malformed PAX record: length out of bounds");
        }
        let raw_body = &data[i + sp + 1..i + rec_len];
        let body = raw_body
            .strip_suffix(b"\n")
            .ok_or_else(|| anyhow!("malformed PAX record: missing trailing newline"))?;
        if body.contains(&0) {
            bail!("malformed PAX record: interior NUL byte");
        }
        let kv = std::str::from_utf8(body).context("malformed PAX record: non-utf8 body")?;
        let (key, val) = kv
            .split_once('=')
            .ok_or_else(|| anyhow!("malformed PAX record: missing '='"))?;
        if key.starts_with("GNU.sparse") {
            bail!("PAX sparse header {key:?} refused");
        }
        if key == "path" {
            if path.replace(val.to_string()).is_some() {
                bail!("duplicate PAX path header refused");
            }
        } else if key == "linkpath" && linkpath.replace(val.to_string()).is_some() {
            bail!("duplicate PAX linkpath header refused");
        }
        i += rec_len;
    }
    Ok(())
}

/// Maximum number of entries allowed in an untrusted workspace tar archive.
const MAX_TAR_ENTRIES: usize = 65_536;

/// Iterate over strict ancestor directory prefixes of a normalized relative path (`"a/b/c"` -> `"a"`, `"a/b"`).
fn strict_ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(idx, _)| &path[..idx])
}

/// Validate an untrusted POSIX/ustar/PAX/GNU tar stream returned from a sandbox before unpacking it
/// on the host. Refuses absolute paths, `..`, `.git`, hardlinks, device nodes, FIFOs, PAX global
/// headers, trailing data after EOF blocks, chained symlinks, symlink-ancestor traversal, and
/// symlinks escaping the workspace root. Returns normalized relative file/dir entries.
///
/// # Errors
///
/// Fails closed if the archive is malformed, oversized, or contains any unsafe entry or symlink.
pub fn validate_tar_bytes(bytes: &[u8]) -> Result<Vec<String>> {
    let mut pos = 0usize;
    let mut entries = Vec::new();
    let mut symlinks: Vec<(String, String)> = Vec::new();
    let mut non_symlinks = std::collections::HashSet::new();
    let mut total_data_bytes = 0u64;
    let mut pax_path: Option<String> = None;
    let mut pax_link: Option<String> = None;
    let mut gnu_name: Option<String> = None;
    let mut gnu_link: Option<String> = None;

    while pos + 512 <= bytes.len() {
        let hdr = &bytes[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) {
            if pax_path.is_some() || pax_link.is_some() || gnu_name.is_some() || gnu_link.is_some()
            {
                bail!("dangling extended tar header before EOF");
            }
            if bytes[pos..].iter().any(|&b| b != 0) {
                bail!("non-zero data after tar EOF block refused");
            }
            pos = bytes.len();
            break;
        }
        let size = parse_tar_size(&hdr[124..136])?;
        total_data_bytes = total_data_bytes
            .checked_add(size)
            .filter(|&t| t <= MAX_STREAM_BYTES)
            .ok_or_else(|| anyhow!("tar archive payload exceeds {MAX_STREAM_BYTES} bytes"))?;
        let data_len = usize::try_from(size).context("tar entry size exceeds address space")?;
        let padded = data_len
            .checked_add(511)
            .ok_or_else(|| anyhow!("tar entry size overflow"))?
            & !511;
        if pos.checked_add(padded).is_none_or(|end| end > bytes.len()) {
            bail!("truncated tar archive");
        }
        let payload = &bytes[pos..pos + data_len];
        pos += padded;

        let kind = hdr[156];
        match kind {
            b'x' => {
                parse_pax_records(payload, &mut pax_path, &mut pax_link)?;
                continue;
            }
            b'g' => bail!("PAX global extended header refused"),
            b'L' => {
                if gnu_name.replace(cstr_field(payload)?).is_some() {
                    bail!("duplicate GNU longname header refused");
                }
                continue;
            }
            b'K' => {
                if gnu_link.replace(cstr_field(payload)?).is_some() {
                    bail!("duplicate GNU longlink header refused");
                }
                continue;
            }
            _ => {}
        }

        if entries.len() >= MAX_TAR_ENTRIES {
            bail!("tar archive exceeds maximum entry count ({MAX_TAR_ENTRIES})");
        }

        if pax_path.is_some() && gnu_name.is_some() {
            bail!("conflicting PAX and GNU path headers refused");
        }
        if pax_link.is_some() && gnu_link.is_some() {
            bail!("conflicting PAX and GNU link headers refused");
        }

        let name = if let Some(p) = pax_path.take().or_else(|| gnu_name.take()) {
            p
        } else {
            let base = cstr_field(&hdr[0..100])?;
            let prefix = cstr_field(&hdr[345..500])?;
            if prefix.is_empty() {
                base
            } else {
                format!("{prefix}/{base}")
            }
        };
        let link = match pax_link.take().or_else(|| gnu_link.take()) {
            Some(l) => l,
            None => cstr_field(&hdr[157..257])?,
        };

        match kind {
            0 | b'0' | b'5' => {
                let trimmed = name.trim_end_matches('/');
                if trimmed == "." || trimmed.is_empty() {
                    if kind == b'5' {
                        continue;
                    }
                    bail!("regular tar entry has empty/dot name");
                }
                let norm = validate_rel_path(&name)?;
                non_symlinks.insert(norm.clone());
                entries.push(norm);
            }
            b'2' => {
                let norm = validate_rel_path(&name)?;
                let resolved = resolve_symlink_target(&norm, &link)?;
                symlinks.push((norm.clone(), resolved));
                entries.push(norm);
            }
            b'1' => bail!("hardlink tar entry {name:?} refused"),
            b'3' | b'4' | b'6' => bail!("special device/fifo tar entry {name:?} refused"),
            other => bail!(
                "unsupported tar entry type {:?} for {name:?}",
                other as char
            ),
        }
    }
    if pos != bytes.len() && bytes[pos..].iter().any(|&b| b != 0) {
        bail!("trailing non-zero bytes in tar archive refused");
    }
    if pax_path.is_some() || pax_link.is_some() || gnu_name.is_some() || gnu_link.is_some() {
        bail!("dangling extended tar header at EOF");
    }

    // Second pass: ensure no archive entry traverses a symlink ancestor and no symlink chains
    // through another symlink (preventing `a/b -> ..` + `a/b/c -> ../..` workspace escapes).
    if !symlinks.is_empty() {
        let mut symlink_paths = std::collections::HashSet::with_capacity(symlinks.len());
        for (sym_path, _) in &symlinks {
            if non_symlinks.contains(sym_path) {
                bail!("symlink {sym_path:?} collides with regular/directory entry");
            }
            if !symlink_paths.insert(sym_path.as_str()) {
                bail!("duplicate symlink entry {sym_path:?} refused");
            }
        }
        for entry in &entries {
            for anc in strict_ancestors(entry) {
                if symlink_paths.contains(anc) {
                    bail!("tar entry {entry:?} traverses symlink ancestor {anc:?}");
                }
            }
        }
        for (sym_path, resolved) in &symlinks {
            if !resolved.is_empty() && symlink_paths.contains(resolved.as_str()) {
                bail!("chained symlink {sym_path:?} -> {resolved:?} refused");
            }
            for anc in strict_ancestors(resolved) {
                if symlink_paths.contains(anc) {
                    bail!("symlink {sym_path:?} target {resolved:?} traverses symlink {anc:?}");
                }
            }
        }
    }

    Ok(entries)
}

/// Parse guest `stat -c '%s %Y %n'` lines into a validated relative-path index.
fn parse_file_index(stdout: &str) -> Result<FileIndex> {
    let mut out = FileIndex::new();
    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, ' ');
        let size: u64 = parts
            .next()
            .context("missing size")?
            .parse()
            .context("bad file size")?;
        let mtime: i64 = parts
            .next()
            .context("missing mtime")?
            .parse()
            .context("bad file mtime")?;
        let raw_path = parts.next().context("missing path")?;
        let rel = validate_rel_path(raw_path)?;
        out.insert(rel, (size, mtime));
    }
    Ok(out)
}

/// Compute `(added_or_modified, deleted)` relative paths between two snapshots.
fn diff_file_index(prev: &FileIndex, curr: &FileIndex) -> (Vec<String>, Vec<String>) {
    let mut changed = Vec::new();
    for (p, sig) in curr {
        if prev.get(p) != Some(sig) {
            changed.push(p.clone());
        }
    }
    let mut deleted = Vec::new();
    for p in prev.keys() {
        if !curr.contains_key(p) {
            deleted.push(p.clone());
        }
    }
    (changed, deleted)
}

/// Safely remove a relative path inside `root`, verifying no intermediate component is a symlink.
fn safe_remove_rel(root: &Path, rel: &str) -> Result<()> {
    let norm = validate_rel_path(rel)?;
    let mut cur = root.to_path_buf();
    let comps: Vec<&str> = norm.split('/').collect();
    for &c in &comps[..comps.len().saturating_sub(1)] {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                bail!("refusing to traverse symlink parent {}", cur.display());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    cur.push(comps[comps.len() - 1]);
    match std::fs::symlink_metadata(&cur) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
            std::fs::remove_dir_all(&cur)?;
        }
        Ok(_) => {
            std::fs::remove_file(&cur)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Shell single-quote a string safely for POSIX `sh`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Read the host-side bind address and guest-visible hostname for the `BOX-7` egress proxy.
fn egress_endpoints() -> Result<(Ipv4Addr, String)> {
    let host = std::env::var("OPENSHELL_EGRESS_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "host.docker.internal".to_string());
    validate_hostname(&host)?;
    let bind_ip = match std::env::var("OPENSHELL_EGRESS_BIND")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        Some(raw) => raw
            .parse::<Ipv4Addr>()
            .with_context(|| format!("invalid OPENSHELL_EGRESS_BIND IPv4 address {raw:?}"))?,
        None => Ipv4Addr::LOCALHOST,
    };
    Ok((bind_ip, host.to_ascii_lowercase()))
}

#[async_trait]
impl Runner for OpenShellRunner {
    fn name(&self) -> &'static str {
        "openshell"
    }

    fn isolation(&self) -> Isolation {
        Isolation::Container
    }

    fn capabilities(&self) -> capabilities::Capabilities {
        capabilities::Capabilities::openshell(
            self.egress.is_some(),
            crate::env_opt_in("PLAYBOX_ALLOW_MISSING_LIMITS"),
        )
    }

    fn enforces_host_list(&self) -> bool {
        true
    }

    /// The `OpenShell` version and the digest of the no-network base policy, so the host's signed
    /// statement changes when either changes.
    fn attestation(&self) -> String {
        let base = policy_yaml(&[]).unwrap_or_else(|e| format!("invalid:{e}"));
        let mut out = format!(
            "{};base-policy={};{}",
            self.version.get().map_or("unknown", String::as_str),
            digest(&base),
            self.policy.describe()
        );
        if crate::env_opt_in("PLAYBOX_ALLOW_MISSING_LIMITS") {
            out.push_str(";limits=unenforced");
        }
        out
    }

    async fn preflight(&self) -> Result<()> {
        let (out, _) = cli(&["--version"], &[], Duration::from_secs(10))
            .await
            .context("openshell is not installed (https://github.com/NVIDIA/OpenShell)")?;
        ok(&out, "--version")?;
        let _ = self.version.set(out.stdout.trim().to_string());
        let (out, _) = cli(&["sandbox", "list"], &[], Duration::from_secs(20)).await?;
        if out.exit_code != Some(0) {
            bail!("openshell gateway is not reachable: {}", out.stderr.trim());
        }
        // Reap warm sandboxes whose owning host process has exited; never touch sandboxes owned by live sibling hosts.
        for name in out
            .stdout
            .split_whitespace()
            .filter(|w| w.starts_with(WARM_PREFIX) && !warm_owner_alive(w))
        {
            delete_sandbox(name).await;
        }
        if !crate::env_opt_in("PLAYBOX_ALLOW_MISSING_LIMITS") {
            bail!(
                "OpenShell policies have no CPU, memory or timeout limits and its VM driver ignores --cpu/--memory, \
                 so a task could exceed what its grant allows. Use a gateway driver that enforces them (e.g. Kubernetes) \
                 and set PLAYBOX_ALLOW_MISSING_LIMITS=1 to confirm, or use the docker or libkrun runner."
            );
        }
        eprintln!(
            "playbox: warning: openshell does not enforce CPU, memory or pids limits (allowed by PLAYBOX_ALLOW_MISSING_LIMITS)"
        );
        Ok(())
    }

    async fn image_digest(&self, image: &str) -> Result<[u8; 32]> {
        if image.starts_with('-') || image.contains(char::is_whitespace) {
            bail!("invalid image name");
        }
        let out = Command::new("docker")
            .args(["image", "inspect", "--format", "{{.Id}}", image])
            .stdin(Stdio::null())
            .output()
            .await
            .context("docker image inspect (for openshell image digest)")?;
        if !out.status.success() {
            bail!(
                "cannot inspect openshell image {image:?}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        parse_image_id(String::from_utf8_lossy(&out.stdout).trim())
    }

    async fn run(&self, spec: &TaskSpec, workspace: &Path) -> Result<TaskOutput> {
        self.execute(spec, workspace, None, None, SyncMode::Full)
            .await
    }

    async fn run_warm(
        &self,
        spec: &TaskSpec,
        workspace: &Path,
        session: &str,
    ) -> Result<TaskOutput> {
        self.execute(spec, workspace, Some(session), None, SyncMode::Full)
            .await
    }

    async fn run_session(
        &self,
        spec: &TaskSpec,
        workspace: &Path,
        session: &str,
        base_commit: &str,
        sync: SyncMode,
    ) -> Result<TaskOutput> {
        self.execute(spec, workspace, Some(session), Some(base_commit), sync)
            .await
    }

    async fn end_warm(&self, session: &str) {
        let w = self.warm.lock().await.remove(session);
        if let Some(w) = w {
            delete_sandbox(&w.name).await;
        }
    }
}

impl OpenShellRunner {
    /// Delete warm sandboxes idle too long, and the oldest ones beyond the cap (`room` makes space for one more).
    async fn reap(&self, room: bool) {
        let mut gone = Vec::new();
        {
            let mut m = self.warm.lock().await;
            let now = std::time::Instant::now();
            let stale: Vec<String> = m
                .iter()
                .filter(|(_, w)| now.duration_since(w.idle_since) > WARM_IDLE)
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale {
                gone.extend(m.remove(&k));
            }
            while m.len() >= WARM_MAX && room {
                let Some(oldest) = m
                    .iter()
                    .min_by_key(|(_, w)| w.idle_since)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                gone.extend(m.remove(&oldest));
            }
        }
        for w in gone {
            delete_sandbox(&w.name).await;
        }
    }

    async fn execute(
        &self,
        spec: &TaskSpec,
        workspace: &Path,
        session: Option<&str>,
        session_base: Option<&str>,
        sync: SyncMode,
    ) -> Result<TaskOutput> {
        check_run(&self.capabilities(), spec, &[])?;
        self.policy.check(spec)?;
        if spec.network && spec.allowed_hosts.is_empty() && spec.egress.is_empty() {
            bail!("the openshell runner only allows network to named hosts (allowed_hosts) or host-proxied egress upstreams; unrestricted network is refused");
        }

        let mut extra_endpoints = Vec::new();
        let egress_proxy = if spec.egress.is_empty() {
            None
        } else {
            let cfg = self
                .egress
                .as_ref()
                .ok_or_else(|| anyhow!("this openshell host has no egress upstreams configured"))?;
            let (bind_ip, guest_host) = egress_endpoints()?;
            let proxy = egress::Proxy::start_with_host(
                cfg,
                &self.secrets,
                &spec.egress,
                bind_ip,
                &guest_host,
            )
            .await?;
            extra_endpoints.push((guest_host, proxy.port()));
            Some(proxy)
        };

        let policy_text = policy_yaml_with_endpoints(&spec.allowed_hosts, &extra_endpoints)?;
        let ws = workspace.to_str().context("workspace path is not utf-8")?;
        let shape = format!(
            "{}|{}|{}|{}",
            spec.image,
            cpu_arg(spec.cpus),
            mem_arg(spec.mem_mib),
            digest(&policy_text)
        );

        let dir = tempdir()?;
        let policy_path = dir.join("policy.yaml");
        tokio::fs::write(&policy_path, &policy_text).await?;
        let policy_path = policy_path.to_str().context("temp path")?.to_string();

        // A warm sandbox is taken out of the map while it runs, so one session never runs two tasks in it at once.
        let mut reused: Option<(String, bool, FileIndex)> = None;
        if let Some(sess) = session {
            self.reap(false).await;
            let held = self.warm.lock().await.remove(sess);
            if let Some(w) = held {
                let same_shape = w.shape == shape;
                let stateful_hit = same_shape
                    && session_base.is_some()
                    && w.session_base.as_deref() == session_base;
                if stateful_hit {
                    // Stateful persistent session: keep /sandbox intact and skip upload!
                    reused = Some((w.name, false, w.file_index));
                } else if same_shape && self.reset(&w.name).await.is_ok() {
                    reused = Some((w.name, true, FileIndex::new()));
                } else {
                    delete_sandbox(&w.name).await;
                }
            }
        }
        let (name, needs_upload, mut file_index) = match reused {
            Some(r) => r,
            None => {
                let n = if session.is_some() {
                    warm_name()?
                } else {
                    random_name()?
                };
                if let Err(e) = self.create(spec, &n, &policy_path).await {
                    delete_sandbox(&n).await;
                    let _ = tokio::fs::remove_dir_all(&dir).await;
                    return Err(e);
                }
                (n, true, FileIndex::new())
            }
        };

        let egress_envs = egress_proxy
            .as_ref()
            .map(egress::Proxy::env_vars)
            .unwrap_or(&[]);
        let result = self
            .exec_in(
                spec,
                ws,
                &name,
                &dir,
                needs_upload,
                sync,
                &mut file_index,
                egress_envs,
            )
            .await
            .map(|(mut o, timed_out)| {
                o.policy_digest = Some(digest(&policy_text));
                if let Some(proxy) = &egress_proxy {
                    o.secrets_used.extend_from_slice(proxy.secrets_used());
                }
                (o, timed_out)
            });

        // Keep the sandbox only after a clean run in a session with no ephemeral per-task egress port.
        let keep = session.is_some() && egress_proxy.is_none() && matches!(result, Ok((_, false)));
        if keep {
            self.reap(true).await;
            if let Some(sess) = session {
                self.warm.lock().await.insert(
                    sess.to_string(),
                    Warm {
                        name: name.clone(),
                        shape,
                        session_base: session_base.map(str::to_string),
                        file_index,
                        idle_since: std::time::Instant::now(),
                    },
                );
            }
        } else {
            delete_sandbox(&name).await;
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
        result.map(|(o, _)| o)
    }

    /// Empty what a previous task left in the places the task user can write, so the next one starts from the
    /// workspace it is given and nothing else. Processes the previous task left running are not touched.
    async fn reset(&self, name: &str) -> Result<()> {
        let (out, timed_out) = cli(
            &[
                "sandbox",
                "exec",
                "-n",
                name,
                "--no-tty",
                "--no-login-shell",
                "--",
                "sh",
                "-c",
                "find /sandbox /tmp -mindepth 1 -delete; true",
            ],
            &[],
            Duration::from_secs(60),
        )
        .await?;
        if timed_out {
            bail!("resetting the warm sandbox timed out");
        }
        ok(&out, "reset")
    }
}

/// Where the workspace lives inside the sandbox: its default working directory, which the `sandbox`
/// user can write (`/workspace` cannot be created by a non-root user).
const GUEST_DIR: &str = "/sandbox";

const MAX_STREAM_BYTES: u64 = 256 * 1024 * 1024;

/// Run a command with `input` on stdin and return its raw stdout (a tar stream, so not lossy-decoded).
async fn piped(
    mut cmd: Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<(Option<i32>, Vec<u8>, String)> {
    use tokio::io::AsyncWriteExt;
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let mut child = cmd.spawn().context("spawn")?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(&data).await;
        });
    }
    let mut stdout = child.stdout.take().context("child stdout was not piped")?;
    let mut stderr = child.stderr.take().context("child stderr was not piped")?;
    let run = async {
        let out_fut = async {
            let mut o = Vec::new();
            (&mut stdout)
                .take(MAX_STREAM_BYTES + 1)
                .read_to_end(&mut o)
                .await?;
            if o.len() as u64 > MAX_STREAM_BYTES {
                let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
                bail!(
                    "sandbox stream exceeds {} MiB limit",
                    MAX_STREAM_BYTES >> 20
                );
            }
            Ok::<_, anyhow::Error>(o)
        };
        let err_fut = async {
            let mut e = Vec::new();
            (&mut stderr)
                .take(super::MAX_OUTPUT as u64)
                .read_to_end(&mut e)
                .await?;
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            Ok::<_, anyhow::Error>(e)
        };
        let (a, b) = tokio::join!(out_fut, err_fut);
        let o = a?;
        let e = b?;
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((status.code(), o, String::from_utf8_lossy(&e).into_owned()))
    };
    tokio::time::timeout(timeout, run)
        .await
        .map_err(|_| anyhow::anyhow!("timed out"))?
}

/// `openshell sandbox exec` refuses more than 4 MiB on stdin ("use `sandbox upload` for larger input"), so a bigger
/// workspace goes in as several stdin chunks appended to a tar file in the sandbox's `/tmp`, which is unpacked and
/// removed before the task's command starts.
const STDIN_CHUNK: usize = 3 * 1024 * 1024;
/// Longest single argument sent on an `exec` command line (OpenShell rejects more than 32 KiB).
const MAX_ARG: usize = 24 * 1024;
const GUEST_SCRIPT: &str = "/tmp/.pbx-task.sh";
const GUEST_TAR: &str = "/tmp/.pbx-workspace.tar";

/// Pack a host workspace cleanly without macOS extended attributes or `.git` worktree pointer leaks.
async fn pack_workspace(ws: &str) -> Result<Vec<u8>> {
    let mut cmd = Command::new("tar");
    cmd.env("COPYFILE_DISABLE", "1");
    #[cfg(target_os = "macos")]
    cmd.args(["--no-xattrs", "--no-mac-metadata"]);
    cmd.args([
        "--exclude=./.git",
        "--exclude=.git",
        "-cf",
        "-",
        "-C",
        ws,
        ".",
    ])
    .stdin(Stdio::null());
    let packed = cmd.output().await?;
    if !packed.status.success() {
        bail!(
            "packing the workspace failed: {}",
            String::from_utf8_lossy(&packed.stderr).trim()
        );
    }
    Ok(packed.stdout)
}

/// Validate and unpack an untrusted tar archive from the sandbox into a fresh empty directory.
async fn unpack_validated_tar(tar: &[u8], out_dir: &Path) -> Result<Vec<String>> {
    let entries = validate_tar_bytes(tar)?;
    tokio::fs::create_dir_all(out_dir).await?;
    if entries.is_empty() {
        return Ok(entries);
    }
    let mut un = Command::new("tar")
        .args(["-xf", "-", "--no-same-owner", "--no-same-permissions", "-C"])
        .arg(out_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        use tokio::io::AsyncWriteExt;
        let mut stdin = un.stdin.take().context("child stdin was not piped")?;
        stdin.write_all(tar).await?;
    }
    let un = un.wait_with_output().await?;
    if !un.status.success() {
        bail!(
            "unpacking the workspace failed: {}",
            String::from_utf8_lossy(&un.stderr).trim()
        );
    }
    Ok(entries)
}

impl OpenShellRunner {
    async fn exec_stdin(&self, name: &str, script: &[&str], data: Vec<u8>) -> Result<()> {
        let mut args = vec![
            "sandbox",
            "exec",
            "-n",
            name,
            "--no-tty",
            "--no-login-shell",
            "--",
        ];
        args.extend_from_slice(script);
        let (code, _, err) = piped(osh(&args), Some(data), SETUP_TIMEOUT).await?;
        if code != Some(0) {
            bail!("uploading to sandbox failed: {}", err.trim());
        }
        Ok(())
    }

    async fn upload(&self, name: &str, tar: Vec<u8>) -> Result<()> {
        if tar.len() <= STDIN_CHUNK {
            return self
                .exec_stdin(name, &["tar", "-xf", "-", "-C", GUEST_DIR], tar)
                .await;
        }
        for (i, chunk) in tar.chunks(STDIN_CHUNK).enumerate() {
            let redirect = if i == 0 { ">" } else { ">>" };
            let script = format!("cat {redirect} {GUEST_TAR}");
            self.exec_stdin(name, &["sh", "-c", &script], chunk.to_vec())
                .await?;
        }
        let unpack =
            format!("tar -xf {GUEST_TAR} -C {GUEST_DIR}; rc=$?; rm -f {GUEST_TAR}; exit $rc");
        self.exec_stdin(name, &["sh", "-c", &unpack], Vec::new())
            .await
    }

    /// Scan `/sandbox` inside the guest into a `(rel_path -> (size, mtime))` index for delta sync.
    async fn scan_guest_files(&self, name: &str) -> Result<FileIndex> {
        let script = "cd /sandbox && find . -path './.git' -prune -o \\( -type f -o -type l \\) -exec stat -c '%s %Y %n' {} +";
        let (code, raw, err) = piped(
            osh(&[
                "sandbox",
                "exec",
                "-n",
                name,
                "--no-tty",
                "--no-login-shell",
                "--",
                "sh",
                "-c",
                script,
            ]),
            None,
            Duration::from_secs(30),
        )
        .await?;
        if code != Some(0) {
            bail!("scanning sandbox files failed: {}", err.trim());
        }
        let text = std::str::from_utf8(&raw).context("non-utf8 sandbox file listing")?;
        parse_file_index(text)
    }

    /// Mirror the full sandbox tree safely back into `ws` (never touching host `.git`).
    async fn sync_full(&self, name: &str, ws: &str, tmp: &Path) -> Result<()> {
        let (code, tar, err) = piped(
            osh(&[
                "sandbox",
                "exec",
                "-n",
                name,
                "--no-tty",
                "--no-login-shell",
                "--",
                "tar",
                "--exclude=./.git",
                "--exclude=.git",
                "-cf",
                "-",
                "-C",
                GUEST_DIR,
                ".",
            ]),
            None,
            SETUP_TIMEOUT,
        )
        .await?;
        if code != Some(0) {
            bail!("downloading the workspace failed: {}", err.trim());
        }
        let out_dir = tmp.join("out");
        let _ = unpack_validated_tar(&tar, &out_dir).await?;
        let sync = Command::new("rsync")
            .args(["-a", "--delete", "--exclude=/.git"])
            .arg(format!("{}/", out_dir.display()))
            .arg(format!("{ws}/"))
            .stdin(Stdio::null())
            .output()
            .await?;
        if !sync.status.success() {
            bail!(
                "copying the workspace back failed: {}",
                String::from_utf8_lossy(&sync.stderr).trim()
            );
        }
        Ok(())
    }

    /// Mirror only files changed or deleted since `file_index` back into `ws`. Falls back to
    /// [`Self::sync_full`] if scanning or targeted tar fails.
    async fn sync_delta(
        &self,
        name: &str,
        ws: &str,
        tmp: &Path,
        file_index: &mut FileIndex,
    ) -> Result<()> {
        let Ok(curr) = self.scan_guest_files(name).await else {
            self.sync_full(name, ws, tmp).await?;
            if let Ok(fresh) = self.scan_guest_files(name).await {
                *file_index = fresh;
            }
            return Ok(());
        };
        let (changed, deleted) = diff_file_index(file_index, &curr);
        if changed.is_empty() && deleted.is_empty() {
            return Ok(());
        }
        if !changed.is_empty() {
            // Prefix each relative path with `./` so a filename beginning with `-` cannot be
            // interpreted as an option by GNU `tar -T -`.
            let mut list_text = String::new();
            for p in &changed {
                list_text.push_str("./");
                list_text.push_str(p);
                list_text.push('\n');
            }
            let list_bytes = list_text.into_bytes();
            let tar_res = if list_bytes.len() <= STDIN_CHUNK {
                piped(
                    osh(&[
                        "sandbox",
                        "exec",
                        "-n",
                        name,
                        "--no-tty",
                        "--no-login-shell",
                        "--",
                        "tar",
                        "-cf",
                        "-",
                        "-C",
                        GUEST_DIR,
                        "-T",
                        "-",
                    ]),
                    Some(list_bytes),
                    SETUP_TIMEOUT,
                )
                .await
            } else {
                Err(anyhow!("delta path list exceeds stdin chunk"))
            };
            match tar_res {
                Ok((Some(0), tar, _)) => {
                    let out_dir = tmp.join("delta");
                    let _ = unpack_validated_tar(&tar, &out_dir).await?;
                    let sync = Command::new("rsync")
                        .args(["-a", "--exclude=/.git"])
                        .arg(format!("{}/", out_dir.display()))
                        .arg(format!("{ws}/"))
                        .stdin(Stdio::null())
                        .output()
                        .await?;
                    if !sync.status.success() {
                        bail!(
                            "copying workspace delta back failed: {}",
                            String::from_utf8_lossy(&sync.stderr).trim()
                        );
                    }
                }
                _ => {
                    self.sync_full(name, ws, tmp).await?;
                    *file_index = curr;
                    return Ok(());
                }
            }
        }
        let ws_path = Path::new(ws);
        for rel in &deleted {
            safe_remove_rel(ws_path, rel)?;
        }
        *file_index = curr;
        Ok(())
    }
}

fn osh(args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.args(args);
    c
}

impl OpenShellRunner {
    async fn create(&self, spec: &TaskSpec, name: &str, policy: &str) -> Result<()> {
        let (cpu, mem) = (cpu_arg(spec.cpus), mem_arg(spec.mem_mib));
        let (out, timed_out) = cli(
            &[
                "sandbox",
                "create",
                "--name",
                name,
                "--from",
                &spec.image,
                "--cpu",
                &cpu,
                "--memory",
                &mem,
                "--policy",
                policy,
                "--detach",
            ],
            &[],
            SETUP_TIMEOUT,
        )
        .await?;
        if timed_out {
            bail!("openshell sandbox create timed out");
        }
        ok(&out, "sandbox create")
    }

    /// Upload the workspace (when `needs_upload`), run the command, and mirror workspace changes according to `sync`.
    #[allow(clippy::too_many_arguments)]
    async fn exec_in(
        &self,
        spec: &TaskSpec,
        ws: &str,
        name: &str,
        tmp: &Path,
        needs_upload: bool,
        sync: SyncMode,
        file_index: &mut FileIndex,
        egress_envs: &[(String, String)],
    ) -> Result<(TaskOutput, bool)> {
        if needs_upload {
            let packed = pack_workspace(ws).await?;
            self.upload(name, packed).await?;
            if sync == SyncMode::Delta {
                *file_index = self.scan_guest_files(name).await.unwrap_or_default();
            }
        }

        // Stage BOX-7 egress capability URLs into a 0600 file in /tmp via stdin (never in host/guest argv),
        // then source and unlink it immediately before exec'ing the task command.
        let env_file = if egress_envs.is_empty() {
            None
        } else {
            let path = format!("/tmp/.pbx-env-{}", random_hex(8)?);
            let mut body = String::new();
            for (k, v) in egress_envs {
                body.push_str(&format!("export {k}={}\n", sh_quote(v)));
            }
            let setup = format!("umask 077 && cat > {path}");
            self.exec_stdin(name, &["sh", "-c", &setup], body.into_bytes())
                .await?;
            Some(path)
        };

        let secs = spec.timeout_secs.to_string();
        let mut args = vec![
            "sandbox",
            "exec",
            "-n",
            name,
            "--no-tty",
            "--no-login-shell",
            "--workdir",
            GUEST_DIR,
            "--timeout",
            &secs,
            "--",
        ];
        // `exec` also refuses a single argument over 32 KiB. A long `sh -c` script (an edit that carries a whole file, say)
        // is staged as a file in the sandbox's /tmp instead and run from there; same shell, same user, same policy.
        let staged_vec: Vec<String>;
        let cmd_refs: Vec<&str> = if let Some(ef) = &env_file {
            let inner_cmd = match spec.cmd.as_slice() {
                [sh, flag, script] if sh == "sh" && flag == "-c" && script.len() > MAX_ARG => {
                    self.exec_stdin(
                        name,
                        &["sh", "-c", &format!("cat > {GUEST_SCRIPT}")],
                        script.clone().into_bytes(),
                    )
                    .await?;
                    format!("exec {} {}", sh_quote(sh), sh_quote(GUEST_SCRIPT))
                }
                _ => {
                    let quoted: Vec<String> = spec.cmd.iter().map(|s| sh_quote(s)).collect();
                    format!("exec {}", quoted.join(" "))
                }
            };
            let wrapper = format!(". {ef}; rm -f {ef}; {inner_cmd}");
            if wrapper.len() > MAX_ARG {
                self.exec_stdin(
                    name,
                    &["sh", "-c", &format!("cat > {GUEST_SCRIPT}")],
                    wrapper.into_bytes(),
                )
                .await?;
                staged_vec = vec!["sh".into(), GUEST_SCRIPT.into()];
            } else {
                staged_vec = vec!["sh".into(), "-c".into(), wrapper];
            }
            staged_vec.iter().map(String::as_str).collect()
        } else {
            match spec.cmd.as_slice() {
                [sh, flag, script] if sh == "sh" && flag == "-c" && script.len() > MAX_ARG => {
                    self.exec_stdin(
                        name,
                        &["sh", "-c", &format!("cat > {GUEST_SCRIPT}")],
                        script.clone().into_bytes(),
                    )
                    .await?;
                    staged_vec = vec![sh.clone(), GUEST_SCRIPT.into()];
                    staged_vec.iter().map(String::as_str).collect()
                }
                _ => spec.cmd.iter().map(String::as_str).collect(),
            }
        };
        args.extend(cmd_refs);
        // A little slack so OpenShell's own timeout reports first; ours is the backstop.
        let (task, timed_out) =
            cli(&args, &[], Duration::from_secs(spec.timeout_secs + 10)).await?;

        // Workspace out, so the host can diff it. Skipped on timeout (state is partial) or SyncMode::None.
        if !timed_out {
            match sync {
                SyncMode::None => {}
                SyncMode::Delta => {
                    self.sync_delta(name, ws, tmp, file_index).await?;
                }
                SyncMode::Full => {
                    self.sync_full(name, ws, tmp).await?;
                    if needs_upload {
                        *file_index = self.scan_guest_files(name).await.unwrap_or_default();
                    }
                }
            }
        }
        Ok((task, timed_out))
    }
}

fn tempdir() -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..32 {
        let hex = random_hex(16)?;
        let p = base.join(format!("playbox-osh-{hex}"));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    bail!("could not create an atomic scratch directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tar_entry(name: &str, kind: u8, linkname: &str, payload: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        let size_oct = format!("{:011o}\0", payload.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[156] = kind;
        let lb = linkname.as_bytes();
        hdr[157..157 + lb.len()].copy_from_slice(lb);
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let mut out = hdr.to_vec();
        out.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
        out
    }

    fn finish_tar(mut data: Vec<u8>) -> Vec<u8> {
        data.extend(std::iter::repeat_n(0u8, 1024));
        data
    }

    #[test]
    fn policy_has_no_network_by_default_and_requires_landlock_with_dev_null() {
        let p = policy_yaml(&[]).unwrap();
        assert!(p.starts_with("version: 1"));
        assert!(!p.contains("network_policies"));
        assert!(p.contains("hard_requirement") && p.contains("run_as_user: sandbox"));
        assert!(
            p.contains("read_write: [/sandbox, /tmp, /dev/null]"),
            "Landlock policy must allow /dev/null redirections: {p}"
        );
        assert!(p.contains("/dev/urandom"));
    }

    #[test]
    fn hosts_become_exact_endpoints_and_cannot_inject_policy() {
        let p = policy_yaml(&[
            "API.github.com".into(),
            "example.com:8443".into(),
            "api.github.com".into(),
        ])
        .unwrap();
        assert!(p.contains("network_policies"));
        assert_eq!(p.matches("- host:").count(), 2, "{p}");
        assert!(p.contains("\"api.github.com\"") && p.contains("port: 8443"));
        for bad in [
            "*.example.com",
            "a.com\"\n  evil: x",
            "a b",
            "",
            "a..com",
            "-a.com",
            "a.com:0",
            "a.com:99999",
            "a.com:x",
            "a/b",
        ] {
            assert!(
                policy_yaml(&[bad.into()]).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn policy_with_extra_egress_endpoint_allows_only_proxy_port() {
        let p = policy_yaml_with_endpoints(&[], &[("host.docker.internal".into(), 45123)]).unwrap();
        assert!(p.contains("network_policies"));
        assert!(p.contains("\"host.docker.internal\""));
        assert!(p.contains("port: 45123"));
        assert_eq!(p.matches("- host:").count(), 1);
        assert!(policy_yaml_with_endpoints(&[], &[("host.docker.internal".into(), 0)]).is_err());
        assert!(policy_yaml_with_endpoints(&[], &[("bad host".into(), 443)]).is_err());
    }

    #[test]
    fn digest_changes_with_hosts() {
        assert_ne!(
            digest(&policy_yaml(&[]).unwrap()),
            digest(&policy_yaml(&["a.com".into()]).unwrap())
        );
    }

    #[test]
    fn quantities_are_kubernetes_style() {
        assert_eq!(cpu_arg(0.5), "500m");
        assert_eq!(cpu_arg(2.0), "2000m");
        assert_eq!(mem_arg(512), "512Mi");
    }

    #[test]
    fn untrusted_tar_validator_accepts_safe_files_and_rejects_escapes() {
        let mut good = Vec::new();
        good.extend(make_tar_entry("./", b'5', "", b""));
        good.extend(make_tar_entry("./src/app.py", b'0', "", b"print(1)\n"));
        good.extend(make_tar_entry("src/link.py", b'2', "app.py", b""));
        good.extend(make_tar_entry("a/b/rel.py", b'2', "../c.py", b""));
        let entries = validate_tar_bytes(&finish_tar(good)).unwrap();
        assert_eq!(entries, vec!["src/app.py", "src/link.py", "a/b/rel.py"]);

        // Every hostile archive shape must fail closed.
        let bad_cases = [
            make_tar_entry("/etc/passwd", b'0', "", b"x"),
            make_tar_entry("../escape.txt", b'0', "", b"x"),
            make_tar_entry("a/../../escape.txt", b'0', "", b"x"),
            make_tar_entry(".git/config", b'0', "", b"[core]\nfsmonitor=evil"),
            make_tar_entry("sub/.GIT/hooks/pre-commit", b'0', "", b"#!/bin/sh"),
            make_tar_entry("evil_link", b'2', "/etc/passwd", b""),
            make_tar_entry("a/evil_rel", b'2', "../../etc/passwd", b""),
            make_tar_entry("a/git_link", b'2', "../.git/config", b""),
            make_tar_entry("hard", b'1', "src/app.py", b""),
            make_tar_entry("fifo", b'6', "", b""),
            make_tar_entry("chardev", b'3', "", b""),
        ];
        for case in bad_cases {
            assert!(
                validate_tar_bytes(&finish_tar(case)).is_err(),
                "hostile tar entry must be rejected"
            );
        }
    }

    #[test]
    fn untrusted_tar_validator_blocks_pax_global_zero_smuggling_and_symlink_chains() {
        // 1. PAX global extended header ('g') attempting to override path on subsequent entry.
        let mut pax_global = Vec::new();
        let pax_payload = b"23 path=../../.bashrc\n";
        pax_global.extend(make_tar_entry("pax_global_header", b'g', "", pax_payload));
        pax_global.extend(make_tar_entry("benign.txt", b'0', "", b"pwned"));
        assert!(
            validate_tar_bytes(&finish_tar(pax_global)).is_err(),
            "PAX 'g' global header must be refused"
        );

        // 2. Single-zero-block EOF smuggling: 512 zero bytes followed by a malicious entry.
        let mut smuggled = Vec::new();
        smuggled.extend(make_tar_entry("ok.txt", b'0', "", b"hi"));
        smuggled.extend([0u8; 512]); // only ONE zero block!
        smuggled.extend(make_tar_entry("../../escaped.txt", b'0', "", b"pwned"));
        smuggled.extend([0u8; 1024]);
        assert!(
            validate_tar_bytes(&smuggled).is_err(),
            "single-zero-block smuggling must be refused"
        );

        // 3. Chained symlink workspace escape: `a/b -> ..`, then `a/b/c -> ../..`, then `a/b/c/pwned`.
        let mut sym_chain = Vec::new();
        sym_chain.extend(make_tar_entry("a/b", b'2', "..", b""));
        sym_chain.extend(make_tar_entry("a/b/c", b'2', "../..", b""));
        sym_chain.extend(make_tar_entry("a/b/c/pwned", b'0', "", b"escape"));
        assert!(
            validate_tar_bytes(&finish_tar(sym_chain)).is_err(),
            "symlink-ancestor write / chained symlink escape must be refused"
        );

        // 4. Symlink pointing to another symlink (regardless of entry order).
        let mut sym_to_sym = Vec::new();
        sym_to_sym.extend(make_tar_entry("a/first", b'2', "second", b""));
        sym_to_sym.extend(make_tar_entry("a/second", b'2', "..", b""));
        assert!(
            validate_tar_bytes(&finish_tar(sym_to_sym)).is_err(),
            "chained symlink targeting another symlink must be refused"
        );

        // 5. Malformed / non-UTF-8 PAX extended header ('x') must fail closed instead of ignoring.
        let mut bad_pax = Vec::new();
        bad_pax.extend(make_tar_entry("pax", b'x', "", b"9999 path=ok\n"));
        bad_pax.extend(make_tar_entry("ok.txt", b'0', "", b"x"));
        assert!(
            validate_tar_bytes(&finish_tar(bad_pax)).is_err(),
            "malformed PAX record must fail closed"
        );

        let mut non_utf8_pax = Vec::new();
        non_utf8_pax.extend(make_tar_entry("pax", b'x', "", b"14 path=\xff\xfe/a\n"));
        non_utf8_pax.extend(make_tar_entry("ok.txt", b'0', "", b"x"));
        assert!(
            validate_tar_bytes(&finish_tar(non_utf8_pax)).is_err(),
            "non-UTF-8 PAX record must fail closed"
        );

        // 6. Dangling PAX extended header at EOF must fail closed.
        let mut dangling_pax = Vec::new();
        dangling_pax.extend(make_tar_entry("pax", b'x', "", b"13 path=a.py\n"));
        assert!(
            validate_tar_bytes(&finish_tar(dangling_pax)).is_err(),
            "dangling PAX header must fail closed"
        );
    }

    #[test]
    fn delta_index_detects_added_modified_deleted_and_rejects_git() {
        let prev = parse_file_index("10 100 ./a.py\n20 100 ./b.py\n30 100 ./gone.py\n").unwrap();
        let curr = parse_file_index("10 100 ./a.py\n25 101 ./b.py\n5 102 ./new.py\n").unwrap();
        let (changed, deleted) = diff_file_index(&prev, &curr);
        assert_eq!(changed, vec!["b.py", "new.py"]);
        assert_eq!(deleted, vec!["gone.py"]);
        assert!(parse_file_index("10 100 ./.git/config\n").is_err());
        assert!(parse_file_index("10 100 ./../escape\n").is_err());
    }

    #[tokio::test]
    async fn refuses_unrestricted_network_unlisted_images_and_unconfigured_egress() {
        let r = OpenShellRunner::new(SandboxPolicy::default());
        let mut spec = TaskSpec::new(&["true"]);
        spec.network = true;
        assert!(r.run(&spec, Path::new("/tmp")).await.is_err());
        let mut spec = TaskSpec::new(&["true"]);
        spec.image = "evil/miner".into();
        assert!(r.run(&spec, Path::new("/tmp")).await.is_err());
        let mut spec = TaskSpec::new(&["true"]);
        spec.egress = vec!["anthropic".into()];
        assert!(r.run(&spec, Path::new("/tmp")).await.is_err());
    }

    #[test]
    fn warm_name_fits_19_chars_and_protects_live_owner_pids() {
        let wn = warm_name().unwrap();
        assert!(wn.starts_with(WARM_PREFIX));
        assert!(wn.len() <= 19, "warm_name {wn:?} exceeded 19 chars");
        assert!(warm_owner_alive(&wn), "own PID must be detected as alive");
        assert!(!warm_owner_alive("pbxw-deadbeef01"));
        assert!(!warm_owner_alive("pbxw-fffffff-a1b2c3"));
    }
}

/// Regression property tests for the bug bank (fix b1edc68): the untrusted-workspace tar
/// validator silently dropped trailing/smuggled entries, ignored malformed or global PAX
/// headers, and followed chained symlinks, so an archive could validate clean while a real
/// extractor wrote outside the workspace root. Properties (invariant, fail-closed):
///   * totality — arbitrary bytes never panic the validator, only `Ok`/`Err`;
///   * hostile archives — anything smuggling entries past validation (single-zero-block EOF,
///     trailing data, PAX global/dangling/malformed headers) or escaping the root (`..`,
///     absolute paths, `.git`, hardlinks, device nodes, symlink chains/ancestors) is ALWAYS
///     refused;
///   * soundness — every accepted archive yields only normalized in-root relative paths.
#[cfg(test)]
mod bugbank {
    use super::*;
    use proptest::prelude::*;

    fn bb_tar_entry(name: &str, kind: u8, linkname: &str, payload: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        let size_oct = format!("{:011o}\0", payload.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[156] = kind;
        let lb = linkname.as_bytes();
        hdr[157..157 + lb.len()].copy_from_slice(lb);
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let mut out = hdr.to_vec();
        out.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
        out
    }

    fn bb_finish_tar(mut data: Vec<u8>) -> Vec<u8> {
        data.extend(std::iter::repeat_n(0u8, 1024));
        data
    }

    /// A well-formed PAX extended-header payload carrying one `key=value` record.
    fn bb_pax_payload(key: &str, val: &str) -> Vec<u8> {
        let body = format!("{key}={val}\n");
        // The length field counts its own digits; two iterations always converge here.
        let mut len = body.len() + 2;
        len = body.len() + 1 + len.to_string().len();
        format!("{len} {body}").into_bytes()
    }

    fn bb_file(name: &str, payload: &[u8]) -> Vec<u8> {
        bb_tar_entry(name, b'0', "", payload)
    }

    /// Every hostile shape the fix learned to refuse. Each constructor returns a full archive.
    fn attack_archive(class: u8, junk: &[u8]) -> Vec<u8> {
        match class % 11 {
            0 => bb_finish_tar(bb_file("../escaped.txt", b"x")), // path escape above the root
            1 => bb_finish_tar(bb_file("a/../../b.txt", b"x")),  // escape from a nested dir
            2 => bb_finish_tar(bb_file(".git/config", b"x")),    // .git component
            3 => {
                // chained symlink escape: each link alone stays in-root, together they leave it
                let mut v = bb_tar_entry("a/b", b'2', "..", b"");
                v.extend(bb_tar_entry("a/b/c", b'2', "../..", b""));
                v.extend(bb_file("a/b/c/pwned", b"escape"));
                bb_finish_tar(v)
            }
            4 => {
                // write through a symlinked directory ancestor
                let mut v = bb_tar_entry("d", b'2', ".", b"");
                v.extend(bb_file("d/evil.txt", b"escape"));
                bb_finish_tar(v)
            }
            5 => {
                // symlink pointing at another symlink
                let mut v = bb_tar_entry("x/first", b'2', "second", b"");
                v.extend(bb_tar_entry("x/second", b'2', "..", b""));
                bb_finish_tar(v)
            }
            6 => {
                // PAX global header smuggling a path override, then a benign file
                let mut v = bb_tar_entry(
                    "pax_global_header",
                    b'g',
                    "",
                    &bb_pax_payload("path", "../../.bashrc"),
                );
                v.extend(bb_file("benign.txt", b"pwned"));
                bb_finish_tar(v)
            }
            7 => bb_finish_tar(bb_tar_entry(
                "pax",
                b'x',
                "",
                &bb_pax_payload("path", "a.py"),
            )), // dangling PAX header at EOF
            8 => {
                // one zero block only, then a smuggled escape the validator never sees
                let mut v = bb_file("ok.txt", b"hi");
                v.extend([0u8; 512]);
                v.extend(bb_file("../../escaped.txt", b"pwned"));
                v.extend([0u8; 1024]);
                v
            }
            9 => {
                // non-zero garbage after a proper double-zero EOF
                let mut v = bb_finish_tar(bb_file("ok.txt", b"hi"));
                v.extend_from_slice(junk);
                v
            }
            _ => {
                // malformed PAX record (length out of bounds) followed by a benign file
                let mut v = bb_tar_entry("pax", b'x', "", b"9999 path=ok\n");
                v.extend(bb_file("ok.txt", b"x"));
                bb_finish_tar(v)
            }
        }
    }

    prop_compose! {
        fn bb_name()(s in "[a-z][a-z0-9]{0,7}") -> String { s }
    }

    prop_compose! {
        /// A benign archive: plain dirs/files plus optionally one in-root symlink to a real file.
        fn bb_benign_archive()(dirs in proptest::collection::vec(bb_name(), 1..=3),
                               files in proptest::collection::vec(bb_name(), 1..=4),
                               with_link in any::<bool>(),
                               payload in proptest::collection::vec(any::<u8>(), 0..=32))
                              -> (Vec<u8>, usize) {
            let mut data = Vec::new();
            let mut n_entries = 0usize;
            for d in &dirs {
                data.extend(bb_tar_entry(d, b'5', "", b""));
                n_entries += 1;
            }
            let root = dirs[0].clone();
            let mut first_file = String::new();
            for (i, f) in files.iter().enumerate() {
                let rel = format!("{root}/{f}");
                if i == 0 {
                    first_file = rel.clone();
                }
                data.extend(bb_file(&rel, &payload));
                n_entries += 1;
            }
            if with_link {
                data.extend(bb_tar_entry("link", b'2', &first_file, b""));
                n_entries += 1;
            }
            (bb_finish_tar(data), n_entries)
        }
    }

    fn entry_is_clean(e: &str) -> bool {
        !e.is_empty()
            && !e.starts_with('/')
            && !e.contains(['\0', '\n', '\r', '\\'])
            && e.split('/')
                .all(|c| c != ".." && c != ".git" && !c.is_empty())
    }

    #[test]
    fn untrusted_tar_validation_is_total_and_fails_closed() {
        let cfg = ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        };

        // Totality: arbitrary bytes yield Ok or Err, never a panic (a panic fails this test).
        proptest!(cfg.clone(), |(bytes in proptest::collection::vec(any::<u8>(), 0..=4096))| {
            let _ = validate_tar_bytes(&bytes);
        });

        // Fail-closed: every hostile archive shape is refused.
        proptest!(cfg.clone(), |(x in (any::<u8>(), proptest::collection::vec(any::<u8>(), 1..=64)))| {
            let (class, junk) = x;
            let archive = attack_archive(class, &junk);
            prop_assert!(validate_tar_bytes(&archive).is_err(),
                "hostile archive class {} must be refused", class % 11);
        });

        // Soundness: accepted archives contain only clean in-root entries.
        proptest!(cfg, |(x in bb_benign_archive())| {
            let (archive, n_entries) = x;
            let entries = validate_tar_bytes(&archive)
                .expect("a benign well-formed archive must validate");
            prop_assert_eq!(entries.len(), n_entries, "every benign entry is kept");
            for e in entries {
                prop_assert!(entry_is_clean(&e), "accepted entry {:?} is not a clean relative path", e);
            }
        });
    }
}

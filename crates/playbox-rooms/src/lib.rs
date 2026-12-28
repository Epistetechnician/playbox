pub mod actions;
pub mod api;

use actions::{ApprovedRunner, Pantheon};
use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signer, SigningKey};
use playbox_net::{audit, identity_key, limits::AbuseLimits, shared_memory, EndpointId};
use playbox_net::{Host, HostConfig, Transport};
use playbox_runner::Runner;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, RwLock};

pub const MAX_HOURS: u64 = 720;
pub const MAX_MEMBERS: u32 = 64;
const MAX_NAME: usize = 80;
const RECORD: &str = "room.json";
const RECEIPTS_SHOWN: usize = 50;

pub struct Config {
    pub dir: PathBuf,
    pub transport: Transport,
    pub pantheon: Option<Pantheon>,
    pub max_open: usize,
    pub max_room_bytes: u64,
}

impl Config {
    #[must_use]
    pub fn new(dir: PathBuf, transport: Transport) -> Self {
        Self {
            dir,
            transport,
            pantheon: None,
            max_open: 32,
            max_room_bytes: 256 << 20,
        }
    }
}

#[derive(Debug)]
pub enum Refusal {
    Invalid(&'static str),
    NotFound,
    Exists,
    Closed,
    Full,
    NotReady,
    Failed(anyhow::Error),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid(why) => why,
            Self::NotFound => "no such room",
            Self::Exists => "the room already exists",
            Self::Closed => "the room is closed",
            Self::Full => "too many rooms are open",
            Self::NotReady => "the room is not ready yet",
            Self::Failed(_) => "the room service failed",
        })
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub canonical_payload: String,
    pub signature_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    id: String,
    name: String,
    members: u32,
    opened: u64,
    expires: u64,
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    root_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed: Option<Receipt>,
}

struct Room {
    record: Mutex<Record>,
    host: RwLock<Option<Host>>,
}

pub struct Rooms {
    config: Config,
    key: SigningKey,
    key_hex: String,
    rooms: RwLock<HashMap<String, Arc<Room>>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn hash_file(path: &Path) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    if path.exists() {
        std::io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("room-").is_some_and(|rest| {
        (12..=64).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn size_of(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => size_of(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))
}

fn save(dir: &Path, record: &Record) -> Result<()> {
    let next = dir.join(format!("{RECORD}.next"));
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&next)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    file.sync_all()?;
    fs::rename(&next, dir.join(RECORD))?;
    Ok(())
}

impl Rooms {
    pub fn open(config: Config) -> Result<Self> {
        private_dir(&config.dir)?;
        let secret = identity_key(&config.dir.join("receipts.key"))?;
        let key = SigningKey::from_bytes(&secret.to_bytes());
        let key_hex = hex(&key.verifying_key().to_bytes());
        let mut rooms = HashMap::new();
        for entry in fs::read_dir(&config.dir)? {
            let path = entry?.path();
            let file = path.join(RECORD);
            if !file.is_file() {
                continue;
            }
            let record: Record = serde_json::from_slice(&fs::read(&file)?)
                .with_context(|| format!("reading {}", file.display()))?;
            if path.file_name().and_then(|n| n.to_str()) != Some(record.id.as_str()) {
                bail!("{} belongs to another room", file.display());
            }
            let room = Room {
                record: Mutex::new(record.clone()),
                host: RwLock::new(None),
            };
            rooms.insert(record.id, Arc::new(room));
        }
        Ok(Self {
            config,
            key,
            key_hex,
            rooms: RwLock::new(rooms),
        })
    }

    #[must_use]
    pub fn key_hex(&self) -> &str {
        &self.key_hex
    }

    fn receipt(&self, action: &str, id: &str, facts: &[(&str, String)]) -> Receipt {
        let mut payload = format!("playbox.room.v1|action={action}|room={id}");
        for (name, value) in facts {
            payload += &format!("|{name}={value}");
        }
        payload += &format!("|epoch={}", now());
        let signature_hex = hex(&self.key.sign(payload.as_bytes()).to_bytes());
        Receipt {
            canonical_payload: payload,
            signature_hex,
        }
    }

    async fn find(&self, id: &str) -> Result<Arc<Room>, Refusal> {
        self.rooms
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or(Refusal::NotFound)
    }

    async fn all(&self) -> Vec<(String, Arc<Room>)> {
        self.rooms
            .read()
            .await
            .iter()
            .map(|(id, room)| (id.clone(), Arc::clone(room)))
            .collect()
    }

    pub async fn counts(&self) -> (usize, usize) {
        let (mut open, mut waiting) = (0, 0);
        for (_, room) in self.all().await {
            let record = room.record.lock().await.clone();
            if record.closed.is_some() || record.expires <= now() {
                continue;
            }
            open += 1;
            waiting += usize::from(room.host.try_read().is_ok_and(|h| h.is_none()));
        }
        (open, waiting)
    }

    async fn start(&self, record: &Record) -> Result<Host> {
        let dir = self.config.dir.join(&record.id);
        let mut config = HostConfig {
            abuse: AbuseLimits {
                max_members: record.members as usize,
                ..AbuseLimits::default()
            },
            grant_ttl: Some(Duration::from_secs(
                record.expires.saturating_sub(now()).max(60),
            )),
            goal: Some(record.name.clone()),
            memory: Some(shared_memory::local_memory(&record.id, false, Some(&dir))?),
            guest_pins_home: Some(dir.clone()),
            ..HostConfig::default()
        };
        if let Some(pantheon) = &self.config.pantheon {
            let (capability, policy) = actions::capability();
            let runner: Arc<dyn Runner> = Arc::new(ApprovedRunner {
                pantheon: pantheon.clone(),
                log: dir.join(actions::LOG),
            });
            config.runner = Some(runner);
            config.capabilities = vec![capability];
            config.capability_effects = policy;
        }
        Host::open(&dir, self.config.transport.clone(), config).await
    }

    pub async fn create(
        &self,
        id: &str,
        name: &str,
        hours: u64,
        members: u32,
    ) -> Result<Value, Refusal> {
        let name = name.trim();
        if !valid_id(id) {
            return Err(Refusal::Invalid("the room id is not valid"));
        }
        if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control)
        {
            return Err(Refusal::Invalid("a room name is 1 to 80 characters"));
        }
        if !(1..=MAX_HOURS).contains(&hours) {
            return Err(Refusal::Invalid("a room lasts 1 to 720 hours"));
        }
        if !(1..=MAX_MEMBERS).contains(&members) {
            return Err(Refusal::Invalid("a room holds 1 to 64 members"));
        }
        let opened = now();
        let mut record = Record {
            id: id.into(),
            name: name.into(),
            members,
            opened,
            expires: opened + hours * 3600,
            endpoint: String::new(),
            root_key: String::new(),
            closed: None,
        };
        let room = Arc::new(Room {
            record: Mutex::new(record.clone()),
            host: RwLock::new(None),
        });
        let mut slot = room.host.write().await;
        {
            let mut rooms = self.rooms.write().await;
            if rooms.contains_key(id) {
                return Err(Refusal::Exists);
            }
            let mut open = 0;
            for other in rooms.values() {
                open += usize::from(other.record.lock().await.closed.is_none());
            }
            if open >= self.config.max_open {
                return Err(Refusal::Full);
            }
            rooms.insert(id.into(), Arc::clone(&room));
        }
        let dir = self.config.dir.join(id);
        let started = async {
            private_dir(&dir)?;
            let host = self.start(&record).await?;
            record.endpoint = host.endpoint_id().to_string();
            record.root_key = hex(&host.root_public());
            save(&dir, &record)?;
            let link = host
                .create_link(Duration::from_secs(hours * 3600), members)?
                .encode();
            Ok::<_, anyhow::Error>((host, link))
        }
        .await;
        let (host, link) = match started {
            Ok(started) => started,
            Err(e) => {
                self.rooms.write().await.remove(id);
                let _ = fs::remove_dir_all(&dir);
                return Err(e.into());
            }
        };
        let _ = host.say(&self.welcome(&record.name), Some("playbox"));
        *room.record.lock().await = record.clone();
        *slot = Some(host);
        let receipt = self.receipt(
            "opened",
            id,
            &[
                ("name", hash(&record.name)),
                ("endpoint", record.endpoint.clone()),
                ("root", record.root_key.clone()),
                ("link", hash(&link)),
                ("members", members.to_string()),
                ("expires", record.expires.to_string()),
            ],
        );
        Ok(json!({
            "id": id,
            "endpoint": record.endpoint,
            "root_key": record.root_key,
            "expires": record.expires,
            "link": link,
            "receipt": receipt,
        }))
    }

    fn welcome(&self, name: &str) -> String {
        let run = if self.config.pantheon.is_some() {
            format!(
                " Run Python with the {} capability: pass the code as code_base64. Each run is approved by Pantheon and gets a signed receipt.",
                actions::CAPABILITY
            )
        } else {
            String::new()
        };
        format!("This room is \"{name}\". Members can talk and share memory here.{run}")
    }

    pub async fn show(&self, id: &str) -> Result<Value, Refusal> {
        let room = self.find(id).await?;
        let record = room.record.lock().await.clone();
        let host = room.host.read().await;
        let members: Vec<Value> = host.as_ref().map_or_else(Vec::new, |h| {
            let present = h.members();
            h.admissions()
                .into_iter()
                .filter(|(id, _)| present.contains(id))
                .map(|(id, a)| json!({ "id": id.to_string(), "joined": a.issued, "expires": a.expires }))
                .collect()
        });
        let log = fs::read_to_string(self.config.dir.join(id).join(actions::LOG));
        let mut actions: Vec<Value> = log
            .unwrap_or_default()
            .lines()
            .rev()
            .take(RECEIPTS_SHOWN)
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        actions.reverse();
        let state = match (&record.closed, &*host) {
            (Some(_), _) => "closed",
            (None, Some(_)) => "open",
            (None, None) => "starting",
        };
        Ok(json!({
            "id": record.id,
            "state": state,
            "opened": record.opened,
            "expires": record.expires,
            "endpoint": record.endpoint,
            "root_key": record.root_key,
            "members": members,
            "actions": actions,
            "closed": record.closed,
        }))
    }

    async fn ready(room: &Room) -> Result<tokio::sync::RwLockReadGuard<'_, Host>, Refusal> {
        let host = room.host.read().await;
        if room.record.lock().await.closed.is_some() {
            return Err(Refusal::Closed);
        }
        tokio::sync::RwLockReadGuard::try_map(host, Option::as_ref).map_err(|_| Refusal::NotReady)
    }

    pub async fn link(&self, id: &str, hours: u64, uses: u32) -> Result<Value, Refusal> {
        if !(1..=MAX_HOURS).contains(&hours) || !(1..=MAX_MEMBERS).contains(&uses) {
            return Err(Refusal::Invalid(
                "a link lasts 1 to 720 hours and admits 1 to 64",
            ));
        }
        let room = self.find(id).await?;
        let host = Self::ready(&room).await?;
        let left = room.record.lock().await.expires.saturating_sub(now());
        let lasts = left.min(hours * 3600);
        let link = host.create_link(Duration::from_secs(lasts), uses)?.encode();
        let receipt = self.receipt(
            "invited",
            id,
            &[
                ("link", hash(&link)),
                ("uses", uses.to_string()),
                ("expires", (now() + lasts).to_string()),
            ],
        );
        Ok(json!({ "link": link, "receipt": receipt }))
    }

    pub async fn remove_member(&self, id: &str, member: &str) -> Result<Value, Refusal> {
        let who: EndpointId = member
            .parse()
            .map_err(|_| Refusal::Invalid("the member id is not valid"))?;
        let room = self.find(id).await?;
        let host = Self::ready(&room).await?;
        if !host.revoke_member(&who) {
            return Err(Refusal::Invalid("no such member"));
        }
        let receipt = self.receipt("removed", id, &[("member", who.to_string())]);
        Ok(json!({ "receipt": receipt }))
    }

    pub async fn close(&self, id: &str, reason: &str) -> Result<Value, Refusal> {
        let room = self.find(id).await?;
        let mut slot = room.host.write().await;
        let mut record = room.record.lock().await.clone();
        if let Some(receipt) = &record.closed {
            return Ok(json!({ "receipt": receipt }));
        }
        if let Some(host) = slot.take() {
            host.shutdown().await?;
        }
        let dir = self.config.dir.join(id);
        let endpoint = record.endpoint.clone();
        let (history, feed) = tokio::task::spawn_blocking({
            let dir = dir.clone();
            move || {
                let key: EndpointId = endpoint.parse().context("the room's key")?;
                let history = audit::verify_with(&dir.join("audit.log"), Some(key.as_bytes()))?;
                Ok::<_, anyhow::Error>((history, hash_file(&dir.join("chat.jsonl"))?))
            }
        })
        .await
        .context("checking the history")??;
        let receipt = self.receipt(
            "closed",
            id,
            &[
                ("reason", reason.into()),
                ("history", history.head),
                ("entries", history.entries.to_string()),
                ("feed", feed),
            ],
        );
        record.closed = Some(receipt.clone());
        save(&dir, &record)?;
        *room.record.lock().await = record;
        Ok(json!({ "receipt": receipt }))
    }

    pub async fn tend(&self) {
        for (id, room) in self.all().await {
            let record = room.record.lock().await.clone();
            if record.closed.is_some() {
                continue;
            }
            let reason = if record.expires <= now() {
                Some("expired")
            } else if size_of(&self.config.dir.join(&id)) > self.config.max_room_bytes {
                Some("too_large")
            } else {
                None
            };
            if let Some(reason) = reason {
                if let Err(Refusal::Failed(e)) = self.close(&id, reason).await {
                    eprintln!("playbox-rooms: could not close {id}: {e:#}");
                }
                continue;
            }
            let mut slot = room.host.write().await;
            if slot.is_none() && room.record.lock().await.closed.is_none() {
                match self.start(&record).await {
                    Ok(host) => *slot = Some(host),
                    Err(e) => eprintln!("playbox-rooms: could not reopen {id}: {e:#}"),
                }
            }
        }
    }

    pub async fn stop(&self) {
        for (_, room) in self.all().await {
            if let Some(host) = room.host.write().await.take() {
                let _ = host.shutdown().await;
            }
        }
    }
}

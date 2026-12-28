use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signature, VerifyingKey};
use playbox_net::{audit, capabilities, join_link, new_secret_key, Client, Transport};
use playbox_rooms::{actions::Pantheon, api, Config, Rooms};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const TOKEN: &str = "room-service-test-token-0123456789abcdef";
const ID: &str = "room-0123456789abcdef";

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("playbox-rooms-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn config(dir: &Path) -> Config {
    Config::new(dir.to_path_buf(), Transport::Local)
}

async fn service(config: Config) -> (Arc<Rooms>, String) {
    let rooms = Arc::new(Rooms::open(config).unwrap());
    let url = serve(api::router(Arc::clone(&rooms), TOKEN.into())).await;
    (rooms, url)
}

async fn call(url: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let http = reqwest::Client::new();
    let request = match body {
        Some(body) => http.post(format!("{url}{path}")).json(&body),
        None => http.get(format!("{url}{path}")),
    };
    let response = request.bearer_auth(TOKEN).send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or_default())
}

fn new_room(id: &str) -> Value {
    json!({ "id": id, "name": "Test room", "hours": 2, "members": 2 })
}

async fn join(link: &str) -> anyhow::Result<Client> {
    join_link(link, new_secret_key().unwrap(), true).await
}

fn facts(receipt: &Value, key_hex: &str) -> BTreeMap<String, String> {
    let bytes = |s: &str| -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap())
            .collect()
    };
    let payload = receipt["canonical_payload"].as_str().unwrap();
    let signature: [u8; 64] = bytes(receipt["signature_hex"].as_str().unwrap())
        .try_into()
        .unwrap();
    let key: [u8; 32] = bytes(key_hex).try_into().unwrap();
    VerifyingKey::from_bytes(&key)
        .unwrap()
        .verify_strict(payload.as_bytes(), &Signature::from_bytes(&signature))
        .unwrap();
    payload
        .split('|')
        .skip(1)
        .map(|f| f.split_once('=').unwrap())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

type Seen = Arc<Mutex<Vec<(String, Value)>>>;

async fn fake_pantheon(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let auth = headers["authorization"].to_str().unwrap().to_string();
    seen.lock().unwrap().push((auth, body));
    Json(json!({
        "id": "act-1", "exit_code": 0, "timed_out": false, "stdout": "42\n", "stderr": "",
        "receipt": { "canonical_payload": "pantheon.action.v1|id=act-1" },
    }))
}

async fn run_code(client: &Client, code: &[u8], id: &str) -> capabilities::Outcome {
    let args = BTreeMap::from([("code_base64".to_string(), STANDARD.encode(code))]);
    client
        .call_capability_wait("python.run", args, id, Duration::from_secs(20))
        .await
        .unwrap()
        .outcome
        .unwrap()
}

#[tokio::test]
async fn a_room_opens_runs_survives_a_restart_and_closes_with_a_checkable_receipt() {
    let dir = Temp::new("full");
    let seen = Seen::default();
    let core = serve(
        Router::new()
            .route("/api/v1/actions", post(fake_pantheon))
            .with_state(Arc::clone(&seen)),
    )
    .await;
    let with_pantheon = || {
        let mut c = config(&dir.0);
        c.pantheon = Some(Pantheon::new(&core, "pantheon-key".into()).unwrap());
        c
    };
    let (rooms, url) = service(with_pantheon()).await;
    let key = rooms.key_hex().to_string();

    let (status, room) = call(&url, "/api/rooms", Some(new_room(ID))).await;
    assert_eq!(status, 201, "{room}");
    let link = room["link"].as_str().unwrap().to_string();
    let opened = facts(&room["receipt"], &key);
    assert_eq!(opened["action"], "opened");
    assert_eq!(
        opened["link"],
        blake3::hash(link.as_bytes()).to_hex().to_string()
    );
    assert_eq!(opened["root"], room["root_key"]);

    let a = join(&link).await.unwrap();
    let b = join(&link).await.unwrap();
    assert!(join(&link).await.is_err(), "the link admits two");
    a.say("the deploy finished", Some("agent-a")).await.unwrap();
    let feed = b.feed(0).await.unwrap();
    assert!(feed.items.iter().any(|i| i.text == "the deploy finished"));
    assert!(feed.items.iter().any(|i| i.text.contains("python.run")));

    let ran = run_code(&a, b"print(6 * 7)\n", "c1").await;
    assert_eq!((ran.exit_code, ran.stdout.as_str()), (Some(0), "42\n"));
    assert_eq!(ran.stderr, "pantheon: act-1\n");
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "Bearer pantheon-key");
    assert_eq!(sent[0].1["code"], "print(6 * 7)\n");
    let bad = run_code(&a, &[0xff, 0xfe], "c2").await;
    assert_eq!(bad.exit_code, None);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "bad code never leaves the room"
    );

    let (_, shown) = call(&url, &format!("/api/rooms/{ID}"), None).await;
    assert_eq!(shown["members"].as_array().unwrap().len(), 2);
    assert_eq!(shown["actions"][0]["id"], "act-1");
    assert!(!shown.to_string().contains(&link));

    let path = format!("/api/rooms/{ID}/members/{}/remove", b.id());
    let (status, removed) = call(&url, &path, Some(json!({}))).await;
    assert_eq!(status, 200, "{removed}");
    assert_eq!(
        facts(&removed["receipt"], &key)["member"],
        b.id().to_string()
    );
    assert!(b.say("still here?", None).await.is_err());

    a.close().await;
    b.close().await;
    rooms.stop().await;
    let (again, url) = service(with_pantheon()).await;
    assert_eq!(again.key_hex(), key);
    assert_eq!(again.counts().await, (1, 1));
    assert_eq!(call(&url, "/health", None).await.0, 503);
    again.tend().await;
    assert_eq!(call(&url, "/health", None).await.0, 200);

    let more = json!({ "hours": 1, "uses": 1 });
    let (status, invited) = call(&url, &format!("/api/rooms/{ID}/links"), Some(more)).await;
    assert_eq!(status, 200, "{invited}");
    let c = join(invited["link"].as_str().unwrap()).await.unwrap();
    let feed = c.feed(0).await.unwrap();
    assert!(feed.items.iter().any(|i| i.text == "the deploy finished"));

    let close = format!("/api/rooms/{ID}/close");
    let (status, closed) = call(&url, &close, Some(json!({}))).await;
    assert_eq!(status, 200, "{closed}");
    let end = facts(&closed["receipt"], &key);
    let history = audit::verify(&dir.0.join(ID).join("audit.log")).unwrap();
    assert_eq!(end["history"], history.head);
    assert_eq!(end["entries"], history.entries.to_string());
    assert_eq!(end["reason"], "asked");
    assert_eq!(history.host_key, opened["endpoint"]);
    assert_eq!(call(&url, &close, Some(json!({}))).await.1, closed);
    let more = json!({ "hours": 1, "uses": 1 });
    let (status, _) = call(&url, &format!("/api/rooms/{ID}/links"), Some(more)).await;
    assert_eq!(status, 409);
    assert_eq!(again.counts().await, (0, 0));
}

#[tokio::test]
async fn bad_requests_are_refused_and_rooms_are_limited() {
    let dir = Temp::new("limits");
    let mut c = config(&dir.0);
    c.max_open = 1;
    let (rooms, url) = service(c).await;
    let http = reqwest::Client::new();
    let anonymous = http.post(format!("{url}/api/rooms")).json(&new_room(ID));
    assert_eq!(anonymous.send().await.unwrap().status(), 401);
    let wrong = http
        .get(format!("{url}/api/rooms/{ID}"))
        .bearer_auth("wrong");
    assert_eq!(wrong.send().await.unwrap().status(), 401);
    for (field, value) in [
        ("id", json!("../../etc/passwd")),
        ("id", json!("room-short")),
        ("name", json!("")),
        ("name", json!("two\nlines")),
        ("hours", json!(0)),
        ("hours", json!(721)),
        ("members", json!(0)),
        ("members", json!(65)),
    ] {
        let mut room = new_room(ID);
        room[field] = value;
        assert_eq!(call(&url, "/api/rooms", Some(room)).await.0, 400, "{field}");
    }
    assert_eq!(call(&url, &format!("/api/rooms/{ID}"), None).await.0, 404);
    assert_eq!(call(&url, "/api/rooms", Some(new_room(ID))).await.0, 201);
    assert_eq!(call(&url, "/api/rooms", Some(new_room(ID))).await.0, 409);
    let other = "room-ffffffffffffffff";
    assert_eq!(call(&url, "/api/rooms", Some(new_room(other))).await.0, 429);
    rooms.stop().await;
}

#[tokio::test]
async fn expired_and_oversized_rooms_close_themselves() {
    let dir = Temp::new("expiry");
    let (rooms, url) = service(config(&dir.0)).await;
    assert_eq!(call(&url, "/api/rooms", Some(new_room(ID))).await.0, 201);
    rooms.stop().await;
    let file = dir.0.join(ID).join("room.json");
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["expires"] = json!(1);
    std::fs::write(&file, record.to_string()).unwrap();

    let mut small = config(&dir.0);
    small.max_room_bytes = 1;
    let (rooms, url) = service(small).await;
    let other = "room-ffffffffffffffff";
    assert_eq!(call(&url, "/api/rooms", Some(new_room(other))).await.0, 201);
    rooms.tend().await;
    for (id, reason) in [(ID, "expired"), (other, "too_large")] {
        let (_, shown) = call(&url, &format!("/api/rooms/{id}"), None).await;
        assert_eq!(shown["state"], "closed");
        assert_eq!(facts(&shown["closed"], rooms.key_hex())["reason"], reason);
    }
}

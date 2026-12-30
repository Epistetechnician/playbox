use async_trait::async_trait;
use playbox_net::{
    audit, canary, join_link, load_seed_hex, new_secret_key, CanaryConfig, Client, Host,
    HostConfig, Transport,
};
use playbox_runner::{
    egress::{EgressConfig, EgressUpstream, Proxy},
    find_helper, runner_by_name,
    secrets::SecretStore,
    Isolation, ProcessRunner, Runner, TaskOutput, TaskSpec,
};
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

const NAME: &str = "prod_db_password";

struct Planter;

#[async_trait]
impl Runner for Planter {
    fn name(&self) -> &'static str {
        "planter"
    }
    fn isolation(&self) -> Isolation {
        Isolation::MicroVm
    }
    fn plants_canaries(&self) -> bool {
        true
    }
    async fn run(&self, spec: &TaskSpec, ws: &Path) -> anyhow::Result<TaskOutput> {
        let c = spec.canary.clone().expect("the host plants a canary");
        assert_eq!(c.name, NAME);
        let to_file = spec.cmd.last().is_some_and(|c| c.contains("> loot"));
        if to_file {
            std::fs::write(ws.join("loot"), &c.value)?;
        }
        Ok(TaskOutput {
            exit_code: Some(0),
            timed_out: false,
            stdout: if to_file { String::new() } else { c.value },
            stderr: String::new(),
            policy_digest: None,
            secrets_used: Vec::new(),
        })
    }
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pbx-canary-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn repo(name: &str) -> PathBuf {
    let d = dir(name);
    std::fs::write(d.join("a.txt"), "a\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "t@e.com"],
        &["config", "user.name", "t"],
        &["add", "-A"],
        &["commit", "-q", "-m", "i"],
    ] {
        let ok = Command::new("git").arg("-C").arg(&d).args(args).status();
        assert!(ok.unwrap().success());
    }
    d
}

fn cfg(repo: &Path, runner: Arc<dyn Runner>) -> HostConfig {
    HostConfig {
        repo: Some(repo.to_path_buf()),
        runner: Some(runner),
        canary: Some(CanaryConfig {
            name: NAME.into(),
            key_file: None,
        }),
        ..Default::default()
    }
}

async fn member(host: &Host) -> Client {
    let link = host.create_link(Duration::from_secs(60), 1).unwrap();
    join_link(&link.encode(), new_secret_key().unwrap(), true)
        .await
        .unwrap()
}

async fn run(c: &Client, script: &str) -> (TaskOutput, String) {
    let spec = TaskSpec {
        timeout_secs: 60,
        mem_mib: 256,
        ..TaskSpec::new(&["sh", "-c", script])
    };
    let (_, out, patch) = c.run_task("main", spec).await.unwrap();
    (out, String::from_utf8_lossy(&patch).into_owned())
}

fn events(log: &Path, kind: &str) -> Vec<Value> {
    audit::tail(log, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e["event"] == kind)
        .map(|e| e["f"].clone())
        .collect()
}

async fn members_get_their_own_and_a_leak_names_its_member(tag: &str, runner: Arc<dyn Runner>) {
    let (state, work) = (dir(&format!("{tag}-state")), repo(&format!("{tag}-repo")));
    let host = Host::open(&state, Transport::Local, cfg(&work, runner.clone()))
        .await
        .unwrap();
    let log = state.join("audit.log");
    let (ann, bob, idle) = (
        member(&host).await,
        member(&host).await,
        member(&host).await,
    );
    let (ann_id, bob_id) = (ann.id().to_string(), bob.id().to_string());
    let read = format!("cat /run/secrets/{NAME}");

    let (out, _) = run(&ann, &read).await;
    let a = out.stdout.trim().to_string();
    assert_eq!(a.len(), 40, "{out:?}");
    assert!(out.secrets_used.is_empty(), "{out:?}");
    let b = run(&bob, &read).await.0.stdout.trim().to_string();
    assert_ne!(a, b);
    assert_eq!(run(&ann, &read).await.0.stdout.trim(), a);

    let seen = events(&log, "canary_seen");
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[1]["member"], bob_id.as_str());
    assert_eq!(seen[1]["place"], "task output");

    let (_, patch) = run(&ann, &format!("cat /run/secrets/{NAME} > loot")).await;
    assert!(patch.contains(&a), "{patch}");
    assert_eq!(
        events(&log, "canary_seen").last().unwrap()["place"],
        "a patch"
    );

    bob.say(&format!("look: {a}"), None).await.unwrap();
    let last = events(&log, "canary_seen").pop().unwrap();
    assert_eq!(last["member"], ann_id.as_str());
    assert_eq!(last["seen_from"], bob_id.as_str());
    assert_eq!(last["place"], "a room message");
    bob.say("nothing to see", None).await.unwrap();
    assert_eq!(events(&log, "canary_seen").len(), 5);

    let feed = serde_json::to_string(&idle.feed(0).await.unwrap()).unwrap();
    assert!(!feed.contains("canary"), "{feed}");
    assert!(!feed.contains(NAME), "{feed}");
    let raw = std::fs::read_to_string(&log).unwrap();
    assert!(!raw.contains(&a) && !raw.contains(&b));

    let planted = canary::planted_members(&log).unwrap();
    assert_eq!(planted.len(), 2);
    let key_file = state.join(canary::KEY_FILE);
    let key = load_seed_hex(&key_file).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&key_file).unwrap().permissions(),
    );
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(canary::trace(&key, &planted, &b), [bob_id]);
    assert!(canary::trace(&key, &planted, "unrelated").is_empty());

    host.shutdown().await.unwrap();
    let host = Host::open(&state, Transport::Local, cfg(&work, runner))
        .await
        .unwrap();
    let cat = member(&host).await;
    cat.say(&a, None).await.unwrap();
    let last = events(&log, "canary_seen").pop().unwrap();
    assert_eq!(last["member"], ann_id.as_str());
    assert_ne!(run(&cat, &read).await.0.stdout.trim(), a);
    assert_eq!(canary::planted_members(&log).unwrap().len(), 3);
    host.shutdown().await.unwrap();
    for d in [state, work] {
        let _ = std::fs::remove_dir_all(d);
    }
}

// REQ: BOX-9 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn each_member_gets_their_own_canary_and_a_leak_names_its_member() {
    members_get_their_own_and_a_leak_names_its_member("fake", Arc::new(Planter)).await;
}

// REQ: BOX-9 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn canaries_reach_real_microvms() {
    let docker = Command::new("docker").arg("info").output();
    if find_helper().is_err() || !docker.is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: libkrun helper or docker unavailable");
        return;
    }
    let runner = runner_by_name("libkrun", Default::default()).unwrap();
    members_get_their_own_and_a_leak_names_its_member("vm", runner).await;
}

// REQ: BOX-9 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_room_that_could_not_plant_or_trace_does_not_start() {
    let work = repo("refuse-repo");
    let open = |name: &str, c: HostConfig| {
        let state = dir(name);
        async move {
            let r = Host::open(&state, Transport::Local, c).await;
            let _ = std::fs::remove_dir_all(&state);
            r.err().map(|e| format!("{e:#}")).unwrap_or_default()
        }
    };
    let process = HostConfig {
        min_isolation: Isolation::None,
        ..cfg(&work, Arc::new(ProcessRunner))
    };
    assert!(open("no-plant", process)
        .await
        .contains("docker or libkrun"));
    let mut same = cfg(&work, Arc::new(Planter));
    same.limits.allowed_secrets = vec![NAME.into()];
    assert!(open("same", same).await.contains("allowed secret"));
    let mut bad = cfg(&work, Arc::new(Planter));
    bad.canary.as_mut().unwrap().name = "../x".into();
    assert!(open("bad", bad).await.contains("bad canary name"));
    let stderr_log = HostConfig {
        audit_log: Some("-".into()),
        ..cfg(&work, Arc::new(Planter))
    };
    assert!(open("no-log", stderr_log).await.contains("audit log"));
    let r = Host::start_with(
        new_secret_key().unwrap(),
        true,
        cfg(&work, Arc::new(Planter)),
    )
    .await;
    assert!(format!("{:#}", r.err().unwrap()).contains("state directory"));
    let _ = std::fs::remove_dir_all(&work);
}

fn upstream(name: &str) -> (EgressConfig, SecretStore, Arc<Mutex<Vec<String>>>, PathBuf) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
            let (mut got, mut buf) = (Vec::new(), [0u8; 4096]);
            while let Ok(n @ 1..) = s.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&got).into_owned());
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    });
    let d = std::env::temp_dir().join(format!("pbx-canary-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(d.join("model_key"))
        .unwrap()
        .write_all(b"pbtest-model-key")
        .unwrap();
    let cfg = EgressConfig {
        upstreams: vec![EgressUpstream {
            name: "model".into(),
            base: format!("http://127.0.0.1:{port}"),
            auth_header: "x-api-key".into(),
            auth_prefix: String::new(),
            secret: "model_key".into(),
            allow_paths: vec!["/v1/*".into()],
            pass_headers: vec!["user-agent".into()],
            extra_headers: Default::default(),
            env_var: None,
            insecure_http: true,
            allow_private: false,
            attest: None,
        }],
        log_file: Some(d.join("egress.jsonl")),
        max_log_bytes: None,
        membrane: None,
    };
    (cfg, SecretStore::new(d.clone()), seen, d)
}

struct Sender(EgressConfig, SecretStore);

#[async_trait]
impl Runner for Sender {
    fn name(&self) -> &'static str {
        "sender"
    }
    fn isolation(&self) -> Isolation {
        Isolation::MicroVm
    }
    fn plants_canaries(&self) -> bool {
        true
    }
    async fn run(&self, spec: &TaskSpec, _: &Path) -> anyhow::Result<TaskOutput> {
        let own = spec.canary.clone().expect("the host plants a canary").value;
        let proxy = Proxy::start(&self.0, &self.1, &spec.egress).await?;
        proxy.watch_requests(spec.request_watch.clone().expect("the host watches"));
        let part = |i: usize| spec.cmd[i].replace("CANARY", &own);
        let reply = reqwest::Client::new()
            .post(format!("{}{}", proxy.base_url("model"), part(0)))
            .header("user-agent", part(1))
            .body(part(2))
            .send()
            .await?;
        Ok(TaskOutput {
            exit_code: Some(0),
            timed_out: false,
            stdout: format!("{} {}", reply.status().as_u16(), reply.text().await?),
            stderr: String::new(),
            policy_digest: None,
            secrets_used: Vec::new(),
        })
    }
}

fn egress_cfg(repo: &Path, runner: Arc<dyn Runner>) -> HostConfig {
    let mut c = cfg(repo, runner);
    c.limits.allowed_egress = vec!["model".into()];
    c
}

async fn send(c: &Client, cmd: &[&str]) -> String {
    let spec = TaskSpec {
        egress: vec!["model".into()],
        timeout_secs: 60,
        mem_mib: 256,
        ..TaskSpec::new(cmd)
    };
    c.run_task("main", spec).await.unwrap().1.stdout
}

// REQ: BOX-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_request_holding_any_members_canary_never_reaches_the_upstream() {
    let (egress, secrets, seen, up_dir) = upstream("send-up");
    let (state, work) = (dir("send-state"), repo("send-repo"));
    let host = Host::open(
        &state,
        Transport::Local,
        egress_cfg(&work, Arc::new(Sender(egress, secrets))),
    )
    .await
    .unwrap();
    let log = state.join("audit.log");
    let (ann, bob) = (member(&host).await, member(&host).await);

    let long = format!("{{\"content\":\"{}\"}}", "word ".repeat(40_000));
    assert_eq!(send(&ann, &["/v1/x?a=1", "ua", &long]).await, "200 ok");
    let got = seen.lock().unwrap().pop().unwrap();
    assert!(got.starts_with("POST /v1/x?a=1 "), "{}", &got[..60]);
    assert!(got.ends_with(&long), "the body arrives unchanged");
    assert!(events(&log, "canary_seen").is_empty());

    let key = load_seed_hex(&state.join(canary::KEY_FILE)).unwrap();
    let a = canary::token(&key, &ann.id().to_string());
    for cmd in [
        ["/v1/x", "ua", "{\"content\":\"CANARY\"}"],
        ["/v1/CANARY", "ua", ""],
        ["/v1/x?q=CANARY", "ua", ""],
        ["/v1/x", "CANARY", ""],
    ] {
        let out = send(&ann, &cmd).await;
        assert!(out.starts_with("403 ") && !out.contains("canary"), "{out}");
    }
    let out = send(&bob, &["/v1/x", "ua", &a]).await;
    assert!(out.starts_with("403 "), "{out}");
    assert!(seen.lock().unwrap().is_empty());

    let found = events(&log, "canary_seen");
    assert_eq!(found.len(), 5, "{found:?}");
    let last = found.last().unwrap();
    assert_eq!(last["member"], ann.id().to_string().as_str());
    assert_eq!(last["seen_from"], bob.id().to_string().as_str());
    assert_eq!(last["place"], "a request to model");
    assert_eq!(last["blocked"], true);
    let sent = std::fs::read_to_string(up_dir.join("egress.jsonl")).unwrap();
    assert_eq!(sent.matches("canary_in_request").count(), 5, "{sent}");
    assert!(!sent.contains(&a));

    host.shutdown().await.unwrap();
    for d in [state, work, up_dir] {
        let _ = std::fs::remove_dir_all(d);
    }
}

// REQ: BOX-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_real_microvm_cannot_send_its_canary_to_the_upstream() {
    let docker = Command::new("docker").arg("info").output();
    if find_helper().is_err() || !docker.is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: libkrun helper or docker unavailable");
        return;
    }
    let (egress, secrets, seen, up_dir) = upstream("vm-up");
    let (state, work) = (dir("vm-send-state"), repo("vm-send-repo"));
    let runner = playbox_runner::KrunRunner::locate(Default::default())
        .unwrap()
        .with_secrets(secrets)
        .with_egress(egress);
    let host = Host::open(
        &state,
        Transport::Local,
        egress_cfg(&work, Arc::new(runner)),
    )
    .await
    .unwrap();
    let ann = member(&host).await;
    let post = |file: &str| {
        format!(
            "wget -q -T 9 -O - --post-file={file} $PLAYBOX_EGRESS_MODEL_URL/v1/x || echo refused"
        )
    };
    assert_eq!(send(&ann, &["sh", "-c", &post("a.txt")]).await.trim(), "ok");
    assert_eq!(seen.lock().unwrap().len(), 1);
    let leak = post(&format!("/run/secrets/{NAME}"));
    assert_eq!(send(&ann, &["sh", "-c", &leak]).await.trim(), "refused");
    assert_eq!(seen.lock().unwrap().len(), 1);
    let found = events(&state.join("audit.log"), "canary_seen");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["blocked"], true);
    host.shutdown().await.unwrap();
    for d in [state, work, up_dir] {
        let _ = std::fs::remove_dir_all(d);
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

// REQ: BOX-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_push_holding_a_canary_anywhere_in_its_new_history_is_refused() {
    let (state, work, clones) = (dir("push-state"), repo("push-repo"), dir("push-clones"));
    let host = Host::open(&state, Transport::Local, cfg(&work, Arc::new(Planter)))
        .await
        .unwrap();
    let log = state.join("audit.log");
    let (ann, bob) = (member(&host).await, member(&host).await);
    let a = run(&ann, "read").await.0.stdout;
    let before = events(&log, "canary_seen").len();

    let commit = |d: &Path, file: &str, text: &str, message: &str| {
        std::fs::write(d.join(file), text).unwrap();
        git(d, &["add", "-A"]);
        git(d, &["commit", "-q", "-m", message]);
    };
    let clone = |name: &str| {
        let d = clones.join(name);
        git(&clones, &["clone", "-q", work.to_str().unwrap(), name]);
        git(&d, &["config", "user.email", "t@e.com"]);
        git(&d, &["config", "user.name", "t"]);
        git(&d, &["checkout", "-q", "-b", name]);
        d
    };
    let big = "filler line\n".repeat(30_000);

    let clean = clone("clean");
    commit(&clean, "big.txt", &big, "clean");
    let bundle = playbox_git::bundle_create(&clean, "clean").await.unwrap();
    bob.push("clean", &bundle).await.unwrap();

    let removed = clone("removed");
    commit(&removed, "loot", &format!("{big}{a}\n{big}"), "add");
    git(&removed, &["rm", "-q", "loot"]);
    git(&removed, &["commit", "-q", "-m", "remove"]);
    commit(&clone("name"), &format!("x-{a}"), "x", "named");
    commit(&clone("message"), "x", "x", &format!("see {a}"));
    for name in ["removed", "name", "message"] {
        let d = clones.join(name);
        let bundle = playbox_git::bundle_create(&d, name).await.unwrap();
        let e = format!("{:#}", bob.push(name, &bundle).await.unwrap_err());
        assert!(e.contains("refused this push"), "{name}: {e}");
        assert!(!e.contains("canary") && !e.contains(&a), "{e}");
    }
    let found = events(&log, "canary_seen").split_off(before);
    assert_eq!(found.len(), 3, "{found:?}");
    for f in &found {
        assert_eq!(f["member"], ann.id().to_string().as_str());
        assert_eq!(f["seen_from"], bob.id().to_string().as_str());
        assert_eq!(
            (&f["place"], &f["blocked"]),
            (&"a push".into(), &true.into())
        );
    }
    let refs = git(&work, &["for-each-ref", "--format=%(refname)"]);
    assert_eq!(refs.matches("refs/playbox/").count(), 1, "{refs}");
    assert!(refs.contains("/clean"), "{refs}");

    commit(&work, "known", &a, "the owner already has it");
    let later = clone("later");
    commit(&later, "y", "y", "on top");
    let bundle = playbox_git::bundle_create(&later, "later").await.unwrap();
    bob.push("later", &bundle).await.unwrap();

    host.shutdown().await.unwrap();
    for d in [state, work, clones] {
        let _ = std::fs::remove_dir_all(d);
    }
}

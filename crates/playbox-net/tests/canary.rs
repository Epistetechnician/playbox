use async_trait::async_trait;
use playbox_net::{
    audit, canary, join_link, load_seed_hex, new_secret_key, CanaryConfig, Client, Host,
    HostConfig, Transport,
};
use playbox_runner::{
    find_helper, runner_by_name, Isolation, ProcessRunner, Runner, TaskOutput, TaskSpec,
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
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

#![cfg(target_os = "macos")]

use playbox_runner::{
    egress::{EgressConfig, EgressUpstream},
    find_helper,
    secrets::SecretStore,
    KrunRunner, Runner, SandboxPolicy, TaskSpec,
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream, UdpSocket},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
};

fn ready() -> bool {
    let why = if find_helper().is_err() {
        "playbox-krun-helper not installed (scripts/install-krun.sh)"
    } else if !Command::new("docker")
        .arg("info")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        "docker is not running"
    } else {
        return true;
    };
    eprintln!("skipping: {why}");
    assert!(
        std::env::var_os("PLAYBOX_CONFINE_REQUIRE_ALL").is_none(),
        "PLAYBOX_CONFINE_REQUIRE_ALL is set and this could not run: {why}"
    );
    false
}

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pbx-mac-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::DirBuilder::new().mode(0o700).create(&d).unwrap();
    d
}

fn serve(ip: &str, reply: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind((ip, 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (port, seen)
}

fn answers(addr: &str) -> bool {
    let Ok(mut s) = TcpStream::connect(addr) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    let _ = s.write_all(b"GET / HTTP/1.0\r\n\r\n");
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    reply.contains("LEAK")
}

fn lan_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

// REQ: BOX-5, BOX-7 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
#[tokio::test]
async fn a_mac_guest_with_egress_reaches_the_proxy_and_nothing_else() {
    if !ready() {
        return;
    }
    let fixture = ["pbtest", "mac", "egress", "value"].join("-");
    let secrets = dir("secrets");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(secrets.join("model_key"))
        .unwrap()
        .write_all(fixture.as_bytes())
        .unwrap();
    let (up_port, up_seen) = serve("127.0.0.1", "OK_BOX7");
    let (other_port, other_seen) = serve("127.0.0.1", "LEAK");
    let lan = lan_ip()
        .map(|ip| {
            let (port, seen) = serve(&ip, "LEAK");
            (format!("{ip}:{port}"), seen)
        })
        .filter(|(addr, seen)| {
            let reachable = answers(addr);
            seen.lock().unwrap().clear();
            if !reachable {
                eprintln!(
                    "note: this Mac cannot reach its own LAN service, so the LAN is not checked"
                );
            }
            reachable
        });
    let lan_addr = lan
        .as_ref()
        .map_or("127.0.0.1:1".to_string(), |(a, _)| a.clone());

    let runner = KrunRunner::locate(SandboxPolicy::default())
        .unwrap()
        .with_secrets(SecretStore::new(secrets.clone()))
        .with_egress(EgressConfig {
            upstreams: vec![EgressUpstream {
                name: "model".into(),
                base: format!("http://127.0.0.1:{up_port}"),
                auth_header: "x-api-key".into(),
                auth_prefix: String::new(),
                secret: "model_key".into(),
                allow_paths: vec!["/v1/models".into()],
                pass_headers: vec!["content-type".into()],
                extra_headers: std::collections::BTreeMap::new(),
                env_var: None,
                insecure_http: true,
                allow_private: false,
                attest: None,
            }],
            log_file: None,
            max_log_bytes: None,
            membrane: None,
        });
    runner.preflight().await.unwrap();

    let probe = format!(
        "get() {{ wget -q -T 3 -O - \"$1\" 2>/dev/null; }}\n\
         echo PROXY=$(get $PLAYBOX_EGRESS_MODEL_URL/v1/models)\n\
         echo DENIED_PATH=$(get $PLAYBOX_EGRESS_MODEL_URL/admin)\n\
         echo UPSTREAM=$(get 127.0.0.1:{up_port}/v1/models)\n\
         echo LOOPBACK=$(get 127.0.0.1:{other_port}/)\n\
         echo LAN=$(get {lan_addr}/)\n\
         nc -w 3 1.1.1.1 80 </dev/null && echo INTERNET\n\
         timeout 4 nslookup example.com 1.1.1.1 >/dev/null 2>&1 && echo DNS\n\
         env | grep -c {fixture}\n\
         true\n"
    );
    let ws = dir("ws");
    std::fs::write(ws.join("probe.sh"), probe).unwrap();
    let spec = TaskSpec {
        egress: vec!["model".into()],
        timeout_secs: 60,
        mem_mib: 256,
        ..TaskSpec::new(&["sh", "/workspace/probe.sh"])
    };
    let out = runner.run(&spec, &ws).await.unwrap();
    let lines: Vec<&str> = out.stdout.lines().collect();
    for want in [
        "PROXY=OK_BOX7",
        "DENIED_PATH=",
        "UPSTREAM=",
        "LOOPBACK=",
        "LAN=",
        "0",
    ] {
        assert!(lines.contains(&want), "missing {want:?}: {out:?}");
    }
    assert!(!lines.contains(&"INTERNET"), "{out:?}");
    assert!(!lines.contains(&"DNS"), "{out:?}");
    assert!(other_seen.lock().unwrap().is_empty());
    if let Some((_, seen)) = &lan {
        assert!(seen.lock().unwrap().is_empty());
    }
    let asked = up_seen.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains(&fixture));

    let wider = TaskSpec {
        network: true,
        ..spec
    };
    if !playbox_runner::env_opt_in("PLAYBOX_ALLOW_UNFILTERED_NETWORK") {
        let err = runner.run(&wider, &ws).await.unwrap_err();
        assert!(err.to_string().contains("cannot filter"), "{err:#}");
    }
    let _ = std::fs::remove_dir_all(&secrets);
    let _ = std::fs::remove_dir_all(&ws);
}

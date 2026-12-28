use anyhow::Result;
use playbox_net::audit::Audit;
use playbox_net::capabilities::{Book, Capability, EffectPolicy, Engine, State};
use playbox_runner::{Isolation, Limits, Quota, Runner, TaskOutput, TaskSpec};
use std::{collections::BTreeMap, future::Future, path::Path, pin::Pin, sync::Arc, time::Instant};

struct Noop;

impl Runner for Noop {
    fn name(&self) -> &'static str {
        "noop"
    }

    fn isolation(&self) -> Isolation {
        Isolation::Container
    }

    fn run<'a, 'b, 'c, 'f>(
        &'a self,
        _: &'b TaskSpec,
        _: &'c Path,
    ) -> Pin<Box<dyn Future<Output = Result<TaskOutput>> + Send + 'f>>
    where
        'a: 'f,
        'b: 'f,
        'c: 'f,
        Self: 'f,
    {
        Box::pin(async {
            Ok(TaskOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                policy_digest: None,
                secrets_used: vec![],
            })
        })
    }
}

fn book() -> Result<Book> {
    let cap: Capability = serde_json::from_str(
        r#"{"name": "status", "argv": ["true", "{x}"], "params": {"x": {}}}"#,
    )?;
    let policy = EffectPolicy {
        read_only: ["status".to_string()].into(),
        ..Default::default()
    };
    Book::with_policy(vec![cap], &policy, None)
}

fn median(mut ns: Vec<u128>) -> f64 {
    ns.sort_unstable();
    ns[ns.len() / 2] as f64 / 1000.0
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = BTreeMap::from([("x".to_string(), "value".to_string())]);
    let b = book()?;
    let mut submit = Vec::new();
    for i in 0..20_000 {
        let (a, id) = (args.clone(), format!("c{i}"));
        let t = Instant::now();
        b.submit("member", "status", a, &id)?;
        submit.push(t.elapsed().as_nanos());
        b.finish("member", &id, Some(0), false, "", "");
    }

    let dir = std::env::temp_dir().join(format!("playbox-cap-overhead-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let audit = Audit::open(
        &dir.join("audit.log"),
        ed25519_dalek::SigningKey::from_bytes(&[7; 32]),
    )?;
    let engine = Arc::new(Engine::new(
        book()?,
        Some(Arc::new(Noop)),
        Arc::new(audit),
        Quota::default(),
        Limits::default(),
    ));
    let mut whole = Vec::new();
    for i in 0..3_000 {
        let id = format!("c{i}");
        let t = Instant::now();
        engine.submit("member", "status", args.clone(), &id)?;
        while engine
            .book
            .view("member", &id)
            .is_none_or(|c| c.state != State::Done)
        {
            tokio::task::yield_now().await;
        }
        whole.push(t.elapsed().as_nanos());
    }
    std::fs::remove_dir_all(&dir)?;
    println!(
        "submit_us={:.3} call_us={:.1}",
        median(submit),
        median(whole)
    );
    Ok(())
}

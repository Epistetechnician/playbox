use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use playbox_net::capabilities::{Capability, EffectPolicy, ParamRule};
use playbox_runner::{Isolation, Runner, TaskOutput, TaskSpec};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

pub const CAPABILITY: &str = "python.run";
pub const LOG: &str = "actions.jsonl";
const PROGRAM: [&str; 2] = ["pantheon-action", CAPABILITY];
const MAX_CODE_BASE64: usize = 32 * 1024;
const LIMIT: Duration = Duration::from_secs(50);

#[derive(Clone)]
pub struct Pantheon {
    url: reqwest::Url,
    key: String,
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct Answer {
    id: String,
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
    receipt: Value,
}

impl Pantheon {
    pub fn new(base: &str, key: String) -> Result<Self> {
        let url = reqwest::Url::parse(base)
            .and_then(|u| u.join("/api/v1/actions"))
            .context("PANTHEON_URL")?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(LIMIT)
            .build()?;
        Ok(Self { url, key, client })
    }

    async fn run(&self, code: &str) -> Result<Answer> {
        let response = self
            .client
            .post(self.url.clone())
            .bearer_auth(&self.key)
            .json(&json!({ "action": CAPABILITY, "code": code }))
            .send()
            .await
            .map_err(|_| anyhow!("Pantheon did not answer"))?;
        let status = response.status();
        if !status.is_success() {
            let body: Value = response.json().await.unwrap_or_default();
            let why = body["error"].as_str().unwrap_or("no reason given");
            bail!("Pantheon refused ({}): {why}", status.as_u16());
        }
        response
            .json()
            .await
            .map_err(|_| anyhow!("Pantheon's answer could not be read"))
    }
}

pub(crate) struct ApprovedRunner {
    pub(crate) pantheon: Pantheon,
    pub(crate) log: PathBuf,
}

fn code_of(spec: &TaskSpec) -> Result<String> {
    let [program, name, code] = spec.cmd.as_slice() else {
        bail!("this room only runs {CAPABILITY}");
    };
    if [program.as_str(), name.as_str()] != PROGRAM {
        bail!("this room only runs {CAPABILITY}");
    }
    let bytes = STANDARD.decode(code).context("code_base64 is not base64")?;
    String::from_utf8(bytes).context("the code is not UTF-8 text")
}

#[async_trait]
impl Runner for ApprovedRunner {
    fn name(&self) -> &'static str {
        "pantheon"
    }

    fn isolation(&self) -> Isolation {
        Isolation::Container
    }

    async fn run(&self, spec: &TaskSpec, workspace: &Path) -> Result<TaskOutput> {
        let code = code_of(spec)?;
        if std::fs::read_dir(workspace)?.next().is_some() {
            bail!("this room cannot run code on files");
        }
        let answer = self.pantheon.run(&code).await?;
        let line = json!({ "id": answer.id, "receipt": answer.receipt });
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.log)
            .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()))
            .context("could not keep the receipt")?;
        let gap = if answer.stderr.is_empty() || answer.stderr.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        Ok(TaskOutput {
            exit_code: answer.exit_code,
            timed_out: answer.timed_out,
            stdout: answer.stdout,
            stderr: format!("{}{gap}pantheon: {}\n", answer.stderr, answer.id),
            policy_digest: None,
            secrets_used: Vec::new(),
        })
    }
}

pub(crate) fn capability() -> (Capability, EffectPolicy) {
    let code = ParamRule {
        allowed: None,
        max_len: Some(MAX_CODE_BASE64),
    };
    let capability = Capability {
        name: CAPABILITY.into(),
        argv: vec![PROGRAM[0].into(), PROGRAM[1].into(), "{code_base64}".into()],
        params: BTreeMap::from([("code_base64".into(), code)]),
        approval: false,
        image: None,
        timeout_secs: Some(60),
        mem_mib: None,
        mount_repo: false,
        effect: None,
    };
    let policy = EffectPolicy {
        read_only: BTreeSet::from([CAPABILITY.into()]),
        unattended: BTreeSet::new(),
    };
    (capability, policy)
}

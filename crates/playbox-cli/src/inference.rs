//! `playbox inference`: inspect an attested model API, live or from saved evidence. Guide: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md

use crate::cli::InferenceCmd;
use anyhow::{anyhow, bail, Context, Result};
use playbox_attest::http::{NetHttp, SystemClock};
use playbox_attest::{Attested, Error, Policy, Recording};
use playbox_runner::egress::{EgressConfig, EgressUpstream};
use std::io::Write;
use std::path::Path;

pub fn run(cmd: InferenceCmd) -> Result<()> {
    match cmd {
        InferenceCmd::Check {
            egress,
            upstream,
            save,
            json,
        } => check(&egress, upstream.as_deref(), save.as_deref(), json),
        InferenceCmd::Verify {
            evidence,
            egress,
            upstream,
            json,
        } => verify(&evidence, egress.as_deref(), upstream.as_deref(), json),
    }
}

fn pick(file: &str, name: Option<&str>) -> Result<EgressUpstream> {
    let cfg = EgressConfig::load(Path::new(file))?;
    let mut found = cfg
        .upstreams
        .into_iter()
        .filter(|u| u.attest.is_some() && name.is_none_or(|n| n == u.name));
    match (found.next(), found.next()) {
        (Some(u), None) => Ok(u),
        (None, _) => bail!("{file} has no such upstream with `attest`"),
        (Some(_), Some(_)) => bail!("{file} has several upstreams with `attest`; name one"),
    }
}

fn check(egress: &str, name: Option<&str>, save: Option<&str>, json: bool) -> Result<()> {
    let u = pick(egress, name)?;
    let s = u.attest.as_ref().context("no attest")?.settings(&u, None)?;
    let (seen, recording) = std::thread::spawn(move || -> Result<_> {
        let rt = tokio::runtime::Runtime::new()?;
        let http = NetHttp::new(rt.handle().clone()).map_err(anyhow::Error::msg)?;
        Ok(playbox_attest::attest(
            &http,
            &SystemClock,
            &s.base_url,
            &s.models,
            &s.policy,
        )?)
    })
    .join()
    .map_err(|_| anyhow!("the attestation check crashed"))??;
    if let Some(f) = save {
        std::fs::File::create_new(f)
            .with_context(|| format!("creating {f}"))?
            .write_all(&serde_json::to_vec(&recording)?)?;
    }
    show(&seen, &recording, json)?;
    require(seen)
}

fn verify(file: &str, egress: Option<&str>, name: Option<&str>, json: bool) -> Result<()> {
    let raw = std::fs::read(file).with_context(|| format!("reading {file}"))?;
    let recording: Recording =
        serde_json::from_slice(&raw).with_context(|| format!("{file} is not saved evidence"))?;
    let Some(egress) = egress else {
        let any = Policy {
            allow_tcb_out_of_date: true,
            ..Policy::default()
        };
        return show(&recording.verify(&any)?, &recording, json);
    };
    let u = pick(egress, name)?;
    let s = u.attest.as_ref().context("no attest")?.settings(&u, None)?;
    if s.base_url != recording.base_url {
        bail!(
            "the evidence is for {}, not {}",
            recording.base_url,
            s.base_url
        );
    }
    let seen = recording.verify(&s.policy)?;
    show(&seen, &recording, json)?;
    require(seen)
}

fn show(seen: &Attested, r: &Recording, json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "base_url": r.base_url,
                "recorded_at": r.recorded_at,
                "entries": seen.entries,
            }))?
        );
        return Ok(());
    }
    let when = chrono::DateTime::from_timestamp(i64::try_from(r.recorded_at)?, 0)
        .ok_or_else(|| anyhow!("the evidence has no valid time"))?;
    println!("{} at {}", r.base_url, when.format("%Y-%m-%d %H:%M:%S UTC"));
    for e in &seen.entries {
        println!(
            "\n{} for {}{}",
            e.build.role.as_str(),
            e.model,
            if e.is_trusted { " (trusted)" } else { "" }
        );
        println!("  software  {}", e.build.compose);
        println!("  system    {}", e.build.os);
        println!("  hardware  {}, {} GPU(s)", e.status, e.gpus);
        println!("  signs as  {}", e.signing_key);
    }
    Ok(())
}

fn require(seen: Attested) -> Result<()> {
    match seen.require_trusted() {
        Ok(_) => Ok(()),
        Err(Error::Untrusted(builds)) => {
            eprintln!(
                "\nGenuine hardware, but these builds are not in `trust`. Add one only if you have reason to trust it:"
            );
            for b in &builds {
                eprintln!("{}", serde_json::to_string(b)?);
            }
            bail!("{} build(s) not trusted", builds.len())
        }
        Err(e) => Err(e.into()),
    }
}

use anyhow::{bail, Context, Result};
use playbox_net::Transport;
use playbox_rooms::{actions::Pantheon, api, Config, Rooms};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[tokio::main]
async fn main() -> Result<()> {
    let addr: SocketAddr = var("PLAYBOX_ROOMS_ADDR")
        .unwrap_or_else(|| "127.0.0.1:7430".into())
        .parse()
        .context("PLAYBOX_ROOMS_ADDR")?;
    if !addr.ip().is_loopback() {
        bail!("PLAYBOX_ROOMS_ADDR must be a loopback address");
    }
    let token = var("PLAYBOX_ROOMS_TOKEN").context("PLAYBOX_ROOMS_TOKEN is not set")?;
    if token.len() < 32 {
        bail!("PLAYBOX_ROOMS_TOKEN must be at least 32 characters");
    }
    let dir = PathBuf::from(var("PLAYBOX_ROOMS_DIR").context("PLAYBOX_ROOMS_DIR is not set")?);
    let pantheon = match (var("PANTHEON_URL"), var("PANTHEON_KEY")) {
        (Some(url), Some(key)) => Some(Pantheon::new(&url, key)?),
        (None, None) => None,
        _ => bail!("set both PANTHEON_URL and PANTHEON_KEY, or neither"),
    };
    let runs_actions = pantheon.is_some();
    let mut config = Config::new(dir, Transport::from_env()?);
    config.pantheon = pantheon;
    if let Some(n) = var("PLAYBOX_ROOMS_MAX_OPEN") {
        config.max_open = n.parse().context("PLAYBOX_ROOMS_MAX_OPEN")?;
    }
    let rooms = Arc::new(Rooms::open(config)?);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!(
        "playbox-rooms: listening on http://{}",
        listener.local_addr()?
    );
    println!("playbox-rooms: receipts are signed by {}", rooms.key_hex());
    if !runs_actions {
        println!("playbox-rooms: no Pantheon key, so rooms cannot run code");
    }

    let keeper = Arc::clone(&rooms);
    let keep = tokio::spawn(async move {
        loop {
            keeper.tend().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
    axum::serve(listener, api::router(Arc::clone(&rooms), token))
        .with_graceful_shutdown(stop())
        .await?;
    keep.abort();
    rooms.stop().await;
    Ok(())
}

async fn stop() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        () = term => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

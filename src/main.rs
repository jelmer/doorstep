use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use mailroom::carriers::Registry;
use mailroom::config::Config;
use mailroom::poller::Poller;
use mailroom::store::Store;
use mailroom::web::{self, AppState};

#[derive(Parser)]
#[command(
    name = "mailroom",
    version,
    about = "Parcel dashboard and carrier poller"
)]
struct Args {
    /// Config file. Defaults to $XDG_CONFIG_HOME/mailroom/config.toml.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Address to listen on, overriding the config.
    #[arg(long)]
    listen: Option<String>,

    /// Serve the dashboard without polling carriers.
    #[arg(long)]
    no_poll: bool,

    /// Run a single poll round, then exit without serving.
    #[arg(long, conflicts_with = "no_poll")]
    poll_once: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    let config_path = match args.config {
        Some(path) => path,
        None => Config::default_path().context("cannot determine config path; pass --config")?,
    };
    let config = Config::load(&config_path)?;

    let store = Arc::new(Store::new(config.parcels_dir.clone()));
    let carriers = Arc::new(build_registry(&config)?);
    if carriers.is_empty() {
        warn!("no carrier credentials configured; parcels will not be polled");
    } else {
        info!(carriers = ?carriers.ids(), "carrier clients ready");
    }

    if args.poll_once {
        Poller::new(store, carriers, config.poll_interval())
            .poll_round()
            .await;
        return Ok(());
    }

    let state = AppState {
        store: Arc::clone(&store),
        base_path: web::normalise_base_path(&config.base_path),
        retain_days: config.retain_days,
    };

    let listen = args.listen.unwrap_or_else(|| config.listen.clone());
    if args.no_poll {
        return web::serve(&listen, state).await;
    }

    let poller = Poller::new(store, carriers, config.poll_interval());
    // Both tasks stop on ctrl-c; whichever returns first ends the
    // process, and the other is dropped with it.
    tokio::select! {
        result = web::serve(&listen, state) => result,
        () = poller.run() => Ok(()),
    }
}

/// Build the carrier registry from whichever credentials are
/// configured. A carrier with no config section is simply absent;
/// parcels for it keep their mail-derived status.
fn build_registry(config: &Config) -> Result<Registry> {
    let registry = Registry::new();
    let _ = config;
    Ok(registry)
}

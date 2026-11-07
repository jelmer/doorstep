use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use doorstep::carriers;
use doorstep::config::Config;
use doorstep::poller::Poller;
use doorstep::store::Store;
use doorstep::web::{self, AppState};

#[derive(Parser)]
#[command(
    name = "doorstep",
    version,
    about = "Parcel dashboard and carrier poller"
)]
struct Args {
    /// Config file. Defaults to $XDG_CONFIG_HOME/doorstep/config.toml.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Where to listen, overriding the config: `host:port` for TCP,
    /// or `unix:/path/to/sock` for a unix socket.
    #[arg(long)]
    listen: Option<String>,

    /// Permission bits for the unix socket, in octal. Defaults to 0666
    /// so a reverse proxy running as another user can connect. Ignored
    /// for TCP listens.
    #[arg(long, value_parser = doorstep::config::parse_octal_mode)]
    socket_mode: Option<u32>,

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
    let carriers = carriers::shared(carriers::build_registry(&config)?);
    {
        let snapshot = carriers.load();
        if snapshot.is_empty() {
            warn!("no carrier credentials configured; parcels will not be polled");
        } else {
            info!(carriers = ?snapshot.ids(), "carrier clients ready");
        }
    }

    let default_postcode = config
        .user
        .postcode
        .as_ref()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());

    // Shared across the poller and the web layer so the stats page
    // sees the same tally the background round is updating.
    let call_stats = doorstep::call_stats::CallStats::new();

    if args.poll_once {
        Poller::new(store, carriers, config.poll_interval())
            .with_default_postcode(default_postcode)
            .with_stale_after_days(config.stale_after_days)
            .with_call_stats(call_stats)
            .poll_round()
            .await;
        return Ok(());
    }

    let state = AppState {
        store: Arc::clone(&store),
        carriers: Arc::clone(&carriers),
        base_path: web::normalise_base_path(&config.base_path),
        retain_days: config.retain_days,
        stale_after_days: config.stale_after_days,
        default_postcode: default_postcode.clone(),
        receipts_dir: config.receipts_dir.clone(),
        poll_interval: config.poll_interval(),
        config: Some(Arc::new(std::sync::Mutex::new(config.clone()))),
        call_stats: call_stats.clone(),
    };

    let listen = args.listen.unwrap_or_else(|| config.listen.clone());
    let socket_mode = args.socket_mode.or(config.socket_mode);
    if args.no_poll {
        return web::serve(&listen, state, socket_mode).await;
    }

    let poller = Poller::new(store, carriers, config.poll_interval())
        .with_default_postcode(default_postcode)
        .with_stale_after_days(config.stale_after_days)
        .with_call_stats(call_stats);
    // Both tasks stop on ctrl-c; whichever returns first ends the
    // process, and the other is dropped with it.
    tokio::select! {
        result = web::serve(&listen, state, socket_mode) => result,
        () = poller.run() => Ok(()),
    }
}

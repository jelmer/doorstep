use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use mailroom::carriers::{Registry, dhl, dpd, fedex, postnl, royal_mail, ups, usps};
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

    /// Where to listen, overriding the config: `host:port` for TCP,
    /// or `unix:/path/to/sock` for a unix socket.
    #[arg(long)]
    listen: Option<String>,

    /// Permission bits for the unix socket, in octal. Defaults to 0666
    /// so a reverse proxy running as another user can connect. Ignored
    /// for TCP listens.
    #[arg(long, value_parser = mailroom::config::parse_octal_mode)]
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
        carriers: Arc::clone(&carriers),
        base_path: web::normalise_base_path(&config.base_path),
        retain_days: config.retain_days,
        stale_after_days: config.stale_after_days,
        default_postcode: config
            .user
            .postcode
            .as_ref()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty()),
    };

    let listen = args.listen.unwrap_or_else(|| config.listen.clone());
    let socket_mode = args.socket_mode.or(config.socket_mode);
    if args.no_poll {
        return web::serve(&listen, state, socket_mode).await;
    }

    let poller = Poller::new(store, carriers, config.poll_interval());
    // Both tasks stop on ctrl-c; whichever returns first ends the
    // process, and the other is dropped with it.
    tokio::select! {
        result = web::serve(&listen, state, socket_mode) => result,
        () = poller.run() => Ok(()),
    }
}

/// Build the carrier registry from whichever credentials are
/// configured. A carrier with no config section is simply absent;
/// parcels for it keep their mail-derived status.
fn build_registry(config: &Config) -> Result<Registry> {
    let mut registry = Registry::new();
    if let Some(cfg) = &config.royal_mail {
        registry.insert(Box::new(royal_mail::RoyalMail::new(cfg)?));
    }
    if let Some(cfg) = &config.dhl {
        registry.insert(Box::new(dhl::Dhl::new(cfg)?));
    }
    if let Some(cfg) = &config.ups {
        registry.insert(Box::new(ups::Ups::new(cfg)?));
    }
    if let Some(cfg) = &config.fedex {
        registry.insert(Box::new(fedex::Fedex::new(cfg)?));
    }
    if let Some(cfg) = &config.usps {
        registry.insert(Box::new(usps::Usps::new(cfg)?));
    }
    // DPD needs no credentials: its consumer endpoint is
    // unauthenticated. Opt in explicitly, since it is undocumented.
    if config.dpd {
        registry.insert(Box::new(dpd::Dpd::new()?));
    }
    // Same story for PostNL: the consumer tracking backend answers
    // without a key.
    if config.postnl {
        registry.insert(Box::new(postnl::PostNl::new()?));
    }
    Ok(registry)
}

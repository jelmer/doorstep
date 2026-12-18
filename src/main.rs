use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset};
use clap::{CommandFactory, Parser, Subcommand};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use doorstep::carriers;
use doorstep::config::Config;
use doorstep::geocode::Geocoder;
use doorstep::notify::Notifier;
use doorstep::parcel::{DeliveryStatus, ManualParcel, TrackingNumber, local_now};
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
    #[arg(long, global = true)]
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

    #[command(subcommand)]
    command: Option<Command>,
}

impl Args {
    /// Reject serve options passed alongside a subcommand. clap's
    /// `args_conflicts_with_subcommands` would do this, but it also
    /// rejects `--config` before the subcommand.
    fn validate(self) -> Result<Self, clap::Error> {
        let serve_options =
            self.listen.is_some() || self.socket_mode.is_some() || self.no_poll || self.poll_once;
        if self.command.is_some() && serve_options {
            return Err(Self::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "--listen, --socket-mode, --no-poll and --poll-once only apply when serving",
            ));
        }
        Ok(self)
    }
}

/// Without a subcommand, doorstep serves the dashboard.
#[derive(Subcommand)]
enum Command {
    /// Add a parcel by hand.
    Track(TrackArgs),
}

#[derive(clap::Args)]
struct TrackArgs {
    /// Carrier id or name, e.g. `dpd` or "Royal Mail".
    #[arg(long, value_parser = parse_carrier)]
    carrier: Option<&'static str>,

    /// What is in the parcel, shown on the dashboard.
    #[arg(long)]
    description: Option<String>,

    /// Initial delivery status, e.g. `Scheduled` or `OnItsWay`.
    #[arg(long, value_parser = parse_status, default_value = "OnItsWay")]
    status: DeliveryStatus,

    /// Delivery postcode, for carriers that need one to look a parcel up.
    #[arg(long)]
    postcode: Option<String>,

    /// The carrier's tracking number for the parcel.
    tracking_number: TrackingNumber,
}

fn parse_carrier(name: &str) -> Result<&'static str, String> {
    doorstep::tracking_url::find_carrier(name).ok_or_else(|| {
        let known: Vec<&str> = doorstep::tracking_url::KNOWN_CARRIERS
            .iter()
            .map(|(id, _)| *id)
            .collect();
        format!("unknown carrier; expected one of {}", known.join(", "))
    })
}

fn parse_status(raw: &str) -> Result<DeliveryStatus, String> {
    match DeliveryStatus::parse(raw) {
        DeliveryStatus::Unknown => Err("unknown delivery status".to_string()),
        status => Ok(status),
    }
}

/// Add a parcel record, refusing to replace one that is already there.
fn track(store: &Store, args: TrackArgs, now: DateTime<FixedOffset>) -> Result<()> {
    let parcel = ManualParcel {
        tracking_number: args.tracking_number,
        carrier_id: args.carrier.map(str::to_string),
        description: args.description,
        status: args.status,
        postcode: args.postcode,
    };
    if !store.create(&parcel.tracking_number, &parcel.to_document(now))? {
        bail!(
            "a parcel with tracking number {} already exists",
            parcel.tracking_number
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse().validate().unwrap_or_else(|e| e.exit());
    let config_path = match args.config {
        Some(path) => path,
        None => Config::default_path().context("cannot determine config path; pass --config")?,
    };
    let config = Config::load(&config_path)?;

    let store = Arc::new(Store::new(config.parcels_dir.clone()));
    if let Some(Command::Track(track_args)) = args.command {
        return track(&store, track_args, local_now(config.timezone()));
    }

    let carriers = carriers::shared(carriers::build_registry(&config)?);
    {
        let snapshot = carriers.load();
        if snapshot.is_empty() {
            warn!("no carrier credentials configured; parcels will not be polled");
        } else {
            info!(carriers = ?snapshot.ids(), "carrier clients ready");
        }
    }
    let notifier = Notifier::from_config(config.ntfy.as_ref())?.map(Arc::new);
    if notifier.is_some() {
        info!("ntfy notifications enabled");
    }

    let default_postcode = config
        .user
        .postcode
        .as_ref()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());

    let geocoder = if config.map.enabled {
        let cache_file = config
            .map
            .cache_file()
            .context("cannot determine geocode cache path; set map.cache_file")?;
        info!(nominatim = %config.map.nominatim_url, "map enabled; geocoding parcel locations");
        let mut geocoder = Geocoder::new(&config.map.nominatim_url()?, cache_file)?;
        if config.map.delivery_areas {
            geocoder = geocoder.with_delivery_areas(default_postcode.clone());
        }
        Some(Arc::new(geocoder))
    } else {
        None
    };

    // Shared across the poller and the web layer so the stats page
    // sees the same tally the background round is updating.
    let call_stats = doorstep::call_stats::CallStats::new();

    if args.poll_once {
        Poller::new(store, carriers, notifier.clone(), config.poll_interval())
            .with_default_postcode(default_postcode)
            .with_stale_after_days(config.stale_after_days)
            .with_call_stats(call_stats)
            .with_geocoder(geocoder)
            .with_timezone(config.timezone())
            .poll_round()
            .await;
        return Ok(());
    }

    let state = AppState {
        store: Arc::clone(&store),
        carriers: Arc::clone(&carriers),
        notifier: notifier.clone(),
        base_path: web::normalise_base_path(&config.base_path),
        retain_days: config.retain_days,
        stale_after_days: config.stale_after_days,
        default_postcode: default_postcode.clone(),
        receipts_dir: config.receipts_dir.clone(),
        poll_interval: config.poll_interval(),
        config: Some(Arc::new(std::sync::Mutex::new(config.clone()))),
        call_stats: call_stats.clone(),
        geocoder: geocoder.clone(),
        timezone: config.timezone(),
    };

    let listen = args.listen.unwrap_or_else(|| config.listen.clone());
    let socket_mode = args.socket_mode.or(config.socket_mode);
    if args.no_poll {
        return web::serve(&listen, state, socket_mode).await;
    }

    let poller = Poller::new(store, carriers, notifier, config.poll_interval())
        .with_default_postcode(default_postcode)
        .with_stale_after_days(config.stale_after_days)
        .with_call_stats(call_stats)
        .with_geocoder(geocoder)
        .with_timezone(config.timezone());
    // Both tasks stop on ctrl-c; whichever returns first ends the
    // process, and the other is dropped with it.
    tokio::select! {
        result = web::serve(&listen, state, socket_mode) => result,
        () = poller.run() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(argv)?.validate()
    }

    fn track_args(argv: &[&str]) -> TrackArgs {
        match parse(argv).unwrap().command {
            Some(Command::Track(args)) => args,
            None => panic!("no subcommand parsed"),
        }
    }

    #[test]
    fn no_subcommand_serves() {
        let args = parse(&["doorstep", "--no-poll"]).unwrap();
        assert!(args.command.is_none());
        assert!(args.no_poll);
    }

    #[test]
    fn config_is_accepted_on_either_side_of_track() {
        for argv in [
            &["doorstep", "--config", "c.toml", "track", "TN1"][..],
            &["doorstep", "track", "--config", "c.toml", "TN1"][..],
        ] {
            let args = parse(argv).unwrap();
            assert_eq!(args.config, Some(PathBuf::from("c.toml")));
        }
    }

    #[test]
    fn track_rejects_serve_options() {
        let err = parse(&["doorstep", "--no-poll", "track", "TN1"])
            .err()
            .unwrap();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn track_resolves_the_carrier_by_label_ignoring_case() {
        let args = track_args(&["doorstep", "track", "--carrier", "ROYAL MAIL", "TN1"]);
        assert_eq!(args.carrier, Some("royal-mail"));
    }

    #[test]
    fn track_rejects_an_unknown_carrier() {
        let err = parse(&["doorstep", "track", "--carrier", "pigeon", "TN1"])
            .err()
            .unwrap();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn track_rejects_an_unknown_status() {
        let err = parse(&["doorstep", "track", "--status", "lost-in-space", "TN1"])
            .err()
            .unwrap();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn track_rejects_an_invalid_tracking_number() {
        let err = parse(&["doorstep", "track", "bad.name"]).err().unwrap();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn track_writes_a_new_record() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf());
        let args = track_args(&[
            "doorstep",
            "track",
            "--carrier",
            "DPD",
            "--description",
            "Book",
            "--status",
            "Scheduled",
            "--postcode",
            "CB1 2AB",
            "0123456789",
        ]);
        let now = DateTime::parse_from_rfc3339("2026-11-10T09:00:00+01:00").unwrap();
        track(&store, args, now).unwrap();

        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("0123456789.json")).unwrap())
                .unwrap();
        assert_eq!(
            on_disk,
            serde_json::json!({
                "@type": "ParcelDelivery",
                "trackingNumber": "0123456789",
                "description": "Book",
                "receivedAt": "2026-11-10T09:00:00+01:00",
                "provider": {"@id": "dpd", "name": "DPD"},
                "deliveryPostalCode": "CB1 2AB",
                "deliveryStatus": "Scheduled",
                "history": [{
                    "seen_at": "2026-11-10T09:00:00+01:00",
                    "source": "manual",
                    "deliveryStatus": "Scheduled",
                }],
            })
        );
    }

    #[test]
    fn track_defaults_to_on_its_way_with_only_a_tracking_number() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().to_path_buf());
        track(
            &store,
            track_args(&["doorstep", "track", "TN1"]),
            chrono::Utc::now().fixed_offset(),
        )
        .unwrap();
        let parcel = store
            .load(&TrackingNumber::try_new("TN1").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(parcel.status, DeliveryStatus::OnItsWay);
        assert_eq!(parcel.carrier_id, None);
        assert_eq!(parcel.description, None);
        assert_eq!(parcel.postcode, None);
    }

    #[test]
    fn track_refuses_to_replace_an_existing_record() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("TN1.json"), r#"{"trackingNumber": "TN1"}"#).unwrap();
        let store = Store::new(tmp.path().to_path_buf());
        let err = track(
            &store,
            track_args(&["doorstep", "track", "TN1"]),
            chrono::Utc::now().fixed_offset(),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "a parcel with tracking number TN1 already exists"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("TN1.json")).unwrap(),
            r#"{"trackingNumber": "TN1"}"#
        );
    }
}

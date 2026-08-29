//! Configuration, loaded from TOML.
//!
//! Follows mailsift's conventions: read from
//! `$XDG_CONFIG_HOME/mailroom/config.toml` when no `--config` is given,
//! and keep secrets out of the file itself by pointing at a
//! `*_file` holding the credential.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

fn default_poll_interval() -> u64 {
    3600
}

fn default_listen() -> String {
    "127.0.0.1:8080".to_string()
}

/// How long after delivery a parcel keeps being polled. Carriers post
/// a final "delivered" scan and sometimes a signature image minutes
/// later, but nothing after that.
fn default_retain_days() -> i64 {
    90
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Directory of `<tracking-number>.json` files, as written by
    /// mailsift's `parcels_dir`.
    pub parcels_dir: PathBuf,

    /// Address to listen on, `host:port`.
    #[serde(default = "default_listen")]
    pub listen: String,

    /// URL prefix the app is mounted under when behind a reverse
    /// proxy. Empty when served at the site root.
    #[serde(default)]
    pub base_path: String,

    /// Seconds between polling rounds.
    #[serde(default = "default_poll_interval")]
    pub poll_interval: u64,

    /// How many days a delivered parcel stays on the dashboard.
    #[serde(default = "default_retain_days")]
    pub retain_days: i64,

    #[serde(default)]
    pub royal_mail: Option<RoyalMailConfig>,
    #[serde(default)]
    pub dhl: Option<DhlConfig>,
    #[serde(default)]
    pub ups: Option<UpsConfig>,
    #[serde(default)]
    pub fedex: Option<FedexConfig>,
    #[serde(default)]
    pub usps: Option<UspsConfig>,

    /// Poll DPD UK through the unauthenticated endpoint behind their
    /// consumer tracking site. Off by default: it is undocumented,
    /// unversioned and may break or change shape without notice, so
    /// enabling it is a deliberate choice. Needs no credentials, but
    /// does need `deliveryPostalCode` on each parcel record.
    #[serde(default)]
    pub dpd: bool,
}

/// Royal Mail's Tracking API. Business account required; credentials
/// come from the developer portal.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoyalMailConfig {
    pub client_id: String,
    pub client_secret_file: PathBuf,
}

/// DHL's Unified Shipment Tracking API. Self-signup key.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DhlConfig {
    pub api_key_file: PathBuf,
}

/// UPS Tracking API, OAuth2 client credentials.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpsConfig {
    pub client_id: String,
    pub client_secret_file: PathBuf,
}

/// FedEx Track API, OAuth2 client credentials.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FedexConfig {
    pub client_id: String,
    pub client_secret_file: PathBuf,
}

/// USPS Tracking API v3, OAuth2 client credentials.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UspsConfig {
    pub client_id: String,
    pub client_secret_file: PathBuf,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let body = fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let config: Self =
            toml::from_str(&body).with_context(|| format!("parsing config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if !self.parcels_dir.is_dir() {
            bail!(
                "parcels_dir {} is not a directory",
                self.parcels_dir.display()
            );
        }
        if self.poll_interval == 0 {
            bail!("poll_interval must be greater than zero");
        }
        Ok(())
    }

    pub fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.poll_interval)
    }

    /// The default config location when `--config` isn't given.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("mailroom").join("config.toml"))
    }
}

/// Read a secret from a file, trimming the trailing newline an editor
/// leaves behind.
pub fn read_secret(path: &Path) -> Result<String> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("reading secret {}", path.display()))?;
    let secret = raw.trim().to_string();
    if secret.is_empty() {
        bail!("secret file {} is empty", path.display());
    }
    Ok(secret)
}

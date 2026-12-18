//! Configuration, loaded from TOML.
//!
//! Follows mailsift's conventions: read from
//! `$XDG_CONFIG_HOME/doorstep/config.toml` when no `--config` is given,
//! and keep secrets out of the file itself by pointing at a
//! `*_file` holding the credential.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono_tz::Tz;
use serde::Deserialize;
use tracing::warn;

fn default_poll_interval() -> u64 {
    3600
}

fn default_listen() -> String {
    "127.0.0.1:8080".to_string()
}

/// Accept a socket mode as a string of octal digits.
///
/// A bare TOML integer is refused rather than guessed at. `0660` is not
/// valid TOML at all; `660` would be decimal 660, which is not the mode
/// anyone writing it means; and `0o660` is a TOML octal literal that
/// arrives already decoded, indistinguishable from a decimal 432. All
/// three read as a permission mode to a human, so rather than pick one
/// interpretation and silently apply the wrong bits, ask for a quoted
/// string.
fn de_octal_mode<'de, D>(de: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let Some(raw) = Option::<toml::Value>::deserialize(de)? else {
        return Ok(None);
    };
    let text = match raw {
        toml::Value::String(s) => s,
        toml::Value::Integer(n) => {
            return Err(D::Error::custom(format!(
                "socket_mode must be a quoted string of octal digits, \
                 e.g. \"0660\", not the bare number {n}"
            )));
        }
        other => {
            return Err(D::Error::custom(format!(
                "socket_mode must be a quoted string of octal digits, got {}",
                other.type_str()
            )));
        }
    };
    parse_octal_mode(&text).map(Some).map_err(D::Error::custom)
}

/// Parse octal permission bits, with or without a `0`/`0o` prefix, so
/// `0666`, `0o666` and `666` all mean the same thing.
pub fn parse_octal_mode(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    let digits = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
        .unwrap_or(trimmed);
    if digits.is_empty() {
        return Err(format!("invalid octal mode {raw:?}: no digits"));
    }
    let mode =
        u32::from_str_radix(digits, 8).map_err(|e| format!("invalid octal mode {raw:?}: {e}"))?;
    if mode > 0o7777 {
        return Err(format!("invalid octal mode {raw:?}: out of range"));
    }
    Ok(mode)
}

fn de_timezone<'de, D>(de: D) -> Result<Option<Tz>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let Some(name) = Option::<String>::deserialize(de)? else {
        return Ok(None);
    };
    name.parse().map(Some).map_err(|_| {
        D::Error::custom(format!(
            "unknown timezone {name:?}; expected an IANA name such as \"Europe/London\""
        ))
    })
}

/// The system's zone: `TZ` when set, otherwise what /etc/localtime
/// points at. Falls back to UTC, with a warning, when neither names a
/// zone in the IANA database.
pub fn system_timezone() -> Tz {
    let tz_env = std::env::var("TZ").ok().filter(|v| !v.is_empty());
    system_timezone_from(tz_env.as_deref(), iana_time_zone::get_timezone)
}

fn system_timezone_from<E: std::fmt::Display>(
    tz_env: Option<&str>,
    localtime: impl FnOnce() -> Result<String, E>,
) -> Tz {
    let name = match tz_env {
        // POSIX allows a leading colon before a zone name.
        Some(value) => value.trim_start_matches(':').to_string(),
        None => match localtime() {
            Ok(name) => name,
            Err(e) => {
                warn!("cannot determine the system timezone ({e}); using UTC");
                return Tz::UTC;
            }
        },
    };
    name.parse().unwrap_or_else(|_| {
        warn!("system timezone {name:?} is not an IANA zone name; using UTC");
        Tz::UTC
    })
}

/// How long after delivery a parcel keeps being polled. Carriers post
/// a final "delivered" scan and sometimes a signature image minutes
/// later, but nothing after that.
fn default_retain_days() -> i64 {
    90
}

/// How long a parcel can go without news before its status stops being
/// believable. Most parcels arrive within a few days, and Amazon sends
/// no delivery mail for many of its own, so a month of silence means
/// the trail went cold.
pub const DEFAULT_STALE_AFTER_DAYS: i64 = 30;

fn default_stale_after_days() -> i64 {
    DEFAULT_STALE_AFTER_DAYS
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Directory of `<tracking-number>.json` files, as written by
    /// mailsift's `parcels_dir`.
    pub parcels_dir: PathBuf,

    /// Directory of order receipts, as written by mailsift's
    /// `receipts_dir`. Parcels that name an order but not its contents
    /// get their items from the matching receipt.
    #[serde(default)]
    pub receipts_dir: Option<PathBuf>,

    /// Where to listen: `host:port` for TCP, or `unix:/path/to/sock`
    /// for a unix socket.
    #[serde(default = "default_listen")]
    pub listen: String,

    /// Permission bits for the unix socket, in octal. Defaults to
    /// 0666 so a reverse proxy running as another user can connect.
    /// Ignored for TCP listens.
    #[serde(default, deserialize_with = "de_octal_mode")]
    pub socket_mode: Option<u32>,

    /// URL prefix the app is mounted under when behind a reverse
    /// proxy. Empty when served at the site root.
    #[serde(default)]
    pub base_path: String,

    /// Where the settings panel writes new carrier secrets. Defaults to
    /// `$XDG_STATE_HOME/doorstep/secrets` (or `$HOME/.local/state/...`).
    /// Any secret file already referenced from a carrier section is
    /// used in place: this only controls where *newly* saved ones go.
    #[serde(default)]
    pub secrets_dir: Option<PathBuf>,

    /// Seconds between polling rounds.
    #[serde(default = "default_poll_interval")]
    pub poll_interval: u64,

    /// How many days a delivered parcel stays on the dashboard.
    #[serde(default = "default_retain_days")]
    pub retain_days: i64,

    /// After how many days without news an undelivered parcel is shown
    /// as `Unknown` rather than whatever its last email claimed.
    #[serde(default = "default_stale_after_days")]
    pub stale_after_days: i64,

    /// Zone the dashboard shows times in, and records its own times
    /// in. `None` means the system's.
    #[serde(default, deserialize_with = "de_timezone")]
    pub timezone: Option<Tz>,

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
    #[serde(default)]
    pub postnord: Option<PostNordConfig>,
    pub laposte: Option<LaPosteConfig>,
    #[serde(default)]
    pub track17: Option<Track17Config>,

    #[serde(default)]
    pub user: UserConfig,

    #[serde(default)]
    pub map: MapConfig,

    /// The path the config was loaded from. Not deserialised; set by
    /// `load` so the settings panel can write updates back to the same
    /// file. Skipped when serialising so it doesn't round-trip.
    #[serde(default, skip)]
    pub source: PathBuf,

    /// Push notifications through an ntfy topic when a poll detects a
    /// status change. Absent means notifications are off; a parcel that
    /// changes status is only visible on the dashboard.
    #[serde(default)]
    pub ntfy: Option<NtfyConfig>,
}

/// User-scoped defaults. Currently just the default delivery postcode,
/// which prefills the add-parcel form and is used for carrier lookups
/// (DPD) on records that don't carry a postcode of their own.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    #[serde(default)]
    pub postcode: Option<String>,
}

fn default_nominatim_url() -> String {
    "https://nominatim.openstreetmap.org/".to_string()
}

/// The `/map` page. Off by default: placing parcels on a map means
/// sending their carriers' location strings to a geocoding service.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Base URL of the Nominatim instance to geocode with.
    #[serde(default = "default_nominatim_url")]
    pub nominatim_url: String,
    /// Where geocoding results are cached. Defaults to
    /// `$XDG_STATE_HOME/doorstep/geocode.json`.
    #[serde(default)]
    pub cache_file: Option<PathBuf>,
    /// Place out-for-delivery parcels without a usable scan location
    /// in their delivery postcode's district. Off by default, since it
    /// sends part of your address to the geocoder.
    #[serde(default)]
    pub delivery_areas: bool,
}

impl Default for MapConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            nominatim_url: default_nominatim_url(),
            cache_file: None,
            delivery_areas: false,
        }
    }
}

impl MapConfig {
    pub fn nominatim_url(&self) -> Result<url::Url> {
        url::Url::parse(&self.nominatim_url)
            .with_context(|| format!("invalid map.nominatim_url {:?}", self.nominatim_url))
    }

    pub fn cache_file(&self) -> Option<PathBuf> {
        self.cache_file
            .clone()
            .or_else(|| Some(state_dir()?.join("geocode.json")))
    }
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

/// PostNord Track and Trace API. Self-signup key.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostNordConfig {
    pub api_key_file: PathBuf,
}

/// La Poste Suivi v2, covering Colissimo and Chronopost. Self-signup
/// key.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaPosteConfig {
    pub api_key_file: PathBuf,
}

/// 17track Tracking API v2.2. One access token, paid by number quota;
/// covers 2000+ carriers via one API. Used as a fallback for carriers
/// without a native client, and to enrich native answers with location
/// / ETA / event text.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Track17Config {
    pub api_key_file: PathBuf,
}

/// ntfy push notifications. `topic_url` is the full URL to publish to,
/// e.g. `https://ntfy.sh/my-parcels-topic` or a self-hosted server. An
/// optional `token_file` supplies a Bearer token for protected topics.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NtfyConfig {
    pub topic_url: String,
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// ntfy priority (1-5); defaults to 3 (default).
    #[serde(default)]
    pub priority: Option<u8>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let body = fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut config: Self =
            toml::from_str(&body).with_context(|| format!("parsing config {}", path.display()))?;
        config.source = path.to_path_buf();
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
        if let Some(dir) = &self.receipts_dir
            && !dir.is_dir()
        {
            bail!("receipts_dir {} is not a directory", dir.display());
        }
        if self.poll_interval == 0 {
            bail!("poll_interval must be greater than zero");
        }
        if self.stale_after_days <= 0 {
            bail!("stale_after_days must be greater than zero");
        }
        if self.map.enabled {
            self.map.nominatim_url()?;
        }
        if let Some(ntfy) = &self.ntfy {
            let url = ntfy.topic_url.trim();
            if url.is_empty() {
                bail!("ntfy.topic_url must not be empty");
            }
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                bail!("ntfy.topic_url must be an http(s) URL, got {url:?}");
            }
            if let Some(p) = ntfy.priority
                && !(1..=5).contains(&p)
            {
                bail!("ntfy.priority must be between 1 and 5, got {p}");
            }
        }
        Ok(())
    }

    /// The zone to show times in: the configured one, or the system's.
    pub fn timezone(&self) -> Tz {
        self.timezone.unwrap_or_else(system_timezone)
    }

    pub fn poll_interval(&self) -> Duration {
        Duration::from_secs(self.poll_interval)
    }

    /// The default config location when `--config` isn't given.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("doorstep").join("config.toml"))
    }

    /// Where the settings panel writes new secret files. Follows the
    /// XDG state spec, falling back to `~/.local/state/doorstep/secrets`.
    pub fn secrets_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.secrets_dir {
            return Some(dir.clone());
        }
        default_secrets_dir()
    }
}

fn default_secrets_dir() -> Option<PathBuf> {
    Some(state_dir()?.join("secrets"))
}

/// `$XDG_STATE_HOME/doorstep`, falling back to `~/.local/state/doorstep`.
fn state_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("doorstep"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Write a config alongside a real parcels dir, since `validate`
    /// insists the directory exists.
    fn config_from(body: &str) -> (tempfile::TempDir, Result<Config>) {
        let tmp = tempfile::tempdir().unwrap();
        let parcels = tmp.path().join("parcels");
        fs::create_dir_all(&parcels).unwrap();
        let path = tmp.path().join("config.toml");
        let body = body.replace("PARCELS_DIR", parcels.to_str().unwrap());
        fs::write(&path, body).unwrap();
        let loaded = Config::load(&path);
        (tmp, loaded)
    }

    #[test]
    fn socket_mode_reads_a_quoted_string_as_octal() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            socket_mode = "0660"
        "#,
        );
        assert_eq!(config.unwrap().socket_mode, Some(0o660));
    }

    #[test]
    fn socket_mode_accepts_a_prefixed_string() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            socket_mode = "0o600"
        "#,
        );
        assert_eq!(config.unwrap().socket_mode, Some(0o600));
    }

    /// A TOML octal literal arrives already decoded, so re-reading it
    /// as octal would quietly apply the wrong bits. Refuse instead.
    #[test]
    fn a_bare_number_socket_mode_is_refused_rather_than_guessed() {
        for body in [
            "parcels_dir = \"PARCELS_DIR\"\nsocket_mode = 660",
            "parcels_dir = \"PARCELS_DIR\"\nsocket_mode = 0o660",
        ] {
            let (_tmp, config) = config_from(body);
            let err = format!("{:#}", config.unwrap_err());
            assert!(err.contains("quoted string"), "{err}");
        }
    }

    #[test]
    fn socket_mode_defaults_to_unset() {
        let (_tmp, config) = config_from(r#"parcels_dir = "PARCELS_DIR""#);
        assert_eq!(config.unwrap().socket_mode, None);
    }

    #[test]
    fn a_non_octal_socket_mode_is_rejected() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            socket_mode = "999"
        "#,
        );
        assert!(config.is_err());
    }

    #[test]
    fn octal_modes_parse_with_or_without_a_prefix() {
        assert_eq!(parse_octal_mode("0666"), Ok(0o666));
        assert_eq!(parse_octal_mode("0o660"), Ok(0o660));
        assert_eq!(parse_octal_mode("600"), Ok(0o600));
        assert!(parse_octal_mode("").is_err());
        assert!(parse_octal_mode("0o").is_err());
        assert!(parse_octal_mode("888").is_err());
        assert!(parse_octal_mode("77777").is_err());
    }

    #[test]
    fn minimal_config_gets_defaults() {
        let (_tmp, config) = config_from(r#"parcels_dir = "PARCELS_DIR""#);
        let config = config.unwrap();
        assert_eq!(config.listen, "127.0.0.1:8080");
        assert_eq!(config.poll_interval, 3600);
        assert_eq!(config.retain_days, 90);
        assert_eq!(config.base_path, "");
        assert!(config.dhl.is_none());
        assert!(config.track17.is_none());
        assert_eq!(config.poll_interval(), Duration::from_secs(3600));
    }

    #[test]
    fn full_config_parses() {
        let (tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            listen = "0.0.0.0:9000"
            base_path = "/doorstep"
            poll_interval = 900
            retain_days = 30

            [dhl]
            api_key_file = "/etc/doorstep/dhl.key"

            [royal_mail]
            client_id = "rm-id"
            client_secret_file = "/etc/doorstep/rm.secret"

            [ups]
            client_id = "ups-id"
            client_secret_file = "/etc/doorstep/ups.secret"

            [fedex]
            client_id = "fx-id"
            client_secret_file = "/etc/doorstep/fx.secret"

            [usps]
            client_id = "us-id"
            client_secret_file = "/etc/doorstep/us.secret"

            [postnord]
            api_key_file = "/etc/doorstep/postnord.key"

            [laposte]
            api_key_file = "/etc/doorstep/laposte.key"

            [track17]
            api_key_file = "/etc/doorstep/t17.key"
            "#,
        );
        let config = config.unwrap();
        assert_eq!(config.listen, "0.0.0.0:9000");
        assert_eq!(config.base_path, "/doorstep");
        assert_eq!(config.poll_interval, 900);
        assert_eq!(config.retain_days, 30);
        assert_eq!(config.parcels_dir, tmp.path().join("parcels"));
        assert_eq!(config.royal_mail.unwrap().client_id, "rm-id".to_string());
        assert_eq!(
            config.dhl.unwrap().api_key_file,
            PathBuf::from("/etc/doorstep/dhl.key")
        );
        assert_eq!(config.ups.unwrap().client_id, "ups-id".to_string());
        assert_eq!(config.fedex.unwrap().client_id, "fx-id".to_string());
        assert_eq!(config.usps.unwrap().client_id, "us-id".to_string());
        assert_eq!(
            config.postnord.unwrap().api_key_file,
            PathBuf::from("/etc/doorstep/postnord.key")
        );
        assert_eq!(
            config.laposte.unwrap().api_key_file,
            PathBuf::from("/etc/doorstep/laposte.key")
        );
        assert_eq!(
            config.track17.unwrap().api_key_file,
            PathBuf::from("/etc/doorstep/t17.key")
        );
    }

    #[test]
    fn user_postcode_parses() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [user]
            postcode = "CB1 2AB"
            "#,
        );
        assert_eq!(config.unwrap().user.postcode.as_deref(), Some("CB1 2AB"));
    }

    #[test]
    fn user_section_is_optional() {
        let (_tmp, config) = config_from(r#"parcels_dir = "PARCELS_DIR""#);
        assert!(config.unwrap().user.postcode.is_none());
    }

    #[test]
    fn map_is_off_by_default() {
        let (_tmp, config) = config_from(r#"parcels_dir = "PARCELS_DIR""#);
        let map = config.unwrap().map;
        assert!(!map.enabled);
        assert_eq!(map.nominatim_url, "https://nominatim.openstreetmap.org/");
        assert!(!map.delivery_areas);
    }

    #[test]
    fn map_section_parses() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [map]
            enabled = true
            nominatim_url = "https://geo.example.org/"
            cache_file = "/var/lib/doorstep/geocode.json"
            delivery_areas = true
            "#,
        );
        let map = config.unwrap().map;
        assert!(map.enabled);
        assert!(map.delivery_areas);
        assert_eq!(map.nominatim_url, "https://geo.example.org/");
        assert_eq!(
            map.cache_file(),
            Some(PathBuf::from("/var/lib/doorstep/geocode.json"))
        );
    }

    #[test]
    fn an_invalid_nominatim_url_is_rejected_when_the_map_is_on() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [map]
            enabled = true
            nominatim_url = "not a url"
            "#,
        );
        assert_eq!(
            config.unwrap_err().to_string(),
            "invalid map.nominatim_url \"not a url\""
        );
    }

    #[test]
    fn timezone_parses() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            timezone = "Europe/Amsterdam"
        "#,
        );
        assert_eq!(config.unwrap().timezone, Some(Tz::Europe__Amsterdam));
    }

    #[test]
    fn timezone_is_optional() {
        let (_tmp, config) = config_from(r#"parcels_dir = "PARCELS_DIR""#);
        assert_eq!(config.unwrap().timezone, None);
    }

    #[test]
    fn an_unknown_timezone_is_rejected() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            timezone = "Europe/Atlantis"
        "#,
        );
        let err = format!("{:#}", config.unwrap_err());
        assert!(
            err.contains(
                "unknown timezone \"Europe/Atlantis\"; expected an IANA name such as \"Europe/London\""
            ),
            "{err}"
        );
    }

    #[test]
    fn system_timezone_prefers_tz_env() {
        let localtime = || Ok::<_, String>("Europe/Berlin".into());
        assert_eq!(
            system_timezone_from(Some(":Europe/Oslo"), localtime),
            Tz::Europe__Oslo
        );
        assert_eq!(system_timezone_from(None, localtime), Tz::Europe__Berlin);
    }

    #[test]
    fn system_timezone_falls_back_to_utc() {
        let unused = || Ok::<_, String>("Europe/Berlin".into());
        assert_eq!(system_timezone_from(Some("CET-1CEST"), unused), Tz::UTC);
        assert_eq!(
            system_timezone_from(None, || Err("no /etc/localtime")),
            Tz::UTC
        );
    }

    #[test]
    fn ntfy_section_parses() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [ntfy]
            topic_url = "https://ntfy.sh/my-topic"
            token_file = "/etc/doorstep/ntfy.token"
            priority = 4
            "#,
        );
        let ntfy = config.unwrap().ntfy.unwrap();
        assert_eq!(ntfy.topic_url, "https://ntfy.sh/my-topic");
        assert_eq!(
            ntfy.token_file,
            Some(PathBuf::from("/etc/doorstep/ntfy.token"))
        );
        assert_eq!(ntfy.priority, Some(4));
    }

    #[test]
    fn ntfy_topic_url_is_required_to_be_http() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [ntfy]
            topic_url = "ntfy.sh/foo"
            "#,
        );
        let err = format!("{:#}", config.unwrap_err());
        assert!(err.contains("http(s) URL"), "got: {err}");
    }

    #[test]
    fn empty_ntfy_topic_url_is_rejected() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [ntfy]
            topic_url = ""
            "#,
        );
        let err = format!("{:#}", config.unwrap_err());
        assert!(err.contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn ntfy_priority_out_of_range_is_rejected() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [ntfy]
            topic_url = "https://ntfy.sh/x"
            priority = 9
            "#,
        );
        let err = format!("{:#}", config.unwrap_err());
        assert!(err.contains("between 1 and 5"), "got: {err}");
    }

    #[test]
    fn ntfy_section_is_optional() {
        let (_tmp, config) = config_from(r#"parcels_dir = "PARCELS_DIR""#);
        assert!(config.unwrap().ntfy.is_none());
    }

    #[test]
    fn missing_parcels_dir_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, r#"parcels_dir = "/nonexistent/parcels""#).unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(err.to_string().contains("is not a directory"), "got: {err}");
    }

    #[test]
    fn parcels_dir_pointing_at_a_file_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("not-a-dir");
        fs::write(&file, "x").unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, format!("parcels_dir = {:?}", file.to_str().unwrap())).unwrap();
        assert!(
            Config::load(&path)
                .unwrap_err()
                .to_string()
                .contains("not a directory")
        );
    }

    #[test]
    fn receipts_dir_is_optional() {
        let (_tmp, config) = config_from(r#"parcels_dir = "PARCELS_DIR""#);
        assert_eq!(config.unwrap().receipts_dir, None);
    }

    #[test]
    fn receipts_dir_parses() {
        // The parcels dir doubles as an existing directory to point at.
        let (tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            receipts_dir = "PARCELS_DIR"
            "#,
        );
        assert_eq!(
            config.unwrap().receipts_dir,
            Some(tmp.path().join("parcels"))
        );
    }

    #[test]
    fn missing_receipts_dir_is_rejected() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            receipts_dir = "/nonexistent/receipts"
            "#,
        );
        assert_eq!(
            config.unwrap_err().to_string(),
            "receipts_dir /nonexistent/receipts is not a directory"
        );
    }

    #[test]
    fn zero_poll_interval_is_rejected() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            poll_interval = 0
            "#,
        );
        let err = config.unwrap_err();
        assert!(err.to_string().contains("greater than zero"), "got: {err}");
    }

    #[test]
    fn parcels_dir_is_required() {
        let (_tmp, config) = config_from(r#"listen = "127.0.0.1:1""#);
        assert!(config.is_err());
    }

    #[test]
    fn unknown_keys_are_rejected_rather_than_ignored() {
        // A typo in a config key should be loud, not silently dropped.
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            poll_intervall = 60
            "#,
        );
        // anyhow's Display shows only the outer context; the key
        // name is in the source chain, which is what the user sees.
        let err = format!("{:#}", config.unwrap_err());
        assert!(err.contains("poll_intervall"), "got: {err}");
    }

    #[test]
    fn unknown_carrier_key_is_rejected() {
        let (_tmp, config) = config_from(
            r#"
            parcels_dir = "PARCELS_DIR"
            [dhl]
            api_key_file = "/k"
            api_key = "inline-secret-not-supported"
            "#,
        );
        assert!(config.is_err());
    }

    #[test]
    fn missing_config_file_is_an_error() {
        let err = Config::load(Path::new("/nonexistent/doorstep.toml")).unwrap_err();
        assert!(err.to_string().contains("reading config"), "got: {err}");
    }

    #[test]
    fn malformed_toml_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, "parcels_dir = [unclosed").unwrap();
        let err = Config::load(&path).unwrap_err();
        assert!(err.to_string().contains("parsing config"), "got: {err}");
    }

    fn secret_file(contents: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    #[test]
    fn secret_is_trimmed() {
        // Editors add a trailing newline; it must not end up in an
        // Authorization header.
        let file = secret_file("s3cret\n");
        assert_eq!(read_secret(file.path()).unwrap(), "s3cret");
        let padded = secret_file("  s3cret  \n\n");
        assert_eq!(read_secret(padded.path()).unwrap(), "s3cret");
    }

    #[test]
    fn empty_secret_is_rejected() {
        let file = secret_file("\n  \n");
        let err = read_secret(file.path()).unwrap_err();
        assert!(err.to_string().contains("is empty"), "got: {err}");
    }

    #[test]
    fn missing_secret_file_is_an_error() {
        assert!(read_secret(Path::new("/nonexistent/secret")).is_err());
    }

    #[test]
    fn default_path_follows_xdg_config_home() {
        // Config::default_path reads the environment, so assert on the
        // shape rather than mutating process-wide state.
        if let Some(path) = Config::default_path() {
            assert!(
                path.ends_with("doorstep/config.toml"),
                "got: {}",
                path.display()
            );
        }
    }
}

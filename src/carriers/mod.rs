//! Carrier tracking clients.
//!
//! Each carrier gets a [`Carrier`] implementation that turns a tracking
//! number into a [`StatusUpdate`]. The carrier ids match the ones
//! mailsift extractors emit in `provider.@id` (`royal-mail`, `dhl`,
//! `ups`, ...), so a parcel record routes to a client without any
//! translation table.
//!
//! Coverage is uneven, because carrier APIs are. [`CARRIERS`] records
//! how each one is reached -- a credentialed API, an unauthenticated
//! consumer endpoint, or not at all -- and is the single source for
//! that: the registry, the settings panel and the detail view all read
//! it rather than each keeping their own copy. Carriers we cannot poll
//! still have an entry, so the UI can say why instead of silently
//! offering no refresh.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use arc_swap::ArcSwap;
use chrono::{DateTime, Duration, FixedOffset, LocalResult, NaiveDateTime, Offset, TimeZone};
use chrono_tz::Tz;

use crate::parcel::StatusUpdate;

/// A registry that can be swapped out without restarting.
///
/// The settings panel rebuilds the carrier registry on save and swaps
/// it in atomically here; the poller and web handlers `.load()` a
/// snapshot for each round or request.
pub type SharedRegistry = Arc<ArcSwap<Registry>>;

/// Wrap an owned registry so it can be shared and hot-swapped.
pub fn shared(registry: Registry) -> SharedRegistry {
    Arc::new(ArcSwap::from_pointee(registry))
}

/// Build the carrier registry from whichever credentials are
/// configured. A carrier with no config section is simply absent;
/// parcels for it keep their mail-derived status.
///
/// Called at startup and again every time the settings panel saves,
/// so the same construction rules apply to both.
pub fn build_registry(config: &crate::config::Config) -> Result<Registry> {
    let mut registry = Registry::new();
    if let Some(cfg) = &config.royal_mail {
        registry.insert(Box::new(royal_mail::RoyalMail::new(cfg)?));
    }
    if let Some(cfg) = &config.dhl {
        registry.insert(Box::new(dhl::Dhl::new(cfg)?));
        registry.insert(Box::new(dhl::Dhl::paket(cfg)?));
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
    if let Some(cfg) = &config.postnord {
        registry.insert(Box::new(postnord::PostNord::new(cfg)?));
    }
    if let Some(cfg) = &config.laposte {
        registry.insert(Box::new(laposte::LaPoste::new(cfg)?));
    }
    // DPD, GLS and PostNL need no credentials -- their consumer-site
    // endpoints answer unauthenticated. Register them unconditionally;
    // parcels for a carrier that isn't in the record are ignored, so
    // an idle client here costs nothing.
    registry.insert(Box::new(dpd::Dpd::new()?));
    registry.insert(Box::new(gls::Gls::new()?));
    registry.insert(Box::new(postnl::PostNl::new()?));

    // Aggregators: configured independently of carriers, they cover
    // many carriers behind one API. 17track advertises "All" so it
    // stands in for every carrier the registry does not have a native
    // client for.
    if let Some(cfg) = &config.track17 {
        let key = crate::config::read_secret(&cfg.api_key_file)?;
        registry.insert_aggregator(
            Box::new(aggregators::track17::Track17::new(key)?),
            CoveredCarriers::All,
        );
    }

    Ok(registry)
}

pub mod aggregator;
pub mod aggregators;
pub mod dhl;
pub mod dpd;
pub mod fedex;
pub mod gls;
pub mod laposte;
pub mod oauth;
pub mod postnl;
pub mod postnord;
pub mod royal_mail;
pub mod ups;
pub mod usps;

pub use aggregator::{Aggregator, AggregatorOutcome, AggregatorQuery, CoveredCarriers};

/// How a carrier's status gets refreshed, and what that needs.
///
/// This is static knowledge about the carrier, not user
/// configuration: whether a credentialed API exists, where its
/// credentials come from, or whether there is any usable route at
/// all. The registry, the settings panel and the detail view all read
/// it from here rather than each keeping their own copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollMethod {
    /// The carrier's own API. `docs_url` is where credentials are
    /// issued; `client_id` says whether the secret is paired with a
    /// client id or stands alone.
    DirectApi {
        docs_url: &'static str,
        client_id: bool,
    },
    /// An unauthenticated endpoint behind the carrier's consumer
    /// site. No credentials, so it is always on -- and no contract
    /// either, so it can break without warning.
    ConsumerEndpoint,
    /// No usable route. Parcels keep whatever status their emails
    /// gave them and the dashboard links out to the carrier's page.
    NotPolled { reason: &'static str },
}

impl PollMethod {
    /// Whether a poll round will ask this carrier anything.
    pub fn is_polled(&self) -> bool {
        !matches!(self, PollMethod::NotPolled { .. })
    }
}

/// A carrier we know about, whether or not we can poll it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarrierInfo {
    /// Matches `provider.@id` in the parcel record.
    pub id: &'static str,
    pub label: &'static str,
    pub method: PollMethod,
}

/// Every carrier the dashboard recognises.
///
/// Entries exist for carriers we cannot poll, because "we do not poll
/// this, and here is why" is exactly what the detail view needs to
/// say. Only carriers with a `Carrier` implementation are ever in the
/// registry; `registry_carriers_are_described` keeps the two in step.
pub const CARRIERS: &[CarrierInfo] = &[
    CarrierInfo {
        id: "royal-mail",
        label: "Royal Mail",
        // Contract-gated: the portal explains how to request access.
        method: PollMethod::DirectApi {
            docs_url: "https://developer.royalmail.net/",
            client_id: true,
        },
    },
    CarrierInfo {
        id: "dhl",
        label: "DHL",
        method: PollMethod::DirectApi {
            docs_url: "https://developer.dhl.com/api-catalog",
            client_id: false,
        },
    },
    // Same API and key as `dhl`, pinned to the German parcel service.
    CarrierInfo {
        id: "dhl-paket",
        label: "DHL Paket",
        method: PollMethod::DirectApi {
            docs_url: "https://developer.dhl.com/api-catalog",
            client_id: false,
        },
    },
    CarrierInfo {
        id: "ups",
        label: "UPS",
        method: PollMethod::DirectApi {
            docs_url: "https://developer.ups.com/",
            client_id: true,
        },
    },
    CarrierInfo {
        id: "fedex",
        label: "FedEx",
        method: PollMethod::DirectApi {
            docs_url: "https://developer.fedex.com/api/en-us/get-started.html",
            client_id: true,
        },
    },
    CarrierInfo {
        id: "usps",
        label: "USPS",
        method: PollMethod::DirectApi {
            docs_url: "https://developer.usps.com/",
            client_id: true,
        },
    },
    CarrierInfo {
        id: "postnord",
        label: "PostNord",
        method: PollMethod::DirectApi {
            docs_url: "https://developer.postnord.com/",
            client_id: false,
        },
    },
    CarrierInfo {
        id: "laposte",
        label: "La Poste",
        method: PollMethod::DirectApi {
            docs_url: "https://developer.laposte.fr/products/suivi/2",
            client_id: false,
        },
    },
    CarrierInfo {
        id: "dpd",
        label: "DPD",
        method: PollMethod::ConsumerEndpoint,
    },
    CarrierInfo {
        id: "gls",
        label: "GLS",
        method: PollMethod::ConsumerEndpoint,
    },
    CarrierInfo {
        id: "postnl",
        label: "PostNL",
        method: PollMethod::ConsumerEndpoint,
    },
    CarrierInfo {
        id: "evri",
        label: "Evri",
        method: PollMethod::NotPolled {
            reason: "no public tracking API, and the consumer site is behind bot protection",
        },
    },
    CarrierInfo {
        id: "yodel",
        label: "Yodel",
        method: PollMethod::NotPolled {
            reason: "no public tracking API, and the consumer site is behind bot protection",
        },
    },
    // InPost UK, which has absorbed Yodel. Its tracking page posts to
    // `inpost.co.uk/tracking/api` with a Cloudflare Turnstile token,
    // and the manage-parcel page wants the delivery postcode. The
    // unauthenticated ShipX tracking API only has Polish and Italian
    // instances (`api-shipx-{pl,it}.easypack24.net`), not a UK one.
    CarrierInfo {
        id: "inpost",
        label: "InPost",
        method: PollMethod::NotPolled {
            reason: "the tracking page needs a bot-protection token, and the public \
                     ShipX API does not cover the UK",
        },
    },
    CarrierInfo {
        id: "parcelforce",
        label: "Parcelforce",
        method: PollMethod::NotPolled {
            reason: "no public tracking API, and the consumer site is behind bot protection",
        },
    },
    // Amazon files a parcel per marketplace, and every one of them is
    // keyed on an order number rather than a tracking number. Amazon's
    // own tracker does answer unauthenticated -- `track.amazon.co.uk`
    // and Swiship both serve JSON to a bare GET -- but only for the
    // `TBA...` carrier numbers it assigns internally, which no order
    // confirmation or dispatch mail ever quotes. The order number and
    // the `shipmentId` from the mail are both rejected with
    // `TRACKING_ID_NOT_FOUND`, and the consumer order page needs a
    // signed-in session, so there is nothing to poll with.
    AMAZON_UK,
    amazon("amazon-de", "Amazon DE"),
    amazon("amazon-es", "Amazon ES"),
    amazon("amazon-fr", "Amazon FR"),
    amazon("amazon-it", "Amazon IT"),
    amazon("amazon-nl", "Amazon NL"),
    amazon("amazon-us", "Amazon US"),
    CarrierInfo {
        id: "bol",
        label: "bol.com",
        method: PollMethod::NotPolled {
            reason: "order pages sit behind a login, and there is no public tracking API",
        },
    },
];

/// Amazon's marketplaces differ only in label, so build their entries
/// from one place rather than restating the reason seven times.
const fn amazon(id: &'static str, label: &'static str) -> CarrierInfo {
    CarrierInfo {
        id,
        label,
        method: PollMethod::NotPolled {
            reason: "parcels are keyed on an order number, which only Amazon's \
                     signed-in order page will resolve",
        },
    }
}

/// Bare `amazon` is the UK store, matching `tracking_url`.
const AMAZON_UK: CarrierInfo = amazon("amazon-uk", "Amazon UK");

/// Look up a carrier by id, resolving `hermes` to `evri` the same way
/// the registry does.
pub fn info_for(carrier_id: &str) -> Option<&'static CarrierInfo> {
    let key = canonical_id(carrier_id);
    CARRIERS.iter().find(|c| c.id == key)
}

/// `hermes` is Evri's former name; extractors emit either. A bare
/// `amazon` means the UK store, as it does in `tracking_url`.
/// Colissimo is La Poste's parcel brand and tracked by the same API.
fn canonical_id(carrier_id: &str) -> &str {
    match carrier_id {
        "hermes" => "evri",
        "colissimo" => "laposte",
        "amazon" => "amazon-uk",
        other => other,
    }
}

/// A carrier we can ask about a tracking number.
#[async_trait::async_trait]
pub trait Carrier: Send + Sync {
    /// The canonical carrier id, matching `provider.@id` in the parcel
    /// record.
    fn id(&self) -> &str;

    /// Static facts about this carrier, from [`CARRIERS`].
    ///
    /// Deliberately not overridable: a carrier's polling method and
    /// credential requirements are described in one place, and every
    /// registered carrier has an entry there.
    fn info(&self) -> &'static CarrierInfo {
        info_for(self.id()).expect("registered carrier is missing from CARRIERS")
    }

    /// Fetch the current state of a tracking number.
    ///
    /// `Ok(None)` means the carrier has no record of this number yet --
    /// a normal state for a parcel whose label exists but which hasn't
    /// been scanned. Errors are transport or API failures.
    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>>;

    /// Whether this carrier needs the delivery postcode as well as the
    /// tracking number. The UK consumer couriers key their lookups on
    /// both, to stop arbitrary tracking numbers being enumerated.
    fn needs_postcode(&self) -> bool {
        false
    }

    /// Fetch with a delivery postcode. Carriers that don't need one
    /// ignore it and fall through to [`Carrier::track`].
    async fn track_with_postcode(
        &self,
        tracking_number: &str,
        postcode: &str,
    ) -> Result<Option<StatusUpdate>> {
        let _ = postcode;
        self.track(tracking_number).await
    }
}

/// The set of carriers configured with credentials, plus any
/// aggregators that cover multiple carriers.
#[derive(Default)]
pub struct Registry {
    carriers: HashMap<String, Box<dyn Carrier>>,
    aggregators: Vec<(Box<dyn Aggregator>, CoveredCarriers)>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, carrier: Box<dyn Carrier>) {
        self.carriers.insert(carrier.id().to_string(), carrier);
    }

    pub fn insert_aggregator(&mut self, aggregator: Box<dyn Aggregator>, covers: CoveredCarriers) {
        self.aggregators.push((aggregator, covers));
    }

    pub fn get(&self, carrier_id: &str) -> Option<&dyn Carrier> {
        self.carriers
            .get(canonical_id(carrier_id))
            .map(|c| c.as_ref())
    }

    pub fn is_empty(&self) -> bool {
        self.carriers.is_empty() && self.aggregators.is_empty()
    }

    pub fn ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.carriers.keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }

    /// Aggregators that would answer for a parcel whose canonical
    /// carrier id is `carrier_id`. Order is stable and matches
    /// insertion order, so fallback priority is predictable.
    pub fn aggregators_for(&self, carrier_id: &str) -> Vec<&dyn Aggregator> {
        let key = canonical_id(carrier_id);
        self.aggregators
            .iter()
            .filter(|(_, covers)| covers.covers(key))
            .map(|(a, _)| a.as_ref())
            .collect()
    }

    /// Ids of every registered aggregator, sorted.
    pub fn aggregator_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.aggregators.iter().map(|(a, _)| a.id()).collect();
        ids.sort_unstable();
        ids
    }

    /// Look an aggregator up by id.
    pub fn aggregator(&self, id: &str) -> Option<&dyn Aggregator> {
        self.aggregators
            .iter()
            .find(|(a, _)| a.id() == id)
            .map(|(a, _)| a.as_ref())
    }

    /// True when at least one aggregator is registered.
    pub fn has_aggregators(&self) -> bool {
        !self.aggregators.is_empty()
    }
}

/// Shared HTTP client construction. A timeout matters here: a carrier
/// API that hangs would otherwise stall the whole poll round.
pub fn build_client(carrier: &str) -> Result<reqwest::Client> {
    use anyhow::Context;
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("doorstep/", env!("CARGO_PKG_VERSION")))
        .build()
        .with_context(|| format!("building HTTP client for {carrier}"))
}

/// Trim a response body for an error message, so a carrier returning
/// an HTML error page doesn't dump a screenful into the log.
pub fn truncate(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}...")
}

/// Read a carrier's offset-less local time as a time in `tz`, with the
/// offset `tz` had then.
///
/// A time repeated when the clocks go back is taken as the earlier of
/// the two. One skipped when they go forward is read with the offset
/// from before the jump, which moves it forward by the gap, as
/// java.time does.
pub(crate) fn from_local_time(naive: NaiveDateTime, tz: Tz) -> DateTime<FixedOffset> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => dt.fixed_offset(),
        LocalResult::None => {
            let before = tz.offset_from_utc_datetime(&(naive - Duration::days(1)));
            let offset = Duration::seconds(before.fix().local_minus_utc().into());
            tz.from_utc_datetime(&(naive - offset)).fixed_offset()
        }
    }
}

/// Normalise a carrier's country field to an ISO 3166-1 alpha-2 code,
/// which is all the geocoder can use. Anything else is logged and
/// dropped: it is only a hint, and the town name still stands.
pub fn country_code(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.len() == 2 && raw.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Some(raw.to_ascii_uppercase());
    }
    tracing::debug!(
        country = raw,
        "ignoring country that is not an ISO alpha-2 code"
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(raw: &str, tz: Tz) -> String {
        let naive = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M").unwrap();
        from_local_time(naive, tz).to_rfc3339()
    }

    #[test]
    fn local_time_follows_summer_time() {
        let tz = Tz::Europe__Stockholm;
        assert_eq!(local("2026-01-15 10:00", tz), "2026-01-15T10:00:00+01:00");
        assert_eq!(local("2026-07-15 10:00", tz), "2026-07-15T10:00:00+02:00");
    }

    #[test]
    fn local_time_in_the_repeated_hour_is_the_earlier() {
        // Clocks go back from 03:00 CEST to 02:00 CET on 25 October 2026.
        let tz = Tz::Europe__Stockholm;
        assert_eq!(local("2026-10-25 02:30", tz), "2026-10-25T02:30:00+02:00");
        assert_eq!(local("2026-10-25 03:00", tz), "2026-10-25T03:00:00+01:00");
    }

    #[test]
    fn local_time_in_the_skipped_hour_moves_forward() {
        // Clocks go forward from 01:00 GMT to 02:00 BST on 29 March 2026,
        // so 01:30 never happens; it is read as 02:30 BST.
        let tz = Tz::Europe__London;
        assert_eq!(local("2026-03-29 00:59", tz), "2026-03-29T00:59:00+00:00");
        assert_eq!(local("2026-03-29 01:30", tz), "2026-03-29T02:30:00+01:00");
        assert_eq!(local("2026-03-29 02:00", tz), "2026-03-29T02:00:00+01:00");
    }

    #[test]
    fn country_code_accepts_only_alpha_2() {
        assert_eq!(country_code(Some(" de ")), Some("DE".to_string()));
        assert_eq!(country_code(Some("")), None);
        assert_eq!(country_code(Some("UNITED KINGDOM")), None);
        assert_eq!(country_code(Some("D1")), None);
        assert_eq!(country_code(None), None);
    }

    /// A config with every credentialed carrier filled in, so
    /// `build_registry` yields the full set. Secrets have to exist on
    /// disk: the clients read them at construction.
    fn config_with_all_carriers() -> (tempfile::TempDir, crate::config::Config) {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("secret");
        std::fs::write(&secret, "s3cret").unwrap();
        let toml = format!(
            r#"
            parcels_dir = "{dir}"

            [royal_mail]
            client_id = "rm"
            client_secret_file = "{s}"

            [dhl]
            api_key_file = "{s}"

            [ups]
            client_id = "ups"
            client_secret_file = "{s}"

            [fedex]
            client_id = "fx"
            client_secret_file = "{s}"

            [usps]
            client_id = "us"
            client_secret_file = "{s}"

            [postnord]
            api_key_file = "{s}"

            [laposte]
            api_key_file = "{s}"

            [track17]
            api_key_file = "{s}"
            "#,
            dir = tmp.path().display(),
            s = secret.display(),
        );
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, toml).unwrap();
        let config = crate::config::Config::load(&path).unwrap();
        (tmp, config)
    }

    struct Stub(&'static str);

    #[async_trait::async_trait]
    impl Carrier for Stub {
        fn id(&self) -> &str {
            self.0
        }
        async fn track(&self, _: &str) -> Result<Option<StatusUpdate>> {
            Ok(None)
        }
    }

    #[test]
    fn registry_carriers_are_described() {
        // Carrier::info() looks each registered carrier up in
        // CARRIERS and panics if it is absent. Build the real
        // registry with every credentialed carrier configured, so a
        // new carrier added without a table entry fails here rather
        // than when someone opens its detail page.
        let (_tmp, config) = config_with_all_carriers();
        let registry = build_registry(&config).unwrap();
        for id in registry.ids() {
            let info = info_for(id).unwrap_or_else(|| panic!("{id} is missing from CARRIERS"));
            assert_eq!(info.id, id);
            assert!(
                info.method.is_polled(),
                "{id} is registered but described as not polled"
            );
        }
    }

    #[test]
    fn every_offered_carrier_is_described() {
        // The add-parcel dropdown and this table are separate lists,
        // and drifted: Amazon and bol.com were offered in the form but
        // absent here, so their detail pages claimed doorstep had
        // never heard of them.
        for (id, _) in crate::tracking_url::KNOWN_CARRIERS {
            assert!(
                info_for(id).is_some(),
                "{id} is offered in the add form but missing from CARRIERS"
            );
        }
    }

    #[test]
    fn table_ids_are_unique_and_canonical() {
        let mut seen = std::collections::HashSet::new();
        for c in CARRIERS {
            assert!(seen.insert(c.id), "duplicate entry for {}", c.id);
            assert_eq!(c.id, canonical_id(c.id), "{} is an alias, not an id", c.id);
            assert!(!c.label.is_empty());
        }
    }

    #[test]
    fn dhl_key_registers_both_dhl_clients() {
        let (_tmp, config) = config_with_all_carriers();
        let registry = build_registry(&config).unwrap();
        assert_eq!(registry.get("dhl").unwrap().id(), "dhl");
        assert_eq!(registry.get("dhl-paket").unwrap().id(), "dhl-paket");
        assert_eq!(registry.get("dhl-paket").unwrap().info().label, "DHL Paket");
    }

    #[test]
    fn info_for_resolves_hermes_to_evri() {
        assert_eq!(info_for("hermes").unwrap().id, "evri");
        assert_eq!(info_for("moon-post"), None);
    }

    #[test]
    fn colissimo_resolves_to_laposte() {
        assert_eq!(info_for("colissimo").unwrap().id, "laposte");
        let mut registry = Registry::new();
        registry.insert(Box::new(Stub("laposte")));
        assert_eq!(registry.get("colissimo").unwrap().id(), "laposte");
    }

    #[test]
    fn unpolled_carriers_carry_a_reason() {
        // The detail view shows this text verbatim, so an empty one
        // would render as a bare "Not polled:".
        for c in CARRIERS {
            if let PollMethod::NotPolled { reason } = c.method {
                assert!(!reason.is_empty(), "{} has no reason", c.id);
            }
        }
    }

    #[test]
    fn amazon_marketplaces_are_known_but_not_polled() {
        // Amazon is the bulk of a typical parcels directory, so a
        // missing entry showed on most detail pages as "not a carrier
        // doorstep knows about" rather than saying why it isn't polled.
        for id in [
            "amazon-uk",
            "amazon-de",
            "amazon-es",
            "amazon-fr",
            "amazon-it",
            "amazon-nl",
            "amazon-us",
        ] {
            let info = info_for(id).unwrap_or_else(|| panic!("{id} is missing from CARRIERS"));
            assert_eq!(info.id, id);
            assert!(!info.method.is_polled(), "{id} claims to be polled");
        }
        assert_eq!(info_for("amazon-uk").unwrap().label, "Amazon UK");
    }

    #[test]
    fn info_for_resolves_bare_amazon_to_the_uk_store() {
        // mailsift falls back to a bare `amazon` for locales it has no
        // mapping for; tracking_url treats that as the UK store too.
        assert_eq!(info_for("amazon").unwrap().id, "amazon-uk");
    }

    #[test]
    fn bol_is_known_but_not_polled() {
        let bol = info_for("bol").unwrap();
        assert_eq!(bol.label, "bol.com");
        assert!(!bol.method.is_polled());
    }

    #[test]
    fn evri_is_known_but_not_polled() {
        let evri = info_for("evri").unwrap();
        assert_eq!(evri.label, "Evri");
        assert!(!evri.method.is_polled());
    }

    #[test]
    fn empty_registry() {
        let registry = Registry::new();
        assert!(registry.is_empty());
        assert!(registry.get("dhl").is_none());
        assert_eq!(registry.ids(), Vec::<&str>::new());
    }

    #[test]
    fn insert_and_get() {
        let mut registry = Registry::new();
        registry.insert(Box::new(Stub("dhl")));
        registry.insert(Box::new(Stub("ups")));
        assert!(!registry.is_empty());
        assert_eq!(registry.get("dhl").unwrap().id(), "dhl");
        assert!(registry.get("fedex").is_none());
        // ids() is sorted, so log output is stable.
        assert_eq!(registry.ids(), vec!["dhl", "ups"]);
    }

    #[test]
    fn hermes_resolves_to_evri() {
        // Extractors emit either name for the same carrier.
        let mut registry = Registry::new();
        registry.insert(Box::new(Stub("evri")));
        assert_eq!(registry.get("hermes").unwrap().id(), "evri");
        assert_eq!(registry.get("evri").unwrap().id(), "evri");
    }

    #[test]
    fn reinserting_replaces() {
        let mut registry = Registry::new();
        registry.insert(Box::new(Stub("dhl")));
        registry.insert(Box::new(Stub("dhl")));
        assert_eq!(registry.ids(), vec!["dhl"]);
    }

    struct StubAggregator(&'static str);

    #[async_trait::async_trait]
    impl Aggregator for StubAggregator {
        fn id(&self) -> &str {
            self.0
        }
        fn batch_size(&self) -> usize {
            10
        }
        async fn fetch_many<'a>(
            &self,
            _: &[AggregatorQuery<'a>],
        ) -> Result<HashMap<String, AggregatorOutcome>> {
            Ok(HashMap::new())
        }
    }

    #[test]
    fn aggregators_are_offered_for_every_carrier_when_covers_is_all() {
        let mut registry = Registry::new();
        registry.insert_aggregator(Box::new(StubAggregator("t17")), CoveredCarriers::All);
        assert_eq!(registry.aggregators_for("evri").len(), 1);
        assert_eq!(registry.aggregators_for("royal-mail").len(), 1);
        assert!(registry.has_aggregators());
        assert_eq!(registry.aggregator_ids(), vec!["t17"]);
    }

    #[test]
    fn aggregators_with_a_carrier_set_are_offered_only_for_those() {
        let mut registry = Registry::new();
        registry.insert_aggregator(
            Box::new(StubAggregator("some-eu-service")),
            CoveredCarriers::Set(vec!["evri".into(), "yodel".into()]),
        );
        assert_eq!(registry.aggregators_for("evri").len(), 1);
        assert!(registry.aggregators_for("royal-mail").is_empty());
    }

    #[test]
    fn aggregators_see_hermes_as_evri() {
        // Carrier lookup canonicalises before matching, so an
        // aggregator advertising evri should answer for a hermes
        // parcel too.
        let mut registry = Registry::new();
        registry.insert_aggregator(
            Box::new(StubAggregator("t17")),
            CoveredCarriers::Set(vec!["evri".into()]),
        );
        assert_eq!(registry.aggregators_for("hermes").len(), 1);
    }

    #[test]
    fn a_registry_with_only_aggregators_is_not_empty() {
        let mut registry = Registry::new();
        registry.insert_aggregator(Box::new(StubAggregator("t17")), CoveredCarriers::All);
        assert!(!registry.is_empty());
        assert_eq!(registry.ids(), Vec::<&str>::new());
    }

    #[tokio::test]
    async fn track_with_postcode_defaults_to_track() {
        // A carrier that doesn't need a postcode must ignore one.
        let stub = Stub("dhl");
        assert!(!stub.needs_postcode());
        assert!(
            stub.track_with_postcode("X", "CB1 2AB")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn truncate_shortens_long_bodies() {
        assert_eq!(truncate("short", 20), "short");
        assert_eq!(truncate("  padded  ", 20), "padded");
        assert_eq!(truncate("abcdefghij", 5), "abcde...");
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        // Slicing by byte would panic mid-character here.
        assert_eq!(
            truncate("\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}", 3),
            "\u{e9}\u{e9}\u{e9}..."
        );
    }

    #[test]
    fn client_builds_with_a_user_agent() {
        assert!(build_client("test").is_ok());
    }
}

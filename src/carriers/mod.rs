//! Carrier tracking clients.
//!
//! Each carrier gets a [`Carrier`] implementation that turns a tracking
//! number into a [`StatusUpdate`]. The carrier ids match the ones
//! mailsift extractors emit in `provider.@id` (`royal-mail`, `dhl`,
//! `ups`, ...), so a parcel record routes to a client without any
//! translation table.
//!
//! Coverage is uneven, because carrier APIs are. Royal Mail, DHL, UPS,
//! FedEx and USPS have real APIs and get real clients. DPD has no
//! published API but does have an unauthenticated endpoint behind its
//! consumer site, which `dpd` uses on an opt-in basis. Evri,
//! Parcelforce and Yodel have neither: their tracking pages are
//! JavaScript shells behind bot protection, so parcels from those
//! keep whatever status their emails gave them and the dashboard
//! links to the carrier's own tracking page.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use arc_swap::ArcSwap;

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

pub mod dhl;
pub mod dpd;
pub mod fedex;
pub mod oauth;
pub mod postnl;
pub mod royal_mail;
pub mod ups;
pub mod usps;

/// A carrier we can ask about a tracking number.
#[async_trait::async_trait]
pub trait Carrier: Send + Sync {
    /// The canonical carrier id, matching `provider.@id` in the parcel
    /// record.
    fn id(&self) -> &str;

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

/// The set of carriers configured with credentials.
#[derive(Default)]
pub struct Registry {
    carriers: HashMap<String, Box<dyn Carrier>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, carrier: Box<dyn Carrier>) {
        self.carriers.insert(carrier.id().to_string(), carrier);
    }

    pub fn get(&self, carrier_id: &str) -> Option<&dyn Carrier> {
        // `hermes` is Evri's former name; extractors emit either.
        let key = match carrier_id {
            "hermes" => "evri",
            other => other,
        };
        self.carriers.get(key).map(|c| c.as_ref())
    }

    pub fn is_empty(&self) -> bool {
        self.carriers.is_empty()
    }

    pub fn ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.carriers.keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }
}

/// Shared HTTP client construction. A timeout matters here: a carrier
/// API that hangs would otherwise stall the whole poll round.
pub fn build_client(carrier: &str) -> Result<reqwest::Client> {
    use anyhow::Context;
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(concat!("mailroom/", env!("CARGO_PKG_VERSION")))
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

#[cfg(test)]
mod tests {
    use super::*;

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

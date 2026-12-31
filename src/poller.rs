//! The polling loop.
//!
//! Every `poll_interval`, rescan the parcels directory and ask each
//! parcel's carrier where it is. Parcels that have been delivered or
//! returned are skipped: their state is terminal, so polling them
//! spends API quota to learn nothing.
//!
//! Aggregators run as a second pass per round. For each registered
//! aggregator, the parcels whose native answer was either absent or
//! missing a location / expected arrival / event text are batched
//! into one call. The aggregator's answer is used standalone for
//! parcels without a native answer and merged (with per-field
//! provenance) with any native answer that exists.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::Utc;
use chrono_tz::Tz;
use tracing::{debug, info, warn};

use crate::carriers::{AggregatorOutcome, AggregatorQuery, Registry, SharedRegistry};
use crate::geocode::Geocoder;
use crate::notify::Notifier;
use crate::parcel::{Parcel, StatusUpdate, apply_update, local_now};
use crate::store::Store;

/// Pause between individual carrier requests within a round, so a
/// backlog of parcels doesn't arrive at the carrier as a burst.
const REQUEST_SPACING: Duration = Duration::from_millis(500);

/// Owned query values for the aggregator pass. Kept separate from
/// `AggregatorQuery<'_>` so the borrow on `pending` can be released
/// before the aggregator's reply mutates it.
struct QuerySpec {
    tracking_number: String,
    carrier_hint: String,
    postcode: Option<String>,
}

/// What a refresh did to a parcel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// The record changed and was written back.
    Updated,
    /// The carrier answered but had nothing new to say.
    Unchanged,
    /// The carrier has no record for this tracking number yet.
    NoRecord,
    /// The parcel has no carrier id, so we don't know who to ask.
    NoCarrier,
    /// A carrier client for this id isn't configured.
    CarrierNotConfigured,
    /// The carrier needs a delivery postcode and neither the record nor
    /// the configuration supplies one.
    PostcodeRequired,
}

/// Poll one parcel now, writing any change back to the store.
///
/// Shared between the periodic poller and the manual refresh in the
/// web UI, so the two follow identical rules for skipping, retrying and
/// history-appending. The manual refresh also consults aggregators,
/// matching what the periodic poller would do for the same parcel.
///
/// `default_postcode` is used for carriers that need a postcode when the
/// record doesn't carry one. Most parcels go to the user's own address,
/// and a wrong guess just gets "no record" back from the carrier.
///
/// The poll is recorded with `tz`'s offset.
pub async fn refresh_parcel(
    store: &Store,
    carriers: &Registry,
    notifier: Option<&Notifier>,
    parcel: &Parcel,
    default_postcode: Option<&str>,
    call_stats: &crate::call_stats::CallStats,
    tz: Tz,
) -> anyhow::Result<RefreshOutcome> {
    let NativeFetch { outcome, update } =
        fetch_native(carriers, parcel, default_postcode, call_stats).await?;
    // The outcome short-circuits before we ever reached a carrier, so
    // there is no aggregator pass to add to it.
    match outcome {
        NativeOutcome::Fetched => {}
        NativeOutcome::NoCarrier => return Ok(RefreshOutcome::NoCarrier),
        NativeOutcome::CarrierNotConfigured => {
            // Aggregators still have a shot at this parcel if any of
            // them cover its carrier; without one, fall through to
            // the aggregator pass with an empty native answer.
            if !carriers.has_aggregators() {
                return Ok(RefreshOutcome::CarrierNotConfigured);
            }
        }
        NativeOutcome::PostcodeRequired => return Ok(RefreshOutcome::PostcodeRequired),
    }
    let enriched = run_aggregators_for_parcel(carriers, parcel, update.clone(), call_stats).await;
    apply_refresh(store, notifier, parcel, enriched.or(update), tz).await
}

enum NativeOutcome {
    Fetched,
    NoCarrier,
    CarrierNotConfigured,
    PostcodeRequired,
}

struct NativeFetch {
    outcome: NativeOutcome,
    update: Option<StatusUpdate>,
}

/// Ask the native carrier for a parcel, if there is one and it is
/// polled. Returns the outcome classification alongside any update, so
/// the caller can decide whether to fall through to aggregators.
///
/// Records the call against `call_stats` so the stats page can show
/// which carriers are being reached. A "no record yet" from a carrier
/// counts as a successful call: the carrier answered.
async fn fetch_native(
    carriers: &Registry,
    parcel: &Parcel,
    default_postcode: Option<&str>,
    call_stats: &crate::call_stats::CallStats,
) -> anyhow::Result<NativeFetch> {
    let Some(carrier_id) = parcel.carrier_id.as_deref() else {
        debug!(tracking = %parcel.tracking_number, "no carrier id; skipping");
        return Ok(NativeFetch {
            outcome: NativeOutcome::NoCarrier,
            update: None,
        });
    };
    let Some(carrier) = carriers.get(carrier_id) else {
        debug!(
            tracking = %parcel.tracking_number,
            carrier = carrier_id,
            "no client configured for carrier; aggregators may still cover it"
        );
        return Ok(NativeFetch {
            outcome: NativeOutcome::CarrierNotConfigured,
            update: None,
        });
    };

    // Carriers like DPD key their lookup on the delivery postcode
    // as well as the tracking number. Without one we can't ask.
    let lookup = if carrier.needs_postcode() {
        let Some(postcode) = parcel.postcode.as_deref().or(default_postcode) else {
            debug!(
                tracking = %parcel.tracking_number,
                carrier = carrier_id,
                "carrier needs a delivery postcode; record has none and no default is set"
            );
            return Ok(NativeFetch {
                outcome: NativeOutcome::PostcodeRequired,
                update: None,
            });
        };
        carrier
            .track_with_postcode(parcel.tracking_number.as_str(), postcode)
            .await
    } else {
        carrier.track(parcel.tracking_number.as_str()).await
    };
    let now = Utc::now();
    match &lookup {
        Ok(_) => {
            call_stats.record_success(carrier_id, crate::call_stats::SourceKind::Carrier, 1, now)
        }
        Err(_) => {
            call_stats.record_failure(carrier_id, crate::call_stats::SourceKind::Carrier, 1, now)
        }
    }
    Ok(NativeFetch {
        outcome: NativeOutcome::Fetched,
        update: lookup?,
    })
}

/// Ask aggregators about one parcel. Only the first covering
/// aggregator with data wins.
///
/// Skipped entirely when the parcel's native carrier is configured:
/// a configured carrier owns its parcels, and an aggregator call for
/// a Royal Mail parcel would spend quota for no gain. A missing
/// native answer from a configured carrier means "nothing happened
/// yet", not "ask someone else".
async fn run_aggregators_for_parcel(
    carriers: &Registry,
    parcel: &Parcel,
    native: Option<StatusUpdate>,
    call_stats: &crate::call_stats::CallStats,
) -> Option<StatusUpdate> {
    if native.is_some() {
        return native;
    }
    let Some(carrier_id) = parcel.carrier_id.as_deref() else {
        return native;
    };
    if carriers.get(carrier_id).is_some() {
        return native;
    }
    let aggregators = carriers.aggregators_for(carrier_id);
    if aggregators.is_empty() {
        return native;
    }
    let query = AggregatorQuery {
        tracking_number: parcel.tracking_number.as_str(),
        carrier_hint: Some(carrier_id),
        postcode: parcel.postcode.as_deref(),
    };
    let mut current = native;
    for agg in aggregators {
        let result = agg.fetch_many(&[query]).await;
        let now = Utc::now();
        match result {
            Ok(mut results) => {
                call_stats.record_success(
                    agg.id(),
                    crate::call_stats::SourceKind::Aggregator,
                    1,
                    now,
                );
                let Some(outcome) = results.remove(parcel.tracking_number.as_str()) else {
                    continue;
                };
                if let AggregatorOutcome::Data(update) = outcome {
                    current = Some(update);
                    // The first aggregator with data wins.
                    break;
                }
            }
            Err(e) => {
                call_stats.record_failure(
                    agg.id(),
                    crate::call_stats::SourceKind::Aggregator,
                    1,
                    now,
                );
                warn!(
                    tracking = %parcel.tracking_number,
                    aggregator = agg.id(),
                    error = %e,
                    "aggregator failed"
                );
            }
        }
    }
    current
}

/// Apply an update to a parcel and write the result. Factored out so
/// the manual-refresh and batched-poll paths share the same write
/// semantics.
async fn apply_refresh(
    store: &Store,
    notifier: Option<&Notifier>,
    parcel: &Parcel,
    update: Option<StatusUpdate>,
    tz: Tz,
) -> anyhow::Result<RefreshOutcome> {
    let Some(update) = update else {
        debug!(
            tracking = %parcel.tracking_number,
            "no native or aggregator record yet"
        );
        return Ok(RefreshOutcome::NoRecord);
    };
    if !update.is_novel(parcel) {
        debug!(tracking = %parcel.tracking_number, "no change since last poll");
        return Ok(RefreshOutcome::Unchanged);
    }
    let document = apply_update(parcel, &update, local_now(tz));
    store.write(&parcel.path, &document)?;
    info!(
        tracking = %parcel.tracking_number,
        status = update.status.as_str(),
        source = %update.source,
        "parcel status updated"
    );
    if let Some(notifier) = notifier {
        notifier.notify(parcel, &update).await;
    }
    Ok(RefreshOutcome::Updated)
}

pub struct Poller {
    store: Arc<Store>,
    carriers: SharedRegistry,
    notifier: Option<Arc<Notifier>>,
    interval: Duration,
    default_postcode: Option<String>,
    stale_after_days: i64,
    call_stats: crate::call_stats::CallStats,
    geocoder: Option<Arc<Geocoder>>,
    timezone: Tz,
}

impl Poller {
    pub fn new(
        store: Arc<Store>,
        carriers: SharedRegistry,
        notifier: Option<Arc<Notifier>>,
        interval: Duration,
    ) -> Self {
        Self {
            store,
            carriers,
            notifier,
            interval,
            default_postcode: None,
            stale_after_days: crate::config::DEFAULT_STALE_AFTER_DAYS,
            call_stats: crate::call_stats::CallStats::new(),
            geocoder: None,
            timezone: Tz::UTC,
        }
    }

    /// Record polls with this zone's offset.
    pub fn with_timezone(mut self, tz: Tz) -> Self {
        self.timezone = tz;
        self
    }

    /// Geocode the latest location of every parcel in flight after each
    /// round, for the map.
    pub fn with_geocoder(mut self, geocoder: Option<Arc<Geocoder>>) -> Self {
        self.geocoder = geocoder;
        self
    }

    /// Stop polling parcels that have had no news for this many days;
    /// see [`Parcel::is_stale`].
    pub fn with_stale_after_days(mut self, days: i64) -> Self {
        self.stale_after_days = days;
        self
    }

    /// Postcode to try for records that lack one; see [`refresh_parcel`].
    pub fn with_default_postcode(mut self, postcode: Option<String>) -> Self {
        self.default_postcode = postcode;
        self
    }

    /// Share this poller's counters with other callers (the manual
    /// refresh button, the stats page). All reads and writes go
    /// through the same underlying map.
    pub fn with_call_stats(mut self, call_stats: crate::call_stats::CallStats) -> Self {
        self.call_stats = call_stats;
        self
    }

    /// Poll forever. Returns when the process is asked to stop.
    pub async fn run(self) {
        let mut ticker = tokio::time::interval(self.interval);
        // A missed tick means a round overran; skip it rather than
        // running rounds back to back to catch up.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => self.poll_round().await,
                _ = tokio::signal::ctrl_c() => {
                    info!("poller stopping");
                    return;
                }
            }
        }
    }

    /// One pass over every active parcel.
    ///
    /// Native carriers are asked one-by-one, with a short pause
    /// between requests; aggregators are asked once per batch, so a
    /// backlog of parcels from the same aggregator costs one HTTP
    /// call rather than one per parcel. A failure against one parcel
    /// (or one aggregator) is logged and the round continues: one
    /// service being down shouldn't stop us updating parcels from the
    /// others.
    pub async fn poll_round(&self) {
        let started = std::time::Instant::now();
        match self.poll_parcels().await {
            Ok(()) => self.call_stats.record_round(Utc::now(), started.elapsed()),
            Err(e) => warn!(error = %format!("{e:#}"), "poll round failed"),
        }
        // TODO: once ntfy support (#23) lands, notify about parcels whose
        // Parcel::pickup_urgency() is DueSoon, remembering which have
        // already been notified so each deadline is announced once.
        if let Some(geocoder) = &self.geocoder {
            self.geocode_locations(geocoder).await;
        }
    }

    /// Look up where parcels in flight were last seen, after the
    /// carriers have had their say. Done here rather than when the map
    /// is viewed, since at one request a second a backlog of new
    /// locations would hold up the page.
    async fn geocode_locations(&self, geocoder: &Geocoder) {
        let parcels = match self.store.load_all() {
            Ok(parcels) => parcels,
            Err(e) => {
                warn!(error = %e, "geocoding skipped: cannot read parcels dir");
                return;
            }
        };
        let now = Utc::now();
        let in_flight: Vec<&Parcel> = parcels
            .iter()
            .filter(|p| p.is_in_flight(now, self.stale_after_days))
            .collect();
        geocoder.resolve_parcels(&in_flight).await;
    }

    async fn poll_parcels(&self) -> anyhow::Result<()> {
        let parcels = self.store.load_all().context("reading parcels dir")?;

        let now = Utc::now();
        let active: Vec<Parcel> = parcels
            .into_iter()
            .filter(|p| p.is_in_flight(now, self.stale_after_days))
            .collect();
        if active.is_empty() {
            debug!("no active parcels to poll");
            return Ok(());
        }
        info!(count = active.len(), "polling active parcels");

        // Snapshot the current registry once per round: a settings-panel
        // swap mid-round shouldn't split the round across two versions.
        let carriers = self.carriers.load();
        // Hold each parcel's native update in memory through the
        // aggregator pass. Parcels with nothing to ask (no carrier id
        // at all) stay out of the map.
        let mut pending: HashMap<String, (Parcel, Option<StatusUpdate>)> = HashMap::new();
        for parcel in active {
            let fetch = match fetch_native(
                &carriers,
                &parcel,
                self.default_postcode.as_deref(),
                &self.call_stats,
            )
            .await
            {
                Ok(fetch) => fetch,
                Err(e) => {
                    warn!(
                        tracking = %parcel.tracking_number,
                        error = %e,
                        "native carrier failed"
                    );
                    // A native failure doesn't rule out aggregators,
                    // so keep the parcel in the pending map with no
                    // native update.
                    NativeFetch {
                        outcome: NativeOutcome::Fetched,
                        update: None,
                    }
                }
            };
            // Parcels whose carrier needs a postcode we don't have,
            // or that have no carrier id at all, are dropped from the
            // round: aggregators wouldn't know what to ask for either.
            let include = matches!(
                fetch.outcome,
                NativeOutcome::Fetched | NativeOutcome::CarrierNotConfigured
            );
            if include {
                pending.insert(
                    parcel.tracking_number.as_str().to_string(),
                    (parcel, fetch.update),
                );
            }
            tokio::time::sleep(REQUEST_SPACING).await;
        }

        self.run_aggregator_pass(&carriers, &mut pending).await;

        let mut updated = 0usize;
        let polled = pending.len();
        for (_, (parcel, update)) in pending {
            match apply_refresh(
                &self.store,
                self.notifier.as_deref(),
                &parcel,
                update,
                self.timezone,
            )
            .await
            {
                Ok(RefreshOutcome::Updated) => updated += 1,
                Ok(_) => {}
                Err(e) => warn!(
                    tracking = %parcel.tracking_number,
                    error = %e,
                    "writing parcel failed"
                ),
            }
        }
        info!(polled, updated, "poll round complete");
        Ok(())
    }

    /// Ask each aggregator about the parcels it covers that still
    /// have gaps. Batched: one HTTP call per aggregator per round,
    /// not one per parcel.
    async fn run_aggregator_pass(
        &self,
        carriers: &Registry,
        pending: &mut HashMap<String, (Parcel, Option<StatusUpdate>)>,
    ) {
        if !carriers.has_aggregators() {
            return;
        }
        for aggregator_id in carriers.aggregator_ids() {
            let Some(aggregator) = carriers.aggregator(aggregator_id) else {
                continue;
            };
            // Owned specs so the immutable borrow on `pending` ends
            // before we start mutating it with the aggregator's
            // replies. The borrowed `AggregatorQuery<'_>` values are
            // built per-chunk from these.
            let specs: Vec<QuerySpec> = pending
                .values()
                .filter_map(|(parcel, native)| {
                    let carrier_id = parcel.carrier_id.as_deref()?;
                    // A configured native carrier owns its parcels.
                    // Spending aggregator quota on them would be
                    // wasted: their native answer is authoritative,
                    // and a "no record yet" from Royal Mail should
                    // not be re-asked from 17track.
                    if carriers.get(carrier_id).is_some() {
                        return None;
                    }
                    // Only ask when the native pass left nothing to
                    // work with -- i.e. no native carrier was
                    // configured and the parcel is still blank.
                    if native.is_some() {
                        return None;
                    }
                    if !carriers
                        .aggregators_for(carrier_id)
                        .iter()
                        .any(|a| a.id() == aggregator_id)
                    {
                        return None;
                    }
                    Some(QuerySpec {
                        tracking_number: parcel.tracking_number.as_str().to_string(),
                        carrier_hint: carrier_id.to_string(),
                        postcode: parcel.postcode.clone(),
                    })
                })
                .collect();
            if specs.is_empty() {
                continue;
            }
            let batch_size = aggregator.batch_size().max(1);
            for chunk in specs.chunks(batch_size) {
                let places: Vec<AggregatorQuery<'_>> = chunk
                    .iter()
                    .map(|s| AggregatorQuery {
                        tracking_number: &s.tracking_number,
                        carrier_hint: Some(&s.carrier_hint),
                        postcode: s.postcode.as_deref(),
                    })
                    .collect();
                let batch_parcels = places.len() as u64;
                let result = aggregator.fetch_many(&places).await;
                let now = Utc::now();
                let results = match result {
                    Ok(r) => {
                        self.call_stats.record_success(
                            aggregator_id,
                            crate::call_stats::SourceKind::Aggregator,
                            batch_parcels,
                            now,
                        );
                        r
                    }
                    Err(e) => {
                        self.call_stats.record_failure(
                            aggregator_id,
                            crate::call_stats::SourceKind::Aggregator,
                            batch_parcels,
                            now,
                        );
                        warn!(
                            aggregator = aggregator_id,
                            error = %e,
                            "aggregator batch failed"
                        );
                        break;
                    }
                };
                for (number, outcome) in results {
                    let AggregatorOutcome::Data(update) = outcome else {
                        continue;
                    };
                    if let Some((_, native_slot)) = pending.get_mut(&number) {
                        // The spec filter above only passes parcels
                        // with no native answer, so this always
                        // replaces None.
                        *native_slot = Some(update);
                    }
                }
                tokio::time::sleep(REQUEST_SPACING).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::anyhow;
    use chrono::{DateTime, NaiveDate};
    use serde_json::{Value, json};

    use crate::carriers::Carrier;
    use crate::parcel::{DeliveryStatus, StatusUpdate};

    /// A carrier that returns a canned answer and records what it was
    /// asked about.
    struct StubCarrier {
        id: &'static str,
        answer: Mutex<Option<std::result::Result<Option<StatusUpdate>, String>>>,
        calls: AtomicUsize,
        seen_postcode: Mutex<Option<String>>,
        needs_postcode: bool,
    }

    impl StubCarrier {
        fn returning(id: &'static str, update: Option<StatusUpdate>) -> Arc<Self> {
            Arc::new(Self {
                id,
                answer: Mutex::new(Some(Ok(update))),
                calls: AtomicUsize::new(0),
                seen_postcode: Mutex::new(None),
                needs_postcode: false,
            })
        }

        fn failing(id: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                answer: Mutex::new(Some(Err("carrier is down".into()))),
                calls: AtomicUsize::new(0),
                seen_postcode: Mutex::new(None),
                needs_postcode: false,
            })
        }

        fn needing_postcode(id: &'static str, update: Option<StatusUpdate>) -> Arc<Self> {
            Arc::new(Self {
                id,
                answer: Mutex::new(Some(Ok(update))),
                calls: AtomicUsize::new(0),
                seen_postcode: Mutex::new(None),
                needs_postcode: true,
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn answer(&self) -> anyhow::Result<Option<StatusUpdate>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.answer.lock().unwrap().clone() {
                Some(Ok(update)) => Ok(update),
                Some(Err(message)) => Err(anyhow!(message)),
                None => Ok(None),
            }
        }
    }

    #[async_trait::async_trait]
    impl Carrier for Arc<StubCarrier> {
        fn id(&self) -> &str {
            self.id
        }

        async fn track(&self, _tracking_number: &str) -> anyhow::Result<Option<StatusUpdate>> {
            self.answer()
        }

        fn needs_postcode(&self) -> bool {
            self.needs_postcode
        }

        async fn track_with_postcode(
            &self,
            _tracking_number: &str,
            postcode: &str,
        ) -> anyhow::Result<Option<StatusUpdate>> {
            *self.seen_postcode.lock().unwrap() = Some(postcode.to_string());
            self.answer()
        }
    }

    fn update(status: DeliveryStatus, source: &str) -> StatusUpdate {
        StatusUpdate {
            status,
            description: Some(format!("{} per carrier", status.as_str())),
            location: Some("Cambridge".into()),
            source: source.to_string(),
            ..Default::default()
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        store: Arc<Store>,
    }

    impl Fixture {
        fn with(records: &[(&str, Value)]) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            for (name, body) in records {
                std::fs::write(
                    tmp.path().join(format!("{name}.json")),
                    serde_json::to_vec_pretty(body).unwrap(),
                )
                .unwrap();
            }
            let store = Arc::new(Store::new(tmp.path().to_path_buf()));
            Self { _tmp: tmp, store }
        }

        fn record(&self, tracking: &str) -> Value {
            self.store
                .load(&crate::parcel::TrackingNumber::try_new(tracking).unwrap())
                .unwrap()
                .unwrap()
                .raw
        }

        /// Fixtures carry fixed dates, so don't let them age out.
        fn poller(&self, carriers: Registry) -> Poller {
            Poller::new(
                Arc::clone(&self.store),
                crate::carriers::shared(carriers),
                None,
                Duration::from_secs(3600),
            )
            .with_stale_after_days(100_000)
        }
    }

    fn registry_with(carrier: Arc<StubCarrier>) -> Registry {
        let mut registry = Registry::new();
        registry.insert(Box::new(carrier));
        registry
    }

    #[tokio::test]
    async fn the_round_geocodes_where_parcels_in_flight_were_last_seen() {
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("q", "Bonn"))
            .and(query_param("countrycodes", "de"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!([{"lat": "50.7", "lon": "7.1"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let fixture = Fixture::with(&[
            (
                "TQ1",
                json!({
                    "trackingNumber": "TQ1",
                    "deliveryStatus": "OnItsWay",
                    "receivedAt": "2026-08-01T09:00:00Z",
                    "history": [{"deliveryStatus": "OnItsWay", "location": "Bonn",
                                 "addressCountry": "DE"}]
                }),
            ),
            (
                "TQ2",
                json!({
                    "trackingNumber": "TQ2",
                    "deliveryStatus": "Delivered",
                    "receivedAt": "2026-08-01T09:00:00Z",
                    "history": [{"deliveryStatus": "Delivered", "location": "Berlin"}]
                }),
            ),
        ]);
        let cache = tempfile::tempdir().unwrap();
        let geocoder = Arc::new(
            Geocoder::new(
                &url::Url::parse(&server.uri()).unwrap(),
                cache.path().join("geocode.json"),
            )
            .unwrap()
            .with_spacing(Duration::ZERO),
        );

        fixture
            .poller(Registry::new())
            .with_geocoder(Some(Arc::clone(&geocoder)))
            .poll_round()
            .await;

        assert_eq!(
            geocoder.cached(&crate::geocode::Place::new("Bonn", Some("DE"))),
            crate::geocode::Lookup::Found(crate::geocode::Coordinates {
                lat: 50.7,
                lon: 7.1
            })
        );
        assert_eq!(
            geocoder.cached(&crate::geocode::Place::new("Berlin", None)),
            crate::geocode::Lookup::Unresolved
        );
    }

    #[tokio::test]
    async fn parcels_gone_quiet_are_not_polled() {
        let fixture = Fixture::with(&[(
            "TQ2",
            json!({
                "trackingNumber": "TQ2",
                "deliveryStatus": "OnItsWay",
                "receivedAt": "2026-08-01T09:00:00Z",
                "provider": {"@id": "dhl"}
            }),
        )]);
        let carrier =
            StubCarrier::returning("dhl", Some(update(DeliveryStatus::OutForDelivery, "dhl")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .with_stale_after_days(30)
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 0);
    }

    #[tokio::test]
    async fn poll_writes_a_new_status_and_appends_history() {
        let fixture = Fixture::with(&[(
            "TQ1",
            json!({
                "trackingNumber": "TQ1",
                "deliveryStatus": "OnItsWay",
                "receivedAt": "2026-08-01T09:00:00Z",
                "provider": {"@id": "dhl"},
                "history": [{"seen_at": "2026-08-01T09:00:00Z", "deliveryStatus": "OnItsWay"}]
            }),
        )]);
        let carrier =
            StubCarrier::returning("dhl", Some(update(DeliveryStatus::OutForDelivery, "dhl")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .with_timezone(Tz::Asia__Kolkata)
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        let record = fixture.record("TQ1");
        assert_eq!(record["deliveryStatus"], "OutForDelivery");
        // The original filing date survives the poll.
        assert_eq!(record["receivedAt"], "2026-08-01T09:00:00Z");
        let offset = |v: &Value| {
            DateTime::parse_from_rfc3339(v.as_str().unwrap())
                .unwrap()
                .offset()
                .local_minus_utc()
        };
        // The poll is recorded in the configured zone, at +05:30.
        assert_eq!(offset(&record["lastPolledAt"]), 19800);

        let history = record["history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(offset(&history[1]["seen_at"]), 19800);
        assert_eq!(history[1]["deliveryStatus"], "OutForDelivery");
        assert_eq!(history[1]["source"], "dhl");
        assert_eq!(history[1]["location"], "Cambridge");
    }

    #[tokio::test]
    async fn unchanged_status_leaves_the_record_untouched() {
        let original = json!({
            "trackingNumber": "TQ1",
            "deliveryStatus": "OnItsWay",
            "provider": {"@id": "dhl"},
            "history": [{"seen_at": "2026-08-01T09:00:00Z", "deliveryStatus": "OnItsWay",
                         "description": "OnItsWay per carrier"}]
        });
        let fixture = Fixture::with(&[("TQ1", original.clone())]);
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::OnItsWay, "dhl")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        // No history entry, and no lastPolledAt: nothing was written.
        assert_eq!(fixture.record("TQ1"), original);
    }

    #[tokio::test]
    async fn delivered_parcels_are_not_polled() {
        let fixture = Fixture::with(&[(
            "DONE",
            json!({
                "trackingNumber": "DONE",
                "deliveryStatus": "Delivered",
                "provider": {"@id": "dhl"}
            }),
        )]);
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::Delivered, "dhl")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 0, "terminal parcels must not spend quota");
    }

    #[tokio::test]
    async fn returned_parcels_are_not_polled() {
        let fixture = Fixture::with(&[(
            "BACK",
            json!({"trackingNumber": "BACK", "deliveryStatus": "Returned",
                   "provider": {"@id": "dhl"}}),
        )]);
        let carrier = StubCarrier::returning("dhl", None);
        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;
        assert_eq!(carrier.calls(), 0);
    }

    #[tokio::test]
    async fn parcels_without_a_carrier_id_are_skipped() {
        let fixture = Fixture::with(&[(
            "NOCARRIER",
            json!({"trackingNumber": "NOCARRIER", "deliveryStatus": "OnItsWay"}),
        )]);
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::Delivered, "dhl")));
        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;
        assert_eq!(carrier.calls(), 0);
        assert_eq!(fixture.record("NOCARRIER")["deliveryStatus"], "OnItsWay");
    }

    #[tokio::test]
    async fn parcels_for_unconfigured_carriers_are_skipped() {
        let fixture = Fixture::with(&[(
            "EVRI1",
            json!({"trackingNumber": "EVRI1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "evri"}}),
        )]);
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::Delivered, "dhl")));
        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;
        assert_eq!(carrier.calls(), 0);
        assert_eq!(fixture.record("EVRI1")["deliveryStatus"], "OnItsWay");
    }

    #[tokio::test]
    async fn a_failing_carrier_leaves_the_record_alone() {
        let original = json!({
            "trackingNumber": "TQ1", "deliveryStatus": "OnItsWay",
            "provider": {"@id": "dhl"}
        });
        let fixture = Fixture::with(&[("TQ1", original.clone())]);
        let carrier = StubCarrier::failing("dhl");

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        assert_eq!(fixture.record("TQ1"), original);
    }

    #[tokio::test]
    async fn one_failing_parcel_does_not_stop_the_round() {
        let fixture = Fixture::with(&[
            (
                "BAD",
                json!({"trackingNumber": "BAD", "deliveryStatus": "OnItsWay",
                       "provider": {"@id": "broken"}}),
            ),
            (
                "GOOD",
                json!({"trackingNumber": "GOOD", "deliveryStatus": "OnItsWay",
                       "provider": {"@id": "dhl"}}),
            ),
        ]);
        let mut registry = Registry::new();
        registry.insert(Box::new(StubCarrier::failing("broken")));
        let good = StubCarrier::returning("dhl", Some(update(DeliveryStatus::Delivered, "dhl")));
        registry.insert(Box::new(Arc::clone(&good)));

        fixture.poller(registry).poll_round().await;

        assert_eq!(good.calls(), 1);
        assert_eq!(fixture.record("GOOD")["deliveryStatus"], "Delivered");
        assert_eq!(fixture.record("BAD")["deliveryStatus"], "OnItsWay");
    }

    #[tokio::test]
    async fn carrier_reporting_no_record_yet_writes_nothing() {
        let original = json!({
            "trackingNumber": "TQ1", "deliveryStatus": "Scheduled",
            "provider": {"@id": "dhl"}
        });
        let fixture = Fixture::with(&[("TQ1", original.clone())]);
        let carrier = StubCarrier::returning("dhl", None);

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        assert_eq!(fixture.record("TQ1"), original);
    }

    #[tokio::test]
    async fn postcode_is_passed_to_carriers_that_need_one() {
        let fixture = Fixture::with(&[(
            "DPD1",
            json!({
                "trackingNumber": "DPD1", "deliveryStatus": "OnItsWay",
                "provider": {"@id": "dpd"}, "deliveryPostalCode": "CB1 2AB"
            }),
        )]);
        let carrier =
            StubCarrier::needing_postcode("dpd", Some(update(DeliveryStatus::Delivered, "dpd")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        assert_eq!(
            carrier.seen_postcode.lock().unwrap().as_deref(),
            Some("CB1 2AB")
        );
        assert_eq!(fixture.record("DPD1")["deliveryStatus"], "Delivered");
    }

    #[tokio::test]
    async fn a_carrier_needing_a_postcode_skips_records_without_one() {
        let fixture = Fixture::with(&[(
            "DPD1",
            json!({"trackingNumber": "DPD1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "dpd"}}),
        )]);
        let carrier =
            StubCarrier::needing_postcode("dpd", Some(update(DeliveryStatus::Delivered, "dpd")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 0, "must not call without a postcode");
        assert_eq!(fixture.record("DPD1")["deliveryStatus"], "OnItsWay");
    }

    #[tokio::test]
    async fn the_default_postcode_fills_in_for_records_without_one() {
        let fixture = Fixture::with(&[(
            "DPD1",
            json!({"trackingNumber": "DPD1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "dpd"}}),
        )]);
        let carrier =
            StubCarrier::needing_postcode("dpd", Some(update(DeliveryStatus::Delivered, "dpd")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .with_default_postcode(Some("NW1 1AA".to_string()))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        assert_eq!(
            carrier.seen_postcode.lock().unwrap().as_deref(),
            Some("NW1 1AA")
        );
        assert_eq!(fixture.record("DPD1")["deliveryStatus"], "Delivered");
    }

    #[tokio::test]
    async fn the_record_postcode_beats_the_default() {
        let fixture = Fixture::with(&[(
            "DPD1",
            json!({
                "trackingNumber": "DPD1", "deliveryStatus": "OnItsWay",
                "provider": {"@id": "dpd"}, "deliveryPostalCode": "CB1 2AB"
            }),
        )]);
        let carrier =
            StubCarrier::needing_postcode("dpd", Some(update(DeliveryStatus::Delivered, "dpd")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .with_default_postcode(Some("NW1 1AA".to_string()))
            .poll_round()
            .await;

        assert_eq!(
            carrier.seen_postcode.lock().unwrap().as_deref(),
            Some("CB1 2AB")
        );
    }

    #[tokio::test]
    async fn delivery_stamps_the_actual_delivery_time() {
        let fixture = Fixture::with(&[(
            "TQ1",
            json!({"trackingNumber": "TQ1", "deliveryStatus": "OutForDelivery",
                   "provider": {"@id": "dhl"}}),
        )]);
        let mut delivered = update(DeliveryStatus::Delivered, "dhl");
        delivered.delivered_at = DateTime::parse_from_rfc3339("2026-08-28T14:02:00Z").ok();
        delivered.expected_arrival = Some(NaiveDate::from_ymd_opt(2026, 8, 28).unwrap());

        fixture
            .poller(registry_with(StubCarrier::returning(
                "dhl",
                Some(delivered),
            )))
            .poll_round()
            .await;

        let record = fixture.record("TQ1");
        assert_eq!(record["deliveryStatus"], "Delivered");
        assert_eq!(record["actualDeliveryTime"], "2026-08-28T14:02:00+00:00");
        assert_eq!(record["expectedArrivalUntil"], "2026-08-28");
    }

    #[tokio::test]
    async fn a_delivered_parcel_is_not_polled_again_on_the_next_round() {
        let fixture = Fixture::with(&[(
            "TQ1",
            json!({"trackingNumber": "TQ1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "dhl"}}),
        )]);
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::Delivered, "dhl")));
        let poller = fixture.poller(registry_with(Arc::clone(&carrier)));

        poller.poll_round().await;
        assert_eq!(carrier.calls(), 1);
        assert_eq!(fixture.record("TQ1")["deliveryStatus"], "Delivered");

        // The record is now terminal, so the second round skips it.
        poller.poll_round().await;
        assert_eq!(carrier.calls(), 1);
    }

    #[tokio::test]
    async fn an_unreadable_parcels_dir_does_not_panic() {
        let store = Arc::new(Store::new(std::path::PathBuf::from("/nonexistent/parcels")));
        let call_stats = crate::call_stats::CallStats::new();
        let poller = Poller::new(
            store,
            crate::carriers::shared(Registry::new()),
            None,
            Duration::from_secs(60),
        )
        .with_call_stats(call_stats.clone());
        poller.poll_round().await;
        assert_eq!(call_stats.rounds().completed, 0);
    }

    #[tokio::test]
    async fn completed_rounds_are_counted() {
        let fixture = Fixture::with(&[]);
        let call_stats = crate::call_stats::CallStats::new();
        let poller = fixture
            .poller(Registry::new())
            .with_call_stats(call_stats.clone());
        poller.poll_round().await;
        poller.poll_round().await;
        assert_eq!(call_stats.rounds().completed, 2);
    }

    #[tokio::test]
    async fn an_empty_dir_is_a_no_op() {
        let fixture = Fixture::with(&[]);
        let carrier = StubCarrier::returning("dhl", None);
        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;
        assert_eq!(carrier.calls(), 0);
    }

    #[tokio::test]
    async fn a_status_change_fires_a_notification() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let notifier = Arc::new(
            crate::notify::Notifier::from_config(Some(&crate::config::NtfyConfig {
                topic_url: server.uri(),
                token_file: None,
                priority: None,
            }))
            .unwrap()
            .unwrap(),
        );

        let fixture = Fixture::with(&[(
            "TQ1",
            json!({"trackingNumber": "TQ1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "dhl"}}),
        )]);
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::Delivered, "dhl")));

        Poller::new(
            Arc::clone(&fixture.store),
            crate::carriers::shared(registry_with(carrier)),
            Some(notifier),
            Duration::from_secs(3600),
        )
        .poll_round()
        .await;
        // Wiremock's `.expect(1)` is checked on drop.
    }

    #[tokio::test]
    async fn unchanged_status_does_not_fire_a_notification() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let notifier = Arc::new(
            crate::notify::Notifier::from_config(Some(&crate::config::NtfyConfig {
                topic_url: server.uri(),
                token_file: None,
                priority: None,
            }))
            .unwrap()
            .unwrap(),
        );

        let fixture = Fixture::with(&[(
            "TQ1",
            json!({"trackingNumber": "TQ1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "dhl"},
                   "history": [{"seen_at": "2026-08-01T09:00:00Z",
                                "deliveryStatus": "OnItsWay",
                                "description": "OnItsWay per carrier"}]}),
        )]);
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::OnItsWay, "dhl")));

        Poller::new(
            Arc::clone(&fixture.store),
            crate::carriers::shared(registry_with(carrier)),
            Some(notifier),
            Duration::from_secs(3600),
        )
        .poll_round()
        .await;
    }

    #[tokio::test]
    async fn unparseable_records_are_skipped_not_fatal() {
        let fixture = Fixture::with(&[(
            "GOOD",
            json!({"trackingNumber": "GOOD", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "dhl"}}),
        )]);
        std::fs::write(fixture.store.dir().join("BAD.json"), "{not json").unwrap();
        let carrier = StubCarrier::returning("dhl", Some(update(DeliveryStatus::Delivered, "dhl")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        assert_eq!(fixture.record("GOOD")["deliveryStatus"], "Delivered");
    }

    // Aggregator pass -----------------------------------------------------

    use crate::carriers::{Aggregator, CoveredCarriers};

    struct StubAggregator {
        id: &'static str,
        answers: Mutex<HashMap<String, AggregatorOutcome>>,
        calls: AtomicUsize,
        batch_sizes: Mutex<Vec<usize>>,
        fails: bool,
    }

    impl StubAggregator {
        fn returning(id: &'static str, answers: Vec<(&str, AggregatorOutcome)>) -> Arc<Self> {
            Arc::new(Self {
                id,
                answers: Mutex::new(
                    answers
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                ),
                calls: AtomicUsize::new(0),
                batch_sizes: Mutex::new(Vec::new()),
                fails: false,
            })
        }

        fn failing(id: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                answers: Mutex::new(HashMap::new()),
                calls: AtomicUsize::new(0),
                batch_sizes: Mutex::new(Vec::new()),
                fails: true,
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn batch_sizes(&self) -> Vec<usize> {
            self.batch_sizes.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl Aggregator for Arc<StubAggregator> {
        fn id(&self) -> &str {
            self.id
        }
        fn batch_size(&self) -> usize {
            40
        }
        async fn fetch_many<'a>(
            &self,
            places: &[AggregatorQuery<'a>],
        ) -> anyhow::Result<HashMap<String, AggregatorOutcome>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.batch_sizes.lock().unwrap().push(places.len());
            if self.fails {
                return Err(anyhow!("aggregator down"));
            }
            let mut answers = self.answers.lock().unwrap();
            let mut out = HashMap::new();
            for q in places {
                if let Some(answer) = answers.remove(q.tracking_number) {
                    out.insert(q.tracking_number.to_string(), answer);
                }
            }
            Ok(out)
        }
    }

    fn registry_with_aggregator(
        aggregator: Arc<StubAggregator>,
        carrier: Option<Arc<StubCarrier>>,
    ) -> Registry {
        let mut registry = Registry::new();
        if let Some(c) = carrier {
            registry.insert(Box::new(c));
        }
        registry.insert_aggregator(Box::new(aggregator), CoveredCarriers::All);
        registry
    }

    #[tokio::test]
    async fn aggregator_fills_in_for_a_carrier_with_no_native_client() {
        // Evri has no native client: the aggregator's answer is used
        // standalone, and the record lands with its source stamped.
        let fixture = Fixture::with(&[(
            "EVRI1",
            json!({"trackingNumber": "EVRI1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "evri"}}),
        )]);
        let agg = StubAggregator::returning(
            "17track",
            vec![(
                "EVRI1",
                AggregatorOutcome::Data(update(DeliveryStatus::Delivered, "17track")),
            )],
        );
        fixture
            .poller(registry_with_aggregator(Arc::clone(&agg), None))
            .poll_round()
            .await;
        assert_eq!(agg.calls(), 1);
        let record = fixture.record("EVRI1");
        assert_eq!(record["deliveryStatus"], "Delivered");
        let history = record["history"].as_array().unwrap();
        assert_eq!(history.last().unwrap()["source"], "17track");
    }

    #[tokio::test]
    async fn aggregator_is_not_asked_about_parcels_with_a_configured_carrier() {
        // DHL has a configured client, so the DHL parcel is its
        // responsibility -- even when its own answer is empty. The
        // aggregator must not be asked and quota must not be spent.
        let fixture = Fixture::with(&[(
            "DHL1",
            json!({"trackingNumber": "DHL1", "deliveryStatus": "Scheduled",
                   "provider": {"@id": "dhl"}}),
        )]);
        // DHL has no news (the parcel is only just filed). A
        // "nothing happened" from a configured carrier means wait
        // for the next native poll, not fall through to aggregators.
        let carrier = StubCarrier::returning("dhl", None);
        let agg = StubAggregator::returning("17track", vec![]);
        let mut registry = registry_with_aggregator(Arc::clone(&agg), None);
        registry.insert(Box::new(Arc::clone(&carrier)));

        fixture.poller(registry).poll_round().await;
        assert_eq!(agg.calls(), 0);
        // The record stays untouched: no aggregator answer written.
        assert_eq!(fixture.record("DHL1")["deliveryStatus"], "Scheduled");
    }

    #[tokio::test]
    async fn aggregator_failure_does_not_stop_the_round() {
        // One failing aggregator shouldn't block the native pass or
        // the record from being written.
        let fixture = Fixture::with(&[(
            "EVRI1",
            json!({"trackingNumber": "EVRI1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "evri"}}),
        )]);
        let agg = StubAggregator::failing("17track");
        fixture
            .poller(registry_with_aggregator(Arc::clone(&agg), None))
            .poll_round()
            .await;
        // Round completed, no write happened for EVRI1 (no native
        // and the aggregator failed), record unchanged.
        assert_eq!(fixture.record("EVRI1")["deliveryStatus"], "OnItsWay");
    }

    #[tokio::test]
    async fn aggregator_is_asked_in_one_batch_for_many_parcels() {
        // Two parcels, both covered: the aggregator should see them
        // in one call, not one per parcel.
        let fixture = Fixture::with(&[
            (
                "EVRI1",
                json!({"trackingNumber": "EVRI1", "deliveryStatus": "OnItsWay",
                       "provider": {"@id": "evri"}}),
            ),
            (
                "YODEL1",
                json!({"trackingNumber": "YODEL1", "deliveryStatus": "OnItsWay",
                       "provider": {"@id": "yodel"}}),
            ),
        ]);
        let agg = StubAggregator::returning(
            "17track",
            vec![
                (
                    "EVRI1",
                    AggregatorOutcome::Data(update(DeliveryStatus::OutForDelivery, "17track")),
                ),
                (
                    "YODEL1",
                    AggregatorOutcome::Data(update(DeliveryStatus::OnItsWay, "17track")),
                ),
            ],
        );
        fixture
            .poller(registry_with_aggregator(Arc::clone(&agg), None))
            .poll_round()
            .await;
        assert_eq!(agg.calls(), 1);
        assert_eq!(agg.batch_sizes(), vec![2]);
    }
}

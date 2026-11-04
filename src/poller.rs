//! The polling loop.
//!
//! Every `poll_interval`, rescan the parcels directory and ask each
//! parcel's carrier where it is. Parcels that have been delivered or
//! returned are skipped: their state is terminal, so polling them
//! spends API quota to learn nothing.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tracing::{debug, info, warn};

use crate::carriers::{Registry, SharedRegistry};
use crate::parcel::{Parcel, apply_update};
use crate::store::Store;

/// Pause between individual carrier requests within a round, so a
/// backlog of parcels doesn't arrive at the carrier as a burst.
const REQUEST_SPACING: Duration = Duration::from_millis(500);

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
/// history-appending.
///
/// `default_postcode` is used for carriers that need a postcode when the
/// record doesn't carry one. Most parcels go to the user's own address,
/// and a wrong guess just gets "no record" back from the carrier. The
/// exception is a parcel the user is sending, which is going somewhere
/// else: those are polled too, so the dashboard can tell when it
/// arrived, but only with the postcode on the record.
pub async fn refresh_parcel(
    store: &Store,
    carriers: &Registry,
    parcel: &Parcel,
    default_postcode: Option<&str>,
) -> anyhow::Result<RefreshOutcome> {
    let Some(carrier_id) = parcel.carrier_id.as_deref() else {
        debug!(tracking = %parcel.tracking_number, "no carrier id; skipping");
        return Ok(RefreshOutcome::NoCarrier);
    };
    let Some(carrier) = carriers.get(carrier_id) else {
        debug!(
            tracking = %parcel.tracking_number,
            carrier = carrier_id,
            "no client configured for carrier; skipping"
        );
        return Ok(RefreshOutcome::CarrierNotConfigured);
    };

    // Carriers like DPD key their lookup on the delivery postcode
    // as well as the tracking number. Without one we can't ask.
    let default_postcode = default_postcode.filter(|_| !parcel.is_outgoing());
    let lookup = if carrier.needs_postcode() {
        let Some(postcode) = parcel.postcode.as_deref().or(default_postcode) else {
            debug!(
                tracking = %parcel.tracking_number,
                carrier = carrier_id,
                "carrier needs a delivery postcode; record has none and no default is set"
            );
            return Ok(RefreshOutcome::PostcodeRequired);
        };
        carrier
            .track_with_postcode(&parcel.tracking_number, postcode)
            .await?
    } else {
        carrier.track(&parcel.tracking_number).await?
    };

    let Some(update) = lookup else {
        debug!(
            tracking = %parcel.tracking_number,
            carrier = carrier_id,
            "carrier has no record yet"
        );
        return Ok(RefreshOutcome::NoRecord);
    };

    if !update.is_novel(parcel) {
        debug!(tracking = %parcel.tracking_number, "no change since last poll");
        return Ok(RefreshOutcome::Unchanged);
    }

    let document = apply_update(parcel, &update, Utc::now());
    store.write(&parcel.path, &document)?;

    info!(
        tracking = %parcel.tracking_number,
        carrier = carrier_id,
        status = update.status.as_str(),
        "parcel status updated"
    );
    Ok(RefreshOutcome::Updated)
}

pub struct Poller {
    store: Arc<Store>,
    carriers: SharedRegistry,
    interval: Duration,
    default_postcode: Option<String>,
    stale_after_days: i64,
}

impl Poller {
    pub fn new(store: Arc<Store>, carriers: SharedRegistry, interval: Duration) -> Self {
        Self {
            store,
            carriers,
            interval,
            default_postcode: None,
            stale_after_days: crate::config::DEFAULT_STALE_AFTER_DAYS,
        }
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
    /// A failure against one parcel is logged and the round continues:
    /// one carrier being down shouldn't stop us updating parcels from
    /// the others.
    pub async fn poll_round(&self) {
        let parcels = match self.store.load_all() {
            Ok(parcels) => parcels,
            Err(e) => {
                warn!(error = %e, "poll round skipped: cannot read parcels dir");
                return;
            }
        };

        let now = Utc::now();
        let active: Vec<Parcel> = parcels
            .into_iter()
            .filter(|p| p.is_in_flight(now, self.stale_after_days))
            .collect();
        if active.is_empty() {
            debug!("no active parcels to poll");
            return;
        }
        info!(count = active.len(), "polling active parcels");

        // Snapshot the current registry once per round: a settings-panel
        // swap mid-round shouldn't split the round across two versions.
        let carriers = self.carriers.load();
        let mut updated = 0usize;
        for parcel in &active {
            match refresh_parcel(
                &self.store,
                &carriers,
                parcel,
                self.default_postcode.as_deref(),
            )
            .await
            {
                Ok(RefreshOutcome::Updated) => updated += 1,
                Ok(_) => {}
                Err(e) => warn!(
                    tracking = %parcel.tracking_number,
                    error = %e,
                    "refresh failed"
                ),
            }
            tokio::time::sleep(REQUEST_SPACING).await;
        }
        info!(polled = active.len(), updated, "poll round complete");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::anyhow;
    use chrono::{DateTime, NaiveDate, Utc};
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
            expected_arrival: None,
            delivered_at: None,
            source: source.to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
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
            self.store.load(tracking).unwrap().unwrap().raw
        }

        /// Fixtures carry fixed dates, so don't let them age out.
        fn poller(&self, carriers: Registry) -> Poller {
            Poller::new(
                Arc::clone(&self.store),
                crate::carriers::shared(carriers),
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
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 1);
        let record = fixture.record("TQ1");
        assert_eq!(record["deliveryStatus"], "OutForDelivery");
        // The original filing date survives the poll.
        assert_eq!(record["receivedAt"], "2026-08-01T09:00:00Z");
        assert!(record["lastPolledAt"].is_string());

        let history = record["history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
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
    async fn the_default_postcode_is_not_used_for_an_outgoing_parcel() {
        let fixture = Fixture::with(&[(
            "DPD1",
            json!({"trackingNumber": "DPD1", "deliveryStatus": "OnItsWay",
                   "provider": {"@id": "dpd"}, "mailsift:direction": "outgoing"}),
        )]);
        let carrier =
            StubCarrier::needing_postcode("dpd", Some(update(DeliveryStatus::Delivered, "dpd")));

        fixture
            .poller(registry_with(Arc::clone(&carrier)))
            .with_default_postcode(Some("NW1 1AA".to_string()))
            .poll_round()
            .await;

        assert_eq!(carrier.calls(), 0, "the default is the user's own postcode");
        assert_eq!(fixture.record("DPD1")["deliveryStatus"], "OnItsWay");
    }

    #[tokio::test]
    async fn an_outgoing_parcel_is_polled_with_its_recipient_postcode() {
        let fixture = Fixture::with(&[(
            "DPD1",
            json!({
                "trackingNumber": "DPD1", "deliveryStatus": "OnItsWay",
                "provider": {"@id": "dpd"}, "mailsift:direction": "outgoing",
                "deliveryAddress": {"name": "Example Buyer", "postalCode": "EX1 1AA"}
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
            Some("EX1 1AA")
        );
        let record = fixture.record("DPD1");
        assert_eq!(record["deliveryStatus"], "Delivered");
        assert_eq!(record["mailsift:direction"], "outgoing");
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
        delivered.delivered_at = Some(
            DateTime::parse_from_rfc3339("2026-08-28T14:02:00Z")
                .unwrap()
                .with_timezone(&Utc),
        );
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
        let poller = Poller::new(
            store,
            crate::carriers::shared(Registry::new()),
            Duration::from_secs(60),
        );
        poller.poll_round().await;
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
}

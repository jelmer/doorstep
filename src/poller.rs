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

use crate::carriers::Registry;
use crate::parcel::{Parcel, apply_update};
use crate::store::Store;

/// Pause between individual carrier requests within a round, so a
/// backlog of parcels doesn't arrive at the carrier as a burst.
const REQUEST_SPACING: Duration = Duration::from_millis(500);

pub struct Poller {
    store: Arc<Store>,
    carriers: Arc<Registry>,
    interval: Duration,
}

impl Poller {
    pub fn new(store: Arc<Store>, carriers: Arc<Registry>, interval: Duration) -> Self {
        Self {
            store,
            carriers,
            interval,
        }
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

        let active: Vec<Parcel> = parcels.into_iter().filter(Parcel::is_active).collect();
        if active.is_empty() {
            debug!("no active parcels to poll");
            return;
        }
        info!(count = active.len(), "polling active parcels");

        let mut updated = 0usize;
        for parcel in &active {
            if self.poll_parcel(parcel).await {
                updated += 1;
            }
            tokio::time::sleep(REQUEST_SPACING).await;
        }
        info!(polled = active.len(), updated, "poll round complete");
    }

    /// Poll one parcel; returns whether its record changed.
    async fn poll_parcel(&self, parcel: &Parcel) -> bool {
        let Some(carrier_id) = parcel.carrier_id.as_deref() else {
            debug!(tracking = %parcel.tracking_number, "no carrier id; skipping");
            return false;
        };
        let Some(carrier) = self.carriers.get(carrier_id) else {
            debug!(
                tracking = %parcel.tracking_number,
                carrier = carrier_id,
                "no client configured for carrier; skipping"
            );
            return false;
        };

        // Carriers like DPD key their lookup on the delivery postcode
        // as well as the tracking number. Without one we can't ask.
        let lookup = if carrier.needs_postcode() {
            let Some(postcode) = parcel.postcode.as_deref() else {
                debug!(
                    tracking = %parcel.tracking_number,
                    carrier = carrier_id,
                    "carrier needs a delivery postcode; record has none"
                );
                return false;
            };
            carrier
                .track_with_postcode(&parcel.tracking_number, postcode)
                .await
        } else {
            carrier.track(&parcel.tracking_number).await
        };

        let update = match lookup {
            Ok(Some(update)) => update,
            Ok(None) => {
                debug!(
                    tracking = %parcel.tracking_number,
                    carrier = carrier_id,
                    "carrier has no record yet"
                );
                return false;
            }
            Err(e) => {
                warn!(
                    tracking = %parcel.tracking_number,
                    carrier = carrier_id,
                    error = %e,
                    "tracking lookup failed"
                );
                return false;
            }
        };

        if !update.is_novel(parcel) {
            debug!(tracking = %parcel.tracking_number, "no change since last poll");
            return false;
        }

        let document = apply_update(parcel, &update, Utc::now());
        if let Err(e) = self.store.write(&parcel.path, &document) {
            warn!(
                tracking = %parcel.tracking_number,
                error = %e,
                "failed to write updated parcel"
            );
            return false;
        }

        info!(
            tracking = %parcel.tracking_number,
            carrier = carrier_id,
            status = update.status.as_str(),
            "parcel status updated"
        );
        true
    }
}

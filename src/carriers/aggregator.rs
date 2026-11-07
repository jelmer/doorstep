//! Tracking aggregators: third-party services that cover many carriers
//! behind one API.
//!
//! An [`Aggregator`] is not a [`Carrier`](super::Carrier). A carrier
//! answers for one carrier only, one parcel per call; an aggregator
//! answers for many carriers, and its pricing is typically per
//! registered tracking number, so one batched call per round is both
//! faster and cheaper than one call per parcel.
//!
//! The poller runs aggregators after the per-parcel native carrier
//! pass:
//!
//! - **Fallback**: a parcel whose native carrier is not configured (or
//!   whose carrier returned no record yet) uses the aggregator's
//!   answer as its sole update.
//! - **Enrichment**: a parcel with a native answer that is missing a
//!   location or expected-arrival date can be filled in from the
//!   aggregator's answer. The native answer stays authoritative for
//!   the status.
//!
//! Provenance is kept per-field through
//! [`StatusUpdate::enrichment_source`](crate::parcel::StatusUpdate):
//! an enriched update lands on disk as two history entries so that
//! each entry stays attributed to a single source.

use std::collections::HashMap;

use anyhow::Result;

use crate::parcel::StatusUpdate;

/// One parcel's lookup request to an aggregator. The tracking number
/// is required; the carrier hint helps services that need to be told
/// which carrier a number belongs to when they first see it (17track's
/// `register` endpoint takes one).
#[derive(Debug, Clone, Copy)]
pub struct AggregatorQuery<'a> {
    pub tracking_number: &'a str,
    /// The parcel's native carrier id (e.g. `"evri"`), if known.
    pub carrier_hint: Option<&'a str>,
    pub postcode: Option<&'a str>,
}

/// Outcome for one parcel in a batch. A tracking number missing from
/// the returned map means "not asked about" or "aggregator has no
/// record"; use [`AggregatorOutcome::Pending`] when the aggregator has
/// accepted the number but is still waiting for data from the carrier.
#[derive(Debug)]
pub enum AggregatorOutcome {
    /// Data available. Merged with a native update or used standalone.
    Data(StatusUpdate),
    /// Aggregator has registered the parcel but has no carrier data
    /// yet. Distinct from "we didn't ask" so the poller can skip
    /// retrying a brand-new parcel too eagerly.
    Pending,
}

/// A service that covers many carriers behind one API.
#[async_trait::async_trait]
pub trait Aggregator: Send + Sync {
    /// Source id written onto history entries (e.g. `"17track"`).
    fn id(&self) -> &str;

    /// Maximum queries per [`fetch_many`](Aggregator::fetch_many)
    /// call. The poller splits larger rounds into chunks so one
    /// aggregator's batch limit stays an implementation detail.
    fn batch_size(&self) -> usize;

    /// Fetch tracking data for a batch of parcels. The returned map is
    /// keyed by `tracking_number`.
    ///
    /// An aggregator-wide failure (auth, network, quota exhausted) is
    /// an `Err`: this round's aggregator pass is skipped. Per-parcel
    /// failures (an invalid number in a batch) are reported by simply
    /// omitting the entry; carriers already treat "no record" as a
    /// non-error condition and this is the same shape.
    async fn fetch_many<'a>(
        &self,
        queries: &[AggregatorQuery<'a>],
    ) -> Result<HashMap<String, AggregatorOutcome>>;
}

/// Carriers an aggregator covers. Used by the poller to decide whether
/// a parcel without a native answer is worth asking about.
///
/// `All` is the fallback: an aggregator that advertises itself as a
/// generic cover for anything (17track lists 2000+ carriers; we don't
/// enumerate them). A `Set` is for a service with an explicit carrier
/// list, should we add one later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoveredCarriers {
    All,
    #[allow(dead_code)]
    Set(Vec<String>),
}

impl CoveredCarriers {
    pub fn covers(&self, carrier_id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Set(ids) => ids.iter().any(|id| id == carrier_id),
        }
    }
}

//! In-memory counters for carrier and aggregator API calls and poll
//! rounds, since the process started.
//!
//! Lives alongside the dashboard rather than on disk: the goal is a
//! quick-glance "is doorstep actually reaching the carriers" readout,
//! not a long-term audit trail. A restart clears them; that's a
//! feature, since what rate-limiting or auth problems look like
//! differs between runs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::Serialize;

/// Thread-safe shared counters. Cloning shares the same underlying map.
///
/// `Mutex` rather than `RwLock`: contention is nonexistent (one
/// recorder per call site; the stats page reads once per request).
#[derive(Debug, Default, Clone)]
pub struct CallStats {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    sources: HashMap<String, SourceState>,
    rounds: RoundCounts,
}

/// Completed poll rounds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RoundCounts {
    pub completed: u64,
    pub last_finished: Option<DateTime<Utc>>,
    pub last_duration: Option<std::time::Duration>,
}

#[derive(Debug, Clone, Default)]
struct SourceState {
    calls: u64,
    parcels: u64,
    failures: u64,
    last_called: Option<DateTime<Utc>>,
    /// `"carrier"` or `"aggregator"` for display grouping.
    kind: SourceKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    #[default]
    Carrier,
    Aggregator,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Carrier => "Carrier",
            Self::Aggregator => "Aggregator",
        }
    }
}

/// One source's counters, snapshotted for rendering.
#[derive(Debug, Clone, Serialize)]
pub struct SourceCounts {
    /// Source id (e.g. `"royal-mail"`, `"17track"`).
    pub id: String,
    pub kind: SourceKind,
    /// Successful returns, however the caller interpreted "success".
    /// A "no record yet" from a carrier counts here: the API answered.
    pub calls: u64,
    /// Parcels asked about. Equal to `calls` for per-parcel carriers;
    /// for a batched aggregator, one call may cover many parcels.
    pub parcels: u64,
    /// Errors returned by the client (network, HTTP 5xx, auth, parse).
    pub failures: u64,
    pub last_called: Option<DateTime<Utc>>,
}

impl CallStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one successful call against a source.
    ///
    /// `parcels` is the number of parcels the call covered: 1 for a
    /// native carrier lookup, more for a batched aggregator call.
    pub fn record_success(&self, source: &str, kind: SourceKind, parcels: u64, now: DateTime<Utc>) {
        let mut inner = self.inner.lock().expect("call-stats mutex poisoned");
        let state = inner
            .sources
            .entry(source.to_string())
            .or_insert_with(|| SourceState {
                kind,
                ..Default::default()
            });
        state.kind = kind;
        state.calls += 1;
        state.parcels += parcels;
        state.last_called = Some(now);
    }

    /// Record one failed call. `parcels` is still counted so a
    /// perpetually-failing source doesn't look idle.
    pub fn record_failure(&self, source: &str, kind: SourceKind, parcels: u64, now: DateTime<Utc>) {
        let mut inner = self.inner.lock().expect("call-stats mutex poisoned");
        let state = inner
            .sources
            .entry(source.to_string())
            .or_insert_with(|| SourceState {
                kind,
                ..Default::default()
            });
        state.kind = kind;
        state.failures += 1;
        state.parcels += parcels;
        state.last_called = Some(now);
    }

    /// Snapshot every source, sorted: carriers first (by id), then
    /// aggregators (by id). Stable order for display.
    pub fn snapshot(&self) -> Vec<SourceCounts> {
        let inner = self.inner.lock().expect("call-stats mutex poisoned");
        let mut out: Vec<SourceCounts> = inner
            .sources
            .iter()
            .map(|(id, s)| SourceCounts {
                id: id.clone(),
                kind: s.kind,
                calls: s.calls,
                parcels: s.parcels,
                failures: s.failures,
                last_called: s.last_called,
            })
            .collect();
        // Carriers before aggregators, each group alphabetically.
        // Relying on a sort key by `SourceKind` discriminator rather
        // than its label avoids an alphabetical accident putting
        // "Aggregator" ahead of "Carrier".
        out.sort_by(|a, b| {
            fn rank(k: SourceKind) -> u8 {
                match k {
                    SourceKind::Carrier => 0,
                    SourceKind::Aggregator => 1,
                }
            }
            rank(a.kind)
                .cmp(&rank(b.kind))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// Record a poll round that ran to completion.
    pub fn record_round(&self, finished: DateTime<Utc>, duration: std::time::Duration) {
        let mut inner = self.inner.lock().expect("call-stats mutex poisoned");
        inner.rounds.completed += 1;
        inner.rounds.last_finished = Some(finished);
        inner.rounds.last_duration = Some(duration);
    }

    pub fn rounds(&self) -> RoundCounts {
        self.inner.lock().expect("call-stats mutex poisoned").rounds
    }

    /// True when no API call has been recorded yet.
    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .expect("call-stats mutex poisoned")
            .sources
            .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn a_fresh_stats_set_is_empty() {
        let s = CallStats::new();
        assert!(s.is_empty());
        assert!(s.snapshot().is_empty());
    }

    #[test]
    fn recording_a_success_bumps_calls_and_parcels() {
        let s = CallStats::new();
        s.record_success("dhl", SourceKind::Carrier, 1, ts("2026-11-07T18:00:00Z"));
        let snap = s.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].id, "dhl");
        assert_eq!(snap[0].calls, 1);
        assert_eq!(snap[0].parcels, 1);
        assert_eq!(snap[0].failures, 0);
        assert_eq!(snap[0].last_called, Some(ts("2026-11-07T18:00:00Z")));
    }

    #[test]
    fn aggregator_batches_count_calls_and_parcels_separately() {
        // One call covering three parcels: calls=1, parcels=3.
        let s = CallStats::new();
        s.record_success(
            "17track",
            SourceKind::Aggregator,
            3,
            ts("2026-11-07T18:00:00Z"),
        );
        let snap = s.snapshot();
        assert_eq!(snap[0].calls, 1);
        assert_eq!(snap[0].parcels, 3);
    }

    #[test]
    fn failures_bump_a_separate_counter() {
        let s = CallStats::new();
        s.record_failure("dhl", SourceKind::Carrier, 1, ts("2026-11-07T18:00:00Z"));
        let snap = s.snapshot();
        assert_eq!(snap[0].calls, 0);
        assert_eq!(snap[0].failures, 1);
        // A failed call still asked about a parcel: don't make the
        // source look idle.
        assert_eq!(snap[0].parcels, 1);
    }

    #[test]
    fn last_called_moves_forward() {
        let s = CallStats::new();
        s.record_success("dhl", SourceKind::Carrier, 1, ts("2026-11-07T10:00:00Z"));
        s.record_failure("dhl", SourceKind::Carrier, 1, ts("2026-11-07T11:00:00Z"));
        let snap = s.snapshot();
        assert_eq!(snap[0].last_called, Some(ts("2026-11-07T11:00:00Z")));
    }

    #[test]
    fn snapshot_orders_carriers_before_aggregators() {
        let s = CallStats::new();
        let t = ts("2026-11-07T18:00:00Z");
        s.record_success("17track", SourceKind::Aggregator, 5, t);
        s.record_success("royal-mail", SourceKind::Carrier, 1, t);
        s.record_success("dhl", SourceKind::Carrier, 1, t);
        let snap = s.snapshot();
        let ids: Vec<&str> = snap.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["dhl", "royal-mail", "17track"]);
    }

    #[test]
    fn repeat_entries_accumulate() {
        let s = CallStats::new();
        s.record_success("dhl", SourceKind::Carrier, 1, ts("2026-11-07T10:00:00Z"));
        s.record_success("dhl", SourceKind::Carrier, 1, ts("2026-11-07T11:00:00Z"));
        let snap = s.snapshot();
        assert_eq!(snap[0].calls, 2);
        assert_eq!(snap[0].parcels, 2);
    }

    #[test]
    fn rounds_accumulate_and_keep_the_latest() {
        let s = CallStats::new();
        assert_eq!(s.rounds(), RoundCounts::default());
        s.record_round(
            ts("2026-11-07T10:00:00Z"),
            std::time::Duration::from_secs(3),
        );
        s.record_round(
            ts("2026-11-07T11:00:00Z"),
            std::time::Duration::from_secs(5),
        );
        assert_eq!(
            s.rounds(),
            RoundCounts {
                completed: 2,
                last_finished: Some(ts("2026-11-07T11:00:00Z")),
                last_duration: Some(std::time::Duration::from_secs(5)),
            }
        );
        // Rounds are not API calls.
        assert!(s.is_empty());
    }

    #[test]
    fn clones_share_the_same_underlying_counters() {
        // Call sites hold a cheap Clone; both must see the same tally.
        let a = CallStats::new();
        let b = a.clone();
        a.record_success("dhl", SourceKind::Carrier, 1, ts("2026-11-07T18:00:00Z"));
        assert_eq!(b.snapshot()[0].calls, 1);
    }
}

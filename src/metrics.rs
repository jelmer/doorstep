//! `/metrics` in the Prometheus text exposition format, version 0.0.4.
//!
//! Everything is derived per scrape from the records on disk and the
//! shared [`CallStats`], so there is no registry to keep in sync.

use std::fmt::Display;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;

use crate::call_stats::{CallStats, SourceKind};
use crate::parcel::{DeliveryStatus, Parcel, PickupUrgency};

pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

fn count_pickups(parcels: &[Parcel], now: DateTime<Utc>, urgency: PickupUrgency) -> usize {
    parcels
        .iter()
        .filter(|p| p.pickup_urgency(now) == Some(urgency))
        .count()
}

pub fn render(
    parcels: &[Parcel],
    now: DateTime<Utc>,
    tz: Tz,
    stale_after_days: i64,
    call_stats: &CallStats,
) -> String {
    let today = now.with_timezone(&tz).date_naive();
    let mut out = Exposition::default();

    out.family(
        "doorstep_parcels",
        "gauge",
        "Parcels on disk by displayed status.",
    );
    for status in DeliveryStatus::ALL {
        let count = parcels
            .iter()
            .filter(|p| p.display_status(now, stale_after_days) == status)
            .count();
        out.sample("doorstep_parcels", &[("status", status.as_str())], count);
    }

    for (name, help, value) in [
        (
            "doorstep_parcels_in_flight",
            "Parcels not yet in a final state and not stale.",
            parcels
                .iter()
                .filter(|p| p.is_in_flight(now, stale_after_days))
                .count(),
        ),
        (
            "doorstep_parcels_overdue",
            "Parcels past their expected arrival date.",
            parcels.iter().filter(|p| p.is_overdue(today)).count(),
        ),
        (
            "doorstep_parcels_pickup_due_soon",
            "Parcels at a pickup point due to be collected within a day.",
            count_pickups(parcels, now, PickupUrgency::DueSoon),
        ),
        (
            "doorstep_parcels_pickup_expired",
            "Parcels at a pickup point past their collection deadline.",
            count_pickups(parcels, now, PickupUrgency::Expired),
        ),
        (
            "doorstep_parcels_stale",
            "Parcels with no news for longer than stale_after_days.",
            parcels
                .iter()
                .filter(|p| p.is_stale(now, stale_after_days))
                .count(),
        ),
    ] {
        out.family(name, "gauge", help);
        out.sample(name, &[], value);
    }

    let sources = call_stats.snapshot();
    out.family(
        "doorstep_api_calls_total",
        "counter",
        "Carrier and aggregator API calls by outcome.",
    );
    for s in &sources {
        for (outcome, value) in [("success", s.calls), ("failure", s.failures)] {
            out.sample(
                "doorstep_api_calls_total",
                &[
                    ("source", &s.id),
                    ("kind", kind_label(s.kind)),
                    ("outcome", outcome),
                ],
                value,
            );
        }
    }
    out.family(
        "doorstep_api_parcels_total",
        "counter",
        "Parcels asked about in carrier and aggregator API calls.",
    );
    for s in &sources {
        out.sample(
            "doorstep_api_parcels_total",
            &[("source", &s.id), ("kind", kind_label(s.kind))],
            s.parcels,
        );
    }

    let rounds = call_stats.rounds();
    out.family(
        "doorstep_poll_rounds_total",
        "counter",
        "Poll rounds completed.",
    );
    out.sample("doorstep_poll_rounds_total", &[], rounds.completed);
    out.family(
        "doorstep_poll_last_round_timestamp_seconds",
        "gauge",
        "When the last poll round completed.",
    );
    if let Some(finished) = rounds.last_finished {
        out.sample(
            "doorstep_poll_last_round_timestamp_seconds",
            &[],
            finished.timestamp_millis() as f64 / 1000.0,
        );
    }
    out.family(
        "doorstep_poll_last_round_duration_seconds",
        "gauge",
        "How long the last poll round took.",
    );
    if let Some(duration) = rounds.last_duration {
        out.sample(
            "doorstep_poll_last_round_duration_seconds",
            &[],
            duration.as_secs_f64(),
        );
    }

    out.0
}

fn kind_label(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Carrier => "carrier",
        SourceKind::Aggregator => "aggregator",
    }
}

#[derive(Default)]
struct Exposition(String);

impl Exposition {
    /// HELP texts are fixed strings here, so they are not escaped.
    fn family(&mut self, name: &str, kind: &str, help: &str) {
        self.0
            .push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
    }

    fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl Display) {
        self.0.push_str(name);
        if !labels.is_empty() {
            let labels: Vec<String> = labels
                .iter()
                .map(|(k, v)| format!("{k}=\"{}\"", escape_label_value(v)))
                .collect();
            self.0.push_str(&format!("{{{}}}", labels.join(",")));
        }
        self.0.push_str(&format!(" {value}\n"));
    }
}

fn escape_label_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn parcel(value: Value) -> Parcel {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        Parcel::load(tmp.path()).unwrap()
    }

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn renders_parcels_calls_and_rounds() {
        let parcels = vec![
            parcel(json!({
                "trackingNumber": "A1",
                "deliveryStatus": "OnItsWay",
                "receivedAt": "2026-09-01T10:00:00Z",
                "expectedArrivalUntil": "2026-09-02"
            })),
            parcel(json!({
                "trackingNumber": "B2",
                "deliveryStatus": "Delivered",
                "receivedAt": "2026-08-01T10:00:00Z"
            })),
            parcel(json!({
                "trackingNumber": "C3",
                "deliveryStatus": "OutForDelivery",
                "receivedAt": "2025-01-01T10:00:00Z"
            })),
        ];
        let calls = CallStats::new();
        let t = ts("2026-09-03T11:00:00Z");
        calls.record_success("royal-mail", SourceKind::Carrier, 1, t);
        calls.record_failure("royal-mail", SourceKind::Carrier, 1, t);
        calls.record_success("17track", SourceKind::Aggregator, 4, t);
        calls.record_round(
            ts("2026-09-03T11:00:01.5Z"),
            std::time::Duration::from_millis(2250),
        );

        let out = render(&parcels, ts("2026-09-03T12:00:00Z"), Tz::UTC, 365, &calls);
        assert_eq!(
            out,
            "\
# HELP doorstep_parcels Parcels on disk by displayed status.
# TYPE doorstep_parcels gauge
doorstep_parcels{status=\"Scheduled\"} 0
doorstep_parcels{status=\"OnItsWay\"} 1
doorstep_parcels{status=\"OutForDelivery\"} 0
doorstep_parcels{status=\"Delivered\"} 1
doorstep_parcels{status=\"Returned\"} 0
doorstep_parcels{status=\"Problem\"} 0
doorstep_parcels{status=\"Unknown\"} 1
# HELP doorstep_parcels_in_flight Parcels not yet in a final state and not stale.
# TYPE doorstep_parcels_in_flight gauge
doorstep_parcels_in_flight 1
# HELP doorstep_parcels_overdue Parcels past their expected arrival date.
# TYPE doorstep_parcels_overdue gauge
doorstep_parcels_overdue 1
# HELP doorstep_parcels_pickup_due_soon Parcels at a pickup point due to be collected within a day.
# TYPE doorstep_parcels_pickup_due_soon gauge
doorstep_parcels_pickup_due_soon 0
# HELP doorstep_parcels_pickup_expired Parcels at a pickup point past their collection deadline.
# TYPE doorstep_parcels_pickup_expired gauge
doorstep_parcels_pickup_expired 0
# HELP doorstep_parcels_stale Parcels with no news for longer than stale_after_days.
# TYPE doorstep_parcels_stale gauge
doorstep_parcels_stale 1
# HELP doorstep_api_calls_total Carrier and aggregator API calls by outcome.
# TYPE doorstep_api_calls_total counter
doorstep_api_calls_total{source=\"royal-mail\",kind=\"carrier\",outcome=\"success\"} 1
doorstep_api_calls_total{source=\"royal-mail\",kind=\"carrier\",outcome=\"failure\"} 1
doorstep_api_calls_total{source=\"17track\",kind=\"aggregator\",outcome=\"success\"} 1
doorstep_api_calls_total{source=\"17track\",kind=\"aggregator\",outcome=\"failure\"} 0
# HELP doorstep_api_parcels_total Parcels asked about in carrier and aggregator API calls.
# TYPE doorstep_api_parcels_total counter
doorstep_api_parcels_total{source=\"royal-mail\",kind=\"carrier\"} 2
doorstep_api_parcels_total{source=\"17track\",kind=\"aggregator\"} 4
# HELP doorstep_poll_rounds_total Poll rounds completed.
# TYPE doorstep_poll_rounds_total counter
doorstep_poll_rounds_total 1
# HELP doorstep_poll_last_round_timestamp_seconds When the last poll round completed.
# TYPE doorstep_poll_last_round_timestamp_seconds gauge
doorstep_poll_last_round_timestamp_seconds 1788433201.5
# HELP doorstep_poll_last_round_duration_seconds How long the last poll round took.
# TYPE doorstep_poll_last_round_duration_seconds gauge
doorstep_poll_last_round_duration_seconds 2.25
"
        );
    }

    #[test]
    fn nothing_recorded_yet_leaves_families_empty() {
        let out = render(
            &[],
            ts("2026-09-03T12:00:00Z"),
            Tz::UTC,
            365,
            &CallStats::new(),
        );
        assert_eq!(
            out.lines()
                .filter(|l| !l.starts_with('#'))
                .collect::<Vec<_>>(),
            vec![
                "doorstep_parcels{status=\"Scheduled\"} 0",
                "doorstep_parcels{status=\"OnItsWay\"} 0",
                "doorstep_parcels{status=\"OutForDelivery\"} 0",
                "doorstep_parcels{status=\"Delivered\"} 0",
                "doorstep_parcels{status=\"Returned\"} 0",
                "doorstep_parcels{status=\"Problem\"} 0",
                "doorstep_parcels{status=\"Unknown\"} 0",
                "doorstep_parcels_in_flight 0",
                "doorstep_parcels_overdue 0",
                "doorstep_parcels_pickup_due_soon 0",
                "doorstep_parcels_pickup_expired 0",
                "doorstep_parcels_stale 0",
                "doorstep_poll_rounds_total 0",
            ]
        );
    }

    #[test]
    fn counts_pickups_due_soon_and_expired() {
        let at_locker = |tracking: &str, through: &str| {
            parcel(json!({
                "trackingNumber": tracking,
                "deliveryStatus": "OutForDelivery",
                "history": [{"deliveryStatus": "OutForDelivery", "availableThrough": through}]
            }))
        };
        let parcels = vec![
            at_locker("SOON1", "2026-09-03T20:00:00Z"),
            at_locker("SOON2", "2026-09-04T09:00:00Z"),
            at_locker("LATER", "2026-09-06T12:00:00Z"),
            at_locker("GONE", "2026-09-02T12:00:00Z"),
        ];
        let out = render(&parcels, ts("2026-09-03T12:00:00Z"), Tz::UTC, 365, &CallStats::new());
        assert_eq!(
            out.lines()
                .filter(|l| l.starts_with("doorstep_parcels_pickup"))
                .collect::<Vec<_>>(),
            vec![
                "doorstep_parcels_pickup_due_soon 2",
                "doorstep_parcels_pickup_expired 1",
            ]
        );
    }

    #[test]
    fn label_values_are_escaped() {
        let mut out = Exposition::default();
        out.sample("m", &[("l", "a\\b\"c\nd")], 1);
        assert_eq!(out.0, "m{l=\"a\\\\b\\\"c\\nd\"} 1\n");
    }
}

//! Aggregate figures across every parcel on disk, for the statistics
//! page. All counts and averages are derived from the same records the
//! dashboard shows, so a parcel dropped from the overview (past the
//! retention window) is still counted here.
//!
//! Parcels the user sent are not deliveries to them, so they are left
//! out of every figure except `sent`.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Datelike, Utc};
use serde::Serialize;

use crate::parcel::{DeliveryStatus, Parcel};

/// A single row of a labelled count, sortable in the order the UI wants.
#[derive(Debug, Clone, Serialize)]
pub struct Bucket {
    pub label: String,
    pub count: usize,
}

/// A month with its delivery count. The label is `YYYY-MM` so it sorts
/// lexicographically the same way it sorts chronologically.
#[derive(Debug, Clone, Serialize)]
pub struct MonthCount {
    pub month: String,
    pub count: usize,
}

/// Time-to-delivery stats over parcels that were delivered.
#[derive(Debug, Clone, Serialize)]
pub struct DeliveryTime {
    /// How many delivered parcels contributed a measurable duration.
    pub sample: usize,
    /// Median transit time in whole days.
    pub median_days: u32,
    /// Mean transit time in whole days.
    pub mean_days: u32,
    /// Longest transit in the sample.
    pub max_days: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    /// Parcels received, or on their way to the user.
    pub total: usize,
    /// Parcels the user sent, which no other figure includes.
    pub sent: usize,
    pub active: usize,
    pub overdue: usize,
    pub delivered: usize,
    /// Counts per `display_status`, in a stable order for rendering.
    pub by_status: Vec<Bucket>,
    /// Counts per carrier label, most-frequent first.
    pub by_carrier: Vec<Bucket>,
    /// Counts per merchant, most-frequent first. Only parcels with a
    /// merchant contribute.
    pub by_merchant: Vec<Bucket>,
    /// Deliveries per month for the last 12 months up to `now`,
    /// oldest first. Months with no deliveries are included as zeroes.
    pub deliveries_by_month: Vec<MonthCount>,
    /// Time-to-delivery stats, when any delivered parcel has both a
    /// first-seen timestamp and a delivery timestamp.
    pub delivery_time: Option<DeliveryTime>,
}

impl Stats {
    pub fn compute(parcels: &[Parcel], now: DateTime<Utc>, stale_after_days: i64) -> Self {
        let mut by_status: HashMap<DeliveryStatus, usize> = HashMap::new();
        let mut by_carrier: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_merchant: BTreeMap<String, usize> = BTreeMap::new();
        let mut overdue = 0;
        let mut active = 0;
        let mut delivered = 0;
        let mut durations_days: Vec<i64> = Vec::new();
        let (sent, received): (Vec<&Parcel>, Vec<&Parcel>) =
            parcels.iter().partition(|p| p.is_outgoing());

        for &parcel in &received {
            let status = parcel.display_status(now, stale_after_days);
            *by_status.entry(status).or_default() += 1;
            *by_carrier
                .entry(parcel.carrier_label().to_string())
                .or_default() += 1;
            if let Some(m) = &parcel.merchant {
                *by_merchant.entry(m.clone()).or_default() += 1;
            }
            if parcel.is_in_flight(now, stale_after_days) {
                active += 1;
            }
            if parcel.is_overdue(now) {
                overdue += 1;
            }
            if status == DeliveryStatus::Delivered {
                delivered += 1;
                if let Some(d) = transit_days(parcel) {
                    durations_days.push(d);
                }
            }
        }

        Self {
            total: received.len(),
            sent: sent.len(),
            active,
            overdue,
            delivered,
            by_status: order_by_status(&by_status),
            by_carrier: order_by_count(by_carrier),
            by_merchant: order_by_count(by_merchant),
            deliveries_by_month: deliveries_by_month(&received, now),
            delivery_time: DeliveryTime::from_days(durations_days),
        }
    }
}

impl DeliveryTime {
    fn from_days(mut days: Vec<i64>) -> Option<Self> {
        if days.is_empty() {
            return None;
        }
        days.sort();
        let sample = days.len();
        let sum: i64 = days.iter().sum();
        let mean = (sum as f64 / sample as f64).round() as u32;
        // Lower median for even samples: honest with a small sample and
        // avoids inventing a half-day nobody experienced.
        let median = days[sample / 2].max(0) as u32;
        let max = days.iter().max().copied().unwrap_or(0).max(0) as u32;
        Some(Self {
            sample,
            median_days: median,
            mean_days: mean,
            max_days: max,
        })
    }
}

/// A parcel's transit time in whole days: from the first time we heard
/// about it to when it was delivered. Returns None when either end is
/// missing, or the endpoints are out of order (a delivery timestamp
/// older than the first-seen one, which can happen with backfilled
/// records).
fn transit_days(parcel: &Parcel) -> Option<i64> {
    let delivered_at = parcel.delivered_at?;
    let first_seen = parcel
        .events
        .iter()
        .filter_map(|e| e.received_at.or(e.seen_at))
        .min()
        .or(parcel.received_at)?;
    let delta = (delivered_at - first_seen).num_days();
    (delta >= 0).then_some(delta)
}

fn order_by_status(by_status: &HashMap<DeliveryStatus, usize>) -> Vec<Bucket> {
    const ORDER: &[DeliveryStatus] = &[
        DeliveryStatus::Scheduled,
        DeliveryStatus::OnItsWay,
        DeliveryStatus::OutForDelivery,
        DeliveryStatus::Delivered,
        DeliveryStatus::Returned,
        DeliveryStatus::Problem,
        DeliveryStatus::Unknown,
    ];
    ORDER
        .iter()
        .filter_map(|s| {
            by_status.get(s).map(|&count| Bucket {
                label: s.label().to_string(),
                count,
            })
        })
        .collect()
}

fn order_by_count(map: BTreeMap<String, usize>) -> Vec<Bucket> {
    let mut out: Vec<Bucket> = map
        .into_iter()
        .map(|(label, count)| Bucket { label, count })
        .collect();
    // Most frequent first, ties broken alphabetically for a stable order.
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    out
}

fn deliveries_by_month(parcels: &[&Parcel], now: DateTime<Utc>) -> Vec<MonthCount> {
    let months = last_twelve_months(now);
    let mut counts: BTreeMap<String, usize> = months.iter().map(|m| (m.clone(), 0)).collect();
    let earliest = months.first().cloned().unwrap_or_default();
    for parcel in parcels {
        if let Some(when) = parcel.delivered_at {
            let key = format!("{:04}-{:02}", when.year(), when.month());
            if key.as_str() >= earliest.as_str()
                && let Some(v) = counts.get_mut(&key)
            {
                *v += 1;
            }
        }
    }
    months
        .into_iter()
        .map(|m| MonthCount {
            count: counts.get(&m).copied().unwrap_or(0),
            month: m,
        })
        .collect()
}

/// The last twelve calendar months up to and including `now`, oldest
/// first, formatted `YYYY-MM`.
fn last_twelve_months(now: DateTime<Utc>) -> Vec<String> {
    let mut year = now.year();
    let mut month = now.month() as i32;
    let mut out = Vec::with_capacity(12);
    for _ in 0..12 {
        out.push(format!("{year:04}-{month:02}"));
        month -= 1;
        if month == 0 {
            month = 12;
            year -= 1;
        }
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parcel::Parcel;
    use serde_json::{Value, json};

    fn parcel(value: Value) -> Parcel {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        Parcel::load(tmp.path()).unwrap()
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-09-03T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn empty_directory_produces_zeroed_stats() {
        let stats = Stats::compute(&[], now(), 365);
        assert_eq!(stats.total, 0);
        assert_eq!(stats.sent, 0);
        assert_eq!(stats.active, 0);
        assert_eq!(stats.overdue, 0);
        assert_eq!(stats.delivered, 0);
        assert!(stats.by_status.is_empty());
        assert!(stats.by_carrier.is_empty());
        assert!(stats.by_merchant.is_empty());
        assert_eq!(stats.deliveries_by_month.len(), 12);
        assert!(stats.deliveries_by_month.iter().all(|m| m.count == 0));
        assert!(stats.delivery_time.is_none());
    }

    #[test]
    fn twelve_months_are_ordered_oldest_first_and_include_now() {
        let months = last_twelve_months(now());
        assert_eq!(months.len(), 12);
        assert_eq!(months.first().unwrap(), "2025-10");
        assert_eq!(months.last().unwrap(), "2026-09");
    }

    #[test]
    fn counts_split_by_display_status_and_carrier() {
        let parcels = vec![
            parcel(json!({
                "trackingNumber": "A",
                "deliveryStatus": "OnItsWay",
                "receivedAt": "2026-08-20T09:00:00Z",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
            })),
            parcel(json!({
                "trackingNumber": "B",
                "deliveryStatus": "Delivered",
                "actualDeliveryTime": "2026-09-01T09:00:00Z",
                "receivedAt": "2026-08-28T09:00:00Z",
                "provider": {"@id": "dhl", "name": "DHL"},
                "history": [{"seen_at": "2026-08-28T09:00:00Z", "deliveryStatus": "OnItsWay"}]
            })),
            parcel(json!({
                "trackingNumber": "C",
                "deliveryStatus": "Delivered",
                "actualDeliveryTime": "2026-08-15T09:00:00Z",
                "receivedAt": "2026-08-10T09:00:00Z",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "history": [{"seen_at": "2026-08-10T09:00:00Z", "deliveryStatus": "OnItsWay"}]
            })),
        ];
        let stats = Stats::compute(&parcels, now(), 365);
        assert_eq!(stats.total, 3);
        assert_eq!(stats.active, 1);
        assert_eq!(stats.delivered, 2);

        let status_labels: Vec<_> = stats
            .by_status
            .iter()
            .map(|b| (b.label.as_str(), b.count))
            .collect();
        assert_eq!(status_labels, vec![("On its way", 1), ("Delivered", 2)]);

        let carrier: Vec<_> = stats
            .by_carrier
            .iter()
            .map(|b| (b.label.as_str(), b.count))
            .collect();
        assert_eq!(carrier, vec![("Royal Mail", 2), ("DHL", 1)]);
    }

    #[test]
    fn sent_parcels_are_counted_apart_from_received_ones() {
        let parcels = vec![
            parcel(json!({
                "trackingNumber": "A",
                "deliveryStatus": "Delivered",
                "actualDeliveryTime": "2026-09-01T09:00:00Z",
                "provider": {"@id": "dhl", "name": "DHL"},
            })),
            parcel(json!({
                "trackingNumber": "B",
                "deliveryStatus": "Delivered",
                "actualDeliveryTime": "2026-09-02T09:00:00Z",
                "receivedAt": "2026-08-30T09:00:00Z",
                "provider": {"@id": "evri", "name": "Evri"},
                "mailsift:direction": "outgoing",
            })),
            parcel(json!({
                "trackingNumber": "C",
                "deliveryStatus": "OnItsWay",
                "provider": {"@id": "evri", "name": "Evri"},
                "mailsift:direction": "outgoing",
            })),
        ];
        let stats = Stats::compute(&parcels, now(), 365);
        assert_eq!(stats.total, 1);
        assert_eq!(stats.sent, 2);
        assert_eq!(stats.active, 0);
        assert_eq!(stats.delivered, 1);
        let carrier: Vec<_> = stats
            .by_carrier
            .iter()
            .map(|b| (b.label.as_str(), b.count))
            .collect();
        assert_eq!(carrier, vec![("DHL", 1)]);
        let september = stats.deliveries_by_month.last().unwrap();
        assert_eq!((september.month.as_str(), september.count), ("2026-09", 1));
        assert!(stats.delivery_time.is_none());
    }

    #[test]
    fn merchant_column_only_counts_records_with_a_seller() {
        let parcels = vec![
            parcel(json!({
                "trackingNumber": "A",
                "seller": "Acme",
                "deliveryStatus": "OnItsWay"
            })),
            parcel(json!({
                "trackingNumber": "B",
                "seller": "Acme",
                "deliveryStatus": "OnItsWay"
            })),
            parcel(json!({
                "trackingNumber": "C",
                "deliveryStatus": "OnItsWay"
            })),
        ];
        let stats = Stats::compute(&parcels, now(), 365);
        assert_eq!(stats.total, 3);
        assert_eq!(
            stats
                .by_merchant
                .iter()
                .map(|b| (b.label.as_str(), b.count))
                .collect::<Vec<_>>(),
            vec![("Acme", 2)]
        );
    }

    #[test]
    fn merchant_column_counts_top_level_merchant_forms() {
        let parcels = vec![
            parcel(json!({"trackingNumber": "A", "merchant": "Pimoroni"})),
            parcel(json!({
                "trackingNumber": "B",
                "merchant": {"@type": "Organization", "name": "Pimoroni"}
            })),
        ];
        let stats = Stats::compute(&parcels, now(), 365);
        assert_eq!(
            stats
                .by_merchant
                .iter()
                .map(|b| (b.label.as_str(), b.count))
                .collect::<Vec<_>>(),
            vec![("Pimoroni", 2)]
        );
    }

    #[test]
    fn deliveries_by_month_places_a_delivery_in_its_utc_month() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "A",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2026-07-04T09:00:00Z",
            "receivedAt": "2026-07-01T09:00:00Z",
        }))];
        let stats = Stats::compute(&parcels, now(), 365);
        let jul = stats
            .deliveries_by_month
            .iter()
            .find(|m| m.month == "2026-07")
            .unwrap();
        assert_eq!(jul.count, 1);
        assert_eq!(
            stats
                .deliveries_by_month
                .iter()
                .map(|m| m.count)
                .sum::<usize>(),
            1
        );
    }

    #[test]
    fn deliveries_outside_the_window_are_dropped() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "A",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2020-01-01T09:00:00Z",
            "receivedAt": "2019-12-30T09:00:00Z",
        }))];
        let stats = Stats::compute(&parcels, now(), 365);
        assert_eq!(
            stats
                .deliveries_by_month
                .iter()
                .map(|m| m.count)
                .sum::<usize>(),
            0
        );
    }

    #[test]
    fn transit_time_uses_first_seen_to_delivered_at() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "A",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2026-08-10T09:00:00Z",
            "history": [
                {"receivedAt": "2026-08-01T09:00:00Z", "deliveryStatus": "OnItsWay"},
                {"receivedAt": "2026-08-05T09:00:00Z", "deliveryStatus": "OutForDelivery"}
            ]
        }))];
        let stats = Stats::compute(&parcels, now(), 365);
        let d = stats.delivery_time.unwrap();
        assert_eq!(d.sample, 1);
        assert_eq!(d.median_days, 9);
        assert_eq!(d.mean_days, 9);
        assert_eq!(d.max_days, 9);
    }

    #[test]
    fn transit_time_ignores_records_without_a_delivery_timestamp() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "A",
            "deliveryStatus": "Delivered",
            "history": [{"receivedAt": "2026-08-01T09:00:00Z", "deliveryStatus": "Delivered"}]
        }))];
        let stats = Stats::compute(&parcels, now(), 365);
        assert!(stats.delivery_time.is_none());
    }

    #[test]
    fn overdue_parcels_are_counted() {
        let parcels = vec![
            parcel(json!({
                "trackingNumber": "A",
                "deliveryStatus": "OnItsWay",
                "expectedArrivalUntil": "2026-08-01",
                "receivedAt": "2026-07-25T09:00:00Z",
            })),
            parcel(json!({
                "trackingNumber": "B",
                "deliveryStatus": "OnItsWay",
                "expectedArrivalUntil": "2027-01-01",
                "receivedAt": "2026-08-25T09:00:00Z",
            })),
        ];
        let stats = Stats::compute(&parcels, now(), 365);
        assert_eq!(stats.overdue, 1);
    }
}

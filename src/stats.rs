//! Aggregate figures across every parcel on disk, for the statistics
//! page. All counts and averages are derived from the same records the
//! dashboard shows, so a parcel dropped from the overview (past the
//! retention window) is still counted here.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use chrono_tz::Tz;
use serde::Serialize;
use utoipa::ToSchema;

use crate::parcel::{DeliveryStatus, Parcel};

/// A single row of a labelled count, sortable in the order the UI wants.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Bucket {
    pub label: String,
    pub count: usize,
}

/// A month with its delivery count. The label is `YYYY-MM` so it sorts
/// lexicographically the same way it sorts chronologically.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MonthCount {
    pub month: String,
    pub count: usize,
}

/// Time-to-delivery stats over parcels that were delivered.
#[derive(Debug, Clone, Serialize, ToSchema)]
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

/// Groups with fewer measurable parcels than this are left out of the
/// per-carrier and per-merchant delivery-performance tables; a median
/// of two parcels says little.
pub const MIN_SAMPLE: usize = 5;

/// How often a carrier delivered by the date it last promised.
///
/// Only delivered parcels with an expected arrival count. The promise
/// is whatever the record holds now, which carrier polls overwrite, so
/// this measures the final estimate rather than the first one. Days are
/// compared, not instants: the delivery time is a UTC timestamp and the
/// expected date a local one, so a delivery shortly before local
/// midnight may land on the neighbouring day.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OnTime {
    pub label: String,
    /// Delivered parcels with an expected arrival.
    pub sample: usize,
    /// Delivered on or before the last day of the expected window.
    pub on_time: usize,
    /// Of `on_time`, delivered before the window's first day.
    pub early: usize,
    /// Delivered after the last day of the expected window.
    pub late: usize,
    /// `on_time` as a rounded percentage of `sample`.
    pub on_time_percent: u32,
    /// Median days past the window's last day, over late parcels.
    pub median_days_late: Option<u32>,
}

/// Days from dispatch to delivery for one carrier or merchant.
///
/// Dispatch is the mail date of the earliest history entry saying the
/// parcel is on its way (shipped, dispatched, in transit). Order
/// confirmations and label-created notices come before the parcel
/// moves, and polled carrier entries only record when we polled, so
/// neither counts. Days are whole UTC calendar days between the two.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DispatchToDelivery {
    pub label: String,
    pub sample: usize,
    /// Lower median.
    pub median_days: u32,
    /// 90th percentile, nearest rank.
    pub p90_days: u32,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Stats {
    pub total: usize,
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
    /// Deliveries per month in the display timezone for the last 12
    /// months up to `now`, oldest first. Months with no deliveries are
    /// included as zeroes.
    pub deliveries_by_month: Vec<MonthCount>,
    /// Time-to-delivery stats, when any delivered parcel has both a
    /// first-seen timestamp and a delivery timestamp.
    pub delivery_time: Option<DeliveryTime>,
    /// On-time delivery per carrier, largest sample first. Carriers
    /// with fewer than `MIN_SAMPLE` measurable parcels are omitted.
    pub on_time_by_carrier: Vec<OnTime>,
    /// Dispatch-to-delivery time per carrier, largest sample first,
    /// omitting groups below `MIN_SAMPLE`.
    pub dispatch_to_delivery_by_carrier: Vec<DispatchToDelivery>,
    /// The same per merchant, by the name as recorded.
    pub dispatch_to_delivery_by_merchant: Vec<DispatchToDelivery>,
}

impl Stats {
    /// `tz` decides which day is today, for overdue parcels, and which
    /// month a delivery falls in.
    pub fn compute(parcels: &[Parcel], now: DateTime<Utc>, tz: Tz, stale_after_days: i64) -> Self {
        let today = now.with_timezone(&tz).date_naive();
        let mut by_status: HashMap<DeliveryStatus, usize> = HashMap::new();
        let mut by_carrier: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_merchant: BTreeMap<String, usize> = BTreeMap::new();
        let mut overdue = 0;
        let mut active = 0;
        let mut delivered = 0;
        let mut durations_days: Vec<i64> = Vec::new();

        for parcel in parcels {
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
            if parcel.is_overdue(today) {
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
            total: parcels.len(),
            active,
            overdue,
            delivered,
            by_status: order_by_status(&by_status),
            by_carrier: order_by_count(by_carrier),
            by_merchant: order_by_count(by_merchant),
            deliveries_by_month: deliveries_by_month(parcels, now, tz),
            delivery_time: DeliveryTime::from_days(durations_days),
            on_time_by_carrier: on_time_by_carrier(parcels),
            dispatch_to_delivery_by_carrier: dispatch_to_delivery(parcels, |p| {
                Some(p.carrier_label().to_string())
            }),
            dispatch_to_delivery_by_merchant: dispatch_to_delivery(parcels, |p| p.merchant.clone()),
        }
    }
}

/// When a delivered parcel arrived, as a UTC date. None for anything
/// not delivered, which also rules out stale and returned parcels.
fn delivery_date(parcel: &Parcel) -> Option<NaiveDate> {
    if parcel.effective_status() != DeliveryStatus::Delivered {
        return None;
    }
    parcel.delivery_time().map(|t| t.date_naive())
}

fn on_time_by_carrier(parcels: &[Parcel]) -> Vec<OnTime> {
    // Per carrier: (days past the window's start, days past its end).
    let mut groups: BTreeMap<String, Vec<(i64, i64)>> = BTreeMap::new();
    for parcel in parcels {
        let (Some(delivered), Some(end)) = (delivery_date(parcel), parcel.expected_arrival) else {
            continue;
        };
        // A poll revises only the window's end, which can leave a stale
        // start after it.
        let start = parcel
            .expected_arrival_from
            .map_or(end, |f| f.date().min(end));
        groups
            .entry(parcel.carrier_label().to_string())
            .or_default()
            .push(((delivered - start).num_days(), (delivered - end).num_days()));
    }
    let mut out: Vec<OnTime> = groups
        .into_iter()
        .filter(|(_, v)| v.len() >= MIN_SAMPLE)
        .map(|(label, v)| {
            let sample = v.len();
            let early = v.iter().filter(|(from_start, _)| *from_start < 0).count();
            let mut days_late: Vec<i64> = v
                .iter()
                .map(|(_, from_end)| *from_end)
                .filter(|d| *d > 0)
                .collect();
            days_late.sort();
            let late = days_late.len();
            let on_time = sample - late;
            OnTime {
                label,
                sample,
                on_time,
                early,
                late,
                on_time_percent: ((on_time * 100 + sample / 2) / sample) as u32,
                median_days_late: (!days_late.is_empty()).then(|| lower_median(&days_late) as u32),
            }
        })
        .collect();
    out.sort_by(|a, b| b.sample.cmp(&a.sample).then_with(|| a.label.cmp(&b.label)));
    out
}

/// The mail date of the earliest history entry saying the parcel is on
/// its way.
fn dispatched_on(parcel: &Parcel) -> Option<NaiveDate> {
    parcel
        .events
        .iter()
        .filter(|e| {
            e.status.as_deref().map(DeliveryStatus::parse) == Some(DeliveryStatus::OnItsWay)
        })
        .filter_map(|e| e.received_at)
        .min()
        .map(|t| t.date_naive())
}

fn dispatch_to_delivery(
    parcels: &[Parcel],
    key: impl Fn(&Parcel) -> Option<String>,
) -> Vec<DispatchToDelivery> {
    let mut groups: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for parcel in parcels {
        let (Some(dispatched), Some(delivered), Some(label)) =
            (dispatched_on(parcel), delivery_date(parcel), key(parcel))
        else {
            continue;
        };
        let days = (delivered - dispatched).num_days();
        // A delivery before dispatch means a backfilled or mis-dated
        // record, not a measurement.
        if days >= 0 {
            groups.entry(label).or_default().push(days);
        }
    }
    let mut out: Vec<DispatchToDelivery> = groups
        .into_iter()
        .filter(|(_, v)| v.len() >= MIN_SAMPLE)
        .map(|(label, mut days)| {
            days.sort();
            DispatchToDelivery {
                label,
                sample: days.len(),
                median_days: lower_median(&days) as u32,
                p90_days: days[(days.len() * 9).div_ceil(10) - 1] as u32,
            }
        })
        .collect();
    out.sort_by(|a, b| b.sample.cmp(&a.sample).then_with(|| a.label.cmp(&b.label)));
    out
}

/// Lower median of a sorted, non-empty slice: honest with a small
/// sample and avoids inventing a half-day nobody experienced.
fn lower_median(sorted: &[i64]) -> i64 {
    sorted[(sorted.len() - 1) / 2]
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
    DeliveryStatus::ALL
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

fn deliveries_by_month(parcels: &[Parcel], now: DateTime<Utc>, tz: Tz) -> Vec<MonthCount> {
    let months = last_twelve_months(now.with_timezone(&tz));
    let mut counts: BTreeMap<String, usize> = months.iter().map(|m| (m.clone(), 0)).collect();
    let earliest = months.first().cloned().unwrap_or_default();
    for parcel in parcels {
        if let Some(when) = parcel.delivered_at.map(|t| t.with_timezone(&tz)) {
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
fn last_twelve_months(now: impl Datelike) -> Vec<String> {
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
        let stats = Stats::compute(&[], now(), Tz::UTC, 365);
        assert_eq!(stats.total, 0);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
        assert!(stats.delivery_time.is_none());
    }

    #[test]
    fn on_time_by_carrier_compares_delivery_date_with_the_window_end() {
        let dpd = |extra: Value| {
            let mut v = json!({
                "trackingNumber": "X",
                "deliveryStatus": "Delivered",
                "provider": {"@id": "dpd", "name": "DPD"},
            });
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parcel(v)
        };
        let mut parcels = vec![
            // Before the window opens: early, and on time.
            dpd(json!({
                "expectedArrivalFrom": "2026-08-10",
                "expectedArrivalUntil": "2026-08-11",
                "actualDeliveryTime": "2026-08-09T10:00:00Z",
            })),
            dpd(json!({
                "expectedArrivalUntil": "2026-08-11",
                "actualDeliveryTime": "2026-08-11T20:00:00Z",
            })),
            // Hours after a timed window, but on the same day.
            dpd(json!({
                "expectedArrivalFrom": "2026-08-11T12:42:00",
                "expectedArrivalUntil": "2026-08-11T13:42:00",
                "actualDeliveryTime": "2026-08-11T18:00:00Z",
            })),
            dpd(json!({
                "expectedArrivalUntil": "2026-08-11",
                "actualDeliveryTime": "2026-08-12T09:00:00Z",
            })),
            dpd(json!({
                "expectedArrivalUntil": "2026-08-11",
                "actualDeliveryTime": "2026-08-14T09:00:00Z",
            })),
            // Delivery time from the history, with a start left behind
            // after the end was revised earlier.
            dpd(json!({
                "deliveryStatus": "OnItsWay",
                "expectedArrivalFrom": "2026-08-13",
                "expectedArrivalUntil": "2026-08-11",
                "history": [
                    {"receivedAt": "2026-08-16T09:00:00Z", "deliveryStatus": "Delivered"}
                ],
            })),
            // Not measurable: no promise, or not delivered.
            dpd(json!({"actualDeliveryTime": "2026-08-14T09:00:00Z"})),
            dpd(json!({
                "deliveryStatus": "OnItsWay",
                "expectedArrivalUntil": "2026-08-11",
            })),
        ];
        // Below MIN_SAMPLE, so left out.
        for _ in 0..4 {
            parcels.push(parcel(json!({
                "trackingNumber": "R",
                "deliveryStatus": "Delivered",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "expectedArrivalUntil": "2026-08-11",
                "actualDeliveryTime": "2026-08-11T09:00:00Z",
            })));
        }
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
        let rows: Vec<_> = stats
            .on_time_by_carrier
            .iter()
            .map(|r| {
                (
                    r.label.as_str(),
                    r.sample,
                    r.on_time,
                    r.early,
                    r.late,
                    r.on_time_percent,
                    r.median_days_late,
                )
            })
            .collect();
        assert_eq!(rows, vec![("DPD", 6, 3, 1, 3, 50, Some(3))]);
    }

    #[test]
    fn dispatch_to_delivery_counts_from_the_first_on_its_way_mail() {
        let shipment = |carrier: &str, merchant: &str, dispatched: &str, delivered: Value| {
            let mut v = json!({
                "trackingNumber": "X",
                "deliveryStatus": "Delivered",
                "seller": merchant,
                "provider": {"name": carrier},
                "history": [
                    // The order confirmation predates dispatch.
                    {"receivedAt": "2026-07-01T09:00:00Z", "deliveryStatus": "OrderProcessing"},
                    {"receivedAt": dispatched, "deliveryStatus": "OrderInTransit"},
                    {"seen_at": "2026-07-01T09:00:00Z", "deliveryStatus": "OnItsWay", "source": "dpd"},
                ],
            });
            v.as_object_mut()
                .unwrap()
                .extend(delivered.as_object().unwrap().clone());
            parcel(v)
        };
        let at = |t: &str| json!({"actualDeliveryTime": t});
        let parcels = vec![
            // Dispatched late in the evening, delivered next morning.
            shipment(
                "Amazon",
                "Amazon",
                "2026-08-01T22:00:00Z",
                at("2026-08-02T08:00:00Z"),
            ),
            shipment(
                "Amazon",
                "Amazon",
                "2026-08-01T09:00:00Z",
                at("2026-08-02T18:00:00Z"),
            ),
            shipment(
                "Amazon",
                "Amazon",
                "2026-08-01T09:00:00Z",
                at("2026-08-03T09:00:00Z"),
            ),
            shipment(
                "Amazon",
                "Amazon",
                "2026-08-01T09:00:00Z",
                at("2026-08-04T09:00:00Z"),
            ),
            shipment(
                "Amazon",
                "Amazon",
                "2026-08-01T09:00:00Z",
                json!({"history": [
                    {"receivedAt": "2026-08-01T09:00:00Z", "deliveryStatus": "OrderInTransit"},
                    {"receivedAt": "2026-08-08T09:00:00Z", "deliveryStatus": "OrderDelivered"}
                ]}),
            ),
            // Below MIN_SAMPLE for both Royal Mail and Pimoroni.
            shipment(
                "Royal Mail",
                "Pimoroni",
                "2026-08-01T09:00:00Z",
                at("2026-08-02T09:00:00Z"),
            ),
            shipment(
                "Royal Mail",
                "Pimoroni",
                "2026-08-01T09:00:00Z",
                at("2026-08-03T09:00:00Z"),
            ),
            // Delivered before it was dispatched: not a measurement.
            shipment(
                "Amazon",
                "Amazon",
                "2026-08-05T09:00:00Z",
                at("2026-08-04T09:00:00Z"),
            ),
            // Not delivered.
            shipment(
                "Amazon",
                "Amazon",
                "2026-08-01T09:00:00Z",
                json!({"deliveryStatus": "OnItsWay"}),
            ),
            // No on-its-way mail to date dispatch by.
            parcel(json!({
                "trackingNumber": "Y",
                "deliveryStatus": "Delivered",
                "seller": "Amazon",
                "provider": {"name": "Amazon"},
                "actualDeliveryTime": "2026-08-04T09:00:00Z",
                "history": [{"receivedAt": "2026-08-01T09:00:00Z", "deliveryStatus": "OrderProcessing"}],
            })),
        ];
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
        let rows = |v: &[DispatchToDelivery]| {
            v.iter()
                .map(|r| (r.label.clone(), r.sample, r.median_days, r.p90_days))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows(&stats.dispatch_to_delivery_by_carrier),
            vec![("Amazon".to_string(), 5, 2, 7)]
        );
        assert_eq!(
            rows(&stats.dispatch_to_delivery_by_merchant),
            vec![("Amazon".to_string(), 5, 2, 7)]
        );
    }

    #[test]
    fn lower_median_picks_the_lower_middle_of_an_even_sample() {
        assert_eq!(lower_median(&[1, 2, 3, 4]), 2);
        assert_eq!(lower_median(&[1, 2, 3]), 2);
        assert_eq!(lower_median(&[5]), 5);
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
        let stats = Stats::compute(&parcels, now(), Tz::UTC, 365);
        assert_eq!(stats.overdue, 1);
    }

    #[test]
    fn overdue_uses_the_local_date() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "A",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-09-03",
            "receivedAt": "2026-09-01T09:00:00Z",
        }))];
        // 23:30 UTC on the 3rd is already the 4th in Amsterdam.
        let late = DateTime::parse_from_rfc3339("2026-09-03T23:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(Stats::compute(&parcels, late, Tz::UTC, 365).overdue, 0);
        assert_eq!(
            Stats::compute(&parcels, late, Tz::Europe__Amsterdam, 365).overdue,
            1
        );
    }

    #[test]
    fn deliveries_are_bucketed_by_local_month() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "A",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2026-08-31T22:30:00Z",
        }))];
        let count = |tz| {
            Stats::compute(&parcels, now(), tz, 365)
                .deliveries_by_month
                .into_iter()
                .filter(|m| m.count > 0)
                .map(|m| (m.month, m.count))
                .collect::<Vec<_>>()
        };
        assert_eq!(count(Tz::UTC), vec![("2026-08".to_string(), 1)]);
        assert_eq!(
            count(Tz::Europe__Amsterdam),
            vec![("2026-09".to_string(), 1)]
        );
    }
}

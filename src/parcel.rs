//! The on-disk parcel record, as written by mailsift's parcel target.
//!
//! mailsift files each parcel at `<parcels_dir>/<tracking-number>.json`
//! as loose schema.org `ParcelDelivery` JSON, merging follow-up emails
//! onto the same record and appending to a `history` array. We read
//! those files, and when a carrier poll turns up a newer status we
//! merge it back using the same semantics so mailsift and doorstep
//! stay interchangeable writers of the same file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

/// A parcel's carrier-assigned tracking number.
///
/// The invariant: ASCII alphanumerics, hyphens and underscores only, and
/// never empty. That rule is what makes a tracking number safe to drop
/// into a filename or URL path; constructing a `TrackingNumber` moves
/// the check up front so later code can treat the value as trusted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, ToSchema)]
#[schema(
    value_type = String,
    format = "tracking-number",
    pattern = r"^[A-Za-z0-9_-]+$",
    example = "1Z999AA10123456784",
)]
pub struct TrackingNumber(String);

/// Rejection returned by `TrackingNumber::try_new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidTrackingNumber {
    Empty,
    BadChar(char),
}

impl std::fmt::Display for InvalidTrackingNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("tracking number is empty"),
            Self::BadChar(c) => {
                write!(f, "tracking number contains invalid character {c:?}")
            }
        }
    }
}

impl std::error::Error for InvalidTrackingNumber {}

impl TrackingNumber {
    /// Construct a tracking number, validating the format. Rejects
    /// empty strings and anything outside `[A-Za-z0-9_-]`.
    pub fn try_new(raw: impl Into<String>) -> std::result::Result<Self, InvalidTrackingNumber> {
        let s = raw.into();
        if s.is_empty() {
            return Err(InvalidTrackingNumber::Empty);
        }
        if let Some(c) = s
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_'))
        {
            return Err(InvalidTrackingNumber::BadChar(c));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Display for TrackingNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TrackingNumber {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for TrackingNumber {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for TrackingNumber {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for TrackingNumber {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl std::str::FromStr for TrackingNumber {
    type Err = InvalidTrackingNumber;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

impl<'de> Deserialize<'de> for TrackingNumber {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::try_new(s).map_err(serde::de::Error::custom)
    }
}

/// Where a parcel is in its journey. Mirrors schema.org's
/// `DeliveryEvent` vocabulary, which is what extractors emit into
/// `deliveryStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Default, ToSchema)]
pub enum DeliveryStatus {
    Scheduled,
    OnItsWay,
    OutForDelivery,
    Delivered,
    Returned,
    Problem,
    /// The default: no carrier has said anything new, so leave the
    /// record's existing status alone.
    #[default]
    Unknown,
}

impl DeliveryStatus {
    /// Every status, in journey order.
    pub const ALL: [Self; 7] = [
        Self::Scheduled,
        Self::OnItsWay,
        Self::OutForDelivery,
        Self::Delivered,
        Self::Returned,
        Self::Problem,
        Self::Unknown,
    ];

    /// Parse the free-form `deliveryStatus` string carriers and
    /// extractors use. Matching is case- and separator-insensitive so
    /// `OutForDelivery`, `out_for_delivery` and `Out for delivery` all
    /// land in the same bucket.
    ///
    /// Both schema.org vocabularies show up in practice: `DeliveryEvent`
    /// values like `OutForDelivery`, and `OrderStatus` ones like
    /// `OrderDelivered`, which mailsift's Amazon extractor emits.
    pub fn parse(raw: &str) -> Self {
        let normalised: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        match normalised.as_str() {
            "scheduled" | "preadvice" | "labelcreated" | "infonotice" | "orderprocessing"
            | "orderpaymentdue" => Self::Scheduled,
            "onitsway" | "intransit" | "transit" | "dispatched" | "shipped" | "orderintransit" => {
                Self::OnItsWay
            }
            "outfordelivery" | "withcourier" | "outfordeliverytoday" => Self::OutForDelivery,
            "delivered" | "deliveredtoneighbour" | "collected" | "orderdelivered" => {
                Self::Delivered
            }
            "returned" | "returnedtosender" | "returntosender" | "orderreturned" => Self::Returned,
            "problem" | "exception" | "failedattempt" | "delayed" | "lost" | "orderproblem"
            | "ordercancelled" => Self::Problem,
            _ => Self::Unknown,
        }
    }

    /// The value we write back into `deliveryStatus`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "Scheduled",
            Self::OnItsWay => "OnItsWay",
            Self::OutForDelivery => "OutForDelivery",
            Self::Delivered => "Delivered",
            Self::Returned => "Returned",
            Self::Problem => "Problem",
            Self::Unknown => "Unknown",
        }
    }

    /// Human-readable label for the dashboard.
    pub fn label(self) -> &'static str {
        match self {
            Self::Scheduled => "Scheduled",
            Self::OnItsWay => "On its way",
            Self::OutForDelivery => "Out for delivery",
            Self::Delivered => "Delivered",
            Self::Returned => "Returned",
            Self::Problem => "Problem",
            Self::Unknown => "Unknown",
        }
    }

    /// Whether the parcel has reached a terminal state. Terminal
    /// parcels move to the "previous" list in the UI and stop being
    /// polled.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Delivered | Self::Returned)
    }
}

/// One end of a promised delivery window. Carriers report this either
/// as a bare date (USPS's "we expect it 2026-08-28") or with a time of
/// day (DPD's "between 12:42 and 13:42"); keeping the variants apart
/// means the UI can show the time when there is one without guessing
/// from a magic midnight.
///
/// The date and time are the carrier's own, read in whatever offset it
/// gave, so a window at 00:30 on the 6th stays on the 6th.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(untagged)]
pub enum ExpectedArrival {
    Date(NaiveDate),
    /// A time with no offset, as DPD gives its windows.
    NaiveDateTime(NaiveDateTime),
    DateTime(DateTime<FixedOffset>),
}

impl ExpectedArrival {
    pub fn date(self) -> NaiveDate {
        match self {
            Self::Date(d) => d,
            Self::NaiveDateTime(dt) => dt.date(),
            Self::DateTime(dt) => dt.date_naive(),
        }
    }

    pub fn time(self) -> Option<chrono::NaiveTime> {
        match self {
            Self::Date(_) => None,
            Self::NaiveDateTime(dt) => Some(dt.time()),
            Self::DateTime(dt) => Some(dt.time()),
        }
    }
}

/// How close a parcel waiting at a pickup point is to being sent back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PickupUrgency {
    /// The collection deadline is within [`PICKUP_DUE_SOON`].
    DueSoon,
    /// The collection deadline has passed and nobody has reported the
    /// parcel collected or returned.
    Expired,
}

impl PickupUrgency {
    pub fn label(self) -> &'static str {
        match self {
            Self::DueSoon => "Due soon",
            Self::Expired => "Expired",
        }
    }
}

/// How long before the collection deadline a pickup counts as due soon.
pub const PICKUP_DUE_SOON: TimeDelta = TimeDelta::hours(24);

/// A parcel record loaded from disk. The full JSON is retained in
/// `raw` so that a merge-back preserves every field an extractor set,
/// including ones doorstep knows nothing about.
#[derive(Debug, Clone)]
pub struct Parcel {
    pub path: PathBuf,
    pub tracking_number: TrackingNumber,
    pub carrier_id: Option<String>,
    pub carrier_name: Option<String>,
    pub status: DeliveryStatus,
    pub tracking_url: Option<String>,
    /// Delivery postcode, when the extractor captured one. The UK
    /// consumer couriers key their lookups on it as well as the
    /// tracking number.
    pub postcode: Option<String>,
    pub description: Option<String>,
    /// Who sent the parcel: the shop, not the carrier.
    pub merchant: Option<String>,
    /// The order this parcel belongs to, when the record names one.
    pub order_number: Option<String>,
    /// What is in the parcel, from `itemShipped`.
    pub items: Vec<Item>,
    pub received_at: Option<DateTime<FixedOffset>>,
    pub expected_arrival: Option<NaiveDate>,
    /// Start of the carrier's promised delivery window, when the
    /// record gives one. DPD's "we'll be with you between 12:42 and
    /// 13:42" lives here; bare-date records leave it `None`.
    pub expected_arrival_from: Option<ExpectedArrival>,
    /// End of the delivery window, matching `expected_arrival_from`.
    pub expected_arrival_until: Option<ExpectedArrival>,
    pub delivered_at: Option<DateTime<FixedOffset>>,
    pub last_polled: Option<DateTime<FixedOffset>>,
    pub events: Vec<TrackingEvent>,
    pub raw: Value,
}

/// One product in a parcel, from a schema.org `Product`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct Item {
    pub name: String,
    pub url: Option<String>,
    pub image: Option<String>,
}

impl Item {
    /// Read a `Product`, which is only useful to us when it has a name.
    pub(crate) fn from_product(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        Some(Self {
            name: str_field(obj, "name")?,
            url: str_field(obj, "url"),
            // schema.org allows image to be a URL or an ImageObject.
            image: obj.get("image").and_then(|v| match v {
                Value::Object(o) => str_field(o, "contentUrl"),
                _ => v.as_str().map(str::to_string),
            }),
        })
    }
}

/// One entry from the record's `history` array: a status the parcel
/// was observed in, either from an email or from a carrier poll.
///
/// The pickup fields mirror pending.schema.org's `DeliveryEvent`
/// vocabulary. When a parcel is routed to a pickup point, the carrier
/// poll that observes it appends a history entry carrying the collection
/// code and window rather than stamping the top-level record, keeping
/// the parcel object clean and the state-transition auditable.
#[derive(Debug, Clone, Serialize)]
pub struct TrackingEvent {
    /// When the entry was recorded.
    pub seen_at: Option<DateTime<FixedOffset>>,
    /// When the event actually happened: the source mail's date, or
    /// the carrier's event time for a polled entry. mailsift processes
    /// a mailbox in whatever order it finds it, so this -- not
    /// `seen_at` -- is what orders a parcel's history.
    pub received_at: Option<DateTime<FixedOffset>>,
    pub status: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    /// ISO 3166-1 alpha-2 code of the country `location` is in, from
    /// the entry's `addressCountry`.
    pub country: Option<String>,
    /// Which source reported it: `"mail"` for a mailsift-filed entry,
    /// or the carrier id for one we polled.
    pub source: Option<String>,
    /// Pickup PIN / retail barcode, when the parcel is at a locker or
    /// parcel shop. Maps to `accessCode` on `DeliveryEvent`.
    pub pickup_code: Option<String>,
    /// When the parcel became collectable. Maps to `availableFrom`.
    pub pickup_available_from: Option<DateTime<FixedOffset>>,
    /// Deadline before the parcel is returned to sender. Maps to
    /// `availableThrough`.
    pub pickup_available_through: Option<DateTime<FixedOffset>>,
    /// Promised-delivery window as stamped on this event, when the
    /// source gives one. Carriers like DPD put the "with you between
    /// 12:42 and 13:42" window on the "Out for delivery" event.
    pub expected_arrival_from: Option<ExpectedArrival>,
    pub expected_arrival_until: Option<ExpectedArrival>,
}

impl Parcel {
    /// Load a parcel from a mailsift `<tracking>.json` file.
    pub fn load(path: &Path) -> Result<Self> {
        let body = fs::read_to_string(path)
            .with_context(|| format!("reading parcel {}", path.display()))?;
        let raw: Value = serde_json::from_str(&body)
            .with_context(|| format!("parsing parcel {}", path.display()))?;
        Self::from_value(path.to_path_buf(), raw)
    }

    fn from_value(path: PathBuf, raw: Value) -> Result<Self> {
        let obj = raw
            .as_object()
            .with_context(|| format!("parcel {} is not a JSON object", path.display()))?;

        // mailsift keys the file by trackingNumber, falling back to
        // identifier; mirror that so we agree on the dedup key.
        let tracking_raw = str_field(obj, "trackingNumber")
            .or_else(|| str_field(obj, "identifier"))
            .with_context(|| format!("parcel {} has no trackingNumber", path.display()))?;
        let tracking_number = TrackingNumber::try_new(tracking_raw)
            .with_context(|| format!("parcel {}", path.display()))?;

        let provider = obj.get("provider").and_then(Value::as_object);
        let carrier_id = provider.and_then(|p| str_field(p, "@id"));
        let carrier_name = provider.and_then(|p| str_field(p, "name"));

        let status = obj
            .get("deliveryStatus")
            .and_then(Value::as_str)
            .map(DeliveryStatus::parse)
            .unwrap_or(DeliveryStatus::Unknown);

        let events: Vec<TrackingEvent> = obj
            .get("history")
            .and_then(Value::as_array)
            .map(|entries| entries.iter().map(parse_event).collect())
            .unwrap_or_default();

        let (expected_arrival_from, expected_arrival_until) = read_expected_window(obj, &events);
        let expected_arrival = expected_arrival_until
            .or(expected_arrival_from)
            .map(ExpectedArrival::date);

        Ok(Self {
            tracking_number,
            carrier_id,
            carrier_name,
            status,
            tracking_url: safe_url(obj, "trackingUrl").or_else(|| safe_url(obj, "url")),
            postcode: str_field(obj, "deliveryPostalCode").or_else(|| {
                obj.get("deliveryAddress")
                    .and_then(Value::as_object)
                    .and_then(|a| str_field(a, "postalCode"))
            }),
            description: str_field(obj, "description").or_else(|| str_field(obj, "name")),
            merchant: obj
                .get("partOfOrder")
                .and_then(|o| o.get("seller"))
                .and_then(name_of)
                .or_else(|| obj.get("merchant").and_then(name_of))
                .or_else(|| obj.get("seller").and_then(name_of)),
            order_number: str_field(obj, "orderNumber"),
            items: obj.get("itemShipped").map(parse_items).unwrap_or_default(),
            received_at: obj
                .get("receivedAt")
                .and_then(Value::as_str)
                .and_then(parse_timestamp),
            expected_arrival,
            expected_arrival_from,
            expected_arrival_until,
            delivered_at: obj
                .get("actualDeliveryTime")
                .and_then(Value::as_str)
                .and_then(parse_timestamp),
            last_polled: obj
                .get("lastPolledAt")
                .and_then(Value::as_str)
                .and_then(parse_timestamp),
            events,
            path,
            raw,
        })
    }

    /// The status to believe, which is not always the stored one.
    ///
    /// Older mailsift versions could overwrite `deliveryStatus` with
    /// an older mail's status, leaving a delivered parcel claiming to
    /// be in transit. When a history entry says the parcel reached a
    /// terminal state, that wins: a parcel does not un-deliver. Newly
    /// filed records no longer have this problem, but the ones already
    /// on disk do.
    pub fn effective_status(&self) -> DeliveryStatus {
        if self.status.is_final() {
            return self.status;
        }
        self.events
            .iter()
            .filter_map(|e| e.status.as_deref())
            .map(DeliveryStatus::parse)
            .find(|s| s.is_final())
            .unwrap_or(self.status)
    }

    /// When the parcel was delivered. Falls back to the mail date of the
    /// earliest delivery entry in the history for records without an
    /// `actualDeliveryTime`, which includes those `effective_status`
    /// corrects.
    pub fn delivery_time(&self) -> Option<DateTime<FixedOffset>> {
        self.delivered_at.or_else(|| {
            self.events
                .iter()
                .filter(|e| {
                    e.status.as_deref().map(DeliveryStatus::parse)
                        == Some(DeliveryStatus::Delivered)
                })
                .filter_map(|e| e.received_at)
                .min()
        })
    }

    /// Parcels still worth polling: anything that hasn't reached a
    /// terminal state.
    pub fn is_active(&self) -> bool {
        !self.effective_status().is_final()
    }

    /// Parcels to list as in transit and to poll: not in a terminal
    /// state, and not gone quiet for `stale_after_days`.
    pub fn is_in_flight(&self, now: DateTime<Utc>, stale_after_days: i64) -> bool {
        self.is_active() && !self.is_stale(now, stale_after_days)
    }

    /// Whether the parcel has gone quiet for long enough that its
    /// stored status can no longer be trusted.
    ///
    /// Carriers stop emailing once a parcel is done, and not every
    /// delivery produces a final notification -- so an old record
    /// stuck at "out for delivery" means the trail went cold, not that
    /// the parcel is still out. Reporting that indefinitely is worse
    /// than admitting we don't know.
    pub fn is_stale(&self, now: DateTime<Utc>, after_days: i64) -> bool {
        if self.effective_status().is_final() {
            return false;
        }
        match self.last_event_time() {
            Some(last) => now.signed_duration_since(last).num_days() > after_days,
            // Nothing to age it by; leave it alone rather than guess.
            None => false,
        }
    }

    /// The status to show, accounting for both corrections above.
    pub fn display_status(&self, now: DateTime<Utc>, stale_after_days: i64) -> DeliveryStatus {
        if self.is_stale(now, stale_after_days) {
            return DeliveryStatus::Unknown;
        }
        self.effective_status()
    }

    /// Whether the carrier's own promise date has slipped: an expected
    /// arrival strictly before `today`, the user's local date, on a
    /// parcel that has not reached a terminal state. Parcels without an
    /// expected date are never overdue -- silence is not the same as a
    /// missed promise.
    pub fn is_overdue(&self, today: NaiveDate) -> bool {
        match self.expected_arrival {
            Some(date) if date < today => !self.effective_status().is_final(),
            _ => false,
        }
    }

    /// When the parcel last did something in the real world, as
    /// opposed to when we happened to read the mail about it.
    fn last_event_time(&self) -> Option<DateTime<FixedOffset>> {
        self.delivered_at
            .into_iter()
            .chain(self.events.iter().filter_map(|e| e.received_at))
            .chain(self.received_at)
            .max()
    }

    /// The timestamp the UI sorts and groups by: when the parcel last
    /// did something.
    ///
    /// Prefers real-world event times over `seen_at`, which only says
    /// when the mail was read -- an archive reprocessed today would
    /// otherwise look as though it all happened today.
    pub fn last_activity(&self) -> Option<DateTime<FixedOffset>> {
        self.last_event_time()
            .or_else(|| self.events.iter().filter_map(|e| e.seen_at).max())
    }

    /// A link to the carrier's public tracking page.
    ///
    /// The stored `trackingUrl` wins; failing that we synthesise one
    /// from the carrier and tracking number. Most records mailsift
    /// filed before it started stamping URLs have none, and Amazon
    /// parcels never will, since there is no Amazon API to ask.
    pub fn tracking_url(&self) -> Option<String> {
        if let Some(url) = &self.tracking_url {
            return Some(url.clone());
        }
        let carrier = self.carrier_id.as_deref()?;
        crate::tracking_url::tracking_url_for(
            carrier,
            self.tracking_number.as_str(),
            self.postcode.as_deref(),
        )
    }

    /// What to call the carrier in the UI.
    ///
    /// The record's own `provider.name` wins. A record that only has
    /// an id, as one written through the API may, gets our label for
    /// that id, so it reads "DPD" like its neighbours and not "dpd".
    pub fn carrier_label(&self) -> &str {
        if let Some(name) = self.carrier_name.as_deref() {
            return name;
        }
        let Some(id) = self.carrier_id.as_deref() else {
            return "Unknown carrier";
        };
        crate::tracking_url::carrier_label(id).unwrap_or(id)
    }

    /// The order number to look the parcel's receipt up by.
    ///
    /// Amazon records carry no `orderNumber`: the order number is what
    /// they file under as the tracking number instead.
    pub fn order_key(&self) -> &str {
        self.order_number
            .as_deref()
            .unwrap_or(self.tracking_number.as_str())
    }

    /// The most recent history entry that names a place, for where
    /// the parcel was last seen.
    pub fn last_located_event(&self) -> Option<&TrackingEvent> {
        self.events
            .iter()
            .rev()
            .find(|e| e.location.as_deref().is_some_and(|l| !l.trim().is_empty()))
    }

    /// The latest event's pickup info, when any. Wraps a lookup that
    /// the detail-page renderer would otherwise repeat verbatim.
    pub fn pickup(&self) -> Option<&TrackingEvent> {
        let last = self.events.last()?;
        if last.pickup_code.is_some()
            || last.pickup_available_from.is_some()
            || last.pickup_available_through.is_some()
        {
            Some(last)
        } else {
            None
        }
    }

    /// The deadline for collecting a parcel that is still waiting at a
    /// pickup point.
    pub fn pickup_deadline(&self) -> Option<DateTime<FixedOffset>> {
        if self.effective_status().is_final() {
            return None;
        }
        self.pickup()?.pickup_available_through
    }

    /// Whether the parcel needs collecting soon, or should have been
    /// collected already.
    pub fn pickup_urgency(&self, now: DateTime<Utc>) -> Option<PickupUrgency> {
        let remaining = self.pickup_deadline()?.signed_duration_since(now);
        if remaining < TimeDelta::zero() {
            Some(PickupUrgency::Expired)
        } else if remaining <= PICKUP_DUE_SOON {
            Some(PickupUrgency::DueSoon)
        } else {
            None
        }
    }
}

/// The current time with `tz`'s offset, for the timestamps doorstep
/// records itself, so that the records read in local time.
pub fn local_now(tz: Tz) -> DateTime<FixedOffset> {
    Utc::now().with_timezone(&tz).fixed_offset()
}

/// A parcel entered by hand, through the add form or `doorstep track`.
#[derive(Debug, Clone)]
pub struct ManualParcel {
    pub tracking_number: TrackingNumber,
    /// Carrier id, as used in `provider.@id`.
    pub carrier_id: Option<String>,
    pub description: Option<String>,
    pub status: DeliveryStatus,
    pub postcode: Option<String>,
}

impl ManualParcel {
    /// Assemble a mailsift-shaped `ParcelDelivery` record, carrying only
    /// the fields that were given.
    pub fn to_document(&self, now: DateTime<FixedOffset>) -> Value {
        let mut obj = Map::new();
        obj.insert("@type".into(), Value::String("ParcelDelivery".into()));
        obj.insert(
            "trackingNumber".into(),
            Value::String(self.tracking_number.to_string()),
        );
        if let Some(description) = &self.description {
            obj.insert("description".into(), Value::String(description.clone()));
        }
        obj.insert("receivedAt".into(), Value::String(now.to_rfc3339()));

        if let Some(carrier_id) = &self.carrier_id {
            let mut provider = Map::new();
            provider.insert("@id".into(), Value::String(carrier_id.clone()));
            if let Some(name) = crate::tracking_url::carrier_label(carrier_id) {
                provider.insert("name".into(), Value::String(name.to_string()));
            }
            obj.insert("provider".into(), Value::Object(provider));
        }

        if let Some(postcode) = &self.postcode {
            obj.insert("deliveryPostalCode".into(), Value::String(postcode.clone()));
        }

        let status = Value::String(self.status.as_str().to_string());
        obj.insert("deliveryStatus".into(), status.clone());
        let mut entry = Map::new();
        entry.insert("seen_at".into(), Value::String(now.to_rfc3339()));
        entry.insert("source".into(), Value::String("manual".into()));
        entry.insert("deliveryStatus".into(), status);
        obj.insert("history".into(), Value::Array(vec![Value::Object(entry)]));

        Value::Object(obj)
    }
}

/// A status update from a carrier poll, ready to be merged into a
/// record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusUpdate {
    pub status: DeliveryStatus,
    pub description: Option<String>,
    pub location: Option<String>,
    /// ISO 3166-1 alpha-2 code of the country `location` is in.
    pub country: Option<String>,
    pub expected_arrival: Option<NaiveDate>,
    pub delivered_at: Option<DateTime<FixedOffset>>,
    /// Carrier id that produced this update, recorded on the history
    /// entry so the provenance of each entry stays visible.
    pub source: String,
    /// Pickup PIN / retail barcode when the parcel is at a collection
    /// point. Stamped onto the history entry (not the top-level record)
    /// per pending.schema.org's `DeliveryEvent.accessCode`.
    pub pickup_code: Option<String>,
    /// When the parcel became collectable at the pickup point.
    pub pickup_available_from: Option<DateTime<FixedOffset>>,
    /// Deadline before the parcel is returned to sender.
    pub pickup_available_through: Option<DateTime<FixedOffset>>,
    /// When the carrier event this update reports happened. Recorded as
    /// the history entry's `receivedAt`, the key mailsift uses for when
    /// a mail's news happened.
    pub event_time: Option<DateTime<FixedOffset>>,
}

impl StatusUpdate {
    /// Whether this update actually says anything new about the
    /// parcel. Polling every few minutes would otherwise append an
    /// identical history entry each time.
    pub fn is_novel(&self, parcel: &Parcel) -> bool {
        // The same carrier event already recorded, typically one that
        // lost to newer news and so left the top-level fields alone.
        let already_recorded = self.event_time.is_some()
            && parcel.events.iter().any(|e| {
                e.received_at == self.event_time
                    && e.status.as_deref().map(DeliveryStatus::parse) == Some(self.status)
            });
        if already_recorded {
            return false;
        }
        if self.status != DeliveryStatus::Unknown && self.status != parcel.status {
            return true;
        }
        if self.expected_arrival.is_some() && self.expected_arrival != parcel.expected_arrival {
            return true;
        }
        if self.delivered_at.is_some() && self.delivered_at != parcel.delivered_at {
            return true;
        }
        // A pickup that appeared (or moved to a different code / place)
        // is worth recording even if nothing else changed.
        let last_pickup_code = parcel.events.last().and_then(|e| e.pickup_code.as_deref());
        if self.pickup_code.is_some() && self.pickup_code.as_deref() != last_pickup_code {
            return true;
        }
        // Same status, but the carrier's own wording moved on ("Left
        // the depot" -> "With your courier").
        match (&self.description, parcel.events.last()) {
            (Some(desc), Some(last)) => last.description.as_deref() != Some(desc.as_str()),
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    /// Whether the update is at least as recent as anything the record
    /// already knows, going by when each history entry's news happened.
    /// The top-level `receivedAt` does not count: it is when the parcel
    /// was first filed. An update without an event time always is.
    fn is_latest(&self, parcel: &Parcel) -> bool {
        let newest_known = parcel.events.iter().filter_map(|e| e.received_at).max();
        match (self.event_time, newest_known) {
            (Some(event), Some(newest)) => event >= newest,
            _ => true,
        }
    }
}

/// Apply a carrier update to a parcel's JSON, returning the new
/// document. Follows mailsift's merge semantics: overlay the changed
/// top-level fields and append one `history` entry. The original
/// `receivedAt` is left alone -- it records when the parcel was first
/// filed, not when it last moved.
///
/// The latest news wins: an update reporting a carrier event older than
/// what the record already knows (say, a mail from after the carrier's
/// last scan) is only appended to the history.
///
/// Timestamps are written with the offset they carry: the carrier's
/// for its times, and `now`'s for when we polled.
pub fn apply_update(parcel: &Parcel, update: &StatusUpdate, now: DateTime<FixedOffset>) -> Value {
    let mut obj = match parcel.raw.clone() {
        Value::Object(obj) => obj,
        _ => Map::new(),
    };

    if update.is_latest(parcel) {
        if update.status != DeliveryStatus::Unknown {
            obj.insert(
                "deliveryStatus".into(),
                Value::String(update.status.as_str().into()),
            );
        }
        if let Some(date) = update.expected_arrival {
            obj.insert(
                "expectedArrivalUntil".into(),
                Value::String(date.format("%Y-%m-%d").to_string()),
            );
        }
        if let Some(delivered) = update.delivered_at {
            obj.insert(
                "actualDeliveryTime".into(),
                Value::String(delivered.to_rfc3339()),
            );
        }
    }
    obj.insert("lastPolledAt".into(), Value::String(now.to_rfc3339()));

    let mut entry = Map::new();
    entry.insert("seen_at".into(), Value::String(now.to_rfc3339()));
    if let Some(event_time) = update.event_time {
        entry.insert("receivedAt".into(), Value::String(event_time.to_rfc3339()));
    }
    entry.insert("source".into(), Value::String(update.source.clone()));
    if update.status != DeliveryStatus::Unknown {
        entry.insert(
            "deliveryStatus".into(),
            Value::String(update.status.as_str().into()),
        );
    }
    if let Some(desc) = &update.description {
        entry.insert("description".into(), Value::String(desc.clone()));
    }
    if let Some(loc) = &update.location {
        entry.insert("location".into(), Value::String(loc.clone()));
    }
    if let Some(country) = &update.country {
        entry.insert("addressCountry".into(), Value::String(country.clone()));
    }
    // Pickup-point info sits on the history entry (per DeliveryEvent
    // in pending.schema.org), not the top level: the parcel isn't
    // permanently at a locker -- it's transiently *observed* there.
    if let Some(code) = &update.pickup_code {
        entry.insert("@type".into(), Value::String("DeliveryEvent".into()));
        entry.insert("accessCode".into(), Value::String(code.clone()));
    }
    if let Some(from) = update.pickup_available_from {
        entry.insert("@type".into(), Value::String("DeliveryEvent".into()));
        entry.insert("availableFrom".into(), Value::String(from.to_rfc3339()));
    }
    if let Some(through) = update.pickup_available_through {
        entry.insert("@type".into(), Value::String("DeliveryEvent".into()));
        entry.insert(
            "availableThrough".into(),
            Value::String(through.to_rfc3339()),
        );
    }

    let history = obj
        .entry("history")
        .or_insert_with(|| Value::Array(Vec::new()));
    match history {
        Value::Array(arr) => arr.push(Value::Object(entry)),
        // A non-array `history` is corrupt rather than something to
        // silently work around; replacing it would throw away data.
        other => *other = Value::Array(vec![std::mem::take(other), Value::Object(entry)]),
    }

    Value::Object(obj)
}

fn parse_event(value: &Value) -> TrackingEvent {
    let Some(obj) = value.as_object() else {
        return TrackingEvent {
            seen_at: None,
            received_at: None,
            status: value.as_str().map(str::to_string),
            description: None,
            location: None,
            country: None,
            source: None,
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            expected_arrival_from: None,
            expected_arrival_until: None,
        };
    };
    TrackingEvent {
        seen_at: obj
            .get("seen_at")
            .and_then(Value::as_str)
            .and_then(parse_timestamp),
        received_at: obj
            .get("receivedAt")
            .and_then(Value::as_str)
            .and_then(parse_timestamp),
        status: str_field(obj, "deliveryStatus"),
        description: str_field(obj, "description"),
        location: str_field(obj, "location"),
        country: str_field(obj, "addressCountry"),
        // History entries mailsift wrote carry no `source`; they all
        // came from email.
        source: str_field(obj, "source").or_else(|| Some("mail".to_string())),
        pickup_code: str_field(obj, "accessCode"),
        pickup_available_from: obj
            .get("availableFrom")
            .and_then(Value::as_str)
            .and_then(parse_timestamp),
        pickup_available_through: obj
            .get("availableThrough")
            .and_then(Value::as_str)
            .and_then(parse_timestamp),
        expected_arrival_from: obj
            .get("expectedArrivalFrom")
            .and_then(Value::as_str)
            .and_then(parse_expected_arrival),
        expected_arrival_until: obj
            .get("expectedArrivalUntil")
            .and_then(Value::as_str)
            .and_then(parse_expected_arrival),
    }
}

/// Products from an `itemShipped`, which extractors write as either a
/// single `Product` or an array of them.
fn parse_items(value: &Value) -> Vec<Item> {
    match value {
        Value::Array(entries) => entries.iter().filter_map(Item::from_product).collect(),
        _ => Item::from_product(value).into_iter().collect(),
    }
}

/// The name of an `Organization`, or a bare string standing in for one.
pub(crate) fn name_of(value: &Value) -> Option<String> {
    match value {
        Value::Object(obj) => str_field(obj, "name"),
        Value::String(s) => Some(s.trim()).filter(|s| !s.is_empty()).map(str::to_string),
        _ => None,
    }
}

pub(crate) fn str_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    let s = obj.get(key)?.as_str()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// A `trackingUrl` field, accepted only when it parses as an absolute
/// `http(s)://` URL. Carrier emails are user-supplied data, so a
/// `javascript:` or `data:` scheme would otherwise reach the web UI's
/// `<a href>` and run on click.
fn safe_url(obj: &Map<String, Value>, key: &str) -> Option<String> {
    let raw = str_field(obj, key)?;
    let parsed = url::Url::parse(&raw).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(raw)
}

/// An RFC 3339 timestamp, keeping its offset. Ones without an offset
/// are not read: there is no telling which zone they meant.
fn parse_timestamp(raw: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(raw).ok()
}

/// Parse a date-or-datetime field as an `ExpectedArrival`, preserving
/// whether the source carried a time of day. Accepts bare dates,
/// full RFC 3339 timestamps, and naive datetimes like
/// `2026-11-05T12:42:00` (DPD gives delivery windows in local time
/// with no zone).
fn parse_expected_arrival(raw: &str) -> Option<ExpectedArrival> {
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Some(ExpectedArrival::Date(date));
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(ExpectedArrival::NaiveDateTime(dt));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(ExpectedArrival::DateTime(dt));
    }
    None
}

/// Pull the delivery window off the top-level record, falling back to
/// the most recent history entry that carries one. mailsift stamps
/// expected-arrival fields onto a history entry as each tracking mail
/// arrives; it doesn't always copy them to the top level, so the
/// freshest window can be a few entries deep.
fn read_expected_window(
    obj: &Map<String, Value>,
    events: &[TrackingEvent],
) -> (Option<ExpectedArrival>, Option<ExpectedArrival>) {
    let top_from = obj
        .get("expectedArrivalFrom")
        .and_then(Value::as_str)
        .and_then(parse_expected_arrival);
    let top_until = obj
        .get("expectedArrivalUntil")
        .and_then(Value::as_str)
        .and_then(parse_expected_arrival);
    if top_from.is_some() || top_until.is_some() {
        return (top_from, top_until);
    }
    for event in events.iter().rev() {
        if event.expected_arrival_from.is_some() || event.expected_arrival_until.is_some() {
            return (event.expected_arrival_from, event.expected_arrival_until);
        }
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parcel_from(value: Value) -> Parcel {
        Parcel::from_value(PathBuf::from("/parcels/TQ1.json"), value).unwrap()
    }

    #[test]
    fn tracking_number_accepts_valid_characters() {
        assert!(TrackingNumber::try_new("TQ123GB").is_ok());
        assert!(TrackingNumber::try_new("1Z-999_A").is_ok());
        assert!(TrackingNumber::try_new("a").is_ok());
    }

    #[test]
    fn tracking_number_rejects_empty_and_traversal_attempts() {
        assert_eq!(
            TrackingNumber::try_new(""),
            Err(InvalidTrackingNumber::Empty)
        );
        for evil in ["../secret", "a/b", "..", "x/../../y", "a.json"] {
            assert!(
                matches!(
                    TrackingNumber::try_new(evil),
                    Err(InvalidTrackingNumber::BadChar(_)),
                ),
                "expected {evil:?} to be rejected"
            );
        }
    }

    #[test]
    fn parses_schema_org_order_status_values() {
        // mailsift extractors emit schema.org OrderStatus values, not
        // just DeliveryEvent ones.
        assert_eq!(
            DeliveryStatus::parse("OrderDelivered"),
            DeliveryStatus::Delivered
        );
        assert_eq!(
            DeliveryStatus::parse("OrderInTransit"),
            DeliveryStatus::OnItsWay
        );
        assert_eq!(
            DeliveryStatus::parse("OrderProcessing"),
            DeliveryStatus::Scheduled
        );
        assert_eq!(
            DeliveryStatus::parse("OrderProblem"),
            DeliveryStatus::Problem
        );
        assert_eq!(
            DeliveryStatus::parse("OrderReturned"),
            DeliveryStatus::Returned
        );
        assert_eq!(DeliveryStatus::parse("InTransit"), DeliveryStatus::OnItsWay);
    }

    #[test]
    fn status_parsing_is_separator_insensitive() {
        assert_eq!(
            DeliveryStatus::parse("OutForDelivery"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(
            DeliveryStatus::parse("out_for_delivery"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(
            DeliveryStatus::parse("Out for delivery"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(
            DeliveryStatus::parse("In Transit"),
            DeliveryStatus::OnItsWay
        );
        assert_eq!(DeliveryStatus::parse("wat"), DeliveryStatus::Unknown);
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_delivered_history_entry_beats_a_stale_top_level_status() {
        // The shape older mailsift versions left behind: a delivery
        // notification processed before the earlier out-for-delivery
        // mail that overwrote it.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "history": [
                {"seen_at": "2026-08-27T19:04:13Z", "deliveryStatus": "Delivered"},
                {"seen_at": "2026-08-27T19:04:18Z", "deliveryStatus": "OutForDelivery"}
            ]
        }));
        assert_eq!(parcel.status, DeliveryStatus::OutForDelivery);
        assert_eq!(parcel.effective_status(), DeliveryStatus::Delivered);
        assert!(!parcel.is_active(), "a delivered parcel is not active");
    }

    #[test]
    fn history_without_a_terminal_entry_keeps_the_stored_status() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "history": [{"seen_at": "2026-08-01T09:00:00Z", "deliveryStatus": "Scheduled"}]
        }));
        assert_eq!(parcel.effective_status(), DeliveryStatus::OnItsWay);
        assert!(parcel.is_active());
    }

    #[test]
    fn a_parcel_with_no_news_for_a_year_is_stale() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "receivedAt": "2025-05-07T10:00:00Z"
        }));
        let now = at("2026-08-29T12:00:00Z");
        assert!(parcel.is_stale(now, 365));
        assert_eq!(parcel.display_status(now, 365), DeliveryStatus::Unknown);
        // The underlying status is still there for the detail page.
        assert_eq!(parcel.effective_status(), DeliveryStatus::OutForDelivery);
    }

    #[test]
    fn a_recent_parcel_is_not_stale() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "receivedAt": "2026-08-28T10:00:00Z"
        }));
        let now = at("2026-08-29T12:00:00Z");
        assert!(!parcel.is_stale(now, 365));
        assert_eq!(
            parcel.display_status(now, 365),
            DeliveryStatus::OutForDelivery
        );
    }

    #[test]
    fn staleness_uses_the_newest_event_not_the_first() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "receivedAt": "2024-01-01T10:00:00Z",
            "history": [
                {"receivedAt": "2024-01-01T10:00:00Z"},
                {"receivedAt": "2026-08-20T10:00:00Z"}
            ]
        }));
        let now = at("2026-08-29T12:00:00Z");
        assert!(!parcel.is_stale(now, 365), "a recent event keeps it fresh");
    }

    #[test]
    fn a_delivered_parcel_is_never_stale() {
        // Old deliveries are history, not uncertainty.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "Delivered",
            "receivedAt": "2020-09-12T12:03:48Z"
        }));
        let now = at("2026-08-29T12:00:00Z");
        assert!(!parcel.is_stale(now, 365));
        assert_eq!(parcel.display_status(now, 365), DeliveryStatus::Delivered);
    }

    #[test]
    fn a_record_with_no_dates_is_never_stale() {
        // Nothing to age it by, so don't invent an answer.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "history": [{"seen_at": "2026-08-27T19:04:13Z"}]
        }));
        assert!(!parcel.is_stale(at("2026-08-29T12:00:00Z"), 365));
    }

    #[test]
    fn staleness_boundary_is_exclusive() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "receivedAt": "2025-08-29T12:00:00Z"
        }));
        // Exactly 365 days is not yet stale; a day later is.
        assert!(!parcel.is_stale(at("2026-08-29T12:00:00Z"), 365));
        assert!(parcel.is_stale(at("2026-08-30T12:00:01Z"), 365));
    }

    #[test]
    fn expected_arrival_window_from_history_carries_times() {
        // The DPD history entry stamps a 12:42-13:42 window on the
        // "out for delivery" event; the top-level record has no
        // expected-arrival fields of its own.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "history": [
                {
                    "deliveryStatus": "OutForDelivery",
                    "expectedArrivalFrom": "2026-11-05T12:42:00",
                    "expectedArrivalUntil": "2026-11-05T13:42:00",
                    "seen_at": "2026-11-05T09:52:48Z"
                }
            ]
        }));
        assert_eq!(
            parcel.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 11, 5).unwrap())
        );
        let from = parcel.expected_arrival_from.unwrap();
        let until = parcel.expected_arrival_until.unwrap();
        assert_eq!(
            from.time(),
            Some(chrono::NaiveTime::from_hms_opt(12, 42, 0).unwrap())
        );
        assert_eq!(
            until.time(),
            Some(chrono::NaiveTime::from_hms_opt(13, 42, 0).unwrap())
        );
    }

    #[test]
    fn bare_date_expected_arrival_carries_no_time() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-08-20"
        }));
        assert_eq!(parcel.expected_arrival_until.unwrap().time(), None);
    }

    #[test]
    fn expected_arrival_in_the_past_is_overdue() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-08-20"
        }));
        assert!(parcel.is_overdue(day(2026, 8, 29)));
    }

    #[test]
    fn expected_arrival_today_or_later_is_not_overdue() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-08-29"
        }));
        assert!(!parcel.is_overdue(day(2026, 8, 29)));
        assert!(!parcel.is_overdue(day(2026, 8, 28)));
    }

    #[test]
    fn a_delivered_parcel_is_not_overdue() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "Delivered",
            "expectedArrivalUntil": "2026-08-20"
        }));
        assert!(!parcel.is_overdue(day(2026, 8, 29)));
    }

    #[test]
    fn a_parcel_with_no_expected_arrival_is_not_overdue() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay"
        }));
        assert!(!parcel.is_overdue(day(2026, 8, 29)));
    }

    fn waiting_for_pickup(status: &str, through: &str) -> Parcel {
        parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": status,
            "history": [{
                "deliveryStatus": "OutForDelivery",
                "location": "Bruna Amsterdam CS",
                "accessCode": "A7Q29",
                "availableThrough": through,
            }]
        }))
    }

    #[test]
    fn pickup_far_off_is_not_urgent() {
        let parcel = waiting_for_pickup("OutForDelivery", "2026-08-11T22:00:00Z");
        assert_eq!(parcel.pickup_urgency(at("2026-08-10T21:59:59Z")), None);
    }

    #[test]
    fn pickup_within_a_day_is_due_soon() {
        let parcel = waiting_for_pickup("OutForDelivery", "2026-08-11T22:00:00Z");
        assert_eq!(
            parcel.pickup_urgency(at("2026-08-10T22:00:00Z")),
            Some(PickupUrgency::DueSoon)
        );
        assert_eq!(
            parcel.pickup_urgency(at("2026-08-11T22:00:00Z")),
            Some(PickupUrgency::DueSoon)
        );
    }

    #[test]
    fn pickup_past_the_deadline_is_expired() {
        let parcel = waiting_for_pickup("OutForDelivery", "2026-08-11T22:00:00Z");
        assert_eq!(
            parcel.pickup_urgency(at("2026-08-11T22:00:01Z")),
            Some(PickupUrgency::Expired)
        );
    }

    #[test]
    fn a_collected_parcel_has_no_pickup_deadline() {
        let parcel = waiting_for_pickup("Delivered", "2026-08-11T22:00:00Z");
        assert_eq!(parcel.pickup_deadline(), None);
        assert_eq!(parcel.pickup_urgency(at("2026-08-12T00:00:00Z")), None);
    }

    #[test]
    fn pickup_without_a_deadline_is_not_urgent() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "history": [{"deliveryStatus": "OutForDelivery", "accessCode": "A7Q29"}]
        }));
        assert_eq!(parcel.pickup_deadline(), None);
        assert_eq!(parcel.pickup_urgency(at("2026-08-12T00:00:00Z")), None);
    }

    #[test]
    fn final_statuses() {
        assert!(DeliveryStatus::Delivered.is_final());
        assert!(DeliveryStatus::Returned.is_final());
        assert!(!DeliveryStatus::OnItsWay.is_final());
        assert!(!DeliveryStatus::Problem.is_final());
    }

    #[test]
    fn loads_mailsift_record() {
        let parcel = parcel_from(json!({
            "@type": "ParcelDelivery",
            "trackingNumber": "TQ123GB",
            "deliveryStatus": "OnItsWay",
            "trackingUrl": "https://example.org/t/TQ123GB",
            "receivedAt": "2026-08-01T09:00:00Z",
            "expectedArrivalUntil": "2026-08-05",
            "provider": {"@id": "royal-mail", "name": "Royal Mail"},
            "history": [
                {"seen_at": "2026-08-01T09:00:00Z", "deliveryStatus": "OnItsWay"}
            ]
        }));
        assert_eq!(parcel.tracking_number, "TQ123GB");
        assert_eq!(parcel.carrier_id.as_deref(), Some("royal-mail"));
        assert_eq!(parcel.carrier_label(), "Royal Mail");
        assert_eq!(parcel.status, DeliveryStatus::OnItsWay);
        assert_eq!(
            parcel.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 8, 5).unwrap())
        );
        assert_eq!(parcel.events.len(), 1);
        assert_eq!(parcel.events[0].source.as_deref(), Some("mail"));
        assert!(parcel.is_active());
    }

    #[test]
    fn merchant_comes_from_the_order_seller_first() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1",
            "partOfOrder": {"seller": {"@type": "Organization", "name": "Acme"}},
            "merchant": "Other"
        }));
        assert_eq!(parcel.merchant.as_deref(), Some("Acme"));
    }

    #[test]
    fn merchant_reads_a_string_or_an_organization() {
        let cases = [
            (json!({"merchant": "Pimoroni"}), "Pimoroni"),
            (
                json!({"merchant": {"@type": "Organization", "name": "The White Company"}}),
                "The White Company",
            ),
            (json!({"seller": "Acme"}), "Acme"),
            (
                json!({"seller": {"@type": "Organization", "name": "Acme Ltd"}}),
                "Acme Ltd",
            ),
            (json!({"partOfOrder": {"seller": "Shop"}}), "Shop"),
        ];
        for (mut record, want) in cases {
            record["trackingNumber"] = json!("TQ1");
            assert_eq!(parcel_from(record).merchant.as_deref(), Some(want));
        }
    }

    #[test]
    fn a_blank_merchant_is_none() {
        let parcel = parcel_from(json!({"trackingNumber": "TQ1", "merchant": "  "}));
        assert_eq!(parcel.merchant, None);
    }

    #[test]
    fn items_read_a_single_product() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1",
            "itemShipped": {
                "@type": "Product",
                "name": "Camera",
                "url": "https://example.org/cam",
                "image": {"@type": "ImageObject", "contentUrl": "https://example.org/cam.jpg"}
            }
        }));
        assert_eq!(
            parcel.items,
            vec![Item {
                name: "Camera".into(),
                url: Some("https://example.org/cam".into()),
                image: Some("https://example.org/cam.jpg".into()),
            }]
        );
    }

    #[test]
    fn items_read_an_array_and_skip_nameless_entries() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ1",
            "itemShipped": [
                {"@type": "Product", "name": "T Shirt"},
                {"@type": "Product"},
                {"@type": "Product", "name": "Socks", "image": "https://example.org/s.jpg"}
            ]
        }));
        let names: Vec<_> = parcel.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["T Shirt", "Socks"]);
        assert_eq!(
            parcel.items[1].image.as_deref(),
            Some("https://example.org/s.jpg")
        );
    }

    #[test]
    fn order_key_prefers_the_order_number() {
        let parcel = parcel_from(json!({"trackingNumber": "TQ1", "orderNumber": "ORD-9"}));
        assert_eq!(parcel.order_key(), "ORD-9");
        let parcel = parcel_from(json!({"trackingNumber": "202-1234567-1234567"}));
        assert_eq!(parcel.order_key(), "202-1234567-1234567");
    }

    #[test]
    fn falls_back_to_identifier_for_tracking_number() {
        let parcel = parcel_from(json!({"identifier": "ABC123"}));
        assert_eq!(parcel.tracking_number, "ABC123");
        assert_eq!(parcel.status, DeliveryStatus::Unknown);
    }

    #[test]
    fn record_without_tracking_number_is_an_error() {
        let err =
            Parcel::from_value(PathBuf::from("/p/x.json"), json!({"foo": "bar"})).unwrap_err();
        assert!(err.to_string().contains("no trackingNumber"), "got: {err}");
    }

    #[test]
    fn stored_tracking_url_wins_over_synthesis() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ123GB",
            "provider": {"@id": "royal-mail"},
            "trackingUrl": "https://example.org/custom"
        }));
        assert_eq!(parcel.tracking_url().unwrap(), "https://example.org/custom");
    }

    #[test]
    fn javascript_tracking_url_is_rejected() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ123GB",
            "provider": {"@id": "royal-mail"},
            "trackingUrl": "javascript:alert(1)"
        }));
        // Falls through to the synthesised royal-mail URL, not the hostile one.
        let url = parcel.tracking_url().unwrap();
        assert!(url.contains("royalmail.com"), "got: {url}");
    }

    #[test]
    fn data_tracking_url_is_rejected() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "trackingUrl": "data:text/html,<script>alert(1)</script>"
        }));
        assert_eq!(parcel.tracking_url(), None);
    }

    #[test]
    fn relative_tracking_url_is_rejected() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "trackingUrl": "/local/path"
        }));
        assert_eq!(parcel.tracking_url(), None);
    }

    #[test]
    fn url_field_also_checked() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "url": "javascript:alert(1)"
        }));
        assert_eq!(parcel.tracking_url(), None);
    }

    #[test]
    fn tracking_url_is_synthesised_when_absent() {
        let parcel = parcel_from(json!({
            "trackingNumber": "TQ123GB",
            "provider": {"@id": "royal-mail"}
        }));
        let url = parcel.tracking_url().unwrap();
        assert!(url.contains("royalmail.com"), "got: {url}");
        assert!(url.contains("TQ123GB"), "got: {url}");
    }

    #[test]
    fn amazon_records_get_a_synthesised_url() {
        // No Amazon API exists, so synthesis is the only source.
        let parcel = parcel_from(json!({
            "trackingNumber": "026-1728891-1719529",
            "provider": {"@id": "amazon-uk"}
        }));
        assert!(
            parcel
                .tracking_url()
                .unwrap()
                .contains("amazon.co.uk/progress-tracker")
        );
    }

    #[test]
    fn no_url_without_a_recognised_carrier() {
        assert_eq!(
            parcel_from(json!({"trackingNumber": "X"})).tracking_url(),
            None
        );
        assert_eq!(
            parcel_from(json!({"trackingNumber": "X", "provider": {"@id": "moon-post"}}))
                .tracking_url(),
            None
        );
    }

    #[test]
    fn carrier_label_prefers_the_name_on_the_record() {
        let named = parcel_from(json!({
            "trackingNumber": "X", "provider": {"@id": "dpd", "name": "DPD Local"}
        }));
        assert_eq!(named.carrier_label(), "DPD Local");
    }

    #[test]
    fn carrier_label_falls_back_to_our_label_then_id_then_placeholder() {
        let known_id = parcel_from(json!({
            "trackingNumber": "X", "provider": {"@id": "royal-mail"}
        }));
        assert_eq!(known_id.carrier_label(), "Royal Mail");
        let unknown_id = parcel_from(json!({
            "trackingNumber": "X", "provider": {"@id": "acme-couriers"}
        }));
        assert_eq!(unknown_id.carrier_label(), "acme-couriers");
        let bare = parcel_from(json!({"trackingNumber": "X"}));
        assert_eq!(bare.carrier_label(), "Unknown carrier");
    }

    fn update(status: DeliveryStatus) -> StatusUpdate {
        StatusUpdate {
            status,
            source: "royal-mail".into(),
            ..Default::default()
        }
    }

    #[test]
    fn update_with_same_status_is_not_novel() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X", "deliveryStatus": "OnItsWay"
        }));
        assert!(!update(DeliveryStatus::OnItsWay).is_novel(&parcel));
        assert!(update(DeliveryStatus::OutForDelivery).is_novel(&parcel));
    }

    #[test]
    fn unknown_status_alone_is_not_novel() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X", "deliveryStatus": "OnItsWay"
        }));
        assert!(!update(DeliveryStatus::Unknown).is_novel(&parcel));
    }

    #[test]
    fn new_carrier_wording_is_novel() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "history": [{"seen_at": "2026-08-01T09:00:00Z", "description": "Left the depot"}]
        }));
        let mut u = update(DeliveryStatus::OnItsWay);
        u.description = Some("Left the depot".into());
        assert!(!u.is_novel(&parcel));
        u.description = Some("With your courier".into());
        assert!(u.is_novel(&parcel));
    }

    #[test]
    fn changed_expected_arrival_is_novel() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-08-05"
        }));
        let mut u = update(DeliveryStatus::OnItsWay);
        u.expected_arrival = Some(NaiveDate::from_ymd_opt(2026, 8, 5).unwrap());
        assert!(!u.is_novel(&parcel));
        u.expected_arrival = Some(NaiveDate::from_ymd_opt(2026, 8, 7).unwrap());
        assert!(u.is_novel(&parcel));
    }

    #[test]
    fn last_located_event_is_the_newest_entry_naming_a_place() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "history": [
                {"deliveryStatus": "OnItsWay", "location": "Bonn"},
                {"deliveryStatus": "OnItsWay", "location": "Cologne"},
                {"deliveryStatus": "OutForDelivery", "location": " "},
                {"deliveryStatus": "OutForDelivery"}
            ]
        }));
        let last = parcel.last_located_event().unwrap();
        assert_eq!(last.location.as_deref(), Some("Cologne"));
        assert_eq!(last.country, None);
        let bare = parcel_from(json!({"trackingNumber": "X"}));
        assert!(bare.last_located_event().is_none());
    }

    #[test]
    fn apply_update_overlays_and_appends_history() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "receivedAt": "2026-08-01T09:00:00Z",
            "description": "Book",
            "history": [{"seen_at": "2026-08-01T09:00:00Z", "deliveryStatus": "OnItsWay"}]
        }));
        let mut u = update(DeliveryStatus::OutForDelivery);
        u.description = Some("With your courier".into());
        u.location = Some("Cambridge".into());
        u.country = Some("GB".into());
        let now = DateTime::parse_from_rfc3339("2026-08-04T07:30:00Z").unwrap();

        let merged = apply_update(&parcel, &u, now);
        let obj = merged.as_object().unwrap();
        assert_eq!(obj["deliveryStatus"], "OutForDelivery");
        // Untouched extractor fields survive the merge.
        assert_eq!(obj["description"], "Book");
        // The original filing date is not overwritten by the poll.
        assert_eq!(obj["receivedAt"], "2026-08-01T09:00:00Z");
        assert_eq!(obj["lastPolledAt"], "2026-08-04T07:30:00+00:00");

        let history = obj["history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1]["deliveryStatus"], "OutForDelivery");
        assert_eq!(history[1]["description"], "With your courier");
        assert_eq!(history[1]["location"], "Cambridge");
        assert_eq!(history[1]["addressCountry"], "GB");
        assert_eq!(history[1]["source"], "royal-mail");
        let reloaded = parcel_from(merged);
        assert_eq!(
            reloaded.last_located_event().unwrap().country.as_deref(),
            Some("GB")
        );
    }

    #[test]
    fn lagging_poll_does_not_undo_a_newer_mail_status() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "receivedAt": "2026-08-04T10:00:00Z",
            "history": [
                {"receivedAt": "2026-08-03T18:00:00Z", "deliveryStatus": "OnItsWay"},
                {"receivedAt": "2026-08-04T10:00:00Z", "deliveryStatus": "OutForDelivery"}
            ]
        }));
        // The carrier only knows about this morning's depot scan.
        let u = StatusUpdate {
            event_time: DateTime::parse_from_rfc3339("2026-08-04T07:00:00Z").ok(),
            ..update(DeliveryStatus::OnItsWay)
        };
        assert!(u.is_novel(&parcel));
        let now = DateTime::parse_from_rfc3339("2026-08-04T10:30:00Z").unwrap();

        let merged = apply_update(&parcel, &u, now);
        assert_eq!(merged["deliveryStatus"], "OutForDelivery");
    }

    #[test]
    fn lagging_poll_is_recorded_once() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "history": [
                {"receivedAt": "2026-08-04T10:00:00Z", "deliveryStatus": "OutForDelivery"}
            ]
        }));
        let u = StatusUpdate {
            event_time: DateTime::parse_from_rfc3339("2026-08-04T07:00:00Z").ok(),
            ..update(DeliveryStatus::OnItsWay)
        };
        let now = DateTime::parse_from_rfc3339("2026-08-04T10:30:00Z").unwrap();

        let polled = parcel_from(apply_update(&parcel, &u, now));
        assert!(!u.is_novel(&polled));
    }

    /// A record whose newest news is a 10:00 out-for-delivery mail.
    fn out_for_delivery_by_mail() -> Parcel {
        parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "receivedAt": "2026-08-03T18:00:00Z",
            "history": [
                {"receivedAt": "2026-08-03T18:00:00Z", "deliveryStatus": "OnItsWay"},
                {"receivedAt": "2026-08-04T10:00:00Z", "deliveryStatus": "OutForDelivery"}
            ]
        }))
    }

    fn update_at(status: DeliveryStatus, event_time: &str) -> StatusUpdate {
        StatusUpdate {
            event_time: Some(DateTime::parse_from_rfc3339(event_time).unwrap()),
            ..update(status)
        }
    }

    #[test]
    fn a_newer_carrier_event_overlays() {
        let parcel = out_for_delivery_by_mail();
        let mut u = update_at(DeliveryStatus::Delivered, "2026-08-04T11:00:00Z");
        u.delivered_at = u.event_time;
        let now = DateTime::parse_from_rfc3339("2026-08-04T11:30:00Z").unwrap();

        let merged = apply_update(&parcel, &u, now);
        assert_eq!(merged["deliveryStatus"], "Delivered");
        assert_eq!(merged["actualDeliveryTime"], "2026-08-04T11:00:00+00:00");
        assert_eq!(merged["history"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_carrier_event_as_old_as_the_newest_news_overlays() {
        let parcel = out_for_delivery_by_mail();
        let u = update_at(DeliveryStatus::Problem, "2026-08-04T10:00:00Z");
        let now = DateTime::parse_from_rfc3339("2026-08-04T10:30:00Z").unwrap();

        let merged = apply_update(&parcel, &u, now);
        assert_eq!(merged["deliveryStatus"], "Problem");
    }

    #[test]
    fn an_older_carrier_event_is_recorded_but_not_overlaid() {
        let parcel = out_for_delivery_by_mail();
        let mut u = update_at(DeliveryStatus::OnItsWay, "2026-08-04T07:00:00Z");
        u.expected_arrival = Some(day(2026, 8, 5));
        u.description = Some("At the depot".into());
        let now = DateTime::parse_from_rfc3339("2026-08-04T10:30:00Z").unwrap();

        let merged = apply_update(&parcel, &u, now);
        let obj = merged.as_object().unwrap();
        assert_eq!(obj["deliveryStatus"], "OutForDelivery");
        assert_eq!(obj.get("expectedArrivalUntil"), None);
        assert_eq!(obj["lastPolledAt"], "2026-08-04T10:30:00+00:00");
        let history = obj["history"].as_array().unwrap();
        assert_eq!(
            history[2],
            json!({
                "seen_at": "2026-08-04T10:30:00+00:00",
                "receivedAt": "2026-08-04T07:00:00+00:00",
                "source": "royal-mail",
                "deliveryStatus": "OnItsWay",
                "description": "At the depot"
            })
        );
    }

    #[test]
    fn an_update_without_an_event_time_still_overlays() {
        let parcel = out_for_delivery_by_mail();
        let u = update(DeliveryStatus::OnItsWay);
        let now = DateTime::parse_from_rfc3339("2026-08-04T10:30:00Z").unwrap();

        let merged = apply_update(&parcel, &u, now);
        assert_eq!(merged["deliveryStatus"], "OnItsWay");
        let history = merged["history"].as_array().unwrap();
        assert_eq!(history[2].get("receivedAt"), None);
    }

    #[test]
    fn a_carrier_event_time_is_read_back_from_the_history() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "history": [{"seen_at": "2026-08-01T09:00:00Z", "deliveryStatus": "OnItsWay"}]
        }));
        let u = update_at(DeliveryStatus::OutForDelivery, "2026-08-04T09:15:00+02:00");
        let now = DateTime::parse_from_rfc3339("2026-08-04T07:30:00Z").unwrap();

        let reloaded = parcel_from(apply_update(&parcel, &u, now));
        let last = reloaded.events.last().unwrap();
        assert_eq!(last.received_at, u.event_time);
        assert_eq!(last.source.as_deref(), Some("royal-mail"));

        // And it counts as the newest news for the next update.
        let lagging = update_at(DeliveryStatus::OnItsWay, "2026-08-04T07:00:00Z");
        let merged = apply_update(&reloaded, &lagging, now);
        assert_eq!(merged["deliveryStatus"], "OutForDelivery");
    }

    #[test]
    fn apply_update_records_delivery() {
        let parcel =
            parcel_from(json!({"trackingNumber": "X", "deliveryStatus": "OutForDelivery"}));
        let mut u = update(DeliveryStatus::Delivered);
        u.delivered_at = Some(DateTime::parse_from_rfc3339("2026-08-04T14:02:00Z").unwrap());
        let merged = apply_update(&parcel, &u, Utc::now().fixed_offset());
        assert_eq!(merged["deliveryStatus"], "Delivered");
        assert_eq!(merged["actualDeliveryTime"], "2026-08-04T14:02:00+00:00");

        // The merged record reloads as a delivered, inactive parcel.
        let reloaded = Parcel::from_value(PathBuf::from("/p/X.json"), merged).unwrap();
        assert_eq!(reloaded.status, DeliveryStatus::Delivered);
        assert!(!reloaded.is_active());
    }

    #[test]
    fn apply_update_stamps_pickup_info_on_the_history_entry() {
        // Pickup info belongs on the history entry (matching pending
        // schema.org's DeliveryEvent), not the top level: a parcel is
        // transiently observed at a locker, not permanently held there.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery"
        }));
        let mut u = update(DeliveryStatus::OutForDelivery);
        u.pickup_code = Some("A7Q29".into());
        u.pickup_available_from =
            Some(DateTime::parse_from_rfc3339("2026-08-04T09:00:00Z").unwrap());
        u.pickup_available_through =
            Some(DateTime::parse_from_rfc3339("2026-08-11T22:00:00Z").unwrap());
        let merged = apply_update(&parcel, &u, Utc::now().fixed_offset());

        // Top level is untouched -- no pickup fields leak upwards.
        let top = merged.as_object().unwrap();
        assert!(top.get("accessCode").is_none());
        assert!(top.get("availableThrough").is_none());

        // The new history entry carries them, with a DeliveryEvent
        // @type so downstream readers can spot the pattern.
        let entry = merged["history"].as_array().unwrap().last().unwrap();
        assert_eq!(entry["@type"], "DeliveryEvent");
        assert_eq!(entry["accessCode"], "A7Q29");
        assert_eq!(entry["availableFrom"], "2026-08-04T09:00:00+00:00");
        assert_eq!(entry["availableThrough"], "2026-08-11T22:00:00+00:00");

        // The reloaded parcel exposes them on the last event.
        let reloaded = Parcel::from_value(PathBuf::from("/p/X.json"), merged).unwrap();
        let last = reloaded.events.last().unwrap();
        assert_eq!(last.pickup_code.as_deref(), Some("A7Q29"));
        assert_eq!(
            last.pickup_available_through.unwrap().to_rfc3339(),
            "2026-08-11T22:00:00+00:00"
        );
    }

    #[test]
    fn pickup_code_change_is_novel_even_when_the_status_is_the_same() {
        // A parcel dropped at a different retail point should still get
        // a new history entry, not be dismissed as a duplicate poll.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OutForDelivery",
            "history": [{
                "seen_at": "2026-08-04T10:00:00Z",
                "deliveryStatus": "OutForDelivery",
                "@type": "DeliveryEvent",
                "accessCode": "OLD",
            }]
        }));
        let mut u = update(DeliveryStatus::OutForDelivery);
        u.pickup_code = Some("NEW".into());
        assert!(u.is_novel(&parcel));
        u.pickup_code = Some("OLD".into());
        assert!(!u.is_novel(&parcel));
    }

    #[test]
    fn delivery_time_prefers_actual_delivery_time() {
        let p = parcel_from(json!({
            "trackingNumber": "TQ1",
            "actualDeliveryTime": "2026-08-28T14:05:00Z",
            "history": [{"deliveryStatus": "Delivered", "receivedAt": "2026-08-28T15:00:00Z"}]
        }));
        assert_eq!(
            p.delivery_time(),
            Some("2026-08-28T14:05:00Z".parse().unwrap())
        );
    }

    #[test]
    fn delivery_time_falls_back_to_earliest_delivery_mail() {
        let p = parcel_from(json!({
            "trackingNumber": "TQ1",
            "history": [
                {"deliveryStatus": "Delivered", "receivedAt": "2026-08-29T08:00:00Z"},
                {"deliveryStatus": "OnItsWay", "receivedAt": "2026-08-27T08:00:00Z"},
                {"deliveryStatus": "Delivered", "receivedAt": "2026-08-28T11:30:00Z"}
            ]
        }));
        assert_eq!(
            p.delivery_time(),
            Some("2026-08-28T11:30:00Z".parse().unwrap())
        );
    }

    #[test]
    fn delivery_time_is_none_without_a_delivery() {
        let p = parcel_from(json!({
            "trackingNumber": "TQ1",
            "history": [{"deliveryStatus": "OnItsWay", "receivedAt": "2026-08-27T08:00:00Z"}]
        }));
        assert_eq!(p.delivery_time(), None);
    }

    #[test]
    fn last_activity_uses_real_event_times() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "receivedAt": "2026-08-01T09:00:00Z",
            "history": [
                {"receivedAt": "2026-08-01T09:00:00Z", "seen_at": "2026-08-27T10:00:00Z"},
                {"receivedAt": "2026-08-03T11:00:00Z", "seen_at": "2026-08-27T10:00:01Z"}
            ]
        }));
        // The August 27 seen_at values are when the mail was read, not
        // when anything happened; the newest real event wins.
        assert_eq!(
            parcel.last_activity().unwrap().to_rfc3339(),
            "2026-08-03T11:00:00+00:00"
        );
    }

    #[test]
    fn last_activity_falls_back_to_seen_at_without_event_times() {
        // Records with no receivedAt anywhere still need an ordering.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "history": [
                {"seen_at": "2026-08-01T09:00:00Z"},
                {"seen_at": "2026-08-03T11:00:00Z"}
            ]
        }));
        assert_eq!(
            parcel.last_activity().unwrap().to_rfc3339(),
            "2026-08-03T11:00:00+00:00"
        );
    }

    #[test]
    fn apply_update_keeps_offsets_through_a_reload() {
        let parcel =
            parcel_from(json!({"trackingNumber": "X", "deliveryStatus": "OutForDelivery"}));
        let mut u = update(DeliveryStatus::Delivered);
        u.delivered_at = Some(DateTime::parse_from_rfc3339("2026-11-06T00:30:00+01:00").unwrap());
        u.pickup_available_through =
            Some(DateTime::parse_from_rfc3339("2026-11-13T18:00:00-05:00").unwrap());
        let now = DateTime::parse_from_rfc3339("2026-11-06T09:15:00+01:00").unwrap();
        let merged = apply_update(&parcel, &u, now);
        assert_eq!(merged["actualDeliveryTime"], "2026-11-06T00:30:00+01:00");
        assert_eq!(merged["lastPolledAt"], "2026-11-06T09:15:00+01:00");
        let entry = merged["history"].as_array().unwrap().last().unwrap();
        assert_eq!(entry["seen_at"], "2026-11-06T09:15:00+01:00");
        assert_eq!(entry["availableThrough"], "2026-11-13T18:00:00-05:00");

        let reloaded = Parcel::from_value(PathBuf::from("/p/X.json"), merged).unwrap();
        let delivered = reloaded.delivered_at.unwrap();
        assert_eq!(delivered.to_rfc3339(), "2026-11-06T00:30:00+01:00");
        assert_eq!(delivered.date_naive(), day(2026, 11, 6));
        assert_eq!(
            reloaded.last_polled.unwrap().to_rfc3339(),
            "2026-11-06T09:15:00+01:00"
        );
        let last = reloaded.events.last().unwrap();
        assert_eq!(
            last.seen_at.unwrap().to_rfc3339(),
            "2026-11-06T09:15:00+01:00"
        );
        assert_eq!(
            last.pickup_available_through.unwrap().to_rfc3339(),
            "2026-11-13T18:00:00-05:00"
        );
    }

    #[test]
    fn loads_each_timestamp_form() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "receivedAt": "2026-11-05T09:00:00Z",
            "actualDeliveryTime": "2026-11-06T00:30:00+01:00",
            "lastPolledAt": "2026-11-06T08:00:00.123456+00:00",
            "history": [
                {"seen_at": "2026-11-05T10:00:00+00:00", "receivedAt": "2026-11-05T04:00:00-05:00"},
                {"actualDeliveryTime": "2026-11-06T00:30:00", "receivedAt": "2026-11-06T00:30:00"}
            ]
        }));
        let rfc3339 = |t: Option<DateTime<FixedOffset>>| t.map(|t| t.to_rfc3339());
        assert_eq!(
            rfc3339(parcel.received_at),
            Some("2026-11-05T09:00:00+00:00".into())
        );
        assert_eq!(
            rfc3339(parcel.delivered_at),
            Some("2026-11-06T00:30:00+01:00".into())
        );
        assert_eq!(
            rfc3339(parcel.last_polled),
            Some("2026-11-06T08:00:00.123456+00:00".into())
        );
        assert_eq!(
            rfc3339(parcel.events[0].seen_at),
            Some("2026-11-05T10:00:00+00:00".into())
        );
        assert_eq!(
            rfc3339(parcel.events[0].received_at),
            Some("2026-11-05T04:00:00-05:00".into())
        );
        // Without an offset there is no telling which instant was meant.
        assert_eq!(parcel.events[1].received_at, None);
        let undated = parcel_from(json!({
            "trackingNumber": "X",
            "actualDeliveryTime": "2026-11-06T00:30:00"
        }));
        assert_eq!(undated.delivered_at, None);
    }

    #[test]
    fn expected_arrival_keeps_the_carriers_date_and_offset() {
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "expectedArrivalFrom": "2026-11-06T00:30:00+01:00",
            "expectedArrivalUntil": "2026-11-06T01:30:00+01:00"
        }));
        assert_eq!(parcel.expected_arrival, Some(day(2026, 11, 6)));
        let from = parcel.expected_arrival_from.unwrap();
        assert_eq!(
            from,
            ExpectedArrival::DateTime(
                DateTime::parse_from_rfc3339("2026-11-06T00:30:00+01:00").unwrap()
            )
        );
        assert_eq!(
            from.time(),
            Some(chrono::NaiveTime::from_hms_opt(0, 30, 0).unwrap())
        );
        assert_eq!(
            serde_json::to_value(from).unwrap(),
            json!("2026-11-06T00:30:00+01:00")
        );
    }

    #[test]
    fn expected_arrival_reads_each_form() {
        let read = |raw: &str| {
            parcel_from(json!({"trackingNumber": "X", "expectedArrivalUntil": raw}))
                .expected_arrival_until
        };
        let naive = |raw| NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f").unwrap();
        assert_eq!(
            read("2026-11-05"),
            Some(ExpectedArrival::Date(day(2026, 11, 5)))
        );
        assert_eq!(
            read("2026-11-05T13:42:00"),
            Some(ExpectedArrival::NaiveDateTime(naive("2026-11-05T13:42:00")))
        );
        assert_eq!(
            read("2026-11-05T13:42:00.500"),
            Some(ExpectedArrival::NaiveDateTime(naive(
                "2026-11-05T13:42:00.500"
            )))
        );
        assert_eq!(
            read("2026-11-05T13:42:00Z"),
            Some(ExpectedArrival::DateTime(
                DateTime::parse_from_rfc3339("2026-11-05T13:42:00+00:00").unwrap()
            ))
        );
        assert_eq!(read("soon"), None);
    }

    #[test]
    fn the_same_delivery_time_in_another_offset_is_not_novel() {
        // Records written before offsets were kept hold UTC.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2026-11-05T23:30:00+00:00"
        }));
        let mut u = update(DeliveryStatus::Delivered);
        u.delivered_at = DateTime::parse_from_rfc3339("2026-11-06T00:30:00+01:00").ok();
        assert!(!u.is_novel(&parcel));
    }

    #[test]
    fn mixed_offsets_order_by_instant() {
        // 23:30 at -05:00 on the 5th is after 01:00 at +01:00 on the 6th.
        let parcel = parcel_from(json!({
            "trackingNumber": "X",
            "deliveryStatus": "OnItsWay",
            "history": [
                {"receivedAt": "2026-11-05T23:30:00-05:00"},
                {"receivedAt": "2026-11-06T01:00:00+01:00"}
            ]
        }));
        assert_eq!(
            parcel.last_activity().unwrap().to_rfc3339(),
            "2026-11-05T23:30:00-05:00"
        );
        // 04:30 UTC on the 6th: exactly 365 days on is not yet stale.
        assert!(!parcel.is_stale(at("2027-11-06T04:30:00Z"), 365));
        assert!(parcel.is_stale(at("2027-11-07T04:30:01Z"), 365));
    }
}

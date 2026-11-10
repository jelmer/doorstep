//! GLS, via the open lookup behind their consumer tracking site.
//!
//! Two unauthenticated calls against `https://gls-group.com/app/service/open/rest/DE/de`:
//!
//! - `GET /rstt028/{number}?caller=witt002&millis=<ms>&tuOwnerCode=&postalCode={postcode}`
//!   when a postcode is known. GLS answers with the full record including
//!   the event history, newest first.
//! - `GET /rstt029?match={number}&type=&caller=witt002&millis=<ms>` when
//!   no postcode is available. Returns a shorter `tuStatus` record with
//!   the current status but no history.
//!
//! This is NOT a documented API: GLS publishes no public tracking API,
//! and the endpoints and field names here were recovered from their
//! consumer site. It carries no contract, no versioning promise and no
//! SLA, so expect it to break without warning.
//!
//! GLS mails sometimes quote a 12-digit parcel number -- that is the
//! 11-digit tracking number with an extra check digit. The lookup only
//! finds the parcel by the 11 digits (asking with 12 and a postcode
//! answers "no hit"), so we strip the twelfth before asking.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDateTime};
use chrono_tz::Tz;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Carrier, build_client, country_code, from_local_time, truncate};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://gls-group.com/app/service/open/rest/DE/de";
/// The caller id the public GLS tracking page sends. GLS reject calls
/// without it.
const CALLER: &str = "witt002";
/// Length of a bare GLS parcel number. A 12-digit form carries an extra
/// check digit that the lookup does not accept.
const NUMBER_LEN: usize = 11;
/// GLS's "no hit" codes: unknown number, not carried, input too short.
/// A 200 answer still carries one of these when the number is invalid.
const NOT_FOUND_CODES: &[&str] = &["E000", "E206", "E800", "E801"];
/// `rstt028` returns this when the postcode does not match the parcel.
/// The parcel still exists; the lookup by number alone (`rstt029`) will
/// find it.
const POSTCODE_MISMATCH: &str = "E609";
/// `progressBar.evtNos` of a real parcel runs to a handful of entries;
/// GLS sometimes answer an unknown number with a dummy carrying every
/// event code there is, which we detect by this threshold.
const DUMMY_EVENT_CODES: usize = 50;

pub struct Gls {
    client: Client,
    api_base: String,
}

impl Gls {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: build_client("GLS")?,
            api_base: API_BASE.to_string(),
        })
    }

    #[cfg(test)]
    fn with_base(api_base: String) -> Result<Self> {
        Ok(Self {
            client: build_client("GLS")?,
            api_base,
        })
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Option<T>> {
        let url = format!("{}{path}", self.api_base);
        let response = self
            .client
            .get(&url)
            .query(query)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;

        let status = response.status();
        let body = response.text().await.context("reading GLS response")?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            bail!(
                "GLS tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }
        serde_json::from_str(&body)
            .map(Some)
            .with_context(|| format!("parsing GLS response: {}", truncate(&body, 200)))
    }
}

/// Reduce a tracking number to what GLS's lookup accepts: ASCII digits
/// only, with the trailing check digit stripped when a 12-digit form was
/// supplied.
fn normalise_number(raw: &str) -> String {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if digits.len() == NUMBER_LEN + 1 {
        digits[..NUMBER_LEN].to_string()
    } else {
        digits
    }
}

#[async_trait::async_trait]
impl Carrier for Gls {
    fn id(&self) -> &str {
        "gls"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let number = normalise_number(tracking_number);
        if number.is_empty() {
            bail!("GLS tracking number {tracking_number:?} has no digits");
        }
        let millis = millis();
        self.lookup_by_number(&number, &millis).await
    }

    async fn track_with_postcode(
        &self,
        tracking_number: &str,
        postcode: &str,
    ) -> Result<Option<StatusUpdate>> {
        let number = normalise_number(tracking_number);
        if number.is_empty() {
            bail!("GLS tracking number {tracking_number:?} has no digits");
        }
        let code: String = postcode
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_uppercase();
        let millis = millis();

        // Without a postcode go straight to the lookup by number.
        if code.is_empty() {
            return self.lookup_by_number(&number, &millis).await;
        }

        let path = format!("/rstt028/{number}");
        let found = self
            .get::<Value>(
                &path,
                &[
                    ("caller", CALLER),
                    ("millis", &millis),
                    ("tuOwnerCode", ""),
                    ("postalCode", &code),
                ],
            )
            .await?;
        let Some(value) = found else {
            return Ok(None);
        };
        // E609: GLS knows the parcel but not for that postcode. The
        // lookup by number still returns its status, just without
        // history, so fall back rather than give up.
        if last_error(&value).as_deref() == Some(POSTCODE_MISMATCH) {
            return self.lookup_by_number(&number, &millis).await;
        }
        parse_rstt028(&value).map(Some)
    }
}

impl Gls {
    async fn lookup_by_number(&self, number: &str, millis: &str) -> Result<Option<StatusUpdate>> {
        let Some(value) = self
            .get::<Value>(
                "/rstt029",
                &[
                    ("match", number),
                    ("type", ""),
                    ("caller", CALLER),
                    ("millis", millis),
                ],
            )
            .await?
        else {
            return Ok(None);
        };
        parse_rstt029(&value)
    }
}

fn millis() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

/// `lastError` of a GLS response, if any. Codes like E000 and E609 are
/// what tell real-but-filtered answers (postcode mismatch) from unknown
/// numbers.
fn last_error(value: &Value) -> Option<String> {
    value
        .get("lastError")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The flat `rstt028` response. Every field is optional because GLS omit
/// anything they don't have (an unscanned parcel has no `history`).
#[derive(Deserialize)]
struct ProgressBar {
    #[serde(rename = "statusInfo")]
    status_info: Option<String>,
    #[serde(rename = "statusText")]
    status_text: Option<String>,
    #[serde(default, rename = "retourFlag")]
    retour_flag: bool,
    #[serde(default, rename = "evtNos")]
    event_codes: Vec<Value>,
}

#[derive(Deserialize)]
struct HistoryEntry {
    date: Option<String>,
    time: Option<String>,
    #[serde(rename = "evtDscr")]
    description: Option<String>,
    address: Option<HistoryAddress>,
}

#[derive(Deserialize)]
struct HistoryAddress {
    city: Option<String>,
    #[serde(rename = "countryCode")]
    country_code: Option<String>,
}

fn parse_rstt028(value: &Value) -> Result<StatusUpdate> {
    if let Some(code) = last_error(value)
        && NOT_FOUND_CODES.contains(&code.as_str())
    {
        bail!("GLS does not know this parcel ({code})");
    }
    let entry: Entry =
        serde_json::from_value(value.clone()).context("parsing GLS rstt028 response")?;
    Ok(entry.into_update())
}

fn parse_rstt029(value: &Value) -> Result<Option<StatusUpdate>> {
    if let Some(code) = last_error(value)
        && NOT_FOUND_CODES.contains(&code.as_str())
    {
        return Ok(None);
    }
    let Some(list) = value.get("tuStatus").and_then(Value::as_array) else {
        bail!("GLS rstt029 response has no tuStatus array");
    };
    let Some(first) = list.first() else {
        return Ok(None);
    };
    let entry: Entry =
        serde_json::from_value(first.clone()).context("parsing GLS tuStatus entry")?;
    if entry.is_dummy() {
        // GLS sometimes answer unknown numbers with a 200 response
        // carrying a dummy parcel. Treat it as "no record".
        return Ok(None);
    }
    Ok(Some(entry.into_update()))
}

/// One parcel entry. Shared between the two response shapes: `rstt028`
/// is a flat object, `rstt029` wraps it in a `tuStatus` array.
#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "progressBar")]
    progress: Option<ProgressBar>,
    #[serde(default)]
    history: Vec<HistoryEntry>,
    #[serde(rename = "arrivalTime")]
    arrival: Option<ArrivalTime>,
}

#[derive(Deserialize)]
struct ArrivalTime {
    value: Option<String>,
}

impl Entry {
    fn is_dummy(&self) -> bool {
        self.progress
            .as_ref()
            .is_some_and(|p| p.event_codes.len() > DUMMY_EVENT_CODES)
    }

    fn into_update(self) -> StatusUpdate {
        let status = status_from(self.progress.as_ref());
        let latest = self.history.first();
        let description = latest
            .and_then(|h| h.description.clone())
            .or_else(|| self.progress.as_ref().and_then(|p| p.status_text.clone()))
            .map(|s| strip_markup(&s));
        let location = latest.and_then(location_from);
        // The location keeps its "City, CC" form for display; the code
        // is repeated so the geocoder can restrict to that country.
        let country = latest
            .and_then(|h| h.address.as_ref())
            .and_then(|a| country_code(a.country_code.as_deref()))
            .filter(|_| location.is_some());
        let (expected_arrival, _) = self
            .arrival
            .as_ref()
            .and_then(|a| a.value.as_deref())
            .map(parse_eta)
            .unwrap_or((None, None));
        let event_time = latest.and_then(event_timestamp);
        let delivered_at = if status == DeliveryStatus::Delivered {
            event_time
        } else {
            None
        };
        StatusUpdate {
            status,
            description,
            location,
            country,
            expected_arrival: if status == DeliveryStatus::Delivered {
                None
            } else {
                expected_arrival
            },
            delivered_at,
            source: "gls".to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time,
        }
    }
}

/// Map GLS's `progressBar.statusInfo` code onto our vocabulary. The
/// return flag overrides the code: GLS leaves `statusInfo` as the step
/// the parcel reached before being turned around.
fn status_from(progress: Option<&ProgressBar>) -> DeliveryStatus {
    let Some(progress) = progress else {
        return DeliveryStatus::Unknown;
    };
    if progress.retour_flag {
        return DeliveryStatus::Returned;
    }
    let Some(code) = progress.status_info.as_deref() else {
        return DeliveryStatus::Unknown;
    };
    status_map()
        .get(code)
        .copied()
        .unwrap_or(DeliveryStatus::Unknown)
}

/// GLS's status codes, as observed on their consumer tracker.
/// `DELIVEREDPS` is a ParcelShop drop-off, which we treat as
/// out-for-delivery until the recipient collects it.
fn status_map() -> HashMap<&'static str, DeliveryStatus> {
    [
        ("PREADVICE", DeliveryStatus::Scheduled),
        ("PROCESSING", DeliveryStatus::OnItsWay),
        ("INTRANSIT", DeliveryStatus::OnItsWay),
        ("MULTIPACK", DeliveryStatus::OnItsWay),
        ("INWAREHOUSE", DeliveryStatus::OnItsWay),
        ("INDELIVERY", DeliveryStatus::OutForDelivery),
        ("DELIVEREDPS", DeliveryStatus::OutForDelivery),
        ("INPICKUP", DeliveryStatus::OutForDelivery),
        ("DELIVERED", DeliveryStatus::Delivered),
        ("NOTDELIVERED", DeliveryStatus::Problem),
        ("NOTPICKEDUP", DeliveryStatus::Problem),
        ("RETURNED", DeliveryStatus::Returned),
        ("CANCELLED", DeliveryStatus::Problem),
    ]
    .into_iter()
    .collect()
}

fn location_from(entry: &HistoryEntry) -> Option<String> {
    let addr = entry.address.as_ref()?;
    match (addr.city.as_deref(), addr.country_code.as_deref()) {
        (Some(city), Some(cc)) if !city.is_empty() && !cc.is_empty() => {
            Some(format!("{city}, {cc}"))
        }
        (Some(city), _) if !city.is_empty() => Some(city.to_string()),
        _ => None,
    }
}

/// GLS's history timestamps are local Europe/Berlin times without any
/// offset.
fn event_timestamp(entry: &HistoryEntry) -> Option<DateTime<FixedOffset>> {
    let date = entry.date.as_deref()?;
    let time = entry.time.as_deref().unwrap_or("00:00:00");
    let combined = format!("{date} {time}");
    for format in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&combined, format) {
            return Some(from_local_time(naive, Tz::Europe__Berlin));
        }
    }
    None
}

/// Pull a date out of GLS's free-text `arrivalTime.value`. The format is
/// German ("Zustellung am 06.10.2026 zwischen 10:00 und 12:00 Uhr"), with
/// the day in `DD.MM.YYYY` form. We keep only the date; a time window
/// would need its own field on `StatusUpdate`.
fn parse_eta(text: &str) -> (Option<chrono::NaiveDate>, Option<()>) {
    let mut chars = text.chars().peekable();
    let mut candidate = String::new();
    while chars.peek().is_some() {
        if let Some(date) = take_date(&mut chars, &mut candidate) {
            return (Some(date), None);
        }
    }
    (None, None)
}

/// Try to parse a `DD.MM.YYYY` date starting at the next character.
/// Advances the cursor past the match on success; on failure advances
/// by one character so the caller can keep scanning.
fn take_date(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    buf: &mut String,
) -> Option<chrono::NaiveDate> {
    buf.clear();
    // Collect up to 10 chars matching the DD.MM.YYYY shape.
    for _ in 0..10 {
        match chars.peek() {
            Some(c) if c.is_ascii_digit() || *c == '.' => {
                buf.push(*c);
                chars.next();
            }
            _ => break,
        }
    }
    if buf.len() < 8 {
        // Not enough for a date: drop the lot and advance a char.
        if chars.peek().is_some() {
            chars.next();
        }
        return None;
    }
    let parsed = chrono::NaiveDate::parse_from_str(buf, "%d.%m.%Y").ok();
    if parsed.is_none() && chars.peek().is_some() {
        chars.next();
    }
    parsed
}

/// Drop HTML tags from a GLS text and collapse whitespace. GLS
/// occasionally wrap their status text in `<span>` for highlighting.
fn strip_markup(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for c in raw.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_strips_the_check_digit() {
        assert_eq!(normalise_number("12345678901"), "12345678901");
        assert_eq!(normalise_number("123456789012"), "12345678901");
        // Shorter forms are left alone: the lookup will reject them,
        // which is more informative than silently padding.
        assert_eq!(normalise_number("1234567890"), "1234567890");
        // Non-digits are stripped.
        assert_eq!(normalise_number("1234 5678 901"), "12345678901");
    }

    #[test]
    fn status_mapping() {
        for (code, expected) in [
            ("PREADVICE", DeliveryStatus::Scheduled),
            ("INTRANSIT", DeliveryStatus::OnItsWay),
            ("INWAREHOUSE", DeliveryStatus::OnItsWay),
            ("INDELIVERY", DeliveryStatus::OutForDelivery),
            ("DELIVEREDPS", DeliveryStatus::OutForDelivery),
            ("DELIVERED", DeliveryStatus::Delivered),
            ("NOTDELIVERED", DeliveryStatus::Problem),
            ("RETURNED", DeliveryStatus::Returned),
            ("CANCELLED", DeliveryStatus::Problem),
        ] {
            let progress = ProgressBar {
                status_info: Some(code.into()),
                status_text: None,
                retour_flag: false,
                event_codes: Vec::new(),
            };
            assert_eq!(status_from(Some(&progress)), expected, "{code}");
        }
    }

    #[test]
    fn retour_flag_overrides_status_code() {
        let progress = ProgressBar {
            status_info: Some("INTRANSIT".into()),
            status_text: None,
            retour_flag: true,
            event_codes: Vec::new(),
        };
        assert_eq!(status_from(Some(&progress)), DeliveryStatus::Returned);
    }

    #[test]
    fn unknown_code_stays_unknown() {
        let progress = ProgressBar {
            status_info: Some("MARTIAN_DEPOT".into()),
            status_text: None,
            retour_flag: false,
            event_codes: Vec::new(),
        };
        assert_eq!(status_from(Some(&progress)), DeliveryStatus::Unknown);
    }

    #[test]
    fn eta_picks_the_delivery_day_out_of_free_text() {
        let (date, _) = parse_eta("Zustellung am 06.10.2026 zwischen 10:00 und 12:00 Uhr");
        assert_eq!(date, chrono::NaiveDate::from_ymd_opt(2026, 10, 6));
    }

    #[test]
    fn eta_without_a_date_is_none() {
        assert_eq!(parse_eta("heute").0, None);
        assert_eq!(parse_eta("").0, None);
    }

    #[test]
    fn strip_markup_drops_tags_and_collapses_whitespace() {
        assert_eq!(
            strip_markup("<span class=\"hi\">Geliefert</span>  am Montag"),
            "Geliefert am Montag"
        );
        assert_eq!(strip_markup("plain text"), "plain text");
    }

    fn parse_028(json: &str) -> StatusUpdate {
        let value: Value = serde_json::from_str(json).unwrap();
        parse_rstt028(&value).unwrap()
    }

    fn parse_029(json: &str) -> Option<StatusUpdate> {
        let value: Value = serde_json::from_str(json).unwrap();
        parse_rstt029(&value).unwrap()
    }

    #[test]
    fn delivered_parcel_carries_its_delivery_time_from_the_newest_event() {
        let update = parse_028(
            r#"{
                "progressBar": {"statusInfo": "DELIVERED", "statusText": "Zugestellt"},
                "history": [
                    {"date": "2026-10-06", "time": "11:24:00", "evtDscr": "Die Sendung wurde zugestellt."},
                    {"date": "2026-10-06", "time": "08:00:00", "evtDscr": "In Zustellung."}
                ]
            }"#,
        );
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.description.as_deref(),
            Some("Die Sendung wurde zugestellt.")
        );
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-10-06T11:24:00+02:00"
        );
        assert_eq!(update.source, "gls");
    }

    #[test]
    fn event_times_are_berlin_time() {
        let at = |date: &str, time: &str| {
            let entry: HistoryEntry =
                serde_json::from_value(serde_json::json!({"date": date, "time": time})).unwrap();
            event_timestamp(&entry).map(|t| t.to_rfc3339())
        };
        assert_eq!(
            at("2026-01-06", "11:24:00"),
            Some("2026-01-06T11:24:00+01:00".into())
        );
        assert_eq!(
            at("2026-07-06", "11:24"),
            Some("2026-07-06T11:24:00+02:00".into())
        );
    }

    #[test]
    fn in_transit_parcel_has_no_delivery_time_but_can_have_an_eta() {
        let update = parse_028(
            r#"{
                "progressBar": {"statusInfo": "INTRANSIT", "statusText": "Unterwegs"},
                "history": [
                    {"date": "2026-10-04", "time": "22:11:00", "evtDscr": "Im GLS Hub.",
                     "address": {"city": "Neuenstein", "countryCode": "DE"}}
                ],
                "arrivalTime": {"value": "Zustellung am 06.10.2026 zwischen 10:00 und 12:00 Uhr"}
            }"#,
        );
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-10-04T22:11:00+02:00")
        );
        assert_eq!(
            update.expected_arrival,
            chrono::NaiveDate::from_ymd_opt(2026, 10, 6)
        );
        assert_eq!(update.location.as_deref(), Some("Neuenstein, DE"));
        assert_eq!(update.country.as_deref(), Some("DE"));
    }

    #[test]
    fn parcel_shop_drop_off_is_out_for_delivery_not_delivered() {
        // DELIVEREDPS is the drop-off at a ParcelShop; the recipient
        // has to collect it. Mapping it to Delivered would close the
        // parcel out prematurely.
        let update = parse_028(
            r#"{
                "progressBar": {"statusInfo": "DELIVEREDPS", "statusText": "Im ParcelShop"},
                "history": [
                    {"date": "2026-10-06", "time": "10:00:00", "evtDscr": "Im ParcelShop abgegeben."}
                ]
            }"#,
        );
        assert_eq!(update.status, DeliveryStatus::OutForDelivery);
        assert_eq!(update.delivered_at, None);
    }

    #[test]
    fn missing_progress_bar_yields_unknown_status() {
        let update = parse_028(r#"{"history": []}"#);
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(update.description, None);
    }

    #[test]
    fn rstt028_not_found_code_raises_an_error() {
        // E000 on an rstt028 answer means GLS does not know the parcel;
        // the caller should surface that rather than returning a blank
        // update.
        let value: Value = serde_json::from_str(r#"{"lastError": "E000"}"#).unwrap();
        assert!(parse_rstt028(&value).is_err());
    }

    #[test]
    fn rstt029_not_found_code_is_no_record() {
        assert!(parse_029(r#"{"lastError": "E000"}"#).is_none());
    }

    #[test]
    fn rstt029_empty_tu_status_is_no_record() {
        assert!(parse_029(r#"{"tuStatus": []}"#).is_none());
    }

    #[test]
    fn rstt029_unwraps_the_first_tu_status_entry() {
        let update = parse_029(
            r#"{"tuStatus": [{
                "progressBar": {"statusInfo": "INDELIVERY", "statusText": "In Zustellung"},
                "history": [
                    {"date": "2026-10-06", "time": "08:00:00", "evtDscr": "In Zustellung."}
                ]
            }]}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::OutForDelivery);
    }

    #[test]
    fn rstt029_dummy_parcel_is_no_record() {
        // GLS sometimes answer invalid numbers with a dummy parcel
        // carrying every event code there is.
        let codes: Vec<Value> = (0..60).map(Value::from).collect();
        let value = serde_json::json!({
            "tuStatus": [{
                "progressBar": {"statusInfo": "INTRANSIT", "evtNos": codes}
            }]
        });
        assert!(parse_rstt029(&value).unwrap().is_none());
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{method, path, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Gls {
        Gls::with_base(format!("{}/rest/DE/de", server.uri())).unwrap()
    }

    #[tokio::test]
    async fn postcode_lookup_uses_rstt028_and_returns_history() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/DE/de/rstt028/12345678901"))
            .and(query_param("caller", "witt002"))
            .and(query_param("postalCode", "10115"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "progressBar": {"statusInfo": "DELIVERED", "statusText": "Zugestellt"},
                "history": [
                    {"date": "2026-10-06", "time": "11:24:00", "evtDscr": "Zugestellt.",
                     "address": {"city": "Berlin", "countryCode": "DE"}}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track_with_postcode("12345678901", "10115")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(update.location.as_deref(), Some("Berlin, DE"));
    }

    #[tokio::test]
    async fn twelve_digit_number_is_stripped_before_lookup() {
        // GLS tracking mails quote the 11-digit number with a check
        // digit; rstt028 answers E800 ("input too short / wrong") when
        // asked with 12 digits.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/DE/de/rstt028/12345678901"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "progressBar": {"statusInfo": "INTRANSIT"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        client(&server)
            .await
            .track_with_postcode("123456789012", "10115")
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn postcode_mismatch_falls_back_to_lookup_by_number() {
        // GLS answered E609 for the postcode, but the parcel is real
        // and rstt029 will still return its status.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/DE/de/rstt028/12345678901"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "lastError": "E609"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/DE/de/rstt029"))
            .and(query_param("match", "12345678901"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tuStatus": [{
                    "progressBar": {"statusInfo": "INTRANSIT", "statusText": "Unterwegs"}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let update = client(&server)
            .await
            .track_with_postcode("12345678901", "99999")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
    }

    #[tokio::test]
    async fn no_postcode_goes_straight_to_rstt029() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/DE/de/rstt029"))
            .and(query_param("match", "12345678901"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "tuStatus": [{"progressBar": {"statusInfo": "DELIVERED"}}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let update = client(&server)
            .await
            .track("12345678901")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
    }

    #[tokio::test]
    async fn unknown_number_from_rstt029_is_no_record() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/rest/DE/de/rstt029"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"lastError": "E000"})),
            )
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .await
                .track("12345678901")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn server_error_surfaces() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string("down for maintenance"))
            .mount(&server)
            .await;
        let err = client(&server)
            .await
            .track("12345678901")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "got: {err}");
    }

    #[tokio::test]
    async fn empty_tracking_number_is_rejected() {
        let server = MockServer::start().await;
        let err = client(&server).await.track("   ").await.unwrap_err();
        assert!(err.to_string().contains("no digits"), "got: {err}");
    }
}

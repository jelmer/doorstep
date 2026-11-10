//! DPD UK, via the backend behind their consumer tracking site.
//!
//! Two unauthenticated calls against `https://apis.track.dpd.co.uk/v1`:
//!
//! - `GET /reference?referenceNumber={number}&postcode={postcode}&origin=PRTK`
//!   resolves a tracking number to DPD's internal parcel code,
//!   `<number>*<5 digits>`. The suffix is assigned by DPD.
//!
//!   The postcode is optional for DPD but not for us: DPD reuse parcel
//!   numbers, and without a postcode the lookup returns the most recent
//!   parcel with that number, which is often someone else's. With one
//!   it returns the parcel that went to that address, or 404.
//! - `GET /parcels/{code}/parcelevents` returns the event history,
//!   newest first.
//!
//! This is NOT a documented API: DPD publish no tracking API, and the
//! endpoints and field names here were recovered from their site's
//! JavaScript bundle. It carries no contract, no versioning promise and
//! no SLA, so expect it to break without warning.
//!
//! Because the status vocabulary is unpublished, we map event text
//! rather than a status code, and deliberately return
//! `DeliveryStatus::Unknown` for wording we don't recognise. An
//! unrecognised status leaves the record's mail-derived status alone,
//! which is the safe direction to fail in: better a stale status than
//! a confidently wrong one.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDateTime};
use chrono_tz::Tz;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{Carrier, build_client, from_local_time, truncate};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://apis.track.dpd.co.uk/v1";

pub struct Dpd {
    client: Client,
    api_base: String,
}

impl Dpd {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: build_client("DPD")?,
            api_base: API_BASE.to_string(),
        })
    }

    #[cfg(test)]
    fn with_base(api_base: String) -> Result<Self> {
        Ok(Self {
            client: build_client("DPD")?,
            api_base,
        })
    }

    /// GET a DPD endpoint, treating 404 as "nothing there".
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
        let body = response.text().await.context("reading DPD response")?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            bail!(
                "DPD tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }
        serde_json::from_str(&body)
            .map(Some)
            .with_context(|| format!("parsing DPD response: {}", truncate(&body, 200)))
    }

    /// Look up the `<number>*<suffix>` code DPD keys its parcels on.
    async fn parcel_code(&self, parcel_number: &str, postcode: &str) -> Result<Option<String>> {
        let Some(found) = self
            .get::<ReferenceResponse>(
                "/reference",
                &[
                    ("referenceNumber", parcel_number),
                    ("postcode", postcode),
                    ("origin", "PRTK"),
                ],
            )
            .await?
        else {
            return Ok(None);
        };
        // A reference can be an order number covering several parcels;
        // only the one with our parcel number will do.
        let mut codes: Vec<String> = found
            .data
            .into_iter()
            .map(|r| r.parcel_code)
            .filter(|code| code.split('*').next() == Some(parcel_number))
            .collect();
        if codes.len() > 1 {
            bail!("DPD has several parcels numbered {parcel_number} for {postcode}: {codes:?}");
        }
        Ok(codes.pop())
    }
}

#[async_trait::async_trait]
impl Carrier for Dpd {
    fn id(&self) -> &str {
        "dpd"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        // See the module docs: without a postcode the lookup can match
        // someone else's parcel. `track_with_postcode` is what the
        // poller calls.
        let _ = tracking_number;
        bail!("DPD lookups require a delivery postcode")
    }

    fn needs_postcode(&self) -> bool {
        true
    }

    async fn track_with_postcode(
        &self,
        tracking_number: &str,
        postcode: &str,
    ) -> Result<Option<StatusUpdate>> {
        let parcel_number: String = tracking_number
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        if parcel_number.is_empty() {
            bail!("DPD tracking number {tracking_number:?} has no digits");
        }
        let postcode: String = postcode
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_uppercase();
        if postcode.is_empty() {
            bail!("DPD lookup needs a delivery postcode");
        }
        let Some(code) = self.parcel_code(&parcel_number, &postcode).await? else {
            return Ok(None);
        };
        let events = self
            .get::<EventsResponse>(&format!("/parcels/{code}/parcelevents"), &[])
            .await?
            .map(|r| r.data)
            .unwrap_or_default();
        Ok(update_from_events(&events))
    }
}

#[derive(Deserialize)]
struct ReferenceResponse {
    #[serde(default)]
    data: Vec<Reference>,
}

#[derive(Deserialize)]
struct Reference {
    #[serde(rename = "parcelCode")]
    parcel_code: String,
}

#[derive(Deserialize)]
struct EventsResponse {
    #[serde(default)]
    data: Vec<ParcelEvent>,
}

#[derive(Deserialize)]
struct ParcelEvent {
    #[serde(rename = "eventDate")]
    event_date: Option<String>,
    #[serde(rename = "eventText")]
    event_text: Option<String>,
    #[serde(rename = "eventLocation")]
    event_location: Option<String>,
}

/// Turn the event list into an update, keyed off the most recent
/// event. DPD returns events newest-first.
fn update_from_events(events: &[ParcelEvent]) -> Option<StatusUpdate> {
    let latest = events.first()?;
    let text = latest.event_text.as_deref().unwrap_or_default();
    let status = map_event_text(text);
    let timestamp = latest.event_date.as_deref().and_then(parse_timestamp);

    Some(StatusUpdate {
        status,
        description: latest
            .event_text
            .as_deref()
            .map(str::trim)
            .map(String::from),
        location: latest.event_location.clone(),
        country: None,
        // The consumer endpoint returns events only; the estimated
        // delivery date lives on a different endpoint we don't call.
        expected_arrival: None,
        delivered_at: (status == DeliveryStatus::Delivered)
            .then_some(timestamp)
            .flatten(),
        source: "dpd".to_string(),
        pickup_code: None,
        pickup_available_from: None,
        pickup_available_through: None,
        event_time: timestamp,
    })
}

/// DPD's event wording, matched as lowercase substrings. First match
/// wins, so the order matters: "will now be delivered" has to be seen
/// before "has been delivered" could be, and "collected from your DPD
/// Pickup" (the recipient picked it up) before the generic "collected"
/// (DPD picked it up from the sender).
const EVENT_PHRASES: &[(&str, DeliveryStatus)] = &[
    ("not delivered", DeliveryStatus::Problem),
    ("unable to deliver", DeliveryStatus::Problem),
    ("refused", DeliveryStatus::Problem),
    ("we missed you", DeliveryStatus::Problem),
    ("return to sender", DeliveryStatus::Returned),
    ("returned", DeliveryStatus::Returned),
    ("will now be delivered", DeliveryStatus::Scheduled),
    ("has been delivered", DeliveryStatus::Delivered),
    ("waiting for you at home", DeliveryStatus::Delivered),
    ("collected from your dpd pickup", DeliveryStatus::Delivered),
    ("signed for", DeliveryStatus::Delivered),
    // Waiting at a Pickup Shop or locker; PostNL's equivalent phase
    // maps the same way.
    ("ready for you to collect", DeliveryStatus::OutForDelivery),
    (
        "dropped off at a dpd pickup",
        DeliveryStatus::OutForDelivery,
    ),
    ("will be with you today", DeliveryStatus::OutForDelivery),
    (
        "on the vehicle for delivery",
        DeliveryStatus::OutForDelivery,
    ),
    ("out for delivery", DeliveryStatus::OutForDelivery),
    ("with your driver", DeliveryStatus::OutForDelivery),
    ("received your order details", DeliveryStatus::Scheduled),
    ("we have your parcel details", DeliveryStatus::Scheduled),
    ("notified", DeliveryStatus::Scheduled),
    ("on its way", DeliveryStatus::OnItsWay),
    ("at our depot", DeliveryStatus::OnItsWay),
    ("delay", DeliveryStatus::OnItsWay),
    ("in transit", DeliveryStatus::OnItsWay),
    ("collected", DeliveryStatus::OnItsWay),
    ("sorted", DeliveryStatus::OnItsWay),
];

/// Map DPD's event wording onto our status vocabulary.
///
/// Unrecognised wording maps to `Unknown` on purpose, which the merge
/// layer treats as "no change" rather than overwriting a known status.
fn map_event_text(text: &str) -> DeliveryStatus {
    let t = text.to_ascii_lowercase();
    EVENT_PHRASES
        .iter()
        .find(|(phrase, _)| t.contains(phrase))
        .map_or(DeliveryStatus::Unknown, |&(_, status)| status)
}

/// DPD's `eventDate` is an unzoned UK local timestamp.
fn parse_timestamp(raw: &str) -> Option<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt);
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, format) {
            return Some(from_local_time(naive, Tz::Europe__London));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_text_mapping() {
        // Wording as seen on real parcels.
        for (text, status) in [
            (
                "We've received your order details, but have not yet received your parcel",
                DeliveryStatus::Scheduled,
            ),
            (
                "As requested, your parcel will now be delivered on Fri 25 September 2026 at 11:00",
                DeliveryStatus::Scheduled,
            ),
            (
                "We have your parcel and it's on its way to our depot",
                DeliveryStatus::OnItsWay,
            ),
            ("Your parcel is at our depot", DeliveryStatus::OnItsWay),
            (
                "Your parcel has arrived at our depot",
                DeliveryStatus::OnItsWay,
            ),
            ("There's a delay with your parcel", DeliveryStatus::OnItsWay),
            (
                "Your parcel is on its way to your DPD Pickup Shop",
                DeliveryStatus::OnItsWay,
            ),
            (
                "Your parcel will be with you today ",
                DeliveryStatus::OutForDelivery,
            ),
            (
                "The parcel is on the vehicle for delivery",
                DeliveryStatus::OutForDelivery,
            ),
            (
                "Your parcel is ready for you to collect at your DPD Pickup Shop",
                DeliveryStatus::OutForDelivery,
            ),
            (
                "Your parcel has been dropped off at a DPD Pickup Locker",
                DeliveryStatus::OutForDelivery,
            ),
            ("Your parcel has been delivered", DeliveryStatus::Delivered),
            ("The parcel has been delivered", DeliveryStatus::Delivered),
            (
                "Your parcel is waiting for you at home (left in safe place)",
                DeliveryStatus::Delivered,
            ),
            (
                "Your parcel has been collected from your DPD Pickup Shop",
                DeliveryStatus::Delivered,
            ),
            (
                "We missed you. Your driver won't be back today but you can still rearrange your delivery.",
                DeliveryStatus::Problem,
            ),
        ] {
            assert_eq!(map_event_text(text), status, "{text:?}");
        }
    }

    #[test]
    fn failed_delivery_is_a_problem_not_a_delivery() {
        // "Not delivered" contains "delivered"; the ordering in
        // EVENT_PHRASES has to catch that.
        assert_eq!(
            map_event_text("Not delivered - customer not in"),
            DeliveryStatus::Problem
        );
        assert_eq!(map_event_text("Unable to deliver"), DeliveryStatus::Problem);
    }

    #[test]
    fn unrecognised_wording_is_unknown() {
        assert_eq!(
            map_event_text("Something entirely new"),
            DeliveryStatus::Unknown
        );
        assert_eq!(map_event_text(""), DeliveryStatus::Unknown);
    }

    fn events(json: &str) -> Option<StatusUpdate> {
        let parsed: EventsResponse = serde_json::from_str(json).unwrap();
        update_from_events(&parsed.data)
    }

    #[test]
    fn empty_data_means_no_record_yet() {
        assert!(events(r#"{"data":[]}"#).is_none());
    }

    #[test]
    fn newest_event_wins() {
        let update = events(
            r#"{"data":[
                {"eventDate":"2026-10-01 12:34:00","eventText":"Your parcel has been delivered","eventLocation":"DPD"},
                {"eventDate":"2026-10-01 11:19:00","eventText":"Your parcel will be with you today ","eventLocation":"DPD"},
                {"eventDate":"2026-09-28 15:44:00","eventText":"We've received your order details, but have not yet received your parcel","eventLocation":"Patch"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.description.as_deref(),
            Some("Your parcel has been delivered")
        );
        assert_eq!(update.location.as_deref(), Some("DPD"));
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-10-01T12:34:00+01:00"
        );
        assert_eq!(update.source, "dpd");
    }

    #[test]
    fn in_transit_records_no_delivery_time() {
        let update = events(
            r#"{"data":[{"eventDate":"2026-10-01 07:41:00","eventText":"Your parcel is at our depot"}]}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-10-01T07:41:00+01:00")
        );
    }

    #[test]
    fn missing_fields_are_tolerated() {
        let update = events(r#"{"data":[{}]}"#).unwrap();
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(update.description, None);
    }

    #[test]
    fn timestamp_formats() {
        let ts = |raw| parse_timestamp(raw).map(|t| t.to_rfc3339());
        let summer = Some("2026-08-28T14:22:00+01:00".to_string());
        assert_eq!(ts("2026-08-28T14:22:00"), summer);
        assert_eq!(ts("2026-08-28 14:22:00"), summer);
        assert_eq!(
            ts("2026-08-28T14:22"),
            Some("2026-08-28T14:22:00+01:00".into())
        );
        assert_eq!(
            ts("2026-12-28 14:22:00"),
            Some("2026-12-28T14:22:00+00:00".into())
        );
        assert_eq!(
            ts("2026-08-28T14:22:00Z"),
            Some("2026-08-28T14:22:00+00:00".into())
        );
        assert_eq!(parse_timestamp("garbage"), None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Dpd {
        Dpd::with_base(format!("{}/v1", server.uri())).unwrap()
    }

    async fn mount_reference(server: &MockServer, codes: &[&str]) {
        let data: Vec<_> = codes
            .iter()
            .map(|c| serde_json::json!({"parcelCode": c}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/v1/reference"))
            .and(query_param("referenceNumber", "15502055190328"))
            .and(query_param("postcode", "CB12AB"))
            .and(query_param("origin", "PRTK"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": data})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn resolves_the_parcel_code_then_fetches_events() {
        let server = MockServer::start().await;
        mount_reference(&server, &["15502055190328*21456"]).await;
        Mock::given(method("GET"))
            .and(path("/v1/parcels/15502055190328*21456/parcelevents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"eventDate": "2026-10-01 12:34:00",
                          "eventText": "Your parcel has been delivered",
                          "eventLocation": "DPD"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        // Spacing and case as people write them are tolerated.
        let update = client(&server)
            .await
            .track_with_postcode("1550 2055 190 328", "cb1 2ab")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
    }

    #[tokio::test]
    async fn an_unknown_reference_is_no_record() {
        // DPD answers 404 with a JSON error for references it doesn't know.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/reference"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "error": {"statusCode": 404, "error": "Not Found",
                          "message": "Your reference number could not be found"}
            })))
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .await
                .track_with_postcode("15502055190328", "CB1 2AB")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn only_a_matching_parcel_code_is_used() {
        let server = MockServer::start().await;
        mount_reference(&server, &["15509999999999*12345"]).await;
        assert!(
            client(&server)
                .await
                .track_with_postcode("15502055190328", "CB1 2AB")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn no_events_yet_is_no_record() {
        let server = MockServer::start().await;
        mount_reference(&server, &["15502055190328*21456"]).await;
        Mock::given(method("GET"))
            .and(path("/v1/parcels/15502055190328*21456/parcelevents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .await
                .track_with_postcode("15502055190328", "CB1 2AB")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_rejected_request_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad parcel code"))
            .mount(&server)
            .await;
        let err = client(&server)
            .await
            .track_with_postcode("15502055190328", "CB1 2AB")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"), "got: {err}");
    }

    #[tokio::test]
    async fn unexpected_shape_does_not_silently_become_unknown() {
        // If DPD change the envelope, we want a parse error, not a
        // quiet "no update".
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": "surprise"})),
            )
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .await
                .track_with_postcode("15502055190328", "CB1 2AB")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn several_matching_parcels_are_an_error() {
        let server = MockServer::start().await;
        mount_reference(&server, &["15502055190328*21256", "15502055190328*21456"]).await;
        assert!(
            client(&server)
                .await
                .track_with_postcode("15502055190328", "CB1 2AB")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn plain_track_refuses_without_a_postcode() {
        let server = MockServer::start().await;
        let err = client(&server)
            .await
            .track("15502055190328")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("postcode"), "got: {err}");
    }

    #[tokio::test]
    async fn needs_postcode_is_advertised() {
        let server = MockServer::start().await;
        assert!(client(&server).await.needs_postcode());
    }
}

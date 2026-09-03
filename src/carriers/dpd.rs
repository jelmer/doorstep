//! DPD UK, via the backend behind their consumer tracking site.
//!
//! `GET https://apis.track.dpd.co.uk/v1/parcels/{code}/parcelevents`,
//! which needs no authentication. This is NOT a documented API: DPD
//! publish no tracking API, and the field names here were recovered
//! from their site's JavaScript bundle. It carries no contract, no
//! versioning promise and no SLA, so expect it to break without
//! warning.
//!
//! Because the status vocabulary is unpublished, we map event text
//! rather than a status code, and deliberately return
//! `DeliveryStatus::Unknown` for wording we don't recognise. An
//! unrecognised status leaves the record's mail-derived status alone,
//! which is the safe direction to fail in: better a stale status than
//! a confidently wrong one.
//!
//! The parcel code is `<parcel number>*<first five postcode
//! characters>`, so a bare tracking number is not enough. Extractors
//! that know the delivery postcode should put it on the record as
//! `deliveryPostalCode`; without one we cannot query DPD at all.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use reqwest::Client;
use serde::Deserialize;

use super::{Carrier, build_client, truncate};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://apis.track.dpd.co.uk/v1/parcels";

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

    /// Build the `<parcel>*<postcode>` code DPD's endpoint expects.
    ///
    /// The postcode part is the first five alphanumeric characters of
    /// the delivery postcode, uppercased and unspaced.
    fn parcel_code(tracking_number: &str, postcode: &str) -> Result<String> {
        let parcel: String = tracking_number
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        if parcel.is_empty() {
            bail!("DPD tracking number {tracking_number:?} has no digits");
        }
        let postcode_part: String = postcode
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(5)
            .collect::<String>()
            .to_ascii_uppercase();
        if postcode_part.is_empty() {
            bail!("DPD lookup needs a delivery postcode");
        }
        Ok(format!("{parcel}*{postcode_part}"))
    }
}

#[async_trait::async_trait]
impl Carrier for Dpd {
    fn id(&self) -> &str {
        "dpd"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        // DPD is keyed on parcel number plus postcode; the plain
        // Carrier interface has no postcode, so this path can't serve
        // it. `track_with_postcode` is what the poller calls.
        let _ = tracking_number;
        bail!("DPD lookups require a delivery postcode; set deliveryPostalCode on the record")
    }

    fn needs_postcode(&self) -> bool {
        true
    }

    async fn track_with_postcode(
        &self,
        tracking_number: &str,
        postcode: &str,
    ) -> Result<Option<StatusUpdate>> {
        let code = Self::parcel_code(tracking_number, postcode)?;
        let url = format!("{}/{code}/parcelevents", self.api_base);

        let response = self
            .client
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;

        let status = response.status();
        let body = response.text().await.context("reading DPD response")?;
        if !status.is_success() {
            bail!(
                "DPD tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: EventsResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing DPD response: {}", truncate(&body, 200)))?;

        // An unknown parcel comes back as an empty array rather than a
        // 404, so this is "no record yet", not a failure.
        Ok(update_from_events(&parsed.data))
    }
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
/// event. DPD returns events oldest-first.
fn update_from_events(events: &[ParcelEvent]) -> Option<StatusUpdate> {
    let latest = events.last()?;
    let text = latest.event_text.as_deref().unwrap_or_default();
    let status = map_event_text(text);
    let timestamp = latest.event_date.as_deref().and_then(parse_timestamp);

    Some(StatusUpdate {
        status,
        description: latest.event_text.clone(),
        location: latest.event_location.clone(),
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
    })
}

/// Map DPD's event wording onto our status vocabulary.
///
/// DPD publish no status codes, so this matches on the free text their
/// site shows. Unrecognised wording maps to `Unknown` on purpose,
/// which the merge layer treats as "no change" rather than overwriting
/// a known status.
fn map_event_text(text: &str) -> DeliveryStatus {
    let t = text.to_ascii_lowercase();
    // Order matters: "out for delivery" also contains "delivery", and
    // a failed delivery mentions "delivered".
    if t.contains("not delivered") || t.contains("unable to deliver") || t.contains("refused") {
        DeliveryStatus::Problem
    } else if t.contains("returned") || t.contains("return to sender") {
        DeliveryStatus::Returned
    } else if t.contains("delivered") || t.contains("signed for") {
        DeliveryStatus::Delivered
    } else if t.contains("out for delivery")
        || t.contains("with your driver")
        || t.contains("on board for delivery")
    {
        DeliveryStatus::OutForDelivery
    } else if t.contains("collected")
        || t.contains("in transit")
        || t.contains("at delivery depot")
        || t.contains("sorted")
        || t.contains("received")
    {
        DeliveryStatus::OnItsWay
    } else if t.contains("notified") || t.contains("we have your parcel details") {
        DeliveryStatus::Scheduled
    } else {
        DeliveryStatus::Unknown
    }
}

/// DPD's `eventDate` is an unzoned local timestamp.
fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, format) {
            return Utc.from_local_datetime(&naive).single();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parcel_code_combines_number_and_postcode() {
        assert_eq!(
            Dpd::parcel_code("15500806388448", "CB1 2AB").unwrap(),
            "15500806388448*CB12A"
        );
        // Lowercase and spacing are normalised away.
        assert_eq!(
            Dpd::parcel_code("15500806388448", "cb1  2ab").unwrap(),
            "15500806388448*CB12A"
        );
    }

    #[test]
    fn parcel_code_strips_non_digits_from_tracking_number() {
        assert_eq!(
            Dpd::parcel_code("1550-0806-388448", "CB12AB").unwrap(),
            "15500806388448*CB12A"
        );
    }

    #[test]
    fn parcel_code_requires_both_parts() {
        assert!(Dpd::parcel_code("ABCDEF", "CB12AB").is_err());
        assert!(Dpd::parcel_code("15500806388448", "").is_err());
    }

    #[test]
    fn event_text_mapping() {
        assert_eq!(
            map_event_text("Parcel delivered"),
            DeliveryStatus::Delivered
        );
        assert_eq!(
            map_event_text("Out for delivery"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(map_event_text("In transit"), DeliveryStatus::OnItsWay);
        assert_eq!(
            map_event_text("Collected from sender"),
            DeliveryStatus::OnItsWay
        );
        assert_eq!(
            map_event_text("Returned to sender"),
            DeliveryStatus::Returned
        );
    }

    #[test]
    fn failed_delivery_is_a_problem_not_a_delivery() {
        // "Not delivered" contains "delivered"; the ordering in
        // map_event_text has to catch that.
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
    fn latest_event_wins() {
        let update = events(
            r#"{"data":[
                {"eventDate":"2026-08-27T09:00:00","eventText":"Collected from sender","eventLocation":"Hinckley"},
                {"eventDate":"2026-08-28T14:22:00","eventText":"Parcel delivered","eventLocation":"Cambridge"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(update.description.as_deref(), Some("Parcel delivered"));
        assert_eq!(update.location.as_deref(), Some("Cambridge"));
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-08-28T14:22:00+00:00"
        );
        assert_eq!(update.source, "dpd");
    }

    #[test]
    fn in_transit_records_no_delivery_time() {
        let update =
            events(r#"{"data":[{"eventDate":"2026-08-28T04:00:00","eventText":"In transit"}]}"#)
                .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.delivered_at, None);
    }

    #[test]
    fn missing_fields_are_tolerated() {
        let update = events(r#"{"data":[{}]}"#).unwrap();
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(update.description, None);
    }

    #[test]
    fn timestamp_formats() {
        assert!(parse_timestamp("2026-08-28T14:22:00").is_some());
        assert!(parse_timestamp("2026-08-28 14:22:00").is_some());
        assert!(parse_timestamp("2026-08-28T14:22:00Z").is_some());
        assert_eq!(parse_timestamp("garbage"), None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Dpd {
        Dpd::with_base(format!("{}/v1/parcels", server.uri())).unwrap()
    }

    #[tokio::test]
    async fn builds_the_parcel_code_into_the_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/parcels/15500806388448*CB12A/parcelevents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"eventDate": "2026-08-28T14:22:00", "eventText": "Parcel delivered",
                          "eventLocation": "Cambridge"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track_with_postcode("15500806388448", "CB1 2AB")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(update.location.as_deref(), Some("Cambridge"));
    }

    #[tokio::test]
    async fn empty_data_means_no_record_yet() {
        // DPD returns 200 with an empty array for unknown parcels
        // rather than a 404.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .await
                .track_with_postcode("15500806388448", "CB12AB")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn malformed_parcel_code_is_rejected_by_dpd() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad parcel code"))
            .mount(&server)
            .await;
        let err = client(&server)
            .await
            .track_with_postcode("15500806388448", "CB12AB")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("400"), "got: {err}");
    }

    #[tokio::test]
    async fn plain_track_refuses_without_a_postcode() {
        let server = MockServer::start().await;
        let err = client(&server)
            .await
            .track("15500806388448")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("postcode"), "got: {err}");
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
                .track_with_postcode("15500806388448", "CB12AB")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn needs_postcode_is_advertised() {
        let server = MockServer::start().await;
        assert!(client(&server).await.needs_postcode());
    }
}

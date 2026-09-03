//! DHL Unified Shipment Tracking.
//!
//! `GET https://api-eu.dhl.com/track/shipments?trackingNumber=...` with
//! a `DHL-API-Key` header. Self-signup keys are rate limited to 250
//! calls a day and one call per five seconds, which the poll interval
//! has to respect.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use super::{Carrier, build_client, truncate};
use crate::config::{DhlConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_URL: &str = "https://api-eu.dhl.com/track/shipments";

pub struct Dhl {
    client: Client,
    api_key: String,
    api_url: String,
}

impl Dhl {
    pub fn new(config: &DhlConfig) -> Result<Self> {
        Ok(Self {
            client: build_client("DHL")?,
            api_key: read_secret(&config.api_key_file)?,
            api_url: API_URL.to_string(),
        })
    }

    #[cfg(test)]
    fn with_url(api_url: String, api_key: String) -> Result<Self> {
        Ok(Self {
            client: build_client("DHL")?,
            api_key,
            api_url,
        })
    }
}

#[async_trait::async_trait]
impl Carrier for Dhl {
    fn id(&self) -> &str {
        "dhl"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let response = self
            .client
            .get(&self.api_url)
            .header("DHL-API-Key", &self.api_key)
            .query(&[("trackingNumber", tracking_number)])
            .send()
            .await
            .with_context(|| format!("GET {}", self.api_url))?;

        // A number DHL hasn't scanned yet is a 404, not a failure.
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        let body = response.text().await.context("reading DHL response")?;
        if !status.is_success() {
            bail!(
                "DHL tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing DHL response: {}", truncate(&body, 200)))?;
        Ok(parsed.shipments.into_iter().next().map(Into::into))
    }
}

#[derive(Deserialize)]
struct TrackResponse {
    #[serde(default)]
    shipments: Vec<Shipment>,
}

#[derive(Deserialize)]
struct Shipment {
    status: Option<Event>,
    #[serde(rename = "estimatedTimeOfDelivery")]
    estimated_time_of_delivery: Option<String>,
    #[serde(default)]
    events: Vec<Event>,
}

#[derive(Deserialize)]
struct Event {
    timestamp: Option<String>,
    #[serde(rename = "statusCode")]
    status_code: Option<String>,
    status: Option<String>,
    description: Option<String>,
    location: Option<Location>,
}

#[derive(Deserialize)]
struct Location {
    address: Option<Address>,
}

#[derive(Deserialize)]
struct Address {
    #[serde(rename = "addressLocality")]
    address_locality: Option<String>,
}

impl From<Shipment> for StatusUpdate {
    fn from(shipment: Shipment) -> Self {
        let current = shipment.status.as_ref().or_else(|| shipment.events.first());
        let status = current
            .and_then(|e| e.status_code.as_deref())
            .map(map_status)
            .unwrap_or(DeliveryStatus::Unknown);

        // DHL has no actual-delivery field: the delivered event's own
        // timestamp is the delivery time.
        let delivered_at = (status == DeliveryStatus::Delivered)
            .then(|| {
                current
                    .and_then(|e| e.timestamp.as_deref())
                    .and_then(parse_timestamp)
            })
            .flatten();

        StatusUpdate {
            status,
            description: current.and_then(|e| e.description.clone().or_else(|| e.status.clone())),
            location: current
                .and_then(|e| e.location.as_ref())
                .and_then(|l| l.address.as_ref())
                .and_then(|a| a.address_locality.clone()),
            expected_arrival: shipment
                .estimated_time_of_delivery
                .as_deref()
                .and_then(parse_date),
            delivered_at,
            source: "dhl".to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
        }
    }
}

/// DHL's `statusCode` vocabulary is a closed set of five values.
fn map_status(code: &str) -> DeliveryStatus {
    match code {
        "pre-transit" => DeliveryStatus::Scheduled,
        "transit" => DeliveryStatus::OnItsWay,
        "delivered" => DeliveryStatus::Delivered,
        "failure" => DeliveryStatus::Problem,
        _ => DeliveryStatus::Unknown,
    }
}

/// DHL timestamps usually carry no timezone and mean local time at the
/// event. We have no offset to apply, so treat them as UTC: for a
/// dashboard showing when a parcel last moved, being off by an hour or
/// two beats discarding the timestamp.
fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .and_then(|naive| Utc.from_local_datetime(&naive).single())
}

fn parse_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .or_else(|| parse_timestamp(raw).map(|dt| dt.date_naive()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update_from(json: &str) -> StatusUpdate {
        let parsed: TrackResponse = serde_json::from_str(json).unwrap();
        parsed.shipments.into_iter().next().unwrap().into()
    }

    #[test]
    fn status_code_mapping() {
        assert_eq!(map_status("pre-transit"), DeliveryStatus::Scheduled);
        assert_eq!(map_status("transit"), DeliveryStatus::OnItsWay);
        assert_eq!(map_status("delivered"), DeliveryStatus::Delivered);
        assert_eq!(map_status("failure"), DeliveryStatus::Problem);
        assert_eq!(map_status("unknown"), DeliveryStatus::Unknown);
    }

    #[test]
    fn parses_delivered_shipment() {
        let update = update_from(
            r#"{"shipments":[{"id":"423475729485","service":"parcel-de",
                 "status":{"timestamp":"2019-08-30T08:59:00","statusCode":"delivered",
                   "status":"The shipment has been successfully delivered",
                   "location":{"address":{"addressLocality":"Bonn"}}},
                 "events":[{"timestamp":"2019-08-30T08:59:00","statusCode":"delivered"}]}]}"#,
        );
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.description.as_deref(),
            Some("The shipment has been successfully delivered")
        );
        assert_eq!(update.location.as_deref(), Some("Bonn"));
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2019-08-30T08:59:00+00:00"
        );
    }

    #[test]
    fn in_transit_has_no_delivery_time() {
        let update = update_from(
            r#"{"shipments":[{"status":{"timestamp":"2026-08-28T21:36:00",
                 "statusCode":"transit","status":"In transit"},
                 "estimatedTimeOfDelivery":"2026-08-30"}]}"#,
        );
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 8, 30).unwrap())
        );
    }

    #[test]
    fn falls_back_to_first_event_without_status_block() {
        let update = update_from(
            r#"{"shipments":[{"events":[{"timestamp":"2026-08-28T10:00:00",
                 "statusCode":"pre-transit","description":"Label created"}]}]}"#,
        );
        assert_eq!(update.status, DeliveryStatus::Scheduled);
        assert_eq!(update.description.as_deref(), Some("Label created"));
    }

    #[test]
    fn empty_shipments_yields_nothing() {
        let parsed: TrackResponse = serde_json::from_str(r#"{"shipments":[]}"#).unwrap();
        assert!(parsed.shipments.into_iter().next().is_none());
    }

    #[test]
    fn timestamps_parse_with_and_without_offset() {
        assert_eq!(
            parse_timestamp("2019-08-30T08:59:00").unwrap().to_rfc3339(),
            "2019-08-30T08:59:00+00:00"
        );
        assert_eq!(
            parse_timestamp("2019-08-30T08:59:00+02:00")
                .unwrap()
                .to_rfc3339(),
            "2019-08-30T06:59:00+00:00"
        );
        assert_eq!(parse_timestamp("not a date"), None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Dhl {
        Dhl::with_url(
            format!("{}/track/shipments", server.uri()),
            "test-key".into(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn sends_api_key_header_and_tracking_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/track/shipments"))
            .and(header("DHL-API-Key", "test-key"))
            .and(query_param("trackingNumber", "00340434292135100186"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "shipments": [{
                    "id": "00340434292135100186",
                    "status": {"timestamp": "2026-08-28T09:00:00", "statusCode": "transit",
                               "status": "In transit"}
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track("00340434292135100186")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
    }

    #[tokio::test]
    async fn not_found_means_no_record_yet() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("NOPE").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn server_error_is_reported_not_swallowed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string("upstream exploded"))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        let text = err.to_string();
        assert!(text.contains("500"), "got: {text}");
        assert!(text.contains("upstream exploded"), "got: {text}");
    }

    #[tokio::test]
    async fn rate_limit_is_an_error() {
        // DHL's free tier is 250/day; a 429 must surface rather than
        // look like "no update".
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.is_err());
    }

    #[tokio::test]
    async fn malformed_json_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{not json"))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        assert!(
            err.to_string().contains("parsing DHL response"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn empty_shipment_list_means_no_record() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"shipments": []})),
            )
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.unwrap().is_none());
    }
}

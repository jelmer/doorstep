//! DHL Unified Shipment Tracking.
//!
//! `GET https://api-eu.dhl.com/track/shipments?trackingNumber=...` with
//! a `DHL-API-Key` header. Self-signup keys are rate limited to 250
//! calls a day and one call per five seconds, which the poll interval
//! has to respect.
//!
//! The same API answers for every DHL division. `dhl` asks it about
//! all of them; `dhl-paket` pins the query to DHL Paket Deutschland
//! with `service=parcel-de`, so a number that also exists in another
//! division resolves to the German parcel.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use super::{Carrier, build_client, country_code, truncate};
use crate::config::{DhlConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_URL: &str = "https://api-eu.dhl.com/track/shipments";

pub struct Dhl {
    client: Client,
    api_key: String,
    api_url: String,
    id: &'static str,
    service: Option<&'static str>,
}

impl Dhl {
    /// Any DHL division.
    pub fn new(config: &DhlConfig) -> Result<Self> {
        Self::build(config, "dhl", None)
    }

    /// DHL Paket Deutschland only.
    pub fn paket(config: &DhlConfig) -> Result<Self> {
        Self::build(config, "dhl-paket", Some("parcel-de"))
    }

    fn build(config: &DhlConfig, id: &'static str, service: Option<&'static str>) -> Result<Self> {
        Ok(Self {
            client: build_client("DHL")?,
            api_key: read_secret(&config.api_key_file)?,
            api_url: API_URL.to_string(),
            id,
            service,
        })
    }

    #[cfg(test)]
    fn with_url(
        api_url: String,
        api_key: String,
        id: &'static str,
        service: Option<&'static str>,
    ) -> Result<Self> {
        Ok(Self {
            client: build_client("DHL")?,
            api_key,
            api_url,
            id,
            service,
        })
    }
}

#[async_trait::async_trait]
impl Carrier for Dhl {
    fn id(&self) -> &str {
        self.id
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let mut query = vec![("trackingNumber", tracking_number)];
        if let Some(service) = self.service {
            query.push(("service", service));
        }
        let response = self
            .client
            .get(&self.api_url)
            .header("DHL-API-Key", &self.api_key)
            .query(&query)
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
        Ok(parsed
            .shipments
            .into_iter()
            .next()
            .map(|s| s.into_update(self.id)))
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
    #[serde(rename = "countryCode")]
    country_code: Option<String>,
}

impl Shipment {
    fn into_update(self, source: &str) -> StatusUpdate {
        let current = self.status.as_ref().or_else(|| self.events.first());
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

        let address = current
            .and_then(|e| e.location.as_ref())
            .and_then(|l| l.address.as_ref());
        StatusUpdate {
            status,
            description: current.and_then(|e| e.description.clone().or_else(|| e.status.clone())),
            location: address.and_then(|a| a.address_locality.clone()),
            country: address.and_then(|a| country_code(a.country_code.as_deref())),
            expected_arrival: self
                .estimated_time_of_delivery
                .as_deref()
                .and_then(parse_date),
            delivered_at,
            source: source.to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            // Only a timestamp with an offset is reliable enough to
            // order against other sources; see `parse_timestamp`.
            event_time: current
                .and_then(|e| e.timestamp.as_deref())
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok()),
        }
    }
}

/// DHL's `statusCode` vocabulary is a closed set of five values, the
/// same for every division. The free-text `status` and `description`
/// follow the request language and are only shown, never matched on.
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
fn parse_timestamp(raw: &str) -> Option<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt);
    }
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc().fixed_offset())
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
        parsed
            .shipments
            .into_iter()
            .next()
            .unwrap()
            .into_update("dhl")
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
                   "location":{"address":{"addressLocality":"Bonn","countryCode":"DE"}}},
                 "events":[{"timestamp":"2019-08-30T08:59:00","statusCode":"delivered"}]}]}"#,
        );
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.description.as_deref(),
            Some("The shipment has been successfully delivered")
        );
        assert_eq!(update.location.as_deref(), Some("Bonn"));
        assert_eq!(update.country.as_deref(), Some("DE"));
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
        assert_eq!(update.event_time, None);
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
    fn german_wording_does_not_affect_the_status() {
        // Paket events often come back in German; only statusCode is
        // mapped, so the text passes through as the description.
        let update = update_from(
            r#"{"shipments":[{"service":"parcel-de",
                 "status":{"timestamp":"2026-08-28T14:12:00","statusCode":"failure",
                   "status":"Zustellung nicht m\u00f6glich",
                   "description":"Die Sendung konnte nicht zugestellt werden. Sie liegt in der Filiale zur Abholung bereit.",
                   "location":{"address":{"addressLocality":"M\u00fcnchen"}}}}]}"#,
        );
        assert_eq!(update.status, DeliveryStatus::Problem);
        assert_eq!(
            update.description.as_deref(),
            Some(
                "Die Sendung konnte nicht zugestellt werden. Sie liegt in der Filiale zur Abholung bereit."
            )
        );
        assert_eq!(update.location.as_deref(), Some("M\u{fc}nchen"));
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
            "2019-08-30T08:59:00+02:00"
        );
        assert_eq!(parse_timestamp("not a date"), None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Dhl {
        Dhl::with_url(
            format!("{}/track/shipments", server.uri()),
            "test-key".into(),
            "dhl",
            None,
        )
        .unwrap()
    }

    fn transit_response() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "shipments": [{
                "status": {"timestamp": "2026-08-28T09:00:00", "statusCode": "transit",
                           "status": "In transit"}
            }]
        }))
    }

    #[tokio::test]
    async fn sends_api_key_header_and_tracking_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/track/shipments"))
            .and(header("DHL-API-Key", "test-key"))
            .and(query_param("trackingNumber", "00340434292135100186"))
            .and(query_param_is_missing("service"))
            .respond_with(transit_response())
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
        assert_eq!(update.source, "dhl");
    }

    #[tokio::test]
    async fn paket_pins_the_service_to_parcel_de() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/track/shipments"))
            .and(query_param("trackingNumber", "00340434292135100186"))
            .and(query_param("service", "parcel-de"))
            .respond_with(transit_response())
            .expect(1)
            .mount(&server)
            .await;

        let paket = Dhl::with_url(
            format!("{}/track/shipments", server.uri()),
            "test-key".into(),
            "dhl-paket",
            Some("parcel-de"),
        )
        .unwrap();
        assert_eq!(paket.id(), "dhl-paket");
        let update = paket.track("00340434292135100186").await.unwrap().unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.source, "dhl-paket");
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

//! Royal Mail Tracking API V2.
//!
//! `GET https://api.royalmail.net/mailpieces/v2/{id}/events`, keyed on
//! an IBM API Connect client id and secret. The `X-Accept-RMG-Terms`
//! header is mandatory: omit it and every request fails with
//! `E0004`.
//!
//! Access is contract-gated -- the developer portal is open but the
//! tracking product needs a Royal Mail account manager -- and the
//! on-boarding plan allows only 25 calls per 12 hours, so the poll
//! interval matters more here than for any other carrier.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDate};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use super::{Carrier, build_client, truncate};
use crate::config::{RoyalMailConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://api.royalmail.net/mailpieces/v2";

pub struct RoyalMail {
    client: Client,
    client_id: String,
    client_secret: String,
    api_base: String,
}

impl RoyalMail {
    pub fn new(config: &RoyalMailConfig) -> Result<Self> {
        Ok(Self {
            client: build_client("Royal Mail")?,
            client_id: config.client_id.clone(),
            client_secret: read_secret(&config.client_secret_file)?,
            api_base: API_BASE.to_string(),
        })
    }

    #[cfg(test)]
    fn with_base(api_base: String) -> Result<Self> {
        Ok(Self {
            client: build_client("Royal Mail")?,
            client_id: "test-id".into(),
            client_secret: "test-secret".into(),
            api_base,
        })
    }
}

#[async_trait::async_trait]
impl Carrier for RoyalMail {
    fn id(&self) -> &str {
        "royal-mail"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let url = format!("{}/{tracking_number}/events", self.api_base);
        let response = self
            .client
            .get(&url)
            .header("X-IBM-Client-Id", &self.client_id)
            .header("X-IBM-Client-Secret", &self.client_secret)
            .header("X-Accept-RMG-Terms", "yes")
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;

        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        let body = response
            .text()
            .await
            .context("reading Royal Mail response")?;
        if !status.is_success() {
            bail!(
                "Royal Mail tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing Royal Mail response: {}", truncate(&body, 200)))?;
        Ok(Some(parsed.mail_pieces.into()))
    }
}

#[derive(Deserialize)]
struct TrackResponse {
    #[serde(rename = "mailPieces")]
    mail_pieces: MailPiece,
}

#[derive(Deserialize)]
struct MailPiece {
    summary: Option<Summary>,
    #[serde(rename = "estimatedDelivery")]
    estimated_delivery: Option<EstimatedDelivery>,
    signature: Option<Signature>,
    #[serde(default)]
    events: Vec<Event>,
}

#[derive(Deserialize)]
struct Summary {
    #[serde(rename = "statusDescription")]
    status_description: Option<String>,
    #[serde(rename = "statusCategory")]
    status_category: Option<String>,
    #[serde(rename = "lastEventDateTime")]
    last_event_date_time: Option<String>,
    #[serde(rename = "lastEventLocationName")]
    last_event_location_name: Option<String>,
}

#[derive(Deserialize)]
struct EstimatedDelivery {
    date: Option<String>,
}

#[derive(Deserialize)]
struct Signature {
    #[serde(rename = "signatureDateTime")]
    signature_date_time: Option<String>,
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "eventCode")]
    event_code: Option<String>,
    #[serde(rename = "eventDateTime")]
    event_date_time: Option<String>,
}

impl From<MailPiece> for StatusUpdate {
    fn from(piece: MailPiece) -> Self {
        let summary = piece.summary.as_ref();
        let status = summary
            .and_then(|s| s.status_category.as_deref())
            .map(map_category)
            .unwrap_or(DeliveryStatus::Unknown);

        // Royal Mail exposes no actual-delivery field. The signature
        // timestamp is the closest thing; failing that, a delivery
        // event code, then the last event's timestamp.
        let delivered_at = (status == DeliveryStatus::Delivered)
            .then(|| {
                piece
                    .signature
                    .as_ref()
                    .and_then(|s| s.signature_date_time.as_deref())
                    .and_then(parse_timestamp)
                    .or_else(|| {
                        piece
                            .events
                            .iter()
                            .find(|e| {
                                // EVKSP: signed for. EVKSF: left in a
                                // safe place. Both mean delivered.
                                matches!(e.event_code.as_deref(), Some("EVKSP") | Some("EVKSF"))
                            })
                            .and_then(|e| e.event_date_time.as_deref())
                            .and_then(parse_timestamp)
                    })
                    .or_else(|| {
                        summary
                            .and_then(|s| s.last_event_date_time.as_deref())
                            .and_then(parse_timestamp)
                    })
            })
            .flatten();

        StatusUpdate {
            status,
            description: summary.and_then(|s| s.status_description.clone()),
            location: summary.and_then(|s| s.last_event_location_name.clone()),
            country: None,
            expected_arrival: piece
                .estimated_delivery
                .as_ref()
                .and_then(|e| e.date.as_deref())
                .and_then(parse_date),
            delivered_at,
            source: "royal-mail".to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time: summary
                .and_then(|s| s.last_event_date_time.as_deref())
                .and_then(parse_timestamp),
        }
    }
}

/// Map `statusCategory`, Royal Mail's coarse grouping. The finer
/// `eventCode` vocabulary is not officially published, so we don't
/// depend on it for the status.
fn map_category(category: &str) -> DeliveryStatus {
    match category.trim().to_ascii_uppercase().as_str() {
        "PRE-TRANSIT" | "ACCEPTED" => DeliveryStatus::Scheduled,
        "IN TRANSIT" => DeliveryStatus::OnItsWay,
        "OUT FOR DELIVERY" => DeliveryStatus::OutForDelivery,
        "DELIVERED" => DeliveryStatus::Delivered,
        "REDELIVERY SCHEDULED" | "UNSUCCESSFUL DELIVERY ATTEMPT" => DeliveryStatus::Problem,
        "RETURNED" | "RETURN TO SENDER" => DeliveryStatus::Returned,
        _ => DeliveryStatus::Unknown,
    }
}

fn parse_timestamp(raw: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(raw).ok()
}

fn parse_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update_from(json: &str) -> StatusUpdate {
        let parsed: TrackResponse = serde_json::from_str(json).unwrap();
        parsed.mail_pieces.into()
    }

    #[test]
    fn category_mapping() {
        assert_eq!(map_category("IN TRANSIT"), DeliveryStatus::OnItsWay);
        assert_eq!(map_category("DELIVERED"), DeliveryStatus::Delivered);
        assert_eq!(map_category("in transit"), DeliveryStatus::OnItsWay);
        assert_eq!(map_category("SOMETHING NEW"), DeliveryStatus::Unknown);
    }

    #[test]
    fn parses_in_transit_mailpiece() {
        let update = update_from(
            r#"{"mailPieces":{"mailPieceId":"090367574000000FE1E1B","carrierShortName":"RM",
                 "summary":{"lastEventCode":"EVNMI","lastEventDateTime":"2016-10-20T10:04:00+01:00",
                   "lastEventLocationName":"Stafford DO",
                   "statusDescription":"It's being redirected","statusCategory":"IN TRANSIT"},
                 "estimatedDelivery":{"date":"2017-02-20",
                   "startOfEstimatedWindow":"08:00:00+01:00","endOfEstimatedWindow":"11:00:00+01:00"},
                 "events":[{"eventCode":"EVNMI","eventName":"Forwarded - Mis-sort",
                   "eventDateTime":"2016-10-20T10:04:00+01:00","locationName":"Stafford DO"}]}}"#,
        );
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.description.as_deref(), Some("It's being redirected"));
        assert_eq!(update.location.as_deref(), Some("Stafford DO"));
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2017, 2, 20).unwrap())
        );
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2016-10-20T10:04:00+01:00")
        );
    }

    #[test]
    fn delivery_time_comes_from_the_signature() {
        let update = update_from(
            r#"{"mailPieces":{"summary":{"statusCategory":"DELIVERED"},
                 "signature":{"signatureDateTime":"2026-08-28T14:02:00+01:00"}}}"#,
        );
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-08-28T14:02:00+01:00"
        );
    }

    #[test]
    fn delivery_time_falls_back_to_the_delivery_event() {
        let update = update_from(
            r#"{"mailPieces":{"summary":{"statusCategory":"DELIVERED"},
                 "events":[{"eventCode":"EVNMI","eventDateTime":"2026-08-27T09:00:00Z"},
                           {"eventCode":"EVKSF","eventDateTime":"2026-08-28T14:02:00Z"}]}}"#,
        );
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-08-28T14:02:00+00:00"
        );
    }

    #[test]
    fn delivery_time_falls_back_to_last_event() {
        let update = update_from(
            r#"{"mailPieces":{"summary":{"statusCategory":"DELIVERED",
                 "lastEventDateTime":"2026-08-28T15:00:00Z"}}}"#,
        );
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-08-28T15:00:00+00:00"
        );
    }

    #[test]
    fn missing_summary_is_tolerated() {
        let update = update_from(r#"{"mailPieces":{}}"#);
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(update.description, None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> RoyalMail {
        RoyalMail::with_base(format!("{}/mailpieces/v2", server.uri())).unwrap()
    }

    #[tokio::test]
    async fn sends_the_ibm_and_terms_headers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/mailpieces/v2/TQ123GB/events"))
            .and(header("X-IBM-Client-Id", "test-id"))
            .and(header("X-IBM-Client-Secret", "test-secret"))
            // Royal Mail rejects every request without this header.
            .and(header("X-Accept-RMG-Terms", "yes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "mailPieces": {"summary": {"statusCategory": "IN TRANSIT",
                                           "statusDescription": "On its way"}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track("TQ123GB")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
    }

    #[tokio::test]
    async fn missing_terms_header_error_surfaces() {
        // What Royal Mail actually returns when the terms header is
        // absent, so the operator sees the real cause.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "httpCode": "400", "httpMessage": "Bad Request",
                "moreInformation": "E0004 Terms not accepted"
            })))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        assert!(err.to_string().contains("E0004"), "got: {err}");
    }

    #[tokio::test]
    async fn not_found_means_no_record_yet() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rate_limit_surfaces() {
        // The on-boarding plan allows 25 calls per 12 hours.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limit exceeded"))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        assert!(err.to_string().contains("429"), "got: {err}");
    }
}

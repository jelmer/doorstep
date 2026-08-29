//! USPS Tracking API v3.
//!
//! `GET https://apis.usps.com/tracking/v3/tracking/{number}?expand=DETAIL`
//! with an OAuth2 bearer token. USPS's token endpoint takes a JSON
//! body rather than a form, so this module handles its own tokens
//! rather than using [`super::oauth::TokenCache`].
//!
//! Two things to know. USPS documents booleans that come back as the
//! strings `"true"`/`"false"`, and its spec disagrees with its own
//! samples on several field types, so everything here is optional and
//! leniently typed. And v3 retires on 31 July 2027 in favour of the
//! incompatible batch-POST v3r2; this targets v3 deliberately, and
//! the move is a rewrite of this module rather than a tweak.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, Utc};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{Carrier, build_client, truncate};
use crate::config::{UspsConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://apis.usps.com/tracking/v3/tracking";
const TOKEN_URL: &str = "https://apis.usps.com/oauth2/v3/token";
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

pub struct Usps {
    client: Client,
    client_id: String,
    client_secret: String,
    token: Mutex<Option<(String, Instant)>>,
}

impl Usps {
    pub fn new(config: &UspsConfig) -> Result<Self> {
        Ok(Self {
            client: build_client("USPS")?,
            client_id: config.client_id.clone(),
            client_secret: read_secret(&config.client_secret_file)?,
            token: Mutex::new(None),
        })
    }

    async fn token(&self) -> Result<String> {
        let mut cached = self.token.lock().await;
        if let Some((value, expires_at)) = cached.as_ref()
            && Instant::now() < *expires_at
        {
            return Ok(value.clone());
        }

        let response = self
            .client
            .post(TOKEN_URL)
            .json(&TokenRequest {
                client_id: &self.client_id,
                client_secret: &self.client_secret,
                grant_type: "client_credentials",
                scope: "tracking",
            })
            .send()
            .await
            .with_context(|| format!("POST {TOKEN_URL}"))?;

        let status = response.status();
        let body = response.text().await.context("reading USPS token")?;
        if !status.is_success() {
            bail!(
                "USPS token request failed with {status}: {}",
                truncate(&body, 200)
            );
        }
        let parsed: TokenResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing USPS token: {}", truncate(&body, 200)))?;

        let lifetime = Duration::from_secs(parsed.lifetime()).saturating_sub(EXPIRY_MARGIN);
        *cached = Some((parsed.access_token.clone(), Instant::now() + lifetime));
        Ok(parsed.access_token)
    }
}

#[async_trait::async_trait]
impl Carrier for Usps {
    fn id(&self) -> &str {
        "usps"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let token = self.token().await?;
        let url = format!("{API_BASE}/{tracking_number}");
        let response = self
            .client
            .get(&url)
            .bearer_auth(&token)
            .query(&[("expand", "DETAIL")])
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;

        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        let body = response.text().await.context("reading USPS response")?;
        if !status.is_success() {
            bail!(
                "USPS tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing USPS response: {}", truncate(&body, 200)))?;
        Ok(Some(parsed.into()))
    }
}

#[derive(Serialize)]
struct TokenRequest<'a> {
    client_id: &'a str,
    client_secret: &'a str,
    grant_type: &'a str,
    scope: &'a str,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    /// USPS returns this as a string in some responses.
    #[serde(default)]
    expires_in: Option<serde_json::Value>,
}

impl TokenResponse {
    fn lifetime(&self) -> u64 {
        self.expires_in
            .as_ref()
            .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or(3600)
    }
}

#[derive(Deserialize)]
struct TrackResponse {
    status: Option<String>,
    #[serde(rename = "statusCategory")]
    status_category: Option<String>,
    #[serde(rename = "statusSummary")]
    status_summary: Option<String>,
    #[serde(rename = "expectedDeliveryTimeStamp")]
    expected_delivery_timestamp: Option<String>,
    #[serde(rename = "predictedDeliveryDate")]
    predicted_delivery_date: Option<String>,
    #[serde(rename = "trackingEvents", default)]
    tracking_events: Vec<TrackingEvent>,
}

#[derive(Deserialize)]
struct TrackingEvent {
    #[serde(rename = "eventTimestamp")]
    event_timestamp: Option<String>,
    #[serde(rename = "GMTTimestamp")]
    gmt_timestamp: Option<String>,
    #[serde(rename = "eventCity")]
    event_city: Option<String>,
}

impl From<TrackResponse> for StatusUpdate {
    fn from(response: TrackResponse) -> Self {
        // `statusCategory` is the coarse grouping; fall back to the
        // free-text `status` when it's absent. USPS's status
        // vocabulary is not in the spec (it defers to Publication 199),
        // so both are matched as text.
        let status = response
            .status_category
            .as_deref()
            .map(map_status)
            .filter(|s| *s != DeliveryStatus::Unknown)
            .or_else(|| response.status.as_deref().map(map_status))
            .unwrap_or(DeliveryStatus::Unknown);

        // No actual-delivery field: when delivered, the most recent
        // event is the delivery scan. Events come back reverse
        // chronological.
        let delivered_at = (status == DeliveryStatus::Delivered)
            .then(|| {
                response.tracking_events.first().and_then(|e| {
                    e.gmt_timestamp
                        .as_deref()
                        .or(e.event_timestamp.as_deref())
                        .and_then(parse_timestamp)
                })
            })
            .flatten();

        StatusUpdate {
            status,
            description: response.status_summary.clone().or(response.status.clone()),
            location: response
                .tracking_events
                .first()
                .and_then(|e| e.event_city.clone()),
            expected_arrival: response
                .expected_delivery_timestamp
                .as_deref()
                .and_then(parse_timestamp)
                .map(|dt| dt.date_naive())
                .or_else(|| {
                    response
                        .predicted_delivery_date
                        .as_deref()
                        .and_then(parse_date)
                }),
            delivered_at,
            source: "usps".to_string(),
        }
    }
}

fn map_status(raw: &str) -> DeliveryStatus {
    let t = raw.to_ascii_lowercase();
    // Ordering matters: "not delivered" contains "delivered".
    if t.contains("undeliverable") || t.contains("alert") || t.contains("no access") {
        DeliveryStatus::Problem
    } else if t.contains("return") {
        DeliveryStatus::Returned
    } else if t.contains("delivered") {
        DeliveryStatus::Delivered
    } else if t.contains("out for delivery") {
        DeliveryStatus::OutForDelivery
    } else if t.contains("in transit")
        || t.contains("accepted")
        || t.contains("in possession")
        || t.contains("arrived")
        || t.contains("departed")
    {
        DeliveryStatus::OnItsWay
    } else if t.contains("pre-shipment") || t.contains("label created") {
        DeliveryStatus::Scheduled
    } else {
        DeliveryStatus::Unknown
    }
}

fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update_from(json: &str) -> StatusUpdate {
        serde_json::from_str::<TrackResponse>(json).unwrap().into()
    }

    #[test]
    fn status_mapping() {
        assert_eq!(map_status("Delivered"), DeliveryStatus::Delivered);
        assert_eq!(
            map_status("Out for Delivery"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(map_status("In Transit"), DeliveryStatus::OnItsWay);
        assert_eq!(map_status("Accepted"), DeliveryStatus::OnItsWay);
        assert_eq!(map_status("Pre-Shipment"), DeliveryStatus::Scheduled);
        assert_eq!(map_status("Undeliverable"), DeliveryStatus::Problem);
        assert_eq!(map_status("mystery"), DeliveryStatus::Unknown);
    }

    #[test]
    fn parses_accepted_shipment() {
        let update = update_from(
            r#"{"trackingNumber":"XXXX","status":"USPS in possession of item",
                 "statusCategory":"Accepted",
                 "statusSummary":"USPS is now in possession of your item as of 7:31 am",
                 "destinationCity":"CEDAR RAPIDS","destinationState":"IA",
                 "trackingEvents":[{"eventType":"USPS in possession of item",
                   "eventTimestamp":"2023-08-02T07:31:00Z","eventCity":"RICHMOND",
                   "eventState":"VA","eventZIP":"23227","eventCode":"03",
                   "authorizedAgent":"false"}]}"#,
        );
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.location.as_deref(), Some("RICHMOND"));
        assert_eq!(update.delivered_at, None);
    }

    #[test]
    fn delivery_time_comes_from_the_latest_event() {
        let update = update_from(
            r#"{"status":"Delivered","statusCategory":"Delivered",
                 "trackingEvents":[
                   {"eventTimestamp":"2026-08-28T14:02:00Z","eventCity":"CAMBRIDGE"},
                   {"eventTimestamp":"2026-08-27T09:00:00Z","eventCity":"BOSTON"}]}"#,
        );
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-08-28T14:02:00+00:00"
        );
        assert_eq!(update.location.as_deref(), Some("CAMBRIDGE"));
    }

    #[test]
    fn falls_back_to_status_when_category_is_unrecognised() {
        let update =
            update_from(r#"{"status":"Out for Delivery","statusCategory":"Some New Bucket"}"#);
        assert_eq!(update.status, DeliveryStatus::OutForDelivery);
    }

    #[test]
    fn expected_arrival_from_timestamp_or_predicted_date() {
        let from_ts = update_from(
            r#"{"statusCategory":"In Transit",
                 "expectedDeliveryTimeStamp":"2026-09-01T18:00:00Z"}"#,
        );
        assert_eq!(
            from_ts.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 9, 1).unwrap())
        );

        let from_date =
            update_from(r#"{"statusCategory":"In Transit","predictedDeliveryDate":"2026-09-03"}"#);
        assert_eq!(
            from_date.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 9, 3).unwrap())
        );
    }

    #[test]
    fn token_lifetime_accepts_number_or_string() {
        let n: TokenResponse =
            serde_json::from_str(r#"{"access_token":"t","expires_in":7200}"#).unwrap();
        assert_eq!(n.lifetime(), 7200);
        let s: TokenResponse =
            serde_json::from_str(r#"{"access_token":"t","expires_in":"7200"}"#).unwrap();
        assert_eq!(s.lifetime(), 7200);
        let missing: TokenResponse = serde_json::from_str(r#"{"access_token":"t"}"#).unwrap();
        assert_eq!(missing.lifetime(), 3600);
    }

    #[test]
    fn empty_response_is_tolerated() {
        let update = update_from("{}");
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(update.delivered_at, None);
    }
}

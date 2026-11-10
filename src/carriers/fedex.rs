//! FedEx Track API.
//!
//! `POST https://apis.fedex.com/track/v1/trackingnumbers` with an
//! OAuth2 bearer token. Unlike UPS, FedEx wants the client credentials
//! in the token request's form body rather than as Basic auth, so this
//! module does its own token handling rather than using
//! [`super::oauth::TokenCache`].
//!
//! FedEx is the only carrier here with a real actual-delivery field:
//! `dateAndTimes[]` of type `ACTUAL_DELIVERY`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDate};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{Carrier, build_client, country_code, truncate};
use crate::config::{FedexConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_URL: &str = "https://apis.fedex.com/track/v1/trackingnumbers";
const TOKEN_URL: &str = "https://apis.fedex.com/oauth/token";
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

pub struct Fedex {
    client: Client,
    client_id: String,
    client_secret: String,
    token: Mutex<Option<(String, Instant)>>,
    api_url: String,
    token_url: String,
}

impl Fedex {
    pub fn new(config: &FedexConfig) -> Result<Self> {
        Ok(Self {
            client: build_client("FedEx")?,
            client_id: config.client_id.clone(),
            client_secret: read_secret(&config.client_secret_file)?,
            token: Mutex::new(None),
            api_url: API_URL.to_string(),
            token_url: TOKEN_URL.to_string(),
        })
    }

    #[cfg(test)]
    fn with_base(api_url: String, token_url: String) -> Result<Self> {
        Ok(Self {
            client: build_client("FedEx")?,
            client_id: "test-id".into(),
            client_secret: "test-secret".into(),
            token: Mutex::new(None),
            api_url,
            token_url,
        })
    }

    /// FedEx tokens live an hour; cache until just before expiry.
    /// Their token endpoint is throttled hard (3/s burst, 403 for ten
    /// minutes on violation), so refetching per parcel is not an
    /// option.
    async fn token(&self) -> Result<String> {
        let mut cached = self.token.lock().await;
        if let Some((value, expires_at)) = cached.as_ref()
            && Instant::now() < *expires_at
        {
            return Ok(value.clone());
        }

        let response = self
            .client
            .post(&self.token_url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
            ])
            .send()
            .await
            .with_context(|| format!("POST {}", self.token_url))?;

        let status = response.status();
        let body = response.text().await.context("reading FedEx token")?;
        if !status.is_success() {
            bail!(
                "FedEx token request failed with {status}: {}",
                truncate(&body, 200)
            );
        }
        let parsed: TokenResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing FedEx token: {}", truncate(&body, 200)))?;

        let lifetime =
            Duration::from_secs(parsed.expires_in.unwrap_or(3600)).saturating_sub(EXPIRY_MARGIN);
        *cached = Some((parsed.access_token.clone(), Instant::now() + lifetime));
        Ok(parsed.access_token)
    }
}

#[async_trait::async_trait]
impl Carrier for Fedex {
    fn id(&self) -> &str {
        "fedex"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let token = self.token().await?;
        let request = TrackRequest {
            include_detailed_scans: true,
            tracking_info: vec![TrackingInfo {
                tracking_number_info: TrackingNumberInfo { tracking_number },
            }],
        };

        let response = self
            .client
            .post(&self.api_url)
            .bearer_auth(&token)
            .header("X-locale", "en_US")
            .json(&request)
            .send()
            .await
            .with_context(|| format!("POST {}", self.api_url))?;

        let status = response.status();
        let body = response.text().await.context("reading FedEx response")?;
        if !status.is_success() {
            bail!(
                "FedEx tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing FedEx response: {}", truncate(&body, 200)))?;
        Ok(parsed
            .output
            .complete_track_results
            .into_iter()
            .flat_map(|r| r.track_results)
            .next()
            .and_then(|result| {
                // FedEx reports an unknown number as a result with an
                // error rather than a 404.
                result.error.is_none().then(|| result.into())
            }))
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Serialize)]
struct TrackRequest<'a> {
    #[serde(rename = "includeDetailedScans")]
    include_detailed_scans: bool,
    #[serde(rename = "trackingInfo")]
    tracking_info: Vec<TrackingInfo<'a>>,
}

#[derive(Serialize)]
struct TrackingInfo<'a> {
    #[serde(rename = "trackingNumberInfo")]
    tracking_number_info: TrackingNumberInfo<'a>,
}

#[derive(Serialize)]
struct TrackingNumberInfo<'a> {
    #[serde(rename = "trackingNumber")]
    tracking_number: &'a str,
}

#[derive(Deserialize)]
struct TrackResponse {
    output: Output,
}

#[derive(Deserialize)]
struct Output {
    #[serde(rename = "completeTrackResults", default)]
    complete_track_results: Vec<CompleteTrackResult>,
}

#[derive(Deserialize)]
struct CompleteTrackResult {
    #[serde(rename = "trackResults", default)]
    track_results: Vec<TrackResult>,
}

#[derive(Deserialize)]
struct TrackResult {
    #[serde(rename = "latestStatusDetail")]
    latest_status_detail: Option<StatusDetail>,
    #[serde(rename = "dateAndTimes", default)]
    date_and_times: Vec<DateAndTime>,
    #[serde(rename = "scanEvents", default)]
    scan_events: Vec<ScanEvent>,
    #[serde(rename = "estimatedDeliveryTimeWindow")]
    estimated_delivery_time_window: Option<TimeWindow>,
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct StatusDetail {
    #[serde(rename = "derivedCode")]
    derived_code: Option<String>,
    code: Option<String>,
    description: Option<String>,
    #[serde(rename = "statusByLocale")]
    status_by_locale: Option<String>,
}

#[derive(Deserialize)]
struct DateAndTime {
    #[serde(rename = "type")]
    type_: Option<String>,
    #[serde(rename = "dateTime")]
    date_time: Option<String>,
}

#[derive(Deserialize)]
struct ScanEvent {
    date: Option<String>,
    #[serde(rename = "scanLocation")]
    scan_location: Option<ScanLocation>,
}

#[derive(Deserialize)]
struct ScanLocation {
    city: Option<String>,
    #[serde(rename = "countryCode")]
    country_code: Option<String>,
}

/// `window` comes back as `{}` for delivered packages, so both bounds
/// have to be optional.
#[derive(Deserialize)]
struct TimeWindow {
    window: Option<Window>,
}

#[derive(Deserialize)]
struct Window {
    #[serde(default)]
    ends: Option<String>,
}

impl From<TrackResult> for StatusUpdate {
    fn from(result: TrackResult) -> Self {
        let detail = result.latest_status_detail.as_ref();
        let status = detail
            .and_then(|d| d.derived_code.as_deref().or(d.code.as_deref()))
            .map(map_status)
            .unwrap_or(DeliveryStatus::Unknown);

        let dated = |wanted: &str| {
            result
                .date_and_times
                .iter()
                .find(|d| d.type_.as_deref() == Some(wanted))
                .and_then(|d| d.date_time.as_deref())
                .and_then(parse_timestamp)
        };

        let scan_location = result
            .scan_events
            .first()
            .and_then(|e| e.scan_location.as_ref());
        StatusUpdate {
            status,
            description: detail
                .and_then(|d| d.description.clone().or_else(|| d.status_by_locale.clone())),
            location: scan_location.and_then(|l| l.city.clone()),
            country: scan_location.and_then(|l| country_code(l.country_code.as_deref())),
            expected_arrival: dated("ESTIMATED_DELIVERY")
                .map(|dt| dt.date_naive())
                .or_else(|| {
                    result
                        .estimated_delivery_time_window
                        .as_ref()
                        .and_then(|w| w.window.as_ref())
                        .and_then(|w| w.ends.as_deref())
                        .and_then(parse_timestamp)
                        .map(|dt| dt.date_naive())
                }),
            delivered_at: dated("ACTUAL_DELIVERY"),
            source: "fedex".to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            // scanEvents come newest-first.
            event_time: result
                .scan_events
                .first()
                .and_then(|e| e.date.as_deref())
                .and_then(parse_timestamp),
        }
    }
}

/// FedEx's documented status codes.
fn map_status(code: &str) -> DeliveryStatus {
    match code {
        "DL" => DeliveryStatus::Delivered,
        "OD" => DeliveryStatus::OutForDelivery,
        "IT" | "PU" => DeliveryStatus::OnItsWay,
        "OC" => DeliveryStatus::Scheduled,
        "SE" => DeliveryStatus::Problem,
        "CA" => DeliveryStatus::Returned,
        _ => DeliveryStatus::Unknown,
    }
}

fn parse_timestamp(raw: &str) -> Option<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt);
    }
    // Some entries carry a bare date.
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|naive| naive.and_utc().fixed_offset())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_from(json: &str) -> Option<StatusUpdate> {
        let parsed: TrackResponse = serde_json::from_str(json).unwrap();
        parsed
            .output
            .complete_track_results
            .into_iter()
            .flat_map(|r| r.track_results)
            .next()
            .and_then(|r| r.error.is_none().then(|| r.into()))
    }

    #[test]
    fn status_code_mapping() {
        assert_eq!(map_status("DL"), DeliveryStatus::Delivered);
        assert_eq!(map_status("OD"), DeliveryStatus::OutForDelivery);
        assert_eq!(map_status("IT"), DeliveryStatus::OnItsWay);
        assert_eq!(map_status("OC"), DeliveryStatus::Scheduled);
        assert_eq!(map_status("SE"), DeliveryStatus::Problem);
        assert_eq!(map_status("ZZ"), DeliveryStatus::Unknown);
    }

    #[test]
    fn parses_delivered_result() {
        let update = result_from(
            r#"{"transactionId":"abc-123","output":{"completeTrackResults":[{
                 "trackingNumber":"123456789012","trackResults":[{
                  "latestStatusDetail":{"code":"DL","derivedCode":"DL",
                    "statusByLocale":"Delivered","description":"Delivered"},
                  "dateAndTimes":[{"type":"ACTUAL_DELIVERY","dateTime":"2023-06-27T11:34:00+00:00"}],
                  "scanEvents":[{"date":"2023-06-27T11:34:00+00:00","eventType":"DL",
                    "scanLocation":{"city":"OAKLAND","stateOrProvinceCode":"CA","countryCode":"US"}}],
                  "estimatedDeliveryTimeWindow":{"window":{}}}]}]}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(update.location.as_deref(), Some("OAKLAND"));
        assert_eq!(update.country.as_deref(), Some("US"));
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2023-06-27T11:34:00+00:00"
        );
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2023-06-27T11:34:00+00:00")
        );
        // The empty window must not produce a bogus expected arrival.
        assert_eq!(update.expected_arrival, None);
    }

    #[test]
    fn estimated_delivery_becomes_expected_arrival() {
        let update = result_from(
            r#"{"output":{"completeTrackResults":[{"trackResults":[{
                 "latestStatusDetail":{"derivedCode":"IT"},
                 "dateAndTimes":[{"type":"ESTIMATED_DELIVERY","dateTime":"2026-09-02T18:00:00+00:00"}]}]}]}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 9, 2).unwrap())
        );
        assert_eq!(update.delivered_at, None);
    }

    #[test]
    fn a_result_carrying_an_error_is_not_a_status() {
        assert!(
            result_from(
                r#"{"output":{"completeTrackResults":[{"trackResults":[{
                     "error":{"code":"TRACKING.TRACKINGNUMBER.NOTFOUND",
                       "message":"Tracking number cannot be found"}}]}]}}"#
            )
            .is_none()
        );
    }

    #[test]
    fn empty_results_are_handled() {
        assert!(result_from(r#"{"output":{"completeTrackResults":[]}}"#).is_none());
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Fedex {
        Fedex::with_base(
            format!("{}/track/v1/trackingnumbers", server.uri()),
            format!("{}/oauth/token", server.uri()),
        )
        .unwrap()
    }

    async fn mount_token(server: &MockServer, expect: u64) {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            // FedEx wants credentials in the form body, unlike UPS.
            .and(body_string_contains("client_id=test-id"))
            .and(body_string_contains("client_secret=test-secret"))
            .and(body_string_contains("grant_type=client_credentials"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok-abc", "token_type": "bearer", "expires_in": 3600
            })))
            .expect(expect)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn fetches_a_token_then_tracks() {
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("POST"))
            .and(path("/track/v1/trackingnumbers"))
            .and(header("authorization", "Bearer tok-abc"))
            .and(header("X-locale", "en_US"))
            .and(body_string_contains("includeDetailedScans"))
            .and(body_string_contains("123456789012"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": {"completeTrackResults": [{"trackResults": [{
                    "latestStatusDetail": {"derivedCode": "DL", "description": "Delivered"},
                    "dateAndTimes": [{"type": "ACTUAL_DELIVERY",
                                      "dateTime": "2026-08-28T14:02:00+00:00"}]
                }]}]}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track("123456789012")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-08-28T14:02:00+00:00"
        );
    }

    #[tokio::test]
    async fn token_is_cached_across_lookups() {
        // FedEx throttle their token endpoint hard (403 for ten
        // minutes on violation), so a token must be reused.
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("POST"))
            .and(path("/track/v1/trackingnumbers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": {"completeTrackResults": [{"trackResults": [{
                    "latestStatusDetail": {"derivedCode": "IT"}}]}]}
            })))
            .expect(3)
            .mount(&server)
            .await;

        let client = client(&server).await;
        for _ in 0..3 {
            client.track("123456789012").await.unwrap();
        }
        // The token mock asserts exactly one call on drop.
    }

    #[tokio::test]
    async fn token_failure_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(401).set_body_string("bad credentials"))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        assert!(
            err.to_string().contains("token request failed"),
            "got: {err}"
        );
        assert!(err.to_string().contains("401"), "got: {err}");
    }

    #[tokio::test]
    async fn a_not_found_result_is_no_record_not_an_error() {
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("POST"))
            .and(path("/track/v1/trackingnumbers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": {"completeTrackResults": [{"trackResults": [{
                    "error": {"code": "TRACKING.TRACKINGNUMBER.NOTFOUND",
                              "message": "Tracking number cannot be found"}}]}]}
            })))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn tracking_error_status_is_reported() {
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("POST"))
            .and(path("/track/v1/trackingnumbers"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.is_err());
    }
}

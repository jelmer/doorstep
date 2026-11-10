//! UPS Tracking API.
//!
//! `GET https://onlinetools.ups.com/api/track/v1/details/{number}`,
//! with an OAuth2 client-credentials bearer token from
//! `/security/v1/oauth/token` (note: outside the `/api` prefix).
//! The `transId` and `transactionSrc` headers are both required.
//!
//! UPS publish no rate limits.

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use super::oauth::TokenCache;
use super::{Carrier, build_client, country_code, truncate};
use crate::config::{UpsConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://onlinetools.ups.com/api/track/v1/details";
const TOKEN_URL: &str = "https://onlinetools.ups.com/security/v1/oauth/token";

pub struct Ups {
    client: Client,
    tokens: TokenCache,
    api_base: String,
}

impl Ups {
    pub fn new(config: &UpsConfig) -> Result<Self> {
        Ok(Self {
            client: build_client("UPS")?,
            tokens: TokenCache::new(
                TOKEN_URL.to_string(),
                config.client_id.clone(),
                read_secret(&config.client_secret_file)?,
            ),
            api_base: API_BASE.to_string(),
        })
    }

    #[cfg(test)]
    fn with_base(api_base: String, token_url: String) -> Result<Self> {
        Ok(Self {
            client: build_client("UPS")?,
            tokens: TokenCache::new(token_url, "test-id".into(), "test-secret".into()),
            api_base,
        })
    }
}

#[async_trait::async_trait]
impl Carrier for Ups {
    fn id(&self) -> &str {
        "ups"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let token = self.tokens.token(&self.client).await?;
        let url = format!("{}/{tracking_number}", self.api_base);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&token)
            // Both required by the spec. `transId` is a per-request
            // correlation id; the tracking number serves, since we
            // issue one request per parcel per round.
            .header("transId", tracking_number)
            .header("transactionSrc", "doorstep")
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;

        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        let body = response.text().await.context("reading UPS response")?;
        if !status.is_success() {
            bail!(
                "UPS tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing UPS response: {}", truncate(&body, 200)))?;
        Ok(parsed
            .track_response
            .shipment
            .into_iter()
            .flat_map(|s| s.package)
            .next()
            .map(Into::into))
    }
}

#[derive(Deserialize)]
struct TrackResponse {
    #[serde(rename = "trackResponse")]
    track_response: Inner,
}

#[derive(Deserialize)]
struct Inner {
    #[serde(default)]
    shipment: Vec<Shipment>,
}

#[derive(Deserialize)]
struct Shipment {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    #[serde(rename = "currentStatus")]
    current_status: Option<Status>,
    #[serde(rename = "deliveryDate", default)]
    delivery_date: Vec<DeliveryDate>,
    #[serde(default)]
    activity: Vec<Activity>,
}

/// UPS's Status object. `code` and `statusCode` are distinct fields;
/// `statusCode` is the one with the documented delivery values.
#[derive(Deserialize)]
struct Status {
    #[serde(rename = "type")]
    type_: Option<String>,
    description: Option<String>,
    #[serde(rename = "simplifiedTextDescription")]
    simplified_text_description: Option<String>,
}

#[derive(Deserialize)]
struct DeliveryDate {
    #[serde(rename = "type")]
    type_: Option<String>,
    date: Option<String>,
}

#[derive(Deserialize)]
struct Activity {
    date: Option<String>,
    time: Option<String>,
    location: Option<Location>,
}

#[derive(Deserialize)]
struct Location {
    address: Option<Address>,
}

#[derive(Deserialize)]
struct Address {
    city: Option<String>,
    #[serde(rename = "countryCode")]
    country_code: Option<String>,
}

impl From<Package> for StatusUpdate {
    fn from(package: Package) -> Self {
        let status_obj = package.current_status.as_ref();
        let status = status_obj
            .map(|s| {
                map_status(
                    s.type_.as_deref(),
                    s.simplified_text_description
                        .as_deref()
                        .or(s.description.as_deref()),
                )
            })
            .unwrap_or(DeliveryStatus::Unknown);

        // `deliveryDate` type DEL is the actual delivery; SDD and RDD
        // are scheduled and rescheduled estimates.
        let dated = |wanted: &str| {
            package
                .delivery_date
                .iter()
                .find(|d| d.type_.as_deref() == Some(wanted))
                .and_then(|d| d.date.as_deref())
                .and_then(parse_date)
        };

        let delivered_at = dated("DEL").map(|date| {
            // `deliveryDate` carries no time. Take it from the
            // activity recorded on the same date, so we don't stamp a
            // delivery with an unrelated scan's time.
            let time = package
                .activity
                .iter()
                .find(|a| a.date.as_deref().and_then(parse_date) == Some(date))
                .and_then(|a| a.time.as_deref())
                .and_then(parse_time)
                .unwrap_or_default();
            date.and_time(time).and_utc().fixed_offset()
        });

        let address = package
            .activity
            .first()
            .and_then(|a| a.location.as_ref())
            .and_then(|l| l.address.as_ref());
        StatusUpdate {
            status,
            description: status_obj.and_then(|s| {
                s.description
                    .clone()
                    .or_else(|| s.simplified_text_description.clone())
            }),
            location: address.and_then(|a| a.city.clone()),
            country: address.and_then(|a| country_code(a.country_code.as_deref())),
            expected_arrival: dated("RDD").or_else(|| dated("SDD")),
            delivered_at,
            source: "ups".to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            // TODO: activity times are local with no offset, too
            // unreliable to order against mails. The API's gmtDate /
            // gmtTime fields would do, once confirmed against a real
            // response.
            event_time: None,
        }
    }
}

/// UPS's `type` is a single letter: `D` delivered, `I` in transit,
/// `X` exception, `P` pickup, `M` manifest-only (label created).
/// The letters are third-party documented rather than in the spec, so
/// fall back to the text description when the letter is unfamiliar.
fn map_status(type_: Option<&str>, description: Option<&str>) -> DeliveryStatus {
    match type_ {
        Some("D") => return DeliveryStatus::Delivered,
        Some("X") => return DeliveryStatus::Problem,
        Some("M") => return DeliveryStatus::Scheduled,
        Some("P") | Some("I") => {}
        _ => {}
    }
    let text = description.unwrap_or_default().to_ascii_lowercase();
    if text.contains("out for delivery") {
        DeliveryStatus::OutForDelivery
    } else if text.contains("delivered") {
        DeliveryStatus::Delivered
    } else if text.contains("returned") {
        DeliveryStatus::Returned
    } else if text.contains("label created") || text.contains("order processed") {
        DeliveryStatus::Scheduled
    } else if type_ == Some("I") || type_ == Some("P") || text.contains("transit") {
        DeliveryStatus::OnItsWay
    } else {
        DeliveryStatus::Unknown
    }
}

/// UPS dates are `YYYYMMDD`.
fn parse_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y%m%d").ok()
}

/// UPS times are `HHMMSS`.
fn parse_time(raw: &str) -> Option<chrono::NaiveTime> {
    chrono::NaiveTime::parse_from_str(raw, "%H%M%S").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update_from(json: &str) -> StatusUpdate {
        let parsed: TrackResponse = serde_json::from_str(json).unwrap();
        parsed
            .track_response
            .shipment
            .into_iter()
            .flat_map(|s| s.package)
            .next()
            .unwrap()
            .into()
    }

    #[test]
    fn status_letter_mapping() {
        assert_eq!(map_status(Some("D"), None), DeliveryStatus::Delivered);
        assert_eq!(map_status(Some("X"), None), DeliveryStatus::Problem);
        assert_eq!(map_status(Some("M"), None), DeliveryStatus::Scheduled);
        assert_eq!(
            map_status(Some("I"), Some("In transit")),
            DeliveryStatus::OnItsWay
        );
    }

    #[test]
    fn falls_back_to_description_for_unknown_letters() {
        assert_eq!(
            map_status(Some("Z"), Some("Out For Delivery Today")),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(
            map_status(None, Some("Delivered")),
            DeliveryStatus::Delivered
        );
        assert_eq!(map_status(None, Some("mystery")), DeliveryStatus::Unknown);
    }

    #[test]
    fn parses_delivered_package() {
        let update = update_from(
            r#"{"trackResponse":{"shipment":[{"package":[{
                 "trackingNumber":"1Z023E2X0214323462",
                 "currentStatus":{"code":"SR","statusCode":"003","type":"D",
                   "description":"Delivered","simplifiedTextDescription":"Delivered"},
                 "deliveryDate":[{"type":"SDD","date":"20210210"},{"type":"DEL","date":"20210211"}],
                 "activity":[{"date":"20210211","time":"071356",
                   "location":{"address":{"city":"Wayne","stateProvince":"NJ","countryCode":"US"}}}]}]}]}}"#,
        );
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(update.location.as_deref(), Some("Wayne"));
        assert_eq!(update.country.as_deref(), Some("US"));
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2021-02-11T07:13:56+00:00"
        );
    }

    #[test]
    fn scheduled_delivery_becomes_expected_arrival() {
        let update = update_from(
            r#"{"trackResponse":{"shipment":[{"package":[{
                 "currentStatus":{"type":"I","description":"In transit"},
                 "deliveryDate":[{"type":"SDD","date":"20260901"}]}]}]}}"#,
        );
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 9, 1).unwrap())
        );
        assert_eq!(update.delivered_at, None);
        assert_eq!(update.event_time, None);
    }

    #[test]
    fn rescheduled_date_wins_over_scheduled() {
        let update = update_from(
            r#"{"trackResponse":{"shipment":[{"package":[{
                 "currentStatus":{"type":"I"},
                 "deliveryDate":[{"type":"SDD","date":"20260901"},{"type":"RDD","date":"20260903"}]}]}]}}"#,
        );
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 9, 3).unwrap())
        );
    }

    #[test]
    fn date_and_time_formats() {
        assert_eq!(
            parse_date("20210211"),
            Some(NaiveDate::from_ymd_opt(2021, 2, 11).unwrap())
        );
        assert_eq!(parse_date("2021-02-11"), None);
        assert!(parse_time("071356").is_some());
    }

    #[test]
    fn empty_shipment_list_is_handled() {
        let parsed: TrackResponse =
            serde_json::from_str(r#"{"trackResponse":{"shipment":[]}}"#).unwrap();
        assert!(
            parsed
                .track_response
                .shipment
                .into_iter()
                .flat_map(|s| s.package)
                .next()
                .is_none()
        );
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Ups {
        Ups::with_base(
            format!("{}/api/track/v1/details", server.uri()),
            format!("{}/security/v1/oauth/token", server.uri()),
        )
        .unwrap()
    }

    async fn mount_token(server: &MockServer, expect: u64) {
        Mock::given(method("POST"))
            .and(path("/security/v1/oauth/token"))
            // UPS wants Basic auth, not credentials in the body.
            .and(header_exists("authorization"))
            .and(body_string_contains("grant_type=client_credentials"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok-xyz", "token_type": "Bearer", "expires_in": "3600"
            })))
            .expect(expect)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn sends_required_transaction_headers() {
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("GET"))
            .and(path("/api/track/v1/details/1Z023E2X0214323462"))
            .and(header("authorization", "Bearer tok-xyz"))
            // Both are required: the spec rejects requests without them.
            .and(header("transId", "1Z023E2X0214323462"))
            .and(header("transactionSrc", "doorstep"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "trackResponse": {"shipment": [{"package": [{
                    "currentStatus": {"type": "I", "description": "In transit"}}]}]}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track("1Z023E2X0214323462")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
    }

    #[tokio::test]
    async fn string_expires_in_is_accepted_and_token_cached() {
        // UPS returns expires_in as a string.
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "trackResponse": {"shipment": [{"package": [{
                    "currentStatus": {"type": "D"}}]}]}
            })))
            .expect(2)
            .mount(&server)
            .await;

        let client = client(&server).await;
        client.track("1Z1").await.unwrap();
        client.track("1Z2").await.unwrap();
    }

    #[tokio::test]
    async fn not_found_means_no_record_yet() {
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn error_status_is_reported() {
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        assert!(err.to_string().contains("503"), "got: {err}");
    }

    #[tokio::test]
    async fn empty_package_list_means_no_record() {
        let server = MockServer::start().await;
        mount_token(&server, 1).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "trackResponse": {"shipment": []}
            })))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.unwrap().is_none());
    }
}

//! 17track Tracking API v2.2.
//!
//! 17track is a tracking aggregator covering 2000+ carriers behind one
//! API. A tracking number has to be registered once (1 quota per new
//! number, free for numbers 17track already knows); after that,
//! `gettrackinfo` returns the latest status for up to 40 numbers per
//! call.
//!
//! Error codes come as `body.code` with a `0` meaning success; the
//! negative codes we handle are documented at
//! <https://api.17track.net/en/doc>. An unknown code is returned as a
//! generic transport failure so the round can continue with the next
//! aggregator.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

use super::super::aggregator::{Aggregator, AggregatorOutcome, AggregatorQuery};
use super::super::{build_client, truncate};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://api.17track.net/track/v2.2";
/// Maximum numbers per `gettrackinfo` batch. 17track documents 40 and
/// returns a per-entry error when exceeded.
const BATCH_SIZE: usize = 40;

/// "Already registered" is not an error for us: the number is one
/// 17track has seen before and we can poll it for free.
const ALREADY_REGISTERED: i64 = -18019901;
/// Auth-class failures: key invalid, not authorised, IP not allowed.
/// Returned as `anyhow::Error`s so the round skips this aggregator.
const AUTH_CODES: &[i64] = &[-18010001, -18010002, -18010005];
/// 17track accepted the number but has no data from the carrier yet.
const PENDING_CODE: i64 = -18019909;

pub struct Track17 {
    client: Client,
    api_base: String,
    key: String,
}

impl Track17 {
    pub fn new(key: String) -> Result<Self> {
        Ok(Self {
            client: build_client("17track")?,
            api_base: API_BASE.to_string(),
            key,
        })
    }

    #[cfg(test)]
    fn with_base(key: String, api_base: String) -> Result<Self> {
        Ok(Self {
            client: build_client("17track")?,
            api_base,
            key,
        })
    }

    /// POST to one 17track endpoint, treating a top-level `code` other
    /// than `0` as an aggregator-wide failure.
    async fn post(&self, endpoint: &str, payload: Value) -> Result<Value> {
        let url = format!("{}/{endpoint}", self.api_base);
        let response = self
            .client
            .post(&url)
            .header("17token", &self.key)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;

        let status = response.status();
        let body = response.text().await.context("reading 17track response")?;
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            bail!("17track rejected the API key (HTTP {status})");
        }
        if !status.is_success() {
            bail!(
                "17track {endpoint} failed with {status}: {}",
                truncate(&body, 200)
            );
        }
        let value: Value = serde_json::from_str(&body)
            .with_context(|| format!("parsing 17track response: {}", truncate(&body, 200)))?;
        let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
        if code != 0 {
            if AUTH_CODES.contains(&code) {
                bail!("17track rejected the key (code {code})");
            }
            bail!("17track {endpoint} returned code {code}");
        }
        Ok(value.get("data").cloned().unwrap_or(Value::Null))
    }

    /// Register numbers with 17track. New numbers cost 1 quota each;
    /// numbers 17track has already seen are accepted for free. A
    /// rejection other than "already registered" is logged and the
    /// number is left out of the follow-up `gettrackinfo` call.
    async fn register(&self, queries: &[AggregatorQuery<'_>]) -> Result<Vec<String>> {
        let payload: Vec<Value> = queries
            .iter()
            .map(|q| {
                let mut entry = serde_json::Map::new();
                entry.insert("number".into(), Value::String(q.tracking_number.into()));
                if let Some(code) = carrier_code(q.carrier_hint) {
                    entry.insert("carrier".into(), Value::from(code));
                }
                Value::Object(entry)
            })
            .collect();

        let data = self.post("register", Value::Array(payload)).await?;
        let mut accepted: Vec<String> = Vec::new();
        if let Some(items) = data.get("accepted").and_then(Value::as_array) {
            for item in items {
                if let Some(num) = item.get("number").and_then(Value::as_str) {
                    accepted.push(num.into());
                }
            }
        }
        // Numbers 17track already tracks come back as "rejected" with
        // code -18019901 -- not a real rejection, so add them to the
        // follow-up call.
        if let Some(items) = data.get("rejected").and_then(Value::as_array) {
            for item in items {
                let Some(num) = item.get("number").and_then(Value::as_str) else {
                    continue;
                };
                let code = item
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if code == ALREADY_REGISTERED {
                    accepted.push(num.into());
                }
                // Any other rejection is per-number; omit from the
                // batch rather than failing the whole round.
            }
        }
        Ok(accepted)
    }

    async fn gettrackinfo(&self, numbers: &[String]) -> Result<HashMap<String, AggregatorOutcome>> {
        if numbers.is_empty() {
            return Ok(HashMap::new());
        }
        let payload: Vec<Value> = numbers
            .iter()
            .map(|n| {
                let mut entry = serde_json::Map::new();
                entry.insert("number".into(), Value::String(n.into()));
                Value::Object(entry)
            })
            .collect();
        let data = self.post("gettrackinfo", Value::Array(payload)).await?;
        let mut out = HashMap::new();
        if let Some(items) = data.get("accepted").and_then(Value::as_array) {
            for item in items {
                let Some(num) = item.get("number").and_then(Value::as_str) else {
                    continue;
                };
                match parse_entry(item) {
                    Ok(outcome) => {
                        out.insert(num.to_string(), outcome);
                    }
                    Err(_) => {
                        // A bad entry omits the parcel from the batch
                        // rather than failing the whole round. The
                        // next round will retry.
                    }
                }
            }
        }
        if let Some(items) = data.get("rejected").and_then(Value::as_array) {
            for item in items {
                let Some(num) = item.get("number").and_then(Value::as_str) else {
                    continue;
                };
                let code = item
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if code == PENDING_CODE {
                    out.insert(num.to_string(), AggregatorOutcome::Pending);
                }
                // Other rejections stay out of the map so the poller
                // does not treat them as "we have data".
            }
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl Aggregator for Track17 {
    fn id(&self) -> &str {
        "17track"
    }

    fn batch_size(&self) -> usize {
        BATCH_SIZE
    }

    async fn fetch_many<'a>(
        &self,
        queries: &[AggregatorQuery<'a>],
    ) -> Result<HashMap<String, AggregatorOutcome>> {
        if queries.is_empty() {
            return Ok(HashMap::new());
        }
        let registered = self.register(queries).await?;
        self.gettrackinfo(&registered).await
    }
}

/// 17track uses numeric carrier codes. Mapping common ones here lets
/// `register` nudge the detector toward the right carrier instead of
/// relying on auto-detection, which can be wrong for short or shared
/// number formats. An unknown id returns None and 17track picks.
///
/// Codes are the `key` field of 17track's published carrier list,
/// <https://res.17track.net/asset/carrier/info/apicarrier.all.json>.
///
/// Plain `dhl` is left to auto-detection: it covers both DHL Express
/// waybills and DHL Paket numbers, which 17track lists as separate
/// carriers. PostNord is likewise split per country.
fn carrier_code(carrier_id: Option<&str>) -> Option<i64> {
    match carrier_id? {
        "dhl-paket" => Some(7041),
        "dpd" => Some(100010),
        "fedex" => Some(100003),
        "ups" => Some(100002),
        "usps" => Some(21051),
        "royal-mail" => Some(11031),
        "parcelforce" => Some(11033),
        "postnl" => Some(14041),
        "evri" | "hermes" => Some(100331),
        "yodel" => Some(100017),
        "gls" => Some(100005),
        "laposte" | "colissimo" => Some(6051),
        "inpost" => Some(100462),
        _ => None,
    }
}

#[derive(Deserialize, Default)]
struct LatestStatus {
    status: Option<String>,
}

#[derive(Deserialize, Default)]
struct LatestEvent {
    description: Option<String>,
    location: Option<String>,
    time_iso: Option<String>,
    time_utc: Option<String>,
}

#[derive(Deserialize, Default)]
struct TimeMetrics {
    estimated_delivery_date: Option<EstimatedDeliveryDate>,
}

#[derive(Deserialize, Default)]
struct EstimatedDeliveryDate {
    from: Option<String>,
    to: Option<String>,
}

#[derive(Deserialize, Default)]
struct TrackInfo {
    #[serde(default)]
    latest_status: LatestStatus,
    #[serde(default)]
    latest_event: LatestEvent,
    #[serde(default)]
    time_metrics: TimeMetrics,
}

fn parse_entry(item: &Value) -> Result<AggregatorOutcome> {
    let Some(info_value) = item.get("track_info") else {
        return Ok(AggregatorOutcome::Pending);
    };
    if info_value.is_null() {
        return Ok(AggregatorOutcome::Pending);
    }
    let info: TrackInfo =
        serde_json::from_value(info_value.clone()).context("parsing 17track track_info")?;
    let status = map_status(info.latest_status.status.as_deref().unwrap_or(""));
    let timestamp = info
        .latest_event
        .time_iso
        .as_deref()
        .or(info.latest_event.time_utc.as_deref())
        .and_then(parse_iso);
    let delivered_at = if status == DeliveryStatus::Delivered {
        timestamp
    } else {
        None
    };
    let expected_arrival = info
        .time_metrics
        .estimated_delivery_date
        .as_ref()
        .and_then(|d| d.to.as_deref().or(d.from.as_deref()))
        .and_then(parse_iso)
        .map(|dt| dt.date_naive());
    Ok(AggregatorOutcome::Data(StatusUpdate {
        status,
        description: info.latest_event.description.clone(),
        location: info.latest_event.location.clone(),
        expected_arrival,
        delivered_at,
        source: "17track".into(),
        event_time: timestamp,
        ..Default::default()
    }))
}

/// 17track's status vocabulary. Unknown codes map to Unknown so the
/// merge layer leaves the record's existing status alone.
fn map_status(code: &str) -> DeliveryStatus {
    match code {
        "InfoReceived" => DeliveryStatus::Scheduled,
        "InTransit" => DeliveryStatus::OnItsWay,
        "OutForDelivery" => DeliveryStatus::OutForDelivery,
        "AvailableForPickup" => DeliveryStatus::OutForDelivery,
        "Delivered" => DeliveryStatus::Delivered,
        "DeliveryFailure" | "Exception" => DeliveryStatus::Problem,
        _ => DeliveryStatus::Unknown,
    }
}

fn parse_iso(raw: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping() {
        assert_eq!(map_status("InfoReceived"), DeliveryStatus::Scheduled);
        assert_eq!(map_status("InTransit"), DeliveryStatus::OnItsWay);
        assert_eq!(map_status("OutForDelivery"), DeliveryStatus::OutForDelivery);
        assert_eq!(
            map_status("AvailableForPickup"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(map_status("Delivered"), DeliveryStatus::Delivered);
        assert_eq!(map_status("DeliveryFailure"), DeliveryStatus::Problem);
        assert_eq!(map_status("Exception"), DeliveryStatus::Problem);
        assert_eq!(map_status("NotFound"), DeliveryStatus::Unknown);
        assert_eq!(map_status(""), DeliveryStatus::Unknown);
    }

    #[test]
    fn carrier_codes() {
        let codes: Vec<(&str, Option<i64>)> = [
            "dhl",
            "dhl-paket",
            "dpd",
            "fedex",
            "ups",
            "usps",
            "royal-mail",
            "parcelforce",
            "postnl",
            "postnord",
            "evri",
            "yodel",
            "gls",
            "laposte",
            "colissimo",
            "inpost",
        ]
        .into_iter()
        .map(|id| (id, carrier_code(Some(id))))
        .collect();
        assert_eq!(
            codes,
            vec![
                ("dhl", None),
                ("dhl-paket", Some(7041)),
                ("dpd", Some(100010)),
                ("fedex", Some(100003)),
                ("ups", Some(100002)),
                ("usps", Some(21051)),
                ("royal-mail", Some(11031)),
                ("parcelforce", Some(11033)),
                ("postnl", Some(14041)),
                ("postnord", None),
                ("evri", Some(100331)),
                ("yodel", Some(100017)),
                ("gls", Some(100005)),
                ("laposte", Some(6051)),
                ("colissimo", Some(6051)),
                ("inpost", Some(100462)),
            ]
        );
    }

    #[test]
    fn hermes_gets_the_evri_code() {
        assert_eq!(carrier_code(Some("hermes")), carrier_code(Some("evri")));
    }

    #[test]
    fn unknown_carrier_has_no_code() {
        assert_eq!(carrier_code(Some("moon-post")), None);
        assert_eq!(carrier_code(None), None);
    }

    #[test]
    fn parses_a_delivered_entry() {
        let value: Value = serde_json::from_str(
            r#"{
                "number": "T123",
                "track_info": {
                    "latest_status": {"status": "Delivered"},
                    "latest_event": {
                        "description": "Signed for",
                        "location": "Cambridge",
                        "time_iso": "2026-11-05T10:12:00+00:00"
                    }
                }
            }"#,
        )
        .unwrap();
        let outcome = parse_entry(&value).unwrap();
        let AggregatorOutcome::Data(update) = outcome else {
            panic!("expected Data, got {outcome:?}");
        };
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(update.description.as_deref(), Some("Signed for"));
        assert_eq!(update.location.as_deref(), Some("Cambridge"));
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-11-05T10:12:00+00:00"
        );
        assert_eq!(update.source, "17track");
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-11-05T10:12:00+00:00")
        );
    }

    #[test]
    fn parses_an_in_transit_entry_with_an_eta() {
        let value: Value = serde_json::from_str(
            r#"{
                "number": "T123",
                "track_info": {
                    "latest_status": {"status": "InTransit"},
                    "latest_event": {"description": "At depot", "location": "Milton Keynes"},
                    "time_metrics": {"estimated_delivery_date": {"to": "2026-11-20T18:00:00Z"}}
                }
            }"#,
        )
        .unwrap();
        let AggregatorOutcome::Data(update) = parse_entry(&value).unwrap() else {
            panic!("expected Data");
        };
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.expected_arrival,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 20)
        );
    }

    #[test]
    fn the_eta_date_is_the_one_in_its_own_offset() {
        let value: Value = serde_json::from_str(
            r#"{
                "number": "T123",
                "track_info": {
                    "latest_status": {"status": "InTransit"},
                    "latest_event": {"description": "At depot"},
                    "time_metrics": {"estimated_delivery_date": {"to": "2026-11-06T00:30:00+01:00"}}
                }
            }"#,
        )
        .unwrap();
        let AggregatorOutcome::Data(update) = parse_entry(&value).unwrap() else {
            panic!("expected Data");
        };
        assert_eq!(
            update.expected_arrival,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 6)
        );
    }

    #[test]
    fn missing_track_info_is_pending() {
        let value: Value = serde_json::from_str(r#"{"number": "T123"}"#).unwrap();
        matches!(parse_entry(&value).unwrap(), AggregatorOutcome::Pending);
    }

    #[test]
    fn null_track_info_is_pending() {
        let value: Value =
            serde_json::from_str(r#"{"number": "T123", "track_info": null}"#).unwrap();
        matches!(parse_entry(&value).unwrap(), AggregatorOutcome::Pending);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> Track17 {
        Track17::with_base("secret-key".into(), server.uri()).unwrap()
    }

    #[tokio::test]
    async fn register_then_gettrackinfo_returns_data() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/register"))
            .and(header("17token", "secret-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {"accepted": [{"number": "T123"}], "rejected": []}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/gettrackinfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {"accepted": [{
                    "number": "T123",
                    "track_info": {
                        "latest_status": {"status": "Delivered"},
                        "latest_event": {"time_iso": "2026-11-05T10:00:00Z"}
                    }
                }], "rejected": []}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let queries = [AggregatorQuery {
            tracking_number: "T123",
            carrier_hint: Some("royal-mail"),
            postcode: None,
        }];
        let out = client(&server).await.fetch_many(&queries).await.unwrap();
        let AggregatorOutcome::Data(update) = out.get("T123").unwrap() else {
            panic!("expected Data");
        };
        assert_eq!(update.status, DeliveryStatus::Delivered);
    }

    #[tokio::test]
    async fn already_registered_numbers_are_still_queried() {
        // -18019901 is "already registered": free, and the number
        // should still be included in the follow-up call.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "accepted": [],
                    "rejected": [{"number": "T123", "error": {"code": -18019901}}]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/gettrackinfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {"accepted": [{
                    "number": "T123",
                    "track_info": {"latest_status": {"status": "InTransit"}, "latest_event": {}}
                }], "rejected": []}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let queries = [AggregatorQuery {
            tracking_number: "T123",
            carrier_hint: None,
            postcode: None,
        }];
        let out = client(&server).await.fetch_many(&queries).await.unwrap();
        assert!(out.contains_key("T123"));
    }

    #[tokio::test]
    async fn pending_code_yields_a_pending_outcome() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {"accepted": [{"number": "T123"}], "rejected": []}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/gettrackinfo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {"accepted": [],
                         "rejected": [{"number": "T123", "error": {"code": -18019909}}]}
            })))
            .mount(&server)
            .await;

        let queries = [AggregatorQuery {
            tracking_number: "T123",
            carrier_hint: None,
            postcode: None,
        }];
        let out = client(&server).await.fetch_many(&queries).await.unwrap();
        assert!(matches!(out.get("T123"), Some(AggregatorOutcome::Pending)));
    }

    #[tokio::test]
    async fn auth_failure_fails_the_round() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": -18010001, "data": null
            })))
            .mount(&server)
            .await;

        let queries = [AggregatorQuery {
            tracking_number: "T123",
            carrier_hint: None,
            postcode: None,
        }];
        let err = client(&server)
            .await
            .fetch_many(&queries)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("key"), "got: {err}");
    }

    #[tokio::test]
    async fn empty_batch_short_circuits() {
        let server = MockServer::start().await;
        // No mocks set: if the client calls 17track with an empty
        // batch, the test fails with a 404 from the mock server.
        let out = client(&server).await.fetch_many(&[]).await.unwrap();
        assert!(out.is_empty());
    }
}

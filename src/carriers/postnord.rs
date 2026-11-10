//! PostNord Track and Trace.
//!
//! `GET https://api2.postnord.com/rest/shipment/v5/trackandtrace/findByIdentifier.json`
//! with the key in an `apikey` query parameter. Keys are self-signup
//! from the developer portal; a bad key is a 403.
//!
//! Because the key travels in the URL, transport errors are stripped of
//! it before they reach the log.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime};
use chrono_tz::Tz;
use reqwest::Client;
use serde::Deserialize;

use super::{Carrier, build_client, from_local_time, truncate};
use crate::config::{PostNordConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_URL: &str =
    "https://api2.postnord.com/rest/shipment/v5/trackandtrace/findByIdentifier.json";

pub struct PostNord {
    client: Client,
    api_key: String,
    api_url: String,
}

impl PostNord {
    pub fn new(config: &PostNordConfig) -> Result<Self> {
        Ok(Self {
            client: build_client("PostNord")?,
            api_key: read_secret(&config.api_key_file)?,
            api_url: API_URL.to_string(),
        })
    }

    #[cfg(test)]
    fn with_url(api_url: String, api_key: String) -> Result<Self> {
        Ok(Self {
            client: build_client("PostNord")?,
            api_key,
            api_url,
        })
    }
}

#[async_trait::async_trait]
impl Carrier for PostNord {
    fn id(&self) -> &str {
        "postnord"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let response = self
            .client
            .get(&self.api_url)
            .query(&[
                ("apikey", self.api_key.as_str()),
                ("id", tracking_number),
                ("locale", "en"),
            ])
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("GET {}", self.api_url))?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(reqwest::Error::without_url)
            .context("reading PostNord response")?;
        if !status.is_success() {
            bail!(
                "PostNord tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing PostNord response: {}", truncate(&body, 200)))?;
        let info = parsed.tracking_information_response;
        if let Some(fault) = info.composite_fault {
            bail!("PostNord rejected the lookup: {}", fault.describe());
        }
        // An unknown number is an empty shipment list, not an error.
        Ok(info
            .shipments
            .first()
            .map(|s| s.update_for(tracking_number)))
    }
}

#[derive(Deserialize)]
struct TrackResponse {
    #[serde(rename = "TrackingInformationResponse")]
    tracking_information_response: TrackingInformation,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TrackingInformation {
    #[serde(default)]
    shipments: Vec<Shipment>,
    composite_fault: Option<CompositeFault>,
}

#[derive(Deserialize)]
struct CompositeFault {
    #[serde(default)]
    faults: Vec<Fault>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fault {
    fault_code: Option<String>,
    explanation_text: Option<String>,
}

impl CompositeFault {
    fn describe(&self) -> String {
        if self.faults.is_empty() {
            return "unspecified fault".to_string();
        }
        self.faults
            .iter()
            .map(|f| {
                format!(
                    "{}: {}",
                    f.fault_code.as_deref().unwrap_or("?"),
                    f.explanation_text.as_deref().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shipment {
    status: Option<String>,
    status_text: Option<StatusText>,
    estimated_time_of_arrival: Option<String>,
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    item_id: Option<String>,
    status: Option<String>,
    status_text: Option<StatusText>,
    estimated_time_of_arrival: Option<String>,
    /// The actual delivery time, once delivered.
    delivery_date: Option<String>,
    #[serde(default)]
    events: Vec<Event>,
}

#[derive(Deserialize)]
struct StatusText {
    header: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    event_time: Option<String>,
    status: Option<String>,
    event_description: Option<String>,
    location: Option<Location>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Location {
    display_name: Option<String>,
    city: Option<String>,
}

impl Shipment {
    /// A shipment can hold several items; prefer the one the tracking
    /// number names, since it may be an item id rather than the
    /// shipment id.
    fn update_for(&self, tracking_number: &str) -> StatusUpdate {
        let item = self
            .items
            .iter()
            .find(|i| i.item_id.as_deref() == Some(tracking_number))
            .or(self.items.first());

        let raw_status = item
            .and_then(|i| i.status.as_deref())
            .or(self.status.as_deref());
        let status = raw_status
            .map(map_status)
            .unwrap_or(DeliveryStatus::Unknown);

        // Events are oldest first, and the newest is often a
        // notification ("e-mail sent") with a generic location. The
        // newest event carrying the item's own status is the one that
        // explains it.
        let events = item.map(|i| i.events.as_slice()).unwrap_or(&[]);
        let current = events
            .iter()
            .rev()
            .find(|e| e.status.is_some() && e.status.as_deref() == raw_status)
            .or(events.last());

        let delivered_at = (status == DeliveryStatus::Delivered)
            .then(|| {
                item.and_then(|i| i.delivery_date.as_deref())
                    .or(current.and_then(|e| e.event_time.as_deref()))
                    .and_then(parse_timestamp)
            })
            .flatten();

        let expected_arrival = (status != DeliveryStatus::Delivered)
            .then(|| {
                item.and_then(|i| i.estimated_time_of_arrival.as_deref())
                    .or(self.estimated_time_of_arrival.as_deref())
                    .and_then(parse_date)
            })
            .flatten();

        let description = item
            .and_then(|i| i.status_text.as_ref())
            .or(self.status_text.as_ref())
            .and_then(|t| t.header.clone())
            .or_else(|| current.and_then(|e| e.event_description.clone()));

        StatusUpdate {
            status,
            description,
            location: current
                .and_then(|e| e.location.as_ref())
                .and_then(|l| l.city.clone().or_else(|| l.display_name.clone())),
            // TODO: PostNord gives an ISO alpha-3 `countryCode`; map it
            // to alpha-2 for the geocoder.
            country: None,
            expected_arrival,
            delivered_at,
            source: "postnord".to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time: current
                .and_then(|e| e.event_time.as_deref())
                .and_then(parse_timestamp),
        }
    }
}

/// PostNord's item status codes. `OTHER` and `SPLIT` say nothing about
/// progress, and anything new is left unknown rather than guessed at.
fn map_status(code: &str) -> DeliveryStatus {
    match code {
        "CREATED" | "INFORMED" => DeliveryStatus::Scheduled,
        "EN_ROUTE" => DeliveryStatus::OnItsWay,
        // Waiting at a service point or parcel locker; the other
        // carriers map their equivalent phase the same way.
        "AVAILABLE_FOR_DELIVERY" | "AVAILABLE_FOR_DELIVERY_PAR_LOC" => {
            DeliveryStatus::OutForDelivery
        }
        "DELIVERED" => DeliveryStatus::Delivered,
        "RETURNED" => DeliveryStatus::Returned,
        "DELAYED" | "EXPECTED_DELAY" | "DELIVERY_IMPOSSIBLE" | "DELIVERY_REFUSED" | "STOPPED" => {
            DeliveryStatus::Problem
        }
        _ => DeliveryStatus::Unknown,
    }
}

/// PostNord timestamps carry no offset and are Nordic local time.
/// Sweden, Denmark and Norway share a zone and its summer time rules,
/// so Stockholm time is right for all three. Finland is an hour ahead
/// and its times come out an hour late.
const LOCAL_ZONE: Tz = Tz::Europe__Stockholm;

const NAIVE_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.f";

fn parse_timestamp(raw: &str) -> Option<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt);
    }
    NaiveDateTime::parse_from_str(raw, NAIVE_FORMAT)
        .ok()
        .map(|naive| from_local_time(naive, LOCAL_ZONE))
}

/// The date as the carrier wrote it, without converting to UTC first,
/// which would move times near midnight to the wrong day.
fn parse_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .or_else(|_| NaiveDateTime::parse_from_str(raw, NAIVE_FORMAT).map(|dt| dt.date()))
        .or_else(|_| DateTime::parse_from_rfc3339(raw).map(|dt| dt.date_naive()))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from a real response for a letter from the Netherlands
    /// delivered in Denmark.
    pub(super) const DELIVERED: &str = r#"{
      "TrackingInformationResponse": {
        "shipments": [{
          "shipmentId": "LS497449056NL",
          "assessedNumberOfItems": 1,
          "deliveryDate": "2023-03-08T10:38:33",
          "service": {"code": "L", "name": "T&T brev fra udlandet"},
          "statusText": {
            "header": "The shipment has been delivered to the recipient",
            "body": "The shipment was delivered on 3/8/2023 at 9:38 AM"
          },
          "status": "DELIVERED",
          "items": [{
            "itemId": "LS497449056NL",
            "dropOffDate": "2023-03-04T09:47:00",
            "deliveryDate": "2023-03-08T10:38:33",
            "status": "DELIVERED",
            "statusText": {
              "header": "The shipment item has been delivered to the recipient",
              "body": "The shipment item was delivered on 3/8/2023 at 9:38 AM"
            },
            "events": [
              {"eventTime": "2023-03-07T15:00:17", "eventCode": "z95", "status": "EN_ROUTE",
               "eventDescription": "The shipment item has arrived at the country of destination.",
               "location": {"locationId": "960", "displayName": "Internationalt Postcenter",
                            "name": "Internationalt Postcenter", "postcode": "2770",
                            "city": "Kastrup", "locationType": "SERVICE_POINT"}},
              {"eventTime": "2023-03-08T07:49:31", "eventCode": "113", "status": "EN_ROUTE",
               "eventDescription": "The delivery of the shipment item is in progress.",
               "location": {"locationId": "7400", "displayName": "Herning", "city": "Herning",
                            "countryCode": "DNK", "locationType": "DEPOT"}},
              {"eventTime": "2023-03-08T10:38:33", "eventCode": "z96", "status": "DELIVERED",
               "eventDescription": "The shipment item has been delivered to the recipient's mailbox.",
               "location": {"locationId": "7400", "displayName": "Herning", "city": "Herning",
                            "countryCode": "DNK", "locationType": "DEPOT"}},
              {"eventTime": "2023-03-08T10:41:34", "eventCode": "z08", "status": "OTHER",
               "eventDescription": "E-mail notification has been sent to the recipient.",
               "location": {"locationId": "9999", "displayName": "PostNord Danmark",
                            "city": "Danmark", "locationType": "SERVICE_POINT"}}
            ],
            "references": []
          }],
          "splitStatuses": [],
          "shipmentReferences": []
        }]
      }
    }"#;

    fn update_from(json: &str, tracking_number: &str) -> StatusUpdate {
        let parsed: TrackResponse = serde_json::from_str(json).unwrap();
        parsed.tracking_information_response.shipments[0].update_for(tracking_number)
    }

    #[test]
    fn status_code_mapping() {
        assert_eq!(map_status("CREATED"), DeliveryStatus::Scheduled);
        assert_eq!(map_status("INFORMED"), DeliveryStatus::Scheduled);
        assert_eq!(map_status("EN_ROUTE"), DeliveryStatus::OnItsWay);
        assert_eq!(
            map_status("AVAILABLE_FOR_DELIVERY"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(
            map_status("AVAILABLE_FOR_DELIVERY_PAR_LOC"),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(map_status("DELIVERED"), DeliveryStatus::Delivered);
        assert_eq!(map_status("RETURNED"), DeliveryStatus::Returned);
        assert_eq!(map_status("DELAYED"), DeliveryStatus::Problem);
        assert_eq!(map_status("EXPECTED_DELAY"), DeliveryStatus::Problem);
        assert_eq!(map_status("DELIVERY_IMPOSSIBLE"), DeliveryStatus::Problem);
        assert_eq!(map_status("DELIVERY_REFUSED"), DeliveryStatus::Problem);
        assert_eq!(map_status("STOPPED"), DeliveryStatus::Problem);
        assert_eq!(map_status("OTHER"), DeliveryStatus::Unknown);
        assert_eq!(map_status("SPLIT"), DeliveryStatus::Unknown);
        assert_eq!(map_status("SOMETHING_NEW"), DeliveryStatus::Unknown);
    }

    #[test]
    fn parses_delivered_shipment() {
        let update = update_from(DELIVERED, "LS497449056NL");
        assert_eq!(
            update,
            StatusUpdate {
                status: DeliveryStatus::Delivered,
                description: Some(
                    "The shipment item has been delivered to the recipient".to_string()
                ),
                // From the delivery scan, not the later notification.
                location: Some("Herning".to_string()),
                country: None,
                expected_arrival: None,
                delivered_at: DateTime::parse_from_rfc3339("2023-03-08T10:38:33+01:00").ok(),
                source: "postnord".to_string(),
                pickup_code: None,
                pickup_available_from: None,
                pickup_available_through: None,
                event_time: DateTime::parse_from_rfc3339("2023-03-08T10:38:33+01:00").ok(),
            }
        );
    }

    #[test]
    fn in_transit_with_eta() {
        let update = update_from(
            r#"{"TrackingInformationResponse":{"shipments":[{
                 "shipmentId":"00373500489520012345","status":"EN_ROUTE",
                 "estimatedTimeOfArrival":"2026-11-12T16:00:00",
                 "items":[{"itemId":"00373500489520012345","status":"EN_ROUTE",
                   "statusText":{"header":"The shipment item is under transportation"},
                   "events":[
                     {"eventTime":"2026-11-10T06:12:00","status":"INFORMED",
                      "eventDescription":"The shipment item has been pre-notified."},
                     {"eventTime":"2026-11-10T18:40:00.123","status":"EN_ROUTE",
                      "eventDescription":"The shipment item has been sorted at the terminal.",
                      "location":{"displayName":"Terminal Göteborg","name":"Terminal Göteborg",
                                  "locationType":"HUB"}}]}]}]}}"#,
            "00373500489520012345",
        );
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(
            update.description.as_deref(),
            Some("The shipment item is under transportation")
        );
        // No city on the location, so the display name stands in.
        assert_eq!(update.location.as_deref(), Some("Terminal Göteborg"));
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2026, 11, 12).unwrap())
        );
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-11-10T18:40:00.123+01:00")
        );
    }

    #[test]
    fn picks_the_item_matching_the_tracking_number() {
        let json = r#"{"TrackingInformationResponse":{"shipments":[{
             "shipmentId":"80123456789SE","status":"EN_ROUTE",
             "items":[
               {"itemId":"00173500489520000001","status":"EN_ROUTE"},
               {"itemId":"00173500489520000002","status":"AVAILABLE_FOR_DELIVERY",
                "statusText":{"header":"The shipment item is ready for pickup"}}]}]}}"#;
        let update = update_from(json, "00173500489520000002");
        assert_eq!(update.status, DeliveryStatus::OutForDelivery);
        assert_eq!(
            update.description.as_deref(),
            Some("The shipment item is ready for pickup")
        );
        // Tracking by shipment id falls back to the first item.
        assert_eq!(
            update_from(json, "80123456789SE").status,
            DeliveryStatus::OnItsWay
        );
    }

    #[test]
    fn unrecognised_status_is_unknown() {
        let update = update_from(
            r#"{"TrackingInformationResponse":{"shipments":[{
                 "items":[{"status":"OTHER","events":[
                   {"eventTime":"2026-11-10T10:00:00","status":"OTHER",
                    "eventDescription":"E-mail notification has been sent to the recipient."}]}]}]}}"#,
            "X",
        );
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(
            update.description.as_deref(),
            Some("E-mail notification has been sent to the recipient.")
        );
    }

    #[test]
    fn shipment_status_is_used_without_items() {
        let update = update_from(
            r#"{"TrackingInformationResponse":{"shipments":[{"status":"CREATED",
                 "statusText":{"header":"The shipment has been created"}}]}}"#,
            "X",
        );
        assert_eq!(update.status, DeliveryStatus::Scheduled);
        assert_eq!(
            update.description.as_deref(),
            Some("The shipment has been created")
        );
        assert_eq!(update.location, None);
    }

    #[test]
    fn timestamps_parse_with_and_without_offset() {
        let ts = |raw| parse_timestamp(raw).map(|t| t.to_rfc3339());
        assert_eq!(
            ts("2023-03-08T10:38:33"),
            Some("2023-03-08T10:38:33+01:00".into())
        );
        assert_eq!(
            ts("2023-07-08T10:38:33.500"),
            Some("2023-07-08T10:38:33.500+02:00".into())
        );
        assert_eq!(
            ts("2023-03-08T10:38:33+03:00"),
            Some("2023-03-08T10:38:33+03:00".into())
        );
        assert_eq!(parse_timestamp("yesterday"), None);
        assert_eq!(
            parse_date("2026-11-12"),
            Some(NaiveDate::from_ymd_opt(2026, 11, 12).unwrap())
        );
    }

    #[test]
    fn dates_are_not_moved_by_the_offset() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 12);
        assert_eq!(parse_date("2026-11-12T00:30:00"), day);
        assert_eq!(parse_date("2026-11-12T00:30:00+01:00"), day);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PATH: &str = "/rest/shipment/v5/trackandtrace/findByIdentifier.json";

    async fn client(server: &MockServer) -> PostNord {
        PostNord::with_url(format!("{}{PATH}", server.uri()), "test-key".into()).unwrap()
    }

    #[tokio::test]
    async fn sends_api_key_id_and_locale() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(PATH))
            .and(query_param("apikey", "test-key"))
            .and(query_param("id", "RR078278874SE"))
            .and(query_param("locale", "en"))
            .respond_with(ResponseTemplate::new(200).set_body_string(tests::DELIVERED))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track("RR078278874SE")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
    }

    #[tokio::test]
    async fn empty_shipment_list_means_no_record() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "TrackingInformationResponse": {"shipments": []}
            })))
            .mount(&server)
            .await;
        assert_eq!(client(&server).await.track("X").await.unwrap(), None);
    }

    #[tokio::test]
    async fn composite_fault_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "TrackingInformationResponse": {
                    "compositeFault": {"faults": [{
                        "faultCode": "invalidIdentifier",
                        "explanationText": "Invalid identifier",
                        "paramValues": [{"param": "id", "value": "!!"}]
                    }]},
                    "shipments": []
                }
            })))
            .mount(&server)
            .await;
        let err = client(&server).await.track("!!").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "PostNord rejected the lookup: invalidIdentifier: Invalid identifier"
        );
    }

    #[tokio::test]
    async fn invalid_key_is_reported() {
        // The gateway's actual reply to a bad key.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403).set_body_string(
                r#"{"error":{"status_code":403,"error_type":"Forbidden","message":"Invalid API Key"}}"#,
            ))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "PostNord tracking failed with 403 Forbidden: \
             {\"error\":{\"status_code\":403,\"error_type\":\"Forbidden\",\"message\":\"Invalid API Key\"}}"
        );
    }

    #[tokio::test]
    async fn not_found_is_an_error() {
        // The gateway answers 404 for an unknown route; unknown numbers
        // come back as an empty shipment list instead.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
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
        assert_eq!(err.to_string(), "parsing PostNord response: {not json");
    }

    #[tokio::test]
    async fn transport_errors_do_not_leak_the_key() {
        // Nothing listens on the discard port.
        let carrier = PostNord::with_url(
            "http://127.0.0.1:9/findByIdentifier.json".into(),
            "very-secret".into(),
        )
        .unwrap();
        let err = carrier.track("X").await.unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("very-secret"), "got: {text}");
    }
}

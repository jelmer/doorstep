//! PostNL, via the backend behind their consumer tracking site.
//!
//! `GET https://jouw.postnl.nl/track-and-trace/api/trackAndTrace/{code}?language=en`,
//! which needs no authentication. This is NOT a documented API: PostNL's
//! documented tracking API is contract-gated behind their developer
//! portal, and the field names here were recovered from the consumer
//! site's responses. It carries no contract, no versioning promise and
//! no SLA, so expect it to break without warning.
//!
//! The parcel code is `<barcode>-<country>-<postcode>`, so a bare
//! tracking number is not enough. Extractors that know the delivery
//! postcode should put it on the record as `deliveryPostalCode`; without
//! one PostNL returns an empty result. The country is assumed to be NL
//! since PostNL's consumer tracker keys foreign shipments on the
//! recipient country and we have no way to know which country the sender
//! chose. That is fine in practice: most PostNL parcels in a Dutch
//! mailbox are domestic.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDate};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;

use super::{Carrier, build_client, truncate};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_BASE: &str = "https://jouw.postnl.nl/track-and-trace/api/trackAndTrace";

pub struct PostNl {
    client: Client,
    api_base: String,
}

impl PostNl {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: build_client("PostNL")?,
            api_base: API_BASE.to_string(),
        })
    }

    #[cfg(test)]
    fn with_base(api_base: String) -> Result<Self> {
        Ok(Self {
            client: build_client("PostNL")?,
            api_base,
        })
    }

    /// Build the `<barcode>-<country>-<postcode>` code PostNL expects.
    ///
    /// The postcode part is the alphanumeric characters of the delivery
    /// postcode, uppercased and unspaced -- Dutch postcodes are four
    /// digits and two letters.
    fn parcel_code(tracking_number: &str, postcode: &str) -> Result<String> {
        let barcode = tracking_number.trim();
        if barcode.is_empty() {
            bail!("PostNL tracking number is empty");
        }
        let postcode_part: String = postcode
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_uppercase();
        if postcode_part.is_empty() {
            bail!("PostNL lookup needs a delivery postcode");
        }
        Ok(format!("{barcode}-NL-{postcode_part}"))
    }
}

#[async_trait::async_trait]
impl Carrier for PostNl {
    fn id(&self) -> &str {
        "postnl"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let _ = tracking_number;
        bail!("PostNL lookups require a delivery postcode; set deliveryPostalCode on the record")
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
        let url = format!("{}/{code}", self.api_base);

        let response = self
            .client
            .get(&url)
            .query(&[("language", "en")])
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;

        let status = response.status();
        let body = response.text().await.context("reading PostNL response")?;
        if !status.is_success() {
            bail!(
                "PostNL tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing PostNL response: {}", truncate(&body, 200)))?;
        Ok(parsed.first_package().map(update_from_package))
    }
}

#[derive(Deserialize)]
struct TrackResponse {
    #[serde(default)]
    colli: serde_json::Map<String, Value>,
}

impl TrackResponse {
    /// PostNL wraps packages in a map keyed by barcode. An unknown code
    /// arrives as an empty map, not a 404. When more than one is
    /// present -- unusual, but observed for grouped shipments -- pick
    /// the first: the caller asked about one tracking number.
    fn first_package(self) -> Option<Package> {
        self.colli
            .into_values()
            .next()
            .and_then(|v| serde_json::from_value(v).ok())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Package {
    #[serde(default)]
    is_delivered: bool,
    delivery_date: Option<String>,
    #[serde(default)]
    delivery_address_type: Option<String>,
    #[serde(default)]
    status_phase: Option<StatusPhase>,
    #[serde(default)]
    analytics_info: Option<AnalyticsInfo>,
    #[serde(default)]
    route_information: Option<RouteInformation>,
    /// True when the parcel is waiting at a PostNL punt / parcel shop.
    /// `retailPickupBarcode` is populated even for home deliveries as a
    /// fallback identifier, so this flag is what gates "actually at a
    /// pickup point".
    #[serde(default)]
    is_at_retail_location: bool,
    /// The collection code to show at the counter. Populated on every
    /// parcel; only meaningful when `is_at_retail_location`.
    retail_pickup_barcode: Option<String>,
    /// When the parcel will be sent back to sender if not collected.
    expected_return_date: Option<String>,
    /// The pickup point's own details. We only look at the name.
    #[serde(default)]
    retail_delivery_location: Option<RetailDeliveryLocation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetailDeliveryLocation {
    /// Human-readable name of the point (e.g. "Bruna Amsterdam CS").
    /// The consumer API exposes richer fields (address, opening hours,
    /// map coordinates) that doorstep deliberately doesn't touch --
    /// they'd bloat the record for no dashboard value.
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusPhase {
    #[serde(default)]
    index: Option<i64>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnalyticsInfo {
    #[serde(default)]
    all_observations: Vec<Observation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    observation_date: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteInformation {
    expected_delivery_time: Option<String>,
    planned_delivery_time: Option<String>,
}

fn update_from_package(pkg: Package) -> StatusUpdate {
    let phase_index = pkg.status_phase.as_ref().and_then(|p| p.index);
    let phase_message = pkg.status_phase.as_ref().and_then(|p| p.message.clone());

    let latest_obs = pkg
        .analytics_info
        .as_ref()
        .and_then(|a| a.all_observations.last());
    let latest_desc = latest_obs.and_then(|o| o.description.clone());
    let event_time = latest_obs
        .and_then(|o| o.observation_date.as_deref())
        .and_then(parse_timestamp);

    let status = derive_status(
        pkg.is_delivered,
        phase_index,
        phase_message.as_deref(),
        latest_desc.as_deref(),
    );

    // PostNL sets `deliveryDate` on doorstep and neighbour deliveries
    // but leaves it null for letterbox drops, where the latest event's
    // own timestamp is the delivery time.
    let delivered_at = if status == DeliveryStatus::Delivered {
        pkg.delivery_date
            .as_deref()
            .and_then(parse_timestamp)
            .or(event_time)
    } else {
        None
    };

    let description = if pkg.delivery_address_type.as_deref() == Some("Neighbour") {
        // A neighbour delivery is worth calling out even if the phase
        // message doesn't mention it.
        Some(
            phase_message
                .clone()
                .unwrap_or_else(|| "Delivered to neighbour".into()),
        )
    } else {
        latest_desc.or(phase_message)
    };

    let expected_arrival = pkg
        .route_information
        .as_ref()
        .and_then(|r| {
            r.expected_delivery_time
                .as_deref()
                .or(r.planned_delivery_time.as_deref())
        })
        .and_then(parse_date);

    // Pickup fields are only meaningful once the parcel actually
    // arrived at a retail point: PostNL populates the barcode on every
    // shipment as a fallback identifier.
    let (pickup_code, pickup_available_through, pickup_location_name) = if pkg.is_at_retail_location
    {
        (
            pkg.retail_pickup_barcode.clone(),
            pkg.expected_return_date
                .as_deref()
                .and_then(parse_timestamp),
            pkg.retail_delivery_location
                .as_ref()
                .and_then(|l| l.name.clone()),
        )
    } else {
        (None, None, None)
    };

    // When we have a shop name, prefer it as the location -- the
    // description already carries the observation text.
    let location = pickup_location_name;

    StatusUpdate {
        status,
        description,
        location,
        country: None,
        expected_arrival,
        delivered_at,
        source: "postnl".to_string(),
        pickup_code,
        // PostNL doesn't publish a separate "collectable from" moment;
        // the arrival observation's timestamp is the closest proxy but
        // duplicates info we already stamp on the entry, so leave it.
        pickup_available_from: None,
        pickup_available_through,
        event_time,
    }
}

/// Map PostNL's status onto our vocabulary.
///
/// `statusPhase.index` moves 0 -> 4 as the parcel progresses:
/// 0 = pre-advice, 1 = at PostNL, 2 = sorted, 3 = out for delivery
/// (including letterbox drops that PostNL hasn't confirmed yet),
/// 4 = delivered. We trust `isDelivered` over the phase index when the
/// two disagree, and fall back to matching phase-message wording for
/// problem states the numeric ladder doesn't distinguish.
fn derive_status(
    is_delivered: bool,
    phase_index: Option<i64>,
    phase_message: Option<&str>,
    latest_description: Option<&str>,
) -> DeliveryStatus {
    if is_delivered {
        return DeliveryStatus::Delivered;
    }

    let message = phase_message.unwrap_or_default().to_ascii_lowercase();
    let latest = latest_description.unwrap_or_default().to_ascii_lowercase();
    let hay = format!("{message} {latest}");

    // Problem states have to be recognised even when the phase index
    // still points somewhere plausible, since PostNL leaves the index
    // as-was on failure.
    if hay.contains("not delivered")
        || hay.contains("cannot be delivered")
        || hay.contains("refused")
        || hay.contains("niet bezorgd")
        || hay.contains("niet worden bezorgd")
    {
        return DeliveryStatus::Problem;
    }
    if hay.contains("returned") || hay.contains("return to sender") || hay.contains("retour") {
        return DeliveryStatus::Returned;
    }
    if hay.contains("letterbox") || hay.contains("brievenbus") {
        // Letterbox drops arrive without isDelivered being flipped, but
        // the parcel is in the recipient's box: treat as delivered.
        return DeliveryStatus::Delivered;
    }

    match phase_index {
        Some(4) => DeliveryStatus::Delivered,
        Some(3) => DeliveryStatus::OutForDelivery,
        Some(1) | Some(2) => DeliveryStatus::OnItsWay,
        Some(0) => DeliveryStatus::Scheduled,
        _ => DeliveryStatus::Unknown,
    }
}

fn parse_timestamp(raw: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(raw).ok()
}

fn parse_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .or_else(|| parse_timestamp(raw).map(|dt| dt.date_naive()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parcel_code_combines_barcode_country_and_postcode() {
        assert_eq!(
            PostNl::parcel_code("3SOPKZ664212625", "4817NX").unwrap(),
            "3SOPKZ664212625-NL-4817NX"
        );
        // Lowercase and spacing are normalised away.
        assert_eq!(
            PostNl::parcel_code("3SOPKZ664212625", "4817 nx").unwrap(),
            "3SOPKZ664212625-NL-4817NX"
        );
    }

    #[test]
    fn parcel_code_requires_both_parts() {
        assert!(PostNl::parcel_code("", "4817NX").is_err());
        assert!(PostNl::parcel_code("3SOPKZ664212625", "").is_err());
    }

    #[test]
    fn is_delivered_wins_over_phase_index() {
        assert_eq!(
            derive_status(true, Some(3), Some("Driver is en route"), None),
            DeliveryStatus::Delivered
        );
    }

    #[test]
    fn phase_index_ladder() {
        assert_eq!(
            derive_status(false, Some(0), None, None),
            DeliveryStatus::Scheduled
        );
        assert_eq!(
            derive_status(false, Some(1), None, None),
            DeliveryStatus::OnItsWay
        );
        assert_eq!(
            derive_status(false, Some(2), None, None),
            DeliveryStatus::OnItsWay
        );
        assert_eq!(
            derive_status(false, Some(3), None, None),
            DeliveryStatus::OutForDelivery
        );
        assert_eq!(
            derive_status(false, Some(4), None, None),
            DeliveryStatus::Delivered
        );
        assert_eq!(
            derive_status(false, None, None, None),
            DeliveryStatus::Unknown
        );
    }

    #[test]
    fn letterbox_is_delivered_even_without_the_flag() {
        assert_eq!(
            derive_status(false, Some(3), Some("Shipment in letterbox"), None),
            DeliveryStatus::Delivered
        );
        assert_eq!(
            derive_status(false, Some(3), Some("In brievenbus bezorgd"), None),
            DeliveryStatus::Delivered
        );
    }

    #[test]
    fn failed_delivery_is_a_problem() {
        assert_eq!(
            derive_status(false, Some(3), Some("Cannot be delivered"), None),
            DeliveryStatus::Problem
        );
        assert_eq!(
            derive_status(false, Some(3), None, Some("Not delivered")),
            DeliveryStatus::Problem
        );
    }

    #[test]
    fn return_wording_maps_to_returned() {
        assert_eq!(
            derive_status(false, Some(3), Some("Return to sender"), None),
            DeliveryStatus::Returned
        );
    }

    fn update_from(json: &str) -> Option<StatusUpdate> {
        let parsed: TrackResponse = serde_json::from_str(json).unwrap();
        parsed.first_package().map(update_from_package)
    }

    #[test]
    fn empty_colli_means_no_record() {
        assert!(update_from(r#"{"colli":{}}"#).is_none());
    }

    #[test]
    fn a_delivered_parcel_gets_a_delivery_time_from_delivery_date() {
        let update = update_from(
            r#"{"colli":{"3SIJVT005836083":{
                "barcode":"3SIJVT005836083",
                "isDelivered":true,
                "deliveryDate":"2024-10-29T11:43:02+01:00",
                "deliveryAddressType":"Recipient",
                "statusPhase":{"index":4,"message":"Shipment delivered"},
                "analyticsInfo":{"allObservations":[
                    {"observationDate":"2024-10-29T11:43:02+01:00","description":"Shipment delivered"}
                ]}
            }}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(update.description.as_deref(), Some("Shipment delivered"));
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2024-10-29T11:43:02+01:00"
        );
        assert_eq!(update.source, "postnl");
    }

    #[test]
    fn a_letterbox_drop_uses_the_latest_observation_as_delivery_time() {
        // PostNL leaves deliveryDate null on letterbox drops; the last
        // observation's timestamp is the best proxy.
        let update = update_from(
            r#"{"colli":{"3SXYZ":{
                "barcode":"3SXYZ",
                "isDelivered":false,
                "deliveryDate":null,
                "statusPhase":{"index":3,"message":"Shipment in letterbox"},
                "analyticsInfo":{"allObservations":[
                    {"observationDate":"2025-07-23T19:40:55+02:00","description":"Driver is en route"}
                ]}
            }}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2025-07-23T19:40:55+02:00"
        );
    }

    #[test]
    fn a_neighbour_delivery_uses_the_phase_message_as_description() {
        let update = update_from(
            r#"{"colli":{"3SXYZ":{
                "barcode":"3SXYZ",
                "isDelivered":true,
                "deliveryDate":"2026-03-31T12:26:19+02:00",
                "deliveryAddressType":"Neighbour",
                "statusPhase":{"index":4,"message":"Pakket is bezorgd bij de buren op nr. 69"},
                "analyticsInfo":{"allObservations":[
                    {"observationDate":"2026-03-31T12:26:19+02:00","description":"Pakket is bezorgd bij de buren"}
                ]}
            }}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.description.as_deref(),
            Some("Pakket is bezorgd bij de buren op nr. 69")
        );
    }

    #[test]
    fn an_in_transit_parcel_carries_no_delivery_time() {
        let update = update_from(
            r#"{"colli":{"3SXYZ":{
                "barcode":"3SXYZ",
                "isDelivered":false,
                "statusPhase":{"index":3,"message":"Driver is en route"},
                "analyticsInfo":{"allObservations":[
                    {"observationDate":"2024-11-06T08:14:08+01:00","description":"Driver is en route"}
                ]},
                "routeInformation":{"expectedDeliveryTime":"2024-11-06T11:25:00+01:00"}
            }}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::OutForDelivery);
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2024-11-06T08:14:08+01:00")
        );
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2024, 11, 6).unwrap())
        );
        assert_eq!(update.description.as_deref(), Some("Driver is en route"));
    }

    #[test]
    fn a_pre_advice_parcel_is_scheduled() {
        let update = update_from(
            r#"{"colli":{"3SXYZ":{
                "barcode":"3SXYZ",
                "isDelivered":false,
                "statusPhase":{"index":0,"message":"Not yet received by PostNL"},
                "analyticsInfo":{"allObservations":[]}
            }}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Scheduled);
    }

    #[test]
    fn missing_fields_are_tolerated() {
        let update = update_from(r#"{"colli":{"3SXYZ":{"barcode":"3SXYZ"}}}"#).unwrap();
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(update.description, None);
        assert_eq!(update.delivered_at, None);
    }

    #[test]
    fn a_retail_pickup_yields_pickup_fields() {
        // Synthetic: the third-party fixtures don't cover a live pickup
        // point, so this reflects field names observed in captured
        // responses. If PostNL renames these, the extractor loses
        // pickup info but the parcel is still tracked.
        let update = update_from(
            r#"{"colli":{"3SXYZ":{
                "barcode":"3SXYZ",
                "isDelivered":false,
                "isAtRetailLocation":true,
                "retailPickupBarcode":"O3SXYZ",
                "expectedReturnDate":"2026-08-11T22:00:00+02:00",
                "retailDeliveryLocation":{"name":"Bruna Amsterdam CS"},
                "statusPhase":{"index":3,"message":"At pickup point"},
                "analyticsInfo":{"allObservations":[
                    {"observationDate":"2026-08-04T09:12:00+02:00","description":"Ready for collection"}
                ]}
            }}}"#,
        )
        .unwrap();
        assert_eq!(update.pickup_code.as_deref(), Some("O3SXYZ"));
        assert_eq!(update.location.as_deref(), Some("Bruna Amsterdam CS"));
        assert_eq!(
            update.pickup_available_through.unwrap().to_rfc3339(),
            "2026-08-11T22:00:00+02:00"
        );
    }

    #[test]
    fn dates_are_taken_in_the_timestamps_own_offset() {
        assert_eq!(
            parse_date("2026-11-06T00:30:00+01:00"),
            NaiveDate::from_ymd_opt(2026, 11, 6)
        );
    }

    #[test]
    fn retail_pickup_barcode_alone_does_not_count_as_a_pickup() {
        // The barcode is set on every shipment as a fallback identifier;
        // only isAtRetailLocation gates "actually collectable".
        let update = update_from(
            r#"{"colli":{"3SIJVT005836083":{
                "barcode":"3SIJVT005836083",
                "isDelivered":true,
                "deliveryDate":"2024-10-29T11:43:02+01:00",
                "retailPickupBarcode":"O3SIJVT005836083",
                "isAtRetailLocation":false,
                "statusPhase":{"index":4,"message":"Shipment delivered"}
            }}}"#,
        )
        .unwrap();
        assert_eq!(update.pickup_code, None);
        assert_eq!(update.pickup_available_through, None);
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> PostNl {
        PostNl::with_base(format!("{}/api/trackAndTrace", server.uri())).unwrap()
    }

    #[tokio::test]
    async fn builds_the_parcel_code_into_the_path_and_asks_for_english() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/trackAndTrace/3SOPKZ664212625-NL-4817NX"))
            .and(query_param("language", "en"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "colli": {
                    "3SOPKZ664212625": {
                        "barcode": "3SOPKZ664212625",
                        "isDelivered": true,
                        "deliveryDate": "2026-08-28T14:22:00+02:00",
                        "statusPhase": {"index": 4, "message": "Shipment delivered"}
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track_with_postcode("3SOPKZ664212625", "4817 NX")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
    }

    #[tokio::test]
    async fn empty_colli_means_no_record_yet() {
        // PostNL returns 200 with an empty colli map for unknown parcels
        // rather than a 404.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"colli": {}})),
            )
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .await
                .track_with_postcode("3SOPKZ664212625", "4817NX")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn server_error_is_reported_not_swallowed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500).set_body_string("upstream exploded"))
            .mount(&server)
            .await;
        let err = client(&server)
            .await
            .track_with_postcode("3SOPKZ664212625", "4817NX")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "got: {err}");
    }

    #[tokio::test]
    async fn malformed_json_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{not json"))
            .mount(&server)
            .await;
        let err = client(&server)
            .await
            .track_with_postcode("3SOPKZ664212625", "4817NX")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("parsing PostNL response"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn plain_track_refuses_without_a_postcode() {
        let server = MockServer::start().await;
        let err = client(&server)
            .await
            .track("3SOPKZ664212625")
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

//! La Poste Suivi v2, which covers Colissimo, Chronopost and tracked
//! letters behind one API.
//!
//! `GET https://api.laposte.fr/suivi/v2/idships/{id}?lang=en_GB` with
//! an `X-Okapi-Key` header. Keys are self-signup on
//! developer.laposte.fr.
//!
//! The response carries an `event` list, newest first, whose `code`
//! is the only machine-readable status. Codes we don't recognise map
//! to `Unknown` rather than being guessed at.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use super::{Carrier, build_client, truncate};
use crate::config::{LaPosteConfig, read_secret};
use crate::parcel::{DeliveryStatus, StatusUpdate};

const API_URL: &str = "https://api.laposte.fr/suivi/v2/idships";

pub struct LaPoste {
    client: Client,
    api_key: String,
    api_url: String,
}

impl LaPoste {
    pub fn new(config: &LaPosteConfig) -> Result<Self> {
        Ok(Self {
            client: build_client("La Poste")?,
            api_key: read_secret(&config.api_key_file)?,
            api_url: API_URL.to_string(),
        })
    }

    #[cfg(test)]
    fn with_url(api_url: String, api_key: String) -> Result<Self> {
        Ok(Self {
            client: build_client("La Poste")?,
            api_key,
            api_url,
        })
    }
}

#[async_trait::async_trait]
impl Carrier for LaPoste {
    fn id(&self) -> &str {
        "laposte"
    }

    async fn track(&self, tracking_number: &str) -> Result<Option<StatusUpdate>> {
        let url = format!(
            "{}/{}",
            self.api_url,
            utf8_percent_encode(tracking_number, NON_ALPHANUMERIC)
        );
        let response = self
            .client
            .get(&url)
            .header("X-Okapi-Key", &self.api_key)
            .query(&[("lang", "en_GB")])
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;

        // An unknown number is a 404, not a failure.
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        let body = response.text().await.context("reading La Poste response")?;
        if !status.is_success() {
            bail!(
                "La Poste tracking failed with {status}: {}",
                truncate(&body, 200)
            );
        }

        let parsed: TrackResponse = serde_json::from_str(&body)
            .with_context(|| format!("parsing La Poste response: {}", truncate(&body, 200)))?;
        Ok(parsed.shipment.into_update())
    }
}

#[derive(Deserialize)]
struct TrackResponse {
    shipment: Shipment,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Shipment {
    #[serde(default)]
    event: Vec<Event>,
    delivery_date: Option<DateTime<FixedOffset>>,
    estim_date: Option<DateTime<FixedOffset>>,
}

#[derive(Deserialize)]
struct Event {
    code: String,
    label: Option<String>,
    date: Option<DateTime<FixedOffset>>,
}

impl Shipment {
    /// `None` when La Poste knows the number but has no events for it
    /// yet.
    fn into_update(self) -> Option<StatusUpdate> {
        let current = self.event.into_iter().next()?;
        let status = map_code(&current.code);
        let delivered_at = (status == DeliveryStatus::Delivered)
            .then_some(self.delivery_date.or(current.date))
            .flatten();
        Some(StatusUpdate {
            status,
            description: current.label,
            location: None,
            country: None,
            // The estimate is a midnight timestamp in French time, so
            // its local date is the day meant.
            expected_arrival: self.estim_date.map(|dt| dt.date_naive()),
            delivered_at,
            source: "laposte".to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time: current.date,
        })
    }
}

/// Map a Suivi v2 event code onto our status vocabulary.
///
/// Only codes whose meaning we could pin down are listed; anything
/// else is `Unknown`, which leaves the record's status alone.
fn map_code(code: &str) -> DeliveryStatus {
    match code {
        // Label created; the sender still has the parcel.
        "DR1" => DeliveryStatus::Scheduled,
        "PC1" | "PC2" | "ET1" | "ET2" | "ET3" | "ET4" | "EP1" | "DO1" | "DO2" => {
            DeliveryStatus::OnItsWay
        }
        // At the delivery office being prepared for the round, or
        // waiting at a post office for collection. Other carriers'
        // pickup-point states map the same way.
        "MD2" | "AG1" => DeliveryStatus::OutForDelivery,
        "DI1" | "DI2" => DeliveryStatus::Delivered,
        "RE1" => DeliveryStatus::Returned,
        // Held at customs, a problem in progress, undeliverable.
        "DO3" | "PB1" | "ND1" => DeliveryStatus::Problem,
        _ => DeliveryStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn update_from(json: &str) -> Option<StatusUpdate> {
        let parsed: TrackResponse = serde_json::from_str(json).unwrap();
        parsed.shipment.into_update()
    }

    #[test]
    fn event_code_mapping() {
        assert_eq!(map_code("DR1"), DeliveryStatus::Scheduled);
        assert_eq!(map_code("PC1"), DeliveryStatus::OnItsWay);
        assert_eq!(map_code("ET3"), DeliveryStatus::OnItsWay);
        assert_eq!(map_code("DO2"), DeliveryStatus::OnItsWay);
        assert_eq!(map_code("MD2"), DeliveryStatus::OutForDelivery);
        assert_eq!(map_code("AG1"), DeliveryStatus::OutForDelivery);
        assert_eq!(map_code("DI1"), DeliveryStatus::Delivered);
        assert_eq!(map_code("DI2"), DeliveryStatus::Delivered);
        assert_eq!(map_code("RE1"), DeliveryStatus::Returned);
        assert_eq!(map_code("ND1"), DeliveryStatus::Problem);
        assert_eq!(map_code("PB1"), DeliveryStatus::Problem);
        assert_eq!(map_code("ZZ9"), DeliveryStatus::Unknown);
        assert_eq!(map_code(""), DeliveryStatus::Unknown);
    }

    #[test]
    fn parses_delivered_shipment() {
        // Trimmed from a real Colissimo response, as quoted in karrio's
        // La Poste connector tests.
        let update = update_from(
            r#"{"lang":"fr_FR","scope":"open","returnCode":200,
                "shipment":{"idShip":"EW112720413FR","holder":4,"product":"colissimo",
                  "isFinal":true,
                  "deliveryDate":"2023-03-09T09:38:00+01:00",
                  "entryDate":"2023-02-17T14:43:00+01:00",
                  "timeline":[{"shortLabel":"Votre colis a été livré","longLabel":"",
                    "id":5,"date":"2023-03-09T09:38:00+01:00","country":"BR",
                    "status":true,"type":1}],
                  "event":[
                    {"code":"DI1","label":"Votre colis est livré.",
                     "date":"2023-03-09T09:38:00+01:00"},
                    {"code":"MD2","label":"Votre colis est dans le site de livraison qui dessert votre adresse. Nous le préparons pour le mettre en livraison.",
                     "date":"2023-03-09T09:01:00+01:00"}],
                  "contextData":{"originCountry":"FR","arrivalCountry":"BR"},
                  "url":"https://www.laposte.fr/outils/suivre-vos-envois?code=EW112720413FR"}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Delivered);
        assert_eq!(
            update.description.as_deref(),
            Some("Votre colis est livré.")
        );
        assert_eq!(update.location, None);
        assert_eq!(update.source, "laposte");
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2023-03-09T09:38:00+01:00"
        );
    }

    #[test]
    fn in_transit_has_estimate_and_no_delivery_time() {
        // From the debuss/lapostesuivi test fixture.
        let update = update_from(
            r#"{"lang":"fr_FR","scope":"open","returnCode":200,
                "shipment":{"idShip":"6A18987970674","holder":4,"product":"colissimo",
                  "isFinal":false,"entryDate":"2020-07-04T01:25:12+02:00",
                  "event":[
                    {"order":100,"label":"Votre colis est en transit sur nos plateformes logistiques pour vous être livré le plus rapidement possible.",
                     "date":"2020-07-04T01:25:12+02:00","code":"ET1"},
                    {"order":99,"label":"Votre Colissimo va bientôt nous être confié ! Il est en cours de préparation chez votre expéditeur.",
                     "date":"2020-07-03T15:05:47+02:00","code":"DR1"}],
                  "contextData":{"deliveryChoice":{"deliveryChoice":0},
                    "originCountry":"FR","arrivalCountry":"FR"},
                  "estimDate":"2023-01-27T00:00:00+01:00",
                  "url":"https://www.laposte.fr/outils/suivre-vos-envois?code=6A18987970674"}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::OnItsWay);
        assert_eq!(update.delivered_at, None);
        assert_eq!(
            update.event_time.map(|t| t.to_rfc3339()).as_deref(),
            Some("2020-07-04T01:25:12+02:00")
        );
        assert_eq!(
            update.expected_arrival,
            Some(NaiveDate::from_ymd_opt(2023, 1, 27).unwrap())
        );
    }

    #[test]
    fn delivery_time_falls_back_to_the_event_date() {
        let update = update_from(
            r#"{"shipment":{"event":[{"code":"DI1","label":"Delivered",
                 "date":"2026-11-02T11:15:00+01:00"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            update.delivered_at.unwrap().to_rfc3339(),
            "2026-11-02T11:15:00+01:00"
        );
    }

    #[test]
    fn unrecognised_code_is_unknown() {
        let update = update_from(
            r#"{"shipment":{"event":[{"code":"XX1","label":"Something new",
                 "date":"2026-11-02T11:15:00+01:00"}]}}"#,
        )
        .unwrap();
        assert_eq!(update.status, DeliveryStatus::Unknown);
        assert_eq!(update.description.as_deref(), Some("Something new"));
    }

    #[test]
    fn no_events_yields_nothing() {
        assert!(update_from(r#"{"shipment":{"idShip":"X","event":[]}}"#).is_none());
        assert!(update_from(r#"{"shipment":{"idShip":"X"}}"#).is_none());
    }

    #[test]
    fn malformed_date_is_an_error() {
        let parsed: Result<TrackResponse, _> =
            serde_json::from_str(r#"{"shipment":{"event":[{"code":"DI1","date":"yesterday"}]}}"#);
        assert!(parsed.is_err());
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn client(server: &MockServer) -> LaPoste {
        LaPoste::with_url(
            format!("{}/suivi/v2/idships", server.uri()),
            "test-key".into(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn sends_okapi_key_and_number_in_path() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/suivi/v2/idships/6A18987970674"))
            .and(header("X-Okapi-Key", "test-key"))
            .and(query_param("lang", "en_GB"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "lang": "en_GB",
                "scope": "open",
                "returnCode": 200,
                "shipment": {
                    "idShip": "6A18987970674",
                    "product": "colissimo",
                    "isFinal": false,
                    "event": [{
                        "code": "AG1",
                        "label": "Your parcel is waiting for you at your post office.",
                        "date": "2026-11-09T10:12:00+01:00"
                    }]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let update = client(&server)
            .await
            .track("6A18987970674")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.status, DeliveryStatus::OutForDelivery);
    }

    #[tokio::test]
    async fn tracking_number_is_percent_encoded() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/suivi/v2/idships/AB%2F12"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            client(&server)
                .await
                .track("AB/12")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn not_found_means_no_record_yet() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "returnCode": 404,
                "returnMessage": "Not Found",
                "lang": "en_GB",
                "scope": "open"
            })))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("NOPE").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn bad_request_is_reported_not_swallowed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "returnCode": 400,
                "returnMessage": "Your request is incorrect.",
                "lang": "en_GB",
                "scope": "open"
            })))
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        let text = err.to_string();
        assert!(text.contains("400"), "got: {text}");
        assert!(text.contains("Your request is incorrect."), "got: {text}");
    }

    #[tokio::test]
    async fn rate_limit_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).set_body_json(serde_json::json!({
                "code": "TOO_MANY_REQUESTS",
                "message": "Rate limited, max quota reached (TOO_MANY_REQUESTS)."
            })))
            .mount(&server)
            .await;
        assert!(client(&server).await.track("X").await.is_err());
    }

    #[tokio::test]
    async fn success_without_a_shipment_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"returnCode": 200})),
            )
            .mount(&server)
            .await;
        let err = client(&server).await.track("X").await.unwrap_err();
        assert!(
            err.to_string().contains("parsing La Poste response"),
            "got: {err}"
        );
    }
}

//! End-to-end tests: a parcels directory shaped the way mailsift
//! writes one, driven through the poller and rendered by the web
//! handlers.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use doorstep::carriers::{Carrier, Registry};
use doorstep::parcel::{DeliveryStatus, StatusUpdate};
use doorstep::poller::Poller;
use doorstep::store::Store;
use doorstep::web::{AppState, router};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A carrier that always reports the same status.
struct Fixed {
    id: &'static str,
    status: DeliveryStatus,
}

#[async_trait::async_trait]
impl Carrier for Fixed {
    fn id(&self) -> &str {
        self.id
    }

    async fn track(&self, _tracking_number: &str) -> anyhow::Result<Option<StatusUpdate>> {
        Ok(Some(StatusUpdate {
            status: self.status,
            description: Some("carrier says so".into()),
            location: Some("Cambridge".into()),
            country: None,
            expected_arrival: None,
            delivered_at: None,
            source: self.id.to_string(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time: None,
        }))
    }
}

/// A parcels directory as mailsift leaves it.
fn parcels_dir() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let records = [
        (
            "TQ123GB",
            json!({
                "@type": "ParcelDelivery",
                "trackingNumber": "TQ123GB",
                "deliveryStatus": "OnItsWay",
                "description": "Paperback",
                "receivedAt": "2026-08-20T09:00:00Z",
                "trackingUrl": "https://www.royalmail.com/track-your-item#/tracking-results/TQ123GB",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "history": [{"seen_at": "2026-08-20T09:00:00Z", "deliveryStatus": "OnItsWay"}]
            }),
        ),
        (
            "DHL999",
            json!({
                "@type": "ParcelDelivery",
                "trackingNumber": "DHL999",
                "deliveryStatus": "Delivered",
                "description": "Headphones",
                "receivedAt": "2026-08-10T09:00:00Z",
                "actualDeliveryTime": "2026-08-12T15:30:00Z",
                "provider": {"@id": "dhl", "name": "DHL"},
                "history": [{"seen_at": "2026-08-12T15:30:00Z", "deliveryStatus": "Delivered"}]
            }),
        ),
    ];
    for (name, body) in records {
        std::fs::write(
            tmp.path().join(format!("{name}.json")),
            serde_json::to_vec_pretty(&body).unwrap(),
        )
        .unwrap();
    }
    tmp
}

fn state(dir: &std::path::Path) -> AppState {
    AppState {
        store: Arc::new(Store::new(dir.to_path_buf())),
        carriers: doorstep::carriers::shared(Registry::new()),
        notifier: None,
        base_path: String::new(),
        retain_days: 3650,
        stale_after_days: 365,
        default_postcode: None,
        receipts_dir: None,
        poll_interval: std::time::Duration::from_secs(3600),
        config: None,
        call_stats: doorstep::call_stats::CallStats::new(),
        geocoder: None,
        timezone: chrono_tz::Tz::UTC,
    }
}

async fn get(dir: &std::path::Path, uri: &str) -> (StatusCode, String) {
    let response = router(state(dir))
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn dashboard_separates_in_transit_from_delivered() {
    let tmp = parcels_dir();
    let (status, body) = get(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(">1</span> in transit"), "{body}");
    assert!(body.contains(">1</span> delivered"), "{body}");

    // Both appear, under their respective headings.
    let in_transit = body.find("In transit").unwrap();
    let delivered = body.find("Previously delivered").unwrap();
    let paperback = body.find("Paperback").unwrap();
    let headphones = body.find("Headphones").unwrap();
    assert!(in_transit < paperback && paperback < delivered, "{body}");
    assert!(delivered < headphones, "{body}");
}

#[tokio::test]
async fn api_reflects_the_same_split() {
    let tmp = parcels_dir();
    let (status, body) = get(tmp.path(), "/api/parcels").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["current"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["current"][0]["tracking_number"], "TQ123GB");
    assert_eq!(parsed["current"][0]["carrier"], "Royal Mail");
    assert_eq!(parsed["previous"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["previous"][0]["tracking_number"], "DHL999");
    assert_eq!(parsed["previous"][0]["status"], "Delivered");
}

#[tokio::test]
async fn statistics_page_summarises_the_directory() {
    let tmp = parcels_dir();
    let (status, body) = get(tmp.path(), "/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Statistics"), "{body}");
    assert!(body.contains("Total parcels"), "{body}");
    assert!(body.contains("Royal Mail"), "{body}");
    assert!(body.contains("DHL"), "{body}");

    let (status, body) = get(tmp.path(), "/api/stats").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["active"], 1);
    assert_eq!(parsed["delivered"], 1);
    let labels: Vec<&str> = parsed["by_carrier"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["label"].as_str().unwrap())
        .collect();
    assert!(labels.contains(&"Royal Mail"), "{parsed}");
    assert!(labels.contains(&"DHL"), "{parsed}");
}

#[tokio::test]
async fn polling_moves_a_parcel_from_current_to_previous() {
    let tmp = parcels_dir();
    let store = Arc::new(Store::new(tmp.path().to_path_buf()));

    let mut registry = Registry::new();
    registry.insert(Box::new(Fixed {
        id: "royal-mail",
        status: DeliveryStatus::Delivered,
    }));

    Poller::new(
        Arc::clone(&store),
        doorstep::carriers::shared(registry),
        None,
        std::time::Duration::from_secs(3600),
    )
    // The fixtures carry fixed dates; don't let them age out.
    .with_stale_after_days(100_000)
    .poll_round()
    .await;

    // The record on disk now says delivered, with the poll recorded.
    let record = store
        .load(&doorstep::parcel::TrackingNumber::try_new("TQ123GB").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(record.status, DeliveryStatus::Delivered);
    assert_eq!(record.events.len(), 2);
    assert_eq!(record.events[1].source.as_deref(), Some("royal-mail"));
    // The extractor's own fields survived.
    assert_eq!(record.description.as_deref(), Some("Paperback"));
    assert_eq!(record.raw["receivedAt"], "2026-08-20T09:00:00Z");

    // And the dashboard has moved it across.
    let (_, body) = get(tmp.path(), "/api/parcels").await;
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["current"].as_array().unwrap().len(), 0);
    assert_eq!(parsed["previous"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_second_poll_after_delivery_changes_nothing() {
    let tmp = parcels_dir();
    let store = Arc::new(Store::new(tmp.path().to_path_buf()));
    let mut registry = Registry::new();
    registry.insert(Box::new(Fixed {
        id: "royal-mail",
        status: DeliveryStatus::Delivered,
    }));
    let poller = Poller::new(
        Arc::clone(&store),
        doorstep::carriers::shared(registry),
        None,
        std::time::Duration::from_secs(3600),
    )
    // The fixtures carry fixed dates; don't let them age out.
    .with_stale_after_days(100_000);

    poller.poll_round().await;
    let after_first = store
        .load(&doorstep::parcel::TrackingNumber::try_new("TQ123GB").unwrap())
        .unwrap()
        .unwrap()
        .raw;
    poller.poll_round().await;
    let after_second = store
        .load(&doorstep::parcel::TrackingNumber::try_new("TQ123GB").unwrap())
        .unwrap()
        .unwrap()
        .raw;

    assert_eq!(after_first, after_second, "terminal parcel must not churn");
}

#[tokio::test]
async fn detail_page_shows_history_with_provenance() {
    let tmp = parcels_dir();
    let store = Arc::new(Store::new(tmp.path().to_path_buf()));
    let mut registry = Registry::new();
    registry.insert(Box::new(Fixed {
        id: "royal-mail",
        status: DeliveryStatus::OutForDelivery,
    }));
    Poller::new(
        store,
        doorstep::carriers::shared(registry),
        None,
        std::time::Duration::from_secs(3600),
    )
    // The fixtures carry fixed dates; don't let them age out.
    .with_stale_after_days(100_000)
    .poll_round()
    .await;

    let (status, body) = get(tmp.path(), "/parcel/TQ123GB").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Out for delivery"), "{body}");
    assert!(body.contains("carrier says so"), "{body}");
    // Provenance: the mail-derived entry and the polled one.
    assert!(body.contains("royal-mail"), "{body}");
    assert!(body.contains("mail"), "{body}");
}

#[tokio::test]
async fn raw_record_is_served_verbatim() {
    let tmp = parcels_dir();
    let (status, body) = get(tmp.path(), "/api/parcel/DHL999").await;
    assert_eq!(status, StatusCode::OK);
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["@type"], "ParcelDelivery");
    assert_eq!(parsed["provider"]["@id"], "dhl");
    assert_eq!(parsed["actualDeliveryTime"], "2026-08-12T15:30:00Z");
}

#[tokio::test]
async fn traversal_in_the_url_is_rejected() {
    let tmp = parcels_dir();
    // A path that would escape the parcels dir must not serve a file.
    let (status, _) = get(tmp.path(), "/api/parcel/..%2F..%2Fetc%2Fpasswd").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn an_unparseable_record_does_not_break_the_dashboard() {
    let tmp = parcels_dir();
    std::fs::write(tmp.path().join("BROKEN.json"), "{ not json").unwrap();
    let (status, body) = get(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Paperback"), "{body}");
}

#[tokio::test]
async fn synthesised_tracking_links_appear_for_records_without_one() {
    let tmp = tempfile::tempdir().unwrap();
    // An Amazon record as mailsift files them: no trackingUrl, since
    // its URL feature postdates most records and Amazon has no API.
    std::fs::write(
        tmp.path().join("026-1728891-1719529.json"),
        serde_json::to_vec_pretty(&json!({
            "@type": "ParcelDelivery",
            "trackingNumber": "026-1728891-1719529",
            "deliveryStatus": "OrderInTransit",
            "provider": {"@id": "amazon-uk", "name": "Amazon"}
        }))
        .unwrap(),
    )
    .unwrap();

    let (status, body) = get(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    // The number is percent-encoded with the same character set
    // mailsift uses, so hyphens arrive as %2D.
    assert!(
        body.contains("amazon.co.uk/progress-tracker/package/?orderId=026%2D1728891%2D1719529"),
        "{body}"
    );

    let (_, api) = get(tmp.path(), "/api/parcels").await;
    let parsed: Value = serde_json::from_str(&api).unwrap();
    assert!(
        parsed["current"][0]["tracking_url"]
            .as_str()
            .unwrap()
            .contains("amazon.co.uk"),
    );
}

#[tokio::test]
async fn a_stored_tracking_url_is_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("EVRI1.json"),
        serde_json::to_vec_pretty(&json!({
            "trackingNumber": "EVRI1",
            "deliveryStatus": "OnItsWay",
            "provider": {"@id": "evri"},
            "trackingUrl": "https://example.org/extractor-supplied"
        }))
        .unwrap(),
    )
    .unwrap();

    let (_, api) = get(tmp.path(), "/api/parcels").await;
    let parsed: Value = serde_json::from_str(&api).unwrap();
    assert_eq!(
        parsed["current"][0]["tracking_url"],
        "https://example.org/extractor-supplied"
    );
}

#[tokio::test]
async fn a_delivered_history_entry_moves_the_parcel_to_previous() {
    // The shape older mailsift versions left on disk: the record says
    // out for delivery, its own history says delivered.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("OZ307272718GB.json"),
        serde_json::to_vec_pretty(&json!({
            "trackingNumber": "OZ307272718GB",
            "deliveryStatus": "OutForDelivery",
            "provider": {"@id": "royal-mail", "name": "Royal Mail"},
            "history": [
                {"seen_at": "2026-08-27T19:04:13Z", "deliveryStatus": "Delivered"},
                {"seen_at": "2026-08-27T19:04:18Z", "deliveryStatus": "OutForDelivery"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let (_, api) = get(tmp.path(), "/api/parcels").await;
    let parsed: Value = serde_json::from_str(&api).unwrap();
    assert_eq!(parsed["current"].as_array().unwrap().len(), 0);
    assert_eq!(parsed["previous"][0]["status"], "Delivered");
}

#[tokio::test]
async fn a_parcel_with_no_news_for_years_is_no_longer_in_transit() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("QR092007784GB.json"),
        serde_json::to_vec_pretty(&json!({
            "trackingNumber": "QR092007784GB",
            "deliveryStatus": "OnItsWay",
            "receivedAt": "2020-10-06T09:00:00Z",
            "provider": {"@id": "royal-mail", "name": "Royal Mail"}
        }))
        .unwrap(),
    )
    .unwrap();

    // Gone quiet, so listed with the previous parcels, not in transit.
    let (_, api) = get(tmp.path(), "/api/parcels").await;
    let parsed: Value = serde_json::from_str(&api).unwrap();
    assert_eq!(parsed["current"].as_array().unwrap().len(), 0);
    assert_eq!(parsed["previous"][0]["status"], "Unknown");

    // The detail page explains why, rather than just saying Unknown.
    let (status, body) = get(tmp.path(), "/parcel/QR092007784GB").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No news for over 365 days"), "{body}");
    assert!(body.contains("On its way"), "{body}");
}

//! The dashboard: an overview of current and previous parcels.
//!
//! Renders server-side HTML with no client-side JavaScript, plus JSON
//! views of the same data so the server doubles as a data source for
//! other tools.

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::json;
use tracing::error;

use crate::parcel::{DeliveryStatus, Parcel};
use crate::store::Store;

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    /// URL prefix the app is mounted under, without a trailing slash.
    pub base_path: String,
    /// How long a delivered parcel stays listed.
    pub retain_days: i64,
    /// After how long without news a parcel's status stops being shown.
    pub stale_after_days: i64,
}

impl AppState {
    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_path, path)
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/parcel/:tracking", get(parcel_detail))
        .route("/api/parcels", get(api_parcels))
        .route("/api/parcel/:tracking", get(api_parcel))
        .with_state(state)
}

/// Normalise a `--base-path`: empty or `/` means no prefix, otherwise
/// ensure a leading and no trailing slash.
pub fn normalise_base_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return String::new();
    }
    let mut s = trimmed.trim_end_matches('/').to_string();
    if !s.starts_with('/') {
        s.insert(0, '/');
    }
    s
}

/// Split parcels into those still in flight and those that have
/// arrived. Delivered parcels older than `retain_days` drop off
/// entirely; the JSON files stay, the dashboard just stops listing
/// them.
fn partition(
    parcels: Vec<Parcel>,
    retain_days: i64,
    now: DateTime<Utc>,
) -> (Vec<Parcel>, Vec<Parcel>) {
    let cutoff = now - Duration::days(retain_days);
    let mut current = Vec::new();
    let mut previous = Vec::new();
    for parcel in parcels {
        if parcel.is_active() {
            current.push(parcel);
        } else if parcel.last_activity().is_none_or(|t| t >= cutoff) {
            previous.push(parcel);
        }
    }
    (current, previous)
}

async fn index(State(state): State<AppState>) -> Response {
    let parcels = match state.store.load_all() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    let now = Utc::now();
    let (current, previous) = partition(parcels, state.retain_days, now);

    let mut body = String::new();
    body.push_str(&format!(
        "<h1>Parcels</h1>\n<p class=\"meta\">{} in transit, {} delivered</p>\n",
        current.len(),
        previous.len()
    ));

    body.push_str("<h2>In transit</h2>\n");
    if current.is_empty() {
        body.push_str("<p class=\"empty\">Nothing on its way.</p>\n");
    } else {
        body.push_str(&parcel_table(&state, &current, now));
    }

    body.push_str("<h2>Previously delivered</h2>\n");
    if previous.is_empty() {
        body.push_str("<p class=\"empty\">No recent deliveries.</p>\n");
    } else {
        body.push_str(&parcel_table(&state, &previous, now));
    }

    Html(page("Parcels", &body)).into_response()
}

fn parcel_table(state: &AppState, parcels: &[Parcel], now: DateTime<Utc>) -> String {
    let mut out = String::from(
        "<table>\n<thead><tr><th>Status</th><th>Parcel</th><th>Carrier</th>\
         <th>Tracking</th><th>Expected</th><th>Last update</th><th></th></tr></thead>\n<tbody>\n",
    );
    for parcel in parcels {
        let detail = state.url(&format!("/parcel/{}", parcel.tracking_number));
        let expected = parcel
            .expected_arrival
            .map(|d| d.format("%a %-d %b").to_string())
            .unwrap_or_else(|| "-".into());
        let last = parcel
            .last_activity()
            .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "-".into());
        // Link straight out to the carrier's own page, which is
        // where you go to actually do something about a parcel.
        let track = match parcel.tracking_url() {
            Some(url) => format!(
                "<a href=\"{}\" rel=\"noopener noreferrer\">track</a>",
                escape(&url)
            ),
            None => String::new(),
        };
        out.push_str(&format!(
            "<tr><td>{status}</td><td><a href=\"{detail}\">{name}</a></td>\
             <td>{carrier}</td><td class=\"mono\">{tracking}</td>\
             <td>{expected}</td><td>{last}</td><td>{track}</td></tr>\n",
            status = status_badge(parcel.display_status(now, state.stale_after_days)),
            detail = escape(&detail),
            name = escape(parcel.description.as_deref().unwrap_or("Parcel")),
            carrier = escape(parcel.carrier_label()),
            tracking = escape(&parcel.tracking_number),
            expected = escape(&expected),
            last = escape(&last),
        ));
    }
    out.push_str("</tbody>\n</table>\n");
    out
}

fn status_badge(status: DeliveryStatus) -> String {
    let class = match status {
        DeliveryStatus::Delivered => "delivered",
        DeliveryStatus::OutForDelivery => "out",
        DeliveryStatus::OnItsWay => "transit",
        DeliveryStatus::Problem | DeliveryStatus::Returned => "problem",
        DeliveryStatus::Scheduled | DeliveryStatus::Unknown => "pending",
    };
    format!(
        "<span class=\"badge {class}\">{}</span>",
        escape(status.label())
    )
}

async fn parcel_detail(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
) -> Response {
    let parcel = match state.store.load(&tracking) {
        Ok(Some(parcel)) => parcel,
        Ok(None) => return not_found(),
        Err(e) => return internal_error("loading parcel", e),
    };

    let mut body = format!(
        "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>{}</h1>\n",
        escape(&state.url("/")),
        escape(parcel.description.as_deref().unwrap_or("Parcel"))
    );
    let now = Utc::now();
    body.push_str(&format!(
        "<p>{}</p>\n",
        status_badge(parcel.display_status(now, state.stale_after_days))
    ));
    // Say why the status is Unknown, rather than leaving it a mystery.
    if parcel.is_stale(now, state.stale_after_days) {
        body.push_str(&format!(
            "<p class=\"meta\">No news for over {} days; the last status recorded was \
             {}.</p>\n",
            state.stale_after_days,
            escape(parcel.effective_status().label())
        ));
    }

    body.push_str("<dl>\n");
    body.push_str(&definition("Tracking number", &parcel.tracking_number));
    body.push_str(&definition("Carrier", parcel.carrier_label()));
    if let Some(merchant) = &parcel.merchant {
        body.push_str(&definition("From", merchant));
    }
    if let Some(expected) = parcel.expected_arrival {
        body.push_str(&definition(
            "Expected",
            &expected.format("%A %-d %B %Y").to_string(),
        ));
    }
    if let Some(delivered) = parcel.delivered_at {
        body.push_str(&definition(
            "Delivered",
            &delivered.format("%Y-%m-%d %H:%M").to_string(),
        ));
    }
    if let Some(polled) = parcel.last_polled {
        body.push_str(&definition(
            "Last polled",
            &polled.format("%Y-%m-%d %H:%M").to_string(),
        ));
    }
    if let Some(url) = parcel.tracking_url() {
        body.push_str(&format!(
            "<dt>Track</dt><dd><a href=\"{u}\" rel=\"noopener noreferrer\">{u}</a></dd>\n",
            u = escape(&url)
        ));
    }
    body.push_str("</dl>\n");

    body.push_str("<h2>History</h2>\n");
    if parcel.events.is_empty() {
        body.push_str("<p class=\"empty\">No history recorded.</p>\n");
    } else {
        body.push_str(
            "<table>\n<thead><tr><th>When</th><th>Status</th><th>Detail</th>\
                       <th>Source</th></tr></thead>\n<tbody>\n",
        );
        // Newest first: the useful end of a parcel's history is the
        // recent end.
        for event in parcel.events.iter().rev() {
            let when = event
                .seen_at
                .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "-".into());
            let detail = match (&event.description, &event.location) {
                (Some(d), Some(l)) => format!("{d} ({l})"),
                (Some(d), None) => d.clone(),
                (None, Some(l)) => l.clone(),
                (None, None) => "-".into(),
            };
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
                escape(&when),
                escape(event.status.as_deref().unwrap_or("-")),
                escape(&detail),
                escape(event.source.as_deref().unwrap_or("-")),
            ));
        }
        body.push_str("</tbody>\n</table>\n");
    }

    body.push_str(&format!(
        "<p><a href=\"{}\">Raw JSON</a></p>\n",
        escape(&state.url(&format!("/api/parcel/{}", parcel.tracking_number)))
    ));

    Html(page(&parcel.tracking_number, &body)).into_response()
}

fn definition(term: &str, value: &str) -> String {
    format!("<dt>{}</dt><dd>{}</dd>\n", escape(term), escape(value))
}

/// The JSON summary of a parcel, for the API views.
#[derive(Serialize)]
struct ParcelSummary {
    tracking_number: String,
    status: DeliveryStatus,
    carrier: String,
    description: Option<String>,
    merchant: Option<String>,
    tracking_url: Option<String>,
    expected_arrival: Option<String>,
    delivered_at: Option<String>,
    last_polled: Option<String>,
}

impl ParcelSummary {
    fn new(parcel: &Parcel, now: DateTime<Utc>, stale_after_days: i64) -> Self {
        Self {
            tracking_number: parcel.tracking_number.clone(),
            status: parcel.display_status(now, stale_after_days),
            carrier: parcel.carrier_label().to_string(),
            description: parcel.description.clone(),
            merchant: parcel.merchant.clone(),
            tracking_url: parcel.tracking_url(),
            expected_arrival: parcel.expected_arrival.map(|d| d.to_string()),
            delivered_at: parcel.delivered_at.map(|t| t.to_rfc3339()),
            last_polled: parcel.last_polled.map(|t| t.to_rfc3339()),
        }
    }
}

async fn api_parcels(State(state): State<AppState>) -> Response {
    let parcels = match state.store.load_all() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    let now = Utc::now();
    let (current, previous) = partition(parcels, state.retain_days, now);
    let summarise = |parcels: &[Parcel]| {
        parcels
            .iter()
            .map(|p| ParcelSummary::new(p, now, state.stale_after_days))
            .collect::<Vec<_>>()
    };
    Json(json!({
        "current": summarise(&current),
        "previous": summarise(&previous),
    }))
    .into_response()
}

/// The full on-disk record, so callers can see fields mailroom's own
/// model doesn't model.
async fn api_parcel(State(state): State<AppState>, UrlPath(tracking): UrlPath<String>) -> Response {
    match state.store.load(&tracking) {
        Ok(Some(parcel)) => Json(parcel.raw).into_response(),
        Ok(None) => not_found(),
        Err(e) => internal_error("loading parcel", e),
    }
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Html(page(
            "Not found",
            "<h1>Not found</h1>\n<p>No such parcel.</p>\n",
        )),
    )
        .into_response()
}

/// Log the cause, show the client a bare message: the error text can
/// name filesystem paths.
fn internal_error(context: &str, error: anyhow::Error) -> Response {
    error!(context, error = %error, "request failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Html(page(
            "Error",
            "<h1>Error</h1>\n<p>Something went wrong; check the server log.</p>\n",
        )),
    )
        .into_response()
}

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{} - mailroom</title>\n<style>{}</style>\n</head>\n<body>\n{}</body>\n</html>\n",
        escape(title),
        STYLE,
        body
    )
}

const STYLE: &str = "
:root { color-scheme: light dark; }
body { font-family: system-ui, sans-serif; margin: 2rem auto; max-width: 60rem;
       padding: 0 1rem; line-height: 1.5; }
h1 { font-size: 1.6rem; margin-bottom: 0.2rem; }
h2 { font-size: 1.2rem; margin-top: 2rem; }
table { border-collapse: collapse; width: 100%; }
th, td { text-align: left; padding: 0.4rem 0.6rem; border-bottom: 1px solid #8884; }
th { font-weight: 600; font-size: 0.85rem; text-transform: uppercase; opacity: 0.7; }
.mono { font-family: ui-monospace, monospace; font-size: 0.9em; }
.meta, .empty { opacity: 0.7; }
.badge { display: inline-block; padding: 0.1rem 0.5rem; border-radius: 0.7rem;
         font-size: 0.8rem; white-space: nowrap; }
.badge.delivered { background: #2e7d3222; color: #2e7d32; }
.badge.out { background: #ef6c0022; color: #ef6c00; }
.badge.transit { background: #1565c022; color: #1565c0; }
.badge.problem { background: #c6282822; color: #c62828; }
.badge.pending { background: #8884; }
dt { font-weight: 600; font-size: 0.85rem; opacity: 0.7; }
dd { margin: 0 0 0.6rem 0; }
";

fn escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Serve until the process is asked to stop.
pub async fn serve(listen: &str, state: AppState) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    tracing::info!(addr = %listener.local_addr()?, "listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serving HTTP")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parcel::Parcel;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::json;
    use tower::ServiceExt;

    #[test]
    fn base_path_normalisation() {
        assert_eq!(normalise_base_path(""), "");
        assert_eq!(normalise_base_path("/"), "");
        assert_eq!(normalise_base_path("mailroom"), "/mailroom");
        assert_eq!(normalise_base_path("/mailroom/"), "/mailroom");
        assert_eq!(normalise_base_path("  /a/b/  "), "/a/b");
    }

    #[test]
    fn escaping_closes_html_injection() {
        assert_eq!(
            escape("<script>alert(\"x\" & 'y')</script>"),
            "&lt;script&gt;alert(&quot;x&quot; &amp; &#39;y&#39;)&lt;/script&gt;"
        );
    }

    /// Build a Parcel from a JSON literal, via a throwaway file --
    /// `Parcel::load` is the only public constructor.
    fn parcel(value: serde_json::Value) -> Parcel {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), serde_json::to_vec(&value).unwrap()).unwrap();
        Parcel::load(tmp.path()).unwrap()
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-08-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn partition_splits_active_from_delivered() {
        let parcels = vec![
            parcel(json!({"trackingNumber": "ACTIVE", "deliveryStatus": "OnItsWay"})),
            parcel(json!({
                "trackingNumber": "RECENT",
                "deliveryStatus": "Delivered",
                "actualDeliveryTime": "2026-08-28T10:00:00Z"
            })),
        ];
        let (current, previous) = partition(parcels, 90, now());
        assert_eq!(
            current
                .iter()
                .map(|p| p.tracking_number.as_str())
                .collect::<Vec<_>>(),
            ["ACTIVE"]
        );
        assert_eq!(
            previous
                .iter()
                .map(|p| p.tracking_number.as_str())
                .collect::<Vec<_>>(),
            ["RECENT"]
        );
    }

    #[test]
    fn partition_drops_deliveries_past_the_retention_window() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "OLD",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2026-01-02T10:00:00Z"
        }))];
        let (current, previous) = partition(parcels, 90, now());
        assert!(current.is_empty());
        assert!(previous.is_empty());
    }

    #[test]
    fn partition_treats_returned_as_previous() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "BACK",
            "deliveryStatus": "Returned",
            "receivedAt": "2026-08-20T10:00:00Z"
        }))];
        let (current, previous) = partition(parcels, 90, now());
        assert!(current.is_empty());
        assert_eq!(previous.len(), 1);
    }

    fn test_state(dir: &std::path::Path) -> AppState {
        AppState {
            store: Arc::new(Store::new(dir.to_path_buf())),
            base_path: String::new(),
            retain_days: 90,
            stale_after_days: 365,
        }
    }

    async fn body_string(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn populated_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("TQ123GB.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "TQ123GB",
                "deliveryStatus": "OutForDelivery",
                "description": "Paperback",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "receivedAt": "2026-08-29T09:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        tmp
    }

    #[tokio::test]
    async fn index_lists_parcels() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("TQ123GB"), "{body}");
        assert!(body.contains("Out for delivery"), "{body}");
        assert!(body.contains("Royal Mail"), "{body}");
    }

    #[tokio::test]
    async fn index_reports_both_sections_when_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("Nothing on its way."), "{body}");
        assert!(body.contains("No recent deliveries."), "{body}");
    }

    #[tokio::test]
    async fn detail_page_renders() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/parcel/TQ123GB")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("Paperback"), "{body}");
    }

    #[tokio::test]
    async fn unknown_parcel_is_404() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/parcel/NOSUCH")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn api_parcels_splits_current_and_previous() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/api/parcels")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(parsed["current"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["current"][0]["tracking_number"], "TQ123GB");
        assert_eq!(parsed["current"][0]["status"], "OutForDelivery");
        assert_eq!(parsed["previous"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn api_parcel_returns_the_raw_record() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/api/parcel/TQ123GB")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(parsed["provider"]["@id"], "royal-mail");
    }

    #[tokio::test]
    async fn base_path_prefixes_generated_links() {
        let tmp = populated_dir();
        let mut state = test_state(tmp.path());
        state.base_path = "/mailroom".into();
        let response = router(state)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("href=\"/mailroom/parcel/TQ123GB\""), "{body}");
    }
}

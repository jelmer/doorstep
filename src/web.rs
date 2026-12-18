//! The dashboard: an overview of current and previous parcels.
//!
//! Renders server-side HTML with no client-side JavaScript, plus JSON
//! views of the same data so the server doubles as a data source for
//! other tools.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Form, Json, Router};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::error;
use utoipa::{IntoParams, OpenApi, ToSchema};

use crate::carriers::{CARRIERS, CarrierInfo, PollMethod, Registry, SharedRegistry, info_for};
use crate::config::Config;
use crate::geocode::Geocoder;
use crate::notify::Notifier;
use crate::parcel::{DeliveryStatus, ExpectedArrival, Item, Parcel, PickupUrgency};
use crate::poller::{RefreshOutcome, refresh_parcel};
use crate::receipts::Receipts;
use crate::settings::{self, CarrierUpdate, SettingsForm, Snapshot};
use crate::stats::Stats;
use crate::store::{SaveOutcome, Store};

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    /// The carrier clients used both by the poller and by the manual
    /// refresh button. May be empty if no credentials are configured;
    /// refresh handlers report that back to the caller rather than
    /// silently doing nothing.
    pub carriers: SharedRegistry,
    /// Push-notification sink, when configured. Manual refreshes go
    /// through the same path as the periodic poller, so a status change
    /// from clicking the button notifies just like an automatic one.
    pub notifier: Option<Arc<Notifier>>,
    /// URL prefix the app is mounted under, without a trailing slash.
    pub base_path: String,
    /// How long a delivered parcel stays listed.
    pub retain_days: i64,
    /// After how long without news a parcel's status stops being shown.
    pub stale_after_days: i64,
    /// `[user] postcode` from the config; None when unset. Prefills the
    /// add-parcel form and stands in for a missing delivery postcode when
    /// refreshing a parcel.
    pub default_postcode: Option<String>,
    /// Order receipts to fill in parcel contents from, when configured.
    pub receipts_dir: Option<PathBuf>,
    /// Gap between poll rounds, shown on the detail view so a parcel's
    /// staleness is legible. One global interval covers every carrier.
    pub poll_interval: std::time::Duration,
    /// The live config, held for the settings panel. `None` in test
    /// setups that don't need settings; the panel refuses to save when
    /// unset. The settings handler rebuilds the carrier registry on
    /// each successful save and swaps it into `carriers`.
    pub config: Option<Arc<std::sync::Mutex<Config>>>,
    /// Per-source API-call counters, shared with the poller so the
    /// stats page can show whether carriers and aggregators are
    /// actually being reached.
    pub call_stats: crate::call_stats::CallStats,
    /// Location lookups for the map; `None` when `[map]` is disabled.
    pub geocoder: Option<Arc<Geocoder>>,
    /// Zone the HTML pages show times in. The JSON API gives each
    /// timestamp in the offset it was recorded with.
    pub timezone: Tz,
}

impl AppState {
    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_path, path)
    }

    fn format_time(&self, t: DateTime<FixedOffset>, fmt: &str) -> String {
        t.with_timezone(&self.timezone).format(fmt).to_string()
    }

    /// The current time with the display zone's offset, for the
    /// timestamps doorstep writes itself.
    fn now(&self) -> DateTime<FixedOffset> {
        crate::parcel::local_now(self.timezone)
    }

    /// The user's date at `now`, which is what overdue is judged against.
    fn today(&self, now: DateTime<Utc>) -> NaiveDate {
        now.with_timezone(&self.timezone).date_naive()
    }

    /// The receipts index, reread per request like the parcels so new
    /// receipts show up without a restart.
    fn receipts(&self) -> Result<Receipts> {
        match &self.receipts_dir {
            Some(dir) => Receipts::load(dir),
            None => Ok(Receipts::default()),
        }
    }

    /// Every parcel, with its contents filled in from receipts.
    fn load_parcels(&self) -> Result<Vec<Parcel>> {
        let mut parcels = self.store.load_all()?;
        let receipts = self.receipts()?;
        parcels.iter_mut().for_each(|p| receipts.apply(p));
        Ok(parcels)
    }

    /// One parcel, with its contents filled in from receipts.
    fn load_parcel(
        &self,
        tracking_number: &crate::parcel::TrackingNumber,
    ) -> Result<Option<Parcel>> {
        let Some(mut parcel) = self.store.load(tracking_number)? else {
            return Ok(None);
        };
        self.receipts()?.apply(&mut parcel);
        Ok(Some(parcel))
    }
}

/// The OpenAPI document describing doorstep's JSON API. Served as JSON
/// at `/api/openapi.json`; with the `swagger-ui` cargo feature on,
/// Swagger UI picks it up at `/swagger-ui`.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "doorstep",
        description = "Dashboard and carrier-tracking poller for mailsift's parcel records.",
    ),
    paths(
        api_parcels,
        api_stats,
        api_carriers,
        api_parcel,
        api_put_parcel,
        api_delete_parcel,
        api_refresh_parcel,
        api_parcel_summary,
        api_mark_delivered,
        api_set_postcode,
    ),
    components(schemas(
        ApiError,
        CarrierMethod,
        CarrierSummary,
        crate::parcel::DeliveryStatus,
        crate::parcel::ExpectedArrival,
        crate::parcel::Item,
        crate::parcel::PickupUrgency,
        crate::stats::Bucket,
        crate::stats::DeliveryTime,
        crate::stats::DispatchToDelivery,
        crate::stats::MonthCount,
        crate::stats::OnTime,
        crate::stats::Stats,
        ParcelList,
        ParcelSummary,
        PickupSummary,
        Polling,
        PostcodeBody,
        RefreshResponse,
    )),
    tags(
        (name = "parcels", description = "Parcels and their status"),
        (name = "carriers", description = "Known carriers and how they are polled"),
    ),
)]
pub struct ApiDoc;

pub fn router(state: AppState) -> Router {
    let router = Router::new()
        .route("/", get(index))
        .route("/stats", get(stats_page))
        .route("/carriers", get(carriers_page))
        .route("/map", get(map_page))
        .route("/add", get(add_form).post(add_submit))
        .route("/parcel/:tracking", get(parcel_detail))
        .route(
            "/parcel/:tracking/refresh",
            axum::routing::post(refresh_form),
        )
        .route(
            "/parcel/:tracking/postcode",
            axum::routing::post(postcode_form),
        )
        .route(
            "/parcel/:tracking/delivered",
            axum::routing::post(mark_delivered_form),
        )
        .route("/settings", get(settings_form).post(settings_submit))
        .route("/metrics", get(metrics))
        .route("/api/parcels", get(api_parcels))
        .route("/api/stats", get(api_stats))
        .route("/api/carriers", get(api_carriers))
        .route(
            "/api/parcel/:tracking",
            get(api_parcel)
                .put(api_put_parcel)
                .delete(api_delete_parcel),
        )
        .route(
            "/api/parcel/:tracking/refresh",
            axum::routing::post(api_refresh_parcel),
        )
        .route("/api/parcel/:tracking/summary", get(api_parcel_summary))
        .route(
            "/api/parcel/:tracking/delivered",
            axum::routing::post(api_mark_delivered),
        )
        .route(
            "/api/parcel/:tracking/postcode",
            axum::routing::put(api_set_postcode),
        );

    #[cfg(not(feature = "swagger-ui"))]
    let router = router.route("/api/openapi.json", get(openapi_json));

    #[cfg(feature = "swagger-ui")]
    let router = router.merge(
        utoipa_swagger_ui::SwaggerUi::new("/swagger-ui")
            .url("/api/openapi.json", ApiDoc::openapi()),
    );

    router.with_state(state)
}

#[cfg(not(feature = "swagger-ui"))]
async fn openapi_json() -> Response {
    Json(ApiDoc::openapi()).into_response()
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

/// Split parcels into those still in flight and the rest: arrived, or
/// gone quiet for `stale_after_days`. Those older than `retain_days`
/// drop off entirely; the JSON files stay, the dashboard just stops
/// listing them.
fn partition(
    parcels: Vec<Parcel>,
    retain_days: i64,
    stale_after_days: i64,
    now: DateTime<Utc>,
) -> (Vec<Parcel>, Vec<Parcel>) {
    let cutoff = now - Duration::days(retain_days);
    let mut current = Vec::new();
    let mut previous = Vec::new();
    for parcel in parcels {
        if parcel.is_in_flight(now, stale_after_days) {
            current.push(parcel);
        } else if parcel.last_activity().is_none_or(|t| t >= cutoff) {
            previous.push(parcel);
        }
    }
    (current, previous)
}

/// Query-string fields the index page accepts for search and filter.
/// Both are optional; missing fields mean no filter of that kind.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(default)]
pub struct IndexQuery {
    /// Free-text search matched against tracking number, description,
    /// carrier, merchant, order number and item names.
    /// Case-insensitive substring.
    pub q: String,
    /// Restrict to parcels whose display status matches. Values are the
    /// `DeliveryStatus::as_str()` names; blank means no restriction.
    pub status: String,
}

impl IndexQuery {
    fn is_empty(&self) -> bool {
        self.q.trim().is_empty() && self.status.trim().is_empty()
    }

    fn status_filter(&self) -> Option<DeliveryStatus> {
        let s = self.status.trim();
        if s.is_empty() {
            None
        } else {
            Some(DeliveryStatus::parse(s))
        }
    }
}

/// Keep parcels whose visible fields match `query.q` and whose status
/// matches `query.status`. An empty query is the identity filter.
fn apply_filter(
    parcels: Vec<Parcel>,
    query: &IndexQuery,
    now: DateTime<Utc>,
    stale_after_days: i64,
) -> Vec<Parcel> {
    if query.is_empty() {
        return parcels;
    }
    let needle = query.q.trim().to_lowercase();
    let status = query.status_filter();
    parcels
        .into_iter()
        .filter(|p| {
            if let Some(want) = status
                && p.display_status(now, stale_after_days) != want
            {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            search_fields(p).any(|s| s.to_lowercase().contains(&needle))
        })
        .collect()
}

async fn index(State(state): State<AppState>, Query(query): Query<IndexQuery>) -> Response {
    let parcels = match state.load_parcels() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    let now = Utc::now();
    // Built before filtering, so a search does not hide a parcel about
    // to be sent back.
    let reminder = pickup_reminder(&state, &parcels, now);
    let filtered = apply_filter(parcels, &query, now, state.stale_after_days);
    let (current, previous) = partition(filtered, state.retain_days, state.stale_after_days, now);

    let map_link = if state.geocoder.is_some() {
        format!(
            "<a class=\"action\" href=\"{}\">Map</a> ",
            escape(&state.url("/map"))
        )
    } else {
        String::new()
    };
    let mut body = String::new();
    body.push_str(&format!(
        "<h1>Parcels</h1>\n<p class=\"meta\">\
         <span data-count=\"transit\">{}</span> in transit, \
         <span data-count=\"delivered\">{}</span> delivered \
         <a class=\"action\" href=\"{}\">Add a parcel</a> \
         {map_link}\
         <a class=\"action\" href=\"{}\">Statistics</a> \
         <a class=\"action\" href=\"{}\">Carriers</a> \
         <a class=\"action\" href=\"{}\">Settings</a></p>\n",
        current.len(),
        previous.len(),
        escape(&state.url("/add")),
        escape(&state.url("/stats")),
        escape(&state.url("/carriers")),
        escape(&state.url("/settings")),
    ));

    body.push_str(&reminder);
    body.push_str(&search_form(&state, &query));

    body.push_str(&parcel_section(
        &state,
        Section {
            id: "transit",
            heading: "In transit",
            empty_text: "Nothing on its way.",
            no_match_text: "No matches in transit.",
        },
        &current,
        now,
        query.is_empty(),
    ));
    body.push_str(&parcel_section(
        &state,
        Section {
            id: "delivered",
            heading: "Previously delivered",
            empty_text: "No recent deliveries.",
            no_match_text: "No matches in previous deliveries.",
        },
        &previous,
        now,
        query.is_empty(),
    ));

    body.push_str(FILTER_SCRIPT);
    Html(page("Parcels", &body)).into_response()
}

/// CSS class for a row or field whose pickup deadline needs attention.
fn pickup_class(urgency: PickupUrgency) -> &'static str {
    match urgency {
        PickupUrgency::DueSoon => "pickup-due",
        PickupUrgency::Expired => "pickup-expired",
    }
}

/// A banner listing parcels in flight that need collecting soon or
/// should have been collected already, soonest deadline first. Empty
/// when there are none.
fn pickup_reminder(state: &AppState, parcels: &[Parcel], now: DateTime<Utc>) -> String {
    let mut due: Vec<(DateTime<FixedOffset>, PickupUrgency, &Parcel)> = parcels
        .iter()
        .filter(|p| p.is_in_flight(now, state.stale_after_days))
        .filter_map(|p| Some((p.pickup_deadline()?, p.pickup_urgency(now)?, p)))
        .collect();
    if due.is_empty() {
        return String::new();
    }
    due.sort_by_key(|(deadline, _, _)| *deadline);
    let mut out = String::from("<section class=\"pickup-reminder\">\n<h2>To collect</h2>\n<ul>\n");
    for (deadline, urgency, parcel) in due {
        let pickup = parcel.pickup();
        let location = pickup
            .and_then(|e| e.location.as_deref())
            .map(|l| format!(" at {}", escape(l)))
            .unwrap_or_default();
        let code = pickup
            .and_then(|e| e.pickup_code.as_deref())
            .map(|c| format!(", code <span class=\"mono\">{}</span>", escape(c)))
            .unwrap_or_default();
        let deadline_text = match urgency {
            PickupUrgency::DueSoon => "collect by",
            PickupUrgency::Expired => "was due by",
        };
        out.push_str(&format!(
            "<li class=\"{class}\"><a href=\"{detail}\">{name}</a>{location}{code}, \
             {deadline_text} {deadline} <span class=\"badge {class}\">{label}</span></li>\n",
            class = pickup_class(urgency),
            detail = escape(&state.url(&format!("/parcel/{}", parcel.tracking_number))),
            name = escape(&list_title(parcel).0),
            deadline = state.format_time(deadline, "%Y-%m-%d %H:%M"),
            label = urgency.label(),
        ));
    }
    out.push_str("</ul>\n</section>\n");
    out
}

/// The search/filter bar rendered above the tables. Submits back to `/`
/// as a GET so the query is bookmarkable and there is no JavaScript.
fn search_form(state: &AppState, query: &IndexQuery) -> String {
    let options = [
        ("", "Any status"),
        ("Scheduled", "Scheduled"),
        ("OnItsWay", "On its way"),
        ("OutForDelivery", "Out for delivery"),
        ("Delivered", "Delivered"),
        ("Returned", "Returned"),
        ("Problem", "Problem"),
        ("Unknown", "Unknown"),
    ];
    let selected = query.status.trim();
    let mut out = format!(
        "<form class=\"filter\" method=\"get\" action=\"{}\">\n\
         <label>Search <input type=\"search\" name=\"q\" value=\"{}\" \
         placeholder=\"tracking, contents, sender, carrier\"></label>\n\
         <label>Status <select name=\"status\">\n",
        escape(&state.url("/")),
        escape(query.q.trim()),
    );
    for (value, label) in options {
        let sel = if value == selected { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>\n",
            escape(value),
            sel,
            escape(label),
        ));
    }
    out.push_str("</select></label>\n<button type=\"submit\">Filter</button>\n");
    // The Clear link is always rendered so the client-side filter can
    // toggle its visibility; when no filter is active it stays hidden.
    let hidden = if query.is_empty() { " hidden" } else { "" };
    out.push_str(&format!(
        "<a class=\"action\" href=\"{}\"{}>Clear</a>\n",
        escape(&state.url("/")),
        hidden,
    ));
    out.push_str("</form>\n");
    out
}

fn parcel_table(state: &AppState, parcels: &[Parcel], now: DateTime<Utc>) -> String {
    let mut out = String::from(
        "<table>\n<thead><tr><th>Status</th><th>Parcel</th><th>Carrier</th>\
         <th>Tracking</th><th>Expected</th><th>Last update</th></tr></thead>\n<tbody>\n",
    );
    for parcel in parcels {
        let detail = state.url(&format!("/parcel/{}", parcel.tracking_number));
        let overdue = parcel.is_overdue(state.today(now));
        let expected = list_expected(parcel, state.timezone);
        let expected_cell = if overdue {
            format!(
                "<td class=\"overdue\" title=\"Overdue\">{}</td>",
                escape(&expected)
            )
        } else {
            format!("<td>{}</td>", escape(&expected))
        };
        let last = parcel
            .last_activity()
            .map(|t| state.format_time(t, "%Y-%m-%d %H:%M"))
            .unwrap_or_else(|| "-".into());
        // The tracking number links straight to the carrier's own
        // page when we know one, since that's where you go to actually
        // do something about a parcel.
        let tracking_cell = match parcel.tracking_url() {
            Some(url) => format!(
                "<a href=\"{}\" rel=\"noopener noreferrer\">{}</a>",
                escape(&url),
                escape(parcel.tracking_number.as_str()),
            ),
            None => escape(parcel.tracking_number.as_str()),
        };
        let row_classes: Vec<&str> = overdue
            .then_some("overdue")
            .into_iter()
            .chain(parcel.pickup_urgency(now).map(pickup_class))
            .collect();
        let row_class = if row_classes.is_empty() {
            String::new()
        } else {
            format!(" class=\"{}\"", row_classes.join(" "))
        };
        // Data attributes let the client-side filter narrow rows without
        // a round trip; kept in sync with what apply_filter checks server-side.
        let display_status = parcel.display_status(now, state.stale_after_days);
        let search_haystack = row_search_haystack(parcel);
        let (title, tooltip) = list_title(parcel);
        let title_attr = tooltip
            .map(|t| format!(" title=\"{}\"", escape(&t)))
            .unwrap_or_default();
        let sender = parcel
            .merchant
            .as_deref()
            .map(|m| format!("<span class=\"sender\">{}</span>", escape(m)))
            .unwrap_or_default();
        out.push_str(&format!(
            "<tr{row_class} data-status=\"{status_value}\" data-search=\"{search}\">\
             <td>{status}</td><td><a href=\"{detail}\"{title_attr}>{name}</a>{sender}</td>\
             <td>{carrier}</td><td class=\"mono\">{tracking_cell}</td>\
             {expected_cell}<td>{last}</td></tr>\n",
            status_value = display_status.as_str(),
            search = escape(&search_haystack),
            status = status_badge(display_status),
            detail = escape(&detail),
            name = escape(&title),
            carrier = escape(parcel.carrier_label()),
        ));
    }
    out.push_str("</tbody>\n</table>\n");
    out
}

/// Text for the index's Expected column: the delivery time once the
/// parcel has arrived, the promised date before that. The promised
/// date is the carrier's own and is shown as is.
fn list_expected(parcel: &Parcel, tz: Tz) -> String {
    let delivered = parcel
        .delivery_time()
        .filter(|_| parcel.effective_status() == DeliveryStatus::Delivered);
    match (delivered, parcel.expected_arrival) {
        (Some(t), _) => format!(
            "Delivered {}",
            t.with_timezone(&tz).format("%a %-d %b %H:%M")
        ),
        (None, Some(d)) => d.format("%a %-d %b").to_string(),
        (None, None) => "-".into(),
    }
}

struct Section {
    id: &'static str,
    heading: &'static str,
    empty_text: &'static str,
    no_match_text: &'static str,
}

/// Render one of the two parcel sections on the index. Both the table
/// (when non-empty) and the "no matches" placeholder are emitted so
/// the client-side filter can flip between them without a reload; the
/// placeholder is hidden initially unless the server-side filter also
/// found nothing.
fn parcel_section(
    state: &AppState,
    section: Section,
    parcels: &[Parcel],
    now: DateTime<Utc>,
    unfiltered: bool,
) -> String {
    let mut out = format!(
        "<section data-section=\"{}\">\n<h2>{}</h2>\n",
        section.id,
        escape(section.heading),
    );
    let table_hidden = if parcels.is_empty() { " hidden" } else { "" };
    out.push_str(&format!("<div data-role=\"table\"{table_hidden}>\n"));
    if !parcels.is_empty() {
        out.push_str(&parcel_table(state, parcels, now));
    }
    out.push_str("</div>\n");
    let placeholder_hidden = if parcels.is_empty() { "" } else { " hidden" };
    let initial_text = if unfiltered {
        section.empty_text
    } else {
        section.no_match_text
    };
    out.push_str(&format!(
        "<p class=\"empty\" data-role=\"empty\" \
         data-empty=\"{}\" data-no-match=\"{}\"{}>{}</p>\n",
        escape(section.empty_text),
        escape(section.no_match_text),
        placeholder_hidden,
        escape(initial_text),
    ));
    out.push_str("</section>\n");
    out
}

/// The fields a search matches against, both server-side and in the
/// client-side filter.
fn search_fields(parcel: &Parcel) -> impl Iterator<Item = &str> {
    [
        Some(parcel.tracking_number.as_str()),
        Some(parcel.carrier_label()),
        parcel.description.as_deref(),
        parcel.carrier_id.as_deref(),
        parcel.merchant.as_deref(),
        parcel.order_number.as_deref(),
    ]
    .into_iter()
    .flatten()
    .chain(parcel.items.iter().map(|i| i.name.as_str()))
}

/// Lowercased haystack for the client-side search filter.
fn row_search_haystack(parcel: &Parcel) -> String {
    search_fields(parcel)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Longest item name shown in the parcel list before it is cut short.
/// Amazon product titles run to a couple of hundred characters.
const TITLE_MAX_CHARS: usize = 60;

/// What to call a parcel in the list, plus the untruncated text for a
/// tooltip when the name had to be shortened.
fn list_title(parcel: &Parcel) -> (String, Option<String>) {
    if let Some(description) = &parcel.description {
        return (description.clone(), None);
    }
    let Some((first, rest)) = parcel.items.split_first() else {
        return ("Parcel".into(), None);
    };
    let mut title = truncate(&first.name, TITLE_MAX_CHARS);
    if !rest.is_empty() {
        title.push_str(&format!(" and {} more", rest.len()));
    }
    let full = parcel
        .items
        .iter()
        .map(|i| i.name.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let tooltip = (full != title).then_some(full);
    (title, tooltip)
}

/// Cut `text` to at most `max` characters plus an ellipsis, at a word
/// boundary when there is one reasonably close to the limit.
fn truncate(text: &str, max: usize) -> String {
    let Some((cut, _)) = text.char_indices().nth(max) else {
        return text.to_string();
    };
    let head = &text[..cut];
    let head = match head.rfind(char::is_whitespace) {
        Some(space) if space >= cut / 2 => &head[..space],
        _ => head,
    };
    let head = head.trim_end_matches(|c: char| c.is_whitespace() || c.is_ascii_punctuation());
    format!("{head}\u{2026}")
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
    let Ok(tracking) = crate::parcel::TrackingNumber::try_new(tracking) else {
        return not_found();
    };
    let parcel = match state.load_parcel(&tracking) {
        Ok(Some(parcel)) => parcel,
        Ok(None) => return not_found(),
        Err(e) => return internal_error("loading parcel", e),
    };

    let mut body = format!(
        "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>{}</h1>\n",
        escape(&state.url("/")),
        escape(&list_title(&parcel).0)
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
    match parcel.tracking_url() {
        Some(url) => body.push_str(&format!(
            "<dt>Tracking number</dt><dd><a href=\"{}\" rel=\"noopener noreferrer\">{}</a></dd>\n",
            escape(&url),
            escape(parcel.tracking_number.as_str()),
        )),
        None => body.push_str(&definition(
            "Tracking number",
            parcel.tracking_number.as_str(),
        )),
    }
    body.push_str(&definition("Carrier", parcel.carrier_label()));
    if let Some(merchant) = &parcel.merchant {
        body.push_str(&definition("From", merchant));
    }
    if let Some(order_number) = &parcel.order_number {
        body.push_str(&definition("Order number", order_number));
    }
    if let Some(expected) = parcel.expected_arrival {
        let formatted = format_expected_arrival(
            expected,
            parcel.expected_arrival_from,
            parcel.expected_arrival_until,
        );
        if parcel.is_overdue(state.today(now)) {
            body.push_str(&format!(
                "<dt>Expected</dt><dd class=\"overdue\">{} <span class=\"badge overdue\">Overdue</span></dd>\n",
                escape(&formatted),
            ));
        } else {
            body.push_str(&definition("Expected", &formatted));
        }
    }
    if let Some(delivered) = parcel.delivery_time() {
        body.push_str(&definition(
            "Delivered",
            &state.format_time(delivered, "%Y-%m-%d %H:%M"),
        ));
    }
    if let Some(polled) = parcel.last_polled {
        body.push_str(&definition(
            "Last polled",
            &state.format_time(polled, "%Y-%m-%d %H:%M"),
        ));
    }
    if needs_postcode(&parcel) {
        // Prompt for the postcode inline rather than link to a "not
        // found" page.
        let default = state.default_postcode.as_deref().unwrap_or("");
        body.push_str(&format!(
            "<dt>Track</dt><dd>\
             <form method=\"post\" action=\"{action}\" class=\"postcode\">\
             <label>Postcode needed for a tracking link:<br>\
             <input type=\"text\" name=\"postcode\" value=\"{default}\" required autofocus>\
             </label> \
             <button type=\"submit\">Save</button>\
             </form></dd>\n",
            action = escape(&state.url(&format!("/parcel/{}/postcode", parcel.tracking_number))),
            default = escape(default),
        ));
    }
    body.push_str("</dl>\n");

    if let Some(pickup) = parcel.pickup() {
        body.push_str("<h2>Pickup</h2>\n<dl>\n");
        if let Some(location) = &pickup.location {
            body.push_str(&definition("At", location));
        }
        if let Some(code) = &pickup.pickup_code {
            body.push_str(&format!(
                "<dt>Collection code</dt><dd class=\"mono\">{}</dd>\n",
                escape(code),
            ));
        }
        if let Some(from) = pickup.pickup_available_from {
            body.push_str(&definition(
                "Available from",
                &state.format_time(from, "%Y-%m-%d %H:%M"),
            ));
        }
        if let Some(through) = pickup.pickup_available_through {
            let formatted = state.format_time(through, "%Y-%m-%d %H:%M");
            match parcel.pickup_urgency(now) {
                Some(urgency) => body.push_str(&format!(
                    "<dt>Collect by</dt><dd class=\"{class}\">{} \
                     <span class=\"badge {class}\">{}</span></dd>\n",
                    escape(&formatted),
                    urgency.label(),
                    class = pickup_class(urgency),
                )),
                None => body.push_str(&definition("Collect by", &formatted)),
            }
        }
        body.push_str("</dl>\n");
    }

    if !parcel.items.is_empty() {
        body.push_str("<h2>Contents</h2>\n<ul class=\"items\">\n");
        for item in &parcel.items {
            body.push_str(&item_entry(item));
        }
        body.push_str("</ul>\n");
    }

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
                .map(|t| state.format_time(t, "%Y-%m-%d %H:%M"))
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

    let carriers = state.carriers.load();
    body.push_str(&polling_panel(&state, &carriers, &parcel));

    body.push_str(&mark_delivered_button(&state, &parcel));

    body.push_str(&format!(
        "<p><a href=\"{}\">Raw JSON</a></p>\n",
        escape(&state.url(&format!("/api/parcel/{}", parcel.tracking_number)))
    ));

    Html(page(parcel.tracking_number.as_str(), &body)).into_response()
}

/// A small line saying where this parcel's status comes from, plus a
/// refresh when one would do something.
///
/// Everything stays on the page and readable -- this is reference
/// detail, not a headline, so it is set small rather than trimmed or
/// tucked into a tooltip.
fn polling_panel(state: &AppState, carriers: &Registry, parcel: &Parcel) -> String {
    let Some(polling) = polling_status(state, carriers, parcel) else {
        return String::new();
    };
    let mut out = format!(
        "<p class=\"polling\">{}</p>\n",
        polling_note(state, &polling)
    );
    if can_refresh(carriers, parcel) {
        out.push_str(&format!(
            "<form method=\"post\" action=\"{}\" class=\"refresh\">\
             <button type=\"submit\">Refresh from carrier</button>\
             </form>\n",
            escape(&state.url(&format!("/parcel/{}/refresh", parcel.tracking_number)))
        ));
    }
    out
}

/// One sentence of HTML saying how a carrier is polled, shared by the
/// detail page and the carriers page.
fn polling_note(state: &AppState, polling: &Polling) -> String {
    let every_interval =
        |secs: u64| escape(&every(std::time::Duration::from_secs(secs)).to_lowercase());
    match polling {
        Polling::Api {
            carrier,
            interval_secs,
            aggregator,
        } => format!(
            "Polled {} direct from the {} API{}.",
            every_interval(*interval_secs),
            escape(carrier),
            aggregator_suffix(aggregator.as_deref()),
        ),
        Polling::ConsumerEndpoint {
            carrier,
            interval_secs,
            aggregator,
        } => format!(
            "Polled {} via {}'s consumer-site endpoint{}.",
            every_interval(*interval_secs),
            escape(carrier),
            aggregator_suffix(aggregator.as_deref()),
        ),
        Polling::Aggregator {
            carrier,
            interval_secs,
            aggregator,
            reason: _,
            credentials_url: Some(docs_url),
        } => format!(
            "Polled {} via {} as a fallback. \
             <a href=\"{s}\">Add {} credentials</a> for a direct feed, \
             or see <a href=\"{u}\" rel=\"noopener noreferrer\" target=\"_blank\">\
             where to get them</a>.",
            every_interval(*interval_secs),
            escape(aggregator),
            escape(carrier),
            s = escape(&state.url("/settings")),
            u = escape(docs_url),
        ),
        Polling::Aggregator {
            carrier,
            interval_secs,
            aggregator,
            reason,
            credentials_url: None,
        } => format!(
            "Polled {} via {}: no native {} API ({}).",
            every_interval(*interval_secs),
            escape(aggregator),
            escape(carrier),
            escape(reason.as_deref().unwrap_or("")),
        ),
        Polling::NoCredentials {
            carrier,
            credentials_url,
        } => format!(
            "Status from email only. Not polled: no {} credentials \
             configured. <a href=\"{}\">Add them in settings</a> or see \
             <a href=\"{u}\" rel=\"noopener noreferrer\" target=\"_blank\">where to get \
             them</a>.",
            escape(carrier),
            escape(&state.url("/settings")),
            u = escape(credentials_url),
        ),
        Polling::ClientFailed { carrier } => format!(
            "Status from email only. Not polled: the {} client failed to start.",
            escape(carrier),
        ),
        Polling::NotPolled { reason, .. } => {
            format!("Status from email only. Not polled: {}.", escape(reason))
        }
        Polling::UnknownCarrier { carrier_id } => format!(
            "Status from email only: {} is not a carrier doorstep knows about.",
            escape(carrier_id),
        ),
    }
}

/// How a parcel's status is kept current. The detail page renders it
/// as a sentence; the API returns it as is.
///
/// The cases a user needs told apart: a carrier we poll, a carrier we
/// could poll but which has no credentials configured, and a carrier we
/// cannot poll at all. Previously the refresh button simply vanished
/// for the latter two, which made a missing API key look identical to
/// a carrier with no API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Polling {
    /// Polled from the carrier's own API.
    Api {
        carrier: String,
        interval_secs: u64,
        /// An aggregator that adds to what the carrier says.
        aggregator: Option<String>,
    },
    /// Polled through the unauthenticated endpoint behind the carrier's
    /// consumer site.
    ConsumerEndpoint {
        carrier: String,
        interval_secs: u64,
        aggregator: Option<String>,
    },
    /// Polled through a tracking aggregator, for want of a direct route.
    Aggregator {
        carrier: String,
        interval_secs: u64,
        aggregator: String,
        /// Why the carrier has no API of its own, when it has none.
        reason: Option<String>,
        /// Where to get credentials for a direct feed, when the carrier
        /// has an API that is not configured.
        credentials_url: Option<String>,
    },
    /// The carrier has an API, but no credentials are configured.
    NoCredentials {
        carrier: String,
        credentials_url: String,
    },
    /// The carrier needs no credentials, but its client failed to start.
    ClientFailed { carrier: String },
    /// There is no usable route to the carrier.
    NotPolled { carrier: String, reason: String },
    /// The record names a carrier doorstep does not know.
    UnknownCarrier { carrier_id: String },
}

/// How `parcel` is polled; None when its record names no carrier.
fn polling_status(state: &AppState, carriers: &Registry, parcel: &Parcel) -> Option<Polling> {
    let carrier_id = parcel.carrier_id.as_deref()?;
    Some(match info_for(carrier_id) {
        Some(info) => carrier_polling(state, carriers, info),
        None => Polling::UnknownCarrier {
            carrier_id: carrier_id.to_string(),
        },
    })
}

/// How parcels for a known carrier are polled with the current registry.
fn carrier_polling(state: &AppState, carriers: &Registry, info: &CarrierInfo) -> Polling {
    let registered = carriers.get(info.id).is_some();
    let aggregator = carriers
        .aggregators_for(info.id)
        .first()
        .map(|a| a.id().to_string());
    let carrier = info.label.to_string();
    let interval_secs = state.poll_interval.as_secs();
    match (info.method, aggregator) {
        (PollMethod::DirectApi { .. }, aggregator) if registered => Polling::Api {
            carrier,
            interval_secs,
            aggregator,
        },
        (PollMethod::ConsumerEndpoint, aggregator) if registered => Polling::ConsumerEndpoint {
            carrier,
            interval_secs,
            aggregator,
        },
        (PollMethod::DirectApi { docs_url, .. }, Some(aggregator)) => Polling::Aggregator {
            carrier,
            interval_secs,
            aggregator,
            reason: None,
            credentials_url: Some(docs_url.to_string()),
        },
        (PollMethod::DirectApi { docs_url, .. }, None) => Polling::NoCredentials {
            carrier,
            credentials_url: docs_url.to_string(),
        },
        (PollMethod::ConsumerEndpoint, _) => Polling::ClientFailed { carrier },
        (PollMethod::NotPolled { reason }, Some(aggregator)) => Polling::Aggregator {
            carrier,
            interval_secs,
            aggregator,
            reason: Some(reason.to_string()),
            credentials_url: None,
        },
        (PollMethod::NotPolled { reason }, None) => Polling::NotPolled {
            carrier,
            reason: reason.to_string(),
        },
    }
}

/// Whether polling the carrier now could tell us anything. Terminal
/// parcels stay put: their state will not change again. Aggregator-only
/// parcels count as pollable too.
fn can_refresh(carriers: &Registry, parcel: &Parcel) -> bool {
    let Some(carrier_id) = parcel.carrier_id.as_deref() else {
        return false;
    };
    parcel.is_active()
        && (carriers.get(carrier_id).is_some() || !carriers.aggregators_for(carrier_id).is_empty())
}

fn aggregator_suffix(aggregator: Option<&str>) -> String {
    match aggregator {
        Some(id) => format!(", enriched via {}", escape(id)),
        None => String::new(),
    }
}

/// Render a poll interval as "Every 30 minutes" and the like.
fn every(interval: std::time::Duration) -> String {
    let secs = interval.as_secs();
    let (n, unit) = if secs.is_multiple_of(3600) {
        (secs / 3600, "hour")
    } else if secs.is_multiple_of(60) {
        (secs / 60, "minute")
    } else {
        (secs, "second")
    };
    if n == 1 {
        format!("Every {unit}")
    } else {
        format!("Every {n} {unit}s")
    }
}

/// Render a positive elapsed time as "5 minutes ago". A negative
/// duration (clock skew, or the "last call" happens to be in the
/// future) renders as "just now" rather than a confusing "-5 seconds
/// ago".
fn time_ago(delta: chrono::Duration) -> String {
    let secs = delta.num_seconds();
    if secs < 10 {
        return "just now".into();
    }
    let (n, unit) = if secs >= 86_400 {
        (secs / 86_400, "day")
    } else if secs >= 3_600 {
        (secs / 3_600, "hour")
    } else if secs >= 60 {
        (secs / 60, "minute")
    } else {
        (secs, "second")
    };
    if n == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{n} {unit}s ago")
    }
}

fn item_entry(item: &Item) -> String {
    let image = item
        .image
        .as_deref()
        .map(|src| format!("<img src=\"{}\" alt=\"\">", escape(src)))
        .unwrap_or_default();
    let name = match item.url.as_deref() {
        Some(url) => format!(
            "<a href=\"{}\" rel=\"noopener noreferrer\">{}</a>",
            escape(url),
            escape(&item.name),
        ),
        None => escape(&item.name),
    };
    format!("<li>{image}{name}</li>\n")
}

fn definition(term: &str, value: &str) -> String {
    format!("<dt>{}</dt><dd>{}</dd>\n", escape(term), escape(value))
}

/// Human-readable expected-arrival text. Shows a `12:42-13:42` window
/// when the carrier gives one, a single time when only one end is
/// known, and a bare date otherwise. These are the carrier's own dates
/// and wall-clock times, so they are not converted to the display zone.
fn format_expected_arrival(
    date: chrono::NaiveDate,
    from: Option<ExpectedArrival>,
    until: Option<ExpectedArrival>,
) -> String {
    let date_str = date.format("%A %-d %B %Y").to_string();
    let same_day_time =
        |ea: ExpectedArrival| (ea.date() == date).then_some(()).and_then(|_| ea.time());
    match (from.and_then(same_day_time), until.and_then(same_day_time)) {
        (Some(f), Some(u)) => format!("{date_str}, {}-{}", f.format("%H:%M"), u.format("%H:%M")),
        (Some(f), None) => format!("{date_str}, from {}", f.format("%H:%M")),
        (None, Some(u)) => format!("{date_str}, by {}", u.format("%H:%M")),
        (None, None) => date_str,
    }
}

/// Fields on the add-parcel form. Only `tracking_number` is required;
/// everything else is left off the record when blank.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct AddParcelForm {
    pub tracking_number: String,
    pub description: String,
    pub carrier: String,
    pub delivery_status: String,
    pub postcode: String,
}

async fn add_form(State(state): State<AppState>) -> Response {
    Html(page("Add parcel", &render_add_form(&state, None, None))).into_response()
}

async fn add_submit(State(state): State<AppState>, Form(form): Form<AddParcelForm>) -> Response {
    let tracking =
        match crate::parcel::TrackingNumber::try_new(form.tracking_number.trim().to_string()) {
            Ok(t) => t,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Html(page(
                        "Add parcel",
                        &render_add_form(
                            &state,
                            Some(&form),
                            Some(
                                "Tracking number is required and may only contain letters, digits, \
                             '-' and '_'.",
                            ),
                        ),
                    )),
                )
                    .into_response();
            }
        };
    let non_blank = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let status = form.delivery_status.trim();
    let parcel = crate::parcel::ManualParcel {
        tracking_number: tracking.clone(),
        carrier_id: non_blank(&form.carrier),
        description: non_blank(&form.description),
        status: if status.is_empty() {
            DeliveryStatus::OnItsWay
        } else {
            DeliveryStatus::parse(status)
        },
        postcode: non_blank(&form.postcode),
    };
    let document = parcel.to_document(state.now());
    match state.store.create(&tracking, &document) {
        Ok(true) => {
            let location = state.url(&format!("/parcel/{tracking}"));
            (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
        }
        Ok(false) => (
            StatusCode::CONFLICT,
            Html(page(
                "Add parcel",
                &render_add_form(
                    &state,
                    Some(&form),
                    Some("A parcel with that tracking number already exists."),
                ),
            )),
        )
            .into_response(),
        Err(e) => api_internal_error("saving parcel", tracking.as_str(), e),
    }
}

/// Render the add-parcel form. `values` prefills fields after a failed
/// submit; `error` surfaces the reason it failed.
fn render_add_form(
    state: &AppState,
    values: Option<&AddParcelForm>,
    error: Option<&str>,
) -> String {
    let v = values.cloned().unwrap_or_default();
    let mut body = format!(
        "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>Add a parcel</h1>\n",
        escape(&state.url("/")),
    );
    if let Some(msg) = error {
        body.push_str(&format!("<p class=\"error\">{}</p>\n", escape(msg)));
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"{}\">\n",
        escape(&state.url("/add")),
    ));
    body.push_str(&format!(
        "<p><label>Tracking number<br>\
         <input type=\"text\" name=\"tracking_number\" value=\"{}\" required autofocus>\
         </label></p>\n",
        escape(&v.tracking_number),
    ));
    body.push_str(&carrier_field(&v.carrier));
    body.push_str(&format!(
        "<p><label>Description <span class=\"meta\">(optional)</span><br>\
         <input type=\"text\" name=\"description\" value=\"{}\"></label></p>\n",
        escape(&v.description),
    ));
    // Prefill from the configured default only when nothing was submitted;
    // a re-render after a validation error keeps whatever the user typed.
    let postcode = if values.is_some() {
        v.postcode.clone()
    } else {
        state.default_postcode.clone().unwrap_or_default()
    };
    body.push_str(&format!(
        "<p><label>Postcode <span class=\"meta\">(optional)</span><br>\
         <input type=\"text\" name=\"postcode\" value=\"{}\"></label></p>\n",
        escape(&postcode),
    ));
    body.push_str("<p><button type=\"submit\">Add parcel</button></p>\n");
    body.push_str("</form>\n");
    body
}

fn carrier_field(selected: &str) -> String {
    let mut out = String::from(
        "<p><label>Carrier <span class=\"meta\">(optional)</span><br>\n\
         <select name=\"carrier\">\n\
         <option value=\"\">-</option>\n",
    );
    for (id, label) in crate::tracking_url::KNOWN_CARRIERS {
        let sel = if *id == selected { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>\n",
            escape(id),
            sel,
            escape(label),
        ));
    }
    out.push_str("</select></label></p>\n");
    out
}

/// The JSON summary of a parcel, for the API views.
#[derive(Serialize, ToSchema)]
pub struct ParcelSummary {
    tracking_number: crate::parcel::TrackingNumber,
    status: DeliveryStatus,
    carrier: String,
    description: Option<String>,
    merchant: Option<String>,
    order_number: Option<String>,
    /// Names of the items in the parcel.
    items: Vec<String>,
    tracking_url: Option<String>,
    expected_arrival: Option<String>,
    overdue: bool,
    /// RFC 3339, like every timestamp here, with the offset its source
    /// gave.
    delivered_at: Option<String>,
    last_polled: Option<String>,
    /// Set while the parcel is waiting at a pickup point.
    pickup: Option<PickupSummary>,
    /// Start of the carrier's delivery window: a date, or a date and
    /// time, with an offset when the carrier gave one.
    expected_arrival_from: Option<ExpectedArrival>,
    /// End of the carrier's delivery window.
    expected_arrival_until: Option<ExpectedArrival>,
    /// When a carrier or a mail last said anything about the parcel.
    last_activity: Option<String>,
    /// Whether the parcel has had no news for long enough that `status`
    /// is shown as unknown.
    stale: bool,
    /// The status the record gives, before staleness is taken into account.
    recorded_status: DeliveryStatus,
    /// The items in the parcel, with links and pictures where known.
    item_details: Vec<Item>,
    /// How the parcel's status is kept current; null when the record
    /// names no carrier.
    polling: Option<Polling>,
    /// Whether `POST /api/parcel/{tracking}/refresh` could learn anything.
    can_refresh: bool,
    /// Whether the parcel is not yet delivered or returned, so marking it
    /// delivered would change something.
    can_mark_delivered: bool,
    /// Whether the carrier needs a delivery postcode the record lacks to
    /// build a tracking link.
    needs_postcode: bool,
}

/// Where and until when a parcel can be collected, for the API views.
#[derive(Serialize, ToSchema)]
pub struct PickupSummary {
    location: Option<String>,
    code: Option<String>,
    available_from: Option<String>,
    available_through: Option<String>,
    /// Whether the collection deadline is near or has passed; null when
    /// there is time left or no deadline is known.
    urgency: Option<PickupUrgency>,
}

/// JSON body returned by `GET /api/parcels`: parcels split into those in
/// flight (`current`) and those delivered, returned or gone quiet
/// (`previous`).
#[derive(Serialize, ToSchema)]
pub struct ParcelList {
    pub current: Vec<ParcelSummary>,
    pub previous: Vec<ParcelSummary>,
}

/// JSON body returned by `POST /api/parcel/:tracking/refresh`: how the
/// manual poll went and the record as it stands afterwards.
#[derive(Serialize, ToSchema)]
pub struct RefreshResponse {
    /// One of `updated`, `unchanged`, `no-carrier-client` or `no-carrier`.
    pub outcome: String,
    /// The parcel record as written to disk after the refresh.
    pub parcel: serde_json::Value,
}

/// A JSON error payload, the shape the API returns on 4xx and 5xx.
#[derive(Serialize, ToSchema)]
pub struct ApiError {
    pub error: String,
}

impl ParcelSummary {
    fn new(parcel: &Parcel, now: DateTime<Utc>, state: &AppState, carriers: &Registry) -> Self {
        let stale_after_days = state.stale_after_days;
        Self {
            tracking_number: parcel.tracking_number.clone(),
            status: parcel.display_status(now, stale_after_days),
            carrier: parcel.carrier_label().to_string(),
            description: parcel.description.clone(),
            merchant: parcel.merchant.clone(),
            order_number: parcel.order_number.clone(),
            items: parcel.items.iter().map(|i| i.name.clone()).collect(),
            tracking_url: parcel.tracking_url(),
            expected_arrival: parcel.expected_arrival.map(|d| d.to_string()),
            overdue: parcel.is_overdue(state.today(now)),
            delivered_at: parcel.delivery_time().map(|t| t.to_rfc3339()),
            last_polled: parcel.last_polled.map(|t| t.to_rfc3339()),
            pickup: parcel.pickup().map(|event| PickupSummary {
                location: event.location.clone(),
                code: event.pickup_code.clone(),
                available_from: event.pickup_available_from.map(|t| t.to_rfc3339()),
                available_through: event.pickup_available_through.map(|t| t.to_rfc3339()),
                urgency: parcel.pickup_urgency(now),
            }),
            expected_arrival_from: parcel.expected_arrival_from,
            expected_arrival_until: parcel.expected_arrival_until,
            last_activity: parcel.last_activity().map(|t| t.to_rfc3339()),
            stale: parcel.is_stale(now, stale_after_days),
            recorded_status: parcel.effective_status(),
            item_details: parcel.items.clone(),
            polling: polling_status(state, carriers, parcel),
            can_refresh: can_refresh(carriers, parcel),
            can_mark_delivered: !parcel.effective_status().is_final(),
            needs_postcode: needs_postcode(parcel),
        }
    }
}

/// Whether the carrier's tracking link needs a postcode the record does
/// not have.
fn needs_postcode(parcel: &Parcel) -> bool {
    parcel.tracking_url().is_none()
        && parcel
            .carrier_id
            .as_deref()
            .is_some_and(crate::tracking_url::carrier_needs_postcode)
        && parcel.postcode.is_none()
}

/// List every parcel on disk, partitioned into in-flight and finished.
#[utoipa::path(
    get,
    path = "/api/parcels",
    params(IndexQuery),
    responses(
        (status = 200, description = "Parcels split by status", body = ParcelList),
        (status = 500, description = "Reading parcels failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_parcels(State(state): State<AppState>, Query(query): Query<IndexQuery>) -> Response {
    let parcels = match state.load_parcels() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    let now = Utc::now();
    let filtered = apply_filter(parcels, &query, now, state.stale_after_days);
    let (current, previous) = partition(filtered, state.retain_days, state.stale_after_days, now);
    let carriers = state.carriers.load();
    let summarise = |parcels: &[Parcel]| {
        parcels
            .iter()
            .map(|p| ParcelSummary::new(p, now, &state, &carriers))
            .collect::<Vec<_>>()
    };
    Json(ParcelList {
        current: summarise(&current),
        previous: summarise(&previous),
    })
    .into_response()
}

/// Aggregate figures across every parcel on disk.
#[utoipa::path(
    get,
    path = "/api/stats",
    responses(
        (status = 200, description = "Stats across every parcel", body = Stats),
        (status = 500, description = "Reading parcels failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_stats(State(state): State<AppState>) -> Response {
    let parcels = match state.load_parcels() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    Json(Stats::compute(
        &parcels,
        Utc::now(),
        state.timezone,
        state.stale_after_days,
    ))
    .into_response()
}

async fn metrics(State(state): State<AppState>) -> Response {
    let parcels = match state.store.load_all() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    let body = crate::metrics::render(
        &parcels,
        Utc::now(),
        state.timezone,
        state.stale_after_days,
        &state.call_stats,
    );
    ([(header::CONTENT_TYPE, crate::metrics::CONTENT_TYPE)], body).into_response()
}

async fn stats_page(State(state): State<AppState>) -> Response {
    let parcels = match state.load_parcels() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    let stats = Stats::compute(&parcels, Utc::now(), state.timezone, state.stale_after_days);
    let calls = state.call_stats.snapshot();
    Html(page(
        "Statistics",
        &render_stats(&state, &stats, &calls, Utc::now()),
    ))
    .into_response()
}

/// One marker on the map: a place, and the parcels last seen there.
#[derive(Serialize)]
struct MapMarker {
    lat: f64,
    lon: f64,
    location: String,
    /// Placed in the delivery postcode's district rather than where
    /// the parcel was scanned.
    approximate: bool,
    parcels: Vec<MapParcel>,
}

#[derive(Serialize)]
struct MapParcel {
    label: String,
    url: String,
}

/// Parcels in flight on a map, at the place each was last scanned.
///
/// Only locations already in the geocoding cache are placed; the
/// poller looks up new ones after each round, so the page never waits
/// on Nominatim.
async fn map_page(State(state): State<AppState>) -> Response {
    let Some(geocoder) = &state.geocoder else {
        let body = format!(
            "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>Map</h1>\n\
             <p>The map is disabled. Set <code>enabled = true</code> in the \
             <code>[map]</code> section of the config to turn it on.</p>\n",
            escape(&state.url("/")),
        );
        return Html(page("Map", &body)).into_response();
    };
    if let Err(e) = geocoder.reload() {
        return internal_error("reloading geocode cache", e);
    }
    let parcels = match state.load_parcels() {
        Ok(parcels) => parcels,
        Err(e) => return internal_error("loading parcels", e),
    };
    let now = Utc::now();
    let (current, _) = partition(parcels, state.retain_days, state.stale_after_days, now);
    Html(page("Map", &render_map(&state, geocoder, &current))).into_response()
}

fn render_map(state: &AppState, geocoder: &Geocoder, parcels: &[Parcel]) -> String {
    let mut markers: Vec<MapMarker> = Vec::new();
    let mut unplaced = String::new();
    for parcel in parcels {
        let detail = state.url(&format!("/parcel/{}", parcel.tracking_number));
        let label = list_title(parcel).0;
        let why = match geocoder.position(parcel) {
            Err(why) => why,
            Ok((place, coords)) => {
                let entry = MapParcel { label, url: detail };
                let approximate = place.is_approximate();
                // The same name in two countries is two markers.
                match markers.iter_mut().find(|m| {
                    m.location == place.label()
                        && m.approximate == approximate
                        && m.lat == coords.lat
                        && m.lon == coords.lon
                }) {
                    Some(marker) => marker.parcels.push(entry),
                    None => markers.push(MapMarker {
                        lat: coords.lat,
                        lon: coords.lon,
                        location: place.label().to_string(),
                        approximate,
                        parcels: vec![entry],
                    }),
                }
                continue;
            }
        };
        unplaced.push_str(&format!(
            "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
            escape(&detail),
            escape(&label),
            escape(parcel.carrier_label()),
            escape(
                parcel
                    .last_located_event()
                    .and_then(|e| e.location.as_deref())
                    .unwrap_or("-")
            ),
            why,
        ));
    }

    // `<` is escaped so a location string can't close the script tag.
    let data = serde_json::to_string(&markers)
        .expect("map markers serialise")
        .replace('<', "\\u003c");
    let approximate_note = if markers.iter().any(|m| m.approximate) {
        " Dashed circles are parcels out for delivery placed by their delivery \
         postcode district, not where they are."
    } else {
        ""
    };
    let mut body = format!(
        "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>Map</h1>\n\
         <p class=\"meta\">Parcels in transit, where they were last scanned.{approximate_note}</p>\n\
         <link rel=\"stylesheet\" href=\"{LEAFLET_CSS}\" integrity=\"{LEAFLET_CSS_SRI}\" \
         crossorigin=\"\">\n\
         <div id=\"map\"></div>\n\
         <script type=\"application/json\" id=\"map-data\">{data}</script>\n\
         <script src=\"{LEAFLET_JS}\" integrity=\"{LEAFLET_JS_SRI}\" crossorigin=\"\"></script>\n\
         {MAP_SCRIPT}",
        escape(&state.url("/")),
    );
    if !unplaced.is_empty() {
        body.push_str(
            "<h2>Not on the map</h2>\n<table>\n<thead><tr><th>Parcel</th><th>Carrier</th>\
             <th>Last seen</th><th>Why</th></tr></thead>\n<tbody>\n",
        );
        body.push_str(&unplaced);
        body.push_str("</tbody>\n</table>\n");
    }
    body
}

const LEAFLET_CSS: &str = "https://unpkg.com/leaflet@1.9.4/dist/leaflet.css";
const LEAFLET_CSS_SRI: &str = "sha256-p4NxAoJBhIIN+hmNHrzRCf9tD/miZyoHS5obTRR9BMY=";
const LEAFLET_JS: &str = "https://unpkg.com/leaflet@1.9.4/dist/leaflet.js";
const LEAFLET_JS_SRI: &str = "sha256-20nQCchB9co0qIjJZRGuk2/Z9VM+kNiyxNV1lvTlZBo=";

/// Draws the markers in `#map-data`. Popups are built from DOM nodes
/// rather than HTML strings, so labels need no escaping here.
const MAP_SCRIPT: &str = "<script>\n\
(function () {\n\
  var markers = JSON.parse(document.getElementById('map-data').textContent);\n\
  var map = L.map('map');\n\
  L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png', {\n\
    maxZoom: 19,\n\
    attribution: '&copy; <a href=\"https://www.openstreetmap.org/copyright\">OpenStreetMap</a> contributors'\n\
  }).addTo(map);\n\
  var points = [];\n\
  markers.forEach(function (m) {\n\
    var popup = document.createElement('div');\n\
    var heading = document.createElement('strong');\n\
    heading.textContent = m.approximate\n\
      ? 'Somewhere around ' + m.location + ' (approximate)'\n\
      : m.location;\n\
    popup.appendChild(heading);\n\
    m.parcels.forEach(function (p) {\n\
      var link = document.createElement('a');\n\
      link.href = p.url;\n\
      link.textContent = p.label;\n\
      popup.appendChild(document.createElement('br'));\n\
      popup.appendChild(link);\n\
    });\n\
    var marker = m.approximate\n\
      ? L.circleMarker([m.lat, m.lon], {radius: 18, color: '#777', dashArray: '4 4', fillOpacity: 0.15})\n\
      : L.marker([m.lat, m.lon]);\n\
    marker.addTo(map).bindPopup(popup);\n\
    points.push([m.lat, m.lon]);\n\
  });\n\
  if (points.length) {\n\
    map.fitBounds(points, {maxZoom: 10, padding: [30, 30]});\n\
  } else {\n\
    map.setView([30, 0], 2);\n\
  }\n\
})();\n\
</script>\n";

fn render_stats(
    state: &AppState,
    stats: &Stats,
    calls: &[crate::call_stats::SourceCounts],
    now: DateTime<Utc>,
) -> String {
    let mut body = format!(
        "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>Statistics</h1>\n",
        escape(&state.url("/")),
    );

    body.push_str("<h2>Overview</h2>\n<dl>\n");
    body.push_str(&definition("Total parcels", &stats.total.to_string()));
    body.push_str(&definition("In transit", &stats.active.to_string()));
    body.push_str(&definition("Delivered", &stats.delivered.to_string()));
    body.push_str(&definition("Overdue", &stats.overdue.to_string()));
    body.push_str("</dl>\n");

    body.push_str("<h2>By status</h2>\n");
    body.push_str(&count_table(&stats.by_status, "Status"));

    body.push_str("<h2>By carrier</h2>\n");
    body.push_str(&count_table(&stats.by_carrier, "Carrier"));

    body.push_str("<h2>By merchant</h2>\n");
    if stats.by_merchant.is_empty() {
        body.push_str("<p class=\"empty\">No merchants recorded.</p>\n");
    } else {
        body.push_str(&count_table(&stats.by_merchant, "Merchant"));
    }

    body.push_str("<h2>Deliveries in the last 12 months</h2>\n");
    body.push_str(&months_chart(&stats.deliveries_by_month));

    body.push_str("<h2>Time in transit</h2>\n");
    if let Some(dt) = &stats.delivery_time {
        body.push_str("<dl>\n");
        body.push_str(&definition(
            "Sample",
            &format!("{} delivered parcels", dt.sample),
        ));
        body.push_str(&definition("Median", &format!("{} days", dt.median_days)));
        body.push_str(&definition("Mean", &format!("{} days", dt.mean_days)));
        body.push_str(&definition("Longest", &format!("{} days", dt.max_days)));
        body.push_str("</dl>\n");
    } else {
        body.push_str(
            "<p class=\"empty\">No delivered parcel has both a first-seen \
             timestamp and a delivery timestamp yet.</p>\n",
        );
    }

    body.push_str("<h2>On-time delivery by carrier</h2>\n");
    body.push_str(&format!(
        "<p>Delivered parcels with an expected arrival, against the last \
         date the carrier promised. Carriers with fewer than {} such \
         parcels are left out.</p>\n",
        crate::stats::MIN_SAMPLE
    ));
    body.push_str(&on_time_table(&stats.on_time_by_carrier));

    body.push_str("<h2>Dispatch to delivery</h2>\n");
    body.push_str(&format!(
        "<p>Days from the first mail saying a parcel was on its way to its \
         delivery. Groups with fewer than {} such parcels are left out.</p>\n",
        crate::stats::MIN_SAMPLE
    ));
    body.push_str("<h3>By carrier</h3>\n");
    body.push_str(&dispatch_table(
        &stats.dispatch_to_delivery_by_carrier,
        "Carrier",
    ));
    body.push_str("<h3>By merchant</h3>\n");
    body.push_str(&dispatch_table(
        &stats.dispatch_to_delivery_by_merchant,
        "Merchant",
    ));

    body.push_str("<h2>API calls since startup</h2>\n");
    body.push_str(&api_call_table(calls, now));

    body
}

/// One row of the API-call table as the stats page needs it. Carried
/// out of `api_call_rows` as plain data so tests assert against
/// structured values instead of HTML.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ApiCallRow {
    /// Display label: a carrier's `CARRIERS` label when known,
    /// otherwise the id. Aggregators use the id directly.
    label: String,
    kind: crate::call_stats::SourceKind,
    calls: u64,
    parcels: u64,
    failures: u64,
    /// Humanised "N minutes ago" or "-" when there's no timestamp.
    last_called: String,
}

/// Turn raw counter snapshots into display rows. Pure function: no
/// escaping, no HTML; the renderer below handles both.
fn api_call_rows(calls: &[crate::call_stats::SourceCounts], now: DateTime<Utc>) -> Vec<ApiCallRow> {
    calls
        .iter()
        .map(|c| {
            let label = match c.kind {
                crate::call_stats::SourceKind::Carrier => crate::carriers::info_for(&c.id)
                    .map(|info| info.label.to_string())
                    .unwrap_or_else(|| c.id.clone()),
                crate::call_stats::SourceKind::Aggregator => c.id.clone(),
            };
            let last_called = c
                .last_called
                .map(|t| time_ago(now.signed_duration_since(t)))
                .unwrap_or_else(|| "-".to_string());
            ApiCallRow {
                label,
                kind: c.kind,
                calls: c.calls,
                parcels: c.parcels,
                failures: c.failures,
                last_called,
            }
        })
        .collect()
}

/// Render the per-source call-counter table. HTML-only; the row shape
/// is produced by `api_call_rows` for testability.
fn api_call_table(calls: &[crate::call_stats::SourceCounts], now: DateTime<Utc>) -> String {
    if calls.is_empty() {
        return String::from(
            "<p class=\"empty\">No calls recorded yet. The first poll \
             round runs within the poll interval of startup.</p>\n",
        );
    }
    let mut out = String::from(
        "<table>\n<thead><tr><th>Source</th><th>Kind</th>\
         <th>Calls</th><th>Parcels</th><th>Failures</th>\
         <th>Last call</th></tr></thead>\n<tbody>\n",
    );
    for row in api_call_rows(calls, now) {
        out.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
            escape(&row.label),
            escape(row.kind.label()),
            row.calls,
            row.parcels,
            row.failures,
            escape(&row.last_called),
        ));
    }
    out.push_str("</tbody>\n</table>\n");
    out
}

fn count_table(buckets: &[crate::stats::Bucket], label: &str) -> String {
    if buckets.is_empty() {
        return String::from("<p class=\"empty\">Nothing to show.</p>\n");
    }
    let total: usize = buckets.iter().map(|b| b.count).sum();
    let mut out = format!(
        "<table>\n<thead><tr><th>{}</th><th>Count</th><th>Share</th></tr>\
         </thead>\n<tbody>\n",
        escape(label)
    );
    for b in buckets {
        let share = ((b.count * 100 + total / 2).checked_div(total)).unwrap_or(0);
        out.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}%</td></tr>\n",
            escape(&b.label),
            b.count,
            share,
        ));
    }
    out.push_str("</tbody>\n</table>\n");
    out
}

fn on_time_table(rows: &[crate::stats::OnTime]) -> String {
    if rows.is_empty() {
        return String::from("<p class=\"empty\">Nothing to show.</p>\n");
    }
    let mut out = String::from(
        "<table>\n<thead><tr><th>Carrier</th><th>Parcels</th><th>On time</th>\
         <th>Early</th><th>Late</th><th>Median days late</th></tr></thead>\n<tbody>\n",
    );
    for r in rows {
        out.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{} ({}%)</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
            escape(&r.label),
            r.sample,
            r.on_time,
            r.on_time_percent,
            r.early,
            r.late,
            r.median_days_late
                .map_or_else(|| "-".to_string(), |d| d.to_string()),
        ));
    }
    out.push_str("</tbody>\n</table>\n");
    out
}

fn dispatch_table(rows: &[crate::stats::DispatchToDelivery], label: &str) -> String {
    if rows.is_empty() {
        return String::from("<p class=\"empty\">Nothing to show.</p>\n");
    }
    let mut out = format!(
        "<table>\n<thead><tr><th>{}</th><th>Parcels</th><th>Median days</th>\
         <th>90th percentile</th></tr></thead>\n<tbody>\n",
        escape(label)
    );
    for r in rows {
        out.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
            escape(&r.label),
            r.sample,
            r.median_days,
            r.p90_days,
        ));
    }
    out.push_str("</tbody>\n</table>\n");
    out
}

/// A simple horizontal bar chart, one row per month, drawn with a
/// span whose width is proportional to the highest month's count. No
/// SVG, no JavaScript.
fn months_chart(months: &[crate::stats::MonthCount]) -> String {
    let peak = months.iter().map(|m| m.count).max().unwrap_or(0);
    if peak == 0 {
        return String::from("<p class=\"empty\">No deliveries in the last year.</p>\n");
    }
    let mut out = String::from("<table class=\"chart\">\n<tbody>\n");
    for m in months {
        let width = (m.count * 100) / peak;
        out.push_str(&format!(
            "<tr><th scope=\"row\">{}</th>\
             <td class=\"bar\"><span style=\"width:{}%\"></span></td>\
             <td class=\"count\">{}</td></tr>\n",
            escape(&m.month),
            width,
            m.count,
        ));
    }
    out.push_str("</tbody>\n</table>\n");
    out
}

/// How a carrier is reached, regardless of whether it is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CarrierMethod {
    DirectApi,
    ConsumerEndpoint,
    NotPolled,
}

impl CarrierMethod {
    fn label(self) -> &'static str {
        match self {
            CarrierMethod::DirectApi => "Carrier API",
            CarrierMethod::ConsumerEndpoint => "Consumer-site endpoint",
            CarrierMethod::NotPolled => "Not polled",
        }
    }
}

/// A carrier doorstep recognises, as listed by `GET /api/carriers`.
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct CarrierSummary {
    /// Matches `provider.@id` in parcel records.
    id: String,
    label: String,
    method: CarrierMethod,
    /// Where the carrier issues API credentials, for carriers with an API.
    credentials_url: Option<String>,
    /// How the carrier's parcels are polled with the current settings.
    polling: Polling,
    /// Parcels on disk for this carrier.
    parcels: usize,
}

/// Every entry in `CARRIERS`, in table order, with its live polling
/// state and how many of `parcels` it carries.
fn carrier_summaries(
    state: &AppState,
    carriers: &Registry,
    parcels: &[Parcel],
) -> Vec<CarrierSummary> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for info in parcels
        .iter()
        .filter_map(|p| info_for(p.carrier_id.as_deref()?))
    {
        *counts.entry(info.id).or_default() += 1;
    }
    CARRIERS
        .iter()
        .map(|info| {
            let (method, credentials_url) = match info.method {
                PollMethod::DirectApi { docs_url, .. } => {
                    (CarrierMethod::DirectApi, Some(docs_url.to_string()))
                }
                PollMethod::ConsumerEndpoint => (CarrierMethod::ConsumerEndpoint, None),
                PollMethod::NotPolled { .. } => (CarrierMethod::NotPolled, None),
            };
            CarrierSummary {
                id: info.id.to_string(),
                label: info.label.to_string(),
                method,
                credentials_url,
                polling: carrier_polling(state, carriers, info),
                parcels: counts.get(info.id).copied().unwrap_or(0),
            }
        })
        .collect()
}

fn load_carrier_summaries(state: &AppState) -> Result<Vec<CarrierSummary>> {
    let parcels = state.store.load_all()?;
    Ok(carrier_summaries(state, &state.carriers.load(), &parcels))
}

/// Every carrier doorstep recognises and how it is polled right now.
#[utoipa::path(
    get,
    path = "/api/carriers",
    responses(
        (status = 200, description = "Known carriers, in a fixed order", body = Vec<CarrierSummary>),
        (status = 500, description = "Reading parcels failed", body = ApiError),
    ),
    tag = "carriers",
)]
async fn api_carriers(State(state): State<AppState>) -> Response {
    match load_carrier_summaries(&state) {
        Ok(summaries) => Json(summaries).into_response(),
        Err(e) => internal_error("loading parcels", e),
    }
}

async fn carriers_page(State(state): State<AppState>) -> Response {
    match load_carrier_summaries(&state) {
        Ok(summaries) => {
            Html(page("Carriers", &render_carriers(&state, &summaries))).into_response()
        }
        Err(e) => internal_error("loading parcels", e),
    }
}

fn render_carriers(state: &AppState, summaries: &[CarrierSummary]) -> String {
    let mut body = format!(
        "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>Carriers</h1>\n\
         <p class=\"meta\">Every carrier doorstep recognises, and how its \
         parcels are kept up to date. Carrier API credentials are set in \
         <a href=\"{}\">settings</a>.</p>\n\
         <table>\n<thead><tr><th>Carrier</th><th>Id</th><th>Method</th>\
         <th>Status</th><th>Parcels</th></tr></thead>\n<tbody>\n",
        escape(&state.url("/")),
        escape(&state.url("/settings")),
    );
    for s in summaries {
        body.push_str(&format!(
            "<tr><td>{}</td><td class=\"mono\">{}</td><td>{}</td>\
             <td class=\"polling\">{}</td><td>{}</td></tr>\n",
            escape(&s.label),
            escape(&s.id),
            escape(s.method.label()),
            polling_note(state, &s.polling),
            s.parcels,
        ));
    }
    body.push_str("</tbody>\n</table>\n");
    body
}

/// The full on-disk record, so callers can see fields doorstep's own
/// model doesn't model.
#[utoipa::path(
    get,
    path = "/api/parcel/{tracking}",
    params(
        ("tracking" = String, Path, description = "Tracking number"),
    ),
    responses(
        (status = 200, description = "The raw parcel record", body = serde_json::Value),
        (status = 404, description = "No parcel with that tracking number"),
        (status = 500, description = "Reading the parcel failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_parcel(State(state): State<AppState>, UrlPath(tracking): UrlPath<String>) -> Response {
    let Ok(tracking) = crate::parcel::TrackingNumber::try_new(tracking) else {
        return not_found();
    };
    match state.store.load(&tracking) {
        Ok(Some(parcel)) => Json(parcel.raw).into_response(),
        Ok(None) => not_found(),
        Err(e) => internal_error("loading parcel", e),
    }
}

/// Create or replace a parcel record. The URL's tracking number wins:
/// if the body sets `trackingNumber` to something else it's rejected,
/// and if it's absent we fill it in.
///
/// With `If-None-Match: *` the record is only ever created: a request
/// for a tracking number that already has one is refused with 412
/// rather than replacing it.
#[utoipa::path(
    put,
    path = "/api/parcel/{tracking}",
    params(
        ("tracking" = String, Path, description = "Tracking number"),
    ),
    request_body(content = serde_json::Value, description = "Parcel record as schema.org JSON"),
    responses(
        (status = 200, description = "Existing record replaced", body = serde_json::Value),
        (status = 201, description = "New record created", body = serde_json::Value),
        (status = 400, description = "Invalid body or tracking number", body = ApiError),
        (status = 412, description = "If-None-Match: * on an existing record", body = ApiError),
        (status = 500, description = "Writing the record failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_put_parcel(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
    headers: HeaderMap,
    Json(mut document): Json<Value>,
) -> Response {
    let tracking = match crate::parcel::TrackingNumber::try_new(tracking) {
        Ok(t) => t,
        Err(e) => return api_bad_request(&format!("invalid tracking number: {e}")),
    };
    let create_only = match headers.get(header::IF_NONE_MATCH).map(|v| v.as_bytes()) {
        None => false,
        Some(b"*") => true,
        // Records carry no entity tags, so there is nothing to compare
        // any other value against.
        Some(_) => return api_bad_request("If-None-Match only supports \"*\""),
    };
    let obj = match document.as_object_mut() {
        Some(obj) => obj,
        None => return api_bad_request("body must be a JSON object"),
    };
    match obj.get("trackingNumber") {
        Some(Value::String(s)) if s.as_str() == tracking.as_str() => {}
        Some(Value::String(s)) => {
            return api_bad_request(&format!(
                "trackingNumber {s:?} in body does not match URL {:?}",
                tracking.as_str()
            ));
        }
        Some(_) => return api_bad_request("trackingNumber must be a string"),
        None => {
            obj.insert(
                "trackingNumber".into(),
                Value::String(tracking.as_str().to_string()),
            );
        }
    }
    if create_only {
        return match state.store.create(&tracking, &document) {
            Ok(true) => (StatusCode::CREATED, Json(document)).into_response(),
            Ok(false) => (
                StatusCode::PRECONDITION_FAILED,
                Json(json!({ "error": "parcel already exists" })),
            )
                .into_response(),
            Err(e) => api_internal_error("creating parcel", tracking.as_str(), e),
        };
    }
    match state.store.save(&tracking, &document) {
        Ok(SaveOutcome::Created) => (StatusCode::CREATED, Json(document)).into_response(),
        Ok(SaveOutcome::Replaced) => (StatusCode::OK, Json(document)).into_response(),
        Err(e) => api_internal_error("saving parcel", tracking.as_str(), e),
    }
}

/// Remove a parcel record. Missing is 404, not idempotent-silent, so
/// callers can tell the difference between "gone" and "never there".
#[utoipa::path(
    delete,
    path = "/api/parcel/{tracking}",
    params(
        ("tracking" = String, Path, description = "Tracking number"),
    ),
    responses(
        (status = 204, description = "Record removed"),
        (status = 400, description = "Invalid tracking number", body = ApiError),
        (status = 404, description = "No parcel with that tracking number", body = ApiError),
        (status = 500, description = "Deleting the record failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_delete_parcel(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
) -> Response {
    let tracking = match crate::parcel::TrackingNumber::try_new(tracking) {
        Ok(t) => t,
        Err(e) => return api_bad_request(&format!("invalid tracking number: {e}")),
    };
    match state.store.delete(&tracking) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_not_found(),
        Err(e) => api_internal_error("deleting parcel", tracking.as_str(), e),
    }
}

/// Poll the carrier for this parcel right now, without waiting for the
/// next scheduled round. On success returns the updated JSON record.
#[utoipa::path(
    post,
    path = "/api/parcel/{tracking}/refresh",
    params(
        ("tracking" = String, Path, description = "Tracking number"),
    ),
    responses(
        (status = 200, description = "Carrier polled and record updated", body = RefreshResponse),
        (status = 400, description = "Invalid tracking number", body = ApiError),
        (status = 404, description = "No parcel with that tracking number", body = ApiError),
        (status = 500, description = "Refreshing the record failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_refresh_parcel(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
) -> Response {
    let parcel = match api_load(&state, tracking, false) {
        Ok(parcel) => parcel,
        Err(response) => return *response,
    };
    let tracking = parcel.tracking_number.clone();
    let carriers = state.carriers.load();
    let outcome = match refresh_parcel(
        &state.store,
        &carriers,
        state.notifier.as_deref(),
        &parcel,
        state.default_postcode.as_deref(),
        &state.call_stats,
        state.timezone,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => return api_internal_error("refreshing parcel", tracking.as_str(), e),
    };
    let reloaded = match state.store.load(&tracking) {
        Ok(Some(parcel)) => parcel,
        Ok(None) => {
            return api_internal_error(
                "reloading parcel after refresh",
                tracking.as_str(),
                anyhow::anyhow!("parcel disappeared during refresh"),
            );
        }
        Err(e) => {
            return api_internal_error("reloading parcel after refresh", tracking.as_str(), e);
        }
    };
    Json(json!({
        "outcome": refresh_outcome_slug(outcome),
        "parcel": reloaded.raw,
    }))
    .into_response()
}

/// The form-post handler for the dashboard's Refresh button: run the
/// same refresh as the API, then redirect back to the detail page so
/// a browser reload doesn't re-post.
async fn refresh_form(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
) -> Response {
    let Ok(tracking) = crate::parcel::TrackingNumber::try_new(tracking) else {
        return not_found();
    };
    let parcel = match state.store.load(&tracking) {
        Ok(Some(parcel)) => parcel,
        Ok(None) => return not_found(),
        Err(e) => return internal_error("loading parcel", e),
    };
    let carriers = state.carriers.load();
    if let Err(e) = refresh_parcel(
        &state.store,
        &carriers,
        state.notifier.as_deref(),
        &parcel,
        state.default_postcode.as_deref(),
        &state.call_stats,
        state.timezone,
    )
    .await
    {
        return internal_error("refreshing parcel", e);
    }
    let target = state.url(&format!("/parcel/{}", parcel.tracking_number));
    (StatusCode::SEE_OTHER, [(header::LOCATION, target)]).into_response()
}

/// Body of the "add postcode" form on the parcel detail page. Kept
/// tiny on purpose: it only ever writes `deliveryPostalCode`.
#[derive(Debug, Clone, Deserialize)]
pub struct PostcodeForm {
    postcode: String,
}

/// Save a delivery postcode against an existing parcel record so the
/// tracking link can be built. Rendered inline on the detail page for
/// carriers whose public tracker keys on postcode plus tracking number
/// (currently PostNL).
async fn postcode_form(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
    Form(form): Form<PostcodeForm>,
) -> Response {
    let Ok(tracking) = crate::parcel::TrackingNumber::try_new(tracking) else {
        return not_found();
    };
    let trimmed = form.postcode.trim();
    if trimmed.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Html(page(
                "Error",
                "<h1>Error</h1>\n<p>Postcode must not be empty.</p>\n",
            )),
        )
            .into_response();
    }
    let parcel = match state.store.load(&tracking) {
        Ok(Some(parcel)) => parcel,
        Ok(None) => return not_found(),
        Err(e) => return internal_error("loading parcel", e),
    };
    if let Err(e) = set_postcode(&state.store, &parcel, trimmed) {
        return internal_error("saving parcel", e);
    }
    let target = state.url(&format!("/parcel/{}", parcel.tracking_number));
    (StatusCode::SEE_OTHER, [(header::LOCATION, target)]).into_response()
}

/// Mark a parcel as delivered by hand, for the common case of a parcel
/// that has turned up but whose carrier never got round to saying so.
/// The change is merged through `apply_update` with `source: "manual"`
/// so the History table shows where it came from, matching how carrier
/// polls and mailsift-filed entries are distinguished.
async fn mark_delivered_form(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
) -> Response {
    let Ok(tracking) = crate::parcel::TrackingNumber::try_new(tracking) else {
        return not_found();
    };
    let parcel = match state.store.load(&tracking) {
        Ok(Some(parcel)) => parcel,
        Ok(None) => return not_found(),
        Err(e) => return internal_error("loading parcel", e),
    };
    if let Err(e) = mark_delivered(&state.store, &parcel, state.now()) {
        return internal_error("saving parcel", e);
    }
    let target = state.url(&format!("/parcel/{}", parcel.tracking_number));
    (StatusCode::SEE_OTHER, [(header::LOCATION, target)]).into_response()
}

/// Record `postcode` as the parcel's delivery postcode, returning the
/// record as written.
fn set_postcode(store: &Store, parcel: &Parcel, postcode: &str) -> Result<Value> {
    let mut document = parcel.raw.clone();
    document
        .as_object_mut()
        .context("parcel record is not a JSON object")?
        .insert(
            "deliveryPostalCode".into(),
            Value::String(postcode.to_string()),
        );
    store.write(&parcel.path, &document)?;
    Ok(document)
}

/// Mark the parcel delivered at `now`, by hand, returning the record as
/// written. The change is merged through `apply_update` with
/// `source: "manual"` so the history shows where it came from.
fn mark_delivered(store: &Store, parcel: &Parcel, now: DateTime<FixedOffset>) -> Result<Value> {
    let update = crate::parcel::StatusUpdate {
        status: DeliveryStatus::Delivered,
        description: None,
        location: None,
        country: None,
        expected_arrival: None,
        delivered_at: Some(now),
        source: "manual".into(),
        pickup_code: None,
        pickup_available_from: None,
        pickup_available_through: None,
        event_time: None,
    };
    let merged = crate::parcel::apply_update(parcel, &update, now);
    store.write(&parcel.path, &merged)?;
    Ok(merged)
}

/// One parcel's summary: the same shape as an entry of
/// `GET /api/parcels`, without listing every parcel to find it.
#[utoipa::path(
    get,
    path = "/api/parcel/{tracking}/summary",
    params(
        ("tracking" = String, Path, description = "Tracking number"),
    ),
    responses(
        (status = 200, description = "The parcel's summary", body = ParcelSummary),
        (status = 400, description = "Invalid tracking number", body = ApiError),
        (status = 404, description = "No parcel with that tracking number", body = ApiError),
        (status = 500, description = "Reading the parcel failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_parcel_summary(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
) -> Response {
    let parcel = match api_load(&state, tracking, true) {
        Ok(parcel) => parcel,
        Err(response) => return *response,
    };
    let carriers = state.carriers.load();
    Json(ParcelSummary::new(&parcel, Utc::now(), &state, &carriers)).into_response()
}

/// Mark a parcel as delivered by hand, for a parcel that has turned up
/// but whose carrier never said so. Returns the record as written.
#[utoipa::path(
    post,
    path = "/api/parcel/{tracking}/delivered",
    params(
        ("tracking" = String, Path, description = "Tracking number"),
    ),
    responses(
        (status = 200, description = "The updated parcel record", body = serde_json::Value),
        (status = 400, description = "Invalid tracking number", body = ApiError),
        (status = 404, description = "No parcel with that tracking number", body = ApiError),
        (status = 500, description = "Saving the record failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_mark_delivered(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
) -> Response {
    let parcel = match api_load(&state, tracking, false) {
        Ok(parcel) => parcel,
        Err(response) => return *response,
    };
    let tracking = parcel.tracking_number.clone();
    match mark_delivered(&state.store, &parcel, state.now()) {
        Ok(record) => Json(record).into_response(),
        Err(e) => api_internal_error("saving parcel", tracking.as_str(), e),
    }
}

/// Body of `PUT /api/parcel/{tracking}/postcode`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PostcodeBody {
    postcode: String,
}

/// Set a parcel's delivery postcode, which some carriers need to build a
/// tracking link or to be polled. Returns the record as written.
#[utoipa::path(
    put,
    path = "/api/parcel/{tracking}/postcode",
    params(
        ("tracking" = String, Path, description = "Tracking number"),
    ),
    request_body = PostcodeBody,
    responses(
        (status = 200, description = "The updated parcel record", body = serde_json::Value),
        (status = 400, description = "Invalid tracking number or empty postcode", body = ApiError),
        (status = 404, description = "No parcel with that tracking number", body = ApiError),
        (status = 500, description = "Saving the record failed", body = ApiError),
    ),
    tag = "parcels",
)]
async fn api_set_postcode(
    State(state): State<AppState>,
    UrlPath(tracking): UrlPath<String>,
    Json(body): Json<PostcodeBody>,
) -> Response {
    let postcode = body.postcode.trim();
    if postcode.is_empty() {
        return api_bad_request("postcode must not be empty");
    }
    let parcel = match api_load(&state, tracking, false) {
        Ok(parcel) => parcel,
        Err(response) => return *response,
    };
    match set_postcode(&state.store, &parcel, postcode) {
        Ok(record) => Json(record).into_response(),
        Err(e) => api_internal_error("saving parcel", parcel.tracking_number.as_str(), e),
    }
}

/// A "Mark as delivered" button on the detail page. Omitted once the
/// parcel is already in a terminal state -- nothing to override.
fn mark_delivered_button(state: &AppState, parcel: &Parcel) -> String {
    if parcel.effective_status().is_final() {
        return String::new();
    }
    format!(
        "<form method=\"post\" action=\"{}\" class=\"mark-delivered\">\
         <button type=\"submit\">Mark as delivered</button>\
         </form>\n",
        escape(&state.url(&format!("/parcel/{}/delivered", parcel.tracking_number))),
    )
}

/// Fields on the settings form. Each credentialed carrier surfaces a
/// `client_id` string and a `secret` password field; a blank secret
/// means "keep the one on file". The single `remove` field carries the
/// value of whichever Remove button was clicked, so per-carrier removal
/// works without a separate route.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SettingsFormFields {
    #[serde(default)]
    royal_mail_client_id: String,
    #[serde(default)]
    royal_mail_secret: String,

    #[serde(default)]
    dhl_secret: String,

    #[serde(default)]
    ups_client_id: String,
    #[serde(default)]
    ups_secret: String,

    #[serde(default)]
    fedex_client_id: String,
    #[serde(default)]
    fedex_secret: String,

    #[serde(default)]
    usps_client_id: String,
    #[serde(default)]
    usps_secret: String,

    #[serde(default)]
    postnord_secret: String,

    #[serde(default)]
    laposte_secret: String,

    #[serde(default)]
    track17_secret: String,

    /// Set to the carrier's key (e.g. `"dhl"`) by the button the user
    /// clicked. Empty when they clicked the main Save button.
    #[serde(default)]
    remove: String,
}

async fn settings_form(State(state): State<AppState>) -> Response {
    let Some(config_lock) = state.config.as_ref() else {
        return not_found();
    };
    let snap = {
        let config = config_lock.lock().unwrap();
        settings::snapshot(&config)
    };
    Html(page("Settings", &render_settings(&state, &snap, None))).into_response()
}

async fn settings_submit(
    State(state): State<AppState>,
    Form(form): Form<SettingsFormFields>,
) -> Response {
    let Some(config_lock) = state.config.as_ref() else {
        return not_found();
    };
    let remove = form.remove.as_str();
    // If a Remove button was clicked, the update for that carrier is
    // the remove-only one and every other carrier is a no-op. Otherwise
    // Save was clicked, so every carrier gets its fields merged in.
    let settings_form = SettingsForm {
        royal_mail: field_to_update(
            "royal_mail",
            remove,
            &form.royal_mail_client_id,
            &form.royal_mail_secret,
        ),
        dhl: field_to_update("dhl", remove, "", &form.dhl_secret),
        ups: field_to_update("ups", remove, &form.ups_client_id, &form.ups_secret),
        fedex: field_to_update("fedex", remove, &form.fedex_client_id, &form.fedex_secret),
        usps: field_to_update("usps", remove, &form.usps_client_id, &form.usps_secret),
        postnord: field_to_update("postnord", remove, "", &form.postnord_secret),
        laposte: field_to_update("laposte", remove, "", &form.laposte_secret),
        track17: field_to_update("track17", remove, "", &form.track17_secret),
    };

    let updated = {
        let current = config_lock.lock().unwrap();
        match settings::apply(&current, &settings_form) {
            Ok(cfg) => cfg,
            Err(e) => {
                let snap = settings::snapshot(&current);
                let body = render_settings(&state, &snap, Some(&format!("{e:#}")));
                return (StatusCode::BAD_REQUEST, Html(page("Settings", &body))).into_response();
            }
        }
    };
    let new_registry = match crate::carriers::build_registry(&updated) {
        Ok(r) => r,
        Err(e) => {
            error!(error = %e, "rebuilding carrier registry after settings save");
            let snap = settings::snapshot(&updated);
            let body = render_settings(
                &state,
                &snap,
                Some(&format!("saved but failed to rebuild carriers: {e:#}")),
            );
            *config_lock.lock().unwrap() = updated;
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(page("Settings", &body)),
            )
                .into_response();
        }
    };
    state.carriers.store(Arc::new(new_registry));
    *config_lock.lock().unwrap() = updated;

    let target = state.url("/settings");
    (StatusCode::SEE_OTHER, [(header::LOCATION, target)]).into_response()
}

/// Turn a carrier's form fields into a [`CarrierUpdate`], honouring the
/// per-carrier Remove button. When `remove` names this carrier, all
/// other fields are ignored and the section is deleted. Otherwise the
/// non-empty client_id / secret win, and blanks mean "no change".
fn field_to_update(this: &str, remove: &str, client_id: &str, secret: &str) -> CarrierUpdate {
    if remove == this {
        return CarrierUpdate {
            remove: true,
            ..Default::default()
        };
    }
    CarrierUpdate {
        client_id: client_id.to_string(),
        secret: secret.to_string(),
        remove: false,
    }
}

fn render_settings(state: &AppState, snap: &Snapshot, error: Option<&str>) -> String {
    let mut body = format!(
        "<p><a href=\"{}\">&larr; All parcels</a></p>\n<h1>Settings</h1>\n\
         <p class=\"meta\">Fill in a carrier's credentials to enable it. \
         New secrets are written to <span class=\"mono\">{}</span> \
         (override with <span class=\"mono\">secrets_dir</span> in \
         <span class=\"mono\">config.toml</span>). \
         Leave the secret field blank to keep the one on file; use \
         Remove to clear a carrier entirely. \
         Some carriers need no credentials and are polled automatically \
         when a parcel record points at them.</p>\n",
        escape(&state.url("/")),
        escape(
            &snap
                .secrets_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(unset)".into()),
        ),
    );
    if let Some(msg) = error {
        body.push_str(&format!("<p class=\"error\">{}</p>\n", escape(msg)));
    }
    body.push_str(&format!(
        "<form method=\"post\" action=\"{}\" autocomplete=\"off\">\n",
        escape(&state.url("/settings")),
    ));
    // Form field prefix paired with the carrier id the table knows it
    // by; the docs URL and whether there is a client id come from
    // CARRIERS rather than being repeated here.
    for (key, carrier_id, state) in [
        ("royal_mail", "royal-mail", &snap.royal_mail),
        ("dhl", "dhl", &snap.dhl),
        ("ups", "ups", &snap.ups),
        ("fedex", "fedex", &snap.fedex),
        ("usps", "usps", &snap.usps),
        ("postnord", "postnord", &snap.postnord),
        ("laposte", "laposte", &snap.laposte),
    ] {
        body.push_str(&carrier_credentialed(key, carrier_id, state));
    }
    body.push_str(&aggregator_fieldset(
        "track17",
        "17track",
        "https://api.17track.net/",
        "Covers 2000+ carriers; stands in for parcels whose carrier \
         has no native client. One quota per new tracking number; \
         lookups are free.",
        &snap.track17,
    ));
    body.push_str("<p><button type=\"submit\">Save settings</button></p>\n");
    body.push_str("</form>\n");
    body
}

/// Render a fieldset for an aggregator. Aggregators have no entry in
/// the `CARRIERS` table (they are not carriers) and use an API key
/// rather than paired credentials, so they get their own renderer.
fn aggregator_fieldset(
    key: &str,
    label: &str,
    docs_url: &str,
    blurb: &str,
    state: &crate::settings::CarrierState,
) -> String {
    let status = if state.configured {
        "configured"
    } else {
        "not configured"
    };
    let mut out = format!(
        "<fieldset>\n<legend>{} <span class=\"meta\">({})</span></legend>\n\
         <p class=\"meta\">{}</p>\n\
         <p class=\"meta\">API key: \
         <a href=\"{}\" rel=\"noopener noreferrer\" target=\"_blank\">{}</a></p>\n",
        escape(label),
        escape(status),
        escape(blurb),
        escape(docs_url),
        escape(docs_url),
    );
    let secret_hint = if state.secret_present {
        "leave blank to keep the current key"
    } else {
        "required to enable this aggregator"
    };
    out.push_str(&format!(
        "<p><label>API key <span class=\"meta\">({})</span><br>\
         <input type=\"password\" name=\"{key}_secret\" value=\"\" autocomplete=\"new-password\">\
         </label></p>\n",
        escape(secret_hint),
    ));
    if state.configured {
        out.push_str(&format!(
            "<p><button type=\"submit\" name=\"remove\" value=\"{key}\" \
             formnovalidate>Remove API key</button></p>\n"
        ));
    }
    out.push_str("</fieldset>\n");
    out
}

/// Render a fieldset for a credentialed carrier: optional client id,
/// a secret field showing whether one is already on file (without
/// revealing it), a link to where the carrier issues credentials, and
/// a Remove button that turns the carrier off.
fn carrier_credentialed(
    key: &str,
    carrier_id: &str,
    state: &crate::settings::CarrierState,
) -> String {
    let info =
        crate::carriers::info_for(carrier_id).expect("settings carrier is missing from CARRIERS");
    let PollMethod::DirectApi {
        docs_url,
        client_id: has_client_id,
    } = info.method
    else {
        // The panel only renders credentialed carriers; anything else
        // reaching here is a table/panel mismatch, not user input.
        panic!("{carrier_id} has no credentials to configure");
    };
    let label = info.label;
    let status = if state.configured {
        "configured"
    } else {
        "not configured"
    };
    let mut out = format!(
        "<fieldset>\n<legend>{} <span class=\"meta\">({})</span></legend>\n\
         <p class=\"meta\">Credentials: \
         <a href=\"{}\" rel=\"noopener noreferrer\" target=\"_blank\">{}</a></p>\n",
        escape(label),
        escape(status),
        escape(docs_url),
        escape(docs_url),
    );
    if has_client_id {
        out.push_str(&format!(
            "<p><label>Client ID<br>\
             <input type=\"text\" name=\"{key}_client_id\" value=\"{}\" \
             autocomplete=\"off\"></label></p>\n",
            escape(state.client_id.as_deref().unwrap_or("")),
        ));
    }
    let secret_hint = if state.secret_present {
        "leave blank to keep the current secret"
    } else {
        "required to enable this carrier"
    };
    out.push_str(&format!(
        "<p><label>Secret <span class=\"meta\">({})</span><br>\
         <input type=\"password\" name=\"{key}_secret\" value=\"\" autocomplete=\"new-password\">\
         </label></p>\n",
        escape(secret_hint),
    ));
    if state.configured {
        out.push_str(&format!(
            "<p><button type=\"submit\" name=\"remove\" value=\"{key}\" \
             formnovalidate>Remove credentials</button></p>\n"
        ));
    }
    out.push_str("</fieldset>\n");
    out
}

fn refresh_outcome_slug(outcome: RefreshOutcome) -> &'static str {
    match outcome {
        RefreshOutcome::Updated => "updated",
        RefreshOutcome::Unchanged => "unchanged",
        RefreshOutcome::NoRecord => "no_record",
        RefreshOutcome::NoCarrier => "no_carrier",
        RefreshOutcome::CarrierNotConfigured => "carrier_not_configured",
        RefreshOutcome::PostcodeRequired => "postcode_required",
    }
}

/// Load the parcel an API request names, or the error response to send:
/// 400 for a malformed tracking number, 404 for one with no record.
/// `with_receipts` fills in contents from order receipts, for views;
/// leave it off when the record is about to be rewritten.
fn api_load(
    state: &AppState,
    tracking: String,
    with_receipts: bool,
) -> Result<Parcel, Box<Response>> {
    let tracking = crate::parcel::TrackingNumber::try_new(tracking)
        .map_err(|e| Box::new(api_bad_request(&format!("invalid tracking number: {e}"))))?;
    let loaded = if with_receipts {
        state.load_parcel(&tracking)
    } else {
        state.store.load(&tracking)
    };
    match loaded {
        Ok(Some(parcel)) => Ok(parcel),
        Ok(None) => Err(Box::new(api_not_found())),
        Err(e) => Err(Box::new(api_internal_error(
            "loading parcel",
            tracking.as_str(),
            e,
        ))),
    }
}

fn api_bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

fn api_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "no such parcel" })),
    )
        .into_response()
}

fn api_internal_error(context: &str, tracking: &str, error: anyhow::Error) -> Response {
    error!(context, tracking, error = %error, "request failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "internal error" })),
    )
        .into_response()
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
         <title>{} - doorstep</title>\n<style>{}</style>\n</head>\n<body>\n{}</body>\n</html>\n",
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
.polling { font-size: 0.85rem; opacity: 0.75; margin: 0.75rem 0 0; }
.polling a { color: inherit; }
.badge { display: inline-block; padding: 0.1rem 0.5rem; border-radius: 0.7rem;
         font-size: 0.8rem; white-space: nowrap; }
.badge.delivered { background: #2e7d3222; color: #2e7d32; }
.badge.out { background: #ef6c0022; color: #ef6c00; }
.badge.transit { background: #1565c022; color: #1565c0; }
.badge.problem { background: #c6282822; color: #c62828; }
.badge.pending { background: #8884; }
.badge.overdue { background: #c6282822; color: #c62828; }
tr.overdue { background: #c6282811; }
td.overdue, dd.overdue { color: #c62828; font-weight: 600; }
.badge.pickup-due { background: #ef6c0022; color: #ef6c00; }
.badge.pickup-expired { background: #c6282822; color: #c62828; }
tr.pickup-due { background: #ef6c0011; }
tr.pickup-expired { background: #c6282811; }
dd.pickup-due { color: #ef6c00; font-weight: 600; }
dd.pickup-expired { color: #c62828; font-weight: 600; }
.pickup-reminder { border: 2px solid #ef6c00; border-radius: 0.5rem;
                   padding: 0.2rem 1rem; margin: 1rem 0; background: #ef6c0011; }
.pickup-reminder h2 { margin-top: 0.5rem; }
.pickup-reminder ul { padding-left: 1.2rem; }
dt { font-weight: 600; font-size: 0.85rem; opacity: 0.7; }
dd { margin: 0 0 0.6rem 0; }
.action { margin-left: 0.5rem; }
.sender { display: block; font-size: 0.85rem; opacity: 0.7; }
ul.items { padding-left: 1.2rem; }
ul.items img { display: block; max-height: 8rem; margin: 0.3rem 0; }
.error { color: #c62828; font-weight: 600; }
form label { display: inline-block; }
form input[type=\"text\"], form input[type=\"password\"], form select { min-width: 20rem; padding: 0.2rem 0.3rem; }
button { padding: 0.4rem 0.8rem; }
fieldset { border: 1px solid #8884; border-radius: 0.4rem; margin: 1rem 0; padding: 0.6rem 1rem; }
fieldset legend { padding: 0 0.4rem; font-weight: 600; }
form.refresh { margin: 1rem 0; }
form.filter { margin: 1rem 0; display: flex; flex-wrap: wrap; gap: 0.6rem;
              align-items: end; }
form.filter input[type=\"search\"] { min-width: 18rem; padding: 0.2rem 0.3rem; }
form.filter select { min-width: 10rem; padding: 0.2rem 0.3rem; }
table.chart th[scope=\"row\"] { font-family: ui-monospace, monospace; font-weight: 400;
                                width: 6rem; opacity: 0.8; }
table.chart td.bar { width: 100%; }
table.chart td.bar span { display: block; height: 0.9rem; background: #1565c088;
                          border-radius: 0.2rem; min-width: 1px; }
#map { height: 32rem; margin: 1rem 0; border-radius: 0.4rem; }
table.chart td.count { text-align: right; width: 3rem; font-variant-numeric: tabular-nums; }
";

/// Client-side incremental filter for the index. Mirrors what
/// apply_filter does server-side: substring match on the row's
/// data-search haystack, and exact match on data-status. The submit
/// button and no-JS full-reload path still work as a fallback.
const FILTER_SCRIPT: &str = "<script>\n\
(function () {\n\
  var form = document.querySelector('form.filter');\n\
  if (!form) return;\n\
  var qInput = form.querySelector('input[name=\"q\"]');\n\
  var statusSel = form.querySelector('select[name=\"status\"]');\n\
  var submit = form.querySelector('button[type=\"submit\"]');\n\
  if (submit) submit.hidden = true;\n\
  var sections = document.querySelectorAll('section[data-section]');\n\
  function apply() {\n\
    var needle = (qInput.value || '').trim().toLowerCase();\n\
    var status = (statusSel.value || '').trim();\n\
    var filtered = needle !== '' || status !== '';\n\
    sections.forEach(function (section) {\n\
      var rows = section.querySelectorAll('tbody tr');\n\
      var shown = 0;\n\
      rows.forEach(function (row) {\n\
        var matches = true;\n\
        if (status && row.getAttribute('data-status') !== status) matches = false;\n\
        if (matches && needle) {\n\
          var hay = row.getAttribute('data-search') || '';\n\
          if (hay.indexOf(needle) === -1) matches = false;\n\
        }\n\
        row.hidden = !matches;\n\
        if (matches) shown++;\n\
      });\n\
      var table = section.querySelector('[data-role=\"table\"]');\n\
      var empty = section.querySelector('[data-role=\"empty\"]');\n\
      if (table) table.hidden = shown === 0;\n\
      if (empty) {\n\
        empty.hidden = shown !== 0;\n\
        var text = filtered ? empty.getAttribute('data-no-match')\n\
                            : empty.getAttribute('data-empty');\n\
        if (text) empty.textContent = text;\n\
      }\n\
      var counter = document.querySelector('[data-count=\"' + section.getAttribute('data-section') + '\"]');\n\
      if (counter) counter.textContent = shown;\n\
    });\n\
    updateClear(filtered);\n\
  }\n\
  function updateClear(filtered) {\n\
    var clear = form.querySelector('a.action');\n\
    if (!clear) return;\n\
    clear.hidden = !filtered;\n\
  }\n\
  qInput.addEventListener('input', apply);\n\
  statusSel.addEventListener('change', apply);\n\
  apply();\n\
})();\n\
</script>\n";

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

/// Default permission bits for a unix socket. 0666 so a reverse proxy
/// running as a different user can connect; the socket usually lives
/// under `$HOME`, where the directory already limits who can reach it.
pub const DEFAULT_SOCKET_MODE: u32 = 0o666;

/// Where the dashboard listens. Mirrors mailsift's convention so the
/// two can be deployed the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl Listen {
    /// Parse `unix:/path/to/sock`, or else a TCP `host:port`.
    pub fn parse(spec: &str) -> Result<Self> {
        if let Some(path) = spec.strip_prefix("unix:") {
            if path.is_empty() {
                anyhow::bail!("empty unix socket path in listen spec {spec:?}");
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        let addr = spec
            .parse()
            .with_context(|| format!("parsing listen spec {spec:?}"))?;
        Ok(Self::Tcp(addr))
    }
}

/// Serve until the process is asked to stop.
pub async fn serve(listen: &str, state: AppState, socket_mode: Option<u32>) -> Result<()> {
    match Listen::parse(listen)? {
        Listen::Tcp(addr) => serve_tcp(addr, router(state)).await,
        Listen::Unix(path) => {
            serve_unix(
                &path,
                router(state),
                socket_mode.unwrap_or(DEFAULT_SOCKET_MODE),
            )
            .await
        }
    }
}

async fn serve_tcp(addr: SocketAddr, app: Router) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(addr = %listener.local_addr().unwrap_or(addr), "listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serving HTTP")
}

/// Accept-loop for a unix socket. axum 0.7's `serve` only takes a
/// `TcpListener`, so drive hyper directly. Each connection gets its own
/// task and a `Router` clone, which is cheap -- it is an `Arc` inside.
async fn serve_unix(path: &Path, app: Router, mode: u32) -> Result<()> {
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use std::os::unix::fs::FileTypeExt;
    use tower_service::Service;

    // A socket left behind by an unclean exit would make bind fail.
    // Only a socket, though: refusing to unlink anything else keeps a
    // misconfigured path from eating a regular file.
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                anyhow::bail!("{} exists and is not a socket", path.display());
            }
            fs::remove_file(path)
                .with_context(|| format!("removing stale socket {}", path.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("stat {}", path.display()));
        }
    }

    // A socket is created 0777 masked by the umask, so binding at the
    // final path and chmod-ing after would briefly expose a socket the
    // caller asked to be private. Bind inside a directory only this
    // user can enter, set the mode there, then move it into place --
    // a rename is atomic, so nothing ever observes a loose socket at
    // the real path. This avoids touching the process-wide umask,
    // which would race any concurrent file creation.
    // A bare filename has an empty parent, which means the current
    // directory rather than no directory at all.
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // Kept short: the staged path is what actually gets bound, and a
    // unix socket path is limited to about 108 bytes.
    let staging = tempfile::Builder::new()
        .prefix(".s")
        .tempdir_in(dir)
        .with_context(|| format!("creating staging dir in {}", dir.display()))?;
    let staged = staging.path().join("s");

    let listener = tokio::net::UnixListener::bind(&staged).with_context(|| {
        format!(
            "binding {} (staged at {}, which must fit the ~108 byte unix socket path limit)",
            path.display(),
            staged.display()
        )
    })?;
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&staged)
            .with_context(|| format!("stat {}", staged.display()))?
            .permissions();
        perms.set_mode(mode);
        fs::set_permissions(&staged, perms)
            .with_context(|| format!("chmod {}", staged.display()))?;
    }
    fs::rename(&staged, path)
        .with_context(|| format!("moving socket into place at {}", path.display()))?;
    // The socket now lives at its real path, so the staging directory
    // is empty and can go. Dropping the guard removes it; doing so
    // explicitly keeps it from lingering for the life of the server.
    drop(staging);
    tracing::info!(path = %path.display(), mode = format!("{mode:o}"), "listening");

    let mut shutdown = std::pin::pin!(tokio::signal::ctrl_c());
    loop {
        let (stream, _addr) = tokio::select! {
            accepted = listener.accept() => accepted.context("accepting unix connection")?,
            _ = &mut shutdown => break,
        };
        let io = TokioIo::new(stream);
        let app = app.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req: hyper::Request<Incoming>| {
                let mut app = app.clone();
                let req = req.map(axum::body::Body::new);
                async move { app.call(req).await }
            });
            if let Err(err) = Builder::new(TokioExecutor::new())
                .serve_connection(io, svc)
                .await
            {
                tracing::warn!(error = %err, "unix connection failed");
            }
        });
    }

    // The socket is useless once nobody is accepting on it.
    let _ = fs::remove_file(path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parcel::Parcel;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use tower::ServiceExt;

    #[test]
    fn base_path_normalisation() {
        assert_eq!(normalise_base_path(""), "");
        assert_eq!(normalise_base_path("/"), "");
        assert_eq!(normalise_base_path("doorstep"), "/doorstep");
        assert_eq!(normalise_base_path("/doorstep/"), "/doorstep");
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
        let (current, previous) = partition(parcels, 90, 30, now());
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
    fn list_expected_shows_delivery_time_for_delivered_parcels() {
        let delivered = parcel(json!({
            "trackingNumber": "DONE1",
            "deliveryStatus": "Delivered",
            "expectedArrivalUntil": "2026-08-27",
            "actualDeliveryTime": "2026-08-28T14:05:00Z"
        }));
        assert_eq!(
            list_expected(&delivered, Tz::UTC),
            "Delivered Fri 28 Aug 14:05"
        );
    }

    #[test]
    fn list_expected_uses_history_when_status_is_stale() {
        let delivered = parcel(json!({
            "trackingNumber": "DONE2",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-08-27",
            "history": [
                {"deliveryStatus": "OnItsWay", "receivedAt": "2026-08-26T09:00:00Z"},
                {"deliveryStatus": "Delivered", "receivedAt": "2026-08-28T11:30:00Z"}
            ]
        }));
        assert_eq!(
            list_expected(&delivered, Tz::UTC),
            "Delivered Fri 28 Aug 11:30"
        );
    }

    #[test]
    fn list_expected_falls_back_to_expected_date() {
        let in_transit = parcel(json!({
            "trackingNumber": "WAY1",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-08-31"
        }));
        assert_eq!(list_expected(&in_transit, Tz::UTC), "Mon 31 Aug");
        let delivered_unknown_time = parcel(json!({
            "trackingNumber": "DONE3",
            "deliveryStatus": "Delivered",
            "expectedArrivalUntil": "2026-08-27"
        }));
        assert_eq!(
            list_expected(&delivered_unknown_time, Tz::UTC),
            "Thu 27 Aug"
        );
        let returned = parcel(json!({
            "trackingNumber": "BACK1",
            "deliveryStatus": "Returned",
            "actualDeliveryTime": "2026-08-28T14:05:00Z"
        }));
        assert_eq!(list_expected(&returned, Tz::UTC), "-");
    }

    #[test]
    fn list_expected_shows_delivery_time_in_the_display_zone() {
        let delivered = parcel(json!({
            "trackingNumber": "DONE4",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2026-08-28T23:30:00Z"
        }));
        assert_eq!(
            list_expected(&delivered, Tz::Europe__London),
            "Delivered Sat 29 Aug 00:30"
        );
    }

    #[test]
    fn list_expected_does_not_shift_a_bare_date() {
        let in_transit = parcel(json!({
            "trackingNumber": "WAY2",
            "deliveryStatus": "OnItsWay",
            "expectedArrivalUntil": "2026-08-31"
        }));
        for tz in [Tz::Pacific__Kiritimati, Tz::America__Los_Angeles] {
            assert_eq!(list_expected(&in_transit, tz), "Mon 31 Aug");
        }
    }

    #[test]
    fn partition_drops_deliveries_past_the_retention_window() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "OLD",
            "deliveryStatus": "Delivered",
            "actualDeliveryTime": "2026-01-02T10:00:00Z"
        }))];
        let (current, previous) = partition(parcels, 90, 30, now());
        assert!(current.is_empty());
        assert!(previous.is_empty());
    }

    #[test]
    fn partition_moves_parcels_gone_quiet_out_of_transit() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "QUIET",
            "deliveryStatus": "OnItsWay",
            "receivedAt": "2026-07-01T10:00:00Z"
        }))];
        let (current, previous) = partition(parcels, 90, 30, now());
        assert!(current.is_empty());
        assert_eq!(previous.len(), 1);
    }

    #[test]
    fn partition_treats_returned_as_previous() {
        let parcels = vec![parcel(json!({
            "trackingNumber": "BACK",
            "deliveryStatus": "Returned",
            "receivedAt": "2026-08-20T10:00:00Z"
        }))];
        let (current, previous) = partition(parcels, 90, 30, now());
        assert!(current.is_empty());
        assert_eq!(previous.len(), 1);
    }

    fn test_state(dir: &std::path::Path) -> AppState {
        AppState {
            store: Arc::new(Store::new(dir.to_path_buf())),
            carriers: crate::carriers::shared(Registry::new()),
            notifier: None,
            base_path: String::new(),
            retain_days: 90,
            stale_after_days: 365,
            default_postcode: None,
            receipts_dir: None,
            poll_interval: std::time::Duration::from_secs(3600),
            config: None,
            call_stats: crate::call_stats::CallStats::new(),
            geocoder: None,
            timezone: chrono_tz::Tz::UTC,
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
    async fn metrics_reports_parcels_and_calls() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("TQ123GB.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "TQ123GB",
                "deliveryStatus": "OutForDelivery",
                "receivedAt": (Utc::now() - Duration::days(1)).to_rfc3339()
            }))
            .unwrap(),
        )
        .unwrap();
        let state = test_state(tmp.path());
        state.call_stats.record_success(
            "royal-mail",
            crate::call_stats::SourceKind::Carrier,
            1,
            Utc::now(),
        );
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let body = body_string(response).await;
        let samples: Vec<&str> = body
            .lines()
            .filter(|l| l.starts_with("doorstep_parcels") || l.starts_with("doorstep_api_calls"))
            .collect();
        assert_eq!(
            samples,
            vec![
                "doorstep_parcels{status=\"Scheduled\"} 0",
                "doorstep_parcels{status=\"OnItsWay\"} 0",
                "doorstep_parcels{status=\"OutForDelivery\"} 1",
                "doorstep_parcels{status=\"Delivered\"} 0",
                "doorstep_parcels{status=\"Returned\"} 0",
                "doorstep_parcels{status=\"Problem\"} 0",
                "doorstep_parcels{status=\"Unknown\"} 0",
                "doorstep_parcels_in_flight 1",
                "doorstep_parcels_overdue 0",
                "doorstep_parcels_pickup_due_soon 0",
                "doorstep_parcels_pickup_expired 0",
                "doorstep_parcels_stale 0",
                "doorstep_api_calls_total{source=\"royal-mail\",kind=\"carrier\",outcome=\"success\"} 1",
                "doorstep_api_calls_total{source=\"royal-mail\",kind=\"carrier\",outcome=\"failure\"} 0",
            ]
        );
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
    async fn index_highlights_an_overdue_parcel() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("LATE1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "LATE1",
                "deliveryStatus": "OnItsWay",
                "description": "Late book",
                "receivedAt": (Utc::now() - Duration::days(5)).to_rfc3339(),
                "expectedArrivalUntil": (Utc::now() - Duration::days(2)).date_naive().to_string()
            }))
            .unwrap(),
        )
        .unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(
            body.contains("<tr class=\"overdue\" data-status="),
            "{body}"
        );
        assert!(
            body.contains("class=\"overdue\" title=\"Overdue\""),
            "{body}"
        );
    }

    fn write_pickup_parcel(dir: &std::path::Path, tracking: &str, through: DateTime<Utc>) {
        std::fs::write(
            dir.join(format!("{tracking}.json")),
            serde_json::to_vec(&json!({
                "trackingNumber": tracking,
                "deliveryStatus": "OutForDelivery",
                "description": format!("Parcel {tracking}"),
                "history": [{
                    "deliveryStatus": "OutForDelivery",
                    "location": "Bruna Amsterdam CS",
                    "accessCode": format!("C-{tracking}"),
                    "availableThrough": through.to_rfc3339(),
                }]
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn index_lists_pickups_to_collect_soonest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let soon = Utc::now() + Duration::hours(5);
        let gone = Utc::now() - Duration::hours(3);
        write_pickup_parcel(tmp.path(), "SOON1", soon);
        write_pickup_parcel(tmp.path(), "GONE1", gone);
        write_pickup_parcel(tmp.path(), "LATER1", Utc::now() + Duration::days(4));
        let (_, body) = get(tmp.path(), "/?q=nomatch").await;
        let start = body.find("<section class=\"pickup-reminder\">").unwrap();
        let end = body[start..].find("</section>").unwrap() + start;
        assert_eq!(
            &body[start..end],
            format!(
                "<section class=\"pickup-reminder\">\n<h2>To collect</h2>\n<ul>\n\
                 <li class=\"pickup-expired\"><a href=\"/parcel/GONE1\">Parcel GONE1</a> \
                 at Bruna Amsterdam CS, code <span class=\"mono\">C-GONE1</span>, was due by {} \
                 <span class=\"badge pickup-expired\">Expired</span></li>\n\
                 <li class=\"pickup-due\"><a href=\"/parcel/SOON1\">Parcel SOON1</a> \
                 at Bruna Amsterdam CS, code <span class=\"mono\">C-SOON1</span>, collect by {} \
                 <span class=\"badge pickup-due\">Due soon</span></li>\n\
                 </ul>\n",
                gone.format("%Y-%m-%d %H:%M"),
                soon.format("%Y-%m-%d %H:%M"),
            )
        );
    }

    #[tokio::test]
    async fn index_highlights_a_pickup_due_soon() {
        let tmp = tempfile::tempdir().unwrap();
        write_pickup_parcel(tmp.path(), "SOON2", Utc::now() + Duration::hours(5));
        let (_, body) = get(tmp.path(), "/").await;
        assert!(
            body.contains("<tr class=\"pickup-due\" data-status="),
            "{body}"
        );
    }

    #[tokio::test]
    async fn index_has_no_pickup_banner_without_urgent_pickups() {
        let tmp = tempfile::tempdir().unwrap();
        write_pickup_parcel(tmp.path(), "LATER2", Utc::now() + Duration::days(4));
        let (_, body) = get(tmp.path(), "/").await;
        assert!(!body.contains("pickup-reminder\">"), "{body}");
    }

    #[tokio::test]
    async fn detail_marks_a_pickup_due_soon() {
        let tmp = tempfile::tempdir().unwrap();
        let soon = Utc::now() + Duration::hours(5);
        write_pickup_parcel(tmp.path(), "SOON3", soon);
        let (_, body) = get(tmp.path(), "/parcel/SOON3").await;
        assert!(
            body.contains(&format!(
                "<dt>Collect by</dt><dd class=\"pickup-due\">{} \
                 <span class=\"badge pickup-due\">Due soon</span></dd>\n",
                soon.format("%Y-%m-%d %H:%M")
            )),
            "{body}"
        );
    }

    #[tokio::test]
    async fn api_parcels_flags_a_pickup_due_soon() {
        let tmp = tempfile::tempdir().unwrap();
        write_pickup_parcel(tmp.path(), "SOON4", Utc::now() + Duration::hours(5));
        let (_, body) = get(tmp.path(), "/api/parcels").await;
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["current"][0]["pickup"]["urgency"], "due_soon");
    }

    #[tokio::test]
    async fn detail_marks_an_overdue_expected_date() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("LATE2.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "LATE2",
                "deliveryStatus": "OnItsWay",
                "receivedAt": "2020-01-01T09:00:00Z",
                "expectedArrivalUntil": "2020-06-01"
            }))
            .unwrap(),
        )
        .unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/parcel/LATE2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("<dd class=\"overdue\">"), "{body}");
        assert!(body.contains("Overdue</span>"), "{body}");
    }

    #[tokio::test]
    async fn api_parcels_flags_overdue() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("LATE3.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "LATE3",
                "deliveryStatus": "OnItsWay",
                "receivedAt": (Utc::now() - Duration::days(5)).to_rfc3339(),
                "expectedArrivalUntil": (Utc::now() - Duration::days(2)).date_naive().to_string()
            }))
            .unwrap(),
        )
        .unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/api/parcels")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(parsed["current"][0]["overdue"], true);
    }

    #[tokio::test]
    async fn api_parcels_reports_pickup_info_from_the_latest_event() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("3SXYZ.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "3SXYZ",
                "deliveryStatus": "OutForDelivery",
                "history": [{
                    "seen_at": "2026-08-04T09:15:00Z",
                    "deliveryStatus": "OutForDelivery",
                    "@type": "DeliveryEvent",
                    "location": "Bruna Amsterdam CS",
                    "accessCode": "O3SXYZ",
                    "availableThrough": "2026-08-11T22:00:00Z",
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("PLAIN1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "PLAIN1",
                "deliveryStatus": "OnItsWay",
                "history": [{
                    "seen_at": "2026-08-03T09:15:00Z",
                    "deliveryStatus": "OnItsWay",
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/api/parcels")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(parsed["current"][0]["tracking_number"], "3SXYZ");
        assert_eq!(
            parsed["current"][0]["pickup"],
            json!({
                "location": "Bruna Amsterdam CS",
                "code": "O3SXYZ",
                "available_from": null,
                "available_through": "2026-08-11T22:00:00+00:00",
                "urgency": "expired",
            })
        );
        assert_eq!(parsed["current"][1]["tracking_number"], "PLAIN1");
        assert_eq!(parsed["current"][1]["pickup"], serde_json::Value::Null);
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
    async fn detail_page_shows_times_in_the_display_zone() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("TZ1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "TZ1",
                "deliveryStatus": "Delivered",
                "actualDeliveryTime": "2026-03-29T12:00:00Z",
                "lastPolledAt": "2026-03-29T12:30:00Z",
                "history": [
                    {"seen_at": "2026-03-28T12:00:00Z", "deliveryStatus": "OnItsWay",
                     "availableFrom": "2026-03-28T08:00:00Z",
                     "availableThrough": "2026-04-04T16:00:00Z"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let state = AppState {
            timezone: Tz::Europe__Amsterdam,
            ..test_state(tmp.path())
        };
        let app = router(state);
        let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
        let body = body_string(app.clone().oneshot(get("/parcel/TZ1")).await.unwrap()).await;
        // Either side of the switch to summer time on 29 March.
        for expected in [
            "<dt>Delivered</dt><dd>2026-03-29 14:00</dd>",
            "<dt>Last polled</dt><dd>2026-03-29 14:30</dd>",
            "<dt>Available from</dt><dd>2026-03-28 09:00</dd>",
            "<dt>Collect by</dt><dd>2026-04-04 18:00</dd>",
            "<tr><td>2026-03-28 13:00</td>",
        ] {
            assert!(body.contains(expected), "{expected} not in {body}");
        }

        let summary = body_string(app.oneshot(get("/api/parcel/TZ1/summary")).await.unwrap()).await;
        let summary: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(summary["delivered_at"], "2026-03-29T12:00:00+00:00");
        assert_eq!(summary["last_polled"], "2026-03-29T12:30:00+00:00");
    }

    #[tokio::test]
    async fn offsets_are_converted_for_display_and_kept_in_the_api() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("TZ2.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "TZ2",
                "deliveryStatus": "OutForDelivery",
                "expectedArrivalFrom": "2026-11-06T00:30:00+01:00",
                "expectedArrivalUntil": "2026-11-06T01:30:00+01:00",
                "history": [
                    {"receivedAt": "2026-11-05T23:45:00+01:00", "deliveryStatus": "OutForDelivery",
                     "availableThrough": "2026-11-13T18:00:00-05:00"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let state = AppState {
            timezone: Tz::Europe__London,
            ..test_state(tmp.path())
        };
        let app = router(state);
        let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
        let body = body_string(app.clone().oneshot(get("/parcel/TZ2")).await.unwrap()).await;
        // The carrier's window is shown as the carrier gave it.
        assert!(
            body.contains(">Friday 6 November 2026, 00:30-01:30 <"),
            "expected arrival window not in {body}"
        );
        // The pickup deadline is shown in the viewer's zone (+00:00 in London
        // in November), converted from the source's -05:00.
        assert!(
            body.contains("<dt>Collect by</dt><dd")
                && body.contains(">2026-11-13 23:00"),
            "collect-by not in {body}"
        );

        let summary = body_string(app.oneshot(get("/api/parcel/TZ2/summary")).await.unwrap()).await;
        let summary: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(summary["expected_arrival"], "2026-11-06");
        assert_eq!(
            summary["expected_arrival_from"],
            "2026-11-06T00:30:00+01:00"
        );
        assert_eq!(summary["last_activity"], "2026-11-05T23:45:00+01:00");
        assert_eq!(
            summary["pickup"]["available_through"],
            "2026-11-13T18:00:00-05:00"
        );
    }

    /// A parcels dir with one PostNL record, so we can exercise the
    /// "carrier needs a postcode" flow.
    fn postnl_dir(with_postcode: bool) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let mut record = json!({
            "trackingNumber": "3SCCVZ035489981",
            "deliveryStatus": "OnItsWay",
            "description": "Boekje",
            "provider": {"@id": "postnl", "name": "PostNL"},
            "receivedAt": "2026-08-29T09:00:00Z"
        });
        if with_postcode && let Some(obj) = record.as_object_mut() {
            obj.insert("deliveryPostalCode".into(), Value::String("3533TK".into()));
        }
        std::fs::write(
            tmp.path().join("3SCCVZ035489981.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        tmp
    }

    #[tokio::test]
    async fn postnl_detail_shows_postcode_form_when_missing() {
        let tmp = postnl_dir(false);
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/parcel/3SCCVZ035489981")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        // No tracking link, but a form to add the missing postcode.
        assert!(
            !body.contains("jouw.postnl.nl/track-and-trace"),
            "should not render a broken tracking url: {body}"
        );
        assert!(body.contains("Postcode needed"), "{body}");
        assert!(
            body.contains("action=\"/parcel/3SCCVZ035489981/postcode\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn postnl_detail_shows_tracking_link_when_postcode_is_present() {
        let tmp = postnl_dir(true);
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/parcel/3SCCVZ035489981")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(
            body.contains("jouw.postnl.nl/track-and-trace/3SCCVZ035489981-NL-3533TK"),
            "{body}"
        );
        assert!(!body.contains("Postcode needed"), "{body}");
    }

    #[tokio::test]
    async fn postcode_post_saves_the_postcode_and_redirects_back() {
        let tmp = postnl_dir(false);
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/parcel/3SCCVZ035489981/postcode")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("postcode=3533+tk"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get("location").unwrap(),
            "/parcel/3SCCVZ035489981"
        );

        // The postcode is now on the record, verbatim (the URL builder
        // normalises separately).
        let record: Value = serde_json::from_slice(
            &std::fs::read(tmp.path().join("3SCCVZ035489981.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record["deliveryPostalCode"], "3533 tk");

        // The detail page now renders a proper link (with the URL
        // builder's uppercasing/space-stripping applied).
        let (_, body) = get(tmp.path(), "/parcel/3SCCVZ035489981").await;
        assert!(body.contains("3SCCVZ035489981-NL-3533TK"), "{body}");
    }

    #[tokio::test]
    async fn postcode_post_rejects_a_blank_value() {
        let tmp = postnl_dir(false);
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/parcel/3SCCVZ035489981/postcode")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("postcode=+++"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // Record is untouched.
        let record: Value = serde_json::from_slice(
            &std::fs::read(tmp.path().join("3SCCVZ035489981.json")).unwrap(),
        )
        .unwrap();
        assert!(record.get("deliveryPostalCode").is_none());
    }

    #[tokio::test]
    async fn detail_offers_a_mark_as_delivered_button() {
        let tmp = populated_dir();
        let (status, body) = get(tmp.path(), "/parcel/TQ123GB").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Mark as delivered"), "{body}");
        assert!(
            body.contains("action=\"/parcel/TQ123GB/delivered\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn detail_hides_the_button_once_delivered() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("DONE1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "DONE1",
                "deliveryStatus": "Delivered",
                "receivedAt": "2026-08-20T09:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        let (_, body) = get(tmp.path(), "/parcel/DONE1").await;
        assert!(!body.contains("Mark as delivered"), "{body}");
    }

    #[tokio::test]
    async fn mark_delivered_stamps_status_and_records_manual_source() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/parcel/TQ123GB/delivered")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get("location").unwrap(),
            "/parcel/TQ123GB"
        );

        let record: Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("TQ123GB.json")).unwrap())
                .unwrap();
        assert_eq!(record["deliveryStatus"], "Delivered");
        assert!(
            record.get("actualDeliveryTime").is_some(),
            "delivery time stamped: {record}"
        );
        let last = record["history"].as_array().unwrap().last().unwrap();
        assert_eq!(last["deliveryStatus"], "Delivered");
        assert_eq!(last["source"], "manual");
    }

    #[tokio::test]
    async fn mark_delivered_is_a_not_found_for_an_unknown_parcel() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/parcel/NOPE/delivered")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// Fetch a URL and return (status, body) -- test helper mirroring
    /// the one in end_to_end.rs but scoped to this module.
    async fn get(dir: &std::path::Path, uri: &str) -> (StatusCode, String) {
        let response = router(test_state(dir))
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = body_string(response).await;
        (status, body)
    }

    fn write_parcel(dir: &std::path::Path, tracking: &str, body: serde_json::Value) {
        std::fs::write(
            dir.join(format!("{tracking}.json")),
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
    }

    /// A state with the map on, whose geocode cache already holds
    /// `cache`. The Nominatim URL is never contacted by the web layer.
    fn map_state(dir: &std::path::Path, cache: serde_json::Value) -> AppState {
        let cache_path = dir.join("geocode.json");
        std::fs::write(&cache_path, cache.to_string()).unwrap();
        let geocoder =
            Geocoder::new(&url::Url::parse("http://127.0.0.1:9/").unwrap(), cache_path).unwrap();
        AppState {
            base_path: "/ds".into(),
            geocoder: Some(Arc::new(geocoder)),
            timezone: chrono_tz::Tz::UTC,
            ..test_state(&dir.join("parcels"))
        }
    }

    #[test]
    fn map_places_parcels_at_their_cached_location() {
        let tmp = tempfile::tempdir().unwrap();
        let parcels = tmp.path().join("parcels");
        std::fs::create_dir(&parcels).unwrap();
        let records = [
            ("A1", "OnItsWay", "Book", Some("Bonn")),
            ("A2", "OnItsWay", "</script>", Some("Bonn")),
            ("B1", "OnItsWay", "Lamp", Some("Stafford DO")),
            ("C1", "OnItsWay", "Mug", Some("Cologne")),
            ("D1", "OnItsWay", "Pen", None),
            ("E1", "Delivered", "Old", Some("Berlin")),
        ];
        for (tracking, status, description, location) in records {
            write_parcel(
                &parcels,
                tracking,
                json!({
                    "trackingNumber": tracking,
                    "deliveryStatus": status,
                    "description": description,
                    "receivedAt": "2026-08-29T09:00:00Z",
                    "history": [{"deliveryStatus": status, "location": location}]
                }),
            );
        }
        let state = map_state(
            tmp.path(),
            json!({
                "Bonn": {"lat": 50.7, "lon": 7.1},
                "Berlin": {"lat": 52.5, "lon": 13.4},
                "Stafford DO": {"not_found_at": Utc::now().to_rfc3339()}
            }),
        );

        let mut rows: Vec<Parcel> = state.store.load_all().unwrap();
        rows.sort_by(|a, b| a.tracking_number.as_str().cmp(b.tracking_number.as_str()));
        let (current, _) = partition(rows, 90, 365, Utc::now());
        let html = render_map(&state, state.geocoder.as_deref().unwrap(), &current);

        assert!(
            html.contains(
                "<script type=\"application/json\" id=\"map-data\">\
                 [{\"lat\":50.7,\"lon\":7.1,\"location\":\"Bonn\",\"approximate\":false,\"parcels\":[\
                 {\"label\":\"Book\",\"url\":\"/ds/parcel/A1\"},\
                 {\"label\":\"\\u003c/script>\",\"url\":\"/ds/parcel/A2\"}]}]</script>"
            ),
            "{html}"
        );
        assert!(
            html.contains(
                "<tbody>\n\
                 <tr><td><a href=\"/ds/parcel/B1\">Lamp</a></td><td>Unknown carrier</td>\
                 <td>Stafford DO</td><td>Location not recognised</td></tr>\n\
                 <tr><td><a href=\"/ds/parcel/C1\">Mug</a></td><td>Unknown carrier</td>\
                 <td>Cologne</td><td>Not looked up yet</td></tr>\n\
                 <tr><td><a href=\"/ds/parcel/D1\">Pen</a></td><td>Unknown carrier</td>\
                 <td>-</td><td>No location reported</td></tr>\n\
                 </tbody>"
            ),
            "{html}"
        );
        assert!(!html.contains("Berlin"), "{html}");
        assert!(
            html.contains(
                "<p class=\"meta\">Parcels in transit, where they were last scanned.</p>"
            ),
            "{html}"
        );
    }

    #[test]
    fn map_keeps_places_of_the_same_name_in_different_countries_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let parcels = tmp.path().join("parcels");
        std::fs::create_dir(&parcels).unwrap();
        for (tracking, country) in [("A1", "GB"), ("A2", "US")] {
            write_parcel(
                &parcels,
                tracking,
                json!({
                    "trackingNumber": tracking,
                    "deliveryStatus": "OnItsWay",
                    "description": tracking,
                    "receivedAt": "2026-08-29T09:00:00Z",
                    "history": [{"deliveryStatus": "OnItsWay", "location": "Cambridge",
                                 "addressCountry": country}]
                }),
            );
        }
        let state = map_state(
            tmp.path(),
            json!({
                "gb|Cambridge": {"lat": 52.2, "lon": 0.12},
                "us|Cambridge": {"lat": 42.37, "lon": -71.11}
            }),
        );

        let mut rows: Vec<Parcel> = state.store.load_all().unwrap();
        rows.sort_by(|a, b| a.tracking_number.as_str().cmp(b.tracking_number.as_str()));
        let (current, _) = partition(rows, 90, 365, Utc::now());
        let html = render_map(&state, state.geocoder.as_deref().unwrap(), &current);

        assert!(
            html.contains(
                "id=\"map-data\">[\
                 {\"lat\":52.2,\"lon\":0.12,\"location\":\"Cambridge\",\"approximate\":false,\"parcels\":[\
                 {\"label\":\"A1\",\"url\":\"/ds/parcel/A1\"}]},\
                 {\"lat\":42.37,\"lon\":-71.11,\"location\":\"Cambridge\",\"approximate\":false,\"parcels\":[\
                 {\"label\":\"A2\",\"url\":\"/ds/parcel/A2\"}]}]</script>"
            ),
            "{html}"
        );
    }

    #[test]
    fn map_marks_delivery_area_placements_as_approximate() {
        let tmp = tempfile::tempdir().unwrap();
        let parcels = tmp.path().join("parcels");
        std::fs::create_dir(&parcels).unwrap();
        write_parcel(
            &parcels,
            "A1",
            json!({
                "trackingNumber": "A1",
                "deliveryStatus": "OutForDelivery",
                "description": "Book",
                "deliveryPostalCode": "EC1A 1BB",
                "receivedAt": "2026-08-29T09:00:00Z",
                "history": [{"deliveryStatus": "OutForDelivery"}]
            }),
        );
        let cache_path = tmp.path().join("geocode.json");
        std::fs::write(
            &cache_path,
            r#"{"postcode|EC1A": {"lat": 51.54, "lon": -0.2}}"#,
        )
        .unwrap();
        let geocoder = Geocoder::new(&url::Url::parse("http://127.0.0.1:9/").unwrap(), cache_path)
            .unwrap()
            .with_delivery_areas(None);
        let state = AppState {
            base_path: "/ds".into(),
            geocoder: Some(Arc::new(geocoder)),
            ..test_state(&parcels)
        };

        let rows: Vec<Parcel> = state.store.load_all().unwrap();
        let (current, _) = partition(rows, 90, 365, Utc::now());
        let html = render_map(&state, state.geocoder.as_deref().unwrap(), &current);

        assert!(
            html.contains(
                "id=\"map-data\">[\
                 {\"lat\":51.54,\"lon\":-0.2,\"location\":\"EC1A\",\"approximate\":true,\
                 \"parcels\":[{\"label\":\"Book\",\"url\":\"/ds/parcel/A1\"}]}]</script>"
            ),
            "{html}"
        );
        assert!(!html.contains("Not on the map"), "{html}");
        assert!(
            html.contains(
                "<p class=\"meta\">Parcels in transit, where they were last scanned. \
                 Dashed circles are parcels out for delivery placed by their delivery \
                 postcode district, not where they are.</p>"
            ),
            "{html}"
        );
    }

    #[tokio::test]
    async fn map_page_rereads_the_cache_and_is_linked_from_the_index() {
        let tmp = tempfile::tempdir().unwrap();
        let parcels = tmp.path().join("parcels");
        std::fs::create_dir(&parcels).unwrap();
        write_parcel(
            &parcels,
            "A1",
            json!({
                "trackingNumber": "A1",
                "deliveryStatus": "OnItsWay",
                "receivedAt": "2026-08-29T09:00:00Z",
                "history": [{"deliveryStatus": "OnItsWay", "location": "Bonn"}]
            }),
        );
        let state = map_state(tmp.path(), json!({}));
        std::fs::write(
            tmp.path().join("geocode.json"),
            r#"{"Bonn": {"lat": 50.7, "lon": 7.1}}"#,
        )
        .unwrap();

        let app = router(state);
        let response = app
            .clone()
            .oneshot(Request::builder().uri("/map").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("\"location\":\"Bonn\""), "{body}");

        let response = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(
            body.contains("<a class=\"action\" href=\"/ds/map\">Map</a>"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn map_page_explains_how_to_turn_it_on_when_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let (status, body) = get(tmp.path(), "/map").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("The map is disabled."), "{body}");
        let (_, index) = get(tmp.path(), "/").await;
        assert!(!index.contains("/map"), "{index}");
    }

    #[tokio::test]
    async fn detail_renders_pickup_section_when_the_latest_event_has_pickup_info() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("3SXYZ.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "3SXYZ",
                "deliveryStatus": "OutForDelivery",
                "provider": {"@id": "postnl", "name": "PostNL"},
                "history": [{
                    "seen_at": "2026-08-04T09:15:00Z",
                    "deliveryStatus": "OutForDelivery",
                    "@type": "DeliveryEvent",
                    "location": "Bruna Amsterdam CS",
                    "accessCode": "O3SXYZ",
                    "availableThrough": "2026-08-11T22:00:00Z",
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let (status, body) = get(tmp.path(), "/parcel/3SXYZ").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<h2>Pickup</h2>"), "{body}");
        assert!(body.contains("Bruna Amsterdam CS"), "{body}");
        assert!(body.contains("O3SXYZ"), "{body}");
        assert!(body.contains("Collect by"), "{body}");
    }

    #[tokio::test]
    async fn detail_omits_pickup_section_when_the_latest_event_has_no_pickup_info() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("TQ123GB.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "TQ123GB",
                "deliveryStatus": "OnItsWay",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "history": [{"seen_at": "2026-08-01T09:00:00Z", "deliveryStatus": "OnItsWay"}]
            }))
            .unwrap(),
        )
        .unwrap();
        let (_, body) = get(tmp.path(), "/parcel/TQ123GB").await;
        assert!(!body.contains("<h2>Pickup</h2>"), "{body}");
    }

    #[tokio::test]
    async fn detail_links_the_tracking_number_to_the_carrier() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("A1B2.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "A1B2",
                "trackingUrl": "https://example.org/track?n=A1B2"
            }))
            .unwrap(),
        )
        .unwrap();
        let (_, body) = get(tmp.path(), "/parcel/A1B2").await;
        assert!(
            body.contains(
                "<dt>Tracking number</dt><dd><a href=\"https://example.org/track?n=A1B2\" \
                 rel=\"noopener noreferrer\">A1B2</a></dd>"
            ),
            "{body}"
        );
        assert!(!body.contains("<dt>Track</dt>"), "{body}");
    }

    #[tokio::test]
    async fn detail_renders_item_section_when_itemshipped_is_present() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("A1B2.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "A1B2",
                "deliveryStatus": "OnItsWay",
                "itemShipped": {
                    "@type": "Product",
                    "name": "Nikon Z6 III",
                    "image": "https://example.org/z6.jpg",
                    "url": "https://example.org/z6"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let (_, body) = get(tmp.path(), "/parcel/A1B2").await;
        assert!(body.contains("<h2>Contents</h2>"), "{body}");
        assert!(
            body.contains(
                "<li><img src=\"https://example.org/z6.jpg\" alt=\"\">\
                 <a href=\"https://example.org/z6\" rel=\"noopener noreferrer\">\
                 Nikon Z6 III</a></li>"
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn detail_lists_every_item_when_itemshipped_is_an_array() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("A1B2.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "A1B2",
                "merchant": {"@type": "Organization", "name": "The White Company"},
                "itemShipped": [
                    {"@type": "Product", "name": "Towel"},
                    {"@type": "Product", "name": "Candle"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let (_, body) = get(tmp.path(), "/parcel/A1B2").await;
        assert!(
            body.contains("<ul class=\"items\">\n<li>Towel</li>\n<li>Candle</li>\n</ul>"),
            "{body}"
        );
        assert!(body.contains("<dd>The White Company</dd>"), "{body}");
    }

    #[tokio::test]
    async fn detail_omits_contents_without_items() {
        let tmp = populated_dir();
        let (_, body) = get(tmp.path(), "/parcel/TQ123GB").await;
        assert!(!body.contains("<h2>Contents</h2>"), "{body}");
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

    fn put_request(uri: &str, body: serde_json::Value) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    #[tokio::test]
    async fn api_put_creates_a_new_parcel() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(put_request(
                "/api/parcel/NEW1",
                json!({"trackingNumber": "NEW1", "deliveryStatus": "OnItsWay"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("NEW1.json")).unwrap()).unwrap();
        assert_eq!(on_disk["trackingNumber"], "NEW1");
        assert_eq!(on_disk["deliveryStatus"], "OnItsWay");
    }

    #[tokio::test]
    async fn api_put_replaces_an_existing_parcel() {
        let tmp = populated_dir();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(put_request(
                "/api/parcel/TQ123GB",
                json!({"trackingNumber": "TQ123GB", "deliveryStatus": "Delivered"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("TQ123GB.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk["deliveryStatus"], "Delivered");
        // The previous fields are gone: this is a replace, not a merge.
        assert!(on_disk.get("provider").is_none());
    }

    fn create_only_put_request(uri: &str, if_none_match: &str) -> Request<Body> {
        let mut request = put_request(uri, json!({"deliveryStatus": "OnItsWay"}));
        request
            .headers_mut()
            .insert("if-none-match", if_none_match.parse().unwrap());
        request
    }

    #[tokio::test]
    async fn api_put_with_if_none_match_creates_a_new_parcel() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(create_only_put_request("/api/parcel/NEW1", "*"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("NEW1.json")).unwrap()).unwrap();
        assert_eq!(
            on_disk,
            json!({"trackingNumber": "NEW1", "deliveryStatus": "OnItsWay"})
        );
    }

    #[tokio::test]
    async fn api_put_with_if_none_match_refuses_to_replace_a_parcel() {
        let tmp = populated_dir();
        let before = std::fs::read(tmp.path().join("TQ123GB.json")).unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(create_only_put_request("/api/parcel/TQ123GB", "*"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(parsed, json!({"error": "parcel already exists"}));
        assert_eq!(
            std::fs::read(tmp.path().join("TQ123GB.json")).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn api_put_rejects_an_if_none_match_it_cannot_evaluate() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(create_only_put_request("/api/parcel/NEW1", "\"abc\""))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!tmp.path().join("NEW1.json").exists());
    }

    #[tokio::test]
    async fn api_put_fills_in_a_missing_tracking_number() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(put_request(
                "/api/parcel/AUTO1",
                json!({"deliveryStatus": "OnItsWay"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(parsed["trackingNumber"], "AUTO1");
    }

    #[tokio::test]
    async fn api_put_rejects_a_mismatched_tracking_number() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(put_request(
                "/api/parcel/URL1",
                json!({"trackingNumber": "OTHER"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!tmp.path().join("URL1.json").exists());
        assert!(!tmp.path().join("OTHER.json").exists());
    }

    #[tokio::test]
    async fn api_put_rejects_a_non_object_body() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(put_request("/api/parcel/X1", json!([1, 2, 3])))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn api_put_rejects_an_invalid_tracking_number() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(put_request(
                "/api/parcel/bad.name",
                json!({"trackingNumber": "bad.name"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn api_delete_removes_a_parcel() {
        let tmp = populated_dir();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/parcel/TQ123GB")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(!tmp.path().join("TQ123GB.json").exists());
    }

    #[tokio::test]
    async fn api_delete_missing_is_404() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/parcel/NOSUCH")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    fn form_request(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn add_form_renders_with_carrier_dropdown() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(Request::builder().uri("/add").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("name=\"tracking_number\""), "{body}");
        assert!(body.contains("name=\"carrier\""), "{body}");
        assert!(body.contains("Royal Mail"), "{body}");
        // Tracking URL is derived, not entered.
        assert!(!body.contains("name=\"tracking_url\""), "{body}");
    }

    #[tokio::test]
    async fn index_links_to_the_add_form() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("href=\"/add\""), "{body}");
    }

    #[tokio::test]
    async fn add_submit_creates_a_parcel_and_redirects() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request(
                "/add",
                "tracking_number=MAN1&carrier=royal-mail&description=Book",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION].to_str().unwrap(),
            "/parcel/MAN1"
        );
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("MAN1.json")).unwrap()).unwrap();
        assert_eq!(on_disk["trackingNumber"], "MAN1");
        assert_eq!(on_disk["description"], "Book");
        assert_eq!(on_disk["provider"]["@id"], "royal-mail");
        assert_eq!(on_disk["provider"]["name"], "Royal Mail");
        // Default status when the field is empty.
        assert_eq!(on_disk["deliveryStatus"], "OnItsWay");
        let history = on_disk["history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["source"], "manual");
    }

    #[tokio::test]
    async fn add_submit_with_only_a_tracking_number_works() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request("/add", "tracking_number=BARE1"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("BARE1.json")).unwrap()).unwrap();
        assert_eq!(on_disk["trackingNumber"], "BARE1");
        // No carrier or description entered, so nothing to write.
        assert!(on_disk.get("provider").is_none(), "{on_disk}");
        assert!(on_disk.get("description").is_none(), "{on_disk}");
    }

    #[tokio::test]
    async fn add_submit_chosen_status_wins_over_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request(
                "/add",
                "tracking_number=DEL1&delivery_status=Delivered",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("DEL1.json")).unwrap()).unwrap();
        assert_eq!(on_disk["deliveryStatus"], "Delivered");
    }

    #[tokio::test]
    async fn add_form_prefills_the_postcode_from_the_config() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.default_postcode = Some("CB1 2AB".into());
        let response = router(state)
            .oneshot(Request::builder().uri("/add").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(
            body.contains("name=\"postcode\" value=\"CB1 2AB\""),
            "{body}"
        );
    }

    #[tokio::test]
    async fn add_form_leaves_the_postcode_blank_when_no_default_is_configured() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(Request::builder().uri("/add").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("name=\"postcode\" value=\"\""), "{body}");
    }

    #[tokio::test]
    async fn add_submit_stores_the_postcode_when_given() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request("/add", "tracking_number=PC1&postcode=CB1+2AB"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("PC1.json")).unwrap()).unwrap();
        assert_eq!(on_disk["deliveryPostalCode"], "CB1 2AB");
    }

    #[tokio::test]
    async fn add_submit_omits_the_postcode_when_blank() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request("/add", "tracking_number=PC2&postcode="))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("PC2.json")).unwrap()).unwrap();
        assert!(on_disk.get("deliveryPostalCode").is_none(), "{on_disk}");
    }

    #[tokio::test]
    async fn add_form_after_a_validation_error_keeps_a_typed_postcode() {
        // If the user clears the prefilled default and submits an
        // invalid tracking number, the re-rendered form must not
        // silently re-inject the config default over their edit.
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.default_postcode = Some("CB1 2AB".into());
        let response = router(state)
            .oneshot(form_request("/add", "tracking_number=&postcode="))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_string(response).await;
        assert!(body.contains("name=\"postcode\" value=\"\""), "{body}");
    }

    #[tokio::test]
    async fn add_submit_rejects_a_missing_tracking_number() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request("/add", "tracking_number=&description=X"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_string(response).await;
        assert!(body.contains("Tracking number is required"), "{body}");
        // The description they typed is preserved in the re-rendered form.
        assert!(body.contains("value=\"X\""), "{body}");
    }

    #[tokio::test]
    async fn add_submit_rejects_an_invalid_tracking_number() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request("/add", "tracking_number=bad.name"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!tmp.path().join("bad.name.json").exists());
    }

    #[tokio::test]
    async fn add_submit_refuses_to_overwrite_an_existing_parcel() {
        let tmp = populated_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(form_request("/add", "tracking_number=TQ123GB"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        // The original record is untouched.
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("TQ123GB.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk["description"], "Paperback");
    }

    #[tokio::test]
    async fn add_submit_redirect_honours_base_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.base_path = "/doorstep".into();
        let response = router(state)
            .oneshot(form_request("/add", "tracking_number=BP1"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION].to_str().unwrap(),
            "/doorstep/parcel/BP1"
        );
    }

    #[test]
    fn interval_wording() {
        use std::time::Duration;
        assert_eq!(every(Duration::from_secs(3600)), "Every hour");
        assert_eq!(every(Duration::from_secs(7200)), "Every 2 hours");
        assert_eq!(every(Duration::from_secs(60)), "Every minute");
        assert_eq!(every(Duration::from_secs(900)), "Every 15 minutes");
        assert_eq!(every(Duration::from_secs(30)), "Every 30 seconds");
        assert_eq!(every(Duration::from_secs(1)), "Every second");
    }

    #[tokio::test]
    async fn detail_shows_how_a_polled_carrier_is_reached() {
        let tmp = populated_dir();
        let response = router(state_with_carrier(tmp.path(), "royal-mail", None))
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
        // The interval and the route both stay on the page; the
        // styling makes them small, not absent.
        assert!(
            body.contains("Polled every hour direct from the Royal Mail API."),
            "{body}"
        );
        assert!(body.contains("Refresh from carrier"), "{body}");
    }

    #[tokio::test]
    async fn detail_explains_an_unpolled_carrier_instead_of_hiding_refresh() {
        // The point of the panel: Evri has no API, and the page has to
        // say so rather than just omitting the button.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("H04QIA0087232593.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "H04QIA0087232593",
                "deliveryStatus": "OnItsWay",
                "provider": {"@id": "evri", "name": "Evri"},
                "receivedAt": "2026-08-29T09:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/parcel/H04QIA0087232593")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(
            body.contains("Not polled: no public tracking API"),
            "{body}"
        );
        assert!(body.contains("behind bot protection"), "{body}");
        assert!(body.contains("Status from email only"), "{body}");
        assert!(!body.contains("Refresh from carrier"), "{body}");
    }

    #[tokio::test]
    async fn detail_distinguishes_missing_credentials_from_no_api() {
        // Royal Mail has an API but no credentials in this state, so
        // the page points at settings rather than saying "no API".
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
        assert!(
            body.contains("Not polled: no Royal Mail credentials configured."),
            "{body}"
        );
        assert!(body.contains("developer.royalmail.net"), "{body}");
        assert!(!body.contains("Refresh from carrier"), "{body}");
    }

    #[tokio::test]
    async fn detail_covers_an_unpolled_carrier_via_an_aggregator() {
        // Evri has no native API, but with an aggregator registered
        // the page says "polled via 17track" and offers a refresh.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("H04QIA0087232593.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "H04QIA0087232593",
                "deliveryStatus": "OnItsWay",
                "provider": {"@id": "evri", "name": "Evri"},
                "receivedAt": "2026-08-29T09:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        let state = state_with_aggregator(tmp.path(), "17track");
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/parcel/H04QIA0087232593")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("Polled every hour via 17track"), "{body}");
        assert!(body.contains("Refresh from carrier"), "{body}");
    }

    /// Build an AppState whose registry has no native carrier but one
    /// aggregator covering everything. Used to test the "aggregator
    /// steps in" branches of the detail panel.
    fn state_with_aggregator(dir: &std::path::Path, aggregator_id: &'static str) -> AppState {
        use crate::carriers::{Aggregator, AggregatorOutcome, AggregatorQuery, CoveredCarriers};

        struct StubAgg(&'static str);
        #[async_trait::async_trait]
        impl Aggregator for StubAgg {
            fn id(&self) -> &str {
                self.0
            }
            fn batch_size(&self) -> usize {
                10
            }
            async fn fetch_many<'a>(
                &self,
                _: &[AggregatorQuery<'a>],
            ) -> anyhow::Result<std::collections::HashMap<String, AggregatorOutcome>> {
                Ok(std::collections::HashMap::new())
            }
        }

        let mut registry = Registry::new();
        registry.insert_aggregator(Box::new(StubAgg(aggregator_id)), CoveredCarriers::All);
        AppState {
            store: Arc::new(Store::new(dir.to_path_buf())),
            carriers: crate::carriers::shared(registry),
            notifier: None,
            base_path: String::new(),
            retain_days: 90,
            stale_after_days: 365,
            default_postcode: None,
            receipts_dir: None,
            poll_interval: std::time::Duration::from_secs(3600),
            config: None,
            call_stats: crate::call_stats::CallStats::new(),
            geocoder: None,
            timezone: chrono_tz::Tz::UTC,
        }
    }

    #[tokio::test]
    async fn detail_names_an_unrecognised_carrier() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("MP1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "MP1",
                "deliveryStatus": "OnItsWay",
                "provider": {"@id": "moon-post", "name": "Moon Post"},
                "receivedAt": "2026-08-29T09:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/parcel/MP1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(
            body.contains("not a carrier doorstep knows about"),
            "{body}"
        );
    }

    fn carriers_dir() -> tempfile::TempDir {
        let tmp = populated_dir();
        // `hermes` is Evri's old id and should be counted as Evri.
        for (tracking, carrier) in [("EV1", "hermes"), ("EV2", "evri"), ("MP1", "moon-post")] {
            std::fs::write(
                tmp.path().join(format!("{tracking}.json")),
                serde_json::to_vec(&json!({
                    "trackingNumber": tracking,
                    "deliveryStatus": "OnItsWay",
                    "provider": {"@id": carrier},
                    "receivedAt": "2026-08-29T09:00:00Z"
                }))
                .unwrap(),
            )
            .unwrap();
        }
        tmp
    }

    #[test]
    fn carrier_summaries_follow_the_table_with_live_state_and_counts() {
        let tmp = carriers_dir();
        let state = state_with_carrier(tmp.path(), "royal-mail", None);
        let parcels = state.store.load_all().unwrap();
        let summaries = carrier_summaries(&state, &state.carriers.load(), &parcels);
        assert_eq!(
            summaries.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            CARRIERS.iter().map(|c| c.id).collect::<Vec<_>>(),
        );
        let find = |id: &str| summaries.iter().find(|s| s.id == id).unwrap();
        assert_eq!(
            find("royal-mail"),
            &CarrierSummary {
                id: "royal-mail".into(),
                label: "Royal Mail".into(),
                method: CarrierMethod::DirectApi,
                credentials_url: Some("https://developer.royalmail.net/".into()),
                polling: Polling::Api {
                    carrier: "Royal Mail".into(),
                    interval_secs: 3600,
                    aggregator: None,
                },
                parcels: 1,
            }
        );
        assert_eq!(
            find("dhl").polling,
            Polling::NoCredentials {
                carrier: "DHL".into(),
                credentials_url: "https://developer.dhl.com/api-catalog".into(),
            }
        );
        assert_eq!(find("dhl").parcels, 0);
        let evri = find("evri");
        assert_eq!(evri.method, CarrierMethod::NotPolled);
        assert_eq!(evri.credentials_url, None);
        assert_eq!(evri.parcels, 2);
        // The stub registry has no DPD client, even though the real one
        // always registers it.
        assert_eq!(
            find("dpd").polling,
            Polling::ClientFailed {
                carrier: "DPD".into()
            }
        );
    }

    #[tokio::test]
    async fn carriers_page_lists_every_carrier() {
        let tmp = carriers_dir();
        let mut state = state_with_aggregator(tmp.path(), "17track");
        state.base_path = "/doorstep".into();
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/carriers")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert_eq!(body.matches("<tr><td>").count(), CARRIERS.len(), "{body}");
        assert!(
            body.contains(
                "<tr><td>Evri</td><td class=\"mono\">evri</td><td>Not polled</td>\
                 <td class=\"polling\">Polled every hour via 17track: no native Evri API \
                 (no public tracking API, and the consumer site is behind bot protection).\
                 </td><td>2</td></tr>"
            ),
            "{body}"
        );
        assert!(
            body.contains(
                "<tr><td>DHL</td><td class=\"mono\">dhl</td><td>Carrier API</td>\
                 <td class=\"polling\">Polled every hour via 17track as a fallback. \
                 <a href=\"/doorstep/settings\">Add DHL credentials</a>"
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn api_carriers_returns_every_carrier() {
        let tmp = carriers_dir();
        let (status, body) = get(tmp.path(), "/api/carriers").await;
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_str(&body).unwrap();
        let carriers = body.as_array().unwrap();
        assert_eq!(carriers.len(), CARRIERS.len());
        assert_eq!(
            carriers[0],
            json!({
                "id": "royal-mail",
                "label": "Royal Mail",
                "method": "direct_api",
                "credentials_url": "https://developer.royalmail.net/",
                "polling": {
                    "state": "no_credentials",
                    "carrier": "Royal Mail",
                    "credentials_url": "https://developer.royalmail.net/",
                },
                "parcels": 1,
            })
        );
    }

    #[tokio::test]
    async fn index_links_to_the_carriers_page() {
        let tmp = populated_dir();
        let (_, body) = get(tmp.path(), "/").await;
        assert!(body.contains("href=\"/carriers\">Carriers</a>"), "{body}");
    }

    /// A carrier that returns a canned answer, for the refresh tests.
    struct StubCarrier {
        id: &'static str,
        update: Option<crate::parcel::StatusUpdate>,
    }

    #[async_trait::async_trait]
    impl crate::carriers::Carrier for StubCarrier {
        fn id(&self) -> &str {
            self.id
        }
        async fn track(
            &self,
            _tracking_number: &str,
        ) -> anyhow::Result<Option<crate::parcel::StatusUpdate>> {
            Ok(self.update.clone())
        }
    }

    fn state_with_carrier(
        dir: &std::path::Path,
        id: &'static str,
        update: Option<crate::parcel::StatusUpdate>,
    ) -> AppState {
        let mut registry = Registry::new();
        registry.insert(Box::new(StubCarrier { id, update }));
        AppState {
            store: Arc::new(Store::new(dir.to_path_buf())),
            carriers: crate::carriers::shared(registry),
            notifier: None,
            base_path: String::new(),
            retain_days: 90,
            stale_after_days: 365,
            default_postcode: None,
            receipts_dir: None,
            poll_interval: std::time::Duration::from_secs(3600),
            config: None,
            call_stats: crate::call_stats::CallStats::new(),
            geocoder: None,
            timezone: chrono_tz::Tz::UTC,
        }
    }

    #[tokio::test]
    async fn api_refresh_writes_a_new_status_and_returns_the_updated_record() {
        let tmp = populated_dir();
        let update = crate::parcel::StatusUpdate {
            status: crate::parcel::DeliveryStatus::Delivered,
            description: Some("Delivered".into()),
            location: Some("Doorstep".into()),
            country: None,
            expected_arrival: None,
            delivered_at: None,
            source: "royal-mail".into(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time: None,
        };
        let app = router(state_with_carrier(tmp.path(), "royal-mail", Some(update)));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/parcel/TQ123GB/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(body["outcome"], "updated");
        assert_eq!(body["parcel"]["deliveryStatus"], "Delivered");
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("TQ123GB.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk["deliveryStatus"], "Delivered");
    }

    #[tokio::test]
    async fn api_refresh_reports_unchanged_when_the_carrier_repeats_itself() {
        let tmp = populated_dir();
        let update = crate::parcel::StatusUpdate {
            status: crate::parcel::DeliveryStatus::OutForDelivery,
            description: None,
            location: None,
            country: None,
            expected_arrival: None,
            delivered_at: None,
            source: "royal-mail".into(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time: None,
        };
        let app = router(state_with_carrier(tmp.path(), "royal-mail", Some(update)));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/parcel/TQ123GB/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(body["outcome"], "unchanged");
    }

    #[tokio::test]
    async fn api_refresh_reports_when_no_carrier_client_is_configured() {
        let tmp = populated_dir();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/parcel/TQ123GB/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(body["outcome"], "carrier_not_configured");
    }

    #[tokio::test]
    async fn api_refresh_missing_parcel_is_404() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/parcel/NOSUCH/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn api_refresh_rejects_an_invalid_tracking_number() {
        let tmp = tempfile::tempdir().unwrap();
        let app = router(test_state(tmp.path()));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/parcel/bad.name/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn refresh_form_redirects_back_to_the_detail_page() {
        let tmp = populated_dir();
        let update = crate::parcel::StatusUpdate {
            status: crate::parcel::DeliveryStatus::Delivered,
            description: Some("Delivered".into()),
            location: None,
            country: None,
            expected_arrival: None,
            delivered_at: None,
            source: "royal-mail".into(),
            pickup_code: None,
            pickup_available_from: None,
            pickup_available_through: None,
            event_time: None,
        };
        let app = router(state_with_carrier(tmp.path(), "royal-mail", Some(update)));
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/parcel/TQ123GB/refresh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION].to_str().unwrap(),
            "/parcel/TQ123GB"
        );
    }

    #[tokio::test]
    async fn refresh_button_appears_only_for_active_supported_parcels() {
        let tmp = populated_dir();
        // Add a delivered parcel and one with an unsupported carrier.
        std::fs::write(
            tmp.path().join("DONE.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "DONE",
                "deliveryStatus": "Delivered",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "actualDeliveryTime": "2026-08-28T10:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("EVRI1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "EVRI1",
                "deliveryStatus": "OnItsWay",
                "provider": {"@id": "evri", "name": "Evri"}
            }))
            .unwrap(),
        )
        .unwrap();
        let app = router(state_with_carrier(tmp.path(), "royal-mail", None));

        // Active + supported: shows the button.
        let body = body_string(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/parcel/TQ123GB")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(body.contains("Refresh from carrier"), "{body}");

        // Delivered: no button.
        let body = body_string(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/parcel/DONE")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert!(!body.contains("Refresh from carrier"), "{body}");

        // Unsupported/unconfigured carrier: no button.
        let body = body_string(
            app.oneshot(
                Request::builder()
                    .uri("/parcel/EVRI1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(!body.contains("Refresh from carrier"), "{body}");
    }

    #[tokio::test]
    async fn base_path_prefixes_generated_links() {
        let tmp = populated_dir();
        let mut state = test_state(tmp.path());
        state.base_path = "/doorstep".into();
        let response = router(state)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("href=\"/doorstep/parcel/TQ123GB\""), "{body}");
    }

    #[test]
    fn listen_specs_parse() {
        assert_eq!(
            Listen::parse("127.0.0.1:8080").unwrap(),
            Listen::Tcp("127.0.0.1:8080".parse().unwrap())
        );
        assert_eq!(
            Listen::parse("unix:/run/doorstep.sock").unwrap(),
            Listen::Unix(PathBuf::from("/run/doorstep.sock"))
        );
        assert!(Listen::parse("unix:").is_err());
        assert!(Listen::parse("not-an-address").is_err());
    }

    /// The whole point of the unix listener: a request written to the
    /// socket comes back as a real response.
    #[tokio::test]
    async fn a_request_over_the_unix_socket_is_served() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = populated_dir();
        let sock = tmp.path().join("web.sock");
        let app = router(test_state(tmp.path()));

        let path = sock.clone();
        let server = tokio::spawn(async move { serve_unix(&path, app, 0o600).await });

        // The listener binds inside the task, so wait for it to appear.
        for _ in 0..100 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        stream
            .write_all(b"GET /api/parcels HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();

        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(response.contains("TQ123GB"), "{response}");

        server.abort();
    }

    /// The socket is created 0777 masked by the umask, so a tightened
    /// mode relies on the umask being narrowed across the bind rather
    /// than on the chmod that follows.
    #[tokio::test]
    async fn a_tightened_socket_is_not_accessible_to_others() {
        let tmp = populated_dir();
        let sock = tmp.path().join("web.sock");
        let app = router(test_state(tmp.path()));

        let path = sock.clone();
        let server = tokio::spawn(async move { serve_unix(&path, app, 0o600).await });
        for _ in 0..100 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        server.abort();
    }

    /// The socket is staged in a temporary directory before being
    /// moved into place; that directory must not outlive the move.
    #[tokio::test]
    async fn staging_leaves_nothing_behind() {
        let tmp = populated_dir();
        let sock = tmp.path().join("web.sock");
        let app = router(test_state(tmp.path()));

        let path = sock.clone();
        let server = tokio::spawn(async move { serve_unix(&path, app, 0o600).await });
        for _ in 0..100 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(sock.exists(), "socket never appeared");

        let strays: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(strays.is_empty(), "staging dir left behind: {strays:?}");

        server.abort();
    }

    #[tokio::test]
    async fn a_stale_socket_is_replaced() {
        let tmp = populated_dir();
        let sock = tmp.path().join("web.sock");

        // Bind and drop, leaving the socket file behind as an unclean
        // exit would.
        let stale = tokio::net::UnixListener::bind(&sock).unwrap();
        drop(stale);
        assert!(sock.exists());

        let app = router(test_state(tmp.path()));
        let path = sock.clone();
        let server = tokio::spawn(async move { serve_unix(&path, app, 0o600).await });

        for _ in 0..100 {
            if tokio::net::UnixStream::connect(&sock).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            tokio::net::UnixStream::connect(&sock).await.is_ok(),
            "server did not take over the stale socket path"
        );

        server.abort();
    }

    /// A regular file at the socket path is a misconfiguration, not a
    /// stale socket, so it must not be unlinked.
    #[tokio::test]
    async fn a_regular_file_at_the_socket_path_is_not_removed() {
        let tmp = populated_dir();
        let occupied = tmp.path().join("not-a-socket");
        fs::write(&occupied, b"important").unwrap();

        let app = router(test_state(tmp.path()));
        // Bounded: were the check to regress, serve_unix would bind and
        // accept forever, and an unbounded await would hang the suite
        // instead of failing it.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            serve_unix(&occupied, app, 0o600),
        )
        .await
        .expect("serve_unix should reject the path, not start serving");

        let err = result.unwrap_err();
        assert!(err.to_string().contains("is not a socket"), "{err}");
        assert_eq!(fs::read(&occupied).unwrap(), b"important");
    }

    /// A directory with a small mix of parcels so filter tests have
    /// something to sift through: two in transit with different
    /// carriers, plus one delivered.
    fn mixed_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let recent = (Utc::now() - Duration::days(3)).to_rfc3339();
        let delivered = (Utc::now() - Duration::days(4)).to_rfc3339();
        std::fs::write(
            tmp.path().join("TQ123GB.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "TQ123GB",
                "deliveryStatus": "OutForDelivery",
                "description": "Paperback",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "receivedAt": recent
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("DHL9999.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "DHL9999",
                "deliveryStatus": "OnItsWay",
                "description": "Kitchen knife",
                "provider": {"@id": "dhl", "name": "DHL"},
                "receivedAt": recent
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("AMZ1234.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "AMZ1234",
                "deliveryStatus": "Delivered",
                "description": "USB cable",
                "provider": {"@id": "amazon-uk", "name": "Amazon"},
                "actualDeliveryTime": delivered,
                "receivedAt": delivered
            }))
            .unwrap(),
        )
        .unwrap();
        tmp
    }

    #[tokio::test]
    async fn index_search_by_description_narrows_results() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/?q=knife")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("DHL9999"), "{body}");
        assert!(!body.contains("TQ123GB"), "{body}");
        assert!(!body.contains("AMZ1234"), "{body}");
    }

    #[tokio::test]
    async fn index_search_matches_tracking_number() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/?q=tq123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("TQ123GB"), "{body}");
        assert!(!body.contains("DHL9999"), "{body}");
    }

    #[tokio::test]
    async fn index_search_matches_carrier_label() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/?q=royal")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("TQ123GB"), "{body}");
        assert!(!body.contains("DHL9999"), "{body}");
    }

    #[test]
    fn list_title_prefers_the_description() {
        let p = parcel(json!({
            "trackingNumber": "TQ1",
            "description": "Paperback",
            "itemShipped": {"name": "Book"}
        }));
        assert_eq!(list_title(&p), ("Paperback".to_string(), None));
    }

    #[test]
    fn list_title_falls_back_to_the_item_then_a_placeholder() {
        let p = parcel(json!({"trackingNumber": "TQ1", "itemShipped": {"name": "Book"}}));
        assert_eq!(list_title(&p), ("Book".to_string(), None));
        let p = parcel(json!({"trackingNumber": "TQ1"}));
        assert_eq!(list_title(&p), ("Parcel".to_string(), None));
    }

    #[test]
    fn list_title_counts_further_items() {
        let p = parcel(json!({
            "trackingNumber": "TQ1",
            "itemShipped": [{"name": "Book"}, {"name": "Pen"}, {"name": "Ink"}]
        }));
        assert_eq!(
            list_title(&p),
            (
                "Book and 2 more".to_string(),
                Some("Book; Pen; Ink".to_string())
            )
        );
    }

    #[test]
    fn list_title_shortens_long_item_names() {
        let name = "Amazon Basics Men's Short-Sleeve Crewneck T-Shirt, Pack of 2, \
                    Black, Large";
        let p = parcel(json!({"trackingNumber": "TQ1", "itemShipped": {"name": name}}));
        assert_eq!(
            list_title(&p),
            (
                "Amazon Basics Men's Short-Sleeve Crewneck T-Shirt, Pack of\u{2026}".to_string(),
                Some(name.to_string())
            )
        );
    }

    #[test]
    fn truncate_leaves_short_text_alone() {
        assert_eq!(truncate("abc", 3), "abc");
    }

    #[test]
    fn truncate_cuts_mid_word_without_a_nearby_space() {
        assert_eq!(truncate("a bcdefghij", 6), "a bcde\u{2026}");
        assert_eq!(
            truncate("\u{e9}\u{e9}\u{e9}\u{e9}", 2),
            "\u{e9}\u{e9}\u{2026}"
        );
    }

    #[test]
    fn truncate_drops_trailing_punctuation_at_a_word_boundary() {
        assert_eq!(truncate("Socks, pack of 3", 8), "Socks\u{2026}");
    }

    fn items_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("AMZ1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "AMZ1",
                "deliveryStatus": "OnItsWay",
                "merchant": "Amazon",
                "itemShipped": [{"name": "Kettle"}, {"name": "Toaster"}],
                "receivedAt": "2026-08-29T09:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("PIM1.json"),
            serde_json::to_vec(&json!({
                "trackingNumber": "PIM1",
                "deliveryStatus": "OnItsWay",
                "merchant": {"@type": "Organization", "name": "Pimoroni"},
                "receivedAt": "2026-08-28T09:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        tmp
    }

    #[tokio::test]
    async fn index_shows_contents_and_sender() {
        let tmp = items_dir();
        let (_, body) = get(tmp.path(), "/").await;
        assert!(
            body.contains(
                "<a href=\"/parcel/AMZ1\" title=\"Kettle; Toaster\">Kettle and 1 more</a>\
                 <span class=\"sender\">Amazon</span>"
            ),
            "{body}"
        );
        assert!(
            body.contains(
                "<a href=\"/parcel/PIM1\">Parcel</a><span class=\"sender\">Pimoroni</span>"
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn index_search_matches_item_names() {
        let tmp = items_dir();
        let (_, body) = get(tmp.path(), "/?q=toaster").await;
        assert!(body.contains("AMZ1"), "{body}");
        assert!(!body.contains("PIM1"), "{body}");
    }

    #[tokio::test]
    async fn index_search_matches_merchant() {
        let tmp = items_dir();
        let (_, body) = get(tmp.path(), "/?q=pimoroni").await;
        assert!(body.contains("PIM1"), "{body}");
        assert!(!body.contains("AMZ1"), "{body}");
    }

    #[test]
    fn row_search_haystack_includes_items_and_merchant() {
        let p = parcel(json!({
            "trackingNumber": "TQ1",
            "orderNumber": "ORD-7",
            "merchant": "Acme",
            "itemShipped": [{"name": "Big Kettle"}]
        }));
        assert_eq!(
            row_search_haystack(&p),
            "tq1 unknown carrier acme ord-7 big kettle"
        );
    }

    #[tokio::test]
    async fn api_parcels_lists_item_names() {
        let tmp = items_dir();
        let (_, body) = get(tmp.path(), "/api/parcels").await;
        let json: Value = serde_json::from_str(&body).unwrap();
        let amz = json["current"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["tracking_number"] == "AMZ1")
            .unwrap();
        assert_eq!(amz["items"], json!(["Kettle", "Toaster"]));
        assert_eq!(amz["merchant"], json!("Amazon"));
    }

    /// Parcels that only name their order, with the receipts that list
    /// what is in them.
    fn receipts_dirs() -> (tempfile::TempDir, AppState) {
        let tmp = tempfile::tempdir().unwrap();
        let parcels = tmp.path().join("parcels");
        let receipts = tmp.path().join("receipts");
        std::fs::create_dir_all(&parcels).unwrap();
        std::fs::create_dir_all(receipts.join("2025")).unwrap();
        for (name, body) in [
            (
                "TQ1.json",
                json!({
                    "trackingNumber": "TQ1",
                    "deliveryStatus": "OnItsWay",
                    "orderNumber": "ORD-1",
                    "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                    "receivedAt": "2026-08-29T09:00:00Z"
                }),
            ),
            (
                "202-0031191-0905130.json",
                json!({
                    "trackingNumber": "202-0031191-0905130",
                    "deliveryStatus": "OnItsWay",
                    "provider": {"@id": "amazon-uk", "name": "Amazon"},
                    "receivedAt": "2026-08-28T09:00:00Z"
                }),
            ),
        ] {
            std::fs::write(parcels.join(name), serde_json::to_vec(&body).unwrap()).unwrap();
        }
        for (name, body) in [
            (
                "2025/pimoroni.json",
                json!({
                    "@type": "Order",
                    "merchant": "Pimoroni",
                    "orderNumber": "ORD-1",
                    "orderedItem": {"@type": "OrderItem",
                                    "orderedItem": {"@type": "Product", "name": "Pico W"}}
                }),
            ),
            (
                "2025/amazon.json",
                json!({
                    "@type": "Order",
                    "merchant": "Amazon",
                    "orderNumber": "202-0031191-0905130",
                    "orderedItem": [
                        {"@type": "OrderItem", "orderQuantity": 1,
                         "orderedItem": {"@type": "Product", "name": "T Shirt"}},
                        {"@type": "OrderItem", "orderQuantity": 1,
                         "orderedItem": {"@type": "Product", "name": "Socks"}}
                    ],
                    "receivedAt": "2025-03-06T01:02:44Z"
                }),
            ),
        ] {
            std::fs::write(receipts.join(name), serde_json::to_vec(&body).unwrap()).unwrap();
        }
        let mut state = test_state(&parcels);
        state.receipts_dir = Some(receipts);
        (tmp, state)
    }

    async fn get_with(state: AppState, uri: &str) -> String {
        let response = router(state)
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        body_string(response).await
    }

    #[tokio::test]
    async fn index_fills_in_contents_from_receipts() {
        let (_tmp, state) = receipts_dirs();
        let body = get_with(state, "/").await;
        assert!(
            body.contains(
                "<a href=\"/parcel/TQ1\">Pico W</a><span class=\"sender\">Pimoroni</span>"
            ),
            "{body}"
        );
        assert!(
            body.contains(
                "<a href=\"/parcel/202-0031191-0905130\" title=\"T Shirt; Socks\">\
                 T Shirt and 1 more</a><span class=\"sender\">Amazon</span>"
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn index_search_matches_items_from_receipts() {
        let (_tmp, state) = receipts_dirs();
        let body = get_with(state, "/?q=socks").await;
        assert!(body.contains("202-0031191-0905130"), "{body}");
        assert!(!body.contains("TQ1"), "{body}");
    }

    #[tokio::test]
    async fn detail_lists_contents_from_the_receipt() {
        let (_tmp, state) = receipts_dirs();
        let body = get_with(state, "/parcel/TQ1").await;
        assert!(
            body.contains("<ul class=\"items\">\n<li>Pico W</li>\n</ul>"),
            "{body}"
        );
        assert!(body.contains("<dd>Pimoroni</dd>"), "{body}");
        assert!(body.contains("<dd>ORD-1</dd>"), "{body}");
    }

    #[tokio::test]
    async fn stats_count_merchants_from_receipts() {
        let (_tmp, state) = receipts_dirs();
        let body = get_with(state, "/api/stats").await;
        let stats: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            stats["by_merchant"],
            json!([{"label": "Amazon", "count": 1}, {"label": "Pimoroni", "count": 1}])
        );
    }

    #[test]
    fn on_time_table_shows_counts_and_a_dash_without_late_parcels() {
        let rows = [crate::stats::OnTime {
            label: "DPD & co".to_string(),
            sample: 6,
            on_time: 6,
            early: 1,
            late: 0,
            on_time_percent: 100,
            median_days_late: None,
        }];
        assert_eq!(
            on_time_table(&rows),
            "<table>\n<thead><tr><th>Carrier</th><th>Parcels</th><th>On time</th>\
             <th>Early</th><th>Late</th><th>Median days late</th></tr></thead>\n<tbody>\n\
             <tr><td>DPD &amp; co</td><td>6</td><td>6 (100%)</td><td>1</td><td>0</td><td>-</td></tr>\n\
             </tbody>\n</table>\n"
        );
        assert_eq!(
            on_time_table(&[]),
            "<p class=\"empty\">Nothing to show.</p>\n"
        );
    }

    #[test]
    fn dispatch_table_shows_median_and_p90() {
        let rows = [crate::stats::DispatchToDelivery {
            label: "Amazon".to_string(),
            sample: 5,
            median_days: 2,
            p90_days: 7,
        }];
        assert_eq!(
            dispatch_table(&rows, "Merchant"),
            "<table>\n<thead><tr><th>Merchant</th><th>Parcels</th><th>Median days</th>\
             <th>90th percentile</th></tr></thead>\n<tbody>\n\
             <tr><td>Amazon</td><td>5</td><td>2</td><td>7</td></tr>\n\
             </tbody>\n</table>\n"
        );
    }

    #[test]
    fn api_call_rows_are_empty_when_no_calls_have_been_recorded() {
        let now = DateTime::parse_from_rfc3339("2026-11-07T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(api_call_rows(&[], now), Vec::<ApiCallRow>::new());
    }

    #[test]
    fn api_call_rows_label_carriers_from_the_carriers_table_and_aggregators_by_id() {
        // The CallStats snapshot carries the source id; the row
        // builder turns a known carrier id into its display label
        // (so "Royal Mail", not "royal-mail") and leaves an
        // aggregator id as-is.
        let now = DateTime::parse_from_rfc3339("2026-11-07T18:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let two_minutes_earlier = DateTime::parse_from_rfc3339("2026-11-07T18:03:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let calls = vec![
            crate::call_stats::SourceCounts {
                id: "royal-mail".into(),
                kind: crate::call_stats::SourceKind::Carrier,
                calls: 4,
                parcels: 4,
                failures: 0,
                last_called: Some(two_minutes_earlier),
            },
            crate::call_stats::SourceCounts {
                id: "17track".into(),
                kind: crate::call_stats::SourceKind::Aggregator,
                calls: 1,
                parcels: 3,
                failures: 2,
                last_called: Some(two_minutes_earlier),
            },
        ];
        let rows = api_call_rows(&calls, now);
        assert_eq!(
            rows,
            vec![
                ApiCallRow {
                    label: "Royal Mail".into(),
                    kind: crate::call_stats::SourceKind::Carrier,
                    calls: 4,
                    parcels: 4,
                    failures: 0,
                    last_called: "2 minutes ago".into(),
                },
                ApiCallRow {
                    label: "17track".into(),
                    kind: crate::call_stats::SourceKind::Aggregator,
                    calls: 1,
                    parcels: 3,
                    failures: 2,
                    last_called: "2 minutes ago".into(),
                },
            ],
        );
    }

    #[test]
    fn api_call_rows_fall_back_to_the_id_for_an_unknown_carrier() {
        // A source id that isn't in CARRIERS (an unusual case:
        // probably a rename in flight). Rather than lose it, render
        // the raw id -- more useful than hiding the row.
        let now = DateTime::parse_from_rfc3339("2026-11-07T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let rows = api_call_rows(
            &[crate::call_stats::SourceCounts {
                id: "moon-post".into(),
                kind: crate::call_stats::SourceKind::Carrier,
                calls: 1,
                parcels: 1,
                failures: 0,
                last_called: None,
            }],
            now,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "moon-post");
        assert_eq!(rows[0].last_called, "-");
    }

    #[test]
    fn time_ago_rounds_down_and_handles_edges() {
        use chrono::Duration;
        assert_eq!(time_ago(Duration::seconds(0)), "just now");
        assert_eq!(time_ago(Duration::seconds(9)), "just now");
        assert_eq!(time_ago(Duration::seconds(10)), "10 seconds ago");
        assert_eq!(time_ago(Duration::seconds(59)), "59 seconds ago");
        assert_eq!(time_ago(Duration::seconds(60)), "1 minute ago");
        assert_eq!(time_ago(Duration::seconds(125)), "2 minutes ago");
        assert_eq!(time_ago(Duration::seconds(3600)), "1 hour ago");
        assert_eq!(time_ago(Duration::seconds(7_200)), "2 hours ago");
        assert_eq!(time_ago(Duration::seconds(86_400)), "1 day ago");
        assert_eq!(time_ago(Duration::seconds(172_800)), "2 days ago");
        // A clock in the future rolls back to "just now" rather than
        // a negative count.
        assert_eq!(time_ago(Duration::seconds(-5)), "just now");
    }

    #[tokio::test]
    async fn a_missing_receipts_dir_is_an_error() {
        let (tmp, mut state) = receipts_dirs();
        state.receipts_dir = Some(tmp.path().join("gone"));
        let response = router(state)
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn index_filter_by_status_narrows_results() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/?status=Delivered")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("AMZ1234"), "{body}");
        assert!(!body.contains("TQ123GB"), "{body}");
        assert!(!body.contains("DHL9999"), "{body}");
        assert!(body.contains("No matches in transit."), "{body}");
    }

    #[tokio::test]
    async fn index_search_and_status_combine() {
        let tmp = mixed_dir();
        // Description matches TQ123GB and DHL9999 both carry a common
        // theme in the mixed dir; here the carrier filter narrows down.
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/?q=cable&status=Delivered")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("AMZ1234"), "{body}");
        assert!(!body.contains("TQ123GB"), "{body}");
    }

    #[tokio::test]
    async fn index_renders_the_filter_form_prefilled() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/?q=knife&status=OnItsWay")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("name=\"q\""), "{body}");
        assert!(body.contains("value=\"knife\""), "{body}");
        assert!(body.contains("name=\"status\""), "{body}");
        assert!(
            body.contains("value=\"OnItsWay\" selected"),
            "expected OnItsWay to be selected: {body}"
        );
        // The Clear link only appears when a filter is active.
        assert!(body.contains(">Clear</a>"), "{body}");
    }

    #[tokio::test]
    async fn index_without_a_filter_hides_the_clear_link() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = body_string(response).await;
        // The link is always in the DOM so the client-side filter can
        // toggle its visibility, but starts hidden when no filter is set.
        assert!(body.contains("hidden>Clear</a>"), "{body}");
    }

    #[tokio::test]
    async fn api_parcels_honours_the_search_filter() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/api/parcels?q=knife")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        let current = parsed["current"].as_array().unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0]["tracking_number"], "DHL9999");
        assert_eq!(parsed["previous"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn api_parcels_honours_the_status_filter() {
        let tmp = mixed_dir();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/api/parcels?status=Delivered")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body_string(response).await).unwrap();
        assert_eq!(parsed["current"].as_array().unwrap().len(), 0);
        let previous = parsed["previous"].as_array().unwrap();
        assert_eq!(previous.len(), 1);
        assert_eq!(previous[0]["tracking_number"], "AMZ1234");
    }

    /// Set up an AppState with a real Config on disk, so `/settings`
    /// has somewhere to write back to.
    fn settings_state(tmp: &tempfile::TempDir) -> (AppState, std::path::PathBuf) {
        let parcels = tmp.path().join("parcels");
        std::fs::create_dir_all(&parcels).unwrap();
        let secrets = tmp.path().join("secrets");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "parcels_dir = \"{}\"\nsecrets_dir = \"{}\"\n",
                parcels.display(),
                secrets.display(),
            ),
        )
        .unwrap();
        let config = Config::load(&config_path).unwrap();
        let carriers = crate::carriers::shared(Registry::new());
        let state = AppState {
            store: Arc::new(Store::new(parcels)),
            carriers,
            notifier: None,
            base_path: String::new(),
            retain_days: 90,
            stale_after_days: 365,
            default_postcode: None,
            receipts_dir: None,
            poll_interval: std::time::Duration::from_secs(3600),
            config: Some(Arc::new(std::sync::Mutex::new(config))),
            call_stats: crate::call_stats::CallStats::new(),
            geocoder: None,
            timezone: chrono_tz::Tz::UTC,
        };
        (state, config_path)
    }

    #[tokio::test]
    async fn settings_form_renders_current_carrier_state() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _) = settings_state(&tmp);
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_string(response).await;
        assert!(body.contains("<h1>Settings</h1>"), "{body}");
        assert!(body.contains("DHL"), "{body}");
        assert!(body.contains("name=\"laposte_secret\""), "{body}");
        // No secrets are on file, so DHL is marked not configured.
        assert!(body.contains("(not configured)"), "{body}");
        // And the credentials hint asks for a secret to enable it.
        assert!(body.contains("required to enable"), "{body}");
        // Keyless carriers are no longer form-toggled -- the panel
        // notes that some carriers need no credentials and doesn't
        // render them as fieldsets.
        assert!(body.contains("need no credentials"), "{body}");
        assert!(!body.contains("dpd_enabled"), "{body}");
        // Every credentialed carrier links to where its credentials
        // are issued. Pinning the exact URLs in tests is churn every
        // time a portal moves, so just check every fieldset carries a
        // Credentials link.
        let credential_links = body.matches("Credentials: <a href=").count();
        assert_eq!(credential_links, 7, "{body}");
    }

    #[tokio::test]
    async fn settings_form_opts_out_of_browser_autofill() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _) = settings_state(&tmp);
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_string(response).await;
        assert!(body.contains("autocomplete=\"off\">\n"), "{body}");
        // Firefox ignores autocomplete=off on password fields, so each
        // secret needs new-password to stay out of the password manager.
        // Seven credentialed carriers plus one aggregator (17track).
        assert_eq!(
            body.matches("autocomplete=\"new-password\"").count(),
            8,
            "{body}"
        );
        // Client IDs sit next to a password field; without an opt-out
        // Firefox reads them as the username half of a login form.
        assert_eq!(
            body.matches("_client_id\" value=\"\" autocomplete=\"off\"")
                .count(),
            4,
            "{body}"
        );
    }

    #[tokio::test]
    async fn settings_submit_writes_config_and_swaps_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, config_path) = settings_state(&tmp);

        let form = "dhl_secret=fresh-key";
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/settings")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);

        // config.toml gained a [dhl] section pointing at a written secret.
        let written = std::fs::read_to_string(&config_path).unwrap();
        assert!(written.contains("[dhl]"), "{written}");
        assert!(written.contains("api_key_file"), "{written}");

        // The live registry has dhl, plus the always-on keyless carriers.
        let live_ids: Vec<String> = state
            .carriers
            .load()
            .ids()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(live_ids.contains(&"dhl".to_string()), "{live_ids:?}");
        assert!(live_ids.contains(&"dpd".to_string()), "{live_ids:?}");
        assert!(live_ids.contains(&"postnl".to_string()), "{live_ids:?}");
    }

    #[tokio::test]
    async fn settings_submit_reports_validation_error_without_swapping() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _) = settings_state(&tmp);
        // Give a client id for Royal Mail without any secret -- the
        // section can't be saved because it wouldn't reload.
        let form = "royal_mail_client_id=some-id";
        let before: Vec<String> = state
            .carriers
            .load()
            .ids()
            .iter()
            .map(|s| s.to_string())
            .collect();
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/settings")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_string(response).await;
        assert!(body.contains("secret"), "{body}");
        let after: Vec<String> = state
            .carriers
            .load()
            .ids()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(before, after, "registry must not change on error");
    }

    #[tokio::test]
    async fn remove_button_deletes_only_the_named_carrier() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, config_path) = settings_state(&tmp);

        // First, save a DHL secret so there is something to remove.
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/settings")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("dhl_secret=k"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(
            std::fs::read_to_string(&config_path)
                .unwrap()
                .contains("[dhl]")
        );

        // Now click Remove on DHL. Every other carrier's fields on the
        // submitted form (empty by default) must be treated as
        // no-change, not "please save an empty section".
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/settings")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("remove=dhl"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let written = std::fs::read_to_string(&config_path).unwrap();
        assert!(!written.contains("[dhl]"), "{written}");
        assert!(!written.contains("[ups]"), "{written}");
        assert!(
            !state.carriers.load().ids().contains(&"dhl"),
            "dhl must be gone from the registry"
        );
    }

    #[tokio::test]
    async fn settings_returns_404_when_no_config_backs_the_state() {
        let tmp = tempfile::tempdir().unwrap();
        let response = router(test_state(tmp.path()))
            .oneshot(
                Request::builder()
                    .uri("/settings")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    async fn call(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder().method(method).uri(uri);
        let request = match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        let response = app.oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let text = body_string(response).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn write_record(dir: &std::path::Path, record: Value) {
        let tracking = record["trackingNumber"].as_str().unwrap().to_string();
        std::fs::write(
            dir.join(format!("{tracking}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn api_summary_describes_one_parcel() {
        let tmp = tempfile::tempdir().unwrap();
        write_record(
            tmp.path(),
            json!({
                "trackingNumber": "TQ123GB",
                "deliveryStatus": "OutForDelivery",
                "provider": {"@id": "royal-mail", "name": "Royal Mail"},
                "receivedAt": "2026-08-29T09:00:00Z",
                "expectedArrivalFrom": "2026-08-30T12:42:00",
                "expectedArrivalUntil": "2026-08-30T13:42:00",
                "itemShipped": [{"name": "Paperback", "url": "https://example.com/book"}]
            }),
        );
        let app = router(state_with_carrier(tmp.path(), "royal-mail", None));
        let (status, summary) = call(app, "GET", "/api/parcel/TQ123GB/summary", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["tracking_number"], "TQ123GB");
        assert_eq!(summary["status"], "OutForDelivery");
        assert_eq!(summary["recorded_status"], "OutForDelivery");
        assert_eq!(summary["stale"], false);
        assert_eq!(summary["expected_arrival_from"], "2026-08-30T12:42:00");
        assert_eq!(summary["expected_arrival_until"], "2026-08-30T13:42:00");
        assert_eq!(summary["last_activity"], "2026-08-29T09:00:00+00:00");
        assert_eq!(
            summary["item_details"],
            json!([{"name": "Paperback", "url": "https://example.com/book", "image": null}])
        );
        assert_eq!(
            summary["polling"],
            json!({"state": "api", "carrier": "Royal Mail", "interval_secs": 3600, "aggregator": null})
        );
        assert_eq!(summary["can_refresh"], true);
        assert_eq!(summary["can_mark_delivered"], true);
        assert_eq!(summary["needs_postcode"], false);
    }

    #[tokio::test]
    async fn api_summary_explains_a_stale_parcel() {
        let tmp = tempfile::tempdir().unwrap();
        write_record(
            tmp.path(),
            json!({
                "trackingNumber": "QUIET",
                "deliveryStatus": "OnItsWay",
                "receivedAt": "2020-01-01T09:00:00Z"
            }),
        );
        let (status, summary) = call(
            router(test_state(tmp.path())),
            "GET",
            "/api/parcel/QUIET/summary",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["status"], "Unknown");
        assert_eq!(summary["recorded_status"], "OnItsWay");
        assert_eq!(summary["stale"], true);
        assert_eq!(summary["polling"], Value::Null);
        assert_eq!(summary["can_refresh"], false);
    }

    #[tokio::test]
    async fn api_summary_flags_a_missing_postcode() {
        let tmp = tempfile::tempdir().unwrap();
        write_record(
            tmp.path(),
            json!({
                "trackingNumber": "3SABC",
                "deliveryStatus": "OnItsWay",
                "provider": {"@id": "postnl"}
            }),
        );
        let (_, summary) = call(
            router(test_state(tmp.path())),
            "GET",
            "/api/parcel/3SABC/summary",
            None,
        )
        .await;
        assert_eq!(summary["needs_postcode"], true);
        assert_eq!(
            summary["polling"],
            json!({"state": "client_failed", "carrier": "PostNL"})
        );
    }

    #[tokio::test]
    async fn api_summary_of_a_missing_parcel_is_404() {
        let tmp = populated_dir();
        let (status, body) = call(
            router(test_state(tmp.path())),
            "GET",
            "/api/parcel/NOPE/summary",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({"error": "no such parcel"}));
    }

    #[tokio::test]
    async fn api_mark_delivered_records_a_manual_delivery() {
        let tmp = populated_dir();
        let state = AppState {
            timezone: Tz::Asia__Kolkata,
            ..test_state(tmp.path())
        };
        let (status, record) =
            call(router(state), "POST", "/api/parcel/TQ123GB/delivered", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(record["deliveryStatus"], "Delivered");
        // Written in the display zone, at +05:30.
        let delivered = record["actualDeliveryTime"].as_str().unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(delivered)
                .unwrap()
                .offset()
                .local_minus_utc(),
            19800
        );
        let last = record["history"].as_array().unwrap().last().unwrap();
        assert_eq!(last["deliveryStatus"], "Delivered");
        assert_eq!(last["source"], "manual");
        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("TQ123GB.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk, record);
    }

    #[tokio::test]
    async fn api_mark_delivered_of_a_missing_parcel_is_404() {
        let tmp = populated_dir();
        let (status, _) = call(
            router(test_state(tmp.path())),
            "POST",
            "/api/parcel/NOPE/delivered",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn api_set_postcode_writes_it_trimmed() {
        let tmp = populated_dir();
        let (status, record) = call(
            router(test_state(tmp.path())),
            "PUT",
            "/api/parcel/TQ123GB/postcode",
            Some(json!({"postcode": " NW1 6XE "})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(record["deliveryPostalCode"], "NW1 6XE");
        let on_disk: Value =
            serde_json::from_slice(&std::fs::read(tmp.path().join("TQ123GB.json")).unwrap())
                .unwrap();
        assert_eq!(on_disk, record);
    }

    #[tokio::test]
    async fn api_set_postcode_rejects_an_empty_one() {
        let tmp = populated_dir();
        let (status, body) = call(
            router(test_state(tmp.path())),
            "PUT",
            "/api/parcel/TQ123GB/postcode",
            Some(json!({"postcode": "  "})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"error": "postcode must not be empty"}));
    }

    #[tokio::test]
    async fn api_set_postcode_of_a_missing_parcel_is_404() {
        let tmp = populated_dir();
        let (status, _) = call(
            router(test_state(tmp.path())),
            "PUT",
            "/api/parcel/NOPE/postcode",
            Some(json!({"postcode": "NW1 6XE"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

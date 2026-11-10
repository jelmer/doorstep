//! Turning carrier location strings into map coordinates.
//!
//! Carriers report where a parcel was last scanned as free text ("Bonn",
//! "Neuenstein, DE", "Stafford DO"), so the map asks a Nominatim
//! instance what those names mean. Nominatim's usage policy allows at
//! most one request per second and asks clients to cache, so every
//! answer, including "no match", is kept in a JSON file and each
//! distinct string is only ever looked up once.
//!
//! Where the carrier said which country a scan was in, the lookup is
//! restricted to it, so "Cambridge" lands in England or Massachusetts
//! as appropriate.
//!
//! TODO: 17track documents coordinates on its events, which would need
//! no geocoding at all.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::{info, warn};
use url::Url;

use crate::parcel::TrackingEvent;

/// Nominatim's limit for the public instance.
pub const REQUEST_SPACING: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Coordinates {
    pub lat: f64,
    pub lon: f64,
}

/// A place to look up: a carrier's free-text location, optionally
/// restricted to a country.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    location: String,
    /// ISO 3166-1 alpha-2, lowercased as Nominatim wants it.
    country: Option<String>,
}

impl Place {
    pub fn new(location: &str, country: Option<&str>) -> Self {
        Self {
            location: location.trim().to_string(),
            country: country.map(str::to_ascii_lowercase),
        }
    }

    /// The place for where a history entry says the parcel was.
    pub fn for_event(event: &TrackingEvent) -> Option<Self> {
        let location = event.location.as_deref()?;
        Some(Self::new(location, event.country.as_deref()))
    }

    pub fn location(&self) -> &str {
        &self.location
    }

    /// The cache key. A place without a country uses the bare
    /// location, as every entry did before countries were recorded.
    fn key(&self) -> String {
        match &self.country {
            None => self.location.clone(),
            Some(cc) => format!("{cc}|{}", self.location),
        }
    }
}

/// What the cache knows about a place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Lookup {
    /// Never asked about.
    Unresolved,
    /// Asked, and Nominatim had no match.
    NotFound,
    Found(Coordinates),
}

pub struct Geocoder {
    client: reqwest::Client,
    search_url: Url,
    cache_path: PathBuf,
    /// `None` records a lookup that found nothing.
    cache: Mutex<HashMap<String, Option<Coordinates>>>,
    spacing: Duration,
    last_request: tokio::sync::Mutex<Option<Instant>>,
}

#[derive(Deserialize)]
struct SearchHit {
    lat: String,
    lon: String,
}

impl Geocoder {
    /// Open the geocoder, reading whatever the cache already holds. A
    /// missing cache file is an empty cache; an unreadable one is an
    /// error rather than something to silently start over from.
    pub fn new(nominatim_url: &Url, cache_path: PathBuf) -> Result<Self> {
        let cache = read_cache(&cache_path)?;
        // Keep a path prefix such as `/nominatim` when joining.
        let mut base = nominatim_url.clone();
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let search_url = base
            .join("search")
            .with_context(|| format!("building search URL from {nominatim_url}"))?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("doorstep/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("building HTTP client for geocoding")?;
        Ok(Self {
            client,
            search_url,
            cache_path,
            cache: Mutex::new(cache),
            spacing: REQUEST_SPACING,
            last_request: tokio::sync::Mutex::new(None),
        })
    }

    /// Override the gap between requests; tests use zero.
    pub fn with_spacing(mut self, spacing: Duration) -> Self {
        self.spacing = spacing;
        self
    }

    /// Pick up entries another process has written, such as a
    /// `--poll-once` run from a timer while this one only serves.
    pub fn reload(&self) -> Result<()> {
        let on_disk = read_cache(&self.cache_path)?;
        self.cache.lock().unwrap().extend(on_disk);
        Ok(())
    }

    /// What the cache says about `place`, without asking anyone.
    pub fn cached(&self, place: &Place) -> Lookup {
        match self.cache.lock().unwrap().get(&place.key()) {
            None => Lookup::Unresolved,
            Some(None) => Lookup::NotFound,
            Some(Some(coords)) => Lookup::Found(*coords),
        }
    }

    /// Look up every location the cache doesn't know yet, one at a
    /// time. Stops at the first failure: if Nominatim is down or has
    /// started refusing us, hammering it with the rest won't help. The
    /// rest are tried again next time.
    pub async fn resolve_all<'a>(&self, places: impl IntoIterator<Item = &'a Place>) {
        let mut resolved = 0usize;
        for place in places {
            if self.cached(place) != Lookup::Unresolved {
                continue;
            }
            let result = match self.lookup(place).await {
                Ok(result) => result,
                Err(e) => {
                    warn!(location = %place.location, country = ?place.country, error = %format!("{e:#}"), "geocoding failed");
                    break;
                }
            };
            self.cache.lock().unwrap().insert(place.key(), result);
            resolved += 1;
            if let Err(e) = self.save() {
                warn!(error = %format!("{e:#}"), "saving geocode cache failed");
            }
        }
        if resolved > 0 {
            info!(resolved, "geocoded new locations");
        }
    }

    async fn lookup(&self, place: &Place) -> Result<Option<Coordinates>> {
        let mut last = self.last_request.lock().await;
        if let Some(at) = *last {
            tokio::time::sleep_until(at + self.spacing).await;
        }
        *last = Some(Instant::now());
        let mut params = vec![
            ("q", place.location.as_str()),
            ("format", "jsonv2"),
            ("limit", "1"),
        ];
        if let Some(cc) = &place.country {
            params.push(("countrycodes", cc));
        }
        let hits: Vec<SearchHit> = self
            .client
            .get(self.search_url.clone())
            .query(&params)
            .send()
            .await
            .context("querying Nominatim")?
            .error_for_status()
            .context("querying Nominatim")?
            .json()
            .await
            .context("parsing Nominatim response")?;
        let Some(hit) = hits.into_iter().next() else {
            return Ok(None);
        };
        let parse = |field: &str, raw: &str| {
            raw.parse::<f64>()
                .with_context(|| format!("Nominatim returned a non-numeric {field} {raw:?}"))
        };
        Ok(Some(Coordinates {
            lat: parse("lat", &hit.lat)?,
            lon: parse("lon", &hit.lon)?,
        }))
    }

    fn save(&self) -> Result<()> {
        let body = serde_json::to_vec_pretty(&*self.cache.lock().unwrap())?;
        write_atomically(&self.cache_path, &body)
            .with_context(|| format!("writing geocode cache {}", self.cache_path.display()))
    }
}

fn read_cache(path: &Path) -> Result<HashMap<String, Option<Coordinates>>> {
    match fs::read(path) {
        Ok(body) => serde_json::from_slice(&body)
            .with_context(|| format!("parsing geocode cache {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e).with_context(|| format!("reading geocode cache {}", path.display())),
    }
}

fn write_atomically(path: &Path, body: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(body)?;
    tmp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn q(location: &str) -> Place {
        Place::new(location, None)
    }

    fn geocoder(server: &MockServer, cache_path: PathBuf) -> Geocoder {
        let url = Url::parse(&format!("{}/nominatim", server.uri())).unwrap();
        Geocoder::new(&url, cache_path)
            .unwrap()
            .with_spacing(Duration::ZERO)
    }

    #[tokio::test]
    async fn a_match_is_cached_and_persisted() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .and(query_param("q", "Bonn"))
            .and(query_param("format", "jsonv2"))
            .and(query_param("limit", "1"))
            .and(query_param_is_missing("countrycodes"))
            .and(header(
                "user-agent",
                concat!("doorstep/", env!("CARGO_PKG_VERSION")),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"lat": "50.7", "lon": "7.1"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("state/geocode.json");
        let geo = geocoder(&server, cache_path.clone());

        geo.resolve_all(&[q("Bonn"), q(" Bonn ")]).await;

        let bonn = Coordinates {
            lat: 50.7,
            lon: 7.1,
        };
        assert_eq!(geo.cached(&q("Bonn")), Lookup::Found(bonn));
        let reopened = geocoder(&server, cache_path);
        assert_eq!(reopened.cached(&q("Bonn")), Lookup::Found(bonn));
    }

    #[tokio::test]
    async fn a_country_restricts_the_search_and_is_cached_separately() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .and(query_param("q", "Cambridge"))
            .and(query_param("countrycodes", "us"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"lat": "42.37", "lon": "-71.11"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("geocode.json");
        fs::write(&cache_path, r#"{"Cambridge": {"lat": 52.2, "lon": 0.12}}"#).unwrap();
        let geo = geocoder(&server, cache_path.clone());
        let us = Place::new("Cambridge", Some("US"));

        geo.resolve_all([&us]).await;

        assert_eq!(
            geo.cached(&us),
            Lookup::Found(Coordinates {
                lat: 42.37,
                lon: -71.11
            })
        );
        // The entry from before countries were recorded still serves
        // country-less lookups.
        assert_eq!(
            geo.cached(&q("Cambridge")),
            Lookup::Found(Coordinates {
                lat: 52.2,
                lon: 0.12
            })
        );
        let on_disk: serde_json::Value =
            serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(
            on_disk,
            serde_json::json!({
                "Cambridge": {"lat": 52.2, "lon": 0.12},
                "us|Cambridge": {"lat": 42.37, "lon": -71.11}
            })
        );
    }

    #[tokio::test]
    async fn reload_picks_up_entries_written_by_another_process() {
        let server = MockServer::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("geocode.json");
        let geo = geocoder(&server, cache_path.clone());
        assert_eq!(geo.cached(&q("Bonn")), Lookup::Unresolved);

        fs::write(
            &cache_path,
            r#"{"Bonn": {"lat": 50.7, "lon": 7.1}, "Nowhere": null}"#,
        )
        .unwrap();
        geo.reload().unwrap();

        assert_eq!(
            geo.cached(&q("Bonn")),
            Lookup::Found(Coordinates {
                lat: 50.7,
                lon: 7.1
            })
        );
        assert_eq!(geo.cached(&q("Nowhere")), Lookup::NotFound);
    }

    #[tokio::test]
    async fn no_match_is_remembered_so_it_is_not_asked_again() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let geo = geocoder(&server, tmp.path().join("geocode.json"));

        geo.resolve_all(&[q("Stafford DO")]).await;
        geo.resolve_all(&[q("Stafford DO")]).await;

        assert_eq!(geo.cached(&q("Stafford DO")), Lookup::NotFound);
    }

    #[tokio::test]
    async fn a_failure_is_not_cached_and_stops_the_batch() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .respond_with(ResponseTemplate::new(429))
            .expect(1)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("geocode.json");
        let geo = geocoder(&server, cache_path.clone());

        geo.resolve_all(&[q("Bonn"), q("Berlin")]).await;

        assert_eq!(geo.cached(&q("Bonn")), Lookup::Unresolved);
        assert_eq!(geo.cached(&q("Berlin")), Lookup::Unresolved);
        assert!(!cache_path.exists());
    }

    #[tokio::test]
    async fn requests_are_spaced_out() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(2)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let geo = geocoder(&server, tmp.path().join("geocode.json"))
            .with_spacing(Duration::from_millis(200));

        let start = std::time::Instant::now();
        geo.resolve_all(&[q("Bonn"), q("Berlin")]).await;

        assert!(start.elapsed() >= Duration::from_millis(200));
    }

    #[test]
    fn a_corrupt_cache_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("geocode.json");
        fs::write(&cache_path, "not json").unwrap();
        let url = Url::parse("http://localhost/").unwrap();
        let err = Geocoder::new(&url, cache_path.clone()).err().unwrap();
        assert_eq!(
            err.to_string(),
            format!("parsing geocode cache {}", cache_path.display())
        );
    }
}

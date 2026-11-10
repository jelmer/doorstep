//! Turning carrier location strings into map coordinates.
//!
//! Carriers report where a parcel was last scanned as free text ("Bonn",
//! "Neuenstein, DE", "Stafford DO"), so the map asks a Nominatim
//! instance what those names mean. Nominatim's usage policy allows at
//! most one request per second and asks clients to cache, so every
//! answer is kept in a JSON file. A match is kept for good; a miss is
//! retried after [`NOT_FOUND_RETRY`], since OpenStreetMap may have
//! gained the place in the meantime.
//!
//! Where the carrier said which country a scan was in, the lookup is
//! restricted to it, so "Cambridge" lands in England or Massachusetts
//! as appropriate.
//!
//! Parcels out for delivery that have no usable location can, when
//! asked for, be placed approximately in their delivery postcode's
//! district instead.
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
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::{info, warn};
use url::Url;

use crate::parcel::{DeliveryStatus, Parcel, TrackingEvent};

/// Nominatim's limit for the public instance.
pub const REQUEST_SPACING: Duration = Duration::from_secs(1);

/// How long a "no match" answer is trusted before asking again.
pub const NOT_FOUND_RETRY: TimeDelta = TimeDelta::days(30);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Coordinates {
    pub lat: f64,
    pub lon: f64,
}

/// Something to look up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// A carrier's free-text location, optionally restricted to a
    /// country (ISO 3166-1 alpha-2, lowercased as Nominatim wants it).
    Named {
        location: String,
        country: Option<String>,
    },
    /// A UK postcode district such as "EC1A": the outward half of a
    /// postcode, shared by a few thousand addresses.
    PostcodeDistrict(String),
}

impl Place {
    pub fn new(location: &str, country: Option<&str>) -> Self {
        Self::Named {
            location: location.trim().to_string(),
            country: country.map(str::to_ascii_lowercase),
        }
    }

    /// The place for where a history entry says the parcel was.
    pub fn for_event(event: &TrackingEvent) -> Option<Self> {
        let location = event.location.as_deref()?;
        Some(Self::new(location, event.country.as_deref()))
    }

    /// The district of a UK postcode, or `None` if `postcode` isn't
    /// one.
    pub fn postcode_district(postcode: &str) -> Option<Self> {
        uk_postcode_district(postcode).map(Self::PostcodeDistrict)
    }

    /// What to call the place on the page.
    pub fn label(&self) -> &str {
        match self {
            Self::Named { location, .. } => location,
            Self::PostcodeDistrict(district) => district,
        }
    }

    pub fn is_approximate(&self) -> bool {
        matches!(self, Self::PostcodeDistrict(_))
    }

    /// The cache key. A place without a country uses the bare
    /// location, as every entry did before countries were recorded.
    fn key(&self) -> String {
        match self {
            Self::Named {
                location,
                country: None,
            } => location.clone(),
            Self::Named {
                location,
                country: Some(cc),
            } => format!("{cc}|{location}"),
            Self::PostcodeDistrict(district) => format!("postcode|{district}"),
        }
    }
}

/// The outward code of a UK postcode ("EC1A" for "ec1a 1bb"). Accepts a
/// bare outward code too.
fn uk_postcode_district(postcode: &str) -> Option<String> {
    let compact: String = postcode
        .split_whitespace()
        .collect::<String>()
        .to_ascii_uppercase();
    let is_outward = |s: &str| {
        let b = s.as_bytes();
        let letters = b.iter().take_while(|c| c.is_ascii_alphabetic()).count();
        (1..=2).contains(&letters)
            && b.len() > letters
            && b.len() <= letters + 2
            && b[letters].is_ascii_digit()
            && b[letters..].iter().all(u8::is_ascii_alphanumeric)
    };
    if is_outward(&compact) {
        return Some(compact);
    }
    let (outward, inward) = compact.split_at_checked(compact.len().checked_sub(3)?)?;
    let i = inward.as_bytes();
    (is_outward(outward)
        && i[0].is_ascii_digit()
        && i[1].is_ascii_alphabetic()
        && i[2].is_ascii_alphabetic())
    .then(|| outward.to_string())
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

/// A cache file entry. Files written before misses were timestamped
/// record them as `null`; those are dropped on load and so retried.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(untagged)]
enum Entry {
    Found(Coordinates),
    NotFound { not_found_at: DateTime<Utc> },
}

pub struct Geocoder {
    client: reqwest::Client,
    search_url: Url,
    cache_path: PathBuf,
    cache: Mutex<HashMap<String, Entry>>,
    spacing: Duration,
    last_request: tokio::sync::Mutex<Option<Instant>>,
    delivery_areas: bool,
    default_postcode: Option<String>,
}

#[derive(Deserialize)]
struct SearchHit {
    lat: String,
    lon: String,
    address: Option<HitAddress>,
}

#[derive(Deserialize)]
struct HitAddress {
    postcode: Option<String>,
}

impl SearchHit {
    fn coordinates(&self) -> Result<Coordinates> {
        let parse = |field: &str, raw: &str| {
            raw.parse::<f64>()
                .with_context(|| format!("Nominatim returned a non-numeric {field} {raw:?}"))
        };
        Ok(Coordinates {
            lat: parse("lat", &self.lat)?,
            lon: parse("lon", &self.lon)?,
        })
    }

    fn postcode(&self) -> Option<&str> {
        self.address.as_ref()?.postcode.as_deref()
    }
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
            delivery_areas: false,
            default_postcode: None,
        })
    }

    /// Override the gap between requests; tests use zero.
    pub fn with_spacing(mut self, spacing: Duration) -> Self {
        self.spacing = spacing;
        self
    }

    /// Place out-for-delivery parcels whose last scan can't be placed
    /// in their delivery postcode's district, using `default_postcode`
    /// for records without one. Only the district is sent to
    /// Nominatim.
    pub fn with_delivery_areas(mut self, default_postcode: Option<String>) -> Self {
        self.delivery_areas = true;
        self.default_postcode = default_postcode;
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
            Some(Entry::Found(coords)) => Lookup::Found(*coords),
            Some(Entry::NotFound { not_found_at })
                if Utc::now() - *not_found_at < NOT_FOUND_RETRY =>
            {
                Lookup::NotFound
            }
            _ => Lookup::Unresolved,
        }
    }

    /// Where to put `parcel` on the map according to the cache, or why
    /// it can't be placed.
    pub fn position(&self, parcel: &Parcel) -> Result<(Place, Coordinates), &'static str> {
        let why = match parcel.last_located_event().and_then(Place::for_event) {
            None => "No location reported",
            Some(place) => match self.cached(&place) {
                Lookup::Found(coords) => return Ok((place, coords)),
                Lookup::Unresolved => return Err("Not looked up yet"),
                Lookup::NotFound => "Location not recognised",
            },
        };
        let Some(area) = self.delivery_area(parcel) else {
            return Err(why);
        };
        match self.cached(&area) {
            Lookup::Found(coords) => Ok((area, coords)),
            Lookup::Unresolved => Err("Not looked up yet"),
            Lookup::NotFound => Err(why),
        }
    }

    /// The district of the delivery postcode, for a parcel that is out
    /// for delivery and so somewhere near it.
    fn delivery_area(&self, parcel: &Parcel) -> Option<Place> {
        if !self.delivery_areas || parcel.effective_status() != DeliveryStatus::OutForDelivery {
            return None;
        }
        let postcode = parcel
            .postcode
            .as_deref()
            .or(self.default_postcode.as_deref())?;
        Place::postcode_district(postcode)
    }

    /// Look up whatever the cache doesn't know about where `parcels`
    /// are. Stops at the first failure: if Nominatim is down or has
    /// started refusing us, hammering it with the rest won't help. The
    /// rest are tried again next time.
    pub async fn resolve_parcels(&self, parcels: &[&Parcel]) {
        let last_seen: Vec<Place> = parcels
            .iter()
            .filter_map(|p| Place::for_event(p.last_located_event()?))
            .collect();
        let result = async {
            self.resolve_all(&last_seen).await?;
            // Only now is it known which of those weren't found.
            let areas: Vec<Place> = parcels
                .iter()
                .filter(|p| self.position(p).is_err())
                .filter_map(|p| self.delivery_area(p))
                .collect();
            self.resolve_all(&areas).await
        }
        .await;
        if let Err(e) = result {
            warn!(error = %format!("{e:#}"), "geocoding failed");
        }
    }

    /// Look up every place the cache doesn't know (any more), one at a
    /// time, stopping at the first failure.
    async fn resolve_all<'a>(&self, places: impl IntoIterator<Item = &'a Place>) -> Result<()> {
        let mut resolved = 0usize;
        let mut result = Ok(());
        for place in places {
            if self.cached(place) != Lookup::Unresolved {
                continue;
            }
            let entry = match self.lookup(place).await {
                Ok(Some(coords)) => Entry::Found(coords),
                Ok(None) => Entry::NotFound {
                    not_found_at: Utc::now(),
                },
                Err(e) => {
                    result = Err(e.context(format!("looking up {:?}", place.label())));
                    break;
                }
            };
            self.cache.lock().unwrap().insert(place.key(), entry);
            resolved += 1;
            if let Err(e) = self.save() {
                warn!(error = %format!("{e:#}"), "saving geocode cache failed");
            }
        }
        if resolved > 0 {
            info!(resolved, "geocoded new locations");
        }
        result
    }

    async fn lookup(&self, place: &Place) -> Result<Option<Coordinates>> {
        let mut last = self.last_request.lock().await;
        if let Some(at) = *last {
            tokio::time::sleep_until(at + self.spacing).await;
        }
        *last = Some(Instant::now());
        let mut params = vec![("q", place.label()), ("format", "jsonv2")];
        match place {
            Place::Named { country, .. } => {
                params.push(("limit", "1"));
                if let Some(cc) = country {
                    params.push(("countrycodes", cc));
                }
            }
            // Nominatim has no areas for outward codes. Searching for
            // "EC1A" turns up things named after the district, such as
            // post boxes with refs like "EC1A 48", but also unrelated
            // ones (the M1 motorway for "M1"), so ask for several and
            // their postcodes to tell them apart.
            Place::PostcodeDistrict(_) => params.extend([
                ("limit", "10"),
                ("countrycodes", "gb"),
                ("addressdetails", "1"),
            ]),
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
        let matching: Vec<Coordinates> = hits
            .iter()
            .filter(|hit| match place {
                Place::Named { .. } => true,
                Place::PostcodeDistrict(district) => hit
                    .postcode()
                    .and_then(uk_postcode_district)
                    .is_some_and(|d| d == *district),
            })
            .map(SearchHit::coordinates)
            .collect::<Result<_>>()?;
        if matching.is_empty() {
            return Ok(None);
        }
        // For a district, the middle of what was found in it.
        let n = matching.len() as f64;
        Ok(Some(Coordinates {
            lat: matching.iter().map(|c| c.lat).sum::<f64>() / n,
            lon: matching.iter().map(|c| c.lon).sum::<f64>() / n,
        }))
    }

    fn save(&self) -> Result<()> {
        let body = serde_json::to_vec_pretty(&*self.cache.lock().unwrap())?;
        write_atomically(&self.cache_path, &body)
            .with_context(|| format!("writing geocode cache {}", self.cache_path.display()))
    }
}

fn read_cache(path: &Path) -> Result<HashMap<String, Entry>> {
    match fs::read(path) {
        Ok(body) => {
            let entries: HashMap<String, Option<Entry>> = serde_json::from_slice(&body)
                .with_context(|| format!("parsing geocode cache {}", path.display()))?;
            Ok(entries
                .into_iter()
                .filter_map(|(key, entry)| Some((key, entry?)))
                .collect())
        }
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

        geo.resolve_all(&[q("Bonn"), q(" Bonn ")]).await.unwrap();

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

        geo.resolve_all([&us]).await.unwrap();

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

        let recent = (Utc::now() - TimeDelta::days(1)).to_rfc3339();
        fs::write(
            &cache_path,
            serde_json::json!({
                "Bonn": {"lat": 50.7, "lon": 7.1},
                "Nowhere": {"not_found_at": recent}
            })
            .to_string(),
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

        let before = Utc::now();
        geo.resolve_all(&[q("Stafford DO")]).await.unwrap();
        geo.resolve_all(&[q("Stafford DO")]).await.unwrap();

        assert_eq!(geo.cached(&q("Stafford DO")), Lookup::NotFound);
        let on_disk: HashMap<String, Entry> =
            serde_json::from_slice(&fs::read(tmp.path().join("geocode.json")).unwrap()).unwrap();
        let Entry::NotFound { not_found_at } = on_disk["Stafford DO"] else {
            panic!("expected a miss, got {:?}", on_disk["Stafford DO"]);
        };
        assert!(before <= not_found_at && not_found_at <= Utc::now());
    }

    #[tokio::test]
    async fn an_old_miss_is_asked_about_again() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"lat": "52.8", "lon": "-2.1"}])),
            )
            .expect(2)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("geocode.json");
        let expired = (Utc::now() - NOT_FOUND_RETRY - TimeDelta::hours(1)).to_rfc3339();
        // A bare `null` is a miss from before misses were timestamped.
        fs::write(
            &cache_path,
            serde_json::json!({
                "Stafford DO": {"not_found_at": expired},
                "Stone DO": null
            })
            .to_string(),
        )
        .unwrap();
        let geo = geocoder(&server, cache_path);
        assert_eq!(geo.cached(&q("Stafford DO")), Lookup::Unresolved);
        assert_eq!(geo.cached(&q("Stone DO")), Lookup::Unresolved);

        geo.resolve_all(&[q("Stafford DO"), q("Stone DO")])
            .await
            .unwrap();

        let found = Lookup::Found(Coordinates {
            lat: 52.8,
            lon: -2.1,
        });
        assert_eq!(geo.cached(&q("Stafford DO")), found);
        assert_eq!(geo.cached(&q("Stone DO")), found);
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

        let err = geo
            .resolve_all(&[q("Bonn"), q("Berlin")])
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "looking up \"Bonn\"");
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
        geo.resolve_all(&[q("Bonn"), q("Berlin")]).await.unwrap();

        assert!(start.elapsed() >= Duration::from_millis(200));
    }

    #[test]
    fn uk_postcode_districts() {
        let cases = [
            ("ec1a 1bb", Some("EC1A")),
            ("SW1A1AA", Some("SW1A")),
            ("M1 1AE", Some("M1")),
            (" CB1  2AB ", Some("CB1")),
            ("EH1", Some("EH1")),
            ("EC1A 1B", None),
            ("10115", None),
            ("1234 AB", None),
            ("", None),
        ];
        for (postcode, district) in cases {
            assert_eq!(
                uk_postcode_district(postcode).as_deref(),
                district,
                "{postcode:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_district_is_placed_at_the_middle_of_hits_inside_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .and(query_param("q", "EC1A"))
            .and(query_param("countrycodes", "gb"))
            .and(query_param("addressdetails", "1"))
            .and(query_param("limit", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"lat": "51.5", "lon": "-0.25", "address": {"postcode": "EC1A 4DA"}},
                {"lat": "52.48", "lon": "-1.19", "address": {"postcode": "LE17 4LU"}},
                {"lat": "51.75", "lon": "-0.125", "address": {"postcode": "EC1A1EN"}},
                {"lat": "51.00", "lon": "-0.10"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let tmp = tempfile::tempdir().unwrap();
        let geo = geocoder(&server, tmp.path().join("geocode.json"));
        let ec1a = Place::postcode_district("EC1A 1BB").unwrap();

        geo.resolve_all([&ec1a]).await.unwrap();

        assert_eq!(
            geo.cached(&ec1a),
            Lookup::Found(Coordinates {
                lat: 51.625,
                lon: -0.1875
            })
        );
    }

    fn parcel(dir: &Path, tracking: &str, body: serde_json::Value) -> Parcel {
        let path = dir.join(format!("{tracking}.json"));
        fs::write(&path, body.to_string()).unwrap();
        Parcel::load(&path).unwrap()
    }

    #[tokio::test]
    async fn parcels_out_for_delivery_fall_back_to_their_delivery_area() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/nominatim/search"))
            .and(query_param("q", "Stafford DO"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        for (district, lat) in [("EC1A", "51.54"), ("ST16", "52.81")] {
            Mock::given(method("GET"))
                .and(path("/nominatim/search"))
                .and(query_param("q", district))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"lat": lat, "lon": "-1.0", "address": {"postcode": format!("{district} 1AA")}}
                ])))
                .expect(1)
                .mount(&server)
                .await;
        }
        let tmp = tempfile::tempdir().unwrap();
        let geo = geocoder(&server, tmp.path().join("geocode.json"))
            .with_delivery_areas(Some("EC1A 1BB".to_string()));
        let out_for_delivery = |tracking, history| {
            parcel(
                tmp.path(),
                tracking,
                serde_json::json!({
                    "trackingNumber": tracking,
                    "deliveryStatus": "OutForDelivery",
                    "history": history
                }),
            )
        };
        // No location at all, and no postcode of its own.
        let bare = out_for_delivery("A1", serde_json::json!([]));
        // A location Nominatim doesn't know, and its own postcode.
        let mut unknown = out_for_delivery(
            "A2",
            serde_json::json!([{"deliveryStatus": "OutForDelivery", "location": "Stafford DO"}]),
        );
        unknown.postcode = Some("ST16 2AB".to_string());
        // Still on its way: the delivery area says nothing about it.
        let on_its_way = parcel(
            tmp.path(),
            "A3",
            serde_json::json!({"trackingNumber": "A3", "deliveryStatus": "OnItsWay"}),
        );

        geo.resolve_parcels(&[&bare, &unknown, &on_its_way]).await;

        assert_eq!(
            geo.position(&bare),
            Ok((
                Place::PostcodeDistrict("EC1A".to_string()),
                Coordinates {
                    lat: 51.54,
                    lon: -1.0
                }
            ))
        );
        assert_eq!(
            geo.position(&unknown),
            Ok((
                Place::PostcodeDistrict("ST16".to_string()),
                Coordinates {
                    lat: 52.81,
                    lon: -1.0
                }
            ))
        );
        assert_eq!(geo.position(&on_its_way), Err("No location reported"));
    }

    #[test]
    fn delivery_areas_are_off_unless_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("geocode.json");
        fs::write(
            &cache_path,
            r#"{"postcode|EC1A": {"lat": 51.54, "lon": -0.2}}"#,
        )
        .unwrap();
        let url = Url::parse("http://localhost/").unwrap();
        let geo = Geocoder::new(&url, cache_path).unwrap();
        let p = parcel(
            tmp.path(),
            "A1",
            serde_json::json!({
                "trackingNumber": "A1",
                "deliveryStatus": "OutForDelivery",
                "deliveryPostalCode": "EC1A 1BB"
            }),
        );

        assert_eq!(geo.position(&p), Err("No location reported"));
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

//! The caching map tile proxy behind `GET /map/tiles/{z}/{x}/{y}` (DESIGN.md §10
//! "Browser hardening": the page keeps `img-src 'self'` and the tile provider never
//! sees which places the owner looks at).
//!
//! * The upstream URL comes only from the configured template; the host is fixed (no
//!   placeholder may appear before the path), `https` is required except for loopback
//!   hosts (tests), redirects are never followed and only integers that passed range
//!   validation are substituted — no open-proxy behaviour.
//! * A bounded on-disk cache (`<cache_dir>/tiles/<template hash>/z/x/y.tile`) honours
//!   `Cache-Control`/`Expires` (7 days when the provider says nothing), revalidates
//!   with `If-None-Match`/`If-Modified-Since`, serves stale tiles when the provider
//!   fails or the rate limit is reached, and beyond the size budget evicts the tiles
//!   accessed longest ago (LRU by modification time, refreshed on access).
//! * Upstream traffic: at most `max_concurrent_fetches` downloads, a token bucket of
//!   `fetches_per_minute`, a timeout, concurrent requests for one tile coalesced; a
//!   request that is cancelled (the map panned away) gives up its download slot.
//! * Only PNG, JPEG and WebP bodies (declared type and magic bytes agree) of at most
//!   `max_tile_kb` pass; the browser gets `Cache-Control: private`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use url::Url;

use gallery_media::singleflight::SingleFlight;

use crate::config::MapConfig;

/// Freshness when the provider sends no caching headers (OpenStreetMap tile policy).
pub const DEFAULT_TTL: Duration = Duration::from_secs(7 * 86_400);
/// Longest freshness accepted from the provider.
pub const MAX_TTL: Duration = Duration::from_secs(30 * 86_400);
/// Longest `max-age` given to the browser.
pub const BROWSER_MAX_AGE: u64 = 86_400;
/// Cached tiles are touched (LRU) at most this often.
const TOUCH_INTERVAL: Duration = Duration::from_secs(3600);
/// Eviction brings the cache down to this fraction of the budget.
const EVICT_TO: f64 = 0.9;
const MAGIC: &[u8; 4] = b"GTL1";

/// Why a tile cannot be served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TileError {
    /// `z/x/y` outside the served range.
    #[error("tile {0} is out of range")]
    OutOfRange(String),
    /// The provider has no such tile.
    #[error("no such tile")]
    NotFound,
    /// The provider failed or the rate limit was reached, and nothing is cached.
    #[error("tile provider unavailable: {0}")]
    Unavailable(String),
}

/// A tile image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    /// `image/png`, `image/jpeg` or `image/webp`.
    pub content_type: &'static str,
    /// Image bytes.
    pub bytes: Bytes,
    /// End of freshness (unix seconds).
    pub expires: u64,
}

impl Tile {
    /// `max-age` for the browser: the remaining freshness, at most a day.
    pub fn browser_max_age(&self, now: u64) -> u64 {
        self.expires.saturating_sub(now).min(BROWSER_MAX_AGE)
    }
}

/// A validated upstream URL template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileTemplate {
    raw: String,
    scheme: String,
    host: String,
    port: Option<u16>,
}

fn is_loopback(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(a) => a.is_loopback(),
        url::Host::Ipv6(a) => a.is_loopback(),
    }
}

impl TileTemplate {
    /// Validates `{z}`/`{x}`/`{y}` (each exactly once, in the path or query, no other
    /// placeholders), the scheme (`https`; `http` only for loopback hosts), no
    /// credentials or fragment.
    pub fn parse(raw: &str) -> Result<TileTemplate, String> {
        for p in ["{z}", "{x}", "{y}"] {
            if raw.matches(p).count() != 1 {
                return Err(format!("map.tile_url must contain {p} exactly once"));
            }
        }
        let rest = raw.replace("{z}", "").replace("{x}", "").replace("{y}", "");
        if rest.contains('{') || rest.contains('}') {
            return Err("map.tile_url supports only {z}, {x} and {y}".into());
        }
        let sample = raw
            .replace("{z}", "1")
            .replace("{x}", "2")
            .replace("{y}", "3");
        let url = Url::parse(&sample).map_err(|e| format!("map.tile_url: {e}"))?;
        let host = url
            .host()
            .ok_or_else(|| "map.tile_url needs a host".to_owned())?;
        match url.scheme() {
            "https" => {}
            "http" if is_loopback(&host) => {}
            _ => return Err("map.tile_url must use https".into()),
        }
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err("map.tile_url must not contain credentials or a fragment".into());
        }
        // Placeholders only after the authority: the host can never depend on them.
        let authority_end = raw
            .find("://")
            .and_then(|i| raw[i + 3..].find(['/', '?']).map(|j| i + 3 + j))
            .ok_or_else(|| "map.tile_url needs a path".to_owned())?;
        if raw.find('{').is_some_and(|i| i < authority_end) {
            return Err("map.tile_url placeholders must be in the path or query".into());
        }
        Ok(TileTemplate {
            raw: raw.to_owned(),
            scheme: url.scheme().to_owned(),
            host: host.to_string(),
            port: url.port(),
        })
    }

    /// The upstream URL of a validated tile.
    fn url(&self, z: u8, x: u32, y: u32) -> Result<Url, TileError> {
        let s = self
            .raw
            .replace("{z}", &z.to_string())
            .replace("{x}", &x.to_string())
            .replace("{y}", &y.to_string());
        let url = Url::parse(&s).map_err(|e| TileError::Unavailable(e.to_string()))?;
        // Defensive: the substitution cannot change the origin.
        if url.scheme() != self.scheme
            || url.host_str() != Some(self.host.as_str())
            || url.port() != self.port
        {
            return Err(TileError::Unavailable("tile URL origin changed".into()));
        }
        Ok(url)
    }

    fn cache_namespace(&self) -> String {
        let d = Sha256::digest(self.raw.as_bytes());
        d.iter().take(8).map(|b| format!("{b:02x}")).collect()
    }
}

/// Settings of a [`TileProxy`].
#[derive(Debug, Clone)]
pub struct TileSettings {
    /// Template.
    pub template: TileTemplate,
    /// Cache root (`<cache_dir>/tiles`).
    pub cache_dir: PathBuf,
    /// Cache budget in bytes.
    pub cache_bytes: u64,
    /// Highest zoom.
    pub max_zoom: u8,
    /// `User-Agent`.
    pub user_agent: String,
    /// Concurrent downloads.
    pub max_concurrent: usize,
    /// Downloads per minute.
    pub per_minute: u32,
    /// Request timeout.
    pub timeout: Duration,
    /// Largest body.
    pub max_bytes: usize,
}

impl TileSettings {
    /// From `[map]` and the cache directory.
    pub fn from_config(map: &MapConfig, cache_dir: &Path) -> Result<TileSettings, String> {
        Ok(TileSettings {
            template: TileTemplate::parse(&map.tile_url)?,
            cache_dir: cache_dir.join("tiles"),
            cache_bytes: map.tile_cache_mb.saturating_mul(1024 * 1024),
            max_zoom: map.max_zoom.min(24),
            user_agent: map.user_agent.clone().unwrap_or_else(|| {
                format!(
                    "gallery/{} (self-hosted photo server tile cache)",
                    env!("CARGO_PKG_VERSION")
                )
            }),
            max_concurrent: map.max_concurrent_fetches.max(1),
            per_minute: map.fetches_per_minute.max(1),
            timeout: Duration::from_secs(map.fetch_timeout_secs.clamp(1, 120)),
            max_bytes: usize::try_from(map.max_tile_kb.saturating_mul(1024)).unwrap_or(usize::MAX),
        })
    }
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

/// Header of a cache file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedMeta {
    ct: String,
    exp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lm: Option<String>,
    /// The stored response's freshness headers, merged with each `304`'s
    /// (RFC 9111 §4.3.4) to recompute freshness. Absent in files written before they
    /// were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fresh: Option<FreshnessHeaders>,
}

impl CachedMeta {
    /// `(ETag, Last-Modified)` to revalidate with. An entry without recorded
    /// freshness headers is fetched in full instead: a bare `304` could not say how
    /// long it stays fresh.
    fn validators(&self) -> (Option<&str>, Option<&str>) {
        if self.fresh.is_none() {
            return (None, None);
        }
        (self.etag.as_deref(), self.lm.as_deref())
    }
}

/// `Cache-Control` and `Expires` of a stored response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FreshnessHeaders {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cc: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires: Option<String>,
}

impl FreshnessHeaders {
    fn of(headers: &reqwest::header::HeaderMap) -> FreshnessHeaders {
        FreshnessHeaders {
            cc: headers
                .get_all(reqwest::header::CACHE_CONTROL)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .map(str::to_owned)
                .collect(),
            expires: headers
                .get(reqwest::header::EXPIRES)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        }
    }

    /// These headers updated by a `304`'s: each header the `304` carries replaces the
    /// stored one, the others are kept.
    fn updated_by(&self, not_modified: &reqwest::header::HeaderMap) -> FreshnessHeaders {
        let new = FreshnessHeaders::of(not_modified);
        FreshnessHeaders {
            cc: if new.cc.is_empty() {
                self.cc.clone()
            } else {
                new.cc
            },
            expires: new.expires.or_else(|| self.expires.clone()),
        }
    }

    /// Freshness of a response with these headers and the given `Age` header.
    fn freshness(
        &self,
        age: Option<&reqwest::header::HeaderValue>,
        now: SystemTime,
    ) -> Option<Duration> {
        use reqwest::header::{AGE, CACHE_CONTROL, EXPIRES, HeaderMap, HeaderValue};
        let mut h = HeaderMap::new();
        for v in &self.cc {
            if let Ok(v) = HeaderValue::from_str(v) {
                h.append(CACHE_CONTROL, v);
            }
        }
        if let Some(v) = self.expires.as_deref() {
            // Unrepresentable (never: it came from a header) counts as expired.
            h.insert(
                EXPIRES,
                HeaderValue::from_str(v).unwrap_or(HeaderValue::from_static("0")),
            );
        }
        if let Some(a) = age {
            h.insert(AGE, a.clone());
        }
        freshness(&h, now)
    }
}

#[derive(Debug, Clone)]
struct Cached {
    tile: Tile,
    meta: CachedMeta,
}

type FlightResult = Result<Tile, TileError>;

/// The tile proxy. Cheap to share (`Arc`).
pub struct TileProxy {
    settings: TileSettings,
    dir: PathBuf,
    client: reqwest::Client,
    slots: Semaphore,
    bucket: Mutex<Bucket>,
    flights: SingleFlight<FlightResult>,
    cache_size: Arc<AtomicU64>,
    evicting: Arc<AtomicBool>,
}

impl std::fmt::Debug for TileProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TileProxy")
            .field("template", &self.settings.template.raw)
            .finish_non_exhaustive()
    }
}

/// Wall-clock unix seconds (tile freshness follows the provider's clock, not the
/// application clock).
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The image type of `bytes` by magic number.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Freshness lifetime from response headers: `Cache-Control: max-age` (minus `Age`),
/// else `Expires`, else [`DEFAULT_TTL`]; `None` for `no-store`/`private`.
pub fn freshness(headers: &reqwest::header::HeaderMap, now: SystemTime) -> Option<Duration> {
    let cc = headers
        .get_all(reqwest::header::CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|d| d.trim().to_ascii_lowercase())
        .collect::<Vec<_>>();
    if cc.iter().any(|d| d == "no-store" || d == "private") {
        return None;
    }
    let age = headers
        .get(reqwest::header::AGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let ttl = if cc.iter().any(|d| d == "no-cache") {
        Duration::ZERO
    } else if let Some(secs) = cc
        .iter()
        .find_map(|d| d.strip_prefix("max-age="))
        .and_then(|v| v.trim_matches('"').parse::<u64>().ok())
    {
        Duration::from_secs(secs.saturating_sub(age))
    } else if let Some(exp) = headers
        .get(reqwest::header::EXPIRES)
        .and_then(|v| v.to_str().ok())
    {
        // An unparsable `Expires` means "already expired" (RFC 9111 §5.3).
        httpdate::parse_http_date(exp)
            .ok()
            .and_then(|t| t.duration_since(now).ok())
            .unwrap_or(Duration::ZERO)
    } else {
        DEFAULT_TTL
    };
    Some(ttl.min(MAX_TTL))
}

impl TileProxy {
    /// Builds the client and scans the cache (size accounting, leftover temp files).
    /// Blocking.
    pub fn new(settings: TileSettings) -> Result<TileProxy, String> {
        use rustls_platform_verifier::BuilderVerifierExt;

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("tile client TLS: {e}"))?
            .with_platform_verifier()
            .map_err(|e| format!("tile client TLS: {e}"))?
            .with_no_client_auth();
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(settings.timeout)
            .connect_timeout(settings.timeout.min(Duration::from_secs(5)))
            .user_agent(settings.user_agent.clone())
            .https_only(settings.template.scheme == "https")
            .referer(false)
            .build()
            .map_err(|e| format!("tile client: {e}"))?;
        let dir = settings.cache_dir.join(settings.template.cache_namespace());
        std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        let size = scan_cache(&dir);
        let per_minute = f64::from(settings.per_minute);
        Ok(TileProxy {
            slots: Semaphore::new(settings.max_concurrent),
            bucket: Mutex::new(Bucket {
                tokens: per_minute,
                at: Instant::now(),
            }),
            settings,
            dir,
            client,
            flights: SingleFlight::new(),
            cache_size: Arc::new(AtomicU64::new(size)),
            evicting: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Highest zoom served.
    pub fn max_zoom(&self) -> u8 {
        self.settings.max_zoom
    }

    /// Bytes currently cached (approximate).
    pub fn cache_size(&self) -> u64 {
        self.cache_size.load(Ordering::Relaxed)
    }

    /// Checks `z/x/y` against the served range.
    pub fn validate(&self, z: u8, x: u32, y: u32) -> Result<(), TileError> {
        let n = 1u64 << u32::from(z.min(31));
        if z > self.settings.max_zoom || u64::from(x) >= n || u64::from(y) >= n {
            return Err(TileError::OutOfRange(format!("{z}/{x}/{y}")));
        }
        Ok(())
    }

    fn path(&self, z: u8, x: u32, y: u32) -> PathBuf {
        self.dir
            .join(z.to_string())
            .join(x.to_string())
            .join(format!("{y}.tile"))
    }

    /// The tile: from the cache when fresh, else from the provider.
    pub async fn tile(&self, z: u8, x: u32, y: u32) -> Result<Tile, TileError> {
        self.validate(z, x, y)?;
        let path = self.path(z, x, y);
        if let Some(c) = read_cached(&path).await
            && c.tile.expires > unix_now()
        {
            self.touch(&path);
            return Ok(c.tile);
        }
        let key = format!("{z}/{x}/{y}");
        self.flights
            .run(&key, || self.refresh(z, x, y, path.clone()))
            .await
    }

    fn take_token(&self) -> bool {
        let mut b = self.bucket.lock().unwrap_or_else(PoisonError::into_inner);
        let rate = f64::from(self.settings.per_minute) / 60.0;
        let now = Instant::now();
        b.tokens = (b.tokens + now.duration_since(b.at).as_secs_f64() * rate)
            .min(f64::from(self.settings.per_minute));
        b.at = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// One flight: re-reads the cache (another flight may just have filled it), then
    /// revalidates or downloads.
    async fn refresh(&self, z: u8, x: u32, y: u32, path: PathBuf) -> FlightResult {
        let stale = read_cached(&path).await;
        if let Some(c) = &stale
            && c.tile.expires > unix_now()
        {
            return Ok(c.tile.clone());
        }
        let serve_stale = |why: String| match &stale {
            Some(c) => {
                tracing::debug!(reason = %why, "serving a stale tile");
                Ok(c.tile.clone())
            }
            None => Err(TileError::Unavailable(why)),
        };
        // Dropping this future (request cancelled) releases the slot.
        let Ok(_permit) = self.slots.acquire().await else {
            return serve_stale("shutting down".into());
        };
        if !self.take_token() {
            return serve_stale("upstream rate limit reached".into());
        }
        let url = self.settings.template.url(z, x, y)?;
        let mut req = self.client.get(url).header(
            reqwest::header::ACCEPT,
            "image/png,image/jpeg,image/webp;q=0.9",
        );
        if let Some(c) = &stale {
            let (etag, lm) = c.meta.validators();
            if let Some(e) = etag {
                req = req.header(reqwest::header::IF_NONE_MATCH, e);
            }
            if let Some(lm) = lm {
                req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
            }
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => return serve_stale(format!("fetch: {e}")),
        };
        let status = resp.status();
        let now = SystemTime::now();
        if status == reqwest::StatusCode::NOT_MODIFIED
            && let Some(mut c) = stale.clone()
        {
            // Without recorded headers (never revalidated, see `validators`) the
            // freshness is unknown: stale now.
            let fresh = c.meta.fresh.as_ref().map(|f| f.updated_by(resp.headers()));
            let ttl = match &fresh {
                Some(f) => f.freshness(resp.headers().get(reqwest::header::AGE), now),
                None => Some(Duration::ZERO),
            };
            let exp = unix_now().saturating_add(ttl.unwrap_or(Duration::ZERO).as_secs());
            c.tile.expires = exp;
            c.meta.exp = exp;
            c.meta.fresh = fresh;
            let header = |name| {
                resp.headers()
                    .get(name)
                    .and_then(|v: &reqwest::header::HeaderValue| v.to_str().ok())
                    .map(str::to_owned)
            };
            if let Some(e) = header(reqwest::header::ETAG) {
                c.meta.etag = Some(e);
            }
            if let Some(lm) = header(reqwest::header::LAST_MODIFIED) {
                c.meta.lm = Some(lm);
            }
            if ttl.is_some() {
                self.store(&path, &c).await;
            } else {
                self.forget(&path).await;
            }
            return Ok(c.tile);
        }
        let ttl = freshness(resp.headers(), now);
        let fresh = FreshnessHeaders::of(resp.headers());
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(TileError::NotFound);
        }
        if !status.is_success() {
            return serve_stale(format!("provider answered {status}"));
        }
        let header_str = |name: reqwest::header::HeaderName| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let declared = header_str(reqwest::header::CONTENT_TYPE).map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
        let (etag, lm) = (
            header_str(reqwest::header::ETAG),
            header_str(reqwest::header::LAST_MODIFIED),
        );
        let bytes = match read_limited(resp, self.settings.max_bytes).await {
            Ok(b) => b,
            Err(why) => return serve_stale(why),
        };
        let Some(ct) = sniff(&bytes).filter(|ct| declared.as_deref() == Some(*ct)) else {
            return serve_stale(format!(
                "provider sent {} that is not a PNG/JPEG/WebP image",
                declared.as_deref().unwrap_or("no content type")
            ));
        };
        let exp = unix_now().saturating_add(ttl.unwrap_or(Duration::ZERO).as_secs());
        let cached = Cached {
            tile: Tile {
                content_type: ct,
                bytes,
                expires: exp,
            },
            meta: CachedMeta {
                ct: ct.to_owned(),
                exp,
                etag,
                lm,
                fresh: Some(fresh),
            },
        };
        if ttl.is_some() {
            self.store(&path, &cached).await;
        } else {
            self.forget(&path).await;
        }
        Ok(cached.tile)
    }

    /// Writes a cache file atomically and evicts when over budget. Failures only log.
    async fn store(&self, path: &Path, c: &Cached) {
        let Ok(header) = serde_json::to_vec(&c.meta) else {
            return;
        };
        let Ok(header_len) = u32::try_from(header.len()) else {
            return;
        };
        let mut data = Vec::with_capacity(8 + header.len() + c.tile.bytes.len());
        data.extend_from_slice(MAGIC);
        data.extend_from_slice(&header_len.to_le_bytes());
        data.extend_from_slice(&header);
        data.extend_from_slice(&c.tile.bytes);
        let len = data.len() as u64;
        let old = tokio::fs::metadata(path).await.map_or(0, |m| m.len());
        let result = async {
            let dir = path
                .parent()
                .ok_or_else(|| std::io::Error::other("no parent"))?;
            tokio::fs::create_dir_all(dir).await?;
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = dir.join(format!(".{}-{seq}.tmp", std::process::id()));
            tokio::fs::write(&tmp, &data).await?;
            if let Err(e) = tokio::fs::rename(&tmp, path).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
            Ok::<(), std::io::Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                let size = self.cache_size.fetch_add(len, Ordering::Relaxed) + len;
                self.cache_size.fetch_sub(old.min(size), Ordering::Relaxed);
                self.maybe_evict();
            }
            Err(e) => tracing::warn!(error = %e, "writing a cached tile failed"),
        }
    }

    /// Removes a cached tile the provider no longer allows to be stored.
    async fn forget(&self, path: &Path) {
        if let Ok(m) = tokio::fs::metadata(path).await
            && tokio::fs::remove_file(path).await.is_ok()
        {
            let mut cur = self.cache_size.load(Ordering::Relaxed);
            while let Err(actual) = self.cache_size.compare_exchange_weak(
                cur,
                cur.saturating_sub(m.len()),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                cur = actual;
            }
        }
    }

    /// Starts one background eviction pass when the cache exceeds its budget.
    fn maybe_evict(&self) {
        let budget = self.settings.cache_bytes;
        if self.cache_size.load(Ordering::Relaxed) <= budget
            || self.evicting.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let (dir, size, flag) = (
            self.dir.clone(),
            self.cache_size.clone(),
            self.evicting.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let target = (budget as f64 * EVICT_TO) as u64;
            // Reconcile the counter with the disk after each pass (a store racing with
            // the rescan is off by at most its own tile until the next pass). After
            // releasing the flag, re-check: a store that saw the flag set did not
            // schedule a pass of its own.
            loop {
                evict(&dir, target);
                size.store(cache_bytes_on_disk(&dir), Ordering::Relaxed);
                flag.store(false, Ordering::Release);
                if size.load(Ordering::Relaxed) <= budget || flag.swap(true, Ordering::AcqRel) {
                    break;
                }
            }
        });
    }

    /// Marks a cache hit for LRU eviction (at most once per [`TOUCH_INTERVAL`]).
    fn touch(&self, path: &Path) {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let Ok(f) = std::fs::File::options().append(true).open(&path) else {
                return;
            };
            let old = f
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.elapsed().ok());
            if old.is_some_and(|age| age >= TOUCH_INTERVAL) {
                let _ = f.set_modified(SystemTime::now());
            }
        });
    }
}

/// Reads a body of at most `max` bytes.
async fn read_limited(mut resp: reqwest::Response, max: usize) -> Result<Bytes, String> {
    if resp.content_length().is_some_and(|n| n > max as u64) {
        return Err("tile too large".into());
    }
    let mut buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if buf.len() + chunk.len() > max {
                    return Err("tile too large".into());
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(Bytes::from(buf)),
            Err(e) => return Err(format!("reading the tile: {e}")),
        }
    }
}

/// Parses a cache file; `None` when missing or malformed.
async fn read_cached(path: &Path) -> Option<Cached> {
    let data = tokio::fs::read(path).await.ok()?;
    parse_cached(&data)
}

fn parse_cached(data: &[u8]) -> Option<Cached> {
    let rest = data.strip_prefix(MAGIC.as_slice())?;
    let (len, rest) = rest.split_at_checked(4)?;
    let len = usize::try_from(u32::from_le_bytes(len.try_into().ok()?)).ok()?;
    let (header, body) = rest.split_at_checked(len)?;
    let meta: CachedMeta = serde_json::from_slice(header).ok()?;
    let ct = sniff(body)?;
    if ct != meta.ct {
        return None;
    }
    Some(Cached {
        tile: Tile {
            content_type: ct,
            bytes: Bytes::copy_from_slice(body),
            expires: meta.exp,
        },
        meta,
    })
}

/// Every cache file under `dir` with its size and modification time; with
/// `remove_temp`, deletes temporary files (left by a previous process).
fn cache_files(dir: &Path, remove_temp: bool) -> Vec<(SystemTime, u64, PathBuf)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') && name.ends_with(".tmp") {
                    if remove_temp {
                        let _ = std::fs::remove_file(&p);
                    }
                    continue;
                }
                if let Ok(m) = e.metadata() {
                    out.push((m.modified().unwrap_or(UNIX_EPOCH), m.len(), p));
                }
            }
        }
    }
    out
}

fn cache_bytes_on_disk(dir: &Path) -> u64 {
    cache_files(dir, false).iter().map(|(_, n, _)| n).sum()
}

fn scan_cache(dir: &Path) -> u64 {
    cache_files(dir, true).iter().map(|(_, n, _)| n).sum()
}

/// Deletes the files with the oldest modification times until at most `target` bytes
/// remain (by a fresh scan); returns the bytes removed. A file's size is taken again
/// right before it is removed, so a tile replaced since the scan is accounted for
/// correctly.
fn evict(dir: &Path, target: u64) -> u64 {
    let mut files = cache_files(dir, false);
    let mut total: u64 = files.iter().map(|(_, n, _)| n).sum();
    files.sort_by_key(|(t, _, _)| *t);
    let mut removed = 0u64;
    for (_, _, p) in files {
        if total <= target {
            break;
        }
        let Ok(n) = std::fs::metadata(&p).map(|m| m.len()) else {
            continue;
        };
        if std::fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(n);
            removed += n;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates() {
        let ok = TileTemplate::parse("https://tile.openstreetmap.org/{z}/{x}/{y}.png").unwrap();
        assert_eq!(ok.host, "tile.openstreetmap.org");
        assert_eq!(
            ok.url(3, 4, 5).unwrap().as_str(),
            "https://tile.openstreetmap.org/3/4/5.png"
        );
        TileTemplate::parse("https://t.example/tiles?z={z}&x={x}&y={y}").unwrap();
        TileTemplate::parse("http://127.0.0.1:8080/{z}/{x}/{y}").unwrap();
        TileTemplate::parse("http://localhost/{z}/{x}/{y}").unwrap();
        for bad in [
            "http://tile.example/{z}/{x}/{y}.png",
            "https://{z}.tile.example/{x}/{y}.png",
            "https://tile.example{z}/{x}/{y}",
            "https://{s}.tile.example/{z}/{x}/{y}.png",
            "https://tile.example/{z}/{x}.png",
            "https://tile.example/{z}/{x}/{y}/{y}.png",
            "https://user:pw@tile.example/{z}/{x}/{y}.png",
            "https://tile.example/{z}/{x}/{y}.png#f",
            "file:///tmp/{z}/{x}/{y}.png",
            "ftp://tile.example/{z}/{x}/{y}",
            "tile.example/{z}/{x}/{y}",
        ] {
            assert!(TileTemplate::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"<svg xmlns="), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn freshness_rules() {
        use reqwest::header::{AGE, CACHE_CONTROL, EXPIRES, HeaderMap, HeaderValue};
        let now = SystemTime::now();
        let h = |pairs: &[(reqwest::header::HeaderName, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.append(k.clone(), HeaderValue::from_str(v).unwrap());
            }
            m
        };
        assert_eq!(freshness(&h(&[]), now), Some(DEFAULT_TTL));
        assert_eq!(
            freshness(&h(&[(CACHE_CONTROL, "public, max-age=600")]), now),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            freshness(&h(&[(CACHE_CONTROL, "max-age=600"), (AGE, "100")]), now),
            Some(Duration::from_secs(500))
        );
        assert_eq!(
            freshness(&h(&[(CACHE_CONTROL, "max-age=999999999")]), now),
            Some(MAX_TTL)
        );
        assert_eq!(freshness(&h(&[(CACHE_CONTROL, "no-store")]), now), None);
        assert_eq!(
            freshness(&h(&[(CACHE_CONTROL, "no-cache")]), now),
            Some(Duration::ZERO)
        );
        let later = httpdate::fmt_http_date(now + Duration::from_secs(3600));
        let f = freshness(&h(&[(EXPIRES, &later)]), now).unwrap();
        assert!(
            f <= Duration::from_secs(3600) && f >= Duration::from_secs(3598),
            "{f:?}"
        );
        assert_eq!(freshness(&h(&[(EXPIRES, "0")]), now), Some(Duration::ZERO));
    }

    #[test]
    fn revalidation_merges_freshness_headers() {
        use reqwest::header::{AGE, CACHE_CONTROL, EXPIRES, HeaderMap, HeaderValue};
        let now = SystemTime::now();
        let h = |pairs: &[(reqwest::header::HeaderName, &str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.append(k.clone(), HeaderValue::from_str(v).unwrap());
            }
            m
        };
        let bare = h(&[]);
        let fresh_after = |stored: &FreshnessHeaders, nm: &HeaderMap| {
            stored.updated_by(nm).freshness(nm.get(AGE), now)
        };
        // max-age is relative to the response: a bare 304 renews it.
        let ma = FreshnessHeaders::of(&h(&[(CACHE_CONTROL, "public, max-age=600")]));
        assert_eq!(fresh_after(&ma, &bare), Some(Duration::from_secs(600)));
        assert_eq!(
            fresh_after(&ma, &h(&[(AGE, "100")])),
            Some(Duration::from_secs(500)),
            "the 304's Age counts"
        );
        let zero = FreshnessHeaders::of(&h(&[(CACHE_CONTROL, "max-age=0")]));
        assert_eq!(fresh_after(&zero, &bare), Some(Duration::ZERO));
        // Expires is absolute: a bare 304 after it keeps the entry stale.
        let past = httpdate::fmt_http_date(now - Duration::from_secs(60));
        let ex = FreshnessHeaders::of(&h(&[(EXPIRES, &past)]));
        assert_eq!(fresh_after(&ex, &bare), Some(Duration::ZERO));
        // Headers on the 304 replace the stored ones.
        assert_eq!(
            fresh_after(&ex, &h(&[(CACHE_CONTROL, "max-age=60")])),
            Some(Duration::from_secs(60))
        );
        let later = httpdate::fmt_http_date(now + Duration::from_secs(3600));
        let f = fresh_after(&zero, &h(&[(EXPIRES, &later)])).unwrap();
        assert_eq!(
            f,
            Duration::ZERO,
            "the stored max-age=0 still wins over Expires"
        );
        assert_eq!(fresh_after(&ma, &h(&[(CACHE_CONTROL, "no-store")])), None);
        // No freshness headers at all: the default, as for a fresh response.
        let none = FreshnessHeaders::of(&bare);
        assert_eq!(fresh_after(&none, &bare), Some(DEFAULT_TTL));
    }

    #[test]
    fn cache_file_round_trip_and_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let png = b"\x89PNG\r\n\x1a\nbody".to_vec();
        let meta = CachedMeta {
            ct: "image/png".into(),
            exp: 42,
            etag: Some("\"e\"".into()),
            lm: None,
            fresh: Some(FreshnessHeaders {
                cc: vec!["max-age=600".into()],
                expires: None,
            }),
        };
        assert_eq!(meta.validators(), (Some("\"e\""), None));
        let legacy: CachedMeta =
            serde_json::from_str(r#"{"ct":"image/png","exp":42,"etag":"\"e\""}"#).unwrap();
        assert_eq!(legacy.fresh, None);
        assert_eq!(
            legacy.validators(),
            (None, None),
            "legacy entries refetch in full"
        );
        let header = serde_json::to_vec(&meta).unwrap();
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(&(header.len() as u32).to_le_bytes());
        data.extend_from_slice(&header);
        data.extend_from_slice(&png);
        let c = parse_cached(&data).unwrap();
        assert_eq!(c.tile.expires, 42);
        assert_eq!(&c.tile.bytes[..], &png[..]);
        assert!(parse_cached(&data[..10]).is_none());
        assert!(parse_cached(b"XXXX").is_none());

        for i in 0..10u64 {
            let p = dir.path().join(format!("{i}.tile"));
            std::fs::write(&p, vec![0u8; 100]).unwrap();
            let f = std::fs::File::options().append(true).open(&p).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1000 + i))
                .unwrap();
        }
        std::fs::write(dir.path().join(".1.tmp"), b"x").unwrap();
        assert_eq!(scan_cache(dir.path()), 1000);
        assert!(!dir.path().join(".1.tmp").exists());
        assert_eq!(evict(dir.path(), 450), 600);
        assert_eq!(scan_cache(dir.path()), 400);
        // The oldest went first.
        assert!(!dir.path().join("0.tile").exists());
        assert!(dir.path().join("9.tile").exists());
    }
}

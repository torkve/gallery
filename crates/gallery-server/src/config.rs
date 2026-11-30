//! `gallery.toml` (DESIGN.md §12). See `deploy/gallery.example.toml` for a commented
//! example. Unknown keys are rejected.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::Url;

use gallery_types::api::sync::{
    AlbumMapping, BurstPolicy, FavoriteMapping, ScreenshotPolicy, SyncRules,
};

/// Configuration errors.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("cannot read {path}: {source}")]
    Read {
        /// File.
        path: PathBuf,
        /// Cause.
        source: std::io::Error,
    },
    /// TOML syntax or schema error.
    #[error("invalid configuration {path}: {source}")]
    Parse {
        /// File.
        path: PathBuf,
        /// Cause.
        source: Box<toml::de::Error>,
    },
    /// A semantic rule is violated.
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

fn invalid(msg: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(msg.into())
}

/// The whole configuration file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Public origin of the server, e.g. `https://photos.example.org`. Used for
    /// WebAuthn (RP id / origin), DPoP `htu` checks and pairing QR codes. Must be
    /// `https` and have no path, query or fragment.
    pub public_url: Url,
    /// Listen address: `"IP:PORT"` or `"unix:/path/to.sock"`.
    pub listen: Listen,
    /// TLS termination.
    pub tls: TlsConfig,
    /// Data, cache, trash and staging directories.
    pub paths: PathsConfig,
    /// Library roots and file placement.
    pub library: LibraryConfig,
    /// Automatic events.
    #[serde(default)]
    pub events: EventsConfig,
    /// Face recognition.
    #[serde(default)]
    pub faces: FacesConfig,
    /// Worker limits.
    #[serde(default)]
    pub workers: WorkersConfig,
    /// Map tiles.
    #[serde(default)]
    pub map: MapConfig,
    /// Upload limits.
    #[serde(default)]
    pub uploads: UploadsConfig,
    /// Phone sync mapping rules.
    #[serde(default)]
    pub sync: SyncConfig,
    /// Backups.
    #[serde(default)]
    pub backup: BackupConfig,
    /// Authentication lifetimes and limits.
    #[serde(default)]
    pub auth: AuthConfig,
    /// Shotwell import.
    #[serde(default)]
    pub import: ImportConfig,
    /// Derivative cache size.
    #[serde(default)]
    pub cache: CacheConfig,
    /// Request admission limits.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Development-only switches.
    #[serde(default)]
    pub dev: DevConfig,
}

/// Where the HTTP listener binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    /// TCP socket address.
    Tcp(SocketAddr),
    /// Unix domain socket path (behind a reverse proxy).
    Unix(PathBuf),
}

impl Listen {
    /// Loopback TCP address or unix socket: reachable only from this host.
    pub fn is_local(&self) -> bool {
        match self {
            Listen::Tcp(a) => a.ip().is_loopback(),
            Listen::Unix(_) => true,
        }
    }
}

impl fmt::Display for Listen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Listen::Tcp(a) => write!(f, "{a}"),
            Listen::Unix(p) => write!(f, "unix:{}", p.display()),
        }
    }
}

impl FromStr for Listen {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(path) = s.strip_prefix("unix:") {
            let p = PathBuf::from(path);
            if !p.is_absolute() {
                return Err(format!("unix socket path {path:?} must be absolute"));
            }
            return Ok(Listen::Unix(p));
        }
        s.parse::<SocketAddr>()
            .map(Listen::Tcp)
            .map_err(|e| format!("listen {s:?}: {e} (use IP:PORT or unix:/path)"))
    }
}

impl Serialize for Listen {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Listen {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// TLS mode (DESIGN.md §10 "Transport").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TlsConfig {
    /// Terminate TLS with certificate files (PEM), reloaded when they change.
    Files {
        /// Certificate chain (PEM).
        cert: PathBuf,
        /// Private key (PEM).
        key: PathBuf,
    },
    /// Plain HTTP behind a trusted reverse proxy that terminates TLS. The listener
    /// must be loopback or a unix socket. Only `X-Forwarded-For` is read, and only
    /// from peers listed in `trusted_proxies` (or a unix-socket peer with
    /// `trust_unix_socket`); scheme, host and origin always come from `public_url`
    /// (`X-Forwarded-Proto` / `-Host` / `Forwarded` are never used).
    Proxy {
        /// Proxy addresses whose `X-Forwarded-For` is trusted. Loopback is not
        /// trusted implicitly: a proxy on this host is listed as `"127.0.0.1"` /
        /// `"::1"`.
        #[serde(default)]
        trusted_proxies: Vec<IpAddr>,
        /// Trust `X-Forwarded-For` from peers of the unix listener (`listen =
        /// "unix:…"`). Off by default.
        #[serde(default)]
        trust_unix_socket: bool,
        /// Permission bits of the unix listener's socket file, set after binding
        /// whatever the process umask (default `0o660`: the service user and its
        /// group, e.g. the proxy's group, may connect).
        #[serde(default = "default_socket_mode")]
        socket_mode: u32,
    },
}

/// Default `tls.socket_mode`.
pub const DEFAULT_SOCKET_MODE: u32 = 0o660;

fn default_socket_mode() -> u32 {
    DEFAULT_SOCKET_MODE
}

/// Directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathsConfig {
    /// Holds `gallery.db` and backups.
    pub data_dir: PathBuf,
    /// Disposable derivatives (thumbnails, previews, transcodes, face crops, tiles).
    pub cache_dir: PathBuf,
    /// Server trash for removed files (purged after `library.trash_retention_days`).
    pub trash_dir: PathBuf,
    /// Upload staging (absolute); must be on the same filesystem as the first library
    /// root so that imports are atomic renames. Default: `<first root>/.gallery-staging`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_dir: Option<PathBuf>,
}

impl PathsConfig {
    /// `gallery.db` path.
    pub fn database(&self) -> PathBuf {
        self.data_dir.join("gallery.db")
    }
}

/// Library placement rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryConfig {
    /// Library roots; new files go into the first one.
    pub roots: Vec<PathBuf>,
    /// strftime-style directory pattern for new files below the first root
    /// (`%Y`, `%m`, `%d` of the local capture date).
    #[serde(default = "default_pattern")]
    pub directory_pattern: String,
    /// IANA zone used when a capture time has no offset (e.g. `Europe/Moscow`).
    pub default_timezone: String,
    /// Days a trashed item stays in the trash before it is purged automatically.
    #[serde(default = "default_trash_days")]
    pub trash_retention_days: u32,
    /// Also write curated metadata (title, comment, rating, tags) to `.xmp` sidecars
    /// next to the masters (`<file name>.xmp`, read by digiKam and darktable). Media
    /// files are never modified; sidecars written by other programs are never replaced.
    #[serde(default)]
    pub xmp_sidecars: bool,
}

fn default_pattern() -> String {
    "%Y/%m/%d".into()
}

fn default_trash_days() -> u32 {
    30
}

/// Automatic event rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventMode {
    /// One event per capture day (04:00 boundary), joining existing auto events.
    #[default]
    Day,
    /// Day rule, split by time gaps and location jumps.
    Smart,
}

/// Events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EventsConfig {
    /// Rule.
    pub mode: EventMode,
    /// `smart`: split when the gap between captures exceeds this many hours.
    pub smart_gap_hours: f64,
    /// `smart`: split when consecutive captures are further apart than this (km).
    pub smart_distance_km: f64,
    /// Name unnamed automatic events after their dominant place (hourly job). An
    /// event is named once; a later rename or clearing by the owner sticks.
    pub auto_name: bool,
}

/// Largest accepted `events.smart_gap_hours` (ten years).
pub const MAX_SMART_GAP_HOURS: f64 = 87_600.0;

impl Default for EventsConfig {
    fn default() -> Self {
        Self {
            mode: EventMode::Day,
            smart_gap_hours: 3.0,
            smart_distance_km: 30.0,
            auto_name: false,
        }
    }
}

/// Faces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FacesConfig {
    /// Run detection and recognition.
    pub enabled: bool,
    /// Directory with model files (default `<data_dir>/models`).
    pub models_dir: Option<PathBuf>,
    /// Inference engine: `"tract"` (pure Rust, default) or `"ort"` (ONNX Runtime,
    /// needs a build with the `ort` feature and `ort_library`).
    pub engine: FaceEngineKind,
    /// Detector model id (`gallery models list`).
    pub detector: String,
    /// Recogniser model id; changing it re-embeds every face.
    pub recognizer: String,
    /// ONNX Runtime shared library for `engine = "ort"` (else `ORT_DYLIB_PATH`).
    pub ort_library: Option<PathBuf>,
    /// Cosine similarity above which a face is suggested for a person (0…1; default:
    /// the recogniser's catalogue value).
    pub match_threshold: Option<f32>,
    /// Stricter similarity above which a suggestion is confirmed automatically.
    pub auto_confirm_threshold: Option<f32>,
    /// Similarity of an edge in the clustering graph (default: the recogniser's
    /// catalogue value).
    pub cluster_threshold: Option<f32>,
    /// Faces below this quality (0…1) are stored but neither clustered nor matched.
    pub min_quality: f32,
    /// Smallest cluster shown.
    pub min_cluster_size: usize,
    /// Longest side the detector input is scaled to (pixels).
    pub detect_edge: u32,
    /// Minimum detector score (0…1).
    pub detect_score: f32,
}

/// Face inference engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FaceEngineKind {
    /// `tract-onnx`.
    Tract,
    /// ONNX Runtime.
    Ort,
}

impl Default for FacesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            models_dir: None,
            engine: FaceEngineKind::Tract,
            detector: gallery_faces::models::DEFAULT_DETECTOR.to_owned(),
            recognizer: gallery_faces::models::DEFAULT_RECOGNIZER.to_owned(),
            ort_library: None,
            match_threshold: None,
            auto_confirm_threshold: None,
            cluster_threshold: None,
            min_quality: 0.45,
            min_cluster_size: 3,
            detect_edge: 1280,
            detect_score: 0.7,
        }
    }
}

impl FacesConfig {
    /// The recogniser's catalogue thresholds overridden by the configured ones.
    pub fn thresholds(&self) -> gallery_faces::Thresholds {
        let d = gallery_faces::models::find(&self.recognizer)
            .and_then(|m| m.defaults)
            .unwrap_or(gallery_faces::models::RecognizerDefaults {
                match_threshold: 0.42,
                cluster_threshold: 0.48,
            });
        gallery_faces::Thresholds {
            match_threshold: self.match_threshold.unwrap_or(d.match_threshold),
            auto_confirm_threshold: self.auto_confirm_threshold,
            cluster_threshold: self.cluster_threshold.unwrap_or(d.cluster_threshold),
        }
    }

    fn validate(&self) -> Result<(), ConfigError> {
        use gallery_faces::models::{ModelKind, find};
        match find(&self.detector) {
            Some(m) if m.kind == ModelKind::Detector => {}
            _ => {
                return Err(invalid(format!(
                    "faces.detector {:?} is not a catalogued detector",
                    self.detector
                )));
            }
        }
        match find(&self.recognizer) {
            Some(m) if m.kind == ModelKind::Recognizer => {}
            _ => {
                return Err(invalid(format!(
                    "faces.recognizer {:?} is not a catalogued recogniser",
                    self.recognizer
                )));
            }
        }
        let t = self.thresholds();
        for (name, v) in [
            ("faces.match_threshold", t.match_threshold),
            ("faces.cluster_threshold", t.cluster_threshold),
            ("faces.min_quality", self.min_quality),
            ("faces.detect_score", self.detect_score),
        ] {
            if !(0.0..=1.0).contains(&v) {
                return Err(invalid(format!("{name} must be within 0..=1")));
            }
        }
        if let Some(a) = t.auto_confirm_threshold
            && !(t.match_threshold..=1.0).contains(&a)
        {
            return Err(invalid(
                "faces.auto_confirm_threshold must be within match_threshold..=1",
            ));
        }
        if self.min_cluster_size == 0 || !(160..=4096).contains(&self.detect_edge) {
            return Err(invalid(
                "faces.min_cluster_size must be ≥ 1 and faces.detect_edge within 160..=4096",
            ));
        }
        Ok(())
    }
}

/// Worker limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WorkersConfig {
    /// Threads of the job engine's CPU pool and, separately, of upload/import hashing
    /// (default: half the CPUs, at least one, for each).
    pub cpu_threads: Option<usize>,
    /// Concurrent media-worker processes.
    pub media_workers: usize,
    /// Wall-clock limit per media-worker request, seconds, counted from the request
    /// (waiting for a free worker included).
    pub media_worker_timeout_secs: u64,
    /// `RLIMIT_AS` of a media worker, MiB.
    pub media_worker_memory_mb: u64,
    /// `RLIMIT_CPU` of a media worker, seconds.
    pub media_worker_cpu_secs: u64,
    /// Concurrency per job kind (overrides the kind's default; ≥ 1). An unknown kind
    /// stops `gallery serve` at start-up with the list of known kinds.
    pub job_concurrency: BTreeMap<String, usize>,
    /// Media worker executable (default: this `gallery` binary, run as
    /// `gallery media-worker`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_worker_program: Option<PathBuf>,
    /// ffmpeg executable (default: `ffmpeg` on `PATH`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_path: Option<PathBuf>,
    /// ffprobe executable (default: `ffprobe` on `PATH`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffprobe_path: Option<PathBuf>,
    /// `-threads` of every ffmpeg run (1…16).
    pub ffmpeg_threads: u32,
    /// Wall-clock limit of one ffprobe or poster-frame run, seconds.
    pub ffmpeg_timeout_secs: u64,
    /// Concurrent transcodes (each in its own media-worker process).
    pub transcode_workers: usize,
    /// Wall-clock limit of one transcode, seconds (default 6 h: a multi-hour video at
    /// a few times real time). A runaway ffmpeg is killed at this limit.
    pub transcode_timeout_secs: u64,
    /// `RLIMIT_CPU` of a transcoding worker and its ffmpeg, seconds of CPU time (counted
    /// over all ffmpeg threads). Default: `transcode_timeout_secs × ffmpeg_threads`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcode_cpu_secs: Option<u64>,
}

impl WorkersConfig {
    /// The CPU-time limit of a transcoding worker.
    pub fn transcode_cpu_limit(&self) -> u64 {
        self.transcode_cpu_secs.unwrap_or_else(|| {
            self.transcode_timeout_secs
                .saturating_mul(u64::from(self.ffmpeg_threads.clamp(1, 16)))
        })
    }
}

impl Default for WorkersConfig {
    fn default() -> Self {
        Self {
            cpu_threads: None,
            media_workers: 2,
            media_worker_timeout_secs: 300,
            media_worker_memory_mb: 2048,
            media_worker_cpu_secs: 600,
            job_concurrency: BTreeMap::new(),
            media_worker_program: None,
            ffmpeg_path: None,
            ffprobe_path: None,
            ffmpeg_threads: 2,
            ffmpeg_timeout_secs: 600,
            transcode_workers: 1,
            transcode_timeout_secs: 6 * 3600,
            transcode_cpu_secs: None,
        }
    }
}

/// Map tile proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MapConfig {
    /// Upstream tile URL template with `{z}`, `{x}`, `{y}`.
    pub tile_url: String,
    /// Attribution text shown by the web map.
    pub attribution: String,
    /// Tile cache size limit, MiB.
    pub tile_cache_mb: u64,
    /// Highest zoom level requested from the provider.
    pub max_zoom: u8,
    /// `User-Agent` sent to the provider (default: `gallery/<version> (self-hosted photo
    /// server tile cache)`). Must not carry personal data unless the owner wants it to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// Concurrent upstream tile downloads (the OpenStreetMap policy allows 2).
    pub max_concurrent_fetches: usize,
    /// Upstream downloads per minute (token bucket); above it, stale tiles are served
    /// or the request fails with 503.
    pub fetches_per_minute: u32,
    /// Upstream request timeout, seconds.
    pub fetch_timeout_secs: u64,
    /// Largest accepted tile, KiB.
    pub max_tile_kb: u64,
}

impl Default for MapConfig {
    fn default() -> Self {
        Self {
            tile_url: "https://tile.openstreetmap.org/{z}/{x}/{y}.png".into(),
            attribution: "© OpenStreetMap contributors".into(),
            tile_cache_mb: 512,
            max_zoom: 19,
            user_agent: None,
            max_concurrent_fetches: 2,
            fetches_per_minute: 600,
            fetch_timeout_secs: 10,
            max_tile_kb: 1024,
        }
    }
}

/// Uploads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UploadsConfig {
    /// Largest accepted file, MiB.
    pub max_file_mb: u64,
    /// Refuse uploads when the library filesystem has less free space, MiB.
    pub min_free_mb: u64,
    /// Default staging quota per device, MiB.
    pub device_staging_quota_mb: u64,
    /// Upload (and upload token) lifetime, hours.
    pub token_ttl_hours: u32,
}

impl Default for UploadsConfig {
    fn default() -> Self {
        Self {
            max_file_mb: 16 * 1024,
            min_free_mb: 4 * 1024,
            device_staging_quota_mb: 8 * 1024,
            token_ttl_hours: 24,
        }
    }
}

/// Phone sync mapping rules (DESIGN.md §11.3), served by `GET /sync/state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SyncConfig {
    /// Albums map to tags below this root tag.
    pub album_tag_root: String,
    /// Albums become tags (`tag`, default) or events (`event`).
    pub album_mapping: AlbumMapping,
    /// What a phone favourite becomes.
    pub favorite: FavoriteMapping,
    /// Upload hidden assets as hidden media.
    pub upload_hidden: bool,
    /// Screenshot handling.
    pub screenshots: ScreenshotPolicy,
    /// Burst handling announced to clients (`all` frames or `picked_only`).
    pub bursts: BurstPolicy,
    /// Phone deletions move linked media to the trash.
    pub propagate_deletions: bool,
    /// Deletions accepted per `/sync/assets` call.
    pub max_deletions_per_call: u32,
    /// Newly paired devices also get the narrow `people` scope when the pairing
    /// request names no scopes.
    pub people_scope_by_default: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            album_tag_root: "Albums".into(),
            album_mapping: AlbumMapping::Tag,
            favorite: FavoriteMapping::Rating5,
            upload_hidden: false,
            screenshots: ScreenshotPolicy::Include,
            bursts: BurstPolicy::All,
            propagate_deletions: false,
            max_deletions_per_call: 50,
            people_scope_by_default: false,
        }
    }
}

impl SyncConfig {
    /// The wire form of the rules.
    pub fn rules(&self) -> SyncRules {
        SyncRules {
            album_tag_root: self.album_tag_root.clone(),
            album_mapping: self.album_mapping,
            favorite: self.favorite,
            upload_hidden: self.upload_hidden,
            screenshots: self.screenshots,
            bursts: self.bursts,
            propagate_deletions: self.propagate_deletions,
            max_deletions_per_call: self.max_deletions_per_call,
        }
    }
}

/// Backups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BackupConfig {
    /// Snapshot directory (default `<data_dir>/backups`).
    pub dir: Option<PathBuf>,
    /// Local time of the daily snapshot, `HH:MM`.
    pub daily_at: String,
    /// Days to keep snapshots.
    pub retention_days: u32,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            dir: None,
            daily_at: "03:30".into(),
            retention_days: 14,
        }
    }
}

/// Authentication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AuthConfig {
    /// Session idle lifetime, minutes.
    pub session_idle_minutes: u32,
    /// Session absolute lifetime, days.
    pub session_absolute_days: u32,
    /// Window after a strong authentication in which sensitive operations are
    /// allowed, minutes.
    pub reauth_minutes: u32,
    /// Device access-token lifetime, minutes.
    pub device_token_minutes: u32,
    /// Allowed clock skew for DPoP `iat`, seconds.
    pub dpop_skew_secs: u32,
    /// Password pepper key file; the systemd credential name `gallery-pepper` is used
    /// when this is unset and `$CREDENTIALS_DIRECTORY` exists.
    pub pepper_file: Option<PathBuf>,
    /// Key file for encrypting TOTP secrets at rest; the systemd credential name
    /// `gallery-totp-key` is used when this is unset and `$CREDENTIALS_DIRECTORY`
    /// exists.
    pub totp_key_file: Option<PathBuf>,
    /// Require Android Key Attestation / iOS App Attest when pairing.
    pub require_attestation: bool,
    /// Local testing only: let a password alone sign in (accounts without a second
    /// factor) and let setup skip the TOTP code. Refused unless the server listens on
    /// loopback (or a unix socket) with no trusted reverse proxy, so it cannot be
    /// enabled on a server others reach. Turning it off again locks password-only
    /// accounts out until they are reset (`gallery user reset`).
    pub allow_password_only: bool,
    /// Audit-log entries older than this many days are deleted (daily); 0 keeps them
    /// forever.
    pub audit_retention_days: u32,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session_idle_minutes: 7 * 24 * 60,
            session_absolute_days: 30,
            reauth_minutes: 10,
            device_token_minutes: 10,
            dpop_skew_secs: 60,
            pepper_file: None,
            totp_key_file: None,
            require_attestation: false,
            allow_password_only: false,
            audit_retention_days: 365,
        }
    }
}

/// Request admission limits (DESIGN.md §10 "Abuse resistance"), applied to every
/// request before routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    /// Requests per minute and client address (IPv6 per /64; the address after
    /// `tls.trusted_proxies` processing). Above it: `429` + `Retry-After`. 0 disables.
    pub requests_per_minute: u32,
    /// Requests handled at once; more are refused with `503` + `Retry-After`. 0
    /// disables.
    pub max_concurrent_requests: u32,
    /// Requests in progress at once per client address (counted, like the global
    /// cap, until the response body is sent): one client cannot hold the whole global
    /// cap with slow downloads. Above it: `429` + `Retry-After`. 0 disables.
    pub max_concurrent_per_client: u32,
    /// Largest request body, KiB (0: no default limit). Upload chunks (`PATCH /uploads/{id}`) and external
    /// version uploads (`POST /media/{id}/versions`) are exempt: they stream to disk
    /// under their own limits (`uploads.max_file_mb`, quotas, free space).
    pub max_body_kb: u32,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            requests_per_minute: 6000,
            max_concurrent_requests: 512,
            max_concurrent_per_client: 64,
            max_body_kb: 2048,
        }
    }
}

/// Derivative cache (thumbnails, previews, transcodes, face crops under
/// `paths.cache_dir/derivatives`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CacheConfig {
    /// Size budget of the derivative cache, MiB. When new files take the cache above
    /// it, the least recently used files are deleted down to 90 % of it (also checked
    /// at start-up and every 10 minutes by the `cache_eviction` job); `0` disables
    /// eviction (unbounded).
    pub derivatives_mb: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            derivatives_mb: 20 * 1024,
        }
    }
}

/// A path prefix rewrite for the Shotwell importer (`--path-map FROM=TO`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathMapEntry {
    /// Prefix as recorded in Shotwell's database.
    pub from: PathBuf,
    /// Prefix on this server.
    pub to: PathBuf,
}

/// Shotwell import.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ImportConfig {
    /// Path of a **copy** of Shotwell's `photo.db`.
    pub shotwell_db: Option<PathBuf>,
    /// IANA zone the Shotwell library was kept in (required for import).
    pub shotwell_timezone: Option<String>,
    /// Prefix rewrites.
    pub path_map: Vec<PathMapEntry>,
}

/// Development-only switches. Never enable in production.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct DevConfig {
    /// Replace authentication with a stub that treats every request as the admin
    /// (or as described by the `X-Gallery-Dev-Principal` header). Only allowed when
    /// listening on loopback or a unix socket with no trusted reverse proxy, and only
    /// in debug builds; requests carrying proxy forwarding headers are refused.
    pub insecure_stub_auth: bool,
    /// Use cheap Argon2 parameters (tests only; debug builds only).
    pub weak_password_hashing: bool,
}

impl Config {
    /// Reads and validates a configuration file.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        let config: Config = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source: Box::new(source),
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Checks cross-field rules.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let u = &self.public_url;
        if u.scheme() != "https" {
            return Err(invalid("public_url must use https"));
        }
        if u.host_str().is_none_or(str::is_empty) {
            return Err(invalid("public_url needs a host"));
        }
        if u.path() != "/"
            || u.query().is_some()
            || u.fragment().is_some()
            || !u.username().is_empty()
            || u.password().is_some()
        {
            return Err(invalid(
                "public_url must be an origin (no path, query, fragment or credentials)",
            ));
        }
        match &self.tls {
            TlsConfig::Files { cert, key } => {
                if cert.as_os_str().is_empty() || key.as_os_str().is_empty() {
                    return Err(invalid(
                        "tls.cert and tls.key are required in mode = \"files\"",
                    ));
                }
            }
            TlsConfig::Proxy { socket_mode, .. } => {
                if *socket_mode & !0o777 != 0 {
                    return Err(invalid(
                        "tls.socket_mode must be permission bits (at most 0o777)",
                    ));
                }
                if !self.listen.is_local() {
                    return Err(invalid(
                        "tls mode = \"proxy\" requires listen on a loopback address or a unix socket",
                    ));
                }
            }
        }
        for (name, p) in [
            ("paths.data_dir", &self.paths.data_dir),
            ("paths.cache_dir", &self.paths.cache_dir),
            ("paths.trash_dir", &self.paths.trash_dir),
        ] {
            if !p.is_absolute() {
                return Err(invalid(format!("{name} must be an absolute path")));
            }
        }
        if let Some(p) = &self.paths.staging_dir
            && !p.is_absolute()
        {
            return Err(invalid("paths.staging_dir must be an absolute path"));
        }
        if self.library.roots.is_empty() {
            return Err(invalid("library.roots must list at least one directory"));
        }
        if let Some(r) = self.library.roots.iter().find(|r| !r.is_absolute()) {
            return Err(invalid(format!(
                "library root {} must be absolute",
                r.display()
            )));
        }
        if self.library.default_timezone.trim().is_empty() {
            return Err(invalid("library.default_timezone is required"));
        }
        crate::routes::map::tiles::TileTemplate::parse(&self.map.tile_url).map_err(invalid)?;
        self.faces.validate()?;
        // Smart events split on these; the gap becomes milliseconds (i64).
        let e = &self.events;
        if !(e.smart_gap_hours.is_finite()
            && e.smart_gap_hours > 0.0
            && e.smart_gap_hours <= MAX_SMART_GAP_HOURS)
            || !(e.smart_distance_km.is_finite() && e.smart_distance_km > 0.0)
        {
            return Err(invalid(format!(
                "events.smart_gap_hours must be within (0, {MAX_SMART_GAP_HOURS}] and \
                 events.smart_distance_km a positive number"
            )));
        }
        for key in ["{z}", "{x}", "{y}"] {
            if !self.map.tile_url.contains(key) {
                return Err(invalid(format!("map.tile_url must contain {key}")));
            }
        }
        if gallery_db::backup::DailyAt::parse(&self.backup.daily_at, time::UtcOffset::UTC).is_none()
        {
            return Err(invalid("backup.daily_at must be HH:MM (24-hour clock)"));
        }
        if self.workers.cpu_threads == Some(0) {
            return Err(invalid("workers.cpu_threads must be at least 1"));
        }
        if let Some((kind, _)) = self.workers.job_concurrency.iter().find(|(_, n)| **n == 0) {
            return Err(invalid(format!(
                "workers.job_concurrency.{kind} must be at least 1"
            )));
        }
        let w = &self.workers;
        if !(1..=16).contains(&w.ffmpeg_threads) {
            return Err(invalid("workers.ffmpeg_threads must be within 1..=16"));
        }
        if w.ffmpeg_timeout_secs == 0
            || w.transcode_timeout_secs == 0
            || w.transcode_workers == 0
            || w.transcode_cpu_secs == Some(0)
        {
            return Err(invalid(
                "workers.ffmpeg_timeout_secs, transcode_timeout_secs, transcode_workers and \
                 transcode_cpu_secs must be positive",
            ));
        }
        if self.uploads.token_ttl_hours == 0 || self.auth.device_token_minutes == 0 {
            return Err(invalid("token lifetimes must be positive"));
        }
        if self.dev.weak_password_hashing && !cfg!(debug_assertions) {
            return Err(invalid(
                "dev.weak_password_hashing is only available in debug builds",
            ));
        }
        if self.auth.session_idle_minutes == 0
            || self.auth.session_absolute_days == 0
            || self.auth.reauth_minutes == 0
            || self.auth.dpop_skew_secs == 0
        {
            return Err(invalid("auth lifetimes must be positive"));
        }
        if self.auth.allow_password_only {
            let behind_proxy = matches!(
                &self.tls,
                TlsConfig::Proxy { trusted_proxies, trust_unix_socket, .. }
                    if !trusted_proxies.is_empty() || *trust_unix_socket
            );
            if !self.listen.is_local() || behind_proxy {
                return Err(invalid(
                    "auth.allow_password_only requires a loopback/unix listener and no trusted reverse proxy (local testing only)",
                ));
            }
        }
        if self.auth.require_attestation {
            // Accepting the switch without verifying attestation would claim a
            // guarantee the server does not give (docs/PROTOCOL.md §3.2).
            return Err(invalid(
                "auth.require_attestation is not supported yet (key attestation is not implemented)",
            ));
        }
        if self.dev.insecure_stub_auth {
            if !cfg!(debug_assertions) {
                return Err(invalid(
                    "dev.insecure_stub_auth is only available in debug builds",
                ));
            }
            let behind_proxy = matches!(
                &self.tls,
                TlsConfig::Proxy { trusted_proxies, trust_unix_socket, .. }
                    if !trusted_proxies.is_empty() || *trust_unix_socket
            );
            if !self.listen.is_local() || behind_proxy {
                return Err(invalid(
                    "dev.insecure_stub_auth requires a loopback/unix listener and no trusted reverse proxy",
                ));
            }
        }
        Ok(())
    }

    /// The public origin without a trailing slash (`https://host[:port]`).
    pub fn public_origin(&self) -> String {
        self.public_url.as_str().trim_end_matches('/').to_owned()
    }

    /// A valid configuration rooted at `dir` (tests and examples): loopback listener,
    /// proxy mode, `https://gallery.test`.
    pub fn for_tests(dir: &Path) -> Config {
        Config {
            public_url: Url::parse("https://gallery.test").expect("valid literal"),
            listen: Listen::Tcp(SocketAddr::from(([127, 0, 0, 1], 0))),
            tls: TlsConfig::Proxy {
                trusted_proxies: Vec::new(),
                trust_unix_socket: false,
                socket_mode: DEFAULT_SOCKET_MODE,
            },
            paths: PathsConfig {
                data_dir: dir.join("data"),
                cache_dir: dir.join("cache"),
                trash_dir: dir.join("trash"),
                staging_dir: None,
            },
            library: LibraryConfig {
                roots: vec![dir.join("library")],
                directory_pattern: default_pattern(),
                default_timezone: "Europe/Moscow".into(),
                trash_retention_days: default_trash_days(),
                xmp_sidecars: false,
            },
            events: EventsConfig::default(),
            faces: FacesConfig::default(),
            workers: WorkersConfig::default(),
            map: MapConfig::default(),
            uploads: UploadsConfig::default(),
            sync: SyncConfig::default(),
            backup: BackupConfig::default(),
            auth: AuthConfig::default(),
            import: ImportConfig::default(),
            cache: CacheConfig::default(),
            limits: LimitsConfig::default(),
            dev: DevConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_file_parses_and_validates() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/gallery.example.toml");
        let config = Config::load(&path).unwrap();
        assert_eq!(config.public_origin(), "https://photos.example.org");
        assert!(matches!(config.tls, TlsConfig::Proxy { .. }));
        assert!(!config.dev.insecure_stub_auth);
    }

    #[test]
    fn listen_forms() {
        assert_eq!(
            "127.0.0.1:8080".parse::<Listen>().unwrap(),
            Listen::Tcp("127.0.0.1:8080".parse().unwrap())
        );
        assert_eq!(
            "unix:/run/gallery/http.sock".parse::<Listen>().unwrap(),
            Listen::Unix("/run/gallery/http.sock".into())
        );
        assert!("unix:relative.sock".parse::<Listen>().is_err());
        assert!("localhost".parse::<Listen>().is_err());
    }

    #[test]
    fn validation_rules() {
        let dir = Path::new("/srv/gallery");
        let ok = Config::for_tests(dir);
        ok.validate().unwrap();

        let mut c = ok.clone();
        c.public_url = Url::parse("http://photos.example.org").unwrap();
        assert!(c.validate().is_err());

        // Password-only sign-in is for local testing: loopback only.
        let mut c = ok.clone();
        c.auth.allow_password_only = true;
        c.validate().unwrap();
        c.listen = "0.0.0.0:8443".parse().unwrap();
        assert!(
            c.validate().is_err(),
            "allow_password_only on a public listener"
        );

        let mut c = ok.clone();
        c.paths.staging_dir = Some(PathBuf::from("staging"));
        assert!(c.validate().is_err(), "relative paths.staging_dir");
        c.paths.staging_dir = Some(PathBuf::from("/srv/gallery/staging"));
        c.validate().unwrap();

        let mut c = ok.clone();
        c.public_url = Url::parse("https://photos.example.org/gallery").unwrap();
        assert!(c.validate().is_err());

        let mut c = ok.clone();
        c.public_url = Url::parse("https://:secret@photos.example.org").unwrap();
        assert!(c.validate().is_err(), "credentials in public_url");

        let mut c = ok.clone();
        c.listen = Listen::Tcp("0.0.0.0:8080".parse().unwrap());
        assert!(c.validate().is_err(), "proxy mode on a public interface");

        let mut c = ok.clone();
        c.listen = Listen::Tcp("0.0.0.0:443".parse().unwrap());
        c.tls = TlsConfig::Files {
            cert: "/etc/gallery/fullchain.pem".into(),
            key: "/etc/gallery/privkey.pem".into(),
        };
        c.validate().unwrap();
        c.dev.insecure_stub_auth = true;
        assert!(c.validate().is_err(), "stub auth on a public interface");

        let mut c = ok.clone();
        c.dev.insecure_stub_auth = true;
        c.validate().unwrap();
        c.tls = TlsConfig::Proxy {
            trusted_proxies: vec![IpAddr::from([127, 0, 0, 1])],
            trust_unix_socket: false,
            socket_mode: DEFAULT_SOCKET_MODE,
        };
        assert!(c.validate().is_err(), "stub auth behind a reverse proxy");

        let mut c = ok.clone();
        c.faces.auto_confirm_threshold = Some(0.1);
        assert!(c.validate().is_err());

        let mut c = ok.clone();
        c.workers.job_concurrency.insert("geo".into(), 0);
        assert!(c.validate().is_err(), "zero concurrency");
        let mut c = ok.clone();
        c.workers.cpu_threads = Some(0);
        assert!(c.validate().is_err(), "zero CPU threads");
        for bad in [
            -1.0,
            0.0,
            f64::NAN,
            f64::INFINITY,
            MAX_SMART_GAP_HOURS * 2.0,
        ] {
            let mut c = ok.clone();
            c.events.smart_gap_hours = bad;
            assert!(c.validate().is_err(), "smart_gap_hours {bad}");
        }
        for bad in [-1.0, 0.0, f64::NAN, f64::INFINITY] {
            let mut c = ok.clone();
            c.events.smart_distance_km = bad;
            assert!(c.validate().is_err(), "smart_distance_km {bad}");
        }
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let text = r#"
            public_url = "https://a.example"
            listen = "127.0.0.1:1"
            bogus = 1
            [tls]
            mode = "proxy"
            [paths]
            data_dir = "/d"
            cache_dir = "/c"
            trash_dir = "/t"
            [library]
            roots = ["/l"]
            default_timezone = "UTC"
        "#;
        assert!(toml::from_str::<Config>(text).is_err());
        let fixed = text.replace("bogus = 1", "");
        toml::from_str::<Config>(&fixed)
            .unwrap()
            .validate()
            .unwrap();
    }
}

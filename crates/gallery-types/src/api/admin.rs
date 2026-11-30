//! `/admin/*` — user administration, audit log, jobs, status (admin role only).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::auth::UserInfo;
use crate::api::common::Cursor;
use crate::auth::Role;
use crate::example::{Example, example_time};
use crate::ids::{AuditId, DeviceId, JobId, UserId};
use crate::time::Timestamp;

/// A user as seen by an admin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AdminUser {
    /// Public user info.
    pub user: UserInfo,
    /// Disabled users cannot log in; their devices are rejected.
    pub disabled: bool,
    /// Has completed enrolment (an invitation is pending otherwise).
    pub enrolled: bool,
    /// Has a password.
    pub has_password: bool,
    /// TOTP enrolled.
    pub totp_enabled: bool,
    /// Registered passkeys.
    pub passkey_count: u32,
    /// Paired devices.
    pub device_count: u32,
    /// Creation time.
    pub created_at: Timestamp,
}

impl Example for AdminUser {
    fn example() -> Self {
        Self {
            user: UserInfo::example(),
            disabled: false,
            enrolled: true,
            has_password: true,
            totp_enabled: true,
            passkey_count: 2,
            device_count: 1,
            created_at: example_time(-86_400 * 30),
        }
    }
}

/// `POST /admin/users` (requires recent re-authentication): creates a user and an
/// invitation token, redeemed through `/auth/setup/*`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateUserRequest {
    /// Login name (unique, compared case-insensitively).
    pub username: String,
    /// Display name.
    pub display_name: String,
    /// Role.
    pub role: Role,
}

impl Example for CreateUserRequest {
    fn example() -> Self {
        Self {
            username: "ivan".into(),
            display_name: "Иван".into(),
            role: Role::Viewer,
        }
    }
}

/// `POST /admin/users` response (201).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateUserResponse {
    /// The new user.
    pub user: AdminUser,
    /// One-time invitation token for `/auth/setup/begin` (shown once).
    pub invitation_token: String,
    /// Invitation expiry (7 days).
    pub expires: Timestamp,
}

impl Example for CreateUserResponse {
    fn example() -> Self {
        let mut user = AdminUser::example();
        user.user = UserInfo {
            id: UserId(2),
            username: "ivan".into(),
            display_name: "Иван".into(),
            role: Role::Viewer,
        };
        user.enrolled = false;
        user.has_password = false;
        user.totp_enabled = false;
        user.passkey_count = 0;
        user.device_count = 0;
        Self {
            user,
            invitation_token: "INV-8KQ2-ZP4M-77RX".into(),
            expires: example_time(86_400 * 7),
        }
    }
}

/// `PATCH /admin/users/{id}` (requires recent re-authentication). The last admin
/// cannot be demoted or disabled.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateUserRequest {
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// New role (revokes the user's sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    /// Disable or re-enable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

impl Example for UpdateUserRequest {
    fn example() -> Self {
        Self {
            display_name: None,
            role: Some(Role::Editor),
            disabled: None,
        }
    }
}

/// `GET /admin/audit` query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AuditQuery {
    /// Only entries of this user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<UserId>,
    /// Only this action (e.g. `login_failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for AuditQuery {
    fn example() -> Self {
        Self {
            action: Some("login_failed".into()),
            ..Self::default()
        }
    }
}

/// An audit-log entry (newest first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AuditEntry {
    /// Entry id.
    pub id: AuditId,
    /// When.
    pub at: Timestamp,
    /// Acting user, if known.
    pub user_id: Option<UserId>,
    /// Acting device, if any.
    pub device_id: Option<DeviceId>,
    /// Action name: `login`, `login_failed`, `logout`, `passkey_added`,
    /// `device_paired`, `device_revoked`, `role_changed`, `user_created`,
    /// `media_removed`, `trash_purged`, ….
    pub action: String,
    /// Target description (e.g. `user:2`, `media:1201`).
    pub target: Option<String>,
    /// Client IP.
    pub ip: Option<String>,
    /// Whether the action succeeded.
    pub success: bool,
    /// Extra structured data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl Example for AuditEntry {
    fn example() -> Self {
        Self {
            id: AuditId(9001),
            at: example_time(-30),
            user_id: Some(UserId(1)),
            device_id: None,
            action: "device_paired".into(),
            target: Some("device:3".into()),
            ip: Some("192.0.2.10".into()),
            success: true,
            details: None,
        }
    }
}

string_enum! {
    /// Job state (`jobs.state`).
    pub enum JobState {
        /// Waiting for `run_after`.
        Queued => "queued",
        /// Claimed by a worker under a lease.
        Running => "running",
        /// Completed.
        Done => "done",
        /// Gave up after `max_attempts` or a fatal error.
        Failed => "failed",
        /// Cancelled by an admin.
        Cancelled => "cancelled",
    }
}

/// `GET /admin/jobs` query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobsQuery {
    /// Filter by state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<JobState>,
    /// Filter by kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Page size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<Cursor>,
}

impl Example for JobsQuery {
    fn example() -> Self {
        Self {
            state: Some(JobState::Failed),
            ..Self::default()
        }
    }
}

/// Counts per job kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JobKindSummary {
    /// Job kind (e.g. `derivatives`).
    pub kind: String,
    /// Queued.
    pub queued: u64,
    /// Running.
    pub running: u64,
    /// Failed.
    pub failed: u64,
    /// Done (retained rows).
    pub done: u64,
}

impl Example for JobKindSummary {
    fn example() -> Self {
        Self {
            kind: "derivatives".into(),
            queued: 1520,
            running: 4,
            failed: 2,
            done: 21_000,
        }
    }
}

/// A job row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobInfo {
    /// Job id.
    pub id: JobId,
    /// Kind.
    pub kind: String,
    /// Idempotency key, unique per kind.
    pub key: String,
    /// State.
    pub state: JobState,
    /// Priority (higher runs first).
    pub priority: i32,
    /// Attempts so far.
    pub attempts: u32,
    /// Not before.
    pub run_after: Timestamp,
    /// Last error message.
    pub error: Option<String>,
    /// Last state change.
    pub updated_at: Timestamp,
}

impl Example for JobInfo {
    fn example() -> Self {
        Self {
            id: JobId(77),
            kind: "transcode".into(),
            key: "media:1201".into(),
            state: JobState::Failed,
            priority: 0,
            attempts: 5,
            run_after: example_time(-600),
            error: Some("ffmpeg exited with status 1".into()),
            updated_at: example_time(-590),
        }
    }
}

/// `GET /admin/jobs` response: per-kind summary plus one page of matching jobs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobsResponse {
    /// Counts per kind (all kinds, unfiltered).
    pub summary: Vec<JobKindSummary>,
    /// Matching jobs, newest first.
    pub items: Vec<JobInfo>,
    /// Next page.
    pub next: Option<Cursor>,
}

impl Example for JobsResponse {
    fn example() -> Self {
        Self {
            summary: vec![JobKindSummary::example()],
            items: vec![JobInfo::example()],
            next: None,
        }
    }
}

/// Applied migrations of one namespace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SchemaVersion {
    /// Migration namespace (`core`, `auth`, `library`, `faces`).
    pub namespace: String,
    /// Highest applied version.
    pub version: u32,
}

/// `GET /admin/status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ServerStatus {
    /// Server version.
    pub version: String,
    /// Seconds since start.
    pub uptime_s: u64,
    /// Database file size (bytes).
    pub db_size_bytes: u64,
    /// WAL size (bytes).
    pub wal_size_bytes: u64,
    /// Applied schema versions.
    pub schema: Vec<SchemaVersion>,
    /// Media items (not purged).
    pub media_count: u64,
    /// Media items currently offline.
    pub offline_count: u64,
    /// Media items in the trash.
    pub trash_count: u64,
    /// Free bytes on the library filesystem.
    pub library_free_bytes: u64,
    /// Bytes held in upload staging.
    pub staging_bytes: u64,
    /// Last successful backup.
    pub last_backup_at: Option<Timestamp>,
    /// Queued jobs (all kinds).
    pub jobs_queued: u64,
    /// Face pipeline progress (absent when face recognition is disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faces: Option<FacesStatus>,
}

/// Face pipeline progress and counts (`ServerStatus::faces`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FacesStatus {
    /// Whether the face models are loaded (otherwise `faces` jobs wait).
    pub engine_loaded: bool,
    /// Configured detector model id.
    pub detector: String,
    /// Configured recogniser model id.
    pub recognizer: String,
    /// Photos not in the trash.
    pub photos: u64,
    /// Photos scanned with the configured models (backfill progress: `scanned / photos`).
    pub scanned: u64,
    /// Scanned photos whose file could not be decoded.
    pub unreadable: u64,
    /// `faces` jobs queued or running.
    pub jobs_pending: u64,
    /// `faces` jobs that failed permanently.
    pub jobs_failed: u64,
    /// Face rows.
    pub faces: u64,
    /// Faces with an embedding of the configured recogniser.
    pub embedded: u64,
    /// People.
    pub people: u64,
    /// Pending suggestions.
    pub suggestions: u64,
    /// Unnamed clusters.
    pub clusters: u64,
    /// The models the running server has loaded (absent while it has none). They are
    /// picked up without a restart once the configured model files appear and match
    /// their pinned SHA-256 (`gallery models fetch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded: Option<LoadedFaceModels>,
}

/// Face models loaded by the running server (`FacesStatus::loaded`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LoadedFaceModels {
    /// Detector model id.
    pub detector: String,
    /// Recogniser model id (stored with every embedding).
    pub recognizer: String,
    /// When they were loaded.
    pub loaded_at: Timestamp,
}

impl Example for FacesStatus {
    fn example() -> Self {
        Self {
            engine_loaded: true,
            detector: "yunet-2023mar".into(),
            recognizer: "sface-2021dec".into(),
            photos: 22_812,
            scanned: 14_090,
            unreadable: 2,
            jobs_pending: 8_720,
            jobs_failed: 0,
            faces: 31_544,
            embedded: 31_502,
            people: 41,
            suggestions: 312,
            clusters: 187,
            loaded: Some(LoadedFaceModels {
                detector: "yunet-2023mar".into(),
                recognizer: "sface-2021dec".into(),
                loaded_at: example_time(0),
            }),
        }
    }
}

impl Example for ServerStatus {
    fn example() -> Self {
        Self {
            version: "0.1.0".into(),
            uptime_s: 86_400,
            db_size_bytes: 48_000_000,
            wal_size_bytes: 1_200_000,
            schema: vec![
                SchemaVersion {
                    namespace: "core".into(),
                    version: 1,
                },
                SchemaVersion {
                    namespace: "library".into(),
                    version: 1,
                },
            ],
            media_count: 22_923,
            offline_count: 3,
            trash_count: 12,
            library_free_bytes: 412_000_000_000,
            staging_bytes: 0,
            last_backup_at: Some(example_time(-3600 * 5)),
            jobs_queued: 1520,
            faces: Some(FacesStatus::example()),
        }
    }
}

/// `GET /admin/import-report`: the report of the last (non-dry-run) Shotwell import,
/// persisted by `gallery import-shotwell` (DESIGN.md §5, §11.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImportReportResponse {
    /// When the import finished.
    pub finished_at: Timestamp,
    /// The human-readable summary `gallery import-shotwell` printed.
    pub summary: String,
    /// The full report (counts, unmapped rows, missing files, files outside the roots,
    /// repaired tags, …) as written by `--report`.
    pub report: serde_json::Value,
}

impl Example for ImportReportResponse {
    fn example() -> Self {
        Self {
            finished_at: example_time(-86_400),
            summary: "photos: 22812 imported\nvideos: 111 imported\n".into(),
            report: serde_json::json!({"counts": {"photos": 22812, "videos": 111}}),
        }
    }
}

/// `POST /admin/reconcile`: the queued library-tree reconcile job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReconcileResponse {
    /// The reconcile job, due now.
    pub job: JobInfo,
}

impl Example for ReconcileResponse {
    fn example() -> Self {
        Self {
            job: JobInfo {
                id: JobId(3),
                kind: "reconcile".into(),
                key: "tree".into(),
                state: JobState::Queued,
                priority: 0,
                attempts: 0,
                run_after: example_time(0),
                error: None,
                updated_at: example_time(0),
            },
        }
    }
}

//! The route catalogue: every `/api/v1` route with its method, path, auth
//! requirement, DTOs and example. `docs/API.md` is generated from it, and the server's
//! tests check that the router serves exactly these routes with these auth rules.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::api::{
    account, admin, auth, changes, common, devices, events, faces, map, media, people, places,
    rolls, searches, sync, tags, uploads,
};
use crate::auth::{DeviceScope, Role};
use crate::example::Example;

/// HTTP method of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    /// GET.
    Get,
    /// HEAD.
    Head,
    /// POST.
    Post,
    /// PUT.
    Put,
    /// PATCH.
    Patch,
    /// DELETE.
    Delete,
}

impl HttpMethod {
    /// Upper-case method name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// Who may call a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRequirement {
    /// Anyone (the route body carries its own credential, if any).
    Public,
    /// A browser session (any role). Device tokens are rejected.
    Session,
    /// A principal with at least this role; device tokens need the `library` scope
    /// ([`crate::Principal::allows_role`]).
    Role(Role),
    /// A device with this scope, or a browser session of an editor/admin
    /// ([`crate::Principal::allows_scope`]).
    Scope(DeviceScope),
    /// At least this role ([`AuthRequirement::Role`]), or a device holding this
    /// (narrow) scope whose user has that role
    /// ([`crate::Principal::allows_role_or_scope`]).
    RoleOrScope(Role, DeviceScope),
    /// Any device access token (any scope); browser sessions are rejected.
    DeviceToken,
    /// The `Upload-Token` header of the upload in the path; no other credential.
    UploadToken,
    /// A DPoP proof signed by the device key (`DPoP` header); no access token.
    DeviceProof,
}

impl AuthRequirement {
    /// Human-readable form for documentation.
    pub fn describe(self) -> String {
        match self {
            Self::Public => "public".into(),
            Self::Session => "browser session".into(),
            Self::Role(r) => format!("role ≥ {r}"),
            Self::Scope(s) => format!("device scope `{s}` (or session ≥ editor)"),
            Self::RoleOrScope(r, s) => {
                format!("role ≥ {r}, or device scope `{s}` (user role ≥ {r})")
            }
            Self::DeviceToken => "device access token (any scope)".into(),
            Self::UploadToken => "`Upload-Token` header".into(),
            Self::DeviceProof => "DPoP proof of the device key".into(),
        }
    }
}

/// Schema and example accessors of one DTO type.
#[derive(Clone, Copy)]
pub struct TypeDoc {
    /// Schema name of the type.
    pub name: fn() -> Cow<'static, str>,
    /// Adds the type's schema to the generator and returns a reference to it.
    pub schema: fn(&mut SchemaGenerator) -> Schema,
    /// The example value as JSON.
    pub example: fn() -> serde_json::Value,
    /// Checks that the example survives a JSON round trip unchanged.
    pub round_trip: fn() -> Result<(), String>,
}

impl std::fmt::Debug for TypeDoc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&(self.name)())
    }
}

/// The [`TypeDoc`] of `T`.
pub fn type_doc<T: Dto>() -> TypeDoc {
    TypeDoc {
        name: T::schema_name,
        schema: |g| g.subschema_for::<T>(),
        example: || serde_json::to_value(T::example()).expect("examples serialise"),
        round_trip: || {
            let first = serde_json::to_value(T::example()).map_err(|e| e.to_string())?;
            let parsed: T = serde_json::from_value(first.clone()).map_err(|e| e.to_string())?;
            let second = serde_json::to_value(parsed).map_err(|e| e.to_string())?;
            if first == second {
                Ok(())
            } else {
                Err(format!("{first} != {second}"))
            }
        },
    }
}

/// Bounds every documented wire type satisfies.
pub trait Dto: JsonSchema + Example + Serialize + DeserializeOwned {}

impl<T: JsonSchema + Example + Serialize + DeserializeOwned> Dto for T {}

/// A request or response body.
#[derive(Debug, Clone, Copy)]
pub enum Body {
    /// No body.
    None,
    /// `application/json` of this type.
    Json(TypeDoc),
    /// Raw bytes of the given content type(s).
    Binary(&'static str),
}

/// One route.
#[derive(Debug, Clone)]
pub struct RouteSpec {
    /// Method.
    pub method: HttpMethod,
    /// Path below `/api/v1`, with `{param}` placeholders (axum syntax).
    pub path: &'static str,
    /// Who may call it.
    pub auth: AuthRequirement,
    /// Requires a recent re-authentication (`reauth_required` otherwise).
    pub recent_auth: bool,
    /// One-line description.
    pub summary: &'static str,
    /// Query-string parameters.
    pub query: Option<TypeDoc>,
    /// Request body.
    pub request: Body,
    /// Success response body.
    pub response: Body,
    /// Success status code.
    pub status: u16,
    /// Headers and protocol notes.
    pub notes: &'static str,
}

impl RouteSpec {
    fn new(
        method: HttpMethod,
        path: &'static str,
        auth: AuthRequirement,
        summary: &'static str,
    ) -> Self {
        Self {
            method,
            path,
            auth,
            recent_auth: false,
            summary,
            query: None,
            request: Body::None,
            response: Body::None,
            status: 204,
            notes: "",
        }
    }

    fn query<T: Dto>(mut self) -> Self {
        self.query = Some(type_doc::<T>());
        self
    }

    fn req<T: Dto>(mut self) -> Self {
        self.request = Body::Json(type_doc::<T>());
        self
    }

    fn req_binary(mut self, content_type: &'static str) -> Self {
        self.request = Body::Binary(content_type);
        self
    }

    fn resp<T: Dto>(mut self) -> Self {
        self.response = Body::Json(type_doc::<T>());
        if self.status == 204 {
            self.status = 200;
        }
        self
    }

    fn resp_binary(mut self, content_type: &'static str) -> Self {
        self.response = Body::Binary(content_type);
        if self.status == 204 {
            self.status = 200;
        }
        self
    }

    fn created(mut self) -> Self {
        self.status = 201;
        self
    }

    /// `200` without a body (`HEAD`).
    fn ok(mut self) -> Self {
        self.status = 200;
        self
    }

    fn recent(mut self) -> Self {
        self.recent_auth = true;
        self
    }

    fn notes(mut self, notes: &'static str) -> Self {
        self.notes = notes;
        self
    }

    /// `METHOD /path` for messages.
    pub fn label(&self) -> String {
        format!("{} {}", self.method.as_str(), self.path)
    }
}

/// Every route of `/api/v1`, grouped by feature in documentation order.
pub fn routes() -> Vec<RouteSpec> {
    use AuthRequirement::{
        DeviceProof, DeviceToken, Public, RoleOrScope, Scope, Session, UploadToken,
    };
    use HttpMethod::*;

    const VIEWER: AuthRequirement = AuthRequirement::Role(Role::Viewer);
    const EDITOR: AuthRequirement = AuthRequirement::Role(Role::Editor);
    const ADMIN: AuthRequirement = AuthRequirement::Role(Role::Admin);
    let r = RouteSpec::new;

    vec![
        // --- health ---
        r(Get, "/health", Public, "Liveness and version").resp::<common::Health>(),
        // --- auth ---
        r(Get, "/auth/state", Public, "Setup state, current user and offered login methods")
            .resp::<auth::AuthStateResponse>(),
        r(Post, "/auth/setup/begin", Public, "Start first-run setup or an invitation: create the account's first credential")
            .req::<auth::SetupBeginRequest>()
            .resp::<auth::SetupBeginResponse>(),
        r(Post, "/auth/setup", Public, "Finish setup / invitation and log in")
            .req::<auth::SetupFinishRequest>()
            .resp::<auth::LoginResult>()
            .notes("Sets the `__Host-gallery` session cookie."),
        r(Post, "/auth/passkey/login/begin", Public, "Start a passkey login (passwordless, or as second factor with `login_ticket`)")
            .req::<auth::PasskeyLoginBeginRequest>()
            .resp::<auth::CeremonyResponse>(),
        r(Post, "/auth/passkey/login/finish", Public, "Finish a passkey login")
            .req::<auth::CeremonyFinishRequest>()
            .resp::<auth::LoginResult>()
            .notes("Sets the session cookie on `logged_in`."),
        r(Post, "/auth/password/login", Public, "Password step; always answers `second_factor_required`")
            .req::<auth::PasswordLoginRequest>()
            .resp::<auth::LoginResult>()
            .notes("Unknown users and wrong passwords both yield `invalid_credentials` after the same work."),
        r(Post, "/auth/totp/verify", Public, "Second factor: TOTP or recovery code")
            .req::<auth::TotpVerifyRequest>()
            .resp::<auth::LoginResult>()
            .notes("Sets the session cookie on `logged_in`."),
        r(Post, "/auth/logout", Public, "End the session of the cookie (also an expired one); always clears the cookie and site data")
            .notes("Responds with `Clear-Site-Data: \"cache\", \"storage\"` and expires the cookie."),
        // --- account ---
        r(Get, "/account", Session, "Own account").resp::<account::AccountResponse>(),
        r(Patch, "/account", Session, "Change display name or password")
            .req::<account::UpdateAccountRequest>()
            .resp::<account::AccountResponse>()
            .notes("Changing or removing the password needs a recent re-authentication."),
        r(Get, "/account/passkeys", Session, "List own passkeys").resp::<common::Page<account::PasskeyInfo>>(),
        r(Post, "/account/passkeys/begin", Session, "Start registering a passkey")
            .recent()
            .req::<account::PasskeyRegisterBeginRequest>()
            .resp::<auth::CeremonyResponse>(),
        r(Post, "/account/passkeys", Session, "Finish registering a passkey")
            .recent()
            .req::<auth::CeremonyFinishRequest>()
            .resp::<account::PasskeyInfo>()
            .created(),
        r(Delete, "/account/passkeys/{id}", Session, "Remove a passkey").recent(),
        r(Post, "/account/totp/begin", Session, "Start TOTP enrolment")
            .recent()
            .resp::<account::TotpBeginResponse>(),
        r(Post, "/account/totp/confirm", Session, "Confirm TOTP enrolment with a code")
            .recent()
            .req::<account::TotpConfirmRequest>(),
        r(Delete, "/account/totp", Session, "Remove TOTP").recent(),
        r(Post, "/account/recovery-codes", Session, "Regenerate recovery codes (invalidates old ones)")
            .recent()
            .resp::<account::RecoveryCodesResponse>(),
        r(Get, "/account/sessions", Session, "List own sessions").resp::<common::Page<account::SessionInfo>>(),
        r(Delete, "/account/sessions/{id}", Session, "Revoke a session"),
        r(Get, "/account/devices", Session, "List own paired devices").resp::<common::Page<account::DeviceInfo>>(),
        r(Delete, "/account/devices/{id}", Session, "Revoke a device"),
        r(Post, "/account/devices/pairing", Session, "Create a one-time pairing code and QR")
            .recent()
            .req::<account::CreatePairingRequest>()
            .resp::<account::PairingResponse>()
            .created(),
        // --- devices ---
        r(Post, "/devices/pair", DeviceProof, "Register a device key with a pairing code")
            .req::<devices::PairDeviceRequest>()
            .resp::<devices::PairDeviceResponse>()
            .created()
            .notes("Headers: `DPoP: <proof>` signed by `public_key_jwk`. See PROTOCOL.md §Pairing."),
        r(Delete, "/devices/self", DeviceToken, "Revoke the calling device (unpair); its tokens stop working at once")
            .notes("DPoP-authenticated like any device call. Afterwards `POST /devices/token` answers `401 device_revoked`. See PROTOCOL.md §4.1."),
        r(Post, "/devices/token", DeviceProof, "Issue a short-lived DPoP-bound access token")
            .req::<common::Empty>()
            .resp::<devices::DeviceTokenResponse>()
            .notes("Headers: `DPoP: <proof>`. Nonce flow and errors: PROTOCOL.md §Device tokens."),
        // --- admin ---
        r(Get, "/admin/users", ADMIN, "List users")
            .query::<common::PageQuery>()
            .resp::<common::Page<admin::AdminUser>>(),
        r(Post, "/admin/users", ADMIN, "Create a user and an invitation token")
            .recent()
            .req::<admin::CreateUserRequest>()
            .resp::<admin::CreateUserResponse>()
            .created(),
        r(Get, "/admin/users/{id}", ADMIN, "Get a user").resp::<admin::AdminUser>(),
        r(Patch, "/admin/users/{id}", ADMIN, "Change role, name or disabled state")
            .recent()
            .req::<admin::UpdateUserRequest>()
            .resp::<admin::AdminUser>(),
        r(Delete, "/admin/users/{id}", ADMIN, "Delete a user (sessions, devices, credentials)").recent(),
        r(Get, "/admin/audit", ADMIN, "Audit log, newest first")
            .query::<admin::AuditQuery>()
            .resp::<common::Page<admin::AuditEntry>>(),
        r(Get, "/admin/jobs", ADMIN, "Job queue summary and listing")
            .query::<admin::JobsQuery>()
            .resp::<admin::JobsResponse>(),
        r(Get, "/admin/status", ADMIN, "Server, database and storage status").resp::<admin::ServerStatus>(),
        r(Post, "/admin/jobs/{id}/retry", ADMIN, "Re-queue a failed or cancelled job now with a fresh attempt budget")
            .resp::<admin::JobInfo>()
            .notes("`409 conflict` unless the job is `failed` or `cancelled`."),
        r(Post, "/admin/jobs/{id}/cancel", ADMIN, "Cancel a queued job")
            .resp::<admin::JobInfo>()
            .notes("`409 conflict` unless the job is `queued` (a running job finishes its attempt)."),
        r(Post, "/admin/reconcile", ADMIN, "Run the library-tree reconcile now (new files are imported, missing ones marked offline)")
            .resp::<admin::ReconcileResponse>(),
        r(Get, "/admin/import-report", ADMIN, "Report of the last Shotwell import")
            .resp::<admin::ImportReportResponse>()
            .notes("`404 not_found` until `gallery import-shotwell` has run (dry runs are not stored)."),
        // --- media ---
        r(Get, "/media", VIEWER, "List media (filters, sort, keyset pagination)")
            .query::<media::MediaListQuery>()
            .resp::<common::Page<media::MediaSummary>>()
            .notes("Hidden items exist only for administrators: `hidden=true|only` is `403 forbidden` for anybody else (here and on `/media/buckets`, `/media/folders`, `/media/origins`, `/map/clusters`), and every route addressing a hidden item by id answers them exactly as for an id that does not exist."),
        r(Get, "/media/buckets", VIEWER, "Counts per month/day for the timeline scrubber")
            .query::<media::BucketsQuery>()
            .resp::<media::BucketsResponse>(),
        r(Get, "/media/folders", VIEWER, "Directory tree of the library roots with item counts")
            .query::<media::FoldersQuery>()
            .resp::<media::FoldersResponse>()
            .notes("Lists every directory holding media that match the filters, its ancestors and one `\"\"` entry per root; `count` is direct, `total` includes subdirectories. Paths are relative to the root (absolute root paths are never sent). Browse a directory with `GET /media?folder_root=&folder=&subfolders=`."),
        r(Get, "/media/origins", VIEWER, "Where the matching media were imported from, with counts")
            .query::<media::OriginsQuery>()
            .resp::<media::OriginsResponse>()
            .notes("One row per origin with at least one matching item; phone uploads have one row per uploading device (its name, and `revoked` once unpaired; `device: null` for phones whose owner was deleted). List an origin with `GET /media?origin=` (and `origin_device=` for a device). An origin is classified from the item's import roll and Shotwell id: an uploader's roll (`device`, `web`, `cli`) wins, then `shotwell` (a Shotwell roll or id), then `reconcile`, else `other`."),
        r(Get, "/media/tags", VIEWER, "Explicitly attached tags of many media at once")
            .query::<media::MediaTagsQuery>()
            .resp::<media::MediaTagsResponse>(),
        r(Get, "/media/{id}", VIEWER, "Media detail")
            .resp::<media::MediaDetail>()
            .notes("A hidden item is `404 not_found` for anybody but an administrator."),
        r(Patch, "/media/{id}", EDITOR, "Update title, comment, rating, flag, hidden (admin only), time, location, developer, current file")
            .req::<media::UpdateMediaRequest>()
            .resp::<media::MediaDetail>()
            .notes("`hidden` is for administrators only: `403 forbidden` (`details.field = \"hidden\"`) for anybody else."),
        r(Post, "/media/bulk", EDITOR, "Apply one operation to many media")
            .req::<media::BulkRequest>()
            .resp::<common::BulkResult>()
            .notes("`set_hidden` is for administrators only: `403 forbidden` (`details.field = \"op\"`) for anybody else. For them hidden items are `skipped`, like ids that do not exist (as in every selection)."),
        r(Put, "/media/{id}/edits", EDITOR, "Replace the edit state")
            .req::<media::PutEditsRequest>()
            .resp::<media::EditsResponse>(),
        r(Delete, "/media/{id}/edits", EDITOR, "Revert all edits").resp::<media::EditsResponse>(),
        r(Post, "/media/{id}/edits/enhance", EDITOR, "Compute auto-enhance adjustments (not applied)")
            .resp::<media::EnhanceResponse>(),
        r(Post, "/media/{id}/render-preview", EDITOR, "Render an unsaved edit state (JPEG; nothing is stored or cached)")
            .req::<media::RenderPreviewRequest>()
            .resp_binary("image/jpeg")
            .notes("Identical concurrent requests share one render; at most a few renders run at once (`503 derivative_unavailable` with `Retry-After` beyond that). `Cache-Control: no-store`."),
        r(Post, "/media/{id}/versions", EDITOR, "Upload an externally edited version")
            .query::<media::AddVersionQuery>()
            .req_binary("image/* (the file bytes)")
            .resp::<media::MediaFileInfo>()
            .created(),
        r(Post, "/media/{id}/duplicate", EDITOR, "Duplicate a media item (copies the master file)")
            .resp::<media::MediaDetail>()
            .created(),
        r(Post, "/media/trash", EDITOR, "Move media to the trash")
            .req::<common::MediaSelection>()
            .resp::<common::BulkResult>(),
        r(Post, "/media/restore", EDITOR, "Restore media from the trash")
            .req::<common::MediaSelection>()
            .resp::<common::BulkResult>(),
        r(Post, "/media/remove", EDITOR, "Remove media from the library (optionally moving files to the server trash dir)")
            .req::<media::RemoveMediaRequest>()
            .resp::<common::BulkResult>(),
        r(Post, "/media/purge", ADMIN, "Permanently delete trashed media and their files now")
            .recent()
            .req::<common::MediaSelection>()
            .resp::<common::BulkResult>(),
        r(Get, "/media/{id}/thumb/{size}", VIEWER, "Thumbnail, size 256 or 512 (JPEG)")
            .query::<media::DerivativeQuery>()
            .resp_binary("image/jpeg")
            .notes("`Cache-Control: private, max-age=31536000, immutable` when `v` matches `edits_rev`; ETag."),
        r(Get, "/media/{id}/preview", VIEWER, "2048 px preview (JPEG, or WebP when accepted)")
            .query::<media::DerivativeQuery>()
            .resp_binary("image/jpeg | image/webp"),
        r(Get, "/media/{id}/original", VIEWER, "Master file bytes")
            .resp_binary("the master's media type")
            .notes("Supports `Range` (206) and `If-None-Match`."),
        r(Get, "/media/{id}/stream", VIEWER, "Browser-playable video (original or cached H.264/AAC MP4); for a Live Photo its movie")
            .resp_binary("video/mp4 | video/quicktime | video/webm")
            .notes("Supports `Range`. `503 derivative_unavailable` while a transcode is being prepared."),
        r(Get, "/media/{id}/files/{file_id}", VIEWER, "Bytes of one attached file (`files[].id`: Live Photo movie, edited version, RAW development, …)")
            .resp_binary("the file's media type")
            .notes("Supports `Range` (206) and `If-None-Match`; `Content-Disposition: inline`."),
        r(Get, "/media/{id}/download", VIEWER, "Download original or rendered current version")
            .query::<media::DownloadQuery>()
            .resp_binary("the file's media type")
            .notes("`Content-Disposition: attachment; filename*=UTF-8''…`."),
        r(Post, "/media/{id}/faces", EDITOR, "Add a manual face box")
            .req::<faces::CreateFaceRequest>()
            .resp::<faces::FaceInfo>()
            .created(),
        r(Post, "/export", VIEWER, "Export media as a ZIP stream")
            .req::<media::ExportRequest>()
            .resp_binary("application/zip"),
        r(Post, "/export/tickets", VIEWER, "Prepare a ZIP export for a plain browser download")
            .req::<media::ExportRequest>()
            .resp::<media::ExportTicketResponse>()
            .created()
            .notes("The ticket is single-use, valid for 60 s and bound to the calling session or device."),
        r(Get, "/export/tickets/{ticket}", VIEWER, "Stream a prepared ZIP export (redeems the ticket)")
            .resp_binary("application/zip")
            .notes("`404 not_found` for an unknown, used or expired ticket or another caller's. `Content-Disposition: attachment`."),
        r(Get, "/duplicates", VIEWER, "Groups of media with identical content")
            .query::<common::PageQuery>()
            .resp::<common::Page<media::DuplicateGroup>>(),
        // --- events ---
        r(Get, "/events", VIEWER, "List events, newest first (`order=asc`: oldest first)")
            .query::<events::EventListQuery>()
            .resp::<common::Page<events::EventInfo>>(),
        r(Post, "/events", EDITOR, "Create an event from a selection")
            .req::<events::CreateEventRequest>()
            .resp::<events::EventInfo>()
            .created(),
        r(Get, "/events/{id}", VIEWER, "Get an event").resp::<events::EventInfo>(),
        r(Patch, "/events/{id}", EDITOR, "Rename / comment")
            .req::<events::UpdateEventRequest>()
            .resp::<events::EventInfo>(),
        r(Delete, "/events/{id}", EDITOR, "Delete an event (its media become event-less)"),
        r(Post, "/events/merge", EDITOR, "Merge events")
            .req::<events::MergeEventsRequest>()
            .resp::<events::EventInfo>(),
        r(Post, "/events/{id}/split", EDITOR, "Move some media into a new event")
            .req::<events::SplitEventRequest>()
            .resp::<events::EventInfo>()
            .created(),
        r(Post, "/events/{id}/primary", EDITOR, "Set the cover media")
            .req::<events::SetPrimaryRequest>()
            .resp::<events::EventInfo>(),
        // --- tags ---
        r(Get, "/tags", VIEWER, "The whole tag tree (one page, parents first)").resp::<common::Page<tags::TagInfo>>(),
        r(Post, "/tags", EDITOR, "Create a tag (by name+parent or by path)")
            .req::<tags::CreateTagRequest>()
            .resp::<tags::TagInfo>()
            .created()
            .notes("200 with the existing tag when it already exists."),
        r(Patch, "/tags/{id}", EDITOR, "Rename and/or re-parent")
            .req::<tags::UpdateTagRequest>()
            .resp::<tags::TagInfo>(),
        r(Delete, "/tags/{id}", EDITOR, "Delete a tag and its subtree (media are detached)"),
        r(Post, "/tags/merge", EDITOR, "Merge tags")
            .req::<tags::MergeTagsRequest>()
            .resp::<tags::TagInfo>(),
        r(Post, "/tags/{id}/attach", EDITOR, "Attach the tag to media")
            .req::<common::MediaSelection>()
            .resp::<common::BulkResult>(),
        r(Post, "/tags/{id}/detach", EDITOR, "Detach the tag from media")
            .req::<common::MediaSelection>()
            .resp::<common::BulkResult>(),
        // --- searches ---
        r(Get, "/searches", VIEWER, "List saved searches").resp::<common::Page<searches::SavedSearch>>(),
        r(Post, "/searches", EDITOR, "Create a saved search")
            .req::<searches::CreateSearchRequest>()
            .resp::<searches::SavedSearch>()
            .created(),
        r(Get, "/searches/{id}", VIEWER, "Get a saved search").resp::<searches::SavedSearch>(),
        r(Patch, "/searches/{id}", EDITOR, "Update a saved search")
            .req::<searches::UpdateSearchRequest>()
            .resp::<searches::SavedSearch>(),
        r(Delete, "/searches/{id}", EDITOR, "Delete a saved search"),
        // --- rolls ---
        r(Get, "/rolls", VIEWER, "Import rolls, newest first")
            .query::<common::PageQuery>()
            .resp::<common::Page<rolls::ImportRoll>>(),
        // --- people ---
        r(Get, "/people", RoleOrScope(Role::Viewer, DeviceScope::People), "List people")
            .query::<people::PeopleQuery>()
            .resp::<common::Page<people::PersonSummary>>(),
        r(Post, "/people", EDITOR, "Create a person from a cluster or faces")
            .req::<people::CreatePersonRequest>()
            .resp::<people::PersonDetail>()
            .created(),
        r(Get, "/people/{id}", RoleOrScope(Role::Viewer, DeviceScope::People), "Get a person (a `people`-scoped device sees only its own links)").resp::<people::PersonDetail>(),
        r(Patch, "/people/{id}", EDITOR, "Rename, hide, choose cover")
            .req::<people::UpdatePersonRequest>()
            .resp::<people::PersonDetail>(),
        r(Delete, "/people/{id}", EDITOR, "Delete a person (faces become unassigned)"),
        r(Get, "/people/{id}/faces", VIEWER, "Faces of a person, newest first")
            .query::<people::PersonFacesQuery>()
            .resp::<common::Page<faces::FaceInfo>>()
            .notes("Faces on media in the trash are left out. `state` accepts `confirmed`, `manual` and `suggested`."),
        r(Post, "/people/merge", EDITOR, "Merge people")
            .req::<people::MergePeopleRequest>()
            .resp::<people::PersonDetail>(),
        r(Post, "/people/{id}/links", RoleOrScope(Role::Editor, DeviceScope::People), "Link a person to a contact, album or Apple person")
            .req::<people::PersonLink>()
            .resp::<people::PersonDetail>(),
        r(Delete, "/people/{id}/links", RoleOrScope(Role::Editor, DeviceScope::People), "Remove a link of a person")
            .query::<people::PersonLinkQuery>()
            .resp::<people::PersonDetail>(),
        r(Post, "/people/{id}/reference-faces", RoleOrScope(Role::Editor, DeviceScope::People), "Upload a contact photo as a reference face of the person (device only)")
            .query::<sync::ReferenceFaceQuery>()
            .req_binary("image/jpeg")
            .resp::<sync::ReferenceFaceResponse>()
            .created()
            .notes("Body: JPEG, at most 1 MiB and 16 megapixels; decoded only by the media worker. Keyed by (device, `external_id`): sending again replaces the earlier image. See PROTOCOL.md §7.4."),
        r(Get, "/people/contact-matches", RoleOrScope(Role::Viewer, DeviceScope::People), "Proposed person ↔ contact matches from the caller's reference faces")
            .resp::<sync::ContactMatchesResponse>(),
        // --- faces ---
        r(Get, "/faces/clusters", VIEWER, "Unnamed face clusters, largest first")
            .query::<faces::FacesQuery>()
            .resp::<common::Page<faces::FaceCluster>>(),
        r(Get, "/faces/suggestions", VIEWER, "Pending recognition suggestions")
            .query::<faces::FacesQuery>()
            .resp::<common::Page<faces::FaceInfo>>(),
        r(Post, "/faces/{id}/confirm", EDITOR, "Confirm a suggestion (or assign to `person_id`)")
            .req::<faces::ConfirmFaceRequest>()
            .resp::<faces::FaceInfo>(),
        r(Post, "/faces/{id}/reject", EDITOR, "Reject a suggestion (remembered)").resp::<faces::FaceInfo>(),
        r(Post, "/faces/{id}/assign", EDITOR, "Assign to a person")
            .req::<faces::AssignFaceRequest>()
            .resp::<faces::FaceInfo>(),
        r(Delete, "/faces/{id}", EDITOR, "Delete a face"),
        r(Get, "/faces/{id}/crop", VIEWER, "Face crop image (JPEG)").resp_binary("image/jpeg"),
        r(Get, "/faces/clusters/{id}/faces", VIEWER, "Faces of an unnamed cluster, best quality first")
            .query::<faces::ClusterFacesQuery>()
            .resp::<common::Page<faces::FaceInfo>>()
            .notes("`404 not_found` when no unassigned face carries this label (any more)."),
        r(Post, "/faces/clusters/{id}/assign", EDITOR, "Assign a whole cluster to an existing person")
            .req::<faces::AssignClusterRequest>()
            .resp::<faces::AssignClusterResponse>()
            .notes("One transaction. Faces rejected for this person earlier are left unassigned and counted in `skipped_rejected`."),
        r(Post, "/faces/clusters/{id}/dismiss", EDITOR, "Dismiss a cluster (its faces are not clustered again)")
            .resp::<faces::ClusterDismissResponse>()
            .notes("The faces stay unassigned detections (recognition may still suggest a person for them) but are left out of clustering until a new scan replaces them. Undo with `POST /faces/clusters/{id}/restore`."),
        r(Post, "/faces/clusters/{id}/restore", EDITOR, "Undo a cluster dismissal")
            .resp::<faces::ClusterDismissResponse>()
            .notes("Restores the label on the faces that are still unassigned. `404 not_found` when nothing was dismissed under this label."),
        // --- map & places ---
        r(Get, "/map/clusters", VIEWER, "Server-side grid clustering of located media (JSON array)")
            .query::<map::MapClustersQuery>()
            .resp::<Vec<map::MapCluster>>(),
        r(Get, "/map/config", VIEWER, "Tile source and attributions for the web map")
            .resp::<map::MapConfig>(),
        r(Get, "/map/tiles/{z}/{x}/{y}", VIEWER, "Caching map tile proxy")
            .resp_binary("image/png | image/jpeg | image/webp"),
        r(Get, "/places", VIEWER, "Places with media")
            .query::<places::PlacesQuery>()
            .resp::<common::Page<places::PlaceInfo>>(),
        r(Get, "/places/{id}", VIEWER, "Get a place")
            .resp::<places::PlaceInfo>()
            .notes("`404 not_found` for a place no visible media are at (as `GET /places` leaves it out)."),
        r(Get, "/places/search", VIEWER, "Search localities of the embedded geocoder by name (also places without media)")
            .query::<places::PlaceSearchQuery>()
            .resp::<places::PlaceSearchResponse>(),
        // --- uploads ---
        r(Post, "/uploads/check", Scope(DeviceScope::Upload), "What does the server know about these files?")
            .req::<uploads::UploadCheckRequest>()
            .resp::<uploads::UploadCheckResponse>(),
        r(Post, "/uploads", Scope(DeviceScope::Upload), "Start (or restart) a resumable upload")
            .req::<uploads::CreateUploadRequest>()
            .resp::<uploads::CreateUploadResponse>()
            .created()
            .notes("201 `created` carries the `Upload-Token` response header; 200 `known` when the content exists — for a device without the `library` scope that did not create the item, `media_id` is a negative per-link handle. See PROTOCOL.md §6.2."),
        r(Head, "/uploads/{id}", UploadToken, "Current offset of an upload")
            .ok()
            .notes("200, headers `Upload-Offset`, `Upload-Length`, `Cache-Control: no-store`; no body."),
        r(Patch, "/uploads/{id}", UploadToken, "Append bytes at `Upload-Offset`")
            .req_binary("application/offset+octet-stream")
            .notes("Headers: `Upload-Token`, `Upload-Offset`. 204 with the new `Upload-Offset`."),
        r(Post, "/uploads/{id}/finish", UploadToken, "Import a completely received upload (idempotent)")
            .resp::<uploads::FinishUploadResponse>()
            .notes("Headers: `Upload-Token`. A `duplicate` answered to a device without the `library` scope that did not create the item carries a negative per-link handle as `media_id`. See PROTOCOL.md §6.5."),
        r(Delete, "/uploads/{id}", UploadToken, "Discard an unfinished upload and its staged bytes")
            .notes("Headers: `Upload-Token`. The token stops working. `409 conflict` once the upload is being imported or has been imported. See PROTOCOL.md §6.8."),
        // --- sync ---
        r(Post, "/sync/assets", Scope(DeviceScope::Sync), "Per-device delta of phone library state (devices only)")
            .req::<sync::SyncAssetsRequest>()
            .resp::<sync::SyncAssetsResponse>()
            .notes("Devices only: a browser session passes the auth check but is answered `422 validation_failed`. Problems with single items are per-item outcomes (`rejected` with a `reason`), not errors. See PROTOCOL.md §7.2."),
        r(Get, "/sync/state", Scope(DeviceScope::Sync), "Device cursor and mapping rules")
            .resp::<sync::SyncStateResponse>()
            .notes("A browser session (editor) gets `device_id: null`, `cursor: null` and the rules."),
        r(Get, "/changes", VIEWER, "Change-log feed for incremental refresh")
            .query::<changes::ChangesQuery>()
            .resp::<changes::ChangesResponse>()
            .notes("For anybody but an administrator, changes that concern only hidden media (of a hidden item, a face on one, and event, person or place changes caused only by hidden media) are left out, an item (and its faces) becoming hidden reads as `delete` and becoming visible again as `insert` (with an `update` of its event, exactly as for a deleted or a new item); `cursor` still advances past what is left out."),
        r(Get, "/changes/head", VIEWER, "Newest change-log position (where a fresh client starts polling)")
            .resp::<changes::ChangesHead>(),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn routes_are_unique_and_well_formed() {
        let routes = routes();
        let mut seen = HashSet::new();
        for r in &routes {
            assert!(
                seen.insert((r.method, r.path)),
                "duplicate route {}",
                r.label()
            );
            assert!(r.path.starts_with('/'), "{}", r.label());
            assert!(!r.path.ends_with('/'), "{}", r.label());
            if r.method == HttpMethod::Get || r.method == HttpMethod::Head {
                assert!(matches!(r.request, Body::None), "{} has a body", r.label());
            }
            match r.response {
                Body::None if r.method == HttpMethod::Head => {
                    assert_eq!(r.status, 200, "{}", r.label())
                }
                Body::None => assert_eq!(r.status, 204, "{}", r.label()),
                _ => assert_ne!(r.status, 204, "{}", r.label()),
            }
        }
    }

    #[test]
    fn every_route_type_has_schema_and_round_tripping_example() {
        let mut generator = SchemaGenerator::default();
        for r in routes() {
            for doc in [r.query, body_doc(r.request), body_doc(r.response)]
                .into_iter()
                .flatten()
            {
                let _ = (doc.schema)(&mut generator);
                let v = (doc.example)();
                assert!(
                    !v.is_null(),
                    "{}: null example for {}",
                    r.label(),
                    (doc.name)()
                );
                if let Err(e) = (doc.round_trip)() {
                    panic!(
                        "{}: example of {} does not round-trip: {e}",
                        r.label(),
                        (doc.name)()
                    );
                }
            }
        }
    }

    fn body_doc(b: Body) -> Option<TypeDoc> {
        match b {
            Body::Json(t) => Some(t),
            _ => None,
        }
    }
}

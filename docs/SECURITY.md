# Security model

This document describes the security of Gallery **as implemented**. It was checked
against the code on 2026-11-29, not copied from the design, and updated by the
security-hardening package the same day. Where the implementation
differs from `DESIGN.md` §10 or `docs/PROTOCOL.md`, the code is described here and the
difference is listed under [Differences from the design](#differences-from-the-design).
Source references are given as `crate/file`.

Contents:

- [Overview](#overview)
- [Authentication](#authentication)
- [Sessions](#sessions)
- [CSRF](#csrf)
- [Roles](#roles)
- [Phones: pairing, DPoP and upload tokens](#phones-pairing-dpop-and-upload-tokens)
- [Device scopes](#device-scopes)
- [Credential lifecycle](#credential-lifecycle)
- [Rate limits and abuse resistance](#rate-limits-and-abuse-resistance)
- [Transport and TLS modes](#transport-and-tls-modes)
- [Browser hardening](#browser-hardening)
- [Secrets](#secrets)
- [The media-worker sandbox](#the-media-worker-sandbox)
- [The process: systemd unit and container](#the-process-systemd-unit-and-container)
- [Audit log](#audit-log)
- [Threat model](#threat-model)
- [Hardening checklist](#hardening-checklist)
- [Known limitations](#known-limitations)
- [Differences from the design](#differences-from-the-design)

## Overview

One `gallery` process serves the web UI and the API (`/api/v1`). Its trust boundaries
are:

- **Browsers** authenticate with passkeys, or with a password plus TOTP or a passkey,
  and hold a session cookie.
- **Phones** hold a non-exportable P-256 key and prove possession with DPoP on every
  request. They have narrow scopes by default.
- **Media files** (photos, videos, RAW, HEIC) are untrusted input: any paired phone can
  upload. They are parsed and decoded only in a separate, sandboxed `gallery
  media-worker` process and its ffmpeg children, never in the server process.
- **The host**: the server runs as an unprivileged user under a restrictive systemd
  unit. CLI commands open the database directly (there is no admin socket); whoever
  can write `gallery.db` is effectively admin.

There is no public sharing, no federation and no outbound connection except to the
configured map tile server and, on request, `gallery models fetch`.

## Authentication

### First run

- With no admin yet, each start of `gallery serve` issues a one-time **setup token**,
  valid for **one hour** (`SETUP_TOKEN_TTL`; restart for a new one). It never goes
  through the logger or stdout (`gallery-server/setup_token.rs`):
  - with a controlling terminal (started by hand, `docker run -it`) it is written once
    to `/dev/tty`;
  - otherwise (systemd: stdout is the journal, readable by `adm`/`systemd-journal`)
    it is written to `<data_dir>/setup-token`, created `O_EXCL` with mode 0600, and
    only the path is logged. Only the service user (who can write `gallery.db` and is
    therefore admin anyway) and root can read it; the file is removed at the next
    start once setup is complete.
- The token is 160 random bits (base32, 8 groups), stored only as a SHA-256 hash with
  its expiry and compared in constant time. Each start replaces it. Using it is
  single-use inside the transaction that creates the admin; an expired token is
  refused like a wrong one.
- Setup creates the first user as `admin` with one of:
  - a **passkey**: WebAuthn, resident key, user verification required;
  - a **password plus a TOTP app**.
- There are no default credentials. `GET /api/v1/auth/state` publicly reveals whether
  setup is still required.

### Passkeys (primary factor)

- webauthn-rs 0.6. The relying party id is the host of `public_url` and the origin is
  `public_url`.
- Registration requires a resident key. Login rejects any assertion without user
  verification (`gallery-auth/service.rs`).
- A signature-counter regression is recorded in the audit log
  (`passkey_counter_regression`).
- Ceremony state lives in server memory: single use, 5-minute TTL, at most 10 000
  pending. It is lost on restart, so a ceremony in flight then fails with
  `ceremony_expired`.

### Passwords (optional, always with a second factor)

- **Argon2id** v0x13, 64 MiB, 3 passes, 1 lane, 16-byte random salt. The server-side
  **pepper** is the Argon2 secret input, and its version is stored with each hash.
- Hashes are upgraded on the next successful login when the pepper version or the
  parameters changed.
- Policy: ≥ 12 characters, ≤ 1024 bytes.
- A correct password alone never logs in. Without TOTP or a passkey the login fails.
  Otherwise the answer is `second_factor_required` with a login ticket:
  - 5 minutes, 5 attempts, one live ticket per account;
  - bound to the verified password hash.
- Unknown users, disabled users, users without a password and over-long passwords all
  run a dummy Argon2 hash and get the same `invalid_credentials` answer.
- At most 2 Argon2 hashes run at once, with a 10 s queue, then `503` + `Retry-After`.

### TOTP

- RFC 6238: SHA-1, 6 digits, 30 s step, ±1 step tolerance, 160-bit secret.
  Comparisons are constant-time.
- **Step reuse is rejected**: the last accepted step is stored, and it is updated
  atomically, so a code cannot be replayed even concurrently.
- Secrets are encrypted at rest with XChaCha20-Poly1305 when the TOTP key credential is
  loaded. The key is derived from the credential by HMAC-SHA256 with a fixed label.
  Without the key they are stored in plain text, and the server logs a warning at every
  start.

### Recovery codes

- 10 codes of 80 bits each, stored as SHA-256, single use.
- Generating a new set replaces the old one and needs a recent login.
- None are created at setup: generate them in Settings → Security.
- Using one is audited.

### Invitations and account recovery

- `gallery user add|invite` (CLI) and `POST /admin/users` (admin, recent login) issue an
  invitation token. It has the same 160-bit format, is stored hashed, is valid 7 days,
  and is redeemed at `/invite` with a passkey or password + TOTP.
- `gallery user reset <name>` wipes a user's passkeys, password, TOTP and recovery
  codes, revokes their sessions and devices — with the same device cleanup as an
  unpairing (reference faces and their files, person links, upload tokens) — and
  prints a new invitation. Recovery from
  a lost admin is therefore a matter of shell access to the server. Resetting the only
  admin also makes `setup_required` true again, so the next start prints a setup token
  as well.

## Sessions

- **Id**: `gs_` + 256 random bits. Only the SHA-256 of the cookie value is stored.
- **Cookie**: `__Host-gallery=<id>; Max-Age=<absolute lifetime>; Path=/; Secure;
  HttpOnly; SameSite=Lax`. There is no `Domain`. `Lax`, not `Strict`, so links from
  mail or chat open the library.
- **Lifetimes**: idle `auth.session_idle_minutes` (7 days) and absolute
  `auth.session_absolute_days` (30 days). Idle expiry slides at most once a minute and
  never past the absolute limit.
- **Every request** checks that the session is live (not revoked or expired, user
  enabled and enrolled) and reads the user's **current role**. A demotion therefore
  takes effect immediately.
- **Rotation and revocation**:
  - A new login while carrying a session of the same user rotates the session id. A
    cookie of another user is revoked.
  - Changing a user's role, or disabling the user, revokes all their sessions.
  - Changing or removing one's password revokes all other sessions and **rotates the
    current session's id** (new cookie in the same response).
- **Recent authentication**: a full login within `auth.reauth_minutes` (10) is required
  for:
  - adding or removing a passkey;
  - enabling or removing TOTP;
  - regenerating recovery codes;
  - changing the password;
  - creating a phone pairing code;
  - user administration over HTTP (create, change, delete);
  - purging the trash.

  There is no separate re-auth dialog: log in again.
- **Listing and revocation**: Settings → Sessions shows IP and User-Agent; any session
  can be revoked.
- **Logout** revokes the session — also one that already expired — and always clears
  the cookie and sends `Clear-Site-Data: "cache", "storage"`, so the browser drops
  cached private images on every logout path. `POST /auth/logout` is public: without
  a cookie it only clears; with device credentials it is `401`.

## CSRF

The check is a middleware on `/api/v1` (`gallery-server/auth.rs`):

- GET, HEAD and OPTIONS never mutate and are not checked.
- Every other method needs **both**:
  - `X-Requested-With: gallery`;
  - an `Origin` equal to `public_url`.

  Otherwise the request gets `403 csrf_rejected`. Both checks were verified against the
  running server.
- `SameSite=Lax` adds a third layer.
- Requests that carry `Authorization`, `DPoP` or `Upload-Token` are exempt. Such
  requests are **never** authenticated by the cookie ("one credential per request"), so
  a cross-site request cannot borrow the session that way.
- Non-API paths (the web UI) accept only GET and HEAD.

## Roles

- `admin` ≥ `editor` ≥ `viewer`. Viewers read. Editors change the library (media, tags,
  events, people, uploads, removal). Admins also manage users and see `/admin/*`, and
  they are the only ones who can purge.
- **Hidden media** exist only for admins (an admin's device with the `library` scope
  included; jobs and the CLI see everything). Only admins list hidden items
  (`hidden=true|only` on `/media`, `/media/buckets`, `/media/folders`, `/media/origins`
  and `/map/clusters`), hide or unhide them (`PATCH {hidden}`, bulk `set_hidden`); for
  anybody else those are `403 forbidden` with `details.field`, checked before anything
  is read. To anybody else a hidden item does not exist: every by-id route answers
  `404 not_found` byte-identically to an id that does not exist, selections list it
  under `skipped` like a missing id, upload answers carry no id of it (§"Authority
  over items"), listings leave it out, and `/changes` leaves out every change that
  concerns only hidden media (the entry records who may see it: its own inserts,
  updates and deletion, and event, person and place changes caused only by hidden
  media; an event's entry is restricted per event, by the items that changed it; a
  place's own insert is restricted, and the place is announced with a public `insert`
  once, when it first gets a visible item, after every field of that change is
  applied), showing
  the moment an item becomes hidden as its `delete` and the moment it becomes visible
  again as an `insert`. Hiding by `PATCH /media/{id}` or the bulk `set_hidden` writes
  exactly the entries the deletion of a visible item writes, in the same order and
  grouping — per item its faces, then the item; then one update per event, in event
  order — except that an event a deletion empties is deleted, while one whose last
  visible member is hidden stays (with no visible members). A phone sync delta or a
  Shotwell import that hides an item writes the same entries but may write further ones
  in the same transaction (an automatic event re-derived, album links). Unhiding writes
  the same entries read as inserts; a new upload's entries differ (its faces arrive later, from
  the face scan). Rows written before the log recorded visibility are restricted on
  upgrade when their item is hidden then, and every client is made to reload once
  (`reset`). Counts, time spans and covers of events, tags, import rolls,
  places and people never include hidden media, for admins too; `/duplicates` is
  role-aware (a group needs two members the caller may see). One choke point decides:
  `Principal::visibility()` (`All` for admins, `NotHidden` otherwise), a required
  parameter of every library and faces operation a request reaches
  (`media::require_visible`, `split_existing`, `store::require_face_visible`); internal
  jobs pass `All`. The server test `tests/hidden_visibility.rs` checks every route of
  the catalogue (an unclassified route fails it). "Hidden people" (`persons.hidden`) is
  a separate, display-only notion. Residuals: KNOWN-LIMITATIONS.md.
- The last enabled admin cannot be demoted, disabled or deleted.
- The role is read live from the database on every request, for sessions and for
  device tokens.
- Enforcement uses typed extractors on each handler (`RequireRole`, `RequireScope`,
  `RequireRoleOrScope`, `RequireSession`, `RecentAuth`), not a single middleware.
- Public routes: `/api/v1/health`, `/api/v1/auth/state`, the login/setup endpoints and
  the static web UI.

## Phones: pairing, DPoP and upload tokens

### Pairing

1. A logged-in user (recent login required) creates a pairing code:
   - 128 random bits, stored hashed;
   - valid 5 minutes, single use;
   - with scopes no wider than the creator's role allows (`403 forbidden` otherwise):

     | Scope | Least role of the creator |
     |---|---|
     | `people` | viewer |
     | `upload`, `sync` | editor |
     | `library` | admin |

     At request time a device still acts with its user's current role.

   It is shown as a QR code: `gallery-pair:v1?server=<public_url>&code=<code>`.
2. The app creates a P-256 key that cannot be exported:
   - Android Keystore, StrongBox when available;
   - iOS Secure Enclave.

   It sends `POST /devices/pair` with the code, a name, the platform and the public JWK,
   signed with a DPoP proof by that key. Only EC P-256 / ES256 is accepted, and the
   point is validated.
3. The server checks, in order:
   - a per-IP request limit;
   - the proof;
   - that the JWK equals the proof key;
   - per-IP failure back-off;
   - the code;
   - that the user is active;
   - the replay cache;
   - that the key is not already registered (409).

   It then stores the device and consumes the code. Failures are audited as
   `pairing_failed` and count toward the IP back-off.
4. **The key is the long-term credential.** There are no refresh tokens or passwords on
   the phone.

**Key attestation** (Android Key Attestation, iOS App Attest) is **not implemented**:

- The server cannot prove that a key is hardware-backed and does not claim to.
- `auth.require_attestation = true` is rejected at start.

### DPoP (RFC 9449)

Every device request carries a fresh proof (`gallery-auth/dpop.rs`). Checks:

- **Format**: `typ` `dpop+jwt`, `alg` `ES256`, no `crit`, a 64-byte signature. The proof
  is ≤ 4 KiB.
- **`jti`**: ≥ 16 random bytes.
- **Order of checks**: nonce → signature → `htm` equals the method → `htu` →
  `|now − iat| ≤ auth.dpop_skew_secs` (60 s) → `ath` (hash of the access token,
  constant-time) → replay.
- **`htu`** must equal the **configured** `public_url` plus the request path, without
  the query. The Host header and proxy headers are never consulted, so a proxy must not
  rewrite paths.
- **Nonces** (`DPoP-Nonce`): stateless HMAC over a 5-minute time bucket with a
  per-process key, valid 5–10 minutes. Every DPoP response carries the current nonce.
  A restart invalidates all nonces, and clients retry.
- **Replay cache**: a proof's `jti` is remembered for 2 × skew (≥ 120 s), recorded only
  after the key is known to be good. Capacity is 200 000; when full, the request gets
  `429`.
- **Access tokens** (`POST /devices/token`, proof without `ath`):
  - `gat_` + 256 bits, stored hashed;
  - valid `auth.device_token_minutes` (10);
  - bound to the device key: the server compares the stored key thumbprint with the
    proof's in constant time, equivalent to `cnf.jkt`;
  - a revoked device or disabled user gets `device_revoked`.
- **Revocation** (Settings → Paired devices, the app's own `DELETE /devices/self`, or
  `gallery user reset`): deletes the device's tokens, its reference faces (rows and
  files) and person links, and its uploads' tokens. The key can no longer obtain
  tokens, and nothing is written for the device afterwards (see
  [Credential lifecycle](#credential-lifecycle)). There is no admin route to revoke
  *another user's* device. An admin can `gallery user disable|reset` that user
  instead.

### Upload tokens

Uploads are resumable (`POST /uploads` → `PATCH`/`HEAD` → `finish`). Creating an upload
needs normal authentication. It returns an `Upload-Token` header:

- `gut_` + 256 bits, stored as SHA-256;
- valid `uploads.token_ttl_hours` (24);
- sent with `Cache-Control: no-store`.

The token alone authorises `HEAD`, `PATCH`, `finish` and `DELETE` (discard) of **that
upload id**, and nothing else. That is what makes iOS background uploads possible: their headers are
fixed when the task is created. The bytes must match the declared size and SHA-256, so
a leaked token can at most complete that one upload with exactly those bytes. Asking
for the same upload again issues a new token and invalidates the old one. The token
also dies with the authority that issued it (see
[Credential lifecycle](#credential-lifecycle)).

## Device scopes

| Scope | Default | Allows |
|---|---|---|
| `upload` | yes | `/uploads/check` (≤ 500 hashes), creating and resuming its uploads |
| `sync` | yes | `/sync/state`, `/sync/assets` (≤ 1000 assets per call) for media **linked to this device**, within the authority below |
| `people` | no (`sync.people_scope_by_default`) | list people, add or remove **this device's** contact and album links, send contact photos as reference faces (≤ 1 MiB, ≤ 16 MP, ≤ 2000 per device), read contact match proposals |
| `library` | no | everything the owner's role allows, except session-only routes (account, admin changes, purge) |

Without `library` a device cannot read media, originals, thumbnails, the map, tiles or
the change feed. Viewer-level routes require `library` for device callers.

### Authority over items

A device links an item either by uploading it or by presenting the SHA-256 and size
of content that is already there (`known` / `duplicate`). **A link is not ownership.**
One function decides every per-item rule (`gallery-library/sync/authority.rs`,
`created_by`): a device *created* an item when the item's import roll is the
device's.

| What | Item created by this device | Item only linked by this device (`known`/`duplicate`) | Item not linked by this device |
|---|---|---|---|
| `hidden`, `edited` (revert / re-apply), `burst_id`, `taken_at`, `location` via `/sync/assets` | yes, while the item is visible or the device's user is an admin (see below) | refused: outcome `rejected`, reason `not_owner` (final; the link's own fields of the item still apply) | `not_linked` |
| `hidden: true` / `burst_id` in `client_meta` of a `known`/`duplicate` link | applied (never lowered) | ignored | — |
| Album memberships of its link (`albums`, `album_ids`) and the tag attachments they claimed (`sync_tag_claims`) | yes | yes | `not_linked` |
| Moving the item into / out of an album event (`album_mapping = "event"`) | yes | no (membership recorded only) | — |
| Its favourite assertion (`favorite`: raise rating 5 / the flag; lower only what this link raised and no other assertion holds) | yes | yes | `not_linked` |
| Its picked-frame assertion (`burst_picked`, same bookkeeping) | yes | yes | `not_linked` |
| Link records: `cloud_id`, `live_photo_id`, re-key (`replaces_local_id`) | yes | yes | `not_linked` |
| Attach further resources (`edited`, `live_movie`, `alternate`, `attach_to`) | yes | no: the resource becomes a separate item of this device | no (same) |
| Propagated deletion (moves to trash; needs `sync.propagate_deletions`, the app's opt-in, ≤ `max_deletions_per_call`) | yes, if no other device links the item | `ignored` | `not_linked` |
| Told the item's `media_id` | yes | no (see below) | — |

**Hidden items** override this table: once an admin hid an item (web UI, an admin's
device — also an asset it uploads hidden or an item a phone had hidden already —, or
the Shotwell import: `media.hidden_locked`; the upgrade locks every item hidden before
it), a device whose user is not an
admin changes none of its metadata or state, whichever column applies — the creating device's deltas
(deletion included) are ignored and reported `unchanged`; any other device gets the
answer a visible item would get, computed in a savepoint that is rolled back; a further
resource for it is stored and attached as usual (bytes are never refused; the upload's
`client_meta` facts are ignored); a re-key or `cloud_id` leaves its link rows as they
are; the `client_meta` of a
link to it is not applied; a link re-pointed to or away from it changes none of its
tags, events, favourite or flag. An item a non-admin's own phone hid (or that arrived
hidden under `upload_hidden`) stays within that phone's reach, except that it cannot be
unhidden, until an admin hides it too; a provisional item is never merged across the visibility boundary. The
creating device keeps being told its own item's id. Browser uploads of a non-admin
treat a hidden item as absent (`attach_to`, Live Photo pairing by content id).

Browser sessions and `library` devices are not restricted by this table (they act
with their role through the library routes).

### What upload answers disclose

A device without `library` learns nothing about an item it did not create beyond
"these bytes are known":

| Answer | Item created by this device | Any other item |
|---|---|---|
| `POST /uploads/check` → `known` | `{"sha256", "size", "status": "known", "media_id": <id>, "ignored": false}` | `{"sha256", "size", "status": "known", "ignored": false}` |
| `POST /uploads` → `200 known` | `{"state": "known", "media_id": <id>}` | `{"state": "known", "media_id": <handle>}` |
| `finish` → `duplicate` | `{"state": "duplicate", "media_id": <id>}` | `{"state": "duplicate", "media_id": <handle>}` |
| `/sync/assets` results | `media_id` present | no `media_id` |

`<handle>` is an opaque **per-link handle**: a negative integer derived by SHA-256 from
the device id and the link's `local_id` (else the request's SHA-256, or
`upload:<id>` for a finish without `local_id`). It is stable for the link, never a
valid media id, and computed only from values the client itself sent, so it reveals
nothing about the server's item (the existing apps require an integer there and
store it opaquely). `ignored: true` (content a user removed) is still answered, as
it is a fact about the content, not an item.

**Hidden items.** For a hidden item, every caller whose user is not an admin gets the
"Any other item" column — browser sessions and `library` devices included — unless its
own upload created the item (the creating phone is told its own item's id, as its sync
results tell it). A browser session's handle is derived the same way from the user id
(`authority::user_handle`). `finish` reads the uploading user's role when it answers.

**Existence oracle (accepted).** A device can still learn whether content whose bytes
it holds is in the library, through `check`, `POST /uploads` or `finish`. This is
inherent to deduplication. It is accepted rather than rate-limited: SHA-256 cannot be
enumerated, so only targeted probes with a copy of the content are possible, and a
per-device hit/miss limit would not stop a targeted probe while breaking the
legitimate re-link of a whole library after a reinstall. The general per-client
request limit bounds the volume.

### A stolen phone

**What a stolen, unlocked-for-the-thief phone with default scopes can do**, until it is
revoked in Settings → Paired devices:

- upload new photos into the library (the thief's pictures appear in your timeline);
- learn whether content it has a copy of exists in the library (no id, no metadata);
- on items it uploaded itself, unless an admin hid them: hide them, change capture
  time, location, edited state, burst grouping, album tags and favourite (once an admin
  hid an item, a phone whose user is not an admin changes none of its metadata any
  more, though further resources it uploads for it are still stored);
- on content it can present the bytes of: add album tags under `Albums/`, raise the
  favourite mapping (rating 5 or the flag) and the picked-frame flag — and undo only
  those claims of its own;
- trash its own uploads, if deletion propagation is on.

**What it cannot do**:

- read or download the library, or learn any item's id or metadata;
- change anything else of an item it did not upload, attach files to it, or move it
  between events;
- list people, unless it has `people`;
- see other devices' data;
- delete permanently;
- change account security;
- obtain the device key's material (non-exportable);
- keep working after revocation: tokens die at once, access tokens would expire
  within 10 minutes anyway, and a request already in flight writes nothing.

After an app **reinstall** the phone pairs as a new device and re-links its library by
hash: the items its earlier pairing uploaded count as merely linked, so it keeps album
and favourite sync for them but no longer changes their other fields.

## Credential lifecycle

Credentials die with the authority behind them, inside the transaction that ends it,
whatever code path ends it (HTTP, `gallery user …`). The rules are SQLite triggers
(`gallery-server/migrations/phone_people/0002_credential_lifecycle.sql`) plus explicit
checks in the device-writing transactions:

| Event | Effect |
|---|---|
| Device revoked (browser, `DELETE /devices/self`, `gallery user reset`) | in **one transaction** with the revocation: its access tokens and upload tokens die, its reference faces (and their recognition seeds) and person links are deleted; the reference image files are removed right after the commit |
| User disabled, demoted below editor, or credentials reset | every upload token of the user dies (browser and devices); sessions are revoked; device tokens are refused while disabled |
| Any session of a user revoked (logout, session list, password or role change) | the user's browser-issued upload tokens die (uploads are not bound to one session; an interrupted upload is resumed with a fresh token from `POST /uploads`) |
| A request of a device that was revoked after it authenticated | writes nothing: inserts into device-keyed tables (`uploads`, `asset_links`, link albums/state, `sync_albums`, `reference_faces`, `person_links`), device-written link updates and the sync cursor abort with `device_revoked`; `/sync/assets` and reference-face writes check the revocation first in their transaction; the error is `401 device_revoked` |

Upload tokens are additionally checked against the device's revocation at every use.
The import transaction of `finish` re-checks that the device is not revoked (also
for uploads without a `local_id`, which write no device-keyed row) and that the
upload's token was not cleared meanwhile; a placed file whose authority ended is
removed, also by crash recovery, never left for reconcile. `POST /uploads` re-reads
the issuing authority (user enabled, enrolled, editor or more; device not revoked;
browser session not revoked) after it stored a fresh token and clears that token
when the authority ended while the request ran.
Reference-face files are written, replaced and removed under one per-process lock, so
a replace racing a restore of the same contact photo cannot delete the current file;
files no row points to (left by a person delete or merge, whose rows cascade, or by a
crash) are swept shortly after start and daily (`phone_reference_sweep`), sparing
files younger than 10 minutes.

## Rate limits and abuse resistance

`gallery-auth/service.rs`, `ratelimit.rs`:

| Limit | Value |
|---|---|
| Failed logins per account | 5 free, then back-off 2 s·2ⁿ up to 15 min; forgotten after 24 h |
| Failed logins per IP | 20 free, then 1 s·2ⁿ up to 15 min |
| `/devices/pair`, `/devices/token` | 120 requests/min per IP |
| WebAuthn/TOTP ceremony starts | 30/min per IP or user |
| Concurrent password checks | 1 per account, 2 per IP; 2 Argon2 hashes globally |
| Second-factor attempts | 5 per login ticket |
| TLS handshakes (files mode only) | 4096 pending in total, 16 per client, 5 s handshake timeout |
| Requests per client address (`limits.requests_per_minute`) | 6000/min, then `429` + `Retry-After` |
| Requests in progress at once (`limits.max_concurrent_requests`), until the response body is sent | 512, more are shed with `503` + `Retry-After` |
| Requests in progress per client address (`limits.max_concurrent_per_client`) | 64, more get `429` + `Retry-After` (one slow reader cannot hold the global cap) |
| Request bodies (`limits.max_body_kb`) | 2 MiB, on `Content-Length` and while streaming; upload chunks and version uploads exempt; replaces axum's built-in extractor default (0: no default limit) |
| Uploads | `uploads.max_file_mb`, per-device staging quota, free-space floor |

- IPv6 clients are bucketed by **/64**. IPv4-mapped addresses count as IPv4.
- Limiter tables are bounded at 100 000 keys each.
- Answers are uniform for unknown users, wrong passwords, wrong codes and unknown
  pairing codes.
- Every secret comparison is constant-time (`subtle`). Token lookups go by hash.
- Decoding is capped at 200 megapixels and 1 GiB per still image, in the sandboxed
  worker.
- The general limits (`gallery-server/limits.rs`) run before routing, for every
  path including the web UI. The per-client limit keys by the client address after
  `trusted_proxies` processing, so behind an unlisted proxy all clients share one
  budget (the server warns at start when its listener can see no trusted proxy). The
  concurrency cap holds a request's slot until its response body has been sent or
  dropped, so long downloads and streams count. In proxy mode there is no connection admission limit of its own; the
  proxy's limits apply.

## Transport and TLS modes

The server requires an `https` `public_url`. Two modes:

**`proxy`** (recommended: Caddy or nginx terminates TLS):

- The listener must be loopback or a unix socket; config validation refuses anything
  else.
- **Only `X-Forwarded-For`** is read, and only when the peer is in
  `tls.trusted_proxies` (exact IPs; an IPv4-mapped peer matches its IPv4 entry) or,
  with `tls.trust_unix_socket = true`, is a peer of the unix listener. Nothing is
  trusted implicitly — not loopback, not the unix socket; with neither configured
  every client appears with the proxy's address and the server warns at start.
- A unix listener's socket file gets `tls.socket_mode` (default `0o660`) after
  binding, independent of the process umask, so a proxy in the service group can
  connect.
- The client address is the rightmost entry that is not a trusted proxy (verified: a
  `198.51.100.1, 203.0.113.9` header from the proxy records `203.0.113.9`). Forwarded
  headers from untrusted peers are ignored.
- `X-Forwarded-Proto`, `X-Forwarded-Host`, `Forwarded` and `X-Real-IP` are never used.
  Scheme, host and origin always come from `public_url`, for WebAuthn, CSRF and DPoP
  alike.
- The client address is used for rate limits, the audit log and the session list. It
  is never used for authorisation.

**`files`** (the server terminates TLS):

- rustls (ring), TLS 1.3 and 1.2, ALPN `http/1.1` only (HTTP/2 is off: not enabled by
  this package, see [Known limitations](#known-limitations)).
- The certificate and key are re-read when they change (polled every 60 s) or on
  SIGHUP to the main process. A broken new certificate keeps the old one.
- Forwarded headers are never trusted.
- The handshake admission limits above apply.

Neither mode has built-in ACME, a self-signed mode or certificate pinning. Browsers and
apps use system trust. The Android app disables cleartext traffic.

## Browser hardening

Every response carries (`gallery-server/security.rs`; verified on a running server):

```
Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self';
  img-src 'self' blob:; media-src 'self' blob:; connect-src 'self'; font-src 'self';
  worker-src 'self'; manifest-src 'self'; object-src 'none'; base-uri 'none';
  form-action 'self'; frame-ancestors 'none'
Strict-Transport-Security: max-age=63072000; includeSubDomains
X-Content-Type-Options: nosniff
Referrer-Policy: no-referrer
X-Frame-Options: DENY
Cross-Origin-Opener-Policy: same-origin
Cross-Origin-Resource-Policy: same-origin
Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()
Cache-Control: no-store                       (default)
```

- **No inline script or style.** The web UI is plain ES modules with no third-party
  code except vendored Leaflet.
- **Map tiles** come through the server's caching tile proxy, so `img-src` stays
  `'self'` and the tile provider never sees the client or the viewed places. The tile
  URL template is validated at start: https only (http only for loopback), fixed host,
  `{z}/{x}/{y}` once each, no credentials. The proxy follows no redirects and accepts
  only PNG/JPEG/WebP within `map.max_tile_kb`.
- **Media responses** have explicit content types:
  - originals: `Cache-Control: private, max-age=3600`;
  - versioned derivatives: `private, max-age=31536000, immutable`;
  - exports: `private, no-store`;
  - originals are served `inline` and downloads as `attachment`, with an RFC 8187
    file name.
- No tokens in URLs.

## Secrets

| Secret | Protects | Source | Without it |
|---|---|---|---|
| `gallery-pepper` | password hashes against offline guessing from a stolen database or backup | systemd credential `$CREDENTIALS_DIRECTORY/gallery-pepper`, or `auth.pepper_file` | warning at start; hashes have no pepper |
| `gallery-totp-key` | TOTP secrets at rest | `$CREDENTIALS_DIRECTORY/gallery-totp-key`, or `auth.totp_key_file` | warning; stored in plain text |

- The shipped unit loads both with `LoadCredentialEncrypted=` (systemd ≥ 250). systemd
  decrypts them into a ramfs that only the service can read.
- An explicitly configured file that cannot be read stops the server.
- At start, `check_secrets` **refuses to run** in either of these cases:
  - a stored password hash uses a pepper version that is not loaded;
  - a TOTP secret is encrypted but no TOTP key is loaded.

  Users are therefore never silently locked out.
- The pepper is versioned: append a new version, and hashes are upgraded at the next
  login.
- A key file stored next to the database would add nothing, so the documentation
  recommends credentials. The configuration does not forbid such a file.
- Key material never appears in `Debug` output or logs. Internal errors are logged
  server-side, and clients get only `internal`.
- Session ids, access tokens, upload tokens, pairing codes, invitation and setup tokens
  and recovery codes are all stored as SHA-256 hashes, never in plain text.

## The media-worker sandbox

All parsing and decoding of uploaded or library files happens in `gallery media-worker`
processes (default 2), spawned by the server, and in the ffmpeg/ffprobe processes they
spawn (`gallery-media/sandbox.rs`, `client.rs`, `ffmpeg.rs`). The server process only
hashes and copies bytes.

**The server side of the boundary:**

- Each worker starts with a cleared environment: only `PATH` and `MALLOC_ARENA_MAX`.
- Each worker runs in its own process group. On a request timeout
  (`workers.media_worker_timeout_secs`, 300 s), a crash, a protocol error, a cancelled
  request or shutdown, the whole group (worker + ffmpeg) gets SIGKILL.
- A worker retires itself after using half of its CPU budget. Protocol frames are
  ≤ 16 MiB.
- Input paths must be absolute without `..`. Outputs must lie under the worker's write
  directory.

**What the worker applies to itself** before handling any request (each layer is
best-effort and reported):

| Layer | Setting |
|---|---|
| rlimits | `RLIMIT_AS` = `workers.media_worker_memory_mb` (2048 MiB); `RLIMIT_CPU` = `workers.media_worker_cpu_secs` (600 s, hard +5 s); `RLIMIT_CORE` = 0; `RLIMIT_NOFILE` = 256 |
| `no_new_privs` | set |
| Landlock (requests ABI 10) | read-only on the library roots (also companion roots registered by the Shotwell import), staging and `<data_dir>/companions`; read+execute on `/usr /lib* /bin /sbin` and ffmpeg's directory; under `/etc` read-only on exactly `ld.so.cache`, `ld.so.preload`, `gcrypt/fips_enabled`, `gcrypt/hwf.deny`, `gnutls/config`, `selinux/config`, `localtime` (what ffmpeg/ffprobe open, measured with `strace`); full access only beneath `<cache_dir>/derivatives/tmp`; `/dev/null`, `/dev/zero`, `/dev/urandom`, `/sys/devices/system/cpu`; no TCP bind/connect, abstract-socket and signal scoping (where the kernel supports them) |
| seccomp | `socket()` in every family → EPERM; `clone` with any namespace flag → EPERM; ~50 kernel-attack-surface calls → EPERM (ptrace, bpf, mount family, io_uring, keyctl, unshare, setns, perf_event_open, …); `clone3` → ENOSYS |

**ffmpeg** is run with:

- a fixed argument vector and no shell: `-nostdin -hide_banner -loglevel error
  -protocol_whitelist file,pipe -threads N` (`workers.ffmpeg_threads`, default 2), with
  `file:`-prefixed paths;
- environment `LC_ALL=C`;
- bounded stdout/stderr and a wall-clock timeout (`workers.ffmpeg_timeout_secs`, 600 s,
  for probes and poster frames). Transcodes run in separate workers with their own
  limits (`workers.transcode_timeout_secs`, 6 h, and `transcode_cpu_secs`).

**Degradation modes.** No layer is fatal. Each missing one is logged as `media worker
sandbox degraded: …`:

- **Old kernel** (Landlock ABI < 10): "landlock only partially enforced". The
  filesystem rules hold, but some network/scoping rules are missing. This is normal on
  current kernels; it was seen on 6.8.
- **No Landlock at all** (kernel < 5.13, or disabled), **or a systemd/Docker seccomp
  policy that blocks `landlock_*` or `seccomp()`**: "landlock not supported" or
  "seccomp: Operation not permitted". The worker then runs with rlimits and
  `no_new_privs` only. Verified: under a plain `SystemCallFilter=@system-service` on
  systemd 249, the worker loses both layers. With the shipped unit's explicit
  `landlock_* seccomp` additions it keeps them.

Residual weaknesses:

- While Landlock is enforced, nothing under `/etc` beyond the seven files above is
  readable by the worker: not `gallery.toml`, not a TLS key under `/etc/gallery/tls`,
  not a `pepper_file` (`gallery-media/tests/worker.rs`
  `sandbox_hides_etc_except_the_loader_files`); systemd credentials under
  `/run/credentials` (`/run/secrets` in Docker) are not readable either. A key file
  inside a library root or staging would be, so keep keys out of them. In the
  degraded modes below everything the `gallery` user can read is readable, since the
  worker runs as the same user. A compromised decoder can still embed what it can
  read in a derivative it writes.
- Paths are checked beneath the root by the server and then handed to the worker by
  name, not by file descriptor. A race that swaps a path component between check and
  use is not prevented (recorded, not fixed: it needs fd passing in the worker
  protocol).

## The process: systemd unit and container

`deploy/gallery.service` (details and reasons in its comments):

- dedicated `gallery` user, `NoNewPrivileges`;
- `ProtectSystem=strict`, with writes only to `/var/lib/gallery`, `/var/cache/gallery`,
  `/run/gallery` and the library (`ReadWritePaths=`);
- `ProtectHome=yes`, or, for a library under /home, `ProtectHome=tmpfs` plus
  `BindPaths=` of just the library (`deploy/systemd/home-library.conf`);
- `PrivateTmp`, `PrivateDevices`, `PrivateIPC`;
- protected kernel tunables, modules, logs, clock, hostname and cgroups;
- `ProtectProc=invisible`, `ProcSubset=pid`;
- `RestrictNamespaces`, `RestrictRealtime`, `RestrictSUIDSGID`, `LockPersonality`,
  `MemoryDenyWriteExecute`;
- **empty capability bounding set**. The `tls-files.conf` drop-in adds only
  `CAP_NET_BIND_SERVICE`;
- `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`;
- `SystemCallFilter=@system-service` plus the worker's Landlock/seccomp calls, minus
  `@privileged @mount @debug …`, with `SystemCallErrorNumber=EPERM`;
- `UMask=0027` (the unix socket gets `tls.socket_mode` regardless);
- key material via `LoadCredentialEncrypted=`.

`systemd-analyze security` rated the equivalent user-mode transient unit **1.6 (OK)** on
the development machine. The remaining exposure is network access, which a server
needs, and `@resources`, which the worker needs for its rlimits.

The container (`deploy/Dockerfile`, `compose.yaml`; **not built or run here**):

- non-root uid 10001;
- read-only root file system, `cap_drop: ALL`, `no-new-privileges`;
- the plain-HTTP port reachable only inside the network namespace shared with Caddy.

## Audit log

`audit_log` table, readable by admins at `GET /api/v1/admin/audit` (filters: user,
action) and in the web admin UI. Each row records time, user, device, action, target,
client IP, success and details.

Recorded actions:

- `login`, `login_failed`, `logout`;
- `setup_completed`, `invitation_redeemed`;
- `passkey_added`, `passkey_removed`, `passkey_counter_regression`;
- `password_changed`, `totp_enabled`, `totp_removed`;
- `recovery_codes_regenerated`, `recovery_code_used`;
- `session_revoked`;
- `pairing_created` (with the scopes), `device_paired`, `pairing_failed`,
  `device_revoked`;
- `user_created`, `role_changed`, `user_disabled`, `user_enabled`, `user_deleted`,
  `invitation_reissued`, `user_reset` (CLI actions have no actor);
- `media_trashed`, `media_restored`, `media_removed`, `media_purged` (with the
  acting user or device and up to 100 ids), `trash_retention_purged` (the automatic
  retention purge; no actor), `device_deletion_propagated`.

Not recorded:

- edits to metadata;
- reads, including reads of the audit log itself.

Retention: entries older than `auth.audit_retention_days` (default 365; 0 keeps them
forever) are deleted by the housekeeping task every 10 minutes. Failed
unauthenticated attempts add rows, at a rate bounded by the back-off and the
per-client request limit.

## Threat model

| Attacker | Goal | What protects | Residual risk |
|---|---|---|---|
| Internet scanner / password sprayer | log in | Passkeys first. Passwords need a second factor, Argon2id + pepper, per-account and per-IP back-off, uniform answers, a per-client request limit and a concurrency cap. | Anyone who knows a username can lock it out for up to 15 min. |
| Phisher | steal a login | Passkeys are origin-bound (WebAuthn RP id = `public_url` host). | A user with a password + TOTP can be phished in real time; prefer passkeys. |
| Malicious website (CSRF) | act with the victim's session | `Origin` check + `X-Requested-With` + `SameSite=Lax` + `__Host-` cookie. Device-auth requests ignore cookies. | — |
| XSS via metadata (titles, tags, file names) | run script in the UI | Strict CSP without inline script, DOM building without `innerHTML` of user data (web client design), `nosniff`, explicit media types. | A CSP bypass would need a same-origin script; none is served from user content. |
| Thief of an unlocked phone | read, alter or delete the library | Default scopes `upload`+`sync` cannot read; full sync authority only over items the phone uploaded; on content it can present the bytes of only its own album/favourite/picked claims; no ids or metadata disclosed; deletions only trash own uploads, opt-in, capped; non-exportable key; revocation kills every token and in-flight write. | Can upload junk, alter its own uploads, add album tags / favourite marks to content it has a copy of, and learn whether such content exists, until revoked. |
| Attacker with a copy of a phone's app data | impersonate the phone | The key never leaves the Keystore/Secure Enclave, and every request needs a fresh DPoP proof with a server nonce. | No attestation: the server cannot verify the key is hardware-backed. |
| Network attacker | intercept or tamper | TLS with a publicly trusted certificate, HSTS (2 years), no cleartext in the apps, DPoP binds tokens to the key and URL. | Proxy-to-server traffic on loopback is plain HTTP (local only by design). |
| Leaked upload token (logs, iOS system queue) | inject content | Scoped to one upload id, fixed size and SHA-256; 24 h; dies with device revocation, user disable/demotion/reset and (browser tokens) logout. | The attacker can only finish that exact file. |
| Malicious media file (from any paired phone or dropped into the tree) | code execution, file theft, DoS | Separate worker process: rlimits, Landlock (no `/etc` beyond the loader files), seccomp (no sockets, no namespaces), `no_new_privs`, timeouts, process-group kill, pixel caps; then the systemd sandbox around everything. | A decoder exploit can read the library and system libraries and write derivatives; it costs one job, not the server. Degraded on kernels or seccomp policies without Landlock. |
| Thief of a backup or of `gallery.db` | recover passwords and TOTP seeds, read curation | Argon2id + pepper not stored in the database; TOTP secrets encrypted with a key not in the database; all tokens stored hashed. | Curation metadata, user names, face embeddings and place data are readable. Without credentials configured, the protection is gone. |
| Local user on the server | read photos or the database, take over setup | Unit `UMask=0027`, mode-0750 data directories, credentials in a private ramfs, setup token in a 0600 file (not the journal) and valid 1 h. | Library files are as private as their file-system permissions. Anyone who can write `gallery.db` or run the CLI as `gallery` is admin. |
| Compromised reverse proxy | spoof client IPs, read traffic | Only listed proxies' `X-Forwarded-For` is read; the client IP is used only for limits and audit. | Full access to traffic; the proxy is part of the TCB. |
| Process on the host connecting to the plain-HTTP listener | spoof client IPs | Loopback and unix-socket peers are not trusted implicitly; a listed proxy address must be the proxy's. | A local process can connect to a loopback listener like any client (it still needs credentials). |
| Tile provider | learn which places you look at | Server-side tile proxy and cache with a fixed User-Agent. | It sees the server's IP and the tiles fetched, not the user. |

## Hardening checklist

- [ ] Release build, never a debug build (`dev.*` switches are refused only in release).
- [ ] `public_url` is the final name; the certificate is publicly trusted.
- [ ] `tls.mode = "proxy"` with `listen = "127.0.0.1:…"` and an **explicit**
      `trusted_proxies` (not empty; no start-up warning about it), or a unix listener
      with `trust_unix_socket = true` and the proxy in the `gallery` group, or `files`
      mode with the `tls-files.conf` drop-in.
- [ ] The proxy overwrites `X-Forwarded-For` (`$remote_addr` in nginx; Caddy does this
      by default) and does not rewrite paths.
- [ ] `deploy/gallery.service` installed unmodified except paths. The journal shows
      neither `no password pepper configured` nor `media worker sandbox degraded:
      landlock not supported`/`seccomp`.
- [ ] Pepper and TOTP key loaded as credentials (encrypted on systemd ≥ 250), with an
      offline plaintext copy.
- [ ] `/etc/gallery` and `gallery.toml` not writable by `gallery`; the TLS key (files
      mode) readable only by root and the `gallery` group.
- [ ] Admin enrolled with a passkey, a second passkey or hardware key added, recovery
      codes generated and stored offline.
- [ ] No other users with `admin`; viewers for family members who only look.
- [ ] Phones paired with default scopes. `library` (admins only) only if the app
      really needs to browse; `sync.propagate_deletions` left `false` unless wanted.
- [ ] First-run setup done promptly; no `setup-token` file left in the data directory.
- [ ] Off-machine backups of the snapshots, `companions/`, the library and the key
      material, with a restore rehearsed (OPERATIONS.md).
- [ ] CLI used only as `sudo -u gallery`; shell access to the server treated as admin
      access.
- [ ] Unused paired devices and old sessions revoked; the audit log reviewed now and
      then (`Admin → Audit`).
- [ ] Kernel with Landlock (≥ 5.13; newer is better). Distribution updates applied
      (ffmpeg, libde265 and libheif are parsers of untrusted input).

## Known limitations

Open items in the implementation that matter for security or that the documentation
must not present as working. The complete list of open items, accepted risks and
unverified parts is [`KNOWN-LIMITATIONS.md`](KNOWN-LIMITATIONS.md).

**Authentication and sessions**

- Key attestation for phones is not implemented (config refuses to enable it).
- A browser-issued upload token is not bound to one session: revoking *any* session
  of the user (logout elsewhere, the session list) ends all of that user's browser
  upload tokens. Interrupted uploads are resumed with a fresh token.
- There is no admin HTTP route to revoke another user's device. Use `gallery user
  disable|reset`.
- A device whose user is demoted keeps its scopes; it acts with the lower role (a
  `library` device of a former admin keeps library access at the new role).

**Device scope**

- A device can learn whether content it has a copy of is in the library (accepted;
  see [What upload answers disclose](#what-upload-answers-disclose)), and can add its
  own album tags / favourite / picked-frame claims to such content.
- After an app reinstall the phone is a new device: items its old pairing uploaded
  are "merely linked" for it (album and favourite sync only).

**Network and limits**

- In proxy mode, a missing or unparsable `X-Forwarded-For` (for example `ip:port`)
  collapses clients into the proxy's own bucket, or `ip:unknown` on a unix socket.
- One IPv6 /48 can fill the global TLS admission cap in files mode, since the per-peer
  limit is per /64 (below-threshold review note). No header-read timeout is configured
  (`axum::serve` sets no hyper timer), so slow-header clients are not cut off by the
  server; a reverse proxy in front avoids both.
- HTTP/2 is off in files mode (not enabled: the files mode is meant for small
  deployments, and HTTP/1.1 keeps one request per connection under the handshake
  admission limits).

**Sandbox**

- Paths are passed to the worker by name after a beneath-root check, not as file
  descriptors (recorded, rejected for now).
- Face detection and embedding run in the server process (on pixels the worker
  decoded), not in the worker (accepted; KNOWN-LIMITATIONS.md).

**Audit and data handling**

- CLI commands write the database directly, so file permissions are the only access
  control for local administration (no admin socket, by design: DESIGN.md §4.1).
- Purged content is remembered as "do not re-import" forever, with no way to undo.
- The derivative cache (decoded previews of everything) is not encrypted. It is as
  sensitive as the library.

**Unverified**

- The Android app (incl. the Magisk system install) and the iOS app have not run on
  phones. Keystore/StrongBox and Secure Enclave key properties are as documented by the
  platforms, not tested.
- libheif with real HEVC codecs. The ffmpeg fallback is what has been exercised.
- `cargo test --release` (the harness turns the dev stub and weak hashing off in
  release builds; tests that rely on the stub fail there).

## Differences from the design

Every difference found by the audit is either fixed in the code or resolved by
changing `DESIGN.md` / `docs/PROTOCOL.md` to match, for the stated reason:

1. **Trusted proxies** — fixed. `X-Forwarded-For` is read only from listed proxies
   (and unix-socket peers only with `trust_unix_socket`); loopback is not trusted
   implicitly. `X-Forwarded-Proto` is not honoured: the `config.rs` comment was
   corrected and DESIGN.md §10 now says scheme/host/origin always come from
   `public_url`, because a configured origin is safer than a header and needs no
   proxy cooperation.
2. **Authorisation** is per-handler extractors — DESIGN.md §10 changed to match,
   because typed extractors per route, checked against the catalogue by
   `routes_contract.rs`, enforce the same rule with less room for a route to slip
   through a path-based middleware.
3. **Attestation** — DESIGN.md §10 changed to "not implemented in v1, refused when
   enabled", because claiming an optional check that does not exist would mislead.
4. **Device scope** — fixed: full authority only over items the device created, link-
   owned claims only on known content, no ids disclosed (above). The `library` and
   `people` scopes and the pairing role matrix are now in DESIGN.md §10 and
   PROTOCOL.md §3.1/§5, because they exist and are needed by the apps.
5. **CSP** `blob:`, `X-Frame-Options`, `Permissions-Policy` — DESIGN.md §10 changed to
   match, because the client builds blob URLs for edited previews and the extra
   headers only harden.
6. **Recent authentication** covers more than DESIGN listed — DESIGN.md §10 changed
   to list passkey removal, TOTP, recovery codes and password changes, because those
   are as sensitive as adding a passkey.
7. **Rate limits** — fixed: per-client request limit, concurrency cap and an explicit
   body-size default (`[limits]`).
8. **Audit** — fixed: trash moves, restores and retention purges are recorded; the
   log has a retention setting.
9. **Session rotation on privilege change** — fixed for password changes (the current
   session id rotates); role changes and disabling revoke the target's sessions,
   which DESIGN.md §10 now states (revocation is stronger than rotation).
10. **Admin unix socket** — DESIGN.md §4.1/§12 changed to the direct-database CLI with
    its safety argument, and the dead `admin_socket()` was deleted, because the
    socket would add a second privileged interface for no gain while the server keeps
    no state the CLI could contradict; the one unsafe case (migrating under a running
    server) is refused (`gallery-server/instance.rs`): the server holds
    `<data_dir>/server.lock` from before it opens the database, and a CLI command
    that would migrate takes the same lock through its open and also refuses while a
    `gallery import` (or an older server) holds an ingest instance lock.
11. **Setup finish route** `POST /auth/setup` — DESIGN.md §9.1 changed to match (the
    route is frozen in the API catalogue).
12. **Setup token** — fixed: bounded to one hour, shown on the controlling terminal or
    written to a 0600 file whose path alone is logged; DESIGN.md §10 describes it.
13. **PROTOCOL §2.2** nonce order — PROTOCOL.md changed to state the real order (JWS
    syntax and the per-IP limiter first, then the nonce before the signature and any
    side effect), because the property that matters — no side effects of a nonce
    failure — holds.
14. **PROTOCOL §4.1/§6.2** upload tokens — fixed: they die with revocation, reset,
    disable and demotion below editor (and browser tokens with session revocation).
15. **PROTOCOL §7.2** "nothing a device sends can reach another device's media" —
    fixed by the authority rules; PROTOCOL.md §7.2 states them.

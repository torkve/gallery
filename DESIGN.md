# Gallery — home photo server that supersedes Shotwell

Status: describes the system **as built** (revised 2026-11-29 from design v2 of
2026-11-28; deliberate deviations are folded into the text). What is still open or
unverified is listed in [`docs/KNOWN-LIMITATIONS.md`](docs/KNOWN-LIMITATIONS.md). The wire
contract is `gallery-types` with the generated `docs/API.md` and `docs/PROTOCOL.md`.

v2 premise (owner decision): the server **replaces** Shotwell instead of coexisting with it.
It owns its database and schema; an importer reads the existing Shotwell library read-only;
the photo files stay where they are and the same directory tree keeps receiving new media.

## 1. Goals and non-goals

Goals

1. Serve the existing library (photos, RAW, videos) over HTTPS with a web UI.
2. Import **everything** from Shotwell's `photo.db` without touching it or moving any file.
3. Cover every library function Shotwell has: hierarchical tags, events, ratings, flags,
   titles, comments, trash, date adjustment, rotate/flip/crop/straighten/adjust/enhance/
   red-eye/revert, RAW developer choice, externally edited versions, saved searches, faces,
   duplicates, import rolls, export.
4. Strong authentication (passkeys first, hardware-bound device keys for mobile).
5. Add / remove / modify media from web and mobile.
6. EXIF-driven automation: events, geolocation, places.
7. Map view.
8. Automatic face detection, clustering and recognition.
9. Android and iOS apps that back up the phone gallery in the background.
10. iOS library structure (albums, favourites, edits, Live Photos, people) is linked to
    server-side structure.

Non-goals (v1): writing changes back into Shotwell's database, multi-library hosting,
public sharing links, publishing to third-party services, federated/cloud sync. Shotwell's
desktop-only actions have no server equivalent either: printing, "send to", setting the
desktop background and launching an external editor (an edited version is uploaded
instead).

## 2. Ground truth: the library being imported

Measured on the owner's library (read-only inspection):

- Shotwell 0.30.14, `VersionTable.schema_version = 20`.
- 22 812 photos (18 061 JPEG, 4 751 RAW: NEF, RW2), 111 videos (mp4, mov, avi, mts),
  777 events, 259 tags (186 hierarchical), 4 608 backing photos, 155 photos with
  transformations, 7 faces / 10 face locations, 2 tombstones.
- All media under one library root; names contain non-ASCII (Cyrillic) characters.
- A reference checkout of the Shotwell source is in `third_party/shotwell-src`
  (git-ignored); the Shotwell facts in §5 were verified against it.

## 3. Architecture

```
            ┌────────────── browser (plain JS SPA) ──────────────┐
            │  Android app (Kotlin)        iOS app (Swift)        │
            └───────────────┬─────────────────────────────────────┘
                            │ HTTPS (rustls) /api/v1, cookies or DPoP tokens
                 ┌──────────▼───────────┐
                 │   gallery-server     │  axum, embedded web assets, CLI
                 ├──────────┬───────────┴──┬───────────────┐
                 │ gallery- │ gallery-     │ gallery-faces │
                 │ auth     │ library      │               │
                 ├──────────┴───┬──────────┴──┬────────────┴─────┐
                 │ gallery-db   │gallery-media│ shotwell-import  │
                 │              │ ⇄ media-    │ (reads photo.db) │
                 │              │   worker    │                  │
                 └──────┬───────┴──────┬──────┴──────────────────┘
                   gallery.db    media files (library root, in place)   cache dir
                 (gallery-types underlies every crate except shotwell-import)
```

Single self-contained binary `gallery` (Rust stable), plus `ffmpeg`/`ffprobe` on `PATH`.
No Node, no JS build step.

### 3.1 Workspace layout

```
Cargo.toml                 workspace
crates/gallery-types/      domain newtypes (MediaId, Rating, Orientation, Edits, FaceBox,
                           GeoPoint…) + `api` module: wire DTOs, error codes, cursors
crates/shotwell-import/    read-only photo.db reader → neutral structs; key-file parser;
                           face-geometry conversion. Depends on rusqlite only.
crates/gallery-media/      → types. Metadata, decode, RAW preview, render, derivatives,
                           video; the media-worker protocol and client (§3.3)
crates/gallery-db/         → types. Connections, writer actor, reader pool, migration
                           runner, job engine + `JobHandler`, change log, backups
crates/gallery-auth/       → db, types. Users, passkeys, TOTP, sessions, devices, DPoP
                           verification. No axum.
crates/gallery-library/    → db, media, types, shotwell-import. Media/tags/events/search,
                           ingest pipeline, Shotwell mapping, geo, phone-sync rules, XMP
                           sidecars
crates/gallery-faces/      → db, types. People domain, `FaceEngine`
                           trait, recognition, clustering, Apple People import
crates/gallery-server/     → all. axum, per-feature route modules, AppState, TLS, CLI,
                           embedded web/, phone people links and reference faces
web/                       plain ES modules, CSS, vendored Leaflet
android/                   Kotlin app + system-install module (Magisk / ROM)
ios/                       Swift app, platform-independent GalleryCore package,
                           tools/ApplePeopleExport (Mac exporter)
deploy/                    systemd unit + drop-ins, Dockerfile, compose, Caddy/nginx,
                           example config
docs/                      API.md (generated), PROTOCOL.md, SECURITY.md, INSTALL.md,
                           OPERATIONS.md, IMPORT.md, KNOWN-LIMITATIONS.md, …
tests/fixtures/            synthetic Shotwell DB generators; tests/web/ browser smoke tests
```

Rules that keep parallel work from colliding:

- Migrations are namespaced: `schema_migrations(namespace, version)`, files in
  `<crate>/migrations/<ns>/NNNN_*.sql`. Namespaces as built: `core` (gallery-db),
  `auth`, `library`, `ingest`, `geo`, `sync` (gallery-library), `faces`, and
  `phone_people` (gallery-server: reference faces, device credential lifecycle
  triggers). Library tables are in `library/0001_init.sql`, users and devices in `auth`,
  jobs and the change log in `core`, people and faces in `faces`; the other namespaces
  add what their feature needs.
- Job kinds are strings registered by each feature crate through
  `JobHandler { const KIND; fn run(&self, ctx, payload) }` — no central enum.
- Each feature exposes `fn routes() -> Router<AppState>` in
  `gallery-server/src/routes/<feature>.rs`; the only shared edit is one `merge` line.
- `Principal { user_id, role, device: Option<{id, scopes}> }` and typed extractors
  (`RequireRole`, `RequireScope`, `RequireRoleOrScope`, `RequireSession`, `RecentAuth`)
  on every handler. A debug-only stub (`dev.insecure_stub_auth`) replaces
  authentication in tests; release builds refuse it.
- Few, consumer-defined traits: `FaceEngine`, `JobHandler`. No repository traits — tests
  use real SQLite in a temp dir. `now` is passed as a parameter.

### 3.2 Third-party crates

As built: axum + tokio, rustls (tokio-rustls, ring), rusqlite (bundled SQLite), serde,
schemars (schemas and JSON examples from the DTOs), `image` + fast_image_resize,
kamadak-exif for still-image EXIF plus a small quick-xml XMP reader (video metadata comes
from ffprobe), libheif-rs with `embedded-libheif` behind the default `heif` feature (HEIC
and AVIF; when its codec libraries are absent an own ISOBMFF reader plus ffmpeg decodes
the tiles), moxcms for colour management (Display P3 / AdobeRGB → sRGB in derivatives),
tract-onnx (default face engine, pure Rust) with `ort` behind the `faces-ort` feature,
webauthn-rs 0.6, argon2, an own RFC 6238 TOTP on hmac/sha1, cap-std (beneath-root path
resolution), landlock + seccompiler (worker sandbox), rust-embed, qrcode, time, tracing,
clap, thiserror/anyhow. RAW: an own TIFF-structure extractor of the embedded preview
(`rawler` was not needed). Derivatives are JPEG (previews also WebP by `Accept`); export
renders are JPEG, PNG, TIFF or BMP through `image`'s encoders, and the EXIF they carry
on request is re-encoded with kamadak-exif's writer.

### 3.3 Process model: the media worker

Decoders and ffmpeg run on files that any paired phone can upload, so they never run in
the server process. `gallery media-worker` is a child process speaking a small
request/response protocol over stdin/stdout: probe, decode+render to derivative, extract
RAW preview, poster frame, transcode. It runs with no network, Landlock (read-only on the
input, write only to its output dir), a seccomp filter where practical, `RLIMIT_AS` /
`RLIMIT_CPU`, a wall-clock timeout enforced by the parent, and `kill_on_drop`. A decoder
crash or OOM costs one job, not the server. ffmpeg/ffprobe are spawned by the worker with
fixed argv, `-nostdin -hide_banner -protocol_whitelist file,pipe`, `file:`-prefixed inputs,
capped `-threads`, and bounded stdout/stderr.

## 4. Storage

### 4.1 Principles

- One SQLite database, `gallery.db`: WAL, `synchronous=NORMAL`, `foreign_keys=ON` on
  every connection, STRICT tables, `busy_timeout` ≈ 5 s, versioned migrations.
- **One writer thread** owns a connection and receives typed commands over a channel
  (reply on a oneshot), `BEGIN IMMEDIATE`, short transactions. No file I/O inside a write
  transaction: hash, decode and render first, then write. Bulk operations are chunked so
  interactive edits and job claims are not starved. A write commits even if the client
  disconnected; handlers are idempotent.
- **Readers**: a small fixed pool of `query_only` connections on dedicated threads. No
  statement is held across `.await`; streaming endpoints page with keyset cursors, one
  short read transaction per page (long readers block WAL checkpoints); long reads are
  interruptible when the request is dropped.
- **Jobs live in the same database**, so a handler writes its results and completes its
  job in one transaction (exactly-once effects). Claims go through the writer with a
  lease; enqueue wakes workers via `Notify`; a priority column lets interactive work
  (thumbnails of a fresh upload) beat backfill. CPU-heavy work runs on a bounded pool,
  never tokio's blocking pool. Derivative generation is single-flight per cache key.
- No in-memory caches of library data in v1 — indexed queries over tens of thousands of
  rows take milliseconds.
- CLI commands open `gallery.db` directly, also while `serve` runs (there is no admin
  socket). That is safe because the server keeps no library, user or session state in
  memory that their writes could contradict, SQLite serialises the writers, and every
  rule (last admin, audit, revocation cleanup) lives in the shared crates and in the
  database itself. The one unsafe case — a newer binary migrating the schema beneath
  an older running server — is refused: a CLI command that would migrate stops while
  a gallery process holds an instance lock. Whoever can write `gallery.db` or run the
  CLI as the service user is admin.
- **Media files are never modified in place.** Edits are stored as data and rendered;
  externally edited versions are separate files. Trashing an item leaves its files in
  place; purging the trash (by an admin, or by the retention job after
  `trash_retention_days`) unlinks them. "Remove from library" with "delete files" moves
  the files into the server trash directory, which is emptied after the same retention.
- Paths are stored **relative to a library root** (`roots` table), so the library can be
  moved or mounted elsewhere. File access uses beneath-root (`openat`-style) resolution,
  not canonicalise-then-check. File names that are not valid UTF-8 are reported at import.
- New files go into the same tree Shotwell used, `<root>/%Y/%m/%d/<original name>`
  (pattern configurable), with `_1`, `_2` suffixes on collision — never overwriting.
- Derived data (previews, transcodes, face crops) lives in a disposable cache dir.
- The database is now the only copy of all curation, so backups are first-class: a daily
  online snapshot (backup API) with `PRAGMA integrity_check` on the copy and configurable
  retention. Optionally (`library.xmp_sidecars`), curated metadata (tags, rating, title,
  comment) is also written by a background job to `.xmp` sidecar files next to the media,
  readable by digiKam/darktable — a way out of this application that never touches the
  media files themselves; sidecars written by other programs are never replaced.
- Uploads are refused below a free-space threshold; staging has per-device quotas.

### 4.2 Schema (outline)

```
roots(id, path, kind)                                  -- library root(s), trash, companions
media(id, kind photo|video, root_id, rel_path, file_name, size, md5, sha256, format,
      width, height, orientation, duration, taken_utc, taken_offset_min, taken_local, file_mtime, imported_at,
      import_roll_id, event_id, title, comment, rating, flagged, hidden, trashed_at,
      offline, edits_json, edits_rev, developer, current_file_id,
      camera_make, camera_model, lens, iso, aperture, shutter, focal,
      lat, lon, alt, place_id, shotwell_kind, shotwell_id, UNIQUE(root_id, rel_path))
media_files(id, media_id, role master|raw_development|edited|live_movie|original|sidecar,
            root_id, rel_path, size, md5, format, width, height, developer)
media_geo_rtree(…)                                     -- R*Tree over lat/lon
events(id, name, comment, primary_media_id, created_at, auto, shotwell_id)
tags(id, parent_id, name, created_at, shotwell_id, UNIQUE(parent_id, name))
media_tags(media_id, tag_id, PRIMARY KEY(media_id, tag_id))    -- explicit attachments;
                                                       -- ancestors implied via the tree
import_rolls(id, started_at, source, device_id)
ignored_hashes(md5, sha256, path, reason, created_at)  -- "removed, do not re-import"
saved_searches(id, name, query_json, shotwell_id)
persons(id, name, cover_face_id, hidden, shotwell_id)
faces(id, media_id, bbox, landmarks, quality, cluster_id,
      person_id, state detected|suggested|confirmed|rejected|manual, source)
face_rejections(face_id, person_id)
person_links(person_id, source, external_id, device_id)        -- contact, album, apple id
places(id, geoname_id, name, admin1, country, lat, lon)

users, passkeys, recovery_codes, sessions, devices, device_tokens, pairings, audit_log
uploads(id, device_id, user_id, sha256, size, received, state, file_name, client_meta_json)
asset_links(device_id, local_id, cloud_id, media_id, variant)  -- phone asset ↔ media
jobs(id, kind, key, state, attempts, run_after, payload_json, error, UNIQUE(kind, key))
settings(key, value)
```

The block above is an outline; the exact DDL is in the migration files. Tables beyond
the outline: `face_embeddings`, `face_scans`, `face_index_dirty`,
`face_orientation_map`, `person_references` (faces); `geo_media`, `geo_places`,
`geo_event_names` (geo); `ingest_journal`, `upload_digests`, `reconcile_skips` (ingest);
`sync_albums`, `asset_link_albums`, `asset_link_state`, `sync_tag_claims` (sync: per-link
album memberships, assertions and tag claims); `reference_faces` (phone_people). Binding
decisions:

- One `media` table for photos and videos, ids `INTEGER PRIMARY KEY AUTOINCREMENT`
  (never reused, unlike Shotwell's).
- `media_files` replaces Shotwell's backing photos: RAW+JPEG pairs, RAW developments,
  externally edited versions, Live Photo movies and iOS edited renditions are one media
  item with several files.
- **SHA-256 is the content hash** used for uploads, dedupe and `ignored_hashes`; MD5 is
  kept only as a legacy column for matching Shotwell rows.
- Tags: `UNIQUE(parent_id, name_key)` where `name_key` is NFC-normalised and
  Unicode-lowercased in Rust (SQLite `NOCASE` is ASCII-only; the library has Cyrillic
  tags). Only explicit attachments are stored; ancestor membership comes from a recursive
  CTE; rename/move is a one-row update.
- Times: `taken_utc`, `taken_offset_min` (NULL = unknown, distinct from UTC) and a naive
  `taken_local` for display. NULL means unset, never 0.
- No bit fields: `hidden`, `flagged`, `trashed_at` (trash expires by retention),
  `rating CHECK (rating BETWEEN -1 AND 5)`; `event_id` is a nullable FK `ON DELETE SET NULL`.
- Face boxes are normalised to the **oriented, uncropped** original; embeddings live in
  `face_embeddings(face_id, model_id, vec)`.
- Saved searches are a JSON query AST evaluated by the same query builder as `/media`
  filters — one search engine.
- `change_log(seq, entity, entity_id, op)` is written in the same transaction as every
  mutation: incremental sync for clients ("changes since cursor") and cache invalidation.
- `shotwell_map(table, shotwell_id, shotwell_key, entity_id, imported_fingerprint)` makes
  the importer re-runnable; `shotwell_key` (file name / `time_created`) guards against
  Shotwell reusing ids.
- Indexes from the start: `(taken_utc, id)` for keyset pagination,
  `media_tags(tag_id, media_id)`, `media_files(sha256)`, the geo R*Tree.

### 4.3 Edit model

`edits_json` holds an ordered, versioned description of non-destructive edits with exactly
Shotwell's operation set — red-eye, straighten, crop, orientation, colour adjustments
(exposure, contrast, saturation, tint, temperature, shadows, highlights, expansion), enhance being a
computed set of adjustments. Geometry is stored in the unrotated master coordinate system,
as Shotwell does, so imported edits map 1:1. `edits_rev` keys the derivative cache.

## 5. Shotwell import (`shotwell-import` + `gallery import-shotwell`)

Behaviour

- Works on a **snapshot copy** of `photo.db` opened with `mode=ro&immutable=1`; the live
  file is never opened read-write (that could trigger a journal rollback) and never
  locked for long — Shotwell 0.30 sets no busy timeout and treats a busy database as
  fatal. It **never writes to Shotwell's database** and never moves, renames or modifies a
  media file. Schema 20 is supported; schema 24 (0.32: `has_gps/gps_lat/gps_lon`, face
  `vec`/`guess`, `FaceTable.ref`, NULL instead of 0 timestamps) is read by discovering
  columns with `PRAGMA table_info`.
- `shotwell_timezone` must be configured. Shotwell's `exposure_time` (0 = unset) is a
  real instant: Shotwell converts the camera's wall time with `mktime` in its machine's
  zone and displays it with `localtime`. `taken_utc` is therefore taken directly from
  it, and `shotwell_timezone` is used only to derive `taken_local`, the wall clock
  Shotwell displayed — never the server's default zone. The capture offset stays
  unknown (`taken_offset_min` NULL).
- `--dry-run` prints a full report (counts, unmapped rows, missing files, files outside
  the root) without touching `gallery.db`.
- Re-runnable and idempotent through `shotwell_map`: a re-run adds new media, tags and
  attachments, and updates a field only if the server-side value still equals the value
  last imported (three-way, by `imported_fingerprint`). Server-side changes always win.
  So Shotwell can be kept for a transition period.
- Backing files (RAW developments, `_modified` copies) that live outside the library root
  are resolved through the path map and their directory is registered as an extra root.
- Face rectangles are converted from Shotwell's raw-image space into the oriented space
  used here by applying the photo's orientation.
- Files are referenced in place: `PhotoTable.filename` (absolute) is split into root +
  relative path; a prefix map handles a library mounted at a different path on the server.
  Missing files are imported with `offline = 1`, as Shotwell marks them.

Mapping (facts verified against the 0.30.14 source)

| Shotwell | Gallery |
|---|---|
| `PhotoTable`, `VideoTable` rows | `media` (kind photo/video), `shotwell_kind`+`shotwell_id` kept |
| `file_format` 0 JFIF, 1 RAW, 2 PNG, 3 TIFF, 4 BMP, 5 GIF | `format` |
| `md5` (full file) | `md5`; `sha256` filled later by a job |
| `exposure_time`, `timestamp`, `time_created` | `taken_at`, `file_mtime`, `imported_at` |
| `import_id` | `import_rolls` |
| `orientation` (EXIF 1…8) vs `original_orientation` | orientation edit |
| flags — photo: hidden 0x1, trash 0x4, offline 0x8, flagged 0x10; video: trash 0x1, offline 0x2, flagged 0x4 | `trashed_at`, `offline`, `flagged` (0x1 via the rating, below) |
| `rating` −1…5, `title`, `comment` | same; rating −1 (rejected) also sets `hidden` |
| `transformations` (GLib key file: `crop`, `redeye`, `adjustments`, `straighten`) | `edits_json` |
| `BackingPhotoTable` via `editable_id`, `develop_*_id`, `developer` | `media_files` roles `edited` / `raw_development`, `developer` |
| `EventTable` (+ `primary_source_id`, comment), `event_id` | `events`, `media.event_id` |
| `TagTable`: path names `/A/B`, `photo_id_list` of `thumb%016x` / `video-%016x` | `tags` tree + `media_tags` (only the deepest attachments are stored; ancestors are implied) |
| `FaceTable`, `FaceLocationTable` (`Rectangle;cx;cy;half_w;half_h`, fractions of the raw, unrotated, uncropped image) | `persons`, `faces` in state `confirmed`, source `shotwell` |
| `SavedSearchDBTable*` | `saved_searches` |
| `TombstoneTable` | `ignored_hashes` |

Details that must be reproduced

- Key-file doubles: Shotwell reads them with `g_ascii_strtod`; legacy rows contain
  locale commas (`shadows=4,77419`) which Shotwell therefore reads as `4`. The importer
  parses the same way so imported photos render exactly as Shotwell shows them, and keeps
  the original text in the import report.
- Render order is red-eye → straighten → crop → orientation → colour adjustments.
- Shotwell's thumbnail cache is not imported; derivatives are regenerated.

Findings from the reader implementation (Shotwell source, file references in the
`shotwell-import` crate docs) that the mapping package must follow:

- Photo flags 0x1 (hidden) and 0x2 (favourite) are deprecated in 0.30: on load Shotwell
  turns them into rating −1 and rating 5. The mapping uses `effective_rating()`; `hidden`
  is set from the effective rating (−1 ⇒ hidden, owner decision), never from 0x1 alone.
  `hidden` is a three-way-merged field that follows the import only: on a re-run a
  Shotwell change applies only when the row's final rating agrees with it, and a rating
  set to −1 on the server never hides anything. Fingerprints of earlier runs without
  `hidden` read it as `false`, so an old library converges on its first re-run.
- Colour adjustments also include `contrast`; it is part of the edit model (§4.3).
- Trashed and offline media are removed from tag lists and events; their memberships live
  in the row's `backlinks` column (`tag=ID|…`, `event=ID|`). They are imported as normal
  tag attachments and event membership of the trashed item.
- `EventTable.primary_photo_id` is the fallback when `primary_source_id` is not valid;
  tag lists may contain legacy all-digit photo ids.
- Shotwell repairs tags on load (merges `/A` into `A`, drops orphaned children). The
  importer never drops data: missing parents are synthesised and every case is reported.
- Face geometry is relative to the photo's **current backing file** (RAW development or
  edited copy), derotated with the current `orientation`, ignoring straighten.
- NULL `file_format` means JPEG, NULL `developer` means CAMERA, out-of-range orientation
  means 1, ratings are clamped.
- Face tables exist only in face-enabled Shotwell builds; their absence is not an error.
- Tag names are NFC-normalised on import, as Shotwell does when creating a tag.
- The schema-24 fixture is built from documented column names only (no 0.32 source at
  hand); schema-24 support is best-effort until verified against that source.
- Import should be run with Shotwell closed: Shotwell has no busy timeout, so even the
  sub-millisecond read locks of the snapshot could abort a commit it makes at that instant.

Acceptance: on a synthetic Shotwell database covering every table and edge case above,
and as a `--dry-run` on a copy of the owner's database, the report shows zero unmapped
rows; counts per entity match. The synthetic part passes; the dry run on the real
database is the owner's step and has not been done (KNOWN-LIMITATIONS.md).

## 6. Media pipeline (`gallery-media`)

- **Metadata**: one `Metadata` struct (capture time + offset, orientation, dimensions, GPS,
  camera/lens/exposure, title/caption/keywords, rating) filled by kamadak-exif for images
  and `ffprobe -print_format json` for video (creation time, QuickTime location, rotation,
  duration, codecs).
- **Decoding**: `image`/zune-jpeg for JPEG/PNG/TIFF/BMP/GIF/WebP. RAW: an existing
  development file if present, else the largest embedded JPEG preview extracted from the
  TIFF structure (NEF, RW2, CR2, ARW, DNG…). HEIC/AVIF: stored natively (no conversion),
  decoded with the `heif` feature, with an `ffmpeg` fallback.
- **Rendering**: the §4.3 pipeline, colour math ported from Shotwell's
  `ColorTransformation` so imported edits look the same; golden-image tests.
- **Derivatives** (cache keyed by source SHA-256 + `edits_rev` + variant): thumbnails
  256/512, preview 2048 (JPEG or WebP by `Accept`), face crops, and full renders for
  downloads and exports of `current` (JPEG, PNG, TIFF or BMP; bounded by longest edge,
  width and/or height as one box, never upscaled; optionally with the source's EXIF —
  read by a bounded walker, orientation reset, dimensions corrected, thumbnail and maker
  note dropped, capture time and GPS replaced by the library's — in JPEG and PNG). The
  variant name covers format, bounds, quality and a digest of the EXIF overrides. The cache has a
  size budget (`cache.derivatives_mb`); an hourly job evicts the least recently used
  files. A ZIP export renders each entry right before writing it.
- **Video**: poster frame and thumbnails; originals served with HTTP Range; codecs or
  containers a browser cannot play (AVI, MTS, HEVC) get a cached H.264/AAC MP4 produced
  once by a job, in separate transcode workers with their own wall-clock and CPU limits
  (`workers.transcode_*`, default 6 h) so long videos finish.
- ffmpeg/ffprobe are run with fixed argument vectors (never a shell), time and memory
  limits, and a pixel cap protects image decoding.

## 7. Automation

### 7.1 Import pipeline (web upload, mobile upload, `gallery import`, reconcile)

1. Bytes land in a staging dir on the library filesystem (resumable, §9.4).
2. Verify SHA-256 against the client's claim; compute MD5.
3. Dedupe against `media`, `media_files`, `ignored_hashes`, `uploads`. A duplicate only
   records the `asset_link`.
4. Extract metadata; choose the target path; atomic rename (never overwrite).
5. One transaction: insert `media` (+ files), import roll, event assignment, client
   metadata (albums → tags, favourite, etc.).
6. Enqueue jobs: `derivatives`, `geo`, `faces`, `transcode`.

A reconcile job (daily, and on demand: `gallery jobs reconcile`, `POST /admin/reconcile`)
notices files that appeared in or disappeared from the configured roots: new ones are
imported, moved ones rebound, missing ones marked offline. There is no filesystem
watcher.

### 7.2 Events

Default rule follows Shotwell's day definition — capture day in local time with a 04:00
boundary (`EVENT_BOUNDARY_HOUR = 4`) — but, unlike Shotwell (which only looks at events
created in the current import batch), it joins **any** existing automatic event of that
day, so photos trickling in one by one from a phone land in one event. `event_mode = "smart"`
additionally splits a day when the time gap exceeds N hours or the location jumps more
than D km. With `events.auto_name = true` an hourly job names each unnamed automatic
event once after its dominant place (a later rename or clearing sticks); there is no
proposal/confirmation flow, so with it off events stay unnamed. All manual operations:
create from selection, rename, comment, merge, split, set primary, delete.

### 7.3 Geolocation

GPS from EXIF/QuickTime → `media.lat/lon/alt` + R*Tree. Offline reverse geocoding against
an embedded GeoNames `cities15000` table → `places`. Location can be set or corrected
manually, single or bulk.

### 7.4 Backfill and jobs

After the Shotwell import a low-priority backfill walks the library (sha256, metadata,
geo, derivatives, faces); resumable and rate-limited, progress in the admin UI. Jobs are a
SQLite-backed queue with bounded worker pools per kind, idempotent handlers keyed by
`(kind, key)`, exponential backoff, and re-queue of `running` rows at start.

## 8. Faces (`gallery-faces`)

- `FaceEngine` trait (detect, embed) with a pure-Rust tract-onnx implementation by
  default, an `ort` (ONNX Runtime, dynamically loaded) implementation behind the
  `faces-ort` feature, and a fake for tests. The tract engine is what has run; the
  `ort` engine compiles but has never been executed, and no benchmark exists.
- Models (fetched by `gallery models fetch` with pinned SHA-256, or placed manually):
  YuNet detector (MIT) and SFace recogniser (Apache-2.0 as granted by OpenCV Zoo) by
  default; an int8 ArcFace (`arcface-r100-int8`, `ort` engine only, unclear training-data
  provenance) is an explicit opt-in. The model id is stored per embedding; changing
  models triggers re-embedding.
- Per photo: detect on the 2048 preview with orientation applied, 5-point align, embed,
  quality score (size, blur, pose); low-quality faces are stored but not clustered.
- Recognition: cosine nearest neighbours among confirmed faces; above `match_threshold`
  → `suggested`; an optional stricter `auto_confirm_threshold` confirms without review.
- Unknown faces: incremental density clustering over the kNN graph; clusters appear in
  the People view for naming or merging.
- Operations: name, rename, merge, split, hide person, confirm/reject suggestion
  (rejections are remembered), manual face box, choose cover; assign a whole cluster to
  an existing person (remembered rejections are respected), dismiss a cluster (its faces
  stay unassigned but leave clustering until a new detection replaces them; undoable).
- Person-level reference embeddings (contact photos from phones, stored as
  `reference_faces` and embedded into `person_references`) are recognition seeds that can
  suggest but never auto-confirm on their own; removing one withdraws the suggestions
  that rested only on it.
- Models that appear while the server runs (`gallery models fetch`, checked against the
  pinned SHA-256) are loaded without a restart; until then face jobs complete without
  work and the backfill picks the photos up once the engine is loaded.
- Faces imported from Shotwell are confirmed seeds.

## 9. HTTP API (`/api/v1`)

JSON, UTF-8. Errors: `{"error": {"code": "snake_case", "message": "…"}}`. Lists use keyset
pagination: `?limit=&cursor=` → `{"items": […], "next": "…"|null}`. Media ids are integers.
Mutations need role `editor` or `admin`; browser state changes need the
`X-Requested-With: gallery` header and a same-origin `Origin`. Bulk endpoints take
`{"media": [1,2,…]}`.

The authoritative route list is the catalogue in `gallery-types::api::catalog`; the
server's contract test checks that the router serves exactly those routes with exactly
those auth rules, and `docs/API.md` is generated from it. Overview:

### 9.1 Auth, account, devices, admin

```
GET    /auth/state                      → {setup_required, user|null, methods}
POST   /auth/setup/begin, /auth/setup   first run or invitation, needs a one-time token
POST   /auth/passkey/login/begin|finish
POST   /auth/password/login             → always {second_factor: [...], login_ticket}
POST   /auth/totp/verify                second factor (TOTP or recovery code)
POST   /auth/logout
GET    /account                         PATCH /account (name, password)
GET|POST /account/passkeys (+ /begin)   DELETE /account/passkeys/{id}
POST   /account/totp/begin|confirm      DELETE /account/totp
POST   /account/recovery-codes          regenerate
GET    /account/sessions                DELETE /account/sessions/{id}
GET    /account/devices                 DELETE /account/devices/{id}
POST   /account/devices/pairing         {scopes?} → {code, qr_svg, qr_payload, expires, server_url}
POST   /devices/pair                    {code, name, platform, public_key_jwk} → token
POST   /devices/token                   new access token (DPoP proof of the device key)
DELETE /devices/self                    the device unpairs itself
GET|POST /admin/users  GET|PATCH|DELETE /admin/users/{id}
GET    /admin/audit, /admin/jobs, /admin/status, /admin/import-report
POST   /admin/jobs/{id}/retry|cancel    POST /admin/reconcile
```

### 9.2 Library

```
GET  /media?sort=&order=&event=&tag=&person=&rating_min=&flagged=&kind=&from=&to=
            &bbox=&place=&q=&search=&trash=&hidden=&roll=&undated=&offline=
            &local_from=&local_to=&folder_root=&folder=&subfolders=
            &origin=&origin_device=
            &query=<SearchQuery JSON>
GET  /media/buckets?by=month|day            counts for the timeline scrubber
GET  /media/folders                         directory tree of the roots with counts
                                            (same filters; relative paths only)
GET  /media/origins                         import origins (Shotwell, phone, browser, …)
                                            with counts (same filters)
GET  /media/tags?ids=…                      explicit tags of many media at once
GET  /media/{id}                            detail (exif, tags, event, faces, place, files)
PATCH /media/{id}                           title, comment, rating, flagged, hidden,
                                            taken_at, location, developer, current_file
POST /media/bulk                            {media, op, args} — same fields + tag/event ops,
                                            paste colour adjustments (set_adjustments),
                                            auto-enhance (enhance: one job per photo)
PUT  /media/{id}/edits                      full edit state (§4.3), expected_rev
DELETE /media/{id}/edits                    revert
POST /media/{id}/edits/enhance              → suggested adjustments (not applied)
POST /media/{id}/render-preview             JPEG of an unsaved edit state (nothing stored)
POST /media/{id}/versions                   upload an externally edited version
POST /media/{id}/duplicate
POST /media/trash | /media/restore          {media}
POST /media/remove                          {media, delete_files: bool}
POST /media/purge                           admin, recent re-authentication
GET  /media/{id}/thumb/{256|512}            GET /media/{id}/preview
GET  /media/{id}/original                   Range supported
GET  /media/{id}/stream                     browser-playable video; a Live Photo's movie
GET  /media/{id}/files/{file_id}            one attached file (edited version, RAW development, …)
GET  /media/{id}/download?variant=original|current
POST /export                                {media, options} → zip stream
POST /export/tickets → GET /export/tickets/{ticket}   single-use 60 s ticket, so a plain
                                            browser download can stream a large ZIP
GET  /duplicates

GET|POST /events (?q=&order=)            GET|PATCH|DELETE /events/{id}
POST /events/merge  POST /events/{id}/split  POST /events/{id}/primary
GET|POST /tags (tree)  PATCH|DELETE /tags/{id} (rename, re-parent)  POST /tags/merge
POST /tags/{id}/attach|detach               {media}
GET|POST /searches  GET|PATCH|DELETE /searches/{id}
GET  /rolls                                 import rolls ("last import")
GET  /changes?since=   GET /changes/head    change-log feed for incremental refresh
```

The web editor keeps its undo history locally and saves explicitly (`PUT
/media/{id}/edits` with `expected_rev`; a conflict asks whose version wins). While
editing it draws geometry from the unedited preview, previews colours with a port of
Shotwell's colour math, and replaces the canvas with the server's
`render-preview` of the unsaved state.

### 9.3 People, faces, map

```
GET  /people                   GET|PATCH|DELETE /people/{id}   GET /people/{id}/faces
POST /people                   create from a cluster or faces
POST /people/merge             POST|DELETE /people/{id}/links
POST /people/{id}/reference-faces   GET /people/contact-matches        (phones, §11.3)
GET  /faces/clusters           GET /faces/suggestions
GET  /faces/clusters/{id}/faces     POST /faces/clusters/{id}/assign|dismiss|restore
POST /faces/{id}/confirm|reject|assign      DELETE /faces/{id}   GET /faces/{id}/crop
POST /media/{id}/faces         manual box
GET  /map/clusters?bbox=&zoom= server-side grid clustering → [{lat,lon,count,cover}]
GET  /map/config               GET /map/tiles/{z}/{x}/{y} (caching tile proxy)
GET  /places                   GET /places/{id}   GET /places/search (embedded geocoder)
```

### 9.4 Uploads and phone sync

```
POST  /uploads/check   {items:[{sha256,size}]} → per item: known | partial(offset) | new
POST  /uploads         {sha256, size, file_name, mtime, client_meta} → 201 {id} + header
                       Upload-Token | 200 known
HEAD  /uploads/{id}    → Upload-Offset
PATCH /uploads/{id}    body = bytes, header Upload-Offset (resumable chunks)
POST  /uploads/{id}/finish → {state: imported|duplicate, media_id}
DELETE /uploads/{id}   discard an unfinished upload
POST  /sync/assets     per-device delta: albums, favourite, hidden, edits, Live Photo
                       pairing, bursts, capture time/location, deletions, re-keys
GET   /sync/state      device cursor + server mapping rules
```

**Upload token.** `POST /uploads` is authenticated normally and returns a random
single-use token, valid about 24 h, scoped to that upload id and its declared
`{sha256, size}`. `HEAD`/`PATCH`/`finish`/`DELETE` accept the token alone. It can only append bytes
that must hash to the declared SHA-256, so a leaked token is worth almost nothing — and it
is what makes iOS background uploads possible, because iOS fixes a background request's
headers when the task is created and sends it much later. The request and response bodies
of every route are defined as DTOs in `gallery-types::api`; `docs/API.md` and JSON
examples are generated from them (`gallery gen-api-docs`).

`client_meta` carries what the file does not: album names, favourite, asset local/cloud
id, Live Photo pairing id, burst id, original file name, time zone, resource role.

## 10. Security design

- **Transport**: built-in rustls (TLS 1.3; 1.2 allowed). The server is hosted
  under a normal DNS name with a publicly trusted certificate (owner decision), which is
  also what WebAuthn requires. It has a configured public URL and either terminates TLS
  itself with certificate files (hot-reloaded on renewal; HTTP/1.1 only) or listens in plain HTTP behind
  a declared trusted reverse proxy on loopback or a unix socket. No built-in ACME, no
  self-signed mode, no certificate pinning; browsers and apps use system trust; client IPs are taken from `X-Forwarded-For` only for proxies
  on an explicit list (loopback and unix-socket peers are not trusted implicitly).
  Scheme, host and origin always come from the configured public URL; no other
  forwarding header is read.
- **Bootstrap**: no default credentials. Each start without an admin issues a one-time
  setup token valid for one hour, shown on the controlling terminal if there is one,
  else written to a mode-0600 file in the data directory whose path is logged (never
  the token itself); setup creates the admin and requires a passkey, or a password
  plus TOTP.
- **Users**: passkeys (WebAuthn, user verification required) are the primary factor.
  Passwords are optional: Argon2id with memory-hard parameters, per-user salt and a
  server-side pepper from a key file, always combined with a second factor. One-time
  recovery codes, stored hashed.
- **Sessions**: 256-bit random ids stored only as SHA-256; cookie `__Host-gallery` with
  `Secure; HttpOnly; SameSite=Lax; Path=/` (Strict would break opening links from mail or
  chat). Idle and absolute lifetimes, rotation on privilege change (a password
  change rotates the current session's id and revokes the others; a role change or
  disabling revokes the user's sessions), listing and revocation. Adding or removing a
  passkey, TOTP and recovery-code changes, password changes, pairing a device, user
  administration and purging require recent re-authentication. WebAuthn ceremony state is server-side, single-use, 5-minute
  TTL. Logout sends `Clear-Site-Data: "cache", "storage"` so the PWA keeps no private
  images; media is served `Cache-Control: private`.
- **CSRF**: `Origin` check + required custom header + SameSite; GET never mutates.
- **Mobile devices**: pairing by QR (one-time code with ≥128 bits of entropy, 5-minute
  life, single use; creating it needs recent re-authentication). The app creates a
  non-exportable P-256 key (Android Keystore, StrongBox when present; iOS Secure Enclave)
  and registers the public key. That key is the long-term credential — there are no
  refresh tokens: `POST /devices/token` takes a DPoP proof (RFC 9449) over a server nonce
  and returns an access token valid for minutes, bound to the key thumbprint (`cnf.jkt`).
  Every API call carries a DPoP proof; the server keeps a `jti` replay cache for the
  allowed clock skew, runs the `DPoP-Nonce` flow, and checks `htu` against the configured
  public URL. Uploads in flight use upload tokens (§9.4). Key attestation (Android Key
  Attestation, iOS App Attest) is not implemented in v1 and the server refuses to
  enable it; without it the server cannot prove the key is hardware-backed and does
  not claim to.
- **Device scope** is chosen in the browser when the pairing code is created; it
  defaults to `upload` + `sync` (+ `people` with `sync.people_scope_by_default`), and a
  pairing never grants more than its creator's role allows (`people` viewer,
  `upload`/`sync` editor, `library` admin; `403` at code creation otherwise). The device
  still acts with its user's current role. A device can create uploads and
  send sync deltas, and those deltas may only affect media linked to that device
  through `asset_links`. Full authority covers only items the device's own uploads
  created; on content it merely linked by presenting a known hash it manages only its
  link's album memberships and its own favourite/picked assertions, and it is never
  told such an item's id: where the wire format needs one (`POST /uploads` `known`,
  `finish` `duplicate`) it gets an opaque negative per-link handle derived only from
  the device and what it sent (PROTOCOL.md §6.2). The per-item rules live in one
  module (`gallery-library` `sync::authority`); SECURITY.md has the full matrix. Propagated deletions only move the device's own items to
  trash and are capped per call. A stolen phone credential cannot read the library or
  touch anything it did not upload beyond those link-owned claims. Per-device
  revocation; credentials (access and upload tokens) die with the device, the user's
  disabling, demotion or reset, and nothing is written for a revoked device.
- **Authorisation**: roles `admin`, `editor`, `viewer`, enforced by a typed extractor on
  every handler (one per route, checked against the route catalogue by a contract
  test) plus per-route scope requirements for device tokens.
- **Hidden media** exist only for admins (owner decision): only they list, hide and
  unhide them; to anybody else a hidden item is indistinguishable from an id that does
  not exist (by-id routes `404`, selections `skipped`, listings and the change feed
  leave it out, upload answers give no id). Aggregates (event, tag, roll, place and
  people counts and covers) never include hidden media, for admins too. The caller's
  `Visibility` is a required parameter of every library operation; a harness over the
  whole route catalogue checks it (SECURITY.md "Roles").
- **Abuse resistance**: per-account and per-IP attempt limits with exponential backoff,
  uniform responses for unknown users, constant-time comparisons, request admission
  before routing (`[limits]`: per-client request rate and concurrency → `429`, a
  server-wide concurrency cap → `503`, both with `Retry-After`; a default body-size
  limit), upload size limits and quotas, image pixel caps, a semaphore bounding concurrent Argon2 hashing, TOTP
  time-step reuse rejected.
- **Browser hardening**: strict CSP (`default-src 'self'`, no inline script or style;
  `blob:` only for images and media the client builds itself), HSTS, `X-Frame-Options`,
  `Permissions-Policy`, `X-Content-Type-Options`, `Referrer-Policy: no-referrer`, COOP/CORP,
  `frame-ancestors 'none'`. Map tiles come through a server-side caching tile proxy, so
  `img-src 'self'` holds and the tile provider never sees which places the owner looks
  at. Media responses carry explicit types; downloads use `Content-Disposition`.
- **Secrets at rest**: the password pepper (versioned, version stored with each hash) and
  TOTP secrets are loaded through systemd credentials (`LoadCredentialEncrypted`) when
  available. A key file sitting next to the database would protect nothing, so no such
  layer is claimed. No tokens in URLs, no secrets in logs.
- **Process**: unprivileged user; systemd unit with `ProtectSystem=strict` and
  `ReadWritePaths` limited to library, data and cache dirs; all decoding in the sandboxed
  media worker (§3.3).
- **Audit log**: logins and failures, device pairing, role changes, trash moves,
  restores, deletions, manual and retention purges; entries expire after a
  configurable retention.

## 11. Clients

### 11.1 Web (plain JavaScript)

No framework, no bundler, no npm. Native ES modules, one stylesheet with custom
properties, `<template>` elements and small DOM helpers, History API router, a `fetch`
wrapper. Assets are embedded in the binary and served with content-hash ETags. The only
vendored third-party file is Leaflet.

Views: timeline (virtualised justified grid, month scrubber), events and event detail,
tag tree, people (named, clusters, suggestions), map, saved and ad-hoc search, flagged,
last import, duplicates, trash; viewer (zoom/pan, video, Live Photo, info panel with EXIF
and mini-map, face boxes); editor (rotate, flip, crop, straighten, adjustment sliders,
enhance, red-eye, revert, date/time); bulk selection actions; drag-and-drop upload with
progress; account security (passkeys, TOTP, sessions, devices and pairing QR); admin
(users, jobs, audit, status, Shotwell import report). Keyboard shortcuts follow Shotwell
where it has them. Installable PWA shell; UI strings in `en` and `ru`.

### 11.2 Android

Kotlin, minSdk 26, no Google Play Services dependency.

- **Detection**: `MediaStore` scan using generation numbers for cheap deltas; a
  content-URI-triggered job for near-instant pickup; a periodic WorkManager sweep as a
  safety net; `BOOT_COMPLETED` re-arms everything.
- **Upload**: hash → `/uploads/check` → resumable upload. Constraints (Wi-Fi only,
  allowed SSIDs, charging, battery level) are configurable. `ACCESS_MEDIA_LOCATION` is
  requested so GPS EXIF is not redacted.
- **Always-on modes**
  1. *Standard install*: jobs plus a foreground service while a batch uploads, with a
     prompt to exempt the app from battery optimisation.
  2. *System install*: the same APK as a privileged app (`/system/priv-app`, delivered as
     a Magisk module or baked into a ROM) with a `privapp-permissions` whitelist and
     `android:persistent="true"` — never killed, started at boot without user
     interaction, no battery exemption needed. `android/system-module/` builds it.
- **Security**: Keystore-held device key (StrongBox when present), DPoP, system-trust TLS,
  encrypted local state.
- **UI**: pairing (QR scan), folder selection, status and history, settings. Folder
  (bucket) names and favourites travel as `client_meta`.

### 11.3 iOS

Swift, SwiftUI, PhotoKit, iOS 16+.

- **Detection**: `PHPhotoLibrary` persistent change tokens (`fetchPersistentChanges`).
- **Background**: iOS has no always-running service. The app combines (a) PhotoKit's
  background resource upload extension (iOS 26.1+, extension point
  `com.apple.photos.background-upload`), (b) background `URLSession` uploads that
  continue while the app is suspended, (c) `BGAppRefreshTask`/`BGProcessingTask`, and
  (d) photo-library change wake-ups. Backup is reliable but not instantaneous; the UI
  says so.
- **Per asset**: the original resource; the edited rendition if the asset was edited
  (stored as an `edited` version so reverting works on the server); the paired movie of a
  Live Photo (`live_movie`); both resources of a RAW+JPEG pair.
- **Linking iOS structure → server** (rules are server-side, `GET /sync/state`):

  | iOS | Server |
  |---|---|
  | User album | tag `Albums/<name>` (configurable) |
  | Favourite | rating 5 (configurable: flagged) |
  | Hidden | not uploaded by default (configurable: upload as hidden) |
  | Capture time, time zone, location | `taken_at`, `tz_offset`, `lat/lon` |
  | Edited asset | master + `edited` version |
  | Live Photo | photo + `live_movie`, playable in the web viewer |
  | Burst | all frames, grouped by burst id; picked frame flagged |
  | Screenshots / screen recordings | optional exclusion or tag `Screenshots` |
  | Later changes (album membership, favourite, deletion) | `POST /sync/assets`; deleting on the phone never deletes on the server unless explicitly enabled |

- **People**: Apple exposes no public iOS API for the Photos "People" data (names, face
  regions), so it cannot be read on the device. Linking is done by:
  1. *Contacts link*: each server person can be linked to a contact; with consent, contact
     photos are sent as reference faces so the server proposes person ↔ contact matches.
  2. *Album link*: an album can be declared "this is person X"; its assets become
     confirmed seeds for that person.
  3. *Mac importer* (optional, experimental): `ios/tools/ApplePeopleExport` reads person
     names and face regions from a copy of a macOS Photos library that syncs the same
     iCloud library; `gallery apple-people import` maps them onto server persons and
     faces by the iCloud asset id or local id the phone reported (optionally by unique
     file name — the export has no content hash). Tested only on synthetic exports;
     whether the Mac's identifiers match the phone's is unverified
     (`docs/APPLE-PEOPLE.md`).
  `person_links` stores all of these so server recognition and the phone agree on who is
  who.

## 12. Configuration and operations

`gallery.toml` (every key with its default: `deploy/gallery.example.toml`; unknown keys
are rejected): public URL, listen address and TLS mode, paths (data, cache, trash,
staging), library roots and directory pattern, events, faces, worker and ffmpeg/transcode
limits, derivative cache budget, map tile proxy, uploads, phone-sync rules, backups,
auth lifetimes and key material, request limits, Shotwell import.
CLI: `gallery serve`, `gallery import-shotwell [--db] [--dry-run] [--path-map]
[--timezone] [--report]`, `gallery import <paths>`, `gallery user list|add|set-role|
disable|enable|reset|invite`, `gallery models fetch|verify|list`, `gallery backup
[--dest]`, `gallery jobs list|retry|cancel|reconcile`, `gallery root list|move`,
`gallery apple-people import`, `gallery gen-api-docs`. The CLI works on `gallery.db`
directly (§4.1); a command that would migrate the schema refuses while a server holds
the instance lock, and `root move` refuses while any gallery process runs.
Operations: `docs/INSTALL.md`, `docs/OPERATIONS.md`.

## 13. Testing strategy

- `gallery-db`: migration tests; job-queue property tests (proptest).
- `shotwell-import`: synthetic `photo.db` built from Shotwell's real schema-20 DDL covering
  every table, hierarchical tags, backing photos, transformations with locale commas,
  faces; idempotent re-run test. The dry-run on a **copy** of the owner's DB is the
  outstanding acceptance step.
- `gallery-media`: golden images for orientation and each edit; worker sandbox tests.
- `gallery-library`: import pipeline end-to-end on generated files; job crash recovery;
  tag-tree and event invariants as property tests; phone-sync authority rules.
- `gallery-server`: API tests over an in-process server; auth flows including WebAuthn
  with a software authenticator; DPoP; security-header and CSRF tests; contract tests
  (router ↔ catalogue, generated docs, PROTOCOL.md examples).
- Web: headless-browser smoke tests (`tests/web/`).
- Android: JVM unit tests against an independent fake server; one instrumented Keystore
  test (needs a device).
- iOS: the platform-independent `GalleryCore` package builds and passes its tests on
  Linux; the app and extension build only on macOS/Xcode.
- **Development never writes to the owner's `photo.db` or photo files.** Tests use
  generated fixtures; the only contact with real data is the read-only dry-run on a copy.

## 14. Implementation status

All packages of the original plan (contract, database, Shotwell import, media pipeline,
auth, library, ingest, edit rendering, geo, faces, phone sync, web UI, Android, iOS,
deployment and docs) are implemented. What is still open, what needs the owner (the
real-library dry run, phones, a Mac, a release build), the accepted risks and what was
verified only on synthetic data are listed in
[`docs/KNOWN-LIMITATIONS.md`](docs/KNOWN-LIMITATIONS.md).

## 15. Known limits (by platform design)

- iOS People cannot be read on-device (no public API); §11.3 describes the linking.
- iOS background upload is opportunistic by platform design.
- The iOS app cannot be compiled or tested on Linux; it needs a Mac with Xcode.
- Changes made in Shotwell after the import are picked up on a re-run only where the
  gallery value was not changed since (§5); changes made on the server are never
  written back to Shotwell.

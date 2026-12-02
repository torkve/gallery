# Known limitations

What is still open, unverified or deliberately accepted, checked against the code on
2026-11-29. Everything else of the original requirements and of the earlier gap lists
is implemented. Security-relevant items are explained in more depth in
[`SECURITY.md`](SECURITY.md#known-limitations).

- [Needs the owner](#needs-the-owner)
- [Not implemented](#not-implemented)
- [Accepted risks](#accepted-risks)
- [Protocol gaps](#protocol-gaps)
- [Verified only on synthetic data](#verified-only-on-synthetic-data)
- [Test and development gaps](#test-and-development-gaps)

## Needs the owner

These could not be done on the development machine (no real library by rule, no phone,
no Mac, no root, ~15 GB of free disk).

| What | Why it is open | How to close it |
|---|---|---|
| `gallery import-shotwell --dry-run` on a **copy** of the real `photo.db`, then the real import | Development never touches the real library. | [`IMPORT.md`](IMPORT.md); acceptance: zero unmapped rows, counts per entity match. |
| Android app on a real phone, including the Magisk / ROM system install | No device or emulator. Keystore/StrongBox properties, MediaStore behaviour and the persistent privileged app are untested. | [`android/README.md`](../android/README.md). Also re-check that MediaStore `_ID` is unique across images and videos on a phone with an SD card (assumed from the Android 10+ single `files` table and a single scanned volume below 10). |
| iOS app: run on an iPhone | The app and the upload extension compile on a GitHub macOS runner (Xcode 26.6, unsigned, simulator and device), and `GalleryCore` passes its tests on Linux and macOS. Nothing Apple-specific (SwiftUI, PhotoKit, Secure Enclave, background `URLSession`, the upload extension) has ever been run. See `ios/README.md`. |
| Release build and Docker image on the target host | Both were built and run on the development machine (see the verification section below), not on the server that will run them. | `cargo build --release -p gallery-server --bin gallery`; INSTALL.md §13. |
| systemd system-mode unit and encrypted credentials | No root and systemd 249 here: the unit was verified only with `systemd-analyze verify` and as a user-mode transient unit; `LoadCredentialEncrypted=` (systemd ≥ 250) never ran. | INSTALL.md §5, §7. |
| HEIC/AVIF through libheif's native codecs, and the owner's own phone files | On the host, `libde265-dev`/`libdav1d-dev` are not installed, so libheif parses but cannot decode, and every HEIC test there used the ffmpeg fallback. The Docker image links both libraries; only one generated HEIC was decoded in it. Public real phone samples were checked through the fallback (below), but none of the owner's files and no Live Photo HEIC+MOV pair. | Build with `libde265-dev libdav1d-dev` installed (INSTALL.md §1) and import real iPhone files. |
| Post-import backfill throughput on the real library | No benchmark on real data. | Watch `gallery jobs list` (OPERATIONS.md "Jobs and backfills"). |
| A real deployment (DNS name, public certificate, Caddy/nginx in front) | No public name. The Caddyfile and nginx config were validated and nginx proxied to a debug server on loopback; certificate issuance was not tried. | INSTALL.md §6. |

## Not implemented

- **HTTP/2 in TLS files mode.** ALPN offers `http/1.1` only (axum is built without its
  `http2` feature). Behind Caddy/nginx the proxy speaks HTTP/2 to browsers.
- **Key attestation** (Android Key Attestation, iOS App Attest).
  `auth.require_attestation = true` is refused at start; the server cannot prove that a
  device key is hardware-backed.
- **The `ort` (ONNX Runtime) face engine has never been executed.** It compiles behind
  `--features faces-ort`; no test runs it, and the `arcface-r100-int8` model needs it.
  The default `tract` engine is what was exercised.
- **No header-read timeout.** The server uses `axum::serve`, which configures no hyper
  timer, so a client that opens a connection and sends headers very slowly is not cut
  off by the server. A reverse proxy in front avoids this; in files mode the TLS
  handshake timeout (5 s) still applies.
- **TLS admission per /64 only** (files mode): 4096 pending handshakes in total, 16 per
  client /64, so one IPv6 /48 could fill the global cap. A reverse proxy avoids it.
- **No admin route to revoke another user's device or session**; use `gallery user
  disable|reset`.
- **No way to un-ignore content.** Removed or purged content stays on the "do not
  re-import" list forever.
- **No filesystem watcher.** Files copied into the tree by hand are found by the daily
  reconcile, `gallery jobs reconcile` or `POST /admin/reconcile`.
- **Motion photos keep only the still.** Google/Samsung motion photos (a JPEG with an
  appended MP4, or a Samsung HEIC with an `mpvd` box) are imported and rendered as
  photos; the embedded video is neither extracted nor playable.
- **Live Photos outside the phone protocol pair only still-first.** `gallery import`,
  the reconcile and browser uploads read the Apple content identifier (the still's
  maker-note tag 0x0011, the movie's QuickTime `com.apple.quicktime.content.identifier`)
  and attach a movie to the photo with the same identifier as its `live_movie`
  (importers handle stills before movies in one batch). A movie imported before its
  still, or a still imported before this version (no identifier recorded), stays an
  item of its own.
- **HEIF `iden` derived primary images** (an identity item that points at the coded
  image, as in Nokia conformance files C008, C014 and C039) are not decoded and report
  no size. No phone file using them was seen.
- **HDR stills are not tone-mapped.** 10-bit HEIF/AVIF with PQ or HLG transfer (for
  example Nikon/Sony `.HIF`) are reduced to 8 bits and shown as if SDR. BT.2020
  primaries are not converted; only Display P3 is converted to sRGB (from an ICC profile,
  or from `nclx` primaries 12). The pictures come out dim and flat, not wrong in
  geometry.
- **No previews of Canon CR3 RAW files.** CR3 is recognised and stored (download,
  export, Shotwell developments attached to it all work), but the embedded-preview
  reader understands TIFF-based RAW layouts and RAF only, so a CR3 without a JPEG
  development has no thumbnail or preview (`derivative_unavailable`). Rejecting CR3 at
  upload instead would lose the originals.
- **No event-name proposals.** `events.auto_name = true` names unnamed automatic events
  after their dominant place; with it off nothing proposes names.
- **iOS sends no `live_photo_id`** (no public API for the content identifier); it relies
  on the shared `local_id`, which the protocol allows.
- **No access log and no metrics endpoint**; use the reverse proxy's log,
  `/api/v1/health` and `/api/v1/admin/status`.

## Accepted risks

| Risk | Why it is accepted |
|---|---|
| **Hash-probing (existence) oracle.** A device can learn whether content whose bytes it already holds is in the library, via `/uploads/check`, `POST /uploads` or `finish`. | Inherent to deduplication. It reveals no id or metadata, needs the content itself (SHA-256 cannot be enumerated), and a per-device hit/miss limit would not stop a targeted probe while breaking the legitimate re-link of a whole library after a reinstall. The general per-client request limit bounds the volume. (PROTOCOL.md §6.1, SECURITY.md) |
| **Backup publish race on file systems without no-replace rename or hard links** (vfat/exFAT, some network file systems). There the snapshot is published by checking that the name is free and then renaming. | Gallery processes serialise the check and the rename on a lock file in the backup directory; only a foreign process that can create files in that private (0700) directory could race it, and such a process could delete the backups outright anyway. The final name never refers to an incomplete copy. |
| **Upload-token re-issue.** `POST /uploads` for content that already has an unfinished upload of the same device (or, for browsers, the same user) returns that upload with a fresh token and kills the old one; a browser-issued token is bound to the user, not to one session, so revoking any session of the user ends all of the user's browser upload tokens. | The security review's finding was rejected: the bytes must hash to the declared SHA-256 and size, so a token can only complete that one exact file; binding browser tokens to one session would break resuming an upload after a re-login or from another tab. Tokens die with device revocation, user disable/demotion/reset and session revocation. A `finish` already authorised by the old token when the re-issue happens still completes: the re-issue comes from the same device (or user), the result is that same file, and the import transaction still refuses it when a revocation cleared the token meanwhile. |
| **Face inference runs in the server process**, not in the sandboxed media worker. | The models are fixed files pinned by SHA-256, and the input is a raw pixel buffer that the sandboxed media worker decoded and scaled (`oriented_pixels`), never an uploaded file parsed in the server; moving inference into a worker as well would add a protocol for little gain. |
| **Sandbox path race.** Paths are checked beneath their root by the server and then handed to the media worker by name, not as a file descriptor; a swap of a path component between check and use is not prevented (for example, the location scan could then store the GPS of the file swapped in). Files the server streams itself (a directly playable video) are opened beneath the root, not by path. | A real fix needs fd passing in the media-worker protocol. The worker's Landlock rules still confine it to the library roots, staging and companions. |
| **Hidden media: content-existence oracle.** A user who is not an admin (any role that may upload) still learns from `/uploads/check`, `POST /uploads` or `finish` that content whose bytes they hold exists — and, since the answer then carries no id where it otherwise would (a browser session, a `library` device), that the matching item is hidden. Never its id (SECURITY.md "What upload answers disclose"). | The same oracle as above: deduplication needs it, and the bytes cannot be enumerated. |
| **Hidden media: repeated sync answers of a linking phone.** For an item an admin hid, a non-admin phone that merely linked it gets the answer a visible item would get (`rejected`/`not_owner`, `ignored`, `applied` for its favourite or album fields, a re-key), but nothing is written. Repeating the same delta can therefore differ: a repeated `favorite: true` or album set is `unchanged` for a visible item (the link's state already holds it) but `applied` again for the hidden one. The creating phone gets `unchanged` throughout. A re-key (`replaces_local_id`) of a frozen item is not applied either, so the phone's later deltas under the new local id without `replaces_local_id` answer `not_linked` where a visible item would answer `unchanged`; this heals when the phone uploads the asset again under its new id. | The phone learns no more than the change feed tells it anyway: a hidden item reads as deleted there for a non-admin. Making repeats exact would need per-link state kept for an item the phone cannot change. |
| **Hidden media: the upgrade locks every hidden item.** The upgrade that introduced `media.hidden_locked` locks every item hidden before it, including ones a phone hid itself or that arrived hidden under `upload_hidden` (who hid them was not recorded). Until an administrator unhides such an item, that phone's deltas and the metadata of its further uploads for it are ignored, as for an item an admin hid (the resources themselves are stored and attached). | Treating an unknown hider as the admin errs on the side of the owner's decision; unhiding (and hiding again from the phone) restores the phone's reach. |
| **Hidden media: link state after an unfreeze.** While an item is frozen a non-admin phone's link to it keeps its state as it was: when an administrator unhides it, a tag claimed before the freeze may stay on it without a link asserting it any more, and album sets the phone sent meanwhile are not re-applied (until it sends the albums again). | Rare (a freeze is an admin decision); the stray tag can be removed in the web UI. |
| **Hidden media: cached thumbnails.** A browser that loaded a thumbnail or preview before the item was hidden may keep it in its private cache (`immutable` derivative URLs) until the cache is cleared or the user logs out (`Clear-Site-Data`). | Re-validating every derivative would cost a round trip per thumbnail; the URL is no longer listed anywhere once the item is hidden, and the server answers `404` for a fresh request. |
| **Hidden media: names of otherwise empty entities.** Tags, events, import rolls and people whose only members are hidden stay listed (with zero counts). | Hiding an entity's name with its members would need per-entity visibility rules; the names reveal no media. |
| **Hidden media: admin counts.** Counts, time spans and covers of events, tags, import rolls, places and people leave hidden media out for administrators too (only `/duplicates` and the change feed are role-aware). | One set of aggregates for everybody keeps the queries simple and the harness (`tests/hidden_visibility.rs`) able to compare them; admins find hidden items in the Hidden view. |
| **Hidden media: change-feed entries of named entities.** Creating a tag or an event is a public change even when only hidden media caused it (a phone album tag or album event for a hidden item, a Shotwell event of rejected photos), as is merging events. Places are announced (a public `insert`) once, when they first get a visible item — by location, unhiding, restoring or a new dataset hierarchy, after every field of the change is applied (`places.announced`) — and get no entry when they stop being listed (they answer 404 then and list again later). Entries written before the change log recorded visibility were restricted on upgrade only for media (and faces on media) hidden at that moment; their old event, person and place entries stay public. | These names are listed anyway (row above); the feed only prompts clients to re-read. |
| **Import origin: device names.** `GET /media/origins` and the item detail name the paired phone that uploaded an item (and whether it was unpaired) to any caller who can see at least one item that phone uploaded; user names are never shown. | The name is the label the owner gave at pairing; a facet row and a detail exist only for visible items, so a phone whose uploads are all hidden is never named to a non-admin. |
| **Import origin: a re-paired phone shows as two origins.** Pairing the same phone again creates a new device, so its uploads before and after appear as two `device` rows (the older one marked unpaired). Uploads of a phone whose owner was deleted keep the origin `device`, with no device. | The origin is derived from the import rolls, which record the device id at upload time; merging devices would need an identity the pairing protocol does not have. |
| **Import origin: adopted items.** The origin is derived, not stored: an uploader's roll (`device`, `web`, `cli`) wins even when the Shotwell import later adopted the item; otherwise a Shotwell id makes it `shotwell` even if reconcile found it first; an upload answered `known`/`duplicate` creates no item, so the existing item keeps its origin. | No migration or backfill, and import rolls are never rewritten (device authority depends on the roll's device). |
| **Release-mode tests.** `cargo test --release` is not supported: the test harness switches the debug-only auth stub off in release builds, and tests that send `X-Gallery-Dev-Principal` then fail. | The stub must never exist in a release binary; the test suite is run in debug. |

## Protocol gaps

Stated in PROTOCOL.md §7.2 "Known gaps"; clients must not rely on more than that.

- **A device cannot drop a link.** No request removes an `asset_links` row; links go
  only with the media item or the device row. A deletion that is not propagated leaves
  the link in place.
- **No rule for `local_id` reuse.** The protocol assumes ids are not reused for
  different content. Today an upload or `known` link under an already linked
  `(local_id, resource_role)` re-points that link to the new item (carrying its album
  and favourite state); links of the old asset's other resources stay on the old item.
- **`rekey_conflict` does not resolve by itself** while both links exist. Android keeps backing off while a pending
  re-key of its own could still free the id; otherwise, after three attempts, it gives
  the re-key up and re-links the asset under its new id (the old link stays on the
  server). iOS drops the
  re-key at the first conflict and resends the rest of the delta after a back-off — so
  the rest is applied to whatever the new id is linked to. The two clients differ here.
- **Rust clients cannot parse per-link handles.** The wire `media_id` of `POST /uploads`
  `known` and `finish` `duplicate` may be negative for a device without the `library`
  scope (documented in the schema), but `gallery_types::MediaId` deserialisation accepts
  only positive values, so `CreateUploadResponse` / `FinishUploadResponse` cannot be
  deserialised by a Rust client in that case. The Kotlin and Swift clients store the
  value as a plain integer.

## Verified only on synthetic data

- **Shotwell import**: synthetic schema-20 databases built from Shotwell's DDL, covering
  every table and edge case; never a real library.
- **Shotwell schema 24** (0.32): read through column discovery; the fixture is built from
  documented column names only, without the 0.32 source.
- **Apple People import** (`gallery apple-people import`, `ios/tools/ApplePeopleExport`):
  synthetic exports and generated Photos databases only. The face-coordinate
  assumptions and whether the Mac's asset identifiers match the iPhone's are unverified
  ([`APPLE-PEOPLE.md`](APPLE-PEOPLE.md)).
- **Face recognition accuracy**: measured only on a small public evaluation set (43
  images, as reported by the faces package; `crates/gallery-faces/examples/faces_eval.rs`),
  not on the owner's photos.

## Test and development gaps

- Two test harnesses apply the library migrations without the `geo` namespace
  (`crates/gallery-library/tests/ingest.rs`, `crates/gallery-faces/tests/common`).
- The embedded web assets have no content type for `.md` (the top-level
  `web/README.md` is excluded from embedding), so two READMEs below `web/` are `.txt`
  files.
- The web smoke tests exercise duplicate compare/keep and several drag-and-drop paths
  (drag to sidebar, tag re-parent, global drop) only against the mock server.

## Verification done after this list was first written (2026-11-29)

These narrow the "Needs the owner" rows above; the rows stay because the real thing is
still the owner's step.

- **Shotwell import, real library, dry run.** `gallery import-shotwell --dry-run` was run
  on a private copy of the owner's `photo.db` (schema 20): 22 812 photos, 111 videos,
  777 events, 259 tags, 68 588 tag attachments, 7 persons and 10 faces mapped; 0 unmapped
  rows, 0 missing files, 0 files outside the library root; 35 skipped rows (34 backing
  files no photo uses, 1 tombstone); 241 lossy entries (broken down in the next item).
  The original database was byte-identical afterwards.
- **Shotwell import and server, real library, read-only.** Release build, throwaway
  `gallery.db`, photo directory mounted read-only for every process (systemd
  `ReadOnlyPaths=`; a write test failed with EROFS). The photo tree was identical before
  and after: 28 276 files, 157.5 GB, same newest mtime and same content, name and
  directory-mtime hashes, no new entries.
  - *Import* took 4.7 s and matched the dry run: 22 812 photos, 111 videos, 4 574 RAW
    developments, 331 rolls, 777 events, 259 tags, 68 588 attachments, 7 persons, 10 faces.
    0 unmapped, 0 missing. The 241 lossy entries are 177 RAWs whose camera development
    file is missing, 56 edits with locale-comma numbers and 8 clamped face boxes. A second
    run took 1.6 s and was a no-op: 0 inserted, 0 updated, 0 jobs.
  - *Reconcile* at first start added 581 files that were in the tree but not in Shotwell
    (514 JPG, 66 NEF, 1 MOV), for 23 504 items in total.
  - *API:* the timeline pages through 23 504 items. Month and day buckets each sum to
    23 504, with 426 undated items in the null-key bucket. Events: 777 plus 70 automatic
    ones for the new items. Tags: 259 plus 1 from keywords embedded in new files.
    Derivatives: thumb/256, thumb/512 and preview returned 200 with correct dimensions for
    293 sampled photos (150 JPG, 80 NEF, 40 RW2, 10 JPEG, 13 THM), for all 155
    Shotwell-edited items (9 crops matched the stored crop) and for all 112 video
    posters. Cold render times were 0.5–0.9 s at the median and 1.6 s at most. `original`
    with `Range` returned 206 for 40 of 40 items (416 when unsatisfiable, 304 on
    `If-None-Match`). `stream` played 78 videos directly. 34 answered 503 until their
    transcode finished (AVI and MTS then 200 `video/mp4`).
  - *Jobs* (20 min, default concurrency, 20 cores, with the sampling running alongside):
    - `sha256_backfill`: every file hashed in about 14 min.
    - `derivatives`: 200–240 items/min, about 2 h for the library.
    - `geo`: 300–460 items/min, about 1 h.
    - `faces`: about 115 photos/min, about 3.5 h. 2 458 photos gave 4 231 faces,
      128 clusters and 354 suggestions for all 7 persons; all 10 Shotwell faces were
      embedded.
    - `transcode`: 1 video/min.
  - *Geo and map:* 517 of 9 377 geo-scanned Shotwell items have GPS and a place
    (64 places). The 60 located new items were still waiting for their queued geo jobs.
    `/map/clusters` returned 2, 9, 16, 43, 147 and 295 clusters at zoom 0, 3, 6, 10, 14
    and 18; zoom 23 → 422. Duplicates: 5 groups of 2.
  - *Web UI* in headless Firefox: login with password + TOTP, the timeline, the viewer
    and 11 other routes, with no console errors or CSP violations.
  - *Failures:* 5 derivative jobs failed with "unrecognised file format" (Shotwell photos
    1640, 1668, 2250, 2251, 3358, all `.jpg`). These files are damaged at source: no JPEG
    marker at offset 0, and their MD5 equals Shotwell's.
  - *Found and fixed afterwards (not re-run on the real library):*
    - 12 Shotwell videos (VideoTable 4, 5, 6, 9, 12, 74, 104, 137–139, 141, 142; 11 MOV,
      1 MP4) carry rotation metadata. Their posters were portrait, but `width`/`height`
      said landscape: the importer stores orientation 1 for videos (Shotwell keeps no
      rotation). The import now enqueues a `video_probe` job per new video, which stores
      the worker's dimensions, orientation and duration. A `gallery.db` imported before
      this fix keeps the old values until the import is redone.
    - `cache.derivatives_mb` was enforced only by the hourly `cache_eviction`, whose first
      run was 1 h after start; the cache reached 3.5 GB against a 2 GB cap in 20 min.
      Commits now trigger a trim as soon as the cache crosses the budget, and the job
      runs at start-up and every 10 minutes.
- **Android on an emulator.** AOSP Android 13 (API 33, x86_64) against the real server
  over TLS: pairing, permissions, upload with matching SHA-256, albums → tags, GPS
  preserved, favourite → rating, background pickup in about 6 s, restart after reboot,
  resume after a server kill, revocation and unpair; the system-install mode placed by
  hand in `/system` (persistent, privileged, uploads with the app never opened). Details
  and the reproducible script: `android/README.md`, `android/scripts/emulator-e2e.sh`.
  Real hardware, StrongBox, vendor battery managers and the Magisk zip itself remain
  unverified.
- **Release build.** `cargo build --release -p gallery-server` succeeds (84 MB binary);
  first run, health, web UI, 401 without login, the 0600 setup-token file, clean SIGTERM
  shutdown and refusal of the dev stub were checked on it.
- **Docker image and compose stack.** `deploy/Dockerfile` built unchanged in about
  6 minutes into a 617 MB image. Checked on it:
  - first run up to the setup token, health, `HEALTHCHECK` healthy, all processes as
    uid 10001;
  - ffmpeg 7.1, native libheif codecs, thumbnails of a generated JPEG and HEIC, and an
    H.264 transcode of a generated AVI;
  - `gallery models list`, and a 0.4 s clean `docker stop`;
  - the worker's own seccomp filter under Docker's default profile (no override
    needed);
  - `deploy/compose.yaml` with Caddy answering on a published localhost port, under
    the hardening settings.

  Details: INSTALL.md §13. Certificate issuance and the nginx profile were not run.
- **Real phone-format samples (public, licensed for testing).** Through the sandboxed
  media worker and the ffmpeg fallback:
  - **Files:**
    - iPhone 7/8/11 Pro HEIC grids (512-px tiles, Display P3);
    - Samsung HEIC with `irot` (S10, S22 motion photo);
    - a Nikon 10-bit HLG `.HIF`;
    - Nokia HEIF conformance files (grid, `clap`, `irot`+`clap`+`imir`, Main 10,
      4:4:4);
    - AVIF from AOM/Link-U/Microsoft/Immich (rotation, both mirrors, crop, 10-bit,
      a 5×4 grid);
    - Pixel 8a and Samsung motion-photo JPEGs;
    - iPhone 12 Pro ProRAW and Pixel 6 Pro DNG;
    - an iPhone 14 Pro HEVC Live Photo movie and an iPhone 6 H.264 `.mov` with
      rotation.
  - **Comparison:** each oriented full-resolution decode was compared with an
    independent decoder. For HEIF/AVIF that was the system libheif 1.12 with libde265
    and dav1d; for JPEG/DNG previews, Pillow.
  - **Results:** every supported file matched at 42–62 dB PSNR, except 10-bit
    limited-range files. There libheif 1.12 itself is off: our decode matched the
    published lossless source at 36 dB, and the same image's 8-bit 4:4:4 version at
    43 dB.
  - **Fixed in `gallery-media`:**
    - 10-bit HEVC/AV1 failed;
    - `imir` was mirrored on the wrong axis;
    - `clap` was ignored;
    - a grid's colour profile on its tiles only was ignored (older iPhones: Display P3
      shown unconverted);
    - the `nclx` full-range flag was dropped when the matrix was unspecified.

  Video: posters were correctly oriented, the HEVC movie was marked for transcoding, and
  it and the rotated H.264 movie transcoded to H.264 High/AAC.
- **Tile proxy against the real provider.** One tile fetched from
  `tile.openstreetmap.org` through the proxy (256×256 PNG), served from cache on the
  second request, 401 anonymous, 422 out of range.

## Open findings from the final cross-review

The last Codex passes over the final code (package T, whole review groups) reported
these; they were assessed but not fixed. Findings of earlier passes that were fixed are
no longer listed.

| Where | Finding | Assessment |
|---|---|---|
| `gallery-faces/src/status.rs` | The "scanned" count accepts scan markers of an older rendition | Real, minor: after a RAW developer or version change the status can show a photo as scanned while the backfill rescans it. Display only. |
| `gallery-auth/src/service.rs` | A successful login does not clear the per-IP failure counter | Deliberate: clearing it on success would let anyone with one valid account reset the per-IP limit between guesses at other accounts. The counter forgets after 24 h. |
| `gallery-auth/src/store/users.rs` | `gallery user reinvite` issues a token for a disabled user that cannot be redeemed | Real, minor: enable the user first. |
| `gallery-db/src/backup.rs` | The next backup is scheduled from the start of the run, not its end | Real, low: only a backup longer than the interval (or reaching past the next daily slot) runs again at once; a SQLite snapshot takes seconds. |
| `gallery-db/src/migrate.rs` | Gaps in the recorded migration history are not refused | Real, low: only a hand-edited `schema_migrations` table has gaps. |
| `gallery-library/src/ingest/uploads.rs` | Concurrent `POST /uploads` re-issues for one upload are not serialised; a new row is committed before its staging file exists | Likely real, low–medium: one of two racing calls of the same device gets a dead token (it retries), and a PATCH racing the creating call can fail the upload. Needs the per-upload slot around creation and re-issue. |
| `gallery-library/src/sync/delta.rs` | The re-key conflict check misses an old id linking more media than the new id | Likely real, medium: `UPDATE OR IGNORE` can drop resource links of a multi-resource asset. The check must compare the media sets. |
| `gallery-library/src/ingest/mod.rs` | A failed rollback of a placement deletes its journal row anyway; a recovery row that fails is skipped by the running process until restart | Real, low–medium: the placed file can be left untracked (reconcile later imports it), and a failing recovery is retried only at the next start. |
| `gallery-library/src/ingest/versions.rs` | Version uploads check `uploads.min_free_mb` only before the first 8 MiB | Real, low: concurrent version uploads can dip below the free-space floor. |
| `gallery-library/src/service.rs` | A removal cancelled between moving files to the trash and deleting the rows leaves rows pointing at moved files | Real, medium (rare): the files are in the server trash directory; reconcile marks the rows offline. Needs a durable journal for removals. |
| `gallery-library/src/geo/job.rs` | Path is re-opened by the worker after the beneath-root check | Accepted risk (sandbox path race, above). |
| `gallery-media/src/video.rs` | ffprobe's container aliases (`mov,mp4,m4a,3gp,…`, `matroska,webm`) make H.264 3GP and VP9 MKV count as directly playable | Real, medium: such a video is never transcoded although `/stream` serves only MP4/MOV/WebM directly, so it does not play in the browser. The decision must use the sniffed format. |
| `gallery-library/tests/shotwell_import.rs` | Applies only faces migration 0001 (the face-rotation expectation reflects that schema); the bounded-retry test can hang instead of failing | Real, low: test fidelity only. |
| `gallery-library/tests/ingest.rs`, server and library tests (`geo_api.rs`, `integration_api.rs`, `uploads.rs`, `phone_people.rs`) | Weak or timing-dependent assertions (a cache-file count shared by several photos, a fixed sleep before aborting an upload) | Real, low: flake or blind-spot risk, no product impact. |
| `gallery-media/src/producer.rs` | The derivative cache key is the master's SHA-256, the item's `edits_rev` and the variant: two items with the same master (a duplicate) and different edits or developments at the same revision share renders | Real, medium (rare): needs the duplicate feature and differing edits at equal revisions. The key should include the effective rendition. |
| `gallery-media/src/cache.rs` | `remove_media` and `remove_stale_revisions` delete without the eviction lock | Real, low: a lookup or commit racing an explicit removal of the same item (purge, re-render after an edit) can fail once; a retry re-renders. |
| `gallery-library/tests/ingest.rs`, `tests/geo.rs` | The new video tests (probe, Live Photo pairing, geo without/with ffprobe) need ffmpeg and do not skip without it | Real, low: the suite fails instead of skipping on a host without ffmpeg (the development host and the Docker image have it). |
| `gallery-library/tests/perf.rs`, `tests/geo.rs` | Wall-clock bounds (2–3 s) inside the normal test run | Real, low: flake risk on a loaded runner. |
| `tests/web/*smoke*.py` | `--suite all` exits 0 when the server suites are skipped | Design choice: `all` means "whatever can run here"; an explicit suite exits 2. |
| `gallery-media/src/metadata/mod.rs` | HEIF without transform boxes ignores EXIF orientation | Not a defect: transform boxes supersede EXIF in HEIF, as in libheif. |

## iOS build pipeline (added 2026-11-29)

The iOS app is built on a GitHub macOS runner (`.github/workflows/ios.yml`). As of 2026-12-01 the unsigned `check` job is green on `macos-26`
with Xcode 26.6 and the iOS 26.5 SDK: the core's tests pass on macOS and the app and the
upload extension compile for the simulator and for a device. Getting there took four
rounds of fixes found only by the real compiler: API availability in the upload
extension (it now targets iOS 26.5), a missing `import PhotosUI`, and two SwiftUI section
initialisers.

Still open: the signed `release` job and the signing bootstrap have never run; the app has
never been launched on a simulator or a device; the iOS 27 PhotoKit calls from Apple's
documentation were removed because the runner has no iOS 27 SDK; whether the upload
extension's App ID needs an extra capability is unverified.

## Shotwell reader: findings from the last review passes (2026-11-29)

Fixed: a red-eye instance count taken from the database is now capped at 256 per photo
(more is refused and reported, instead of being iterated), and the report's
"rows the reader could not decode" counts distinct rows (several errors about one row
count once; a missing required column is not a row).

Open, assessed but not fixed. None affects the owner's library, where the import maps
every row:

| Where | Finding | Assessment |
|---|---|---|
| `shotwell-import/src/ids.rs` | A source id with a valid hex number followed by junk (`thumb…0001junk`) is treated as malformed, while Shotwell would resolve it to photo 1 | Real, low: only damaged ids; the reference is dropped with a report entry instead of kept with a warning. |
| `shotwell-import/src/reader.rs` | NULL or text in a saved search's numeric column is read as 0 without a report entry | Real, low: yields a rating-0 or epoch-date criterion from a damaged saved search. |
| `shotwell-import/src/tags.rs` | A flat tag literally named `A/B` gets the same canonical path as the hierarchical tag `/A/B` | Real, low: needs both tags to exist in one library. |

## Backup code: findings from a later review pass (2026-11-29)

Open, assessed but not fixed:

| Where | Finding | Assessment |
|---|---|---|
| `gallery-db/src/backup.rs` | Two snapshots running at once can each delete the other's just-published *corrupt* copy during cleanup, so a report can name a file that is gone | Real, low: needs two concurrent backups that both fail the integrity check. |
| `gallery-db/src/backup.rs` | If recording a finished backup in the database fails, the job retries the whole snapshot | Rejected earlier with reasoning: a retry needs a database write to claim the job, so a persistent write failure stops the loop, and a transient one costs one extra copy that retention removes. |
| `gallery-db/src/backup.rs` | Pruning judges a partial backup file stale by the timestamp in its name (older than 24 h), not by file activity or a lock, so it could unlink a partial that is still being written (Codex, 2026-12-01, confidence 82) | Real, low: needs a second gallery process on the same backup directory, or a single snapshot running for more than a day; the writer then fails to publish and the next run makes a new snapshot. Not fixed. |
| `gallery-server/src/disclosure.rs` | `finish_id` treats a missing upload row like a browser upload and returns the real media id; the row can vanish between finalisation and this read when the uploading device is deleted at that moment (uploads cascade), so an upload-only device could be told the real id instead of its per-device handle (Codex, 2026-12-01, confidence 86) | Real, low: the window is a single request racing the device's own deletion, and what leaks is one numeric id to a device whose credentials are being removed, so it cannot use it. Failing closed on a missing row would be the fix. Not fixed. |
| `gallery-library/src/ingest/versions.rs` | Adding a version places the file on disk before the database write; if the HTTP request is cancelled while that write is queued, the file stays without a row and a later reconcile may import it as a separate item (Codex, 2026-12-01, confidence 89) | Real, low: needs a client disconnect in a window of milliseconds; the visible effect is a stray duplicate item that can be removed. Running the placement and the write as one detached task would close it. Not fixed. |
| `gallery-library/src/ingest/reconcile.rs` | Reconcile hashes a file through one descriptor but commits by path, so a file replaced between hashing and commit is recorded with the old hash (Codex, 2026-12-01, confidence 87) | Real, low: the same family as the "file still being copied" row below; needs the library tree to change under a running reconcile. Not fixed. |
| `gallery-library/src/sync/links.rs` | When two local ids of one device point at the same item and both claim the same album event, re-pointing one of them moves the item out of that event although the other link still claims it (Codex, 2026-12-01, confidence 95) | Real, low: needs the phone to report one photo under two local ids in the same album and then re-link one; the item lands in an automatic event and can be moved back. The album-removal path already has the needed check; the relink path should use it too. Not fixed. |
| `gallery-library/src/geo/places.rs` | During a place refresh, handling a child can update its ancestor (hierarchy or Russian name) before the ancestor's own turn; the ancestor's check then sees no difference, so that update is missing from the refresh report and from the change log (Codex, 2026-12-01, confidence 91) | Real, low: only after replacing the geodata set, and only for a child place with a lower id than its parent; a client's cached place name stays stale until that place changes again or the client resyncs. Not fixed. |
| `gallery-library/src/bin/gallery-geodata-build.rs` | The builder reads each input dump fully into memory just to hash it (Codex, 2026-12-01, confidence 98) | Real, low: an offline build tool run once per geodata release; the alternate-names dump is several hundred MB, so it needs that much free RAM. A streaming hash would remove it. Not fixed. |
| `gallery-library/src/import/shotwell/session.rs` | A re-run recognises an already imported Shotwell row by `(table, id, time_created)`; Shotwell reuses ids, and `time_created` is nullable with one-second resolution, so a row deleted in Shotwell and replaced by a new one within the same second (or both without a timestamp) is taken for the old row (Codex, 2026-12-01, confidence 94) | Real, low: only matters when Shotwell keeps being used between import runs, and needs a delete of the newest row plus a new import in the same second. Adding the source path to the key would close it. Not fixed. |
| `gallery-library/src/import/shotwell/paths.rs` | When files outside the library root are grouped under a common extra root, the earlier "file is reachable" check is not repeated for the new root; a file reached through a symlink that leaves that root is imported as online although the server will refuse to open it (Codex, 2026-12-01, confidence 91) | Real, low: needs photos outside the library directory reached through a symlink; the item then shows as present but fails to load until the next reconcile marks it offline. Not fixed. |
| `gallery-library/src/import/shotwell/tail.rs` | An imported saved search whose 200-character name collides with an existing one gets a suffix without re-truncating, so its name exceeds the API limit and later edits of that search are rejected until it is renamed (Codex, 2026-12-01, confidence 96) | Real, minor: needs a saved-search name at the length limit that also collides. Not fixed. |
| `gallery-library/src/xmp.rs` | The sidecar sweep finds its place from the rows still in the change log; if the whole unread tail of the log is pruned before the sweep runs, it neither sees those changes nor starts a full pass, so the affected sidecars stay stale (Codex, 2026-12-01, confidence 98) | Real, low to medium for installations with XMP sidecars enabled (off by default): needs the sweep to lag behind change-log pruning; a later change to the same item, or a manual full sidecar pass, repairs it. Using the stored `pruned_through` boundary, as the changes API does, would fix it. Not fixed. |
| `gallery-library/src/xmp.rs` | When a sidecar turns out to be foreign, the rollback swaps names a second time without checking that the file is still the server's own; another program replacing the sidecar in that instant would have its new file deleted (Codex, 2026-12-01, confidence 90) | Real, low: needs another application to write the same sidecar within microseconds of the server. Not fixed. |
| `gallery-media/tests/worker.rs` | The sandbox tests assert that seccomp, Landlock and network denial are in force, although the worker treats them as best-effort and `docs/SECURITY.md` describes hosts where an outer policy prevents them (Codex, 2026-12-01, confidence 94) | Test-only: on such a host (some containers and CI runners) these tests fail while the worker behaves as designed. They pass on the development machine. Not fixed. |
| `gallery-media/tests/common/mod.rs` | The ffmpeg check only tests that ffmpeg and ffprobe start; an ffmpeg build without libx264, libx265, AAC or AC-3 encoders makes the video tests panic while generating fixtures instead of skipping (Codex, 2026-12-01, confidence 88) | Test-only. Not fixed. |
| `gallery-db/src/jobs/engine.rs` | The job dispatcher checks for shutdown before claiming a job but not after; if shutdown arrives while the claim is in flight, that one job is still started (Codex, 2026-12-01, confidence 96) | Real, low: at most one extra job per dispatcher starts during shutdown. It either finishes within the grace period or is killed and returned to the queue on the next start, as any in-flight job is. Re-checking the flag after the claim and releasing the job would close it. Not fixed. |
| `gallery-server/src/serve.rs` | When the job engine does not stop within the shutdown timeout, its task is detached rather than aborted (Codex, 2026-12-01, confidence 86) | Real, low: the process exits right after `serve()` returns, which ends the task; it would matter only to a program embedding the server and starting it again in the same runtime, which nothing does. Not fixed. |
| `gallery-library/src/ingest/derive.rs` | Codex (2026-12-01, confidence 94, third review round): when an export's snapshot has no stored SHA-256 for the master, the render computes it and stores it by media id alone, so after a master replacement during the export the old file's hash could land on the new master | Disputed by the Rust reviewer in the same round, with code references: the update is `WHERE id = ? AND sha256 IS NULL`, and both ways a master can change (replace in `ingest/commit.rs`, relocation in `ingest/reconcile.rs`) set `sha256`, so a stale snapshot cannot overwrite a changed row. What is left needs a relocated master, a different file at the old path and a second item with the same new hash, revision and metadata asking for the same variant. Not changed. |

## Password-only sign-in for local testing (added 2026-11-29)

`auth.allow_password_only = true` lets first-run setup (and an invitation) accept a
password with the TOTP code left empty, and lets an account that has no second factor
sign in with the password alone. It is off by default and the server refuses to start
with it unless it listens on loopback (or a unix socket) with no trusted reverse proxy.
Accounts that have a TOTP secret or a passkey still need it.

Behaviour to know:

- Turning the switch off again locks password-only accounts out until
  `gallery user reset`.
- A password-only account can change its password. Once it adds a passkey or TOTP, that
  factor cannot be removed again: the "never remove the last second factor" checks do
  not treat a bare password as a login path. Codex flagged this (confidence 96); it is
  kept on purpose, so the switch never lets an account be downgraded from two factors
  to one.

Open finding from the same review pass, unrelated to the switch:

| Where | Finding | Assessment |
|---|---|---|
| `gallery-server/src/ops_cli.rs` | `gallery root move` checks for running instances once and does not hold a lock while it rewrites root paths | Real, low: a server or import started in that instant would see the roots change under it. Run it with the server stopped, as the docs say. |
| `gallery-auth/src/admin.rs` | An admin deleting their own account produces an audit entry without an actor | Real, minor. |

## Findings from review re-runs on 2026-11-30 (no code changed)

These runs only restored review receipts; the findings are recorded, not fixed.

| Where | Finding | Assessment |
|---|---|---|
| `gallery-library/src/import/shotwell/media.rs` | Events assigned by the Shotwell import bypass the event invariants the normal mutation path enforces | Unassessed in detail; the import of the owner's library produced consistent events (777 imported, counts matched). |
| `gallery-library/src/import/shotwell/tail.rs` | An imported event cover is not checked to be a member of that event | Real, low: Shotwell data normally satisfies it; a damaged row could yield a cover from another event. |
| `gallery-library/src/service.rs` | Removal disposes of file paths from an ownership plan computed before the write | Real, low: needs a concurrent change of the same item between planning and removal. |
| `gallery-faces/src/index.rs` | A recognition pass can overwrite a user decision made in the same millisecond | Real, low: the optimistic check compares millisecond timestamps. |
| `gallery-media/src/decode.rs` | A failure to read the master's orientation is silently treated as "no rotation" | Real, low: the derivative would be unrotated instead of failing. |
| `gallery-library/src/geo/job.rs`, `service.rs` (purge) | Path-swap race; purge unlinking a re-adopted file | Already listed above as accepted risk / rejected with reasoning. |
| `gallery-library/tests/perf.rs` | Wall-clock assertions depend on machine load | Test hygiene. |

## Face models (updated 2026-11-30)

`arcface-w600k-r50` (the recogniser of InsightFace's `buffalo_l` pack, non-commercial
licence) is in the catalogue and runs on the built-in tract engine. On the 43-image
evaluation set: impostor pairs reach 0.24 (SFace: 0.42), identical twins 0.51–0.71,
genuine pairs have a median of 0.66; about 210 ms per face against 43 ms for SFace.
Select it with `[faces] recognizer = "arcface-w600k-r50"`; every face is re-embedded and
thresholds tuned for another model (notably `auto_confirm_threshold`) must be reviewed.

Open findings from the review of the faces crate, unrelated to the new model:

| Where | Finding | Assessment |
|---|---|---|
| `gallery-faces/src/pipeline.rs` | After a re-scan, a matched unreviewed suggestion keeps its old person and score until the next recognition pass | Real, low: briefly stale suggestion; it is re-evaluated because the face is marked unindexed. |
| `gallery-faces/src/ops.rs` | Merging people can reset suggestions of the target person without change-log entries for those faces | Real, low: a client relying on the change feed shows them until its next full refresh. |
| `gallery-faces/src/engine/ort.rs` | A failed ONNX Runtime initialisation is cached for the life of the process | Real, low: only the optional `ort` engine, which has never been run; restart after installing the library. |

## Findings from review re-runs after the first commit (2026-11-30, no code changed)

| Where | Finding | Assessment |
|---|---|---|
| `gallery-server/src/phone_people.rs` | The reference-face route buffers the body before checking its own 1 MiB limit, and its extractor error bypasses the API error envelope | Low: the body is still bounded by the global `[limits] max_body_kb` (2 MiB by default); the error shape is inconsistent with other routes. Not verified beyond reading the limits layer. |
| `gallery-auth/src/service.rs` | Consuming a one-time factor and creating the session are separate transactions | Real, low: a crash between them burns a TOTP step or recovery code without a session. |
| `gallery-db/src/changelog.rs` | Pruning can leave a stale "reset" boundary for clients | Real, low: a client may do one unnecessary full refresh. |
| `shotwell-import/src/snapshot.rs` | A read-only backup of a source in WAL mode may need to write its `-shm` file | Real, low: Shotwell uses a rollback journal, not WAL; the plain-copy mode exists for other cases. |
| `gallery-server/tests/uploads.rs` | A test does not check the response status and `Retry-After` header | Test hygiene. |
| Already listed above | Negative link handles in the Rust types; `root move` racing a server start; migration history gaps; the Live Photo test accepting 503 | See the earlier sections. |

## Findings from later review re-runs (2026-11-30, no code changed)

Recorded as reported; not individually verified.

| Where | Finding |
|---|---|
| `gallery-library/src/service.rs` (export) | Exporting the "current" variant ignores the requested JPEG transformations (size, quality), and the "include metadata" option is silently ignored. Fixed in the export phase (2026-12-01). |
| `gallery-library/src/media.rs` | Duplicating an item can claim a file path already reserved by another file. |
| `gallery-library/src/ingest/mod.rs` | A recovery row whose repair failed stays claimed and is not retried. |
| `gallery-library/src/ingest/reconcile.rs` | Reconcile can record the hash of a file that is still being copied into the library. |
| `gallery-library/src/ingest/versions.rs` | A version upload can use reserved free space before the check (listed earlier). |
| `gallery-library/tests/ingest.rs` | The ingest test database omits the geo schema (listed earlier). |

## Shotwell parity audit (2026-12-01)

The server's operations were compared with Shotwell 0.30's action tables. Tags, events,
saved searches, faces and single-photo editing were already covered. Added after the
audit: remove from library keeping files, duplicate, flip / revert / title / comment on a
selection, rating step keys, a Missing files page, a Folders view, events sort order,
and enhance / paste colour adjustments on a selection. What still differs:

| Area | Difference |
|---|---|
| Export | Renders (JPEG, PNG, TIFF, BMP) are never scaled up: a size bound larger than the photo keeps its size. "Include metadata" copies the photo file's EXIF only (JPEG and PNG; orientation reset, thumbnail and maker note dropped, capture time and GPS taken from the library, nothing if the JPEG block would exceed 64 KiB); a file without EXIF gets none, not even the library's time and place; title, comment, tags and rating are not written, and TIFF/BMP renders carry no metadata. TIFF output is uncompressed. An unedited non-RAW photo exported as "current" with metadata on and no format, size or quality chosen is sent as stored unless its location was set, cleared or supplied by a device in the library; such a file keeps its original capture time even when the time was set or shifted in the library, because the schema does not record whether `taken_*` came from the file or from the user (choosing a format or size, or turning metadata off, rewrites or drops it); videos and originals are always sent as stored with their own metadata. A render that fails while the archive streams cuts the download short instead of skipping the item. |
| Bulk enhance | Runs as one background job per photo. A colour adjustment made by hand between the request and the job is replaced by the job's result. A job gives up after three attempts (for example when the file keeps changing), and the photo then stays as it was although it was counted as queued. |
| Folders | Library roots are shown as "Library folder N": the API exposes root ids, not paths. `subfolders` without `folder_root` is ignored rather than rejected. |
| Slideshow | Fixed five-second delay, no transition or delay settings. |
| Sorting | Sort controls exist on the timeline only, not in event or tag views. |
| Undo | Only moving to the trash can be undone (the editor has its own history). |
| Viewers opened from the duplicates, upload and people pages | Remove from library and Duplicate are not offered there. |
| Not applicable to a server | Printing, "send to", set as desktop background, external editor, import from a camera. |

The new web actions are verified against the in-browser mock server only.

## Hidden photos are admin-only: open review findings (2026-12-01, third review round)

Left open under the three-round review cap. A follow-up change fixed the others (per-event scopes of bulk moves, hiding and deleting written in the same order, the mock's export tickets, a one-time client reload on upgrade); these remain.

| Where | Finding | Assessment |
|---|---|---|
| `/changes` | The auto event created by a hidden upload, and an event emptied by removing its last hidden member, have their insert/delete recorded as restricted, so a non-admin client keeps a ghost event or misses a new, empty one until it reloads (Rust reviewer, ~60) | Consistency, not a leak. |
| `/changes`, `/changes/head` | Gaps in sequence numbers show when and how many restricted changes happened (never ids or content) (Rust reviewer, ~50) | Inherent in one shared sequence. |

### Locked items and phone sync: open review findings (2026-12-01)

Both concern one phone asset whose resources ended up on two server items, one visible and one locked (possible only
after a merge across the hidden boundary was refused). Neither exposes anything to another user.

| Where | Finding | Assessment |
|---|---|---|
| `gallery-library/src/sync/delta.rs` (`linked_media`) | The delta decides "frozen" from the asset's preferred resource (the original). When the original is on a locked item and an edited or alternate resource is on a visible one, the whole delta is ignored, including the re-key and `cloud_id` update that should still reach the visible item's link rows (Codex, confidence 94). The opposite arrangement is handled and tested. | Real, low: the visible item of such a split asset stops following the phone's changes until an administrator unhides the other one. |
| `gallery-library/src/sync/delta.rs` (`merge_rekeyed_state`) | A partial re-key excludes locked rows from the move, but the merge that runs first copies `cloud_id` between matching variants without that exclusion, so a `cloud_id` of a locked row can be copied onto a visible row of the same phone (Codex, confidence 88) | Real, low: the identifier belongs to the same phone's own asset. |


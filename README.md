# Gallery

A self-hosted home photo server that **supersedes Shotwell**:

- It imports an existing Shotwell library **read-only**: every tag, event, rating, edit
  and face.
- It leaves the photo files where they are.
- It serves the library over HTTPS to a plain-JavaScript web UI and to Android and iOS
  backup apps.

One Rust binary (`gallery`) plus `ffmpeg`/`ffprobe`, one SQLite database, no Node, no
cloud.

> **Status:** implemented end to end on the server, web, Android and iOS side. It has
> **not** yet been run against the owner's real library, on real phones, or as a release
> build; the iOS app compiles on a GitHub macOS runner (Xcode 26.6, unsigned simulator and device builds) but has never been run. What is open is listed in
> [`docs/KNOWN-LIMITATIONS.md`](docs/KNOWN-LIMITATIONS.md).

## Features

Mapped to the original requirements. "Tested" means automated tests on generated data
(and, where noted, a run of the debug build); nothing here was tried on real photos,
real phones or a real deployment.

| Requirement | What exists | Verification |
|---|---|---|
| **Serve photos and videos** | Web UI: timeline with month scrubber, events, tags, people, map, search, flagged, last import, duplicates, trash. A viewer with zoom, video, Live Photo playback, an EXIF info panel and face boxes. Thumbnails and previews come from a sandboxed worker; originals are served with Range. Videos a browser cannot play (AVI, MTS, HEVC) get an H.264/AAC transcode. Formats: JPEG, PNG, TIFF, WebP, GIF, BMP, RAW (embedded preview or Shotwell's development), HEIC/AVIF. | API and headless-browser tests; a debug server imported a JPEG and an AVI with thumbnails and an MP4 transcode. HEIC only through the ffmpeg fallback (libheif codecs not installed). |
| **Import from Shotwell** | `gallery import-shotwell`: reads a *copy* of `photo.db` (schema 20; schema 24 best-effort), dry-run report, path maps, idempotent re-runs. Gallery-side changes always win; nothing is written back. The report is also in Admin. [`docs/IMPORT.md`](docs/IMPORT.md) | Synthetic Shotwell databases only. The dry run on a copy of the real database is the owner's step. |
| **Everything Shotwell does** | Hierarchical tags, events (create, rename, merge, split, cover), ratings −1…5, flags, titles, comments, trash, date adjustment. Non-destructive edits: rotate, flip, crop, straighten, colour adjustments, auto-enhance, red-eye, revert — rendered with a port of Shotwell's colour math, imported Shotwell edits included. RAW developer choice, externally edited versions (upload, choose as current), saved searches, duplicates, import rolls, ZIP export. | Unit, golden-image and API tests; browser smoke tests (duplicate actions and some drag-and-drop paths only against the mock server). |
| **Strong authentication** | Passkeys first. A password always needs TOTP or a passkey. Recovery codes, invitations, session management, re-authentication for sensitive actions. Phones use hardware-held keys with DPoP-bound short-lived tokens. Strict CSP, CSRF protection, request limits, audit log. No key attestation. [`docs/SECURITY.md`](docs/SECURITY.md) | API tests incl. WebAuthn with a software authenticator, DPoP, CSRF, headers; first run (setup token) with the debug build. |
| **Add / remove / modify** | Drag-and-drop and resumable uploads (web and phones), `gallery import <paths>`. Trash/restore, remove with or without files, purge, bulk edits, metadata and location editing. New files go into the same `%Y/%m/%d` tree Shotwell used, never overwriting. Optional `.xmp` sidecars. | API and ingest tests. |
| **EXIF-driven events and places** | Automatic events by Shotwell's day rule (04:00 boundary), joining existing events of that day, or a "smart" mode that splits days; optional naming after the dominant place (`events.auto_name`). Offline reverse geocoding against embedded GeoNames data (cities ≥ 15 000, regions, countries; English + Russian names), place search, manual location editing. | Unit and API tests. |
| **Map** | Leaflet map with server-side clustering. OpenStreetMap tiles through a caching server-side proxy, so the tile provider never sees what you look at. | API tests; browser smoke tests. |
| **Automatic face recognition** | YuNet detection and SFace embeddings (pure-Rust tract engine; ONNX Runtime optional and never executed). Recognition suggestions, incremental clustering, naming, merging, rejecting (remembered), manual boxes, assigning or dismissing whole clusters. Shotwell's faces become confirmed seeds. Models via `gallery models fetch` (pinned SHA-256), loaded without a restart. | Pipeline tests; the real models ran on a small public evaluation set and a debug server. Accuracy on the owner's photos unknown. |
| **Android backup, incl. system-install mode** | Kotlin app, no Google Play Services. MediaStore generation deltas, content-URI triggers, periodic sweep. Resumable uploads with Wi-Fi/charging/battery constraints. Album and favourite sync, optional deletion mirroring. **System-install mode**: the same APK as a persistent privileged app via a Magisk module or ROM build — never killed, starts at boot, no battery exemption needed. [`android/README.md`](android/README.md) | JVM unit tests against an independent fake server. Never run on a phone; the Magisk install is untested. |
| **iOS backup, structure and People linking** | Swift/SwiftUI app: PhotoKit persistent change tokens, background `URLSession` uploads, BGTasks, the PhotoKit background upload extension (iOS 26.1+). Originals, edited renditions, Live Photo movies, RAW+JPEG. Albums → tags `Albums/<name>` (or events), favourite → rating 5 or flag, hidden, bursts, screenshots, capture time/zone/location. People: contacts (contact photos as reference faces, proposed matches) and "this album is person X"; experimental Mac importer for Photos People (`ios/tools/ApplePeopleExport` + `gallery apple-people import`). Apple offers no public API for Photos People on iOS. [`ios/README.md`](ios/README.md) | Only the platform-independent `GalleryCore` package builds and passes its tests (on Linux); the app and extension compile on a GitHub macOS runner with Xcode 26.6 ([`ios/SETUP.md`](ios/SETUP.md)), unsigned, for simulator and device; nothing has been run on a simulator or a device. Apple People import tested on synthetic exports only. |

## Architecture

```
   browser (plain JS SPA)     Android app (Kotlin)     iOS app (Swift)
            │  cookies + CSRF header      │  DPoP-bound tokens, upload tokens
            └──────────────┬──────────────┘
                           │ HTTPS  (Caddy/nginx → loopback, or built-in rustls)
                ┌──────────▼───────────┐
                │    gallery serve     │ axum · /api/v1 · embedded web UI · job engine
                ├──────────┬───────────┼──────────────┬──────────────────┐
                │ gallery- │ gallery-  │ gallery-     │ shotwell-import  │
                │ auth     │ library   │ faces        │ (reads photo.db  │
                │          │ (ingest,  │ (tract/ort)  │  copy, read-only)│
                │          │  geo,sync)│              │                  │
                ├──────────┴──────┬────┴──────┬───────┴──────────────────┘
                │   gallery-db    │ gallery-  │ ⇄ gallery media-worker (child process:
                │ (writer actor,  │ media     │   Landlock + seccomp + rlimits) → ffmpeg
                │  readers, jobs) │           │
                └───────┬─────────┴─────┬─────┴──────────────┐
                    gallery.db     library tree (in place)   cache dir (derivatives)
```

- **One SQLite database** (WAL) holds the library metadata, users, devices, the job
  queue and the change log. There is one writer thread with short transactions and a
  pool of read-only connections. Daily online snapshots are integrity-checked.
- **Media files are never modified.** Edits are stored as data and rendered. Paths are
  stored relative to a library root.
- **All decoding runs in the sandboxed media worker**, never in the server process.
- **Background jobs** (hashing, thumbnails, transcodes, geocoding, faces, reconcile,
  backups, trash retention) run from a queue in the same database, at priorities that
  keep interactive work first.

## Repository layout

```
crates/gallery-types/     domain types, wire DTOs, error codes (the API contract)
crates/gallery-db/        SQLite: migrations, writer actor, readers, job engine, backups
crates/gallery-media/     metadata, decoding (JPEG/RAW/HEIC…), rendering, video, media worker + sandbox
crates/gallery-auth/      users, passkeys, passwords, TOTP, sessions, devices, DPoP
crates/gallery-library/   media/tags/events/search, ingest, Shotwell mapping, geo, phone sync
crates/gallery-faces/     face engine, recognition, clustering, people
crates/gallery-server/    axum server, routes, TLS, CLI (`gallery` binary)
crates/shotwell-import/   read-only reader of Shotwell's photo.db
web/                      web UI: plain ES modules, CSS, vendored Leaflet
android/                  Android app + system-install (Magisk/ROM) module
ios/                      iOS app (Xcode project spec) + platform-independent Swift package
deploy/                   systemd unit + drop-ins, Dockerfile, compose, Caddy/nginx, example config
docs/                     INSTALL, OPERATIONS, SECURITY, IMPORT, API (generated), PROTOCOL,
                          KNOWN-LIMITATIONS, GEODATA, APPLE-PEOPLE
tests/fixtures/           synthetic Shotwell database generators; tests/web/: browser smoke tests
```

## Quick start

Full instructions: [`docs/INSTALL.md`](docs/INSTALL.md). In short:

```sh
sudo apt install build-essential cmake pkg-config ffmpeg libde265-dev libdav1d-dev
cargo build --release -p gallery-server --bin gallery
sudo install -m 0755 target/release/gallery /usr/local/bin/gallery
sudo useradd --system --user-group --home-dir /var/lib/gallery --shell /usr/sbin/nologin gallery
sudo install -d -o gallery -g gallery -m 0750 /var/lib/gallery /var/cache/gallery
sudo install -D -m 0640 -g gallery deploy/gallery.example.toml /etc/gallery/gallery.toml   # edit it
sudo -u gallery gallery models list                        # validates the config
# key material → INSTALL.md §5;  Shotwell import → docs/IMPORT.md (before the first start)
sudo install -m 0644 deploy/gallery.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now gallery
sudo cat /var/lib/gallery/setup-token                       # one-time setup token (60 min)
# put Caddy in front (deploy/Caddyfile), open https://your.name/ and create the admin passkey
sudo -u gallery gallery models fetch                        # loaded without a restart
```

Or with Docker (config, secrets and the Shotwell import come first): see INSTALL.md §13.
The image build is unverified.

Day-to-day operation (backups, restore, upgrades, jobs, troubleshooting):
[`docs/OPERATIONS.md`](docs/OPERATIONS.md).

## Status

Verified on the development machine (Ubuntu 22.04, kernel 6.8, systemd 249, ffmpeg
4.4.2) with the **debug** build. The first table was run for the documentation; the
second is as reported by the packages that built those parts and was not re-run here.

| Area | State |
|---|---|
| Server start-up flow | Re-run on 2026-11-29 in a temp dir with `deploy/gallery.example.toml` (paths adjusted): migrations of every namespace, setup token in `<data_dir>/setup-token` (no terminal), `/api/v1/health`, `/api/v1/auth/state`; CLI `user add/list`, `jobs list/reconcile`, `backup`, `root list`, `root move` (refused while the server ran, done after it stopped), `models list/verify`; `--help` of every subcommand. Earlier runs: graceful SIGTERM, reconcile import of a JPEG and an AVI with thumbnails and an MP4 transcode, `import`, a backup → restore drill, `models fetch`, face models loading and a face scan. |
| Config | `deploy/gallery.example.toml` covers every key of `config.rs` and validates (`gallery models list`). |
| systemd unit | `systemd-analyze verify` clean (except `LoadCredentialEncrypted` being unknown to systemd 249). The sandbox exercised in a user-mode transient unit: server, worker, ffmpeg, credentials, `ProtectHome=tmpfs` + `BindPaths`. `systemd-analyze security` 1.6 OK. The system-mode unit was never started (no root). |
| Reverse proxy | nginx config: `nginx -t` and proxying to a live server. Caddyfile: `caddy validate`. X-Forwarded-For handling and the CSRF rejection checked against the live server. |

| Area (reported by the implementing packages) | State |
|---|---|
| Server crates | Unit and integration tests per crate. API tests over an in-process server, including WebAuthn with a software authenticator, DPoP, CSRF and headers; contract tests (router ↔ route catalogue, generated API docs, PROTOCOL.md examples). Shotwell import on synthetic Shotwell databases. Golden-image tests of the edit rendering. |
| Web UI | Headless-browser smoke tests (`tests/web/`, see `web/README.md`). Some flows (duplicates, several drag-and-drop paths) only in mock mode. |
| Android | JVM unit tests against an independent fake server; debug/system APK and Magisk module tasks (see `android/README.md`). |
| iOS | The platform-independent `GalleryCore` package builds and passes its tests on Linux. |

Also done here: a dry run of the Shotwell import on a copy of the real `photo.db` (all
rows mapped, no missing files), an end-to-end run of the Android app on an Android 13
emulator in both install modes, a release build with a first-run smoke test, and a tile
fetch through the proxy from the real tile provider.

Not done here and needing the owner: the real (non-dry) Shotwell import, the apps on real
phones (incl. the Magisk system install), the first iOS build on a GitHub macOS runner (`ios/SETUP.md`), the Docker image, a
real deployment with DNS and a certificate, and native libheif HEIC decoding. Details, the features that are not implemented, the
accepted risks and what was verified only on synthetic data:
[`docs/KNOWN-LIMITATIONS.md`](docs/KNOWN-LIMITATIONS.md). Security specifics:
[`docs/SECURITY.md`](docs/SECURITY.md#known-limitations).

## Licences of bundled third-party data and models

| Component | Where | Licence | Obligation |
|---|---|---|---|
| GeoNames place data (snapshot 2026-11-28, modified extract) | compiled into the binary (`crates/gallery-library/src/geo/data/geonames.tsv`) | [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) | Attribution "Place names: GeoNames (https://www.geonames.org/), licensed under CC BY 4.0" is shown by the web map (`places_attribution`). See [`docs/GEODATA.md`](docs/GEODATA.md). |
| Leaflet 1.9.4 | `web/vendor/leaflet/` (embedded) | BSD-2-Clause, © Volodymyr Agafonkin, CloudMade | Licence text shipped in `web/vendor/leaflet/LICENSE.txt`. |
| YuNet face detector (`face_detection_yunet_2026may.onnx`) | downloaded by `gallery models fetch` (not in the repository) | MIT, © 2020 Shiqi Yu (OpenCV Zoo) | Keep the notice if you redistribute the file. |
| SFace face recogniser (`face_recognition_sface_2021dec.onnx`) | downloaded by `gallery models fetch` | Apache-2.0 (as granted by OpenCV Zoo) | Keep the licence if you redistribute the file. |
| Map tiles | fetched at run time from `map.tile_url` (default OpenStreetMap) | © OpenStreetMap contributors, ODbL; the tile service has a usage policy | Attribution shown on the map; respect https://operations.osmfoundation.org/policies/tiles/ |

The optional `arcface-r100-int8` model (ONNX Model Zoo, stated Apache-2.0, unclear
training-data provenance) is an explicit opt-in and never fetched by default. Rust crate
dependencies keep their own licences (see `Cargo.lock`).

## Licence

The project is released under the MIT licence ([`LICENSE`](LICENSE)). Contributions are
welcome under [Torkve's Code of Conduct](CODE_OF_CONDUCT.md).

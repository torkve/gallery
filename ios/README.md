# Gallery Backup — iOS app

Swift / SwiftUI client (iOS 16+) that backs up the iPhone photo library to the gallery
server and links iOS library structure (albums, favourites, hidden, edits, Live Photos,
bursts, people) to the server. It implements [`docs/PROTOCOL.md`](../docs/PROTOCOL.md)
in its final (phase 7) revision — per-item `/sync/assets` outcomes, opaque link handles,
`replaces_local_id`, `album_ids`, `DELETE /devices/self`, `DELETE /uploads/{id}`, the `people`
device scope — and DESIGN.md §11.3.

**This tree was written on Linux. Nothing Apple-specific has been compiled.** The project
is split so that as much logic as possible lives in a platform-independent Swift package
that *does* build and test on Linux; everything that needs Apple frameworks is a thin layer
written against Apple's documented APIs; it compiles on CI (Xcode 26.6) but has never been run. See
[What is verified](#what-is-verified-and-what-is-not).

## Layout

```
ios/
  GalleryCore/                Swift package — builds and tests on Linux and macOS
    Sources/GalleryCore/
      Crypto/                 base64url, hex, DER⇄R‖S ECDSA, JWK + RFC 7638 thumbprint,
                              streaming SHA-256, file slicing; DeviceSigningKey protocol
      DPoP/                   DPoP proof builder (PROTOCOL.md §2)
      Pairing/                QR payload / origin parsing (§3.1)
      API/                    DTOs, error mapping, GalleryClient (actor): nonce retry, token
                              cache/refresh, clock-skew correction, upload-token routes,
                              people routes, DELETE /devices/self; URLSessionTransport
      Upload/                 UploadEngine (export+hash → check → create → PATCH/HEAD → finish),
                              BackgroundTransferCoordinator (background URLSession tasks),
                              ExtensionJobPlanner (PhotoKit upload extension), StagingArea
      Sync/                   AssetSnapshot + ResourceMapping, LibraryMerge, ScanApplier
                              (persistent-change deltas / full scans / re-keying), DeltaSync +
                              DeltaPlanner (/sync/assets), SyncCoordinator (one backup cycle)
      Store/                  StateStore protocol, InMemoryStateStore, SQLiteStateStore
      People/                 person-link model, contact match proposals
      Policy/                 BackupSettings, TransferPolicy (Wi-Fi/cellular, Low Data, Low
                              Power, charging), BackgroundChunkPolicy
    Sources/CSQLite/          system-library module map for libsqlite3
    Tests/GalleryCoreTests/   173 XCTest cases + an in-process fake server
    scripts/swift-linux.sh    build/test wrapper for the Linux toolchain
  GalleryApp/                 Apple-only layer (compiles on CI; never run)
    project.yml               XcodeGen spec: app target + upload extension target
    App/                      SwiftUI app, BackupController, background session, BG tasks,
                              conditions monitor, people model, UI, en/ru localisation,
                              Info.plist, entitlements
    Shared/                   compiled into app and extension: app-group paths, Secure Enclave
                              key + keychain pairing record, PhotoKit scanner/exporter,
                              BackupServices wiring
    UploadExtension/          PhotoKit background resource upload extension (iOS 26.1+)
  tools/ApplePeopleExport/    EXPERIMENTAL Mac tool: Photos People → JSON (separate package)
```

## Building

### Linux (the platform-independent package)

The swift.org toolchain lives in the git-ignored `ios/.toolchain/` (Swift 6.4.2 for Ubuntu
22.04, GPG-verified against swift.org's release key, trimmed of LLDB/SourceKit/static
libraries to 2.6 GB):

```sh
mkdir -p ios/.toolchain/dl && cd ios/.toolchain
curl -LO https://download.swift.org/swift-6.4.2-release/ubuntu2204/swift-6.4.2-RELEASE/swift-6.4.2-RELEASE-ubuntu22.04.tar.gz{,.sig}
curl -L https://www.swift.org/keys/all-keys.asc | GNUPGHOME=$PWD/gnupg gpg --import
GNUPGHOME=$PWD/gnupg gpg --verify swift-6.4.2-RELEASE-ubuntu22.04.tar.gz.sig
mkdir swift && tar -xzf swift-6.4.2-RELEASE-ubuntu22.04.tar.gz -C swift --strip-components=1

cd ios/GalleryCore
scripts/swift-linux.sh build
scripts/swift-linux.sh test
```

Needs `libsqlite3-dev` (`sqlite3.h`). `scripts/swift-linux.sh` puts the toolchain on
`PATH` and, on hosts where clang selects a GCC without C++ headers (this Ubuntu 22.04 box
has the gcc-12 runtime but only `libstdc++-11-dev`; swift-crypto's BoringSSL needs
`<memory>`), passes `--gcc-install-dir` for GCC 11 (override with `GALLERY_GCC_DIR`).

Result on this machine (2026-11-29):

```
$ scripts/swift-linux.sh build
Build complete! (10.85 secs)
$ scripts/swift-linux.sh test
Test Suite 'All tests' passed at 2026-11-29 06:26:12.975
	 Executed 173 tests, with 0 failures (0 unexpected) in 3.718 (3.718) seconds
```

### GitHub Actions (the app, no Mac needed)

The app is built on a GitHub macOS runner: `.github/workflows/ios.yml` runs the core's
tests, generates the project with XcodeGen and compiles the app and the upload extension
unsigned on every push that touches `ios/`; with signing configured it also delivers to
TestFlight and as an ad-hoc OTA release. Setup, variables and secrets: [`SETUP.md`](SETUP.md).
The `check` job is green with Xcode 26.6; the signed lanes have not run yet.

### macOS (the app, locally)

Needs Xcode 26.6 or newer (the upload extension uses PhotoKit symbols up to iOS 26.5) and
[XcodeGen](https://github.com/yonaskolb/XcodeGen):

```sh
brew install xcodegen
cd ios/GalleryApp
# cp Config/Signing.xcconfig.sample Config/Signing.xcconfig and edit it:
# DEVELOPMENT_TEAM, GALLERY_BUNDLE_ID (reverse-DNS you own), GALLERY_SERVER_ORIGIN
# (your server's public URL, written as https:/$()/photos.example.org in an xcconfig)
xcodegen generate
open GalleryBackup.xcodeproj
```

The generated `GalleryBackup.xcodeproj` is git-ignored. In the Apple Developer portal the
bundle ids need the App Groups capability (`group.<GALLERY_BUNDLE_ID>`); the keychain group
`<TeamID>.<GALLERY_BUNDLE_ID>.shared` needs no portal setup. Unit tests of the core run on a
Mac with `cd ios/GalleryCore && swift test` (swift-crypto uses CryptoKit there).

The Secure Enclave and the upload extension are not available in the simulator: test on a
physical device. `GALLERY_SERVER_ORIGIN` must be set at build time because Apple requires
the upload extension's `BackgroundUploadURLBase` as a static Info.plist value; the app
enables the extension only when the paired server equals it, otherwise it relies on the
other three mechanisms.

## How it works

**Pairing.** QR scan (VisionKit `DataScannerViewController` where supported, an
`AVCaptureMetadataOutput` reader otherwise) or pasted `gallery-pair:v1?…`. The server origin
is shown before connecting. A P-256 key is created in the Secure Enclave
(`kSecAttrTokenIDSecureEnclave`, permanent, non-exportable, access control
`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` + `.privateKeyUsage`, no user presence,
shared keychain access group so the extension can sign). `POST /devices/pair` does the nonce
dance; the pairing record (origin, device id, scopes) goes to the keychain. Scopes are chosen
when the code is created in the browser — a device cannot ask for any — so the pairing screen
says to tick “People” there for people linking. A scope the creator's role cannot grant is
refused in the browser when the code is created (PROTOCOL.md §3.1), not by `/devices/pair`;
a `403` at pairing is still shown as such. Unpair calls `DELETE /devices/self` (best effort, at most 20 s, no transport retry: an already revoked
device counts as told; when the server is unreachable the app says to remove the device in the
browser too) and wipes the key, keychain record, database and staging files. `401
device_revoked` from any call — app, BG task, People screen or upload extension — stops the
work, wipes the same state and tells the user (the notice survives in the app group when the
extension found out); nothing is retried with the dead key.

**State.** One SQLite database and a staging directory in the app-group container (shared
with the extension, excluded from backups, `completeUntilFirstUserAuthentication`). Every
resource of an asset (`original`, `edited`, `live_movie`, `alternate`) is its own record with
the state machine `discovered → hashed → ready → uploading → done` (+ `failed`, `ignored`,
`excluded`); each transition is written before the next network call.

**Concurrency.** The foreground engine, background-session planning, `HEAD`/`finish`
helpers and the upload extension (a separate process on the same SQLite file) claim a
resource atomically (`BEGIN IMMEDIATE`, conditional on it being unowned) before working on
it; engine runs renew their lease on every uploaded chunk and release their claims when
they end; expired claims (crashed runs > 6 h, extension jobs > 24 h — counted as a job
failure, two of which route the resource to background sessions — or with the extension
off) are taken back at the next cycle with conditional updates that only touch the owner.
Re-keyed assets are moved atomically to their new local id in the same step that notices
the old id is gone, so they are never stored as "deleted"; while a transfer owns one of
their resources the move waits: the pair (with the latest snapshot of the new id) is kept in
a `pending_rekeys` table updated atomically by both processes, later scans of the new id
update that snapshot instead of creating a second asset, and housekeeping completes the move
and merges the snapshot. Every write by a claimant (engine, background-task completion,
`HEAD`/`finish` helpers, extension job results) is conditional on still holding the claim, so
a stalled or superseded worker never overwrites newer state or re-creates a moved row. Exports
go to a unique temporary file and are renamed into place only when complete. One cycle runs
at a time per process. Merge decisions that hit an owned resource (a newer edit, a revert)
are recorded as pending and applied once it is released. Each cycle starts with
housekeeping (expired claims, pending actions, unreferenced staging files).

**Detection.** `PHPhotoLibrary.fetchPersistentChanges(since:)` with the serialised
`PHPersistentChangeToken` (`ptok:<base64 NSKeyedArchiver>`, also sent as the `/sync/assets`
cursor); album changes come in as asset-collection changes and are expanded to the member
assets (old membership from the store). An expired/unavailable token falls back to a full
enumeration with album membership computed once. Hidden assets and all burst frames are
included in fetches; the server rules decide what is uploaded.

**Per asset** (`ResourceMapping`): `.photo`/`.video` → `original`; `.alternatePhoto`
(RAW+JPEG) → `alternate`; `.fullSizePhoto`/`.fullSizeVideo` → `edited`; `.pairedVideo` →
`live_movie`. Adjustment data, adjustment bases, proxies and the edited Live Photo movie
(`.fullSizePairedVideo`) are not uploaded. Resources are streamed to a staging file with
`PHAssetResourceManager.writeData(for:toFile:options:)` (iCloud download only when the
network rules allow it, with progress), hashed, then uploaded; the staged copy is deleted
once done. Exports ahead of uploads are capped (2 GiB).

**Linking (§11.3 table).**

| iOS | What the app does |
|---|---|
| User album | `client_meta.albums` + parallel `album_ids` (`PHAssetCollection.localIdentifier`) at upload; later membership changes as the complete `albums`/`album_ids` set in `/sync/assets` (same-named albums stay distinct by id) |
| Favourite | `favorite: true` in `client_meta` (only positive claims, so a known item's rating 5 set elsewhere is not reset); changes as deltas; the server's `rules.favorite` maps it |
| Hidden | not uploaded unless `rules.upload_hidden` (and the user's toggle); later hide/unhide of uploaded items as `hidden` deltas |
| Capture time, location | `taken_at`, `location` in `client_meta`; phone-side changes as deltas. PhotoKit has no capture time zone: the current zone is recorded only for assets created within the last hour |
| Edited asset | `edited` resource; a new modification date re-exports it and uploads only if the bytes changed; a revert (rendition gone) sends `edited: false` once |
| Live Photo | `live_movie` resource with the same `local_id` |
| Burst | all frames (`includeAllBurstAssets`), `burst_id`, `burst_picked` = user pick (or representative) |
| Screenshots / screen recordings | `screenshot: true`; excluded when `rules.screenshots = exclude` or the user turns them off |
| Deletion | reported only when `rules.propagate_deletions` **and** the user's toggle allow it (server trashes, capped per call; a deletion `rejected` for `delete_cap_exceeded` stays pending, the rules are refreshed and it is sent again); otherwise the record is forgotten locally. Vanished assets count as deleted only with full access and when plausible (≤ 20 or ≤ half). An unfinished upload of a deleted/excluded asset is discarded with `DELETE /uploads/{id}` |
| New local id for the same iCloud asset | re-keyed by `PHCloudIdentifier`, `replaces_local_id` delta before any further upload of that asset |

**Sync outcomes (PROTOCOL.md §7.2).** `applied`/`unchanged`/`ignored` acknowledge what was
sent. `rejected` + `not_owner` (creator-only fields on content this device merely linked) is
final: the link's own fields were applied, so the item is acknowledged and never resent.
`rejected` + `delete_cap_exceeded` and outcomes this client does not know keep the item pending
for a later call. `invalid` and `rekey_conflict` are per-item errors in the history, retried
only after an exponential backoff (1 min … 6 h); a `rekey_conflict` also drops the re-key, which
can never succeed, so the asset's uploads stop waiting for it. The server stores a cursor only
for a call without rejections: the client sends it only with the last call of a pass and only
when nothing was left pending, and records the cursor each response reports. `media_id` values
are opaque — a negative per-link handle for content this device only linked, absent in
`/uploads/check` and `/sync/assets` — and are stored, never used in another call.

**Server back-pressure.** A `429` or `503` with `Retry-After` (also from the global request
limits) holds back every request of the client until it has passed (kept in full; only values
above 30 days are clamped, as garbage) — such calls fail at once
without touching the network — and stops the current cycle with that delay (background tasks,
the extension and the People screen included).

**Background (§11.3 (a)–(d)).**

- **(a) PhotoKit background resource upload extension.** Verified on developer.apple.com
  (pages fetched 2026-11-29, see below): it exists from **iOS 26.1** as the ExtensionKit
  extension point `com.apple.photos.background-upload`, protocol
  `PHBackgroundResourceUploadExtension` (`process() -> PHBackgroundResourceUploadProcessingResult`,
  `notifyTermination()`), deprecated in iOS 27 in favour of the async
  `PHBackgroundResourceUploadJobExtension` (`processJobs()`, `willTerminate()`). The host app
  enables it with `PHPhotoLibrary.setUploadJobExtensionEnabled(_:)` (iOS 26.1; iOS 27:
  `enableUploadJobExtension(with: PHAssetResourceUploadJobOptions)` with
  `preventsExpensiveNetworkAccess`) and needs full library access. Jobs are created with
  `PHAssetResourceUploadJobChangeRequest.createJob(destination:resource:)` (26.1, deprecated) /
  `creationRequestForJob(destination:resource:)` (26.4+) inside a change block, limited by
  `PHAssetResourceUploadJob.jobLimit` (`PHPhotosError.limitExceeded`), fetched with
  `fetchJobs(action: .acknowledge | .retry | .process, …)` and acknowledged;
  `responseHeaderFields` (lower-cased) and a sanitised `error` are all the result carries.
  Info.plist needs `EXAppExtensionAttributes/EXExtensionPointIdentifier` and
  `BackgroundUploadURLBase`. One job = one resource uploaded in **one** request to a fixed
  `URLRequest`; Apple's DTS states there is no chunking, and that the system resumes with
  the IETF resumable-upload draft (`OPTIONS` preflight with `Upload-Limit`, `104 Upload
  Resumption Supported`) or expects `501` to `OPTIONS` from servers without it.
  Implemented: the job's destination is our `PATCH /uploads/{id}` with `Upload-Token`,
  `Upload-Offset: 0`, `Content-Type: application/offset+octet-stream`; only uploads at offset
  0 become jobs; each job attempt is claimed with a fresh generation id that also travels in
  the destination as `X-Gallery-Job` (iOS 26.1 gives no job id at creation; the job's
  `destination` is readable at completion), so late completions of older attempts are
  ignored and the claim is held until `finish` is reported; finished jobs are mapped back (`upload-offset` header = size → `finish` with
  the upload token), failures reset the offset (→ `HEAD`) and after two failures the resource
  moves to (b). The extension also runs a bounded prepare-only cycle (scan, deltas,
  export+hash, `POST /uploads` signed with the shared Secure Enclave key) — change-history
  scans only, never a full enumeration — then resolves unknown offsets with `HEAD` and
  finishes uploads whose bytes all arrived. The app takes back jobs the extension will not
  report (extension off, or a claim older than 24 h, e.g. when the system never schedules it).
- **(b) Background `URLSession`.** Upload tasks from files with method `PATCH` and the
  headers fixed at creation (the reason `Upload-Token` exists). Offset 0 sends the staged file
  itself; a resumed upload sends a copy of the remainder (≤ 1 GiB, ≤ ¼ of free space). The
  descriptor in `taskDescription` maps completions back after a relaunch; on
  `handleEventsForBackgroundURLSession` the app learns unknown offsets with `HEAD` (token
  only), queues the next tasks (`finish` too, as an empty-body upload task) and then calls the
  completion handler. Cellular/Low Data rules are per request
  (`allowsCellularAccess`, `allowsExpensiveNetworkAccess`, `allowsConstrainedNetworkAccess`).
- **(c) `BGAppRefreshTask` + `BGProcessingTask`.** Refresh (~22 s budget): rules, scan,
  deltas, prepare-only uploads, hand bytes to (b). Processing (requires network, optionally
  external power): the full cycle with in-process `PATCH`, then hand-off to (b).
- **(d) Library change observation.** `PHPhotoLibraryChangeObserver` while the app runs
  (debounced cycle). iOS does not wake an app for library changes; outside the app this role
  is played by the upload extension (the system re-invokes it after library changes).

Constraints (all in `TransferPolicy`, tested): Wi-Fi only vs cellular (separately for
videos: the engine skips video assets and background tasks/extension jobs get per-request
cellular flags), Low Data Mode (on any network), Low Power Mode, charging; a failing
`/sync/assets` (e.g. no `sync` scope) is reported but never blocks uploads; the UI says that backup is reliable but
not instantaneous.

**People.** Apple has no public API for the Photos People data on iOS; the People screen says
so. It needs the `people` device scope (or `library`), checked against the live token; without
it (or on `403 scope_missing`) the screen explains how to get it — a new pairing code with
“People” ticked — and backup is unaffected. *Contacts link*: with explicit consent (toggle +
`CNContactStore` permission) contacts are listed, server proposals (`GET
/people/contact-matches`) and unambiguous name matches are offered for confirmation, a
confirmed link is `POST /people/{id}/links {source: contact, external_id:
CNContact.identifier, device_id, label}` and the contact thumbnail is sent as a reference
face (`POST /people/{id}/reference-faces`). *Album link*: "this album is person X" →
`{source: album, external_id: album localIdentifier, label: album title}`.

**UI.** Pairing, status / progress / history with per-item errors (server code + HTTP
status), sources (all photos or selected albums, videos, screenshots, hidden, server rules),
people, settings (network, power, iCloud downloads, upload extension, deletions, device
info, unpair). English and Russian (`Localizable.strings`, `InfoPlist.strings`).

## What is verified and what is not

**Verified on Linux (Swift 6.4.2, `swift test`, 173 tests):** everything in `GalleryCore`:
DER⇄R‖S with low-S normalisation (signatures checked by swift-crypto's independent ES256
verifier, malformed-DER rejection), JWK/thumbprint (PROTOCOL/RFC 9449 example
`0ZcOCORZNYy-DWpqq30jZyJGHTN0d2HglBV3uiguA4I`), DPoP proof shape and member order, `ath`
vectors (RFC 9449 and the PROTOCOL example), htu rules, pairing payload parsing; the client
against an in-process fake server that verifies every proof (nonce dance without consuming
the code, token caching/refresh/`invalid_token`, shared refresh under concurrency, nonce
rotation, revoked device, clock-skew correction from `Date`, one transport retry with a
fresh `jti`, bodiless `HEAD` errors, `Retry-After` holding back every request (429 and 503),
`DELETE /devices/self` (later calls see the revocation), `DELETE /uploads/{id}`, people routes
and the `people` scope); the final `/sync/assets` protocol against the fake server (per-item
outcomes: a cap-rejected deletion stays pending and is resent, unknown outcomes stay pending,
`not_owner` acknowledged, `invalid` surfaced and backed off, `rekey_conflict`, `replaces_local_id`
moving the server link, the cursor stored only without rejections and recorded from the
response); opaque negative/absent `media_id` handles (`known`, `duplicate`, check, sync
results); `album_ids` parallel to `albums` in `client_meta` and deltas; uploads given up
(deleted/excluded) discarded on the server; a cycle stopping on a global request limit; the upload engine (the Android test cases: chunked upload, dropped
connection → `HEAD`, stopped run resumes with the stored token, stale token re-issue,
partial re-issue, known content linked, edited rendition unchanged/changed, ignored content,
offset mismatch + invalidated token + dropped finish, changed content on re-export, server
hash mismatch, storage full / rate limit stop the run, permanent errors, vanished /
iCloud-only resources, nonce rotation mid-run, revoked device, prepare-only mode, staging
cap, re-keyed assets wait); background-session coordination with a simulated session
(whole-file task + finish task, interrupted task → `HEAD` → remainder file, chunk policy,
token rejected → foreground re-issue, offset mismatch, rate limit, stale completions,
relaunch reconcile, staging cleanup, descriptor round trip); upload-extension planning;
merge/scan (resource mapping, exclusions from settings and rules, edits and reverts,
limited-access and implausible deletions, re-keying by cloud id, rule changes, the chained
re-key re-checking the stored row atomically under a deterministic interleaving, the
`retargetPendingRekey` store operation on both stores); delta sync
(the Android cases plus hidden, date/location, `replaces_local_id`, empty album set, cursor
only); both store implementations (including two SQLite connections on one file); policies;
people proposals; decoding/encoding of the generated `docs/api-examples`; `URLSessionTransport`
through a `URLProtocol` stub on FoundationNetworking.

**Unverified — needs Xcode and/or a device (all of `GalleryApp/`):** it has only been
compiled on CI (Xcode 26.6, simulator and device, unsigned) but never run. In particular:

1. **Secure Enclave key attributes** (`DeviceKeychain.swift`): that `kSecAttrAccessGroup`
   inside `kSecPrivateKeyAttrs` places the key in the shared group so the extension finds it;
   that `.privateKeyUsage` without user presence plus
   `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` lets a background session / BG task /
   extension sign while the phone is locked; that `SecKeyCopyExternalRepresentation` of the
   public key is the 65-byte X9.63 point; that the signature is DER (the core converts it).
2. **Background-session behaviour** (`BackgroundUploadSession.swift`): that a `PATCH` upload
   task from a file keeps all custom headers; that response bodies of upload tasks reach
   `didReceive data` in background sessions; that tasks created during a relaunch for session
   events are started (or deferred) by the system; that `taskDescription` survives
   relaunches; that per-request cellular/constrained flags are honoured for background tasks;
   behaviour after the user force-quits (tasks are cancelled; the app then relies on `HEAD`).
3. **PhotoKit change tokens** (`PhotoKitLibrary.swift`): that `PHPersistentChangeToken`
   archives with `NSKeyedArchiver` secure coding across launches; that album membership
   changes appear as asset-collection changes (handled) and not as asset updates; which
   errors `fetchPersistentChanges` throws for an expired token; that `includeHiddenAssets`
   returns hidden assets (iOS 16 locks the Hidden album in the Photos app); the cost of
   `fetchAssetCollectionsContaining` per changed asset on large libraries; that the exported
   bytes of a resource are stable between exports (the engine re-hashes and handles a change,
   but frequent changes would fail items after three mismatches).
4. **The upload extension** (`UploadExtension/`): the biggest risk. The documented contract
   says nothing about whether the system preserves the destination's HTTP method (`PATCH`)
   and custom headers; that the bytes it sends equal what `PHAssetResourceManager` exported
   (otherwise `422 upload_hash_mismatch`, and the resource falls back to (b)); how the server's
   lack of the resumable-upload draft is treated (the server must answer `OPTIONS` — see gaps);
   whether `ExtensionFoundation`'s `AppExtension` requirements are satisfied by just
   `required init()`; blocking `process()` on a semaphore for async work; that XcodeGen's
   `extensionkit-extension` target type embeds it correctly. Forum reports (not Apple
   statements) describe jobs never being scheduled on iOS 26.2 and with iCloud Photos
   enabled on 26.4; the other mechanisms keep working regardless.
5. **BGTaskScheduler**: identifiers come from `$(GALLERY_BUNDLE_ID)` substitution in
   Info.plist; scheduling frequency is entirely up to iOS.
6. Everything else in the UI layer: SwiftUI views, VisionKit/AVFoundation scanning, Contacts
   access (including iOS 18 limited contacts), NWPathMonitor-based conditions, localisation —
   including the final-protocol additions there: the People screen's `people`-scope check and
   back-pressure / revocation messages, the pairing `403` message, the "N library changes
   refused" status line, and the revocation notice kept in the app group's `UserDefaults`
   (written by the upload extension, read by the app on activation).

## Experimental: `tools/ApplePeopleExport` (Mac importer, §11.3 People 3)

A separate command-line package, not part of the app:

```sh
cd ios/tools/ApplePeopleExport
swift run apple-people-export "$HOME/Pictures/Photos Library.photoslibrary" people.json
```

It copies `database/Photos.sqlite` (+ `-wal`/`-shm`) to a temporary directory, opens the
**copy** read-only (`SQLITE_OPEN_READONLY`, `query_only`), discovers the undocumented Core
Data schema (`ZPERSON.ZPERSONUUID/ZFULLNAME|ZDISPLAYNAME`, `ZDETECTEDFACE.ZPERSONFORFACE|ZPERSON`,
`ZASSETFORFACE|ZASSET`, `ZCENTERX/ZCENTERY/ZSIZE`, `ZASSET|ZGENERICASSET.ZUUID/ZCLOUDASSETGUID/ZTRASHEDSTATE`,
`ZADDITIONALASSETATTRIBUTES.ZORIGINALFILENAME`) and writes named people with their faces as
JSON (`format: gallery-apple-people/v0-experimental`). It refuses to guess when a column is
missing. Tested only on synthetic databases with both known column layouts (2 tests pass on
Linux); **never run against a real Photos library**. Open questions for the server-side
`gallery apple-people import` (implemented since, experimental: docs/APPLE-PEOPLE.md): the
face coordinate origin; how Mac asset
UUIDs / iCloud GUIDs relate to the iPhone's `PHAsset.localIdentifier` / `PHCloudIdentifier`
(they differ across devices), so matching will likely have to use original file name +
capture time or content hash. macOS privacy (TCC) requires granting the terminal "Full Disk
Access" or Photos access to read the library bundle.

## Contract notes (server files were not edited)

The earlier gaps — people routes needing `library`, missing reference-face / contact-match
routes, album ids, `OPTIONS` → `501` for the upload extension, re-keying (`replaces_local_id`) and `DELETE /devices/self` — are
resolved by the final protocol (the `people` scope, §7.3–7.4, `album_ids`, §6.7, §4.1, §7.2)
and implemented here. What remains:

1. **Live Photo pairing id.** iOS exposes no public API for the Live Photo content
   identifier; the client does not send `live_photo_id` and relies on the shared `local_id`
   (PROTOCOL.md §6.6 allows that).
2. **Reinstall.** The server cursor cannot rebuild local state (which assets are linked), so a
   reinstalled app enumerates and hashes the whole library again; `/uploads/check` +
   `POST /uploads` → `known` re-link everything without re-transferring bytes.
3. **Wording/schema mismatches in the docs** reported from here are resolved: PROTOCOL.md
   §7.2 now says an unknown outcome is not an acknowledgement and stays pending; the schema
   of `CreateUploadResponse.known.media_id` and `FinishUploadResponse.media_id` admits the
   negative link handles; API.md's error table marks the `delete_cap_exceeded` error code as
   reserved (never sent) — it is a per-item rejection reason. The client handles both forms.

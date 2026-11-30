# Gallery Backup — Android app

Kotlin app (minSdk 26, target/compile SDK 37.2) that backs up the phone's photos and
videos to the gallery server in the background. No Google Play Services, Firebase or
ML Kit. Implements [`docs/PROTOCOL.md`](../docs/PROTOCOL.md) (pairing, DPoP device
tokens, resumable uploads, phone sync) and DESIGN.md §11.2.

## Build

Everything needed lives in the git-ignored `android/.toolchain/` (≈3 GB after the first
build: JDK 21, SDK platform 37.2 + build-tools 37.0.0, Gradle 9.9.3 and its cache).
Nothing is written to `$HOME`.

```sh
cd android
scripts/setup-toolchain.sh          # once: JDK, cmdline-tools, SDK packages, local.properties
. scripts/env.sh                    # JAVA_HOME, ANDROID_HOME, GRADLE_USER_HOME, ANDROID_USER_HOME
./gradlew assembleDebug testDebugUnitTest lint
```

- `setup-toolchain.sh` downloads Temurin JDK 21 and the Android command-line tools
  (both checksum-verified), then installs `platforms;android-37.2`,
  `build-tools;37.0.0` and `platform-tools`. Running `sdkmanager` implies accepting the
  Android SDK licence. Recent cmdline-tools wrap the new “Android CLI”, which unpacks
  itself into `$HOME/.android`; the script points `HOME` into the toolchain directory so
  it stays contained.
- The Gradle wrapper pins Gradle 9.9.3 with `distributionSha256Sum`.
- `testDebugUnitTest` is an aggregate task (the build has product flavours) that runs
  `testStandardDebugUnitTest` and `testSystemDebugUnitTest`; `lint` checks the default
  variant (`standardDebug`), `lintSystemDebug` the system one.

Other useful tasks:

| Task | Output |
|---|---|
| `assembleStandardDebug` | `app/build/outputs/apk/standard/debug/app-standard-debug.apk` — the normal install |
| `assembleSystemRelease` | `app/build/outputs/apk/system/release/app-system-release.apk` |
| `magiskModule` | `app/build/outputs/magisk/gallery-backup-magisk-<version>.zip` (see [system-module/README.md](system-module/README.md)) |
| `assembleStandardDebugAndroidTest` | instrumented tests (need a device: `connectedStandardDebugAndroidTest`) |

Release signing: put `gallery.signing.storeFile`, `gallery.signing.storePassword`,
`gallery.signing.keyAlias`, `gallery.signing.keyPassword` into
`.toolchain/gradle-home/gradle.properties` (or pass `-P…`). Without them release builds
are signed with the debug key from `.toolchain/android-home/` — fine for a personal
Magisk install, but every later update must be signed with the same key.

Versions (checked against Maven/Google repositories in November 2026): AGP 9.5.3 with
built-in Kotlin 2.4.21, KSP 2.3.14, Compose BOM 2026.11.01, WorkManager 2.12.0,
Room 2.8.5 (Room Gradle plugin for schema export, `app/schemas/`), CameraX 1.7.0,
ZXing core 3.5.4, OkHttp 5.5.1, kotlinx.serialization 1.13.0.

## Layout

```
app/src/main/java/org/gallery/android/
  core/            pure JVM (no android.*), unit-tested
    crypto/        base64url, DER⇄R‖S ECDSA conversion, JWK + RFC 7638 thumbprint, streaming SHA-256
    dpop/          DPoP proof builder (PROTOCOL.md §2)
    pairing/       QR payload / origin parsing (§3.1)
    api/           DTOs, error codes, GalleryClient (OkHttp; nonce retry, token cache, Upload-Token routes)
    upload/        UploadEngine: hash → check → create → PATCH/HEAD → finish state machine (§6)
    sync/          DeltaSync + DeltaPlanner for /sync/assets (§7)
    scan/          AssetMerge: folding MediaStore rows into the state table
  data/            Room entities, DAOs, database
  security/        Keystore device key (StrongBox → TEE fallback), AES-GCM SecureStore, pairing
  media/           MediaStore scanner (generations / DATE_MODIFIED), permissions, content source
  work/            WorkManager workers, scheduler, constraints, receivers, notifications, system mode
  ui/              Jetpack Compose UI (pairing, status, history, folders, settings)
app/src/standard/  manifest overlay: battery-optimisation prompt permission
app/src/system/    manifest overlay: android:persistent="true", privileged permission
system-module/     Magisk module template + ROM (Android.bp) integration
```

## How it works

**Pairing.** Scan the QR (CameraX + ZXing on the Y plane) or paste
`gallery-pair:v1?server=…&code=…`. The app rejects other schemes/versions and non-origin
servers, shows the server origin for confirmation, creates a P-256 signing key in
Android Keystore (StrongBox when `FEATURE_STRONGBOX_KEYSTORE`, falling back to the TEE
on `StrongBoxUnavailableException`/`ProviderException`; never exportable, not bound to
user authentication so background uploads can sign while locked), and calls
`POST /devices/pair` with a DPoP proof (first attempt without nonce → `use_dpop_nonce` →
retry). Server origin, device id, user and key alias are stored AES-256-GCM-encrypted
with a Keystore key in `noBackupFilesDir`. Backups and device transfer are disabled for
all app data. TLS uses the system trust store only; cleartext is disabled
(`network_security_config.xml`).

**DPoP.** Each request gets a fresh proof: header `{typ, alg: ES256, jwk}`, claims
`jti` (16 random bytes), `htm`, `htu` (origin + encoded path, no query), `iat`, `nonce`
(latest `DPoP-Nonce` seen), `ath` with a token. Keystore's DER signature is converted to
64-byte `R‖S` (strict DER parsing, low-S normalisation). Access tokens are cached and
refreshed when < 60 s remain or after `invalid_token`; `device_revoked` wipes the local
pairing and notifies the user. OkHttp's silent connection retry is off (it would replay
the same `jti`); the client retries itself with a new proof. If a proof is rejected and
the server's `Date` differs from the phone clock by > 30 s, `iat` is corrected once.

**Detection.** API 30+: per external volume, `GENERATION_MODIFIED >` last generation;
a changed `MediaStore.getVersion` (database rebuilt, ids reassigned) forces a full
rescan of that volume without inferring deletions. API 26–29: `DATE_ADDED`/
`DATE_MODIFIED` ≥ last scan. After a rebuild, the volume's linked items are kept as
"retired" rows (in the same transaction that drops the old rows, so an interrupted or
partial scan does not lose them); an item found again (same relative path, name and
size) keeps its state under the new id and remembers the old one, which the next delta
sends as `replaces_local_id` so the server moves the link instead of creating a second
one. Retired items not found by a complete scan of their type (full media access) are
released as gone, and any left after 30 days (selected-photos access, a type not granted,
an unmounted volume) too. Chained re-keys (re-used ids) are ordered so that an id is moved
away before another item moves into it, re-keys go out before uploads, and no upload is
linked under an id that a retired item or a pending re-key still owns, nor for an item
whose own re-key is pending (an upload in flight under the old id is discarded and
restarted; held-back items show "waiting for the server to move this id's previous link").
Known limitation: the protocol has no way for a device to drop a link, so an old id whose
item vanished during the rebuild (or whose match was ambiguous) is unprotected once
released, and a new file that MediaStore gives that id re-points the old link (the
server moves the vanished item's album claims to it) — as before re-keying existed.
Triggers: a content-URI WorkManager job on
Images/Video (re-armed every time it fires), a 6-hourly periodic full sweep,
`BOOT_COMPLETED`/`MY_PACKAGE_REPLACED`, a PendingIntent network callback (Wi-Fi /
unmetered network appears), opening (resuming) the app, "Back up now". Folders (buckets) can be included
or excluded; new folders follow a default switch. Deletions are inferred by diffing
MediaStore ids, only with full media access, only for visible media types, and never
when more than half of the known items of the visible types (and > 20) vanish at once.
Items in the phone's trash (API 30+) count as present until they are really gone. Scan
checkpoints are kept per volume and media type and advance only after a successful
query.

**Upload.** Streaming SHA-256 (256 KiB buffers) → `/uploads/check` in batches of 200 →
`POST /uploads` (also for `known` content, which records the device's asset link;
`ignored` content is never sent) → `PATCH` in 16 MiB chunks, offset persisted after each
chunk; a dropped connection → `HEAD` → continue from the server's offset; `409` offset
mismatch → server offset; `401`/`410` token problems → `POST /uploads` again (same id,
fresh token; a revoked device then gets `device_revoked`, which unpairs and notifies);
`422 upload_hash_mismatch` → re-hash (after 3 → failed); `finish` is retried after
transport errors (idempotent, 180 s timeout). Server-wide conditions (429 and 503 with
`Retry-After` — at least that long — from the global request limits, 507, `403
forbidden`/`scope_missing`, a device-token `401` that survives the token refresh,
repeated network failures — from any route) stop the run, store a "not before" deadline
that every trigger honours ("Back up now" lifts it once) and schedule a wake-up at its
end; per-item transient errors back off exponentially (1 min … 6 h, ±20 %). A run that
completes without a server back-off schedules a wake-up (at least 1 min away) at the
earliest per-item or delta retry, or in 5 min when `/sync/assets` failed on the network;
uploads held back for a pending re-key do not count (otherwise a dropped transfer would
wait for the next photo or the 6-hourly sweep). An upload
the app abandons — its folder excluded (the running transfer notices and stops), the
file deleted, or changed mid-upload — is discarded on the server with
`DELETE /uploads/{id}` at the next run (best effort; `401`/`404`/`409`/`410` mean there
is nothing left to discard).
`client_meta`: `platform: android`, `local_id` (MediaStore `_ID`), `resource_role`,
`original_file_name`, `albums: [bucket name]`, `album_ids: [bucket id]` (parallel),
`favorite` (API 30+ `IS_FAVORITE`),
`screenshot`, `taken_at`, and `time_zone`/`utc_offset_min` only for items detected within
an hour of being added (then the phone's current zone is the capture zone). A file
modified in place after upload is sent again as `resource_role: edited`; if it later
returns to the original bytes (a revert), nothing is uploaded and the next delta sends
`edited: false`. For `known`/`duplicate` results the server only records the asset link
(DESIGN §7.1), so the album is then sent as a delta, and the favourite only when it is
true (sending `false` would reset a rating of 5 set elsewhere). Their `media_id` is the
media id only when this device created the item, otherwise an opaque negative per-link
handle (`/uploads/check` and `/sync/assets` give none): it is stored as is and never used
as a media id; nothing in the app depends on it.
`ACCESS_MEDIA_LOCATION` is requested and `MediaStore.setRequireOriginal` is used for
hashing and upload, so GPS EXIF is not redacted.

State lives in Room (`assets`: per-item state machine, upload id/token/offset, last
error, retry count and next attempt; `buckets`; `run_log`).

**Constraints.** Network policy (unmetered only — default; any Wi-Fi; any network),
optional SSID allow-list (needs fine + background location to read the SSID; without
it uploads wait and the UI says why), charging only, minimum battery level. WorkManager
constraints prevent useless starts; the same rules are re-checked during the run.

**Sync deltas.** After uploads, linked items whose bucket (album name + bucket id as
`album_ids`; items synced before album ids existed are not re-sent just to add them),
favourite, id (re-key) or edit state changed are sent to `/sync/assets`
(≤ 1000 per call). Deletions are sent only when the server's
`rules.propagate_deletions` is true **and** the user enabled "mirror deletions" in the
app (default off); the server then moves the item to its trash, never purges; calls are
split to respect `max_deletions_per_call`. Results are handled per item: `applied`,
`unchanged`, `ignored` and `rejected`/`not_owner` (content this device only linked: its
link's fields were applied, the creator-only `edited: false` never will be) acknowledge
what was sent; `rejected`/`delete_cap_exceeded` stays pending for the next call;
`rejected`/`invalid` and `rekey_conflict` are written to the history and backed off
(1 min … 6 h; a re-key still conflicting after 3 attempts, while no pending re-key or
retired item could free the id, is given up: the item is re-linked to its own content via
`POST /uploads` — a deletion is just forgotten — instead of sending its fields under an id
linked to other media, and the old link is left on the server); an unknown outcome keeps the item pending; `not_linked` items are
re-checked and re-linked via `POST /uploads`. The cursor (serialised MediaStore volume
versions/generations) goes only with the last call of a run that carries every pending
delta and in which no earlier call left an item pending — or alone (no assets) when
nothing is pending and it differs from the cursor the server last reported; the server
stores it only when nothing was rejected (the app never reads it back:
a reinstall re-hashes and re-links).

**Permissions UI.** Android 13+ asks for `READ_MEDIA_IMAGES`/`READ_MEDIA_VIDEO`
(Android 14+ also declares `READ_MEDIA_VISUAL_USER_SELECTED`). With "selected photos"
only, the status screen says plainly that only the selected items are backed up and new
photos are not, and offers "Allow all photos"; deletion inference is disabled in that
state. Missing `ACCESS_MEDIA_LOCATION` and notifications are shown as warnings.

**Unpair** first revokes the device on the server (`DELETE /devices/self`, PROTOCOL.md
§4.1, 20 s timeout; `device_revoked`/`invalid_token` mean it was already revoked), then
deletes the key, encrypted state, database and scheduled work in every case. If the
server could not be told (unreachable, busy, key lost) the pairing screen says so and
asks the user to remove the device in the web UI. The device requests no scopes: a
scope the creating user's role cannot grant is refused in the browser when the code is
created (PROTOCOL.md §3.1), so `/devices/pair` never answers `403` for it; any `403` at
pairing is still shown as a clear message.

## Always-on modes: what differs

| Behaviour | Standard install (`standard` flavour) | System install (`system` flavour in `/system/priv-app`) |
|---|---|---|
| Install | normal APK | Magisk module or ROM build (`system-module/`) |
| Manifest | + `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS` | + `android:persistent="true"`, + privileged `START_FOREGROUND_SERVICES_FROM_BACKGROUND` (whitelisted in `privapp-permissions-org.gallery.android.xml`) |
| Process lifetime | started on demand by WorkManager/JobScheduler, receivers, UI; killed when idle | started by the system after boot (after first unlock), kept alive, not killed under memory pressure |
| Start after boot | `BOOT_COMPLETED` re-arms jobs; work runs when JobScheduler decides | process starts without user interaction; immediate catch-up sync |
| New-photo pickup | content-URI job (`TriggerContentUri`, 5 s update delay, ≤ 60 s max delay; batched by JobScheduler, deferred in Doze) | the same job **plus** an in-process `ContentObserver` (3 s debounce) |
| Uploading in the background | dataSync foreground service via WorkManager; Android 12+ allows starting it from the background only with the battery-optimisation exemption (the app prompts for it); without it, the worker runs as a plain job (≈10 min execution windows, resumed by WorkManager) | foreground service always allowed (persistent + privileged); no exemption prompt |
| Doze / App Standby / Data Saver | subject to them unless the user grants the exemption | `sysconfig/gallery-backup.xml`: `allow-in-power-save`, `allow-in-data-usage-save`; `service.sh` also adds it to the deviceidle whitelist |
| Android 15+ dataSync time limit (6 h / 24 h) | applies; when hit, WorkManager stops the worker and the next run resumes from the stored offset | not known whether it applies to a persistent app (unverified); handled the same way |
| Runtime permissions | user grants them in the UI | Magisk `service.sh` grants media/location-of-media/notification permissions at every boot; ROM builds use `default-permissions-*.xml` at first boot |
| `am kill` / `am force-stop` (observed on the emulator, API 33) | `am kill` of the cached process: the next content-URI job restarts it; force-stop: nothing runs (jobs cancelled, receivers blocked) until the app is opened again | `am kill` has no effect; force-stop leaves the process running (the in-process observer keeps backing up) but cancels its JobScheduler jobs (content-URI trigger, sweep) until the next process start (reboot) |
| Pairing | in the app | in the app (once; the QR scan cannot be automated) |
| Status card | battery-exemption state and button | "System install: persistent privileged app", or a warning when the system build was installed like a normal app |

Both modes share the same scanning/upload/sync code, constraints and UI.

## Tests

`./gradlew testDebugUnitTest` (JVM, no device; 85 tests per flavour):

- `DpopProofBuilderTest` — header/claim shape against the PROTOCOL.md §3.2 example,
  signature verified with the JDK's independent P1363 ES256 verifier, RFC 9449 `ath`
  and `jkt` vectors (the PROTOCOL example key is the RFC's), unique `jti`, `htu` rule,
  JWK zero-padding.
- `EcdsaSignaturesTest` — DER → R‖S against JCA signatures, padding of short/0x00-prefixed
  integers, low-S, strict rejection of malformed DER.
- `HashingTest` — vectors, odd-sized streaming reads, cancellation.
- `GalleryClientTest` and `UploadEngineTest` — against `FakeGalleryServer`, an
  independent MockWebServer implementation of the final protocol that verifies every
  DPoP proof (nonce, signature, htm/htu, iat, ath, token binding, jti replay): pairing
  nonce dance, token caching/refresh/`invalid_token`, nonce rotation, revoked device,
  self-revocation (and a busy server), clock skew correction, chunked upload, resume
  after a dropped connection mid-PATCH, resume after a stopped run with the kept token,
  re-issue without token, known/ignored content with opaque negative (or absent)
  `media_id` handles, `duplicate` finish, offset mismatch, invalidated upload token,
  dropped `finish`, hash mismatch → re-hash, 507/429/503 + `Retry-After` and `403` run
  stop, permanent per-item errors, vanished files, `DELETE /uploads/{id}` of abandoned
  uploads, cancellation of a running transfer, revoked upload token + device, upload
  held back while its id's old link awaits a re-key.
- `DeltaSyncProtocolTest` — `/sync/assets` against the fake: `not_owner` acknowledged,
  per-item `delete_cap_exceeded` kept pending, `invalid`/`rekey_conflict` reported and
  backed off, unknown outcome kept pending, cursor stored only without rejections and
  sent only with the last complete call (and not after an earlier rejection), chained
  re-key ordering, a persistent `rekey_conflict` given up (re-link) unless a chain may
  still resolve it, cursor-only call, missing `media_id`,
  `503` + `Retry-After`.
- `DeltaSyncTest`, `AssetMergeTest` — device-scope deletion rules, cap splitting,
  re-linking, merge/exclusion/edited-role logic, mass-deletion guard, re-key carry-over
  after a MediaStore rebuild, abandoned-upload detection.

`app/src/androidTest` holds instrumented tests for the Keystore key (generation,
StrongBox fallback path, verifiable proofs), the encrypted store and the retry wake-up
query on Room/SQLite (`./gradlew connectedStandardDebugAndroidTest`, 5 tests, green on
the emulator below).

## Verified on an emulator

`scripts/emulator-e2e.sh` reproduces this: a headless AOSP x86_64 emulator
(`system-images;android-33;default;x86_64`, Android 13, API 33, userdebug), the real
`gallery serve` (debug build) in TLS files mode as `https://gallery.test:8443` with a
throwaway CA installed into the emulator's **system** trust store (API ≤ 33 keeps it in
`/system/etc/security/cacerts`; on 34+ it lives in an APEX) and `gallery.test` mapped to
the host (`10.0.2.2`) in `/system/etc/hosts`. The app is unchanged: system CAs only, no
cleartext. Photos are generated (`scripts/e2e-media.py`), pushed to `/sdcard/DCIM/Camera`
and `/sdcard/Pictures/<album>` and media-scanned; the admin and pairing codes are made
through the real API (`scripts/e2e-server.py`). Observed (November 2026):

- Instrumented tests: Keystore key generation and signing (the emulator has no StrongBox
  and a software KeyMint, shown as "software only"), AES-GCM pairing store, Room queries.
- Pairing by pasting the pairing string: DPoP nonce dance, server origin confirmation,
  TLS to the test CA through the system trust store.
- Runtime permission dialogs (photos and videos, notifications); `ACCESS_MEDIA_LOCATION`
  is granted together with the media permission on API 33.
- MediaStore scan and upload: every file arrives with the phone's exact SHA-256; buckets
  become `Albums/Camera`, `Albums/Trip`; EXIF GPS arrives unredacted
  (`setRequireOriginal`); `IS_FAVORITE` set on the phone becomes rating 5 within seconds.
- New photo with the app in the background: on the server after 6–7 s (cached process, or
  process killed with `am kill`; the content-URI job restarts it). Without the battery
  exemption, a run started from the background is refused the foreground service and runs
  as a plain job, as described above.
- Force-stop: no uploads (3 min observed) until the app is opened; then immediate.
- Reboot without opening the app: `BOOT_COMPLETED` starts the process and re-arms the
  jobs; a new photo is uploaded 6 s after it appears.
- Server killed (`SIGKILL`) after the first 16 MiB chunk of a 51 MB video and restarted:
  the app resumes the same upload from the server's offset about a minute later without
  any interaction (this needed the retry wake-up, see above); the SHA-256 matches.
- Revoking the device in the server: the next run gets `device_revoked`, wipes the pairing,
  shows the "Device removed" notification and returns to the pairing screen.
- Unpair in the app: `DELETE /devices/self` reaches the server (audit `device_revoked`
  for the device), local key, database rows and all scheduled jobs are gone.
- Re-pairing: every item is re-hashed and re-linked to the new device without re-uploading.
- Room 1 → 2 auto-migration on a real v1 database (rows kept, new tables and columns).
- System install (the Magisk module's files placed by hand on the writable `/system`, its
  `service.sh` run once as root; Magisk itself cannot run on the emulator): the package is
  `SYSTEM PERSISTENT PRIVILEGED` from `/system/priv-app/GalleryBackup`, the process is
  started at boot "for added application" before boot completes, without user interaction;
  `START_FOREGROUND_SERVICES_FROM_BACKGROUND` is granted (`ro.control_privapp_permissions=
  enforce`, whitelist accepted); `sysconfig` puts it on the deviceidle (`system-excidle`)
  and Data Saver whitelists; `default-permissions-*.xml` is **not** applied (no first boot
  or fingerprint change), `service.sh` grants the runtime permissions; the status card
  says "System install"; a new photo is uploaded 3–4 s after it appears, after a reboot
  with the app never opened; the foreground service starts from the background.
  `am kill`/`force-stop`: see the table above.

Seen on the emulator and left as is: without `ACCESS_MEDIA_LOCATION` (revoked by the
user) the app uploads the location-redacted bytes (a different SHA-256) while it shows
the "Photo locations will be removed" warning; granting the permission later does not
re-upload them (only a re-pair, which re-hashes everything, did, as a second item).

## Not verified

On real hardware nothing has run yet. Not covered by the emulator: StrongBox and a real
TEE, vendor battery managers (aggressive OEM task killers), Doze on a real idle phone,
the Android 15+ dataSync time limit, a real camera with the CameraX/ZXing QR scanner, the
SSID allow-list, the PendingIntent network callback (as a distinct trigger), MediaStore
rebuilds (re-key matching and retired-item release in `MediaScanner`), API levels other
than 33 (including the API 26–29 `DATE_MODIFIED` path and 34+ "selected photos"), the
Magisk module zip itself (install through the Magisk app, `customize.sh`, `service.sh` at
`late_start`) and a ROM build.

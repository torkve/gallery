# Operating Gallery

Day-to-day operation of an installed server ([`INSTALL.md`](INSTALL.md)). Paths follow
the defaults there:

| Path | Role |
|---|---|
| `/etc/gallery/gallery.toml` | config |
| `/var/lib/gallery` | `data_dir` |
| `/var/cache/gallery` | `cache_dir` |
| `/srv/photos` | library root |
| `/srv/photos/.gallery-trash` | `trash_dir` |

CLI commands open the database directly; there is no admin socket. Run them as the
service user, `sudo -u gallery gallery …`. They are safe while the server runs, with two
exceptions that refuse instead of doing harm: a command that would migrate the schema
(a newer binary) refuses while a server holds its instance lock
(`<data_dir>/server.lock`), and `gallery root move` refuses while any gallery process
runs.

*(verified)* marks commands run on the development machine against a temporary
instance. *(unverified)* marks commands that need root, real paths or hardware.

- [Backup and restore](#backup-and-restore)
- [Upgrades and migrations](#upgrades-and-migrations)
- [Jobs and backfills](#jobs-and-backfills)
- [Trash and retention](#trash-and-retention)
- [Disk space](#disk-space)
- [Logs and monitoring](#logs-and-monitoring)
- [Moving the library or the server](#moving-the-library-or-the-server)
- [Troubleshooting](#troubleshooting)

## Backup and restore

After the Shotwell import, `gallery.db` is the **only copy** of all curation: tags,
events, ratings, titles, edits, people, faces, saved searches, users. Back it up like
the photos themselves.

### What to back up

| What | Where | How often | Notes |
|---|---|---|---|
| Database snapshots | `/var/lib/gallery/backups/gallery-*.db` | daily (automatic) | Do not copy the live `gallery.db`/`-wal`/`-shm`; copy the snapshots. |
| Phone reference faces | `/var/lib/gallery/companions/` | with the snapshots | Contact photos sent by phones. They are referenced from the database. |
| The library | every `library.roots` entry, plus any companion roots the Shotwell import registered | your usual photo backup | The media files are never modified in place. |
| Server trash | `trash_dir` | optional | Files of removed items until `trash_retention_days`. |
| Configuration | `/etc/gallery/gallery.toml`, unit drop-ins | on change | |
| Key material | the **plaintext** pepper and TOTP key (INSTALL.md §5), offline | once, plus on rotation | The `.cred` files only decrypt on the original machine. Without the pepper, password logins are impossible and the server refuses to start if any password hash needs it. |
| Not needed | `cache_dir`, `<data_dir>/models`, staging | — | Regenerated or re-fetched. Caddy's `/data` holds certificates, which are re-issued automatically. |

### Database snapshots

The server snapshots `gallery.db` once a day:

- at `backup.daily_at` (03:30) local wall-clock time in `library.default_timezone`,
  re-evaluated for every run, so it stays at 03:30 across daylight-saving changes (a
  time skipped by the spring change runs right after the gap; a repeated time runs at
  its first occurrence);
- immediately at start, when the last recorded successful backup is older than 24 h.
  A manual `gallery backup --dest …` also counts as recorded and can postpone that.

How a snapshot is made:

- It uses the SQLite online backup API. The server keeps running, and writes are not
  blocked.
- It is one self-contained file in rollback-journal mode, `gallery-YYYYMMDDTHHMMSSmmmZ.db`,
  mode 0600.
- It is checked with `PRAGMA integrity_check`. A copy that fails is kept as
  `….db.corrupt` and the job retries with backoff.
- It is published without ever overwriting a file: a no-replace rename, else a hard
  link, else (file systems without either, e.g. a vfat USB stick) a rename after
  checking, under a lock file, that the name is free. The final name never refers to an
  incomplete copy.

Retention:

- After each successful snapshot, scheduled or `gallery backup`, snapshots older than
  `backup.retention_days` (14) in that directory are deleted (the manual command lists
  them as `pruned …`). The newest is always kept.

Take one now *(verified)*:

```sh
sudo -u gallery gallery backup                    # prints "<path> (<bytes> bytes)"
sudo -u gallery gallery backup --dest /mnt/usb    # another directory (any file system)
```

Check when the last one ran: `GET /api/v1/admin/status` → `last_backup_at`, or the
admin status page in the web UI.

### Off-machine copy

Anything that copies files works. For example, with restic *(unverified)*:

```sh
restic -r sftp:backup@nas:/srv/restic/gallery backup \
    /var/lib/gallery/backups /var/lib/gallery/companions /etc/gallery /srv/photos
```

`/srv/photos` includes `.gallery-staging`; exclude it if you like
(`--exclude /srv/photos/.gallery-staging`).

### Restore drill

Rehearse this once, before you need it. It was run as written against a temporary
instance on the development machine *(verified with a debug build, user-level paths
instead of systemctl)*:

1. The snapshot was taken while the server was running.
2. Its `integrity_check` was `ok` and its journal mode `delete`.
3. The server was stopped and the live `gallery.db*` moved aside.
4. The snapshot was installed and the server started.
5. `/api/v1/health` answered and the media count matched.
6. The restored database was switched back to WAL.

```sh
# 0. pick the snapshot
ls -l /var/lib/gallery/backups/
SNAP=/var/lib/gallery/backups/gallery-20261129T030118476Z.db
sqlite3 -readonly "$SNAP" 'PRAGMA integrity_check; SELECT count(*) FROM media;'

# 1. stop the server, and keep it unreachable from outside until step 6: the restored
#    database may re-enable devices and sessions you revoked after the snapshot
sudo systemctl stop caddy        # or nginx — whatever proxies the public name
sudo systemctl stop gallery

# 2. move the current database aside, with its -wal/-shm if present: a stale -wal
#    next to the restored file would corrupt it
sudo -u gallery mkdir -p /var/lib/gallery/pre-restore
for f in gallery.db gallery.db-wal gallery.db-shm; do
    [ -e /var/lib/gallery/$f ] && sudo -u gallery mv /var/lib/gallery/$f /var/lib/gallery/pre-restore/
done

# 3. install the snapshot as gallery.db, and drop the derivative cache (it is keyed by
#    content hash + edit revision; a restored older revision could match a cached
#    rendering of a later edit). It is recreated and re-rendered on demand.
sudo install -o gallery -g gallery -m 0640 "$SNAP" /var/lib/gallery/gallery.db
sudo rm -rf /var/cache/gallery/derivatives

# 4. find security changes made after the snapshot, in the moved-aside database
SNAP_MS=$(sqlite3 -readonly -noheader -list "$SNAP" "SELECT coalesce(max(at),0) FROM audit_log")
sudo sqlite3 -readonly /var/lib/gallery/pre-restore/gallery.db \
  "SELECT datetime(at/1000,'unixepoch'), action, user_id, device_id, target FROM audit_log
   WHERE at > $SNAP_MS AND action IN ('device_revoked','session_revoked','user_disabled',
   'user_reset','user_deleted','role_changed','passkey_removed','password_changed')"

# 5. start (still not public) and re-apply them: `gallery user reset|disable|set-role`
#    for affected users (reset revokes all their sessions and devices); your own
#    devices/sessions can also be revoked in the web UI once it is public again
sudo systemctl start gallery
curl -fsS http://127.0.0.1:8080/api/v1/health
sudo journalctl -u gallery -b | grep -iE 'error|refus'
sudo -u gallery gallery user list

# 6. make it public again
sudo systemctl start caddy
```

What to expect after a restore:

- The server re-applies any migrations newer than the snapshot.
- The reconcile job (every 24 h) imports files that were added after the snapshot as
  new, uncurated items. It marks files that disappeared as offline.
- Phones paired after the snapshot are unknown. Pair them again; they re-upload
  nothing that is already present.
- The **same key material** must be loaded. The server refuses to start if a stored
  password hash needs a pepper version it does not have, or if TOTP secrets are
  encrypted and no TOTP key is present.
- **Security state goes back in time too** (steps 4–5). Users, passkeys, sessions and
  paired devices are restored as they were in the snapshot. A device revoked since
  then (a lost phone), a session revoked since then, or a user disabled or reset since
  then is valid again.
  - There is no admin route to revoke *another* user's device or session; for them,
    `gallery user reset` (revokes everything, issues a new invitation) or `disable` is
    the tool.
  - Your own devices and sessions: **Settings → Paired devices / Sessions**.

**Restoring onto a new machine:** restore the library at the **same absolute paths**
(see [Moving](#moving-the-library-or-the-server)). Then restore the snapshot as above,
`companions/` and `gallery.toml`, and re-create the credentials from the plaintext
copies (INSTALL.md §5).

## Upgrades and migrations

```sh
sudo -u gallery gallery backup                                  # 1. snapshot first
cargo build --release -p gallery-server --bin gallery           # 2. new binary (unverified here)
sudo systemctl stop gallery
sudo install -m 0755 target/release/gallery /usr/local/bin/gallery
sudo systemctl start gallery                                    # 3. migrations run on open
sudo journalctl -u gallery -b | grep 'applied migration'
```

How migrations work:

- They are versioned per namespace (`core`, `auth`, `library`, `ingest`, `geo`,
  `faces`, `sync`, `phone_people`) in `schema_migrations`, each in its own transaction
  with a foreign-key check.
- The embedded GeoNames snapshot can change with an upgrade. The geo backfill then
  refreshes the stored places and re-geocodes items of the older snapshot.
- They are applied by **every** command that opens the database: `serve`, and also
  `gallery user|backup|jobs|import|import-shotwell|root` (`apple-people import` never
  migrates; it asks to start the upgraded server first). A newer CLI binary
  that would migrate the database refuses while the (older) server runs ("… needs
  schema migrations this binary brings …, but a gallery server is running … Stop the
  server …"). Since server and CLI are the same binary,
  replace it and restart in one go.
- **No downgrades.** A binary refuses a database that has a namespace or version it
  does not know ("database is newer") or a changed migration checksum, and applies
  nothing. To go back, restore the pre-upgrade snapshot.
- `gallery --version` prints the binary version. `/admin/status` shows the schema
  version per namespace.

## Jobs and backfills

Background work goes through a job queue in `gallery.db`:

- Kinds have per-kind concurrency, and CPU-heavy kinds share `workers.cpu_threads`
  slots (default: half the cores).
- Priorities: interactive 100 (fresh uploads), normal 0, backfill −100.
- Retries back off exponentially, from 30 s up to 6 h, for 5 attempts (unlimited for
  the backup).
- Interrupted (`running`) jobs are re-queued at start.
- On shutdown, in-flight jobs get 30 s.

| Kind | What it does | Enqueued by |
|---|---|---|
| `sha256_backfill` | Hashes files that have no SHA-256 (Shotwell only had MD5), in batches of 100, and enqueues their thumbnails. | server start (if any are missing), Shotwell import |
| `derivatives` | Thumbnails 256/512 and the 2048 px preview, through the sandboxed media worker. Concurrency = `media_workers`. | every import, `sha256_backfill` |
| `transcode` | H.264/AAC MP4 for videos a browser cannot play (AVI, MTS, HEVC …) | video import, `video_probe` |
| `geo` | Reads the GPS position, then reverse-geocodes it against the embedded GeoNames data. | import (when a position is known), the backfill at start, the daily `geo_sweep` |
| `faces` | Detect, align, embed, quality-score one photo | photo import, `faces-backfill` |
| `faces-backfill` | Enqueues `faces` for photos not yet scanned by the configured models. Named people's photos go first. | start (once the models are loaded — also when they appear later), then hourly |
| `faces-index` | Recognition (suggestions) and clustering | start + 60 s, after scans and decisions |
| `reconcile` | Compares the library roots with the database: imports new files, rebinds moved ones, marks missing ones offline | first start, then every 24 h; on demand with `gallery jobs reconcile` or Admin → Jobs |
| `trash_retention` | Purges expired trash (see below) | first start, then every 24 h |
| `staging_gc` | Expires unfinished uploads and cleans staging | hourly |
| `cache_eviction` | Trims the derivative cache to 90 % of `cache.derivatives_mb` when it is above it (new files trigger the same trim themselves as soon as the cache crosses the budget) | start, then every 10 min |
| `video_probe` | Reads a video's dimensions, display rotation and duration through the media worker (Shotwell stores no rotation, so a portrait video would otherwise report landscape dimensions); enqueues its transcode when browsers cannot play it | Shotwell import (each new video) |
| `db_backup` | The daily snapshot | schedule |
| `xmp_sidecar` | Writes `.xmp` sidecars (only with `library.xmp_sidecars = true`) | a sweep that follows the change log: from start, continuously while there is work, else every 10 min |
| `event_auto_name` | Names unnamed automatic events after their place (only with `events.auto_name = true`) | hourly |
| `geo_sweep`, `phone_album_seeds`, `phone_reference_face`, `phone_reference_sweep` | Phone sync housekeeping: geocoding sweep, album→person seeding, embedding reference faces, removing orphaned reference images | daily / 6-hourly / on upload / daily |

**After the Shotwell import** the server, once started:

1. hashes every file;
2. renders thumbnails and previews;
3. geocodes everything with a GPS position;
4. runs face detection over every photo.

All of it runs at backfill priority, so new uploads and web requests go first.

How long it takes has **not been measured**; no benchmark exists for real hardware. It
is dominated by:

- reading every file once for the hash (I/O-bound);
- decoding every photo once for the preview. RAW files use their embedded JPEG, HEIC
  goes through libheif or ffmpeg;
- face detection and embedding on every photo (CPU-bound, `faces` concurrency 2 by
  default).

For a ~23 000-photo library, expect hours rather than minutes and plan for a day. To
estimate, compare `done` counts an hour apart. You can raise
`[workers.job_concurrency] faces` or `derivatives` on a machine with more cores.

Watch progress:

```sh
sudo -u gallery gallery jobs list                       # per kind: QUEUED RUNNING FAILED DONE  (verified)
sudo -u gallery gallery jobs list --state failed        # failed jobs, with their errors
sudo -u gallery gallery jobs list --kind faces
sudo -u gallery gallery jobs retry --kind derivatives   # re-queue failed jobs of a kind (or --id N; no option = all)
sudo -u gallery gallery jobs cancel 1234                # queued jobs only
sudo -u gallery gallery jobs reconcile                  # run the library-tree reconcile now (verified)
```

- The server picks up jobs changed by the CLI within 60 s.
- The web UI has **Admin → Jobs** (with retry, cancel and "reconcile now") and
  **Admin → Status**, backed by `GET /api/v1/admin/jobs`, `POST
  /api/v1/admin/jobs/{id}/retry|cancel`, `POST /api/v1/admin/reconcile` and
  `/api/v1/admin/status`.
- Status shows media/offline/trash counts, queued jobs, free space, the last backup,
  and face progress (`photos`, `scanned`, `jobs_pending`, `people`, `clusters`).

Notes:

- Files copied into the tree by hand are picked up by the daily reconcile, or at once
  with `gallery jobs reconcile`. `gallery import <paths>` imports files inside a root in
  place, or copies files from elsewhere into the tree.
- Video transcodes run in their own workers (`workers.transcode_workers`, 1) with their
  own limits: a wall-clock limit of `workers.transcode_timeout_secs` (6 h) and
  `RLIMIT_CPU` = `workers.transcode_cpu_secs` (default: the timeout × `ffmpeg_threads`,
  since CPU time counts over all of ffmpeg's threads). Probing and poster frames use
  `workers.ffmpeg_timeout_secs` (600 s). Videos that still fail stay unplayable in the
  browser (the original can still be downloaded).
- When the import runs while the server is up, Shotwell items are geocoded only at the
  next server start or by the daily `geo_sweep`. Restart the server after a large
  import to start everything at once.
- `gallery models fetch` while the server runs: the server checks for the model files
  every 30 s and loads them without a restart.
- Videos found while ffmpeg was missing are retried by the next reconcile once ffmpeg
  is available.

## Trash and retention

| Action | Who | Files | Database |
|---|---|---|---|
| **Trash** (web: delete) | editor | stay in place | item hidden in the trash view, restorable |
| **Restore** | editor | — | back in the library |
| **Remove** with "delete files" | editor | moved to `trash_dir` (`<trash_dir>/<path within root>`, `_1` … on collision) | row deleted; SHA-256/MD5 added to the "do not re-import" list |
| **Remove** without "delete files" | editor | untouched | row deleted; hash ignored |
| **Purge** (empty trash) | admin, recent login | **unlinked** | rows deleted; hash ignored |
| `trash_retention` (daily) | — | items in the trash longer than `trash_retention_days` (30) are purged (unlinked). Files in `trash_dir` older than that are deleted, and empty directories removed. | |

- Trash, restore, remove and purge are written to the audit log (`media_trashed`,
  `media_restored`, `media_removed`, `media_purged`), and so is the automatic retention
  purge (`trash_retention_purged`) and a deletion propagated from a phone
  (`device_deletion_propagated`).
- Removed content is refused if uploaded again (`content_ignored`) and skipped by
  reconcile. There is no command to un-ignore a hash.
- Items in Shotwell's trash are imported into the gallery trash with the import time
  as their trash time. They are purged (files unlinked) `trash_retention_days` after the
  import, unless restored.

## Disk space

- **Uploads** are refused with `507 insufficient_storage` when staging or the library
  would drop below `uploads.min_free_mb` (4096 MiB). This is checked at upload creation
  and while bytes arrive. Phones stop and retry later.
- **Per-device staging quota**: `uploads.device_staging_quota_mb` (8192). Beyond it,
  `507 quota_exceeded`.
- **Staging** is cleaned hourly. Unfinished uploads expire after `token_ttl_hours`
  (24).
- **The derivative cache** (`cache_dir/derivatives`) is bounded by
  `cache.derivatives_mb` (20 GiB): as soon as new files take it above the budget, the
  least recently used files are deleted down to 90 % of it (in the background, at most
  one pass every 10 s; also at start and every 10 minutes; 0 = unbounded). A file just
  rendered or just served is kept for 30 s, so the cache can briefly exceed the budget
  by what is rendered in that time. Roughly 0.5–1 MB per photo (a 2048 px preview plus two
  thumbnails), plus transcodes. It is disposable. Deleting it while the server is
  stopped is safe: thumbnails and previews are rendered again on demand when they are
  first requested, so browsing is slow for a while, and video transcodes are redone.
- The **tile cache** is bounded by `map.tile_cache_mb` (512).
- `GET /api/v1/admin/status` → `library_free_bytes` (first root), `db_size_bytes`,
  `wal_size_bytes`, `staging_bytes`.
- **A full disk** has no special handling: database writes fail with `500 internal` and
  log errors, and backups retry with backoff. Keep headroom on the `data_dir` file
  system too.
- The Shotwell dry run copies `gallery.db` into the temp directory.

## Logs and monitoring

- The server logs to stderr, so under systemd to the journal: `journalctl -u gallery`.
- Level and filter: `GALLERY_LOG` (tracing `EnvFilter` syntax), e.g.
  `Environment=GALLERY_LOG=info,gallery_library=debug` in a drop-in. An invalid value
  silently means `info`.
- Colours are used only when stderr is a terminal; lines forwarded from the media
  worker are stripped of escape sequences.
- There is **no access log**: use the reverse proxy's. The server logs 5xx errors,
  start-up, job failures and warnings.
- There is no metrics endpoint. Use `/api/v1/health` (public) for liveness and
  `/api/v1/admin/status` (admin session) for state.

Messages worth knowing:

| Log message | Meaning |
|---|---|
| `first-run setup: no admin exists yet; the one-time setup token is in this file` (with `path=…/setup-token`) | No admin yet; the token is in `<data_dir>/setup-token` (or was shown on the terminal); see INSTALL.md §9. |
| `no password pepper configured` / `no TOTP key configured` | The credentials are not loaded; fix the unit (INSTALL.md §5). |
| `media worker sandbox degraded: landlock only partially enforced by this kernel` | The kernel's Landlock ABI is older than the one the worker requests, so the newest restrictions (some network and scoping rules) are missing. This is expected on current kernels; it was seen on 6.8. The filesystem rules still apply, and the worker's seccomp filter denies `socket()` anyway. |
| `media worker sandbox degraded: landlock not supported …` or `seccomp: … Operation not permitted` | The worker runs without that layer. Under systemd this means the syscall filter blocks `landlock_*`/`seccomp`: use the shipped unit's `SystemCallFilter=` lines. |
| `face recognition is inactive until the models are available` | Run `gallery models fetch`; the running server loads them when they appear. |
| `library root is missing or empty; not reconciled` | A root is not mounted. Nothing is marked offline, on purpose. |
| `job engine did not stop in time` | Jobs were still running 45 s after SIGTERM; they are re-queued at the next start. |

## Moving the library or the server

Paths are stored relative to a root, and the root's absolute path is stored once in the
`roots` table. To move the files *(`root move` verified against a temporary instance)*:

```sh
sudo systemctl stop gallery
# move or remount the files, then:
sudoedit /etc/gallery/gallery.toml                    # library.roots = ["/mnt/photos"]
sudoedit /etc/systemd/system/gallery.service          # ReadWritePaths= to match
sudo -u gallery gallery root list
sudo -u gallery gallery root move /srv/photos /mnt/photos
sudo systemctl daemon-reload && sudo systemctl start gallery
```

- `root move OLD NEW` re-points the root and the companion roots nested below it. It
  refuses while any gallery process runs, when `NEW` is not a directory, or when another
  root with media is already registered at `NEW` (an empty one, registered by a server
  started with the new configuration first, is replaced). Companion roots outside the
  tree are moved with their own `root move`. Details: [`IMPORT.md`](IMPORT.md#moving-the-library-later).
- Do **not** just change `library.roots` and start: the server would register a new root
  and reconcile would import every file there again as a new, uncurated item while the
  old rows go offline. The server logs a hint at start when a root with media has
  vanished and a new one is configured.
- Alternatively keep the path the server sees: mount or bind-mount the new disk at the
  old path (`/etc/fstab`: `/mnt/newdisk/photos /srv/photos none bind 0 0`, or
  `BindPaths=/mnt/newdisk/photos:/srv/photos` in a unit drop-in).
- Another host: restore the library (at the same path, or re-point it with `root move`
  afterwards), plus the data dir and key material ([restore](#restore-drill)).

The Shotwell `[[import.path_map]]` only affects importing from Shotwell. It is not a way
to move an already imported library.

## Troubleshooting

API errors have the shape `{"error":{"code":"…","message":"…"}}`. The codes, from
`gallery-types` (`api/error.rs`):

| Code | HTTP | Typical cause → what to do |
|---|---|---|
| `bad_request`, `validation_failed` | 400 / 422 | Malformed or invalid input. A client bug, or an old app against a new server. |
| `invalid_cursor` | 400 | A stale paging cursor. Reload the list. |
| `unauthenticated` | 401 | No or expired session. Log in again. |
| `invalid_credentials` | 401 | Wrong user/password/code (deliberately not more specific). Repeated failures trigger back-off: per account after 5 failures, per IP after 20, up to 15 min. |
| `totp_invalid` / `totp_reused` | 401 | Wrong code, or a code whose 30 s step was already used. Wait for the next code; check the phone clock. |
| `ceremony_expired` | 401 | A WebAuthn ceremony or login step older than 5 min, or a server restart in between. Start again. |
| `invalid_setup_token` | 401 | The setup token is from an earlier start (it changes at every start) or older than 60 minutes (restart for a new one), or the invitation is older than 7 days (`gallery user invite <name>`). |
| `invalid_token`, `invalid_dpop_proof`, `use_dpop_nonce` | 401 | Phone authentication. The apps retry automatically. Persistent `invalid_dpop_proof`: phone clock off by more than `dpop_skew_secs`, or a proxy that rewrites paths/host. |
| `device_revoked` | 401 | The device was removed, or its user disabled/reset. Pair again. |
| `pairing_code_invalid` | 401 | The QR code is older than 5 min or already used. Create a new one. |
| `upload_token_invalid`, `upload_expired` | 401 / 410 | An upload older than `token_ttl_hours`, or the device was revoked. The app restarts the upload. |
| `reauth_required` | 403 | Sensitive action more than `reauth_minutes` (10) after the last login. Log out and in. |
| `csrf_rejected` | 403 | `Origin` ≠ `public_url`, or a missing `X-Requested-With: gallery`. Usually the site was opened under another name or port than `public_url`. |
| `forbidden`, `scope_missing` | 403 | Role too low (viewer editing), or a device without the scope (e.g. a phone reading the library without `library`). |
| `not_found`, `method_not_allowed` | 404 / 405 | — |
| `setup_required` / `setup_complete` | 409 | First-run state mismatch. |
| `upload_offset_mismatch`, `upload_incomplete` | 409 | Resumable-upload bookkeeping. Clients recover via `HEAD`. |
| `conflict`, `already_exists` | 409 | Name taken (tag, person, saved search) or a state conflict. |
| `media_offline` | 409 | The file is missing on disk (unmounted root?). Reconcile marks it online when it returns. |
| `content_ignored` | 409 | This content was removed earlier and is on the do-not-re-import list. |
| `edit_conflict` | 412 | Edited concurrently elsewhere. Reload. |
| `upload_size_exceeded`, `payload_too_large` | 413 | File larger than `uploads.max_file_mb`, or a request body over the limit. Also check the proxy's `client_max_body_size` / `max_size`. |
| `unsupported_media_type`, `unsupported_format` | 415 / 422 | Not a supported photo/video. For videos: is ffmpeg installed and on `PATH`? |
| `range_not_satisfiable` | 416 | Bad `Range` header. |
| `upload_hash_mismatch` | 422 | The bytes do not match the declared SHA-256 (file changed while uploading). The app re-hashes. |
| `delete_cap_exceeded` | — | Never sent as an error: deletions past `sync.max_deletions_per_call` are rejected per item in the `/sync/assets` answer, and the phone resends them later. |
| `rate_limited` | 429 | Login/pairing back-off, the DPoP replay cache is full, or the per-client request limits (`limits.requests_per_minute`, `limits.max_concurrent_per_client`). Honour `Retry-After`. Behind a proxy that is not in `trusted_proxies`, all clients share one budget. |
| `internal` | 500 | Server bug or I/O error (full disk, permissions). Details only in the journal. |
| `not_implemented` | 501 | `OPTIONS /uploads/{id}` (the iOS upload extension's probe; expected). |
| `service_unavailable` | 503 | The server-wide concurrency cap (`limits.max_concurrent_requests`), database overloaded or closed, Argon2 queue full, ingest not available, tile fetches over their budget. Usually with `Retry-After`. |
| `derivative_unavailable` | 503 | The thumbnail/preview/stream cannot be produced right now (worker failure, timeout). See the journal for the media worker error. |
| `insufficient_storage`, `quota_exceeded` | 507 | Free space below `min_free_mb`, or a device's staging quota is full. |

Common situations:

| Symptom | Check |
|---|---|
| Service does not start, `status=243/CREDENTIALS` | A `.cred` file is missing or does not decrypt on this machine (INSTALL.md §5). |
| Service does not start, `invalid configuration …` | `gallery --config … models list` shows the exact error. Unknown keys are rejected. |
| Start fails with `checking secret key material: password hashes use pepper version N, which is not loaded …` | The credential holding the pepper version that existing hashes use is missing. Restore the pepper file with all its versions. |
| `status=226/NAMESPACE` | A path in `ReadWritePaths=`/`BindPaths=` does not exist. Create it, or fix the drop-in. |
| `binding 127.0.0.1:8080: Address already in use` | Another instance, or the old process is still stopping. |
| Thumbnails missing for some old photos | `gallery jobs list --state failed --kind derivatives`. Often files in a companion root the worker cannot read (INSTALL.md §8), or RAW files without an embedded preview. |
| Passkey login fails after changing the domain | Passkeys are bound to the `public_url` host; enrol again (use `gallery user reset`). |
| Phone stuck "waiting" | Server returns 507/429: check free space and `gallery jobs list`. Phone clock skew shows as `invalid_dpop_proof`. |
| Many items offline | A root not mounted at start, or a wrong path. Fix the mount; the next reconcile brings them back. |

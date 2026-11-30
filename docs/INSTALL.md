# Installing Gallery

From nothing to a running server under your own DNS name, with the Shotwell library
imported and phones pairing. Commands are for a Debian/Ubuntu host with systemd; run the
`sudo` ones as root.

**What was verified where.** Everything in this file was checked against the code. A
command marked *(verified)* was run on the development machine (Ubuntu 22.04, kernel
6.8, systemd 249, ffmpeg 4.4.2, Rust 1.100.1), usually against a temporary directory
rather than the real paths. A command marked *(unverified)* was not run, because it
needs root, a newer systemd, a release build (there was not enough disk for one), a
public DNS name or a phone. Unmarked shell lines are ordinary system administration
(`install`, `useradd`, `chown`).

Contents:

1. [Prerequisites](#1-prerequisites)
2. [Build](#2-build)
3. [User, directories, permissions](#3-user-directories-and-permissions)
4. [Configuration](#4-configuration)
5. [Key material](#5-key-material)
6. [DNS, TLS and the reverse proxy](#6-dns-tls-and-the-reverse-proxy)
7. [The systemd unit](#7-the-systemd-unit)
8. [Import the Shotwell library](#8-import-the-shotwell-library)
9. [First start and the admin account](#9-first-start-and-the-admin-account)
10. [Face recognition models](#10-face-recognition-models)
11. [Pairing a phone](#11-pairing-a-phone)
12. [Backups](#12-backups)
13. [Docker instead of systemd](#13-docker-instead-of-systemd)

## 1. Prerequisites

| Component | Requirement | Why |
|---|---|---|
| OS | Linux, x86-64 or arm64 | The media worker's sandbox uses Landlock, seccomp and rlimits. Landlock needs kernel ≥ 5.13, and full coverage (TCP, scoping, unix sockets) needs newer ABIs. On 6.8 the log says "landlock only partially enforced", which is expected. |
| systemd | ≥ 250 for `LoadCredentialEncrypted=` | Encrypted key material (§5). systemd 249 (Ubuntu 22.04) has only the unencrypted `LoadCredential=` fallback. |
| Rust | stable, ≥ 1.89 (`rust-version`) | Built here with 1.100.1. `rust-toolchain.toml` selects `stable` through rustup. |
| C/C++ toolchain | `cmake`, `g++`, `make`, `pkg-config` | libheif is compiled from vendored source (HEIC/AVIF). SQLite is bundled. |
| ffmpeg + ffprobe | on `PATH`, ≥ 4.3 (4.4.2 tested) | Video probing, poster frames, transcodes, and the HEIC/AVIF fallback. Transcodes use the **libx264** and **aac** encoders. HEIC needs the `hevc` decoder; AVIF needs an AV1 decoder (`libdav1d` or `libaom-av1`). Distribution packages have all of these. |
| Reverse proxy | Caddy ≥ 2 or nginx (optional) | Recommended TLS termination (§6). |

**HEIC/AVIF decoding, as the code behaves.** There are two paths, tried in order:

1. **libheif**, compiled into the binary. It decodes natively only if the codec
   development packages were present **at build time**: `libde265-dev` (HEVC/HEIC),
   `libdav1d-dev` or `libaom-dev` (AV1/AVIF). Whatever it found must then also be
   installed at run time (`libde265-0`, `libdav1d*`). Without them, libheif still
   parses the file but refuses to decode.
2. **ffmpeg fallback.** The server's own ISOBMFF reader extracts the coded tiles,
   ffmpeg decodes them, and the server assembles the grid. This needs no ffmpeg HEIF
   demuxer, so old ffmpeg versions work. The development builds use this path,
   because no codec libraries were installed. HEIC decoding through native libheif has
   not been tried on a real iPhone file.

For native decoding, install `libde265-dev libdav1d-dev` before building. Either way,
install ffmpeg.

```sh
sudo apt install build-essential cmake pkg-config ffmpeg libde265-dev libdav1d-dev
# Rust via rustup: https://rustup.rs  (the repository pins the "stable" channel)
```

## 2. Build

```sh
git clone <this repository> gallery && cd gallery
cargo build --release -p gallery-server --bin gallery          # (unverified)
ls -l target/release/gallery
```

The result is one binary, `gallery`. It contains the server, the CLI, the embedded web
UI, the GeoNames data and the hidden `media-worker` subcommand. The server runs that
subcommand as its sandboxed decoder process.

- The release build was **not** run on the development machine, which had too little
  disk space. Debug builds (`cargo build -p gallery-server`) were used for every check
  in this file.
- A debug binary reads `web/` from the source tree at run time and allows the
  development switches in `[dev]`. Never deploy a debug build.
- `cargo test --release` is not supported (a test stub is debug-only).

Optional: `--features faces-ort` adds the ONNX Runtime face engine. It needs
`libonnxruntime.so` at run time and is required only for the `arcface-r100-int8` model.

```sh
sudo install -m 0755 target/release/gallery /usr/local/bin/gallery
gallery --version
```

## 3. User, directories and permissions

The server runs as an unprivileged system user, `gallery`. It owns its data and cache
directories and needs read/write access to the library tree.

```sh
sudo useradd --system --user-group --home-dir /var/lib/gallery --shell /usr/sbin/nologin gallery
sudo install -d -m 0755 /etc/gallery
sudo install -d -m 0700 /etc/gallery/credentials
# data_dir and cache_dir: the unit's StateDirectory=/CacheDirectory= create and chown
# them on start; create them now only if you run CLI commands before the first start.
sudo install -d -o gallery -g gallery -m 0750 /var/lib/gallery /var/cache/gallery
```

**The library.** The photos stay where they are. The examples use `/srv/photos`. The
server writes into the library:

- new uploads, under `<first root>/%Y/%m/%d/`;
- the upload staging directory, `<first root>/.gallery-staging`;
- the trash directory, when it lives inside the tree (`/srv/photos/.gallery-trash` in
  the example);
- renames: removing a photo with "delete files" moves its file into the trash
  directory, so every root must be writable.

```sh
# Library owned by your login user, shared with the server through ACLs:
sudo setfacl -R -m u:gallery:rwX -m d:u:gallery:rwX /srv/photos
# or simply: sudo chown -R gallery:gallery /srv/photos
```

**Library under `/home`?** Keep the path. Use the drop-in
`deploy/systemd/home-library.conf` (see §7) instead of weakening the unit. The gallery
user still needs `x` on the parent directories for CLI commands, which run outside the
service sandbox: `sudo setfacl -m u:gallery:x /home/alice`.

| Path | Owner / mode | Content | Back up? |
|---|---|---|---|
| `/etc/gallery/gallery.toml` | root:gallery 0640 | configuration | yes |
| `/etc/gallery/credentials/` | root 0700 | encrypted pepper and TOTP key | yes, **plus** an offline plaintext copy (§5) |
| `/var/lib/gallery/` (`data_dir`) | gallery 0750 | `gallery.db`, `backups/`, `companions/`, `models/` | yes, except `models/` |
| `/var/cache/gallery/` (`cache_dir`) | gallery 0750 | thumbnails, previews, transcodes, map tiles | no (regenerated) |
| `/srv/photos/` (library root) | yours + ACL | photos and videos; new uploads | yes |
| `/srv/photos/.gallery-trash` (`trash_dir`) | gallery | removed files until retention | yes, if you want "undo" |
| `/srv/photos/.gallery-staging` | gallery 0700 | unfinished uploads | no |

**CLI commands open the database directly.** There is no admin socket. Run them as the
service user so that the files they create stay readable by the server:

```sh
sudo -u gallery gallery <command>           # --config defaults to /etc/gallery/gallery.toml
```

Running them as root can leave root-owned `gallery.db-wal`, `backups/` or `models/`
behind, and the service then fails on them. The CLI is safe to use while the server is
running; the two unsafe cases refuse with a message (a newer binary that would migrate
the schema under the running server, and `gallery root move`).

## 4. Configuration

```sh
sudo install -m 0640 -o root -g gallery deploy/gallery.example.toml /etc/gallery/gallery.toml
sudoedit /etc/gallery/gallery.toml
```

`deploy/gallery.example.toml` lists every key with its default and explains the
security-relevant ones. The minimum to set:

- `public_url`: your origin, e.g. `https://photos.example.org`. Passkeys are bound to
  this host name, so choose it once.
- `listen` and `[tls]`: §6.
- `[paths]`, `library.roots`: §3.
- `library.default_timezone`: an IANA zone such as `Europe/Moscow`.
- `[import] shotwell_timezone`: the zone Shotwell ran in (§8).

Check the file without starting anything *(verified)*. Run it as `gallery`: the file is
readable only by root and the `gallery` group.

```sh
sudo -u gallery gallery --config /etc/gallery/gallery.toml models list
```

There is no dedicated "check config" command. `models list` loads the configuration
with the same validation as `serve`: TOML syntax, unknown keys, value ranges and
cross-field rules such as "proxy mode needs a loopback listener". It never touches the
database or the network. A bad file prints `gallery: invalid configuration …` and exits
with status 1.

It is a syntax and schema check, not a dry start. These are reported only by `serve`:

- an unknown time-zone name;
- unreadable TLS files or credentials;
- `tls.mode = "files"` combined with a unix-socket `listen`.

## 5. Key material

Two secrets protect credentials stored in the database:

- **`gallery-pepper`**: the password pepper, a secret Argon2 input. Without it, a stolen
  `gallery.db` (or a backup) allows offline password guessing.
- **`gallery-totp-key`**: encrypts TOTP secrets at rest.

The unit hands both to the server as systemd credentials. The server reads
`$CREDENTIALS_DIRECTORY/gallery-pepper` and `…/gallery-totp-key`; the names are fixed.

Formats:

- Pepper: one line per version, `<version>:<material>`, versions ≥ 1, material ≥ 16
  bytes. The highest version is current.
- TOTP key: one line, ≥ 16 bytes.

**Keep a plaintext copy of both offline** (password manager, paper). An encrypted
credential is bound to the machine's credential key, and possibly its TPM. A restore on
another host, or a restore after reinstalling, needs the plaintext. Without the pepper
version that a password hash used, the server refuses to start (`check_secrets`).

```sh
sudo sh -c 'umask 077
  printf "1:%s\n" "$(head -c 32 /dev/urandom | base64)" > /root/gallery-pepper
  head -c 32 /dev/urandom | base64 > /root/gallery-totp-key'
sudo cat /root/gallery-pepper /root/gallery-totp-key   # copy both somewhere safe and offline now
```

**systemd ≥ 250: encrypted credentials** (the shipped unit) *(unverified: systemd 249
here)*:

```sh
sudo systemd-creds encrypt --name=gallery-pepper   /root/gallery-pepper   /etc/gallery/credentials/gallery-pepper.cred
sudo systemd-creds encrypt --name=gallery-totp-key /root/gallery-totp-key /etc/gallery/credentials/gallery-totp-key.cred
sudo shred -u /root/gallery-pepper /root/gallery-totp-key      # after the offline copy
```

**systemd 249 or older.** Replace the two `LoadCredentialEncrypted=` lines with plain
`LoadCredential=` in a drop-in, and keep the files root-only. systemd copies them into a
private ramfs for the service, so the `gallery` user never reads them on disk.
*(LoadCredential= verified with a user-mode transient unit on systemd 249: the server
found both credentials.)*

```sh
sudo install -m 0600 /root/gallery-pepper   /etc/gallery/credentials/gallery-pepper
sudo install -m 0600 /root/gallery-totp-key /etc/gallery/credentials/gallery-totp-key
sudo mkdir -p /etc/systemd/system/gallery.service.d
sudo tee /etc/systemd/system/gallery.service.d/credentials.conf <<'EOF'
[Service]
LoadCredentialEncrypted=
LoadCredential=gallery-pepper:/etc/gallery/credentials/gallery-pepper
LoadCredential=gallery-totp-key:/etc/gallery/credentials/gallery-totp-key
EOF
```

On systemd 249 the shipped unit's `LoadCredentialEncrypted=` lines are ignored with a
warning ("Unknown key name"). The server then starts **without** a pepper and logs `no
password pepper configured`. Do not run like that: install the drop-in above.

**Rotating the pepper.** Append a line `2:<new material>` and keep line 1. Re-encrypt
the credential and restart. Hashes are upgraded to version 2 as users log in.

## 6. DNS, TLS and the reverse proxy

The server must be reachable as `public_url` with a publicly trusted certificate.
WebAuthn requires it, and the apps use the system trust store with no pinning and no
self-signed mode. Create an `A`/`AAAA` record for the name and open TCP 443 (and 80 for
ACME HTTP-01).

Choose one of the two modes.

### Option A (recommended): reverse proxy, `tls.mode = "proxy"`

```toml
public_url = "https://photos.example.org"
listen = "127.0.0.1:8080"
[tls]
mode = "proxy"
trusted_proxies = ["127.0.0.1"]
```

The server speaks plain HTTP on loopback and refuses a non-loopback `listen` in this
mode. It trusts `X-Forwarded-For` only from `trusted_proxies`, and that is the only
forwarded header it reads.

- **Caddy** obtains and renews certificates automatically. Use `deploy/Caddyfile`
  (change the site name): `sudo install -m 0644 deploy/Caddyfile /etc/caddy/Caddyfile
  && sudo systemctl reload caddy`. *(Caddyfile checked with `caddy validate` and
  `caddy fmt`, Caddy 2.11.9; certificate issuance unverified, no public name.)*
- **nginx**: use `deploy/nginx-gallery.conf` with a certbot certificate. Its header
  comment has the first-certificate and renewal steps: standalone first, then webroot
  with `--deploy-hook "systemctl reload nginx"`, since nginx does not pick up a renewed
  certificate until it is reloaded. *(Checked with `nginx -t`. Proxying to a running debug server verified: `/api/v1/health`, the web
  UI, a CSRF-checked POST.)*

Both proxy configs:

- stream request bodies without buffering. Resumable uploads need this.
- allow bodies up to `uploads.max_file_mb`. iOS background uploads send a whole file in
  one `PATCH`.
- set long timeouts.
- must not rewrite paths or serve the gallery under a sub-path. DPoP proofs sign the
  exact URL.

**Unix socket instead of loopback TCP.** Use `listen = "unix:/run/gallery/http.sock"`;
the unit creates `/run/gallery`. After binding, the server sets the socket file's mode
to `tls.socket_mode` (default `0o660`) whatever the process umask, so a proxy whose user
is in the `gallery` group can connect (`sudo usermod -aG gallery caddy`, or `www-data`
for nginx; the proxy also needs `x` on `/run/gallery`). Unix-socket peers are **not**
trusted for `X-Forwarded-For` unless you set `tls.trust_unix_socket = true`; without it
every client appears with the proxy's address *(unverified: the unit's directory
permissions with a real proxy)*.

### Option B: the server terminates TLS, `tls.mode = "files"`

```toml
public_url = "https://photos.example.org"
listen = "[::]:443"            # dual-stack on Linux by default
[tls]
mode = "files"
cert = "/etc/gallery/tls/fullchain.pem"
key  = "/etc/gallery/tls/privkey.pem"
```

- TLS 1.3/1.2 via rustls, HTTP/1.1 only (no HTTP/2 in this mode).
- The certificate files are re-read when their mtime or size changes (checked every
  60 s), and on SIGHUP to the main process:
  `sudo systemctl kill -s HUP --kill-who=main gallery`. Without `--kill-who=main`,
  SIGHUP also kills the media workers. A broken renewal keeps the old certificate and
  logs an error. Never send SIGHUP in proxy mode: the server has no handler there and
  stops (and `Restart=on-failure` does not restart it).
- Port 443 needs `CAP_NET_BIND_SERVICE`: install `deploy/systemd/tls-files.conf` (§7).
- The server listens on one address only. There is no HTTP→HTTPS redirect and no ACME
  client, so use certbot with `--standalone` (it binds port 80 during renewal) or
  DNS-01.
- Let's Encrypt keeps keys root-only; copy them on renewal *(unverified)*:

```sh
sudo install -d -m 0750 -o root -g gallery /etc/gallery/tls
sudo tee /etc/letsencrypt/renewal-hooks/deploy/gallery.sh <<'EOF'
#!/bin/sh
set -e
d=/etc/letsencrypt/live/photos.example.org
install -m 0640 -o root -g gallery "$d/fullchain.pem" /etc/gallery/tls/fullchain.pem
install -m 0640 -o root -g gallery "$d/privkey.pem"   /etc/gallery/tls/privkey.pem
EOF
sudo chmod 0755 /etc/letsencrypt/renewal-hooks/deploy/gallery.sh
sudo certbot certonly --standalone -d photos.example.org      # first certificate
sudo /etc/letsencrypt/renewal-hooks/deploy/gallery.sh
```

## 7. The systemd unit

```sh
sudo install -m 0644 deploy/gallery.service /etc/systemd/system/gallery.service
# Library under /home:
sudo install -D -m 0644 deploy/systemd/home-library.conf /etc/systemd/system/gallery.service.d/home-library.conf
# TLS files mode on port 443:
sudo install -D -m 0644 deploy/systemd/tls-files.conf /etc/systemd/system/gallery.service.d/tls-files.conf
sudoedit /etc/systemd/system/gallery.service      # ReadWritePaths= = your library roots
sudo systemctl daemon-reload
```

What the unit does, and why each choice was made, is in its comments. In short:

- dedicated user;
- `ProtectSystem=strict`, with write access only to the State/Cache/Runtime directories
  and `ReadWritePaths=` (the library);
- `ProtectHome=yes`, or `tmpfs` plus `BindPaths=` for a library under /home;
- `PrivateTmp`, `PrivateDevices`, `NoNewPrivileges`;
- an empty capability bounding set;
- `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`;
- a `@system-service` syscall filter that explicitly adds the `landlock_*` and
  `seccomp` calls the media worker needs. systemd < 252 does not include them in
  `@system-service`. Without them the worker silently loses its Landlock and seccomp
  layers, logged as "media worker sandbox degraded";
- `MemoryDenyWriteExecute`;
- `TimeoutStopSec=60`: the server waits at most 45 s for the job engine, which
  includes the engine's 30 s grace for running jobs, plus a margin;
- `KillMode=mixed`;
- `Restart=on-failure`;
- `Type=exec`: the binary does not implement `sd_notify`.

*Verified on this machine:*

- `systemd-analyze verify` of the unit and of both drop-ins: clean, apart from the
  `LoadCredentialEncrypted` warning of systemd 249.
- The server, media worker and ffmpeg run correctly under the unit's sandbox options in
  a user-mode transient unit. This included `ProtectHome=tmpfs` + `BindPaths=` (the
  home-library drop-in), `LoadCredential=`, the syscall filter and
  `MemoryDenyWriteExecute`. A JPEG got thumbnails and an AVI was transcoded to MP4.
  User mode needs `PrivateUsers=yes` and cannot apply `User=`, `CapabilityBoundingSet=`
  or `PrivateIPC=`.
- `systemd-analyze security` rated that transient unit **1.6 OK**.

The system-mode unit itself has not been started here (no root).

## 8. Import the Shotwell library

Do this **before the first start**. Otherwise the server's reconcile job imports the
same files first as anonymous new items (the importer would then adopt them).

The full runbook, with what the report means, is [`IMPORT.md`](IMPORT.md). The short
version:

```sh
# 1. Quit Shotwell completely. 2. Copy its database (never point the importer at the live file):
sudo install -d -o gallery -g gallery -m 0750 /srv/import       # gallery writes the reports here
sudo install -m 0640 -o gallery -g gallery ~/.local/share/shotwell/data/photo.db /srv/import/photo.db
# 3. Set import.shotwell_db = "/srv/import/photo.db" and import.shotwell_timezone in gallery.toml.
# 4. Dry run: the full report, gallery.db untouched
sudo -u gallery gallery import-shotwell --dry-run --report /srv/import/report.json
# 5. Read the report: missing files (→ --path-map FROM=TO), files outside the roots,
#    unmapped rows, and the Shotwell trash (purged 30 days after import).
# 6. Real run
sudo -u gallery gallery import-shotwell --report /srv/import/report-real.json
```

These commands are *(unverified here)*: the development machine never touches the real
library, and the importer is tested on synthetic Shotwell databases.

- The dry run copies `gallery.db` into the temp directory, so `$TMPDIR` needs room for
  it.
- If the report lists **files outside the library roots** (companion roots, e.g. RAW
  developments that Shotwell keeps elsewhere), the importer registers their directory
  as a companion root and the media worker is allowed to read every registered root
  (roots registered while the server runs are picked up by the cache job every 10
  minutes, so restart the server after an import that added companion roots).
  The directories must still be visible inside the unit (`ReadOnlyPaths=`/
  `BindReadOnlyPaths=` in a drop-in, e.g. when they are under /home).

After the import, the server backfills SHA-256 hashes, thumbnails, places and faces at
low priority. See [`OPERATIONS.md`](OPERATIONS.md#jobs-and-backfills).

## 9. First start and the admin account

```sh
sudo systemctl enable --now gallery
systemctl status gallery
curl -fsS http://127.0.0.1:8080/api/v1/health      # {"status":"ok","version":"0.1.0","api":1}
sudo cat /var/lib/gallery/setup-token               # one-time setup token
```

Until the first admin exists, every start issues a one-time **setup token**. It never
goes to the journal: started by hand on a terminal it is written to that terminal;
under systemd it is written to `<data_dir>/setup-token` (mode 0600) and only that path
is logged (`first-run setup: no admin exists yet; the one-time setup token is in this
file … path=/var/lib/gallery/setup-token`). The file reads:

```
First-run setup: no admin exists yet. Open the web UI and use this one-time setup token (valid for 60 minutes; restart the server for a new one):

    Z4F2-7HF3-SGXX-VUGH-X7PK-7JRD-YSFQ-RHSC
```

*(Verified with the debug build in a temp directory, without a terminal: the token
file, the logged path, `/api/v1/health` and `/api/v1/auth/state` →
`{"setup_required":true,…}`. The browser part below was not run here.)*

- The token is 160 random bits, stored only as a hash, valid for 60 minutes. Each start
  replaces it; the file is removed at the first start after setup is done.
- Open `https://photos.example.org/`. The UI shows **Set up Gallery**. Enter the token
  and a username, then choose:
  - **Passkey (recommended)**: your device creates a passkey. User verification
    (biometric or PIN) is required.
  - **Password and authenticator app**: a password of at least 12 characters plus a TOTP
    app. A password always requires a second factor.
- The first account is the admin. Right away, in **Settings → Security**:
  - generate **recovery codes** (none are created at setup);
  - add a second passkey (e.g. a hardware key).

  Sensitive actions require a login within the last 10 minutes (`auth.reauth_minutes`).

More users *(verified)*:

```sh
sudo -u gallery gallery user add alice --role editor     # prints a 7-day invitation token
sudo -u gallery gallery user list
```

The invitee opens `https://photos.example.org/invite` (the login page links to it as
"Got an invitation?"), enters the code and enrols a passkey or password + TOTP.
Roles: `viewer` reads, `editor` changes the library, `admin` also manages users.

Lost every factor? `sudo -u gallery gallery user reset <name>` wipes that user's
passkeys, password, TOTP and recovery codes, revokes their sessions and devices, and
prints a new invitation. This works for the only admin too.

## 10. Face recognition models

Face recognition is on by default (`faces.enabled = true`), but the model files are not
shipped. Without them the server starts, logs `face recognition is inactive until the
models are available`, and face jobs wait.

```sh
sudo -u gallery gallery models list        # catalogue, licences, local state  (verified)
sudo -u gallery gallery models fetch       # downloads the configured models   (verified, into a temp dir)
sudo -u gallery gallery models verify      # SHA-256 check                      (verified)
# no restart needed: the running server checks every 30 s and loads them
```

`models fetch` is the only network access face recognition makes. It downloads over
HTTPS from pinned upstream revisions (OpenCV Zoo for the default models; Hugging Face
for the optional ArcFace), checks the pinned SHA-256 and installs into
`<data_dir>/models`. You can also place the files there by hand.

| Model (id) | Role | Size | Licence |
|---|---|---|---|
| YuNet `yunet-2026may` (default) | detector | 230 kB | MIT (Copyright (c) 2020 Shiqi Yu) |
| SFace `sface-2021dec` (default) | recogniser | 38.7 MB | Apache-2.0 (grant by OpenCV Zoo; upstream has no licence file) |
| `yunet-2023mar` | detector | 233 kB | MIT |
| `arcface-r100-int8` | recogniser, `ort` engine only | 65.8 MB | Apache-2.0 as stated by the ONNX Model Zoo; provenance unclear, owner opt-in |

Faces imported from Shotwell become confirmed examples of their people. Detection then
runs over the whole library as a background job; see OPERATIONS.md.

## 11. Pairing a phone

1. In the web UI: **Settings → Paired devices → Pair a phone**. This needs a login
   within the last 10 minutes. The QR code is valid for 5 minutes and works once. It
   carries `gallery-pair:v1?server=<public_url>&code=<128-bit code>`.
2. In the app: scan the code and confirm the server address. The app creates a
   hardware-held key (Android Keystore/StrongBox, iOS Secure Enclave) and registers it.
   There are no passwords or refresh tokens on the phone.
3. Default access is **upload + sync**. The phone can back up and update what it
   uploaded, but cannot browse the library. See [`SECURITY.md`](SECURITY.md#device-scopes).

The apps themselves:

- **Android:** build per [`android/README.md`](../android/README.md)
  (`./gradlew assembleStandardDebug`, or the Magisk module for the always-on
  system-install mode, [`android/system-module/`](../android/system-module/)).
- **iOS:** build in Xcode on a Mac per [`ios/README.md`](../ios/README.md). Set
  `GALLERY_SERVER_ORIGIN` to your `public_url`.

Neither app has been run on a phone yet *(unverified)*.

Lost phone: **Settings → Paired devices → remove**. This takes effect immediately:

- the key can no longer get tokens;
- its access tokens are deleted;
- its unfinished uploads' tokens are invalidated. Their staged bytes are deleted by the
  hourly staging cleanup when they expire.

## 12. Backups

The server takes a daily integrity-checked snapshot of `gallery.db` into
`<data_dir>/backups` (03:30, kept 14 days). That snapshot is on the same disk, so it is
not a backup yet. The database is the only copy of all curation (tags, events, edits,
faces), so copy the snapshots, the library and the key material off the machine. The
procedure and a tested restore drill are in
[`OPERATIONS.md`](OPERATIONS.md#backup-and-restore).

## 13. Docker instead of systemd

`deploy/Dockerfile` and `deploy/compose.yaml` run the same binary in a container behind
Caddy.

```sh
cd deploy
cp gallery.example.toml gallery.toml          # set public_url, library.default_timezone, …
# Caddyfile: replace photos.example.org; compose.yaml: the library bind mount (/srv/photos)
(umask 077; mkdir -p secrets
 printf '1:%s\n' "$(head -c 32 /dev/urandom | base64)" > secrets/gallery-pepper
 head -c 32 /dev/urandom | base64 > secrets/gallery-totp-key)
sudo chown -R root:10001 secrets && sudo chmod 0750 secrets && sudo chmod 0640 secrets/*
sudo setfacl -R -m u:10001:rwX -m d:u:10001:rwX /srv/photos     # or chown to 10001
docker compose build

# Shotwell import BEFORE the first `up` (as in §8). Uncomment the ./import volume in
# compose.yaml, put the photo.db copy into deploy/import/, set
# import.shotwell_db = "/srv/import/photo.db" and shotwell_timezone in gallery.toml.
# The report goes to the data volume.
docker compose run --rm --no-deps gallery import-shotwell --dry-run --report /var/lib/gallery/report.json
docker compose run --rm --no-deps gallery import-shotwell --report /var/lib/gallery/report-real.json

docker compose up -d
docker compose exec gallery cat /var/lib/gallery/setup-token   # one-time setup token
docker compose exec gallery gallery models fetch               # loaded without a restart
```

Other CLI commands work the same way:

- `docker compose exec gallery gallery jobs list` against the running container;
- `docker compose run --rm --no-deps gallery …` when it is stopped.

The temp directory (`TMPDIR`, used by the dry run's copy of `gallery.db`) is on the
cache volume. Backups land in the `gallery-data` volume (`/var/lib/gallery/backups`).
Copy them off the host, e.g.
`docker compose cp gallery:/var/lib/gallery/backups ./backups-copy`, or mount a host
directory as `backup.dir` (commented in compose.yaml).

Restore in Docker *(unverified)*, following the steps of OPERATIONS.md's drill. The
image has no `sqlite3`, and snapshots were already integrity-checked when taken:

```sh
docker compose stop                       # both gallery and the proxy
docker compose run --rm --no-deps --entrypoint sh gallery -c '
  cd /var/lib/gallery && mkdir -p pre-restore &&
  for f in gallery.db gallery.db-wal gallery.db-shm; do [ -e $f ] && mv $f pre-restore/; done
  cp backups/gallery-20261129T030118476Z.db gallery.db &&
  rm -rf /var/cache/gallery/derivatives'
docker compose up -d gallery              # proxy still down: re-revoke first (OPERATIONS.md)
docker compose exec gallery gallery user list
docker compose up -d
```

How it fits together:

- The image runs as uid/gid 10001, with `tini` as PID 1 (it reaps orphaned ffmpeg
  processes) and `HEALTHCHECK` on `/api/v1/health`.
- Volumes: `/var/lib/gallery`, `/var/lib/gallery/models`, `/var/cache/gallery` and
  `/srv/photos`.
- `gallery.toml` keeps `tls.mode = "proxy"` with `listen = "127.0.0.1:8080"`. Caddy
  joins the gallery container's network namespace (`network_mode: service:gallery`), so
  the plain-HTTP port is never exposed. The public ports are published on the gallery
  service.
- Compose secrets appear in `/run/secrets`, and `CREDENTIALS_DIRECTORY=/run/secrets`
  points the server at them.
- If Docker's restart policy restarts a crashed gallery container, Caddy stays attached
  to the old network namespace and the site is unreachable until
  `docker compose restart caddy`. Compose-initiated re-creations handle this
  (`depends_on: restart: true`).

**Status: built and run once (2026-11-29).** Docker 29.1.3, overlay2 storage, the
default seccomp and AppArmor (`docker-default`) profiles, kernel 6.8. What was checked:

- `docker build -f deploy/Dockerfile .` succeeded on the first try with the Dockerfile
  unchanged: 6 min 13 s (the release compile took 5 min 22 s), image 617 MB.
- The media worker in the image has libheif linked against `libde265` and `libdav1d`
  (both appear in the worker's memory maps), so HEIC/AVIF decode natively there. A HEIC
  made with `heif-enc` got its thumbnails.
- `docker run` with bind-mounted data, cache, models and library directories (generated
  files only), the secrets in `/run/secrets` and `CREDENTIALS_DIRECTORY` set:
  - first start applied the migrations and wrote `setup-token` (mode 0600, owner
    `gallery`);
  - `/api/v1/health` answered `{"status":"ok",…}`;
  - `HEALTHCHECK` reported `healthy` at its first probe;
  - every process ran as uid 10001: `tini`, `gallery serve` and three
    `gallery media-worker` processes;
  - ffmpeg/ffprobe 7.1.5 were present;
  - the startup reconcile imported a generated JPEG and an MPEG-4/PCM AVI. Their
    thumb256, thumb512 and preview2048 were written, and the AVI got an H.264 High/AAC
    `stream1920` transcode;
  - `gallery models list` printed the catalogue;
  - `docker stop` ended the container in 0.4 s with exit code 0 ("shutting down" in the
    log).
- Sandbox under Docker's default seccomp profile: the worker installed its own seccomp
  filter (`Seccomp: 2`, `Seccomp_filters: 3` in `/proc/<pid>/status`) and set
  `NoNewPrivs`. The only warning was "landlock only partially enforced by this kernel",
  the same as on the host. No `security_opt` or seccomp override is needed.
- `deploy/compose.yaml` with the built image, under a separate project name. Three
  changes for the test: temp library path, the ports `127.0.0.1:18080:80`, and a
  Caddyfile with an `http://` site name, so no certificate was requested. With
  `read_only`, `cap_drop: ALL`, `no-new-privileges` and the tmpfs:
  - both containers started and gallery turned `healthy`;
  - Caddy answered on the published port: health 200, web UI 200, `/api/v1/media` 401
    without login;
  - writing outside the volumes failed ("Read-only file system");
  - derivatives and the AVI transcode completed;
  - `docker compose stop` returned with exit code 0 for both containers.

Not checked: certificate issuance by Caddy (needs a public name), the nginx profile,
`import-shotwell` inside the container, and the restore steps above.

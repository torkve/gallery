# Gallery wire protocols: pairing, DPoP device tokens, resumable uploads, phone sync

Status: frozen in phase 0; amended during the Android/iOS implementation (re-keying,
`DELETE /devices/self`, per-link album sets, cursor rule, edited renditions), for the
device scope `people` and reference faces, and for the device authority model and opaque
per-link handles. It describes the server as built. This document is
normative for the Android, iOS and web clients. Request/response bodies are the DTOs of `gallery_types::api`; their JSON
Schemas and examples are in [API.md](API.md) and [`api-schema.json`](api-schema.json).
Where this document and API.md disagree on a field, API.md (generated from the code)
wins; where they disagree on behaviour, this document wins. The examples are checked
against the server code by `crates/gallery-server/tests/protocol_doc.rs`: every block
preceded by a `<!-- dto: Type -->` marker must deserialise into that wire type without
unknown fields, and pairing codes, `jti` values and the routes named here must be valid
for the real server.

## 0. Notation and common rules

- **Origin.** `ORIGIN` is the server's configured `public_url`, an `https` origin with
  no path, e.g. `https://photos.example.org`. Every path below is relative to
  `ORIGIN/api/v1`.
- **base64url** is RFC 4648 §5 *without padding*. **hex** is lowercase.
- **SHA-256** digests on the wire are 64 lowercase hex digits; clients must send
  lowercase (the schemas declare `^[0-9a-f]{64}$`).
- **Times** are RFC 3339 UTC strings (`2024-05-17T09:30:00Z`), except JWT claims
  (`iat`), which are integer Unix seconds.
- **Errors** always have the body `{"error": {"code": "...", "message": "...",
  "details": {...}?}}`. Clients branch on `code`, never on `message`. The status for
  each code is listed in API.md §Error codes. `HEAD` responses carry no body; their
  status alone identifies the error.
- **Rate limits and load shedding.** Any request may be refused before routing by the
  server's global request limits (`[limits]` in the server configuration):
  `429 rate_limited` when this client exceeds its request rate or its number of
  requests in progress, and `503 service_unavailable` when the server-wide number of
  requests in progress is reached. Both carry `Retry-After: <seconds>`; clients wait at
  least that long and then retry the same request (with a new DPoP proof). Other
  `503` answers (database overloaded, ingest busy) also carry `Retry-After`. A body
  above the server's size limit (`limits.max_body_kb`; upload chunks are exempt) is
  `413 payload_too_large`. The narrower login and pairing limits answer `429` as well.
- **No secrets in URLs.** Tokens travel only in headers or bodies.
- **TLS.** Clients use the platform trust store. No pinning, no self-signed mode.

## 1. Device keys

Each app installation creates **one** P-256 (secp256r1) key pair when it is first
paired:

- Android: Android Keystore, `KeyProperties.PURPOSE_SIGN`, digest SHA-256,
  StrongBox-backed when `FEATURE_STRONGBOX_KEYSTORE` is present, not exportable.
- iOS: Secure Enclave (`kSecAttrTokenIDSecureEnclave`), `kSecAttrKeyTypeECSECPrimeRandom`,
  256 bits, `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` (background uploads
  must be able to sign while the device is locked).

The key is the long-term credential; there are no refresh tokens. Losing the key
means pairing again.

**Public JWK** (RFC 7517/7518), exactly these members:

```json
{"kty": "EC", "crv": "P-256", "x": "<base64url 32 bytes>", "y": "<base64url 32 bytes>"}
```

`x` and `y` are the big-endian affine coordinates, left-padded with zeros to 32 bytes.

**Thumbprint** (`jkt`, RFC 7638): `base64url(SHA-256(UTF-8(J)))` where `J` is exactly
`{"crv":"P-256","kty":"EC","x":"<x>","y":"<y>"}` — members in this order, no
whitespace.

## 2. DPoP proofs (RFC 9449 profile)

Every request authenticated by a device carries a fresh proof in the `DPoP` header.

A proof is a compact JWS `base64url(header) "." base64url(payload) "." base64url(sig)`.

**Header**

```json
{"typ": "dpop+jwt", "alg": "ES256", "jwk": {"kty": "EC", "crv": "P-256", "x": "…", "y": "…"}}
```

`alg` is always `ES256`. `jwk` is the public key only (a `d` member is rejected).

**Signature.** ECDSA P-256 with SHA-256 over the ASCII bytes
`base64url(header) "." base64url(payload)`, encoded as the 64-byte JWS form `R || S`
(each 32 bytes, big-endian, zero-padded). Android `Signature.getInstance("SHA256withECDSA")`
and iOS `SecKeyCreateSignature(.ecdsaSignatureMessageX962SHA256)` produce **DER**;
clients must convert DER → `R || S`. DER signatures are rejected.

**Payload claims** (all required unless marked):

| Claim | Value |
|---|---|
| `jti` | Unique proof id: base64url of ≥ 16 random bytes, at most 64 characters. Never reused. |
| `htm` | The request method in upper case (`POST`, `GET`, `HEAD`, `PATCH`, …). |
| `htu` | See *htu rule* below. |
| `iat` | Creation time, integer Unix seconds. |
| `nonce` | The most recent `DPoP-Nonce` value the client received (§2.2). |
| `ath` | Only on requests that carry an access token: `base64url(SHA-256(ASCII(access_token)))`. |

### 2.1 htu rule

`htu` is `ORIGIN` followed by the request path **exactly as sent on the wire**
(including `/api/v1`, percent-encoding preserved), **without** query string and
fragment. Example: `PATCH https://photos.example.org/api/v1/uploads/901`.

The server compares `htu` byte-for-byte with `<configured public_url origin><request
path>` after lower-casing scheme and host and removing a default port (`:443`). The
`Host` header and any proxy headers are **not** used to build the expected value, so a
reverse proxy must forward the path unchanged.

### 2.2 Nonces

- The server requires a server-issued nonce in every proof.
- Nonces are opaque ASCII strings (at most 128 characters) and remain valid for at
  least 5 minutes.
- Any response — success or error — may carry `DPoP-Nonce: <nonce>`. The client stores
  the latest value it has seen (per server) and uses it in its next proof.
- A proof without a nonce, or with an expired/unknown one, fails with
  `401 use_dpop_nonce`, a fresh `DPoP-Nonce` header and
  `WWW-Authenticate: DPoP error="use_dpop_nonce", algs="ES256"`. The client retries the
  same request **once** with a new proof (new `jti`, new `nonce`). The server checks
  the nonce before the signature and before anything with side effects (only the
  JWS/JWK syntax and, on `/devices/*`, the per-IP request limit come first), so the
  failed attempt has no side effects (in particular it does not consume a pairing
  code).
- A freshly installed client has no nonce; its first request deliberately fails with
  `use_dpop_nonce` and is retried.

### 2.3 Other checks and their errors

| Check | Failure |
|---|---|
| Header/claims syntax, `typ`, `alg`, `jwk` form, signature | `401 invalid_dpop_proof` |
| `htm` ≠ request method, `htu` ≠ expected (§2.1) | `401 invalid_dpop_proof` |
| `abs(now − iat) > auth.dpop_skew_secs` (default 60 s) | `401 invalid_dpop_proof` |
| `(jkt, jti)` already seen within 2 × skew (replay cache) | `401 invalid_dpop_proof` |
| Missing/invalid nonce | `401 use_dpop_nonce` (§2.2) |
| `ath` missing or not matching the access token | `401 invalid_dpop_proof` |
| Proof key thumbprint ≠ the token's bound `jkt` | `401 invalid_token` |

Every 401 above carries `WWW-Authenticate: DPoP error="<code>", algs="ES256"` with the
RFC 9449 / RFC 6750 error name (`invalid_dpop_proof`, `use_dpop_nonce`,
`invalid_token`), which equals the envelope `code`.

## 3. Pairing

### 3.1 Creating a pairing code (browser, user logged in)

`POST /account/devices/pairing` — browser session, **recent re-authentication**
required (`403 reauth_required` otherwise).

```http
POST /api/v1/account/devices/pairing
Content-Type: application/json
X-Requested-With: gallery

{}
```

The device's scopes are chosen **here, in the browser**, when the code is created;
the device itself never requests scopes (§3.2). Optional body field `scopes` (default
`["upload","sync"]`, plus `people` when the server sets
`sync.people_scope_by_default`; `library` and `people` may be requested explicitly;
an empty list is `422 validation_failed`). A device never gets a scope its creator
could not grant: such a request is refused right here with `403 forbidden` (so a
viewer must ask for `["people"]` explicitly — the default set needs editor):

| Scope | Least role of the user creating the code |
|---|---|
| `people` | viewer |
| `upload`, `sync` | editor |
| `library` | admin |

This is the only place the scope check happens. At request time the device still
acts with its user's *current* role. Response `201`:

<!-- dto: PairingResponse -->
```json
{
  "code": "FUFKGVEYGTBQG2PZ7YE66DK6RY",
  "qr_svg": "<svg …>",
  "qr_payload": "gallery-pair:v1?server=https%3A%2F%2Fphotos.example.org&code=FUFKGVEYGTBQG2PZ7YE66DK6RY",
  "expires": "2024-05-17T09:35:00Z",
  "server_url": "https://photos.example.org"
}
```

- `code`: 16 random bytes (128 bits), RFC 4648 base32 upper case without padding —
  26 characters from `A–Z2–7`. Single use, valid 5 minutes, stored only as SHA-256.
- `qr_payload` (the string the QR encodes):
  `gallery-pair:v1?server=<percent-encoded ORIGIN>&code=<code>`. Clients reject
  payloads with another scheme or version, and show `server` to the user before
  connecting.
- Manual entry: clients upper-case the code and strip spaces and `-` before sending.

### 3.2 Registering the device

1. Parse the QR payload; generate the device key (§1) if none exists.
2. `POST ORIGIN/api/v1/devices/pair` with a DPoP proof signed by the new key and the
   body below. The first attempt has no nonce and gets `401 use_dpop_nonce`; retry
   with the returned nonce.

<!-- dto: PairDeviceRequest -->
```http
POST /api/v1/devices/pair
Content-Type: application/json
DPoP: eyJ0eXAiOiJkcG9wK2p3dCIsImFsZyI6IkVTMjU2IiwiandrIjp7Imt0eSI6IkVDIiwiY3J2IjoiUC0yNTYiLCJ4Ijoi…

{
  "code": "FUFKGVEYGTBQG2PZ7YE66DK6RY",
  "name": "Anna's iPhone",
  "platform": "ios",
  "public_key_jwk": {"kty": "EC", "crv": "P-256",
                     "x": "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs",
                     "y": "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA"}
}
```

Decoded proof (no `ath`, there is no access token yet):

```json
{"typ": "dpop+jwt", "alg": "ES256", "jwk": {"kty": "EC", "crv": "P-256", "x": "l8tF…", "y": "9VE4…"}}
{"jti": "Dh2QzivA5zBlhHQWroG6Jg", "htm": "POST", "htu": "https://photos.example.org/api/v1/devices/pair",
 "iat": 1715938230, "nonce": "n_3qT9xW1yZ"}
```

The body has no `scopes` member: the device gets the scopes fixed when the code was
created (§3.1) and learns them from `token.scopes`. `/devices/pair` never answers
`403` over scopes; a code whose creator has been disabled or deleted since is
`401 pairing_code_invalid`, and a creator demoted since only limits what the device
can do at request time.

The server checks, in this order: nonce (§2.2), proof (§2.3), `public_key_jwk` equals
the proof's `jwk`, then the code. Response `201` (`Cache-Control: no-store`):

<!-- dto: PairDeviceResponse -->
```json
{
  "device_id": 3,
  "user": {"id": 1, "username": "anna", "display_name": "Анна", "role": "admin"},
  "token": {"access_token": "gat_Zq0yX2m4K8uQ1vW7sR3tB6nP9cL5dF0hJ", "token_type": "DPoP",
            "expires_in": 600, "scopes": ["upload", "sync"]}
}
```

| Error | Meaning / client action |
|---|---|
| `401 use_dpop_nonce` | Retry once with the new nonce. |
| `401 invalid_dpop_proof` | Client bug (signature format, `htu`, clock). Show an error. |
| `401 pairing_code_invalid` | Unknown, used or expired code (uniform). Ask for a new QR. |
| `409 already_exists` | This key is already registered (another pairing). Generate a new key and retry with a new code. |
| `422 validation_failed` | Bad `name`/`platform`/JWK. |
| `429 rate_limited` | Wait `Retry-After`. |

With `auth.require_attestation = true` the request must also include attestation
material; that extension is specified when attestation is implemented, and the
default (`false`) never requires it.

## 4. Access tokens: `POST /devices/token`

Access tokens are opaque strings (≤ 128 characters, URL-safe), valid for
`expires_in` seconds (default 600). The server stores only their SHA-256 together with
the device and its `jkt`: the token is bound to the device key (the RFC 9449 `cnf.jkt`
confirmation is kept server-side). There is no refresh token; a new access token is
obtained by proving possession of the device key:

```http
POST /api/v1/devices/token
Content-Type: application/json
DPoP: <proof: htm "POST", htu ORIGIN/api/v1/devices/token, nonce, no ath>

{}
```

The device is identified by the thumbprint of the proof's `jwk`. Response `200`
(`Cache-Control: no-store`, usually with a `DPoP-Nonce`):

<!-- dto: DeviceTokenResponse -->
```json
{"access_token": "gat_Zq0yX2m4K8uQ1vW7sR3tB6nP9cL5dF0hJ", "token_type": "DPoP",
 "expires_in": 600, "scopes": ["upload", "sync"]}
```

| Error | Meaning / client action |
|---|---|
| `401 use_dpop_nonce` | Retry once with the new nonce. |
| `401 invalid_dpop_proof` | Bad proof (§2.3). |
| `401 device_revoked` | Device revoked, unknown key, or user disabled: discard the key and local pairing state; the user must pair again. |
| `429 rate_limited` | Wait `Retry-After`. |

Clients request a new token when fewer than 60 s of `expires_in` remain, or after any
`401 invalid_token`. Revocation invalidates the device and all its tokens immediately:
from the browser with `DELETE /account/devices/{id}`, or by the device itself (§4.1).

### 4.1 Unpairing: `DELETE /devices/self`

A device revokes itself ("unpair" in the app) with an ordinary authenticated call —
access token plus DPoP proof (§5), any scope:

```http
DELETE /api/v1/devices/self
Authorization: DPoP gat_Zq0yX2m4K8uQ1vW7sR3tB6nP9cL5dF0hJ
DPoP: <proof: htm "DELETE", htu ORIGIN/api/v1/devices/self, nonce, ath>
```

Response `204`. The revocation is audited (`device_revoked`, target `device:<id>`) like
one from the browser. The device's open upload tokens stop working and its reference
faces (§7.4) are deleted; media it uploaded stay. Nothing is written for a revoked
device afterwards, not even by a request it sent just before: every device write
checks the revocation inside its own transaction (`401 device_revoked`). Afterwards every call answers
`401 invalid_token` and `POST /devices/token` answers `401 device_revoked`; the client
discards its key and pairing state. A client that gets `401 device_revoked` or
`401 invalid_token` from this call treats the device as already unpaired. Browser
sessions get `403 forbidden`.

## 5. Calling the API with a device token

```http
GET /api/v1/sync/state
Authorization: DPoP gat_Zq0yX2m4K8uQ1vW7sR3tB6nP9cL5dF0hJ
DPoP: <proof: htm "GET", htu ORIGIN/api/v1/sync/state, nonce, ath = base64url(SHA-256(token))>
```

| Error | Client action |
|---|---|
| `401 invalid_token` | Get a new token (§4), retry once. |
| `401 use_dpop_nonce` | Retry once with the new nonce. |
| `401 invalid_dpop_proof` | Client bug; do not loop. |
| `401 device_revoked` | Unpair (as in §4). |
| `403 scope_missing` | The device lacks the scope for this route (default scopes are `upload`, `sync`; see API.md auth column). |

Device scopes:

| Scope | Allows |
|---|---|
| `upload` | `/uploads*` (§6) |
| `sync` | `/sync/*` (§7) — full authority only over media this device's own uploads created; on content it merely linked (`known`/`duplicate`) only its link's own album memberships and favourite/picked assertions (§7.2) |
| `people` | list people, create/remove the device's own person links, upload reference faces, read contact matches (§7.3–7.4) |
| `library` | the whole library with the user's role, like a browser session; never granted by default |

A device without the `library` scope can only use routes whose auth names one of its
scopes in API.md: it cannot read the library.

## 6. Resumable uploads

Uploads are content-addressed: the client declares SHA-256 and size up front and the
server accepts only bytes that hash to the declaration.

### 6.1 Deduplicate first: `POST /uploads/check`

Auth: device scope `upload` (or browser session ≥ editor). Up to 500 items.

<!-- dto: UploadCheckRequest -->
```json
{"items": [{"sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "size": 3480112}]}
```

Response `200`, one result per item, same order:

<!-- dto: UploadCheckResponse -->
```json
{"items": [
  {"sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "size": 3480112, "status": "partial", "upload_id": 901, "offset": 1048576},
  {"sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08", "size": 812004, "status": "known", "media_id": 1201, "ignored": false},
  {"sha256": "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae", "size": 1024, "status": "new"}
]}
```

- `known`: the content is in the library, or a user removed it (`ignored: true`, no
  `media_id`). Do not transfer the bytes. `media_id` is given to browser sessions and
  `library` devices; any other device gets it only for an item its own upload
  created — for content uploaded by anyone else the answer is exactly
  `{"sha256", "size", "status": "known", "ignored": false}`. Hidden items exist only
  for administrators: for a hidden item, a caller whose user is not an administrator
  (browser session or device, whatever its scopes) is answered the same way, unless
  its own upload created the item. A phone that needs the
  asset linked to itself (so that later sync deltas apply to it) calls
  `POST /uploads` with its `client_meta`: the server answers `200 known`, records
  the link without a transfer and applies the request's `client_meta` to the item as
  for a finished upload (§6.2). Ignored content is never re-imported
  (`POST /uploads` answers `409 content_ignored`).
- **Reinstall.** The server cursor (§7.1) cannot rebuild a client's local state
  (which assets are linked), so a reinstalled app enumerates and hashes its whole
  library again and re-links everything through `check` + `POST /uploads` (`known`)
  without transferring bytes. This is expected and not an error.
- **Existence oracle.** A device can learn whether content whose bytes it already
  has is in the library, by `check` or by `POST /uploads`. This is inherent to
  deduplication and accepted: it reveals nothing beyond "these exact bytes are
  known" (no id, no metadata), it needs the content itself (SHA-256 cannot be
  enumerated), and a per-device rate limit could not stop a targeted probe but would
  break the re-link after a reinstall. The general per-client request limit
  (`limits.requests_per_minute`) bounds the volume.
- `partial`: an unfinished upload of this content by the same device (or the same
  user, for browser sessions) exists. Resume it with the token you kept; if the token
  was lost, call `POST /uploads` again — it returns the same `id`, the current
  `offset` and a fresh token.
- `new`: upload it.

### 6.2 Create: `POST /uploads`

Auth: device scope `upload` (or browser session ≥ editor).

<!-- dto: CreateUploadRequest -->
```http
POST /api/v1/uploads
Content-Type: application/json
Authorization: DPoP <token>
DPoP: <proof>

{"sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855", "size": 3480112, "file_name": "IMG_4211.HEIC",
 "mtime": "2024-05-17T09:30:05Z",
 "client_meta": {"platform": "ios", "local_id": "9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001",
                 "resource_role": "original", "albums": ["Дача"],
                 "album_ids": ["B84E1E5C-3E0A-4F1B-9D7E-2C1A3B4D5E6F/L0/040"],
                 "favorite": true, "live_photo_id": "6A1F3C2B-0D4E-4F55-9A11-3E2B1C0D9F88",
                 "time_zone": "Europe/Moscow", "utc_offset_min": 180}}
```

Responses:

- `201 Created` with header **`Upload-Token: <token>`** and body
  `{"state": "created", "id": 901, "offset": 0, "expires": "2024-05-18T09:30:00Z"}`.
  `offset` is non-zero when an existing partial upload was resumed (same `id`); any
  previously issued token of that upload stops working.
- `200 OK` `{"state": "known", "media_id": 1201}`: nothing to upload; for a device
  the asset link (`local_id`, `resource_role`) has been recorded and the request's
  `client_meta` applied within the link's authority (§7.2): `albums`
  become the link's complete album set, `favorite: true` raises the favourite
  mapping and `burst_picked: true` flags the picked frame; only on an item this
  device created do `hidden: true` hide it and `burst_id` set its burst group. A link
  never lowers a rating, clears a flag or unhides here — later `/sync/assets` deltas
  do (unhiding: only on a device of an administrator). The same applies when a finished upload is answered `duplicate`.

  **`media_id` of a `known` answer to a device** without the `library` scope is the
  media id only when this device created the item. Otherwise it is an opaque
  **per-link handle**: a negative integer (never a valid media id), stable for the
  link, derived from the device and the link's `local_id` (or the request's SHA-256
  when it has none) — it discloses nothing about the item. Clients store it, never
  use it as a media id. The same handle replaces the id of a **hidden** item for any
  caller whose user is not an administrator, unless its own upload created the item;
  a browser session gets a handle derived from its user instead of a device.

Errors: `409 content_ignored` (a user removed this content; do not upload it),
`413 upload_size_exceeded` (size above `uploads.max_file_mb`),
`507 insufficient_storage` (library below the free-space threshold),
`507 quota_exceeded` (device staging quota), `422 validation_failed` (bad
`file_name`, `client_meta`).

**Upload token.** An opaque URL-safe string (≤ 128 characters), stored server-side
only as SHA-256, valid until `expires` (about 24 h). It authorises exactly
`HEAD /uploads/{id}`, `PATCH /uploads/{id}`, `POST /uploads/{id}/finish` and
`DELETE /uploads/{id}` (§6.8) for that one upload and its declared `{sha256, size}` —
no other credential is needed or looked at on those routes. It is single-purpose: it stops working when the
upload is re-issued (§6.2), discarded (§6.8) or expired; after a successful finish it is
accepted only for repeating `finish`. It also dies with the authority that issued
it, in the same transaction: when the device is revoked, when the user is disabled,
demoted below editor or reset, and — for a browser-issued token — when any session
of the user is revoked (logout, session list, password or role change). A client
that gets `401` asks `POST /uploads` again (same `id`, fresh token) if it still may. Because the bytes must hash to the declared
digest, a leaked token cannot be used to plant arbitrary content.

### 6.3 Query the offset: `HEAD /uploads/{id}`

```http
HEAD /api/v1/uploads/901
Upload-Token: <token>
```

`200` with `Upload-Offset: <bytes durably received>`, `Upload-Length: <declared
size>`, `Cache-Control: no-store`. Errors (status only): `401` (token missing, wrong,
or for another upload — unknown ids are also 401), `410` (expired or discarded: start
over with `POST /uploads`).

### 6.4 Append: `PATCH /uploads/{id}`

```http
PATCH /api/v1/uploads/901
Upload-Token: <token>
Upload-Offset: 1048576
Content-Type: application/offset+octet-stream
Content-Length: 2431536

<bytes 1048576 … 3480111 of the file>
```

- `Upload-Offset` must equal the server's current offset.
- The body may be any length up to the remainder, including the whole remainder in
  one request (the iOS background-upload case). `Content-Length` is recommended;
  chunked transfer encoding is accepted.
- Bytes are written to staging and flushed to disk before the response. If the
  connection breaks mid-body, the bytes that arrived are kept: `HEAD` reports the
  new offset and the client continues from there.
- Success: `204 No Content` with `Upload-Offset: <new offset>`.
- When the offset reaches the declared size, the server verifies the SHA-256 before
  answering. A mismatch answers `422 upload_hash_mismatch`; the upload is discarded
  and the client starts a new one (after re-hashing the file — it probably changed).

| Error | Meaning / client action |
|---|---|
| `409 upload_offset_mismatch` | `details.offset` and the `Upload-Offset` header give the server offset; resume from there. |
| `413 upload_size_exceeded` | The body goes past the declared size; nothing past the size is stored. |
| `415 unsupported_media_type` | Wrong `Content-Type`. |
| `422 upload_hash_mismatch` | See above. |
| `401 upload_token_invalid` | Token missing/wrong; `POST /uploads` again for a fresh one. |
| `410 upload_expired` | Start over. |
| `507 insufficient_storage` / `quota_exceeded` | Retry later. |

### 6.5 Finish: `POST /uploads/{id}/finish`

```http
POST /api/v1/uploads/901/finish
Upload-Token: <token>
Content-Length: 0
```

The server checks completeness, extracts metadata, places the file in the library
(`<root>/%Y/%m/%d/<name>`, never overwriting) and creates the media item (or attaches
the file to an existing item, §6.6) in one transaction. Response `200`:

<!-- dto: FinishUploadResponse -->
```json
{"state": "imported", "media_id": 1306}
```

`state` is `imported` (new media or new file) or `duplicate` (identical content was
already present; the asset link is recorded). For `duplicate` answered to a device
without the `library` scope that did not create the item, `media_id` is the opaque
per-link handle of §6.2 (key: the upload's `local_id`, else `upload:<id>`); so it is
when the item is hidden and the uploading user (by their role at `finish`) is not an
administrator, unless the uploading device created the item. Repeating
`finish` returns the same body, so clients retry it freely after a network error. It may take several seconds;
use a timeout of at least 120 s.

Errors: `409 upload_incomplete` (`details.offset`), `422 unsupported_format` (not a
photo or video the server can import; the upload is discarded), `401`, `410`.

### 6.6 Multi-resource assets (`client_meta.resource_role`)

Resources of one phone asset share `client_meta.local_id` and are uploaded as
separate uploads, in any order. The server pairs them by `(device, local_id)`, and —
for resources of one Live Photo uploaded under **different** local ids — by
`(device, client_meta.live_photo_id)`. Both are valid: iOS has no public Live Photo
pairing id and relies on the shared `local_id`; clients that know the content
identifier (e.g. desktop uploaders reading `IMG_1234.HEIC` + `IMG_1234.MOV`) send it as
`live_photo_id`. Pairing never crosses devices, and a device only adds resources to items its own
uploads created: an `edited`, `live_movie` or `alternate` resource (or a
`client_meta.attach_to`) aimed at content the device merely linked as `known`
becomes a separate item of its own instead of changing someone else's item.

| `resource_role` | Becomes |
|---|---|
| `original` (default) | the media item's master file |
| `edited` | an `edited` file of the same item; it is what the server shows until the phone reverts the edit (§7) |
| `live_movie` | the `live_movie` file of a Live Photo (also matched by `live_photo_id`) |
| `alternate` | the other half of a RAW+JPEG pair: the RAW file is the master, the JPEG its `raw_development` file (developer `camera`) |

A non-`original` resource that arrives before its original becomes a provisional
media item (its `finish` returns that item's `media_id`); when the original is
finished it joins the same item (same `media_id`) as its master and the earlier
resource becomes the `edited`/`live_movie`/`raw_development` file. Of a RAW+JPEG pair
the RAW file is the master whichever role it arrived with. Web uploads may set
`client_meta.attach_to` to a media id to add a non-`original` resource to an existing
item; a device's `attach_to` is honoured only for an item it created.

**Edits.** An edited rendition — an iOS edit, or an
Android in-place modification of a file whose original the server already has — is
uploaded with `resource_role: "edited"` under the asset's `local_id`. Each new
`edited` upload of a `local_id` becomes the version the server shows, replacing the
previous edited version as the current rendition (earlier edited files stay attached
to the item). When the phone returns to the original bytes (iOS "Revert", Android
restoring the original file) the client sends `edited: false` in `/sync/assets`
(§7.2); the server renders the original again and keeps the `edited` files.

### 6.7 Client guidance

- Hash the file once, then `check`, `POST /uploads`, `PATCH`…, `finish`.
- iOS: create the upload (and keep its token) while the app runs or in a
  `BGProcessingTask`; then schedule a background `URLSession` upload task with method
  `PATCH`, the headers above (`Upload-Token`, `Upload-Offset`, `Content-Type`) and the
  remainder written to a temporary file. After it completes, issue `finish` (it can
  also be a background upload task with an empty file). Background tasks carry no
  `Authorization`/`DPoP` headers, which is why the upload token alone suffices.
- iOS background upload extension: it probes `OPTIONS /api/v1/uploads/{id}`, which
  answers **`501`** (the IETF resumable-upload draft is not implemented), and then sends
  **one** `PATCH` at offset 0 with the whole resource and the `Upload-Token` header,
  followed by `finish`. That is a supported path. The extra request headers
  `Upload-Complete`, `Upload-Draft-Interop-Version` and `X-Gallery-Job` are accepted
  and ignored on every upload route.
- Android: run uploads in WorkManager / a foreground service; chunks of 8–64 MiB are
  a good default.
- A client that gives up an upload (the file was deleted or changed before it was
  finished) discards it (§6.8) instead of leaving it to expire in staging.

### 6.8 Discard: `DELETE /uploads/{id}`

```http
DELETE /api/v1/uploads/901
Upload-Token: <token>
```

Gives up an unfinished upload: a `PATCH` still receiving its body is stopped, the
staged bytes are deleted, the upload ends and its token stops working. Response `204`.
Errors (envelope as usual): `401 upload_token_invalid` (token missing, wrong, for
another upload, or already discarded), `410 upload_expired` (expired or failed
already), `409 conflict` (the upload has been imported, or a concurrent `finish`
imported it first — then keep its result; repeating `finish` returns it).

## 7. Phone sync deltas

### 7.1 `GET /sync/state`

Auth: device scope `sync`. Response:

<!-- dto: SyncStateResponse -->
```json
{"device_id": 3, "cursor": "ptok:AAAAAQAAAB4AAAAA",
 "rules": {"album_tag_root": "Albums", "album_mapping": "tag", "favorite": "rating5",
           "upload_hidden": false, "screenshots": "include", "bursts": "all",
           "propagate_deletions": false, "max_deletions_per_call": 50},
 "server_time": "2024-05-17T09:30:00Z"}
```

- `cursor`: the opaque client cursor last stored by `POST /sync/assets` (the PhotoKit
  persistent change token or the MediaStore generation, serialised by the client), or
  `null`. A reinstalled app resumes from it.
- `rules` (server configuration `[sync]`) decide what the client uploads
  (`upload_hidden`, `screenshots: exclude`, `bursts: picked_only`) and how the server
  maps phone state: `album_mapping` — `tag` (an album is the tag
  `<album_tag_root>/<album>`) or `event` (an album is a manual event named after it; an
  item is in one event, so of several albums the first listed wins, and only items in
  automatic events or in this device's album events are moved); `favorite` — `rating5`
  (rating 5) or `flagged`; `propagate_deletions` and `max_deletions_per_call` (§7.2).
  Clients ignore rule members they do not know.
- A browser session (editor) gets `device_id: null`, `cursor: null` and the rules.

### 7.2 `POST /sync/assets`

Auth: device scope `sync` (browser sessions answer `422 validation_failed`). Up to
1000 assets per call.

<!-- dto: SyncAssetsRequest -->
```json
{"cursor": "ptok:AAAAAQAAAB8AAAAA",
 "assets": [
   {"local_id": "9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001", "favorite": true,
    "albums": ["Дача"], "album_ids": ["B84E1E5C-3E0A-4F1B-9D7E-2C1A3B4D5E6F/L0/040"]},
   {"local_id": "1B2C3D4E-0000-4F55-9A11-3E2B1C0D9F88/L0/001", "deleted": true},
   {"local_id": "48213", "replaces_local_id": "1077", "edited": false}
 ]}
```

**Device scope.** A delta only affects media linked to **this device** through earlier
uploads or `known` links (`asset_links`); other assets get outcome `not_linked` (upload
them first). Nothing a device sends can reach another device's links or album
memberships, and a link is not ownership (DESIGN.md §10):

| The linked item was … | the delta may change |
|---|---|
| created by this device's own upload | everything below |
| only linked (`known` / `duplicate` content uploaded by someone else) | `albums`/`album_ids` (the link's memberships and the tags they claimed), `favorite` and `burst_picked` (the link's own assertions), `cloud_id`, `live_photo_id`, `replaces_local_id` |

On a merely linked item, `hidden`, `edited`, `burst_id`, `taken_at` and `location`
are refused: the item's outcome is `rejected` with reason `not_owner`, the link's own
fields of the same item are still applied, and the refusal is final (it does not hold
back the cursor). Deletions of such items are `ignored`. Results for merely linked
items carry no `media_id`.

**Hidden items.** Hidden items exist only for administrators. Once an administrator
hid an item (in the web UI, from an administrator's device — also an asset it uploads
hidden, or an item a phone had hidden already —, or by the Shotwell import; the
upgrade to this behaviour counts every item hidden before it as hidden by an
administrator), a device whose user is not an administrator changes nothing of it —
not even an item its own upload created: for the creating device every field of its delta (deletion
included, also past the deletion cap, and a re-key) is ignored and the outcome is
`unchanged` (with the `media_id` the device is told anyway); any other device gets
exactly the answer a visible item would get (`rejected`/`not_owner`, `ignored`,
`applied`, …), but nothing is written. What is frozen is the item's metadata and
state, never bytes: a further resource the device uploads for it (`resource_role`
`edited`, `live_movie`, `alternate`, also the original of a provisional item) is stored
and attached as for any item of the device, with the normal answer, but none of that
upload's `client_meta` facts apply. A re-key moves the asset's link rows to the new
local id except those to a frozen item, which keep the old id (later deltas under the
new local id alone answer `not_linked` for it); a `cloud_id` is not recorded on them
either. The `client_meta` of a `known` link to it is not applied; a link moved to
or away from it changes none of its tags, events, favourite or flag. An item the
device's own phone hid (`hidden: true`, or an asset that arrived hidden under the
`upload_hidden` rule) stays within its reach — further resources attach, deltas apply —
except that it cannot unhide it, until an administrator hides it too. A provisional item never joins an item on the other
side of the visibility boundary. Upload answers keep telling the creating device its
own item's id. An administrator's device is unaffected.

Per item, in this order:

1. `replaces_local_id`: the asset got a new local id (Android MediaStore
   rebuild, iOS library restore). The server moves every link of `replaces_local_id`
   (all resources, album memberships, per-link state) to `local_id`, then applies the
   rest of the item to it. Repeating a re-key whose old id is already gone is
   `unchanged`; if both ids are linked to different media the item is rejected
   (`rekey_conflict`).
2. `deleted: true` moves the linked item to the server **trash** (never purges), and
   only when all of these hold:
   - `rules.propagate_deletions` is true (otherwise outcome `ignored`);
   - the item is among the first `rules.max_deletions_per_call` deletions of the call
     in request order (otherwise `rejected` with reason `delete_cap_exceeded` — send it
     again in a later call; such an item is refused before anything of it, its re-key
     included, is applied, and it holds back the cursor). Every well-formed deletion
     item counts toward the cap, whatever its outcome: deletions that end up
     `not_linked`, `ignored` or `unchanged` use up the cap as well. With
     `propagate_deletions` off nothing is capped;
   - this device imported the item itself and no other device links it (otherwise
     `ignored`: a phone that merely linked known content cannot delete it).

   With `propagate_deletions` on, an item this device created that is already in the
   trash is `unchanged` (even if another device links it). Each propagated deletion is audited
   (`device_deletion_propagated`). The other fields of a deletion item are not applied.
3. Absent fields are unchanged:
   - `albums` (with optional parallel `album_ids`, same length and order) is the
     **complete album set of this device's link**. A newly reported
     album attaches its tag unless the item already has it. The server remembers which
     attachments phone sync created and detaches only those, and only once no link of
     any device still reports that album for the item — never a tag that another
     device attached first or that the user attached in the web UI. A tag the user
     detached in the web UI is not re-attached while the phone keeps reporting the
     album. An album is mapped to its tag once per device (by `album_ids` when sent,
     else by name); later members follow that tag even if the user renamed or moved
     it, and an album whose tag the user deleted is not mapped again.
   - `favorite`: `true` raises the favourite mapping (rating 5, or the flag); `false`
     undoes it only if this link raised it (a rating 5 set in the web UI or by another
     device stays).
   - `hidden: true` hides the item. `hidden: false` unhides it only when the device's
     user is an administrator (hidden items exist only for administrators); from
     anybody else's device it is ignored; an item an administrator hid is out of
     that device's reach altogether (see "Hidden items" above).
   - `edited: false` means the phone reverted the edit: the server renders the
     original again (the `edited` file is kept); `edited: true` shows the newest
     `edited` file again. A new or changed edit is an upload with
     `resource_role: "edited"` (§6.6).
   - `burst_id` sets the item's burst group; `burst_picked: true` flags the picked
     frame, `false` clears the flag only if this link set it.
   - `live_photo_id` is recorded for pairing later resources (§6.6).
   - `taken_at` changes the capture instant (a known UTC offset is kept); `location`
     fills a missing location or replaces an earlier device location, never one from
     the file or set by the user.
   - `cloud_id` is recorded on the link.

Malformed items (empty or overlong ids, `album_ids` not parallel to `albums`, bad
location) are rejected per item with reason `invalid`; only a call with more than 1000
assets or an invalid `cursor` fails as a whole (`422 validation_failed`).

**Cursor.** `cursor` absent or `null` keeps the stored cursor. A given
cursor is stored only when **no** item of the call was rejected (a final `not_owner`
refusal does not count), so a client that must
resend rejected items never finds the server cursor already past them; the response
always carries the cursor stored after the call (compare it with the one sent).

**Transactions and idempotency.** Calls of one device are processed one at a time.
Items are applied in writer transactions of 200 items; every item is idempotent, so a
call that failed half-way (network error, `5xx`) is simply repeated — what is already
in place answers `unchanged`. The cursor is stored with the last transaction.

Response `200`, one result per item, same order:

<!-- dto: SyncAssetsResponse -->
```json
{"results": [
   {"local_id": "9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001", "outcome": "applied", "media_id": 1306},
   {"local_id": "1B2C3D4E-0000-4F55-9A11-3E2B1C0D9F88/L0/001", "outcome": "rejected",
    "media_id": 1290, "reason": "delete_cap_exceeded"},
   {"local_id": "48213", "outcome": "unchanged", "media_id": 1291}
 ],
 "cursor": "ptok:AAAAAQAAAB4AAAAA"}
```

Outcomes: `applied`, `unchanged`, `not_linked`, `ignored` (a deletion the rules or the
device scope do not propagate), `rejected` (with `reason`: `invalid`,
`delete_cap_exceeded`, `rekey_conflict`, `not_owner`). `not_owner` means the
creator-only fields were dropped and everything else was applied: a client marks
the item synced and must not resend those fields. `media_id` is present only for
items this device created. `applied`, `unchanged`, `ignored` and `rejected` with
reason `not_owner` acknowledge what was sent. An outcome or rejection reason the client
does not know is **not** an acknowledgement: the client keeps the item pending and
sends it again in a later call, as for an item the response does not mention.

Errors: `403 scope_missing`, `422 validation_failed` (more than 1000 assets, invalid
cursor, browser session), `401 device_revoked` (the device was unpaired while the
call ran; nothing of the failed chunk was applied).

**Known gaps** (not specified; clients must not rely on more than stated here):

- **A device cannot drop a link.** No request removes an `asset_links` row: a phone
  deletion that is not propagated (`ignored`), or one that trashed the item, leaves
  the link in place. Links disappear only with the media item (removed from the
  library or purged from the trash) or with the device row (its user deleted).
  Revoking a device keeps its links.
- **No rule for `local_id` reuse.** The protocol assumes a platform never reuses a
  local id for different content. What the server does today if it happens: an upload
  or `known` link under a `(local_id, resource_role)` that is already linked re-points
  that link to the new item (carrying the link's album and favourite state along);
  links of the old asset's other resources stay on the old item.
- **`rekey_conflict` does not resolve by itself.** Both ids stay linked to different
  media, and resending the same re-key is refused again for as long as both links exist
  (a link goes only with its media item, e.g. when that is purged). The clients differ:
  Android retries the item with back-off up to three times while no pending re-key
  of its own could still free the new id, then gives the re-key up — it forgets the
  item's server link and re-links the asset under its new id through `check` +
  `POST /uploads` (a deletion is simply forgotten); the old id's link stays on the
  server. iOS drops the re-key from the item at the first `rekey_conflict`, shows the
  refusal in its history and resends the rest of the delta (now applied to whatever
  the new id is linked to) after an exponential back-off.

### 7.3 People links from phones

Apple exposes no public API for the Photos "People" data, so phones link people
explicitly (DESIGN.md §11.3). A device with the narrow `people` scope (§5) may:

- `GET /people` — list people (id, name, cover face, counts); `GET /people/{id}` —
  one person, with only this device's links;
- `POST /people/{id}/links` and `DELETE /people/{id}/links` — create and remove **its
  own** links of source `contact` or `album`: the link's `device_id` is always the
  calling device (another value is replaced), `apple` links are refused
  (`403 forbidden`), and the `PersonDetail` in the response lists only this device's
  links;
- upload reference faces and read contact matches (§7.4).

An **album link** (`source: "album"`, `external_id` = the album id the client sends in
`album_ids`, `label` = the album name for clients without ids) declares "this album is
person X": the server turns the single detected face of each photo in that album, as
reported by this device through `albums` (§7.2), into a confirmed face of person X.
Photos with several faces, faces confirmed for someone else and faces rejected for X
are left alone. This runs right after a photo's faces are detected, shortly after a link
changes, and periodically (which also covers album membership changes of photos whose
faces were detected earlier).

### 7.4 Reference faces and contact matches

`POST /people/{id}/reference-faces?source=contact&external_id=<contact id>` — scope
`people` (a paired device; browser sessions answer `422`), body = the contact photo as
JPEG (`Content-Type: image/jpeg`), at most 1 MiB and 16 megapixels. The image is stored
as a server-side companion file, decoded only by the sandboxed media worker and
embedded by the face engine in the background. Keyed by (device, `external_id`):
sending again replaces the image. Response `201`:

<!-- dto: ReferenceFaceResponse -->
```json
{"face_id": 12}
```

`face_id` identifies the reference face; it is not a library face and not usable with
`/faces/{id}`. Errors: `404 not_found` (person), `413 upload_size_exceeded`,
`422 unsupported_format` (not a JPEG), `422 validation_failed`, `507 quota_exceeded`
(too many reference faces for this device).

Once embedded, a reference face is also a recognition seed of its person: it can make
the server suggest that person for similar faces in the library, but never confirms a
face on its own. Sending a new image for the contact withdraws the old seed until the
new one is embedded.

`GET /people/contact-matches` — scope `people` (or a browser session: all devices of
the user). For each embedded reference face of the caller, the person whose confirmed
faces (or other reference faces) are most similar is proposed when the similarity
reaches the server's face match threshold and that person has no contact link on the
device yet:

<!-- dto: ContactMatchesResponse -->
```json
{"items": [{"person_id": 5, "external_id": "410FE041-5C4E-48DA-B4DE-04C15EA3DBAC:ABPerson", "score": 0.83}]}
```

The client shows proposals for the user to confirm (by creating the contact link).
Reference faces are deleted when the device is revoked.

## 8. Change feed (web and future clients)

`GET /changes?since=<seq>&limit=<n>` (role ≥ viewer) returns change-log rows with
`seq > since`, oldest first: `{"items": [{"seq", "entity", "id", "op", "at"}],
"cursor": <seq>, "more": bool, "reset": bool}`. Store `cursor` and send it as
`since` next time; fetch again immediately while `more` is true. `reset: true` means
the client's position predates the retained log: reload all state, then continue
from `cursor`.

## 9. Header summary

| Header | Direction | Used by |
|---|---|---|
| `Authorization: DPoP <token>` | request | device API calls (§5) |
| `DPoP: <proof>` | request | `/devices/pair`, `/devices/token`, device API calls |
| `DPoP-Nonce: <nonce>` | response | any response to a DPoP request |
| `WWW-Authenticate: DPoP error="…", algs="ES256"` | response | DPoP-related 401s |
| `Upload-Token: <token>` | response of `POST /uploads` (201); request of `HEAD`/`PATCH`/`finish`/`DELETE /uploads/{id}` | uploads |
| `Upload-Offset: <n>` | request of `PATCH`; response of `HEAD`/`PATCH`, 409 errors | uploads |
| `Upload-Length: <n>` | response of `HEAD` | uploads |
| `Retry-After: <s>` | response | `429 rate_limited` and `503` (global request limits `[limits]`, §0; overload) |
| `X-Requested-With: gallery` | request | browser state changes (CSRF) |
| `Upload-Complete`, `Upload-Draft-Interop-Version`, `X-Gallery-Job` | request | sent by the iOS upload extension; accepted and ignored (§6.7) |

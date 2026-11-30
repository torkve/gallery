import Crypto
import Foundation
@testable import GalleryCore

/// An in-memory implementation of the server side of PROTOCOL.md (pairing, DPoP with nonces
/// and replay cache, tokens, check/create/HEAD/PATCH/finish, sync, people, unpair), written
/// independently of the client: proofs are parsed with JSONSerialization and verified with
/// swift-crypto's ES256 verifier. Used as an in-process `HTTPTransport`. Test hooks inject
/// the failures the client must survive (mirrors the Android FakeGalleryServer).
final class FakeGalleryServer: HTTPTransport, @unchecked Sendable {
    let origin = "https://photos.example.org"
    private let lock = NSLock()

    var nowSeconds: () -> Int64 = { Int64(Date().timeIntervalSince1970) }
    var skewSeconds: Int64 = 60
    var pairingCode = "M3T7Q2KXW7ZB4RFD2YHN6CPA5E"
    var tokenLifetime: Int64 = 600
    var scopes = ["upload", "sync"]

    // state
    private var nonceCounter = 0
    private var validNonces = Set<String>()
    private(set) var currentNonce = ""
    private var seenJti = Set<String>()
    private var tokens: [String: String] = [:] // token -> jkt
    private var tokenCounter = 0
    var devices: [String: Int64] = [:] // jkt -> device id
    var revoked = Set<String>()
    var pairedJwk: EcPublicJwk?
    var unpaired = Set<String>()

    final class Upload {
        let id: Int64
        let sha256: String
        let size: Int64
        var token: String
        var bytes = Data()
        var finished = false
        var mediaId: Int64?
        var clientMeta: [String: Any] = [:]
        /// The finish body (repeating `finish` returns the same body).
        var finishBody: [String: Any]?
        init(id: Int64, sha256: String, size: Int64, token: String) {
            self.id = id; self.sha256 = sha256; self.size = size; self.token = token
        }
    }

    var uploads: [Int64: Upload] = [:]
    private var uploadCounter: Int64 = 900
    private var mediaCounter: Int64 = 1300
    var library: [String: Int64] = [:] // sha -> media id
    var ignored = Set<String>()
    var links: [[String: Any]] = [] // client_meta of POST /uploads calls
    var syncCalls: [[String: Any]] = []
    var storedCursor: String?
    var syncRules: [String: Any] = ["album_tag_root": "Albums", "favorite": "rating5", "upload_hidden": false,
                                    "screenshots": "include", "propagate_deletions": false,
                                    "max_deletions_per_call": 50]
    var linkedLocalIds = Set<String>()
    /// local_id → media id of this device's link (PROTOCOL.md §7.2 device scope).
    var linkMedia: [String: Int64] = [:]
    /// Media items this device's own uploads created (full authority); everything else in
    /// `library` was uploaded by someone else (this device may only link it).
    var ownMedia = Set<Int64>()
    var trashed = Set<Int64>()
    /// Upload ids discarded with `DELETE /uploads/{id}`.
    var discarded: [Int64] = []
    /// Forced `/sync/assets` results per local id (e.g. an outcome a newer server invents).
    var outcomeOverrides: [String: [String: Any]] = [:]
    var people: [[String: Any]] = [["id": 5, "name": "Мария", "hidden": false, "face_count": 3, "suggestion_count": 0]]
    var personLinks: [Int64: [[String: Any]]] = [:]

    // observation
    var requests: [String] = [] // "METHOD /path"
    var proofs: [[String: Any]] = []
    var nonceRejections = 0
    var proofFailures: [String] = []

    // failure hooks
    /// Next PATCH keeps only this many bytes and then "drops the connection".
    var dropNextPatchAfter: Int?
    /// Next finish is processed but the response is lost.
    var dropNextFinish = false
    /// Next PATCH answers 409 offset mismatch without storing anything.
    var offsetMismatchOnce = false
    /// Invalidate every upload token before the next PATCH.
    var invalidateUploadTokensBeforeNextPatch = false
    /// Answer the next POST /uploads with this status/code.
    var failNextCreate: (Int, String)?
    var retryAfterSeconds: Int64?
    /// Every POST /sync/assets answers this status/code.
    var failSyncAssets: (Int, String)?
    /// Transport failure (no response) for the next request whose "METHOD /path" has this prefix.
    var transportFailureFor: String?
    /// The next request whose "METHOD /path" has `prefix` answers `status`/`code` (global
    /// request limits: 429/503 with `Retry-After`).
    var failNextRequest: (prefix: String, status: Int, code: String, retryAfter: String?)?

    init() {
        currentNonce = newNonce()
    }

    func rotateNonce() { locked { validNonces.removeAll(); currentNonce = newNonce() } }
    func expireAllTokens() { locked { tokens.removeAll() } }
    func registerDevice(_ jwk: EcPublicJwk) { locked { devices[jwk.thumbprint] = 3 } }
    func upload(sha: String) -> Upload? { locked { uploads.values.first { $0.sha256 == sha } } }
    func count(_ prefix: String) -> Int { locked { requests.filter { $0.hasPrefix(prefix) }.count } }

    private func locked<T>(_ f: () throws -> T) rethrows -> T {
        lock.lock(); defer { lock.unlock() }
        return try f()
    }

    private func newNonce() -> String {
        nonceCounter += 1
        let n = "n_\(nonceCounter)_q"
        validNonces.insert(n)
        return n
    }

    private func issueToken(_ jkt: String) -> String {
        tokenCounter += 1
        let t = "gat_test_\(tokenCounter)"
        tokens[t] = jkt
        return t
    }

    // MARK: transport

    func send(_ request: HTTPRequest) async throws -> HTTPResponse {
        try locked {
            let comps = URLComponents(url: request.url, resolvingAgainstBaseURL: false)
            let path = comps?.percentEncodedPath ?? ""
            let line = "\(request.method) \(path)"
            requests.append(line)
            if let f = transportFailureFor, line.hasPrefix(f) {
                transportFailureFor = nil
                throw TransportError("injected connection failure")
            }
            if let f = failNextRequest, line.hasPrefix(f.prefix) {
                failNextRequest = nil
                var r = errorResponse(f.status, f.code)
                if let ra = f.retryAfter { r.headers["retry-after"] = ra }
                return r
            }
            return try route(request, path: path, query: comps?.queryItems ?? [])
        }
    }

    private func route(_ req: HTTPRequest, path: String, query: [URLQueryItem]) throws -> HTTPResponse {
        let p = path.hasPrefix("/api/v1") ? String(path.dropFirst(7)) : path
        let m = req.method
        let parts = p.split(separator: "/").map(String.init)
        switch (m, parts.count) {
        case ("POST", _) where p == "/devices/pair": return dpop(req, needToken: false) { self.pair(req, $0) }
        case ("POST", _) where p == "/devices/token": return dpop(req, needToken: false) { self.token($0) }
        case ("DELETE", _) where p == "/devices/self": return dpop(req, needToken: true) { proof in
            // §4.1: revoked at once — its tokens answer invalid_token, /devices/token answers
            // device_revoked, its open upload tokens stop working.
            self.unpaired.insert(proof.jkt)
            self.revoked.insert(proof.jkt)
            self.tokens = self.tokens.filter { $0.value != proof.jkt }
            for u in self.uploads.values where !u.finished { u.token = "revoked_\(u.id)" }
            return HTTPResponse(status: 204)
        }
        case ("POST", _) where p == "/uploads/check": return dpop(req, needToken: true) { _ in self.check(req) }
        case ("POST", _) where p == "/uploads": return dpop(req, needToken: true) { _ in self.create(req) }
        case ("GET", _) where p == "/sync/state": return dpop(req, needToken: true) { _ in self.syncState() }
        case ("POST", _) where p == "/sync/assets": return dpop(req, needToken: true) { _ in self.syncAssets(req) }
        case ("GET", _) where p == "/people": return dpop(req, needToken: true, scope: Self.peopleScopes) { _ in
            self.json(200, ["items": self.people, "next": NSNull()])
        }
        case ("GET", _) where p == "/people/contact-matches":
            return dpop(req, needToken: true, scope: Self.peopleScopes) { _ in self.json(200, ["items": [Any]()]) }
        case ("POST", 3) where parts[0] == "people" && parts[2] == "links":
            return dpop(req, needToken: true, scope: Self.peopleScopes) { _ in self.addLink(req, Int64(parts[1]) ?? 0) }
        case ("DELETE", 2) where parts[0] == "uploads": return discard(req, Int64(parts[1]) ?? 0)
        case ("HEAD", 2) where parts[0] == "uploads": return head(req, Int64(parts[1]) ?? 0)
        case ("PATCH", 2) where parts[0] == "uploads": return patch(req, Int64(parts[1]) ?? 0)
        case ("POST", 3) where parts[0] == "uploads" && parts[2] == "finish": return try finish(req, Int64(parts[1]) ?? 0)
        default: return errorResponse(404, "not_found")
        }
    }

    struct Proof { let jkt: String; let jwk: [String: Any] }

    private func dateHeader() -> String { HTTPDate.format(Date(timeIntervalSince1970: TimeInterval(nowSeconds()))) }

    private func dpopError(_ code: String, status: Int = 401) -> HTTPResponse {
        var r = errorResponse(status, code)
        r.headers["www-authenticate"] = "DPoP error=\"\(code)\", algs=\"ES256\""
        r.headers["dpop-nonce"] = currentNonce
        r.headers["date"] = dateHeader()
        return r
    }

    private func fail(_ why: String) -> HTTPResponse {
        proofFailures.append(why)
        return dpopError("invalid_dpop_proof")
    }

    private func b64json(_ s: Substring) -> [String: Any]? {
        guard !s.contains("="), let d = Base64URL.decode(String(s)) else { return nil }
        return (try? JSONSerialization.jsonObject(with: d)) as? [String: Any]
    }

    /// §7.3: people routes take the narrow `people` scope (or `library`).
    static let peopleScopes = ["people", "library"]

    /// PROTOCOL.md §2.2–2.3 checks: syntax → nonce → signature → htm/htu → iat → ath → replay.
    private func dpop(_ req: HTTPRequest, needToken: Bool, scope: [String]? = nil,
                      _ handler: (Proof) -> HTTPResponse) -> HTTPResponse {
        guard let compact = req.header("DPoP") else { return fail("missing DPoP header") }
        let parts = compact.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count == 3 else { return fail("not a compact JWS") }
        guard let header = b64json(parts[0]) else { return fail("header not JSON") }
        guard let payload = b64json(parts[1]) else { return fail("payload not JSON") }
        guard header["typ"] as? String == "dpop+jwt" else { return fail("typ") }
        guard header["alg"] as? String == "ES256" else { return fail("alg") }
        guard let jwk = header["jwk"] as? [String: Any] else { return fail("jwk") }
        guard Set(jwk.keys) == ["kty", "crv", "x", "y"] else { return fail("jwk members") }
        guard jwk["kty"] as? String == "EC", jwk["crv"] as? String == "P-256",
              let x = jwk["x"] as? String, let y = jwk["y"] as? String,
              Base64URL.decode(x)?.count == 32, Base64URL.decode(y)?.count == 32 else { return fail("jwk kind") }
        guard let nonce = payload["nonce"] as? String, validNonces.contains(nonce) else {
            nonceRejections += 1
            return dpopError("use_dpop_nonce")
        }
        guard let sig = Base64URL.decode(String(parts[2])), sig.count == 64 else { return fail("signature is not R||S") }
        let jwkValue = EcPublicJwk(x: x, y: y)
        guard SoftwareDeviceKey.verifyRaw(jwk: jwkValue, message: Data((parts[0] + "." + parts[1]).utf8), raw: sig) else {
            return fail("bad signature")
        }
        guard payload["htm"] as? String == req.method else { return fail("htm") }
        let expectedHtu = origin + (URLComponents(url: req.url, resolvingAgainstBaseURL: false)?.percentEncodedPath ?? "")
        guard payload["htu"] as? String == expectedHtu else { return fail("htu") }
        guard let iatNum = payload["iat"] as? NSNumber, iatNum.doubleValue == Double(iatNum.int64Value) else { return fail("iat") }
        if abs(nowSeconds() - iatNum.int64Value) > skewSeconds { return fail("iat skew") }
        guard let jti = payload["jti"] as? String, jti.count <= 64, (Base64URL.decode(jti)?.count ?? 0) >= 16 else {
            return fail("jti format")
        }
        let jkt = jwkValue.thumbprint
        if needToken {
            guard let auth = req.header("Authorization"), auth.hasPrefix("DPoP ") else { return dpopError("invalid_token") }
            let token = String(auth.dropFirst(5))
            guard payload["ath"] as? String == DpopProofBuilder.ath(token) else { return fail("ath") }
            guard let bound = tokens[token], bound == jkt else { return dpopError("invalid_token") }
            if revoked.contains(jkt) { return dpopError("device_revoked") }
            if let scope, !scope.contains(where: scopes.contains) { return errorResponse(403, "scope_missing") }
        } else if payload["ath"] != nil {
            return fail("unexpected ath")
        }
        guard seenJti.insert("\(jkt)/\(jti)").inserted else { return fail("jti replay") }
        proofs.append(payload)
        var r = handler(Proof(jkt: jkt, jwk: jwk))
        r.headers["dpop-nonce"] = currentNonce
        r.headers["date"] = dateHeader()
        return r
    }

    func json(_ status: Int, _ body: Any, headers: [String: String] = [:]) -> HTTPResponse {
        var h = headers
        h["Content-Type"] = "application/json"
        return HTTPResponse(status: status, headers: h, body: (try? JSONSerialization.data(withJSONObject: body)) ?? Data())
    }

    func errorResponse(_ status: Int, _ code: String, details: [String: Any]? = nil) -> HTTPResponse {
        var e: [String: Any] = ["code": code, "message": code]
        if let details { e["details"] = details }
        return json(status, ["error": e])
    }

    private func body(_ req: HTTPRequest) -> [String: Any] {
        ((try? JSONSerialization.jsonObject(with: req.body ?? Data())) as? [String: Any]) ?? [:]
    }

    // MARK: routes

    private func pair(_ req: HTTPRequest, _ proof: Proof) -> HTTPResponse {
        let b = body(req)
        guard let pk = b["public_key_jwk"] as? [String: Any], NSDictionary(dictionary: pk).isEqual(to: proof.jwk) else {
            return fail("public_key_jwk differs from the proof jwk")
        }
        guard b["code"] as? String == pairingCode else { return errorResponse(401, "pairing_code_invalid") }
        if devices[proof.jkt] != nil { return errorResponse(409, "already_exists") }
        guard b["platform"] as? String == "ios" else { return errorResponse(422, "validation_failed") }
        devices[proof.jkt] = 3
        pairingCode = "USED"
        pairedJwk = EcPublicJwk(x: proof.jwk["x"] as? String ?? "", y: proof.jwk["y"] as? String ?? "")
        return json(201, ["device_id": 3,
                          "user": ["id": 1, "username": "anna", "display_name": "Анна", "role": "admin"],
                          "token": tokenBody(issueToken(proof.jkt))], headers: ["Cache-Control": "no-store"])
    }

    private func tokenBody(_ t: String) -> [String: Any] {
        ["access_token": t, "token_type": "DPoP", "expires_in": tokenLifetime, "scopes": scopes]
    }

    private func token(_ proof: Proof) -> HTTPResponse {
        if devices[proof.jkt] == nil || revoked.contains(proof.jkt) { return dpopError("device_revoked") }
        return json(200, tokenBody(issueToken(proof.jkt)), headers: ["Cache-Control": "no-store"])
    }

    private func check(_ req: HTTPRequest) -> HTTPResponse {
        let items = body(req)["items"] as? [[String: Any]] ?? []
        let out: [[String: Any]] = items.map { o in
            let sha = o["sha256"] as? String ?? ""
            let size = (o["size"] as? NSNumber)?.int64Value ?? 0
            var r: [String: Any] = ["sha256": sha, "size": size]
            if ignored.contains(sha) {
                r["status"] = "known"; r["ignored"] = true
            } else if let m = library[sha] {
                // §6.1: the id only for an item this device created (or a `library` device).
                r["status"] = "known"; r["ignored"] = false
                if mediaVisible(m) { r["media_id"] = m }
            } else if let partial = uploads.values.first(where: { $0.sha256 == sha && !$0.finished }) {
                r["status"] = "partial"; r["upload_id"] = partial.id; r["offset"] = partial.bytes.count
            } else {
                r["status"] = "new"
            }
            return r
        }
        return json(200, ["items": out])
    }

    private func create(_ req: HTTPRequest) -> HTTPResponse {
        if let (status, code) = failNextCreate {
            failNextCreate = nil
            var r = errorResponse(status, code)
            if let ra = retryAfterSeconds { r.headers["retry-after"] = String(ra) }
            return r
        }
        let b = body(req)
        let sha = b["sha256"] as? String ?? ""
        let size = (b["size"] as? NSNumber)?.int64Value ?? 0
        let meta = b["client_meta"] as? [String: Any] ?? [:]
        links.append(meta)
        if ignored.contains(sha) { return errorResponse(409, "content_ignored") }
        let localId = meta["local_id"] as? String
        if let m = library[sha] {
            if let l = localId { link(l, m) }
            // §6.2: someone else's item → an opaque negative per-link handle.
            return json(200, ["state": "known", "media_id": mediaVisible(m) ? m : linkHandle(localId ?? sha)])
        }
        let u: Upload
        if let existing = uploads.values.first(where: { $0.sha256 == sha && !$0.finished }) {
            existing.token = "upt_\(existing.id)_\(UUID().uuidString)" // re-issue invalidates the old token
            u = existing
        } else {
            uploadCounter += 1
            u = Upload(id: uploadCounter, sha256: sha, size: size, token: "upt_\(uploadCounter)_\(UUID().uuidString)")
            uploads[u.id] = u
        }
        u.clientMeta = meta
        return json(201, ["state": "created", "id": u.id, "offset": u.bytes.count, "expires": "2099-01-01T00:00:00Z"],
                    headers: ["Upload-Token": u.token])
    }

    private func tokenUpload(_ req: HTTPRequest, _ id: Int64) -> Upload? {
        guard let u = uploads[id], req.header("Upload-Token") == u.token else { return nil }
        return u
    }

    private func head(_ req: HTTPRequest, _ id: Int64) -> HTTPResponse {
        guard let u = tokenUpload(req, id) else { return HTTPResponse(status: 401) }
        return HTTPResponse(status: 200, headers: ["Upload-Offset": String(u.bytes.count), "Upload-Length": String(u.size),
                                                   "Cache-Control": "no-store"])
    }

    /// Exposed for the background-session simulation (bodies from files).
    func patch(_ req: HTTPRequest, _ id: Int64) -> HTTPResponse {
        if invalidateUploadTokensBeforeNextPatch {
            invalidateUploadTokensBeforeNextPatch = false
            for u in uploads.values { u.token = "revoked_\(u.id)" }
        }
        guard let u = tokenUpload(req, id) else { return errorResponse(401, "upload_token_invalid") }
        guard req.header("Content-Type") == "application/offset+octet-stream" else {
            return errorResponse(415, "unsupported_media_type")
        }
        guard let offset = req.header("Upload-Offset").flatMap({ Int($0) }) else { return errorResponse(400, "bad_request") }
        let current = u.bytes.count
        if offsetMismatchOnce || offset != current {
            offsetMismatchOnce = false
            var r = errorResponse(409, "upload_offset_mismatch", details: ["offset": current])
            r.headers["upload-offset"] = String(current)
            return r
        }
        let data = req.body ?? Data()
        if let declared = req.header("Content-Length").flatMap(Int.init), declared != data.count {
            return errorResponse(400, "bad_request")
        }
        if Int64(current + data.count) > u.size { return errorResponse(413, "upload_size_exceeded") }
        if let keep = dropNextPatchAfter {
            dropNextPatchAfter = nil
            u.bytes.append(data.prefix(keep))
            return HTTPResponse(status: -1) // marker: connection dropped (see send wrapper)
        }
        u.bytes.append(data)
        if Int64(u.bytes.count) == u.size {
            if Hashing.sha256Hex(u.bytes) != u.sha256 {
                uploads[u.id] = nil
                return errorResponse(422, "upload_hash_mismatch")
            }
        }
        return HTTPResponse(status: 204, headers: ["Upload-Offset": String(u.bytes.count)])
    }

    private func finish(_ req: HTTPRequest, _ id: Int64) throws -> HTTPResponse {
        guard let u = tokenUpload(req, id) else { return errorResponse(401, "upload_token_invalid") }
        if Int64(u.bytes.count) < u.size { return errorResponse(409, "upload_incomplete", details: ["offset": u.bytes.count]) }
        if u.finishBody == nil {
            u.finished = true
            let localId = u.clientMeta["local_id"] as? String
            let state: String
            let media: Int64
            if let existing = library[u.sha256] {
                state = "duplicate"
                media = existing
            } else {
                state = "imported"
                mediaCounter += 1
                media = mediaCounter
                library[u.sha256] = media
                ownMedia.insert(media)
            }
            if let l = localId { link(l, media) }
            u.mediaId = media
            // §6.5: a duplicate of someone else's item → the per-link handle.
            u.finishBody = ["state": state, "media_id": mediaVisible(media) ? media : linkHandle(localId ?? "upload:\(u.id)")]
        }
        if dropNextFinish {
            dropNextFinish = false
            throw TransportError("connection dropped before the finish response")
        }
        return json(200, u.finishBody ?? [:])
    }

    /// `DELETE /uploads/{id}` (Upload-Token only): 204, or 409 once imported.
    private func discard(_ req: HTTPRequest, _ id: Int64) -> HTTPResponse {
        guard let u = tokenUpload(req, id) else { return errorResponse(401, "upload_token_invalid") }
        if u.finished { return errorResponse(409, "conflict") }
        uploads[id] = nil
        discarded.append(id)
        return HTTPResponse(status: 204)
    }

    private func link(_ localId: String, _ media: Int64) {
        linkMedia[localId] = media
        linkedLocalIds.insert(localId)
    }

    private func mediaVisible(_ m: Int64) -> Bool { ownMedia.contains(m) || scopes.contains("library") }

    /// The opaque per-link handle: negative, stable, derived from the device and the key.
    func linkHandle(_ key: String) -> Int64 {
        let hex = Hashing.sha256Hex(Data("device3/\(key)".utf8))
        return -((Int64(hex.prefix(12), radix: 16) ?? 0) + 1)
    }

    private func syncState() -> HTTPResponse {
        json(200, ["device_id": 3, "cursor": (storedCursor.map { $0 as Any } ?? NSNull()), "rules": syncRules,
                   "server_time": "2024-05-17T09:30:00Z"])
    }

    /// PROTOCOL.md §7.2 (final): per-item outcomes; the cursor is stored only when no item
    /// was rejected (`not_owner` does not count); the response carries the stored cursor.
    private func syncAssets(_ req: HTTPRequest) -> HTTPResponse {
        if let (status, code) = failSyncAssets { return errorResponse(status, code) }
        let b = body(req)
        syncCalls.append(b)
        let assets = b["assets"] as? [[String: Any]] ?? []
        if assets.count > 1000 { return errorResponse(422, "validation_failed") }
        let propagate = syncRules["propagate_deletions"] as? Bool ?? false
        let cap = syncRules["max_deletions_per_call"] as? Int ?? 0
        let creatorOnly = ["hidden", "edited", "burst_id", "taken_at", "location"]
        var deletions = 0
        var anyRejected = false
        var results: [[String: Any]] = []
        for o in assets {
            let id = o["local_id"] as? String ?? ""
            func result(_ outcome: String, _ reason: String? = nil) -> [String: Any] {
                var r: [String: Any] = ["local_id": id, "outcome": outcome]
                // §7.2: media_id only for items this device created.
                if let m = linkMedia[id], mediaVisible(m) { r["media_id"] = m }
                if let reason {
                    r["reason"] = reason
                    if reason != "not_owner" { anyRejected = true }
                }
                return r
            }
            if var forced = outcomeOverrides[id] {
                forced["local_id"] = id
                if forced["outcome"] as? String == "rejected" && forced["reason"] as? String != "not_owner" {
                    anyRejected = true
                }
                results.append(forced)
                continue
            }
            if id.isEmpty || id.count > 512 { results.append(result("rejected", "invalid")); continue }
            if let ids = o["album_ids"] as? [Any], (o["albums"] as? [Any])?.count != ids.count {
                results.append(result("rejected", "invalid"))
                continue
            }
            if let old = o["replaces_local_id"] as? String, old != id, let om = linkMedia[old] {
                if let nm = linkMedia[id], nm != om { results.append(result("rejected", "rekey_conflict")); continue }
                linkMedia[old] = nil
                linkedLocalIds.remove(old)
                link(id, om)
            }
            guard let media = linkMedia[id] else { results.append(result("not_linked")); continue }
            let owned = ownMedia.contains(media)
            if (o["deleted"] as? Bool) == true {
                if !propagate { results.append(result("ignored")); continue }
                deletions += 1
                if deletions > cap { results.append(result("rejected", "delete_cap_exceeded")); continue }
                if !owned { results.append(result("ignored")); continue }
                if trashed.contains(media) { results.append(result("unchanged")); continue }
                trashed.insert(media)
                results.append(result("applied"))
                continue
            }
            if !owned && creatorOnly.contains(where: { o[$0] != nil && !(o[$0] is NSNull) }) {
                results.append(result("rejected", "not_owner"))
                continue
            }
            results.append(result("applied"))
        }
        if !anyRejected, let c = b["cursor"] as? String { storedCursor = c }
        return json(200, ["results": results, "cursor": (storedCursor.map { $0 as Any } ?? NSNull())])
    }

    private func addLink(_ req: HTTPRequest, _ id: Int64) -> HTTPResponse {
        let b = body(req)
        personLinks[id, default: []].append(b)
        return json(200, ["id": id, "name": "Мария", "hidden": false, "face_count": 3, "suggestion_count": 0,
                          "links": personLinks[id] ?? [], "created_at": "2024-02-07T09:30:00Z"])
    }
}

/// Wraps the fake so that a `status: -1` marker becomes a dropped connection, as a real
/// transport would report it.
struct DroppingTransport: HTTPTransport {
    let inner: FakeGalleryServer
    func send(_ request: HTTPRequest) async throws -> HTTPResponse {
        let r = try await inner.send(request)
        if r.status == -1 { throw TransportError("connection reset mid-body") }
        return r
    }
}

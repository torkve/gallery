import Foundation

/// The device routes the upload engine and delta sync need (GalleryClient implements them;
/// tests may substitute fakes).
public protocol GalleryAPI: Sendable {
    func checkUploads(_ items: [UploadCheckItem]) async throws -> [UploadCheckResult]
    func createUpload(_ request: CreateUploadRequest) async throws -> CreateUploadResult
    /// `HEAD /uploads/{id}` → `Upload-Offset`.
    func uploadOffset(id: Int64, token: String) async throws -> Int64
    /// `PATCH /uploads/{id}` → the new `Upload-Offset`.
    func appendUpload(id: Int64, token: String, offset: Int64, chunk: Data) async throws -> Int64
    func finishUpload(id: Int64, token: String) async throws -> FinishUploadResponse
    func syncState() async throws -> SyncStateResponse
    func syncAssets(_ request: SyncAssetsRequest) async throws -> SyncAssetsResponse
    /// `DELETE /uploads/{id}` (Upload-Token only): discards an unfinished upload and its
    /// staged bytes on the server.
    func discardUpload(id: Int64, token: String) async throws
}

public extension GalleryAPI {
    func discardUpload(id: Int64, token: String) async throws {
        throw ProtocolViolation("discardUpload is not supported by \(Self.self)")
    }
}

/// HTTP client for one paired server.
///
/// - Every device-authenticated request carries a fresh DPoP proof (new `jti`, latest
///   nonce, `ath` when an access token is sent) — PROTOCOL.md §2, §5.
/// - `401 use_dpop_nonce` is retried once with the nonce from the response; the latest
///   `DPoP-Nonce` of any response is kept for the next proof (§2.2).
/// - Access tokens are cached and refreshed when fewer than 60 s remain or after
///   `401 invalid_token` (§4). `401 device_revoked` surfaces as an `ApiError` with
///   `isDeviceRevoked`; the caller discards the pairing.
/// - A proof rejected as `invalid_dpop_proof` while the server's `Date` is far from the
///   phone clock is retried once with `iat` corrected by the difference.
/// - Upload-token routes (`HEAD`/`PATCH`/`finish`) carry only `Upload-Token` (§6.2), so the
///   same requests can be handed to a background `URLSession` ([backgroundPatchRequest]).
/// - A `429`/`503` with `Retry-After` (global request limits, §0) holds back every request of
///   this client until it has passed: such calls fail at once with the same error and the
///   remaining seconds, without touching the network.
public actor GalleryClient: GalleryAPI {
    public static let tokenRefreshMargin: TimeInterval = 60
    public static let finishTimeout: TimeInterval = 180
    public static let maxCheckItems = 500
    static let skewToleranceSeconds: Int64 = 30
    public static let offsetContentType = "application/offset+octet-stream"

    public nonisolated let origin: ServerOrigin
    private let key: DeviceSigningKey
    private let transport: HTTPTransport
    private let now: @Sendable () -> Date
    private let proofs: DpopProofBuilder

    private var nonce: String?
    private var skewSeconds: Int64 = 0
    /// `Retry-After` gate: no request before `until`.
    private var backpressure: (until: Date, status: Int, code: String)?
    private var token: CachedToken?
    private var refreshing: Task<CachedToken, Error>?

    private struct CachedToken: Sendable {
        let value: String
        let expiresAt: Date
        let scopes: [String]
    }

    public init(origin: ServerOrigin, key: DeviceSigningKey, transport: HTTPTransport,
                now: @escaping @Sendable () -> Date = { Date() }, random: RandomBytes = SystemRandom()) {
        self.origin = origin
        self.key = key
        self.transport = transport
        self.now = now
        self.proofs = DpopProofBuilder(key: key, random: random)
    }

    /// The last nonce seen (diagnostics, tests).
    public var currentNonce: String? { nonce }
    /// The applied clock correction in seconds (server − phone).
    public var clockSkewSeconds: Int64 { skewSeconds }

    // MARK: pairing and tokens

    /// `POST /devices/pair` (§3.2). Never retried on transport errors: the code is single-use.
    public func pair(code: String, deviceName: String) async throws -> PairDeviceResponse {
        let body = try Wire.encoder().encode(PairDeviceRequest(code: code, name: deviceName, platform: .ios,
                                                               publicKeyJwk: key.publicJwk))
        let resp: PairDeviceResponse = try await dpopJSON("POST", "/devices/pair", body: body, withToken: false,
                                                          retryTransport: false)
        store(resp.token)
        return resp
    }

    /// `POST /devices/token` (§4); normally called implicitly.
    @discardableResult
    public func refreshToken() async throws -> DeviceTokenResponse {
        let resp: DeviceTokenResponse = try await dpopJSON("POST", "/devices/token", body: Data("{}".utf8),
                                                           withToken: false, retryTransport: true)
        store(resp)
        return resp
    }

    /// Scopes of the current token (fetches one if needed).
    public func scopes() async throws -> [String] { try await currentToken().scopes }

    /// Seeds the cache with the token returned by pairing (or one kept from earlier).
    public func setToken(_ t: DeviceTokenResponse) { store(t) }

    private func store(_ t: DeviceTokenResponse) {
        token = CachedToken(value: t.accessToken, expiresAt: now().addingTimeInterval(TimeInterval(t.expiresIn)),
                            scopes: t.scopes)
    }

    private func currentToken() async throws -> CachedToken {
        if let t = token, t.expiresAt.timeIntervalSince(now()) > Self.tokenRefreshMargin { return t }
        if let running = refreshing { return try await running.value }
        let task = Task<CachedToken, Error> {
            _ = try await self.refreshToken()
            guard let t = self.token else { throw ProtocolViolation("token refresh produced no token") }
            return t
        }
        refreshing = task
        defer { refreshing = nil }
        return try await task.value
    }

    private func invalidate(_ value: String) {
        if token?.value == value { token = nil }
    }

    // MARK: device API

    public func checkUploads(_ items: [UploadCheckItem]) async throws -> [UploadCheckResult] {
        guard (1...Self.maxCheckItems).contains(items.count) else {
            throw ProtocolViolation("1...\(Self.maxCheckItems) items per check, got \(items.count)")
        }
        let body = try Wire.encoder().encode(UploadCheckRequest(items: items))
        let resp: UploadCheckResponse = try await dpopJSON("POST", "/uploads/check", body: body, withToken: true,
                                                           retryTransport: true)
        guard resp.items.count == items.count else {
            throw ProtocolViolation("check returned \(resp.items.count) results for \(items.count) items")
        }
        return resp.items
    }

    public func createUpload(_ request: CreateUploadRequest) async throws -> CreateUploadResult {
        let body = try Wire.encoder().encode(request)
        let resp = try await dpopCall("POST", "/uploads", body: body, withToken: true, retryTransport: true)
        struct Raw: Decodable {
            let state: String
            let id: Int64?
            let offset: Int64?
            let expires: String?
            let media_id: Int64?
        }
        let raw = try decode(Raw.self, resp.body)
        switch raw.state {
        case "created":
            guard let token = resp.header("Upload-Token"), !token.isEmpty else {
                throw ProtocolViolation("201 created without an Upload-Token header")
            }
            guard let id = raw.id, let offset = raw.offset else { throw ProtocolViolation("created lacks id/offset") }
            return .created(id: id, offset: offset, expires: raw.expires ?? "", token: token)
        case "known":
            // Opaque: the media id, a negative per-link handle, or (tolerated) nothing.
            return .known(mediaId: raw.media_id)
        default:
            throw ProtocolViolation("unexpected POST /uploads state '\(raw.state)'")
        }
    }

    public func uploadOffset(id: Int64, token: String) async throws -> Int64 {
        let resp = try await plain(Self.headRequest(origin: origin, id: id, token: token))
        guard resp.isSuccess else { throw ApiError.from(resp, uploadRoute: true, now: now()) }
        guard let off = resp.header("Upload-Offset").flatMap({ Int64($0.trimmingCharacters(in: .whitespaces)) }), off >= 0 else {
            throw ProtocolViolation("HEAD without a valid Upload-Offset")
        }
        return off
    }

    public func appendUpload(id: Int64, token: String, offset: Int64, chunk: Data) async throws -> Int64 {
        var req = Self.backgroundPatchRequest(origin: origin, id: id, token: token, offset: offset,
                                              length: Int64(chunk.count))
        req.body = chunk
        let resp = try await plain(req)
        return try Self.interpretPatch(resp, now: now())
    }

    public func finishUpload(id: Int64, token: String) async throws -> FinishUploadResponse {
        let resp = try await plain(Self.finishRequest(origin: origin, id: id, token: token))
        return try Self.interpretFinish(resp, now: now())
    }

    public func syncState() async throws -> SyncStateResponse {
        try await dpopJSON("GET", "/sync/state", body: nil, withToken: true, retryTransport: true)
    }

    public func syncAssets(_ request: SyncAssetsRequest) async throws -> SyncAssetsResponse {
        let body = try Wire.encoder().encode(request)
        return try await dpopJSON("POST", "/sync/assets", body: body, withToken: true, retryTransport: true)
    }

    /// `DELETE /uploads/{id}` with the upload token only. `204`; an upload that is already
    /// gone (`401`/`410`) or being imported (`409 conflict`) needs nothing more either.
    public func discardUpload(id: Int64, token: String) async throws {
        let resp = try await plain(HTTPRequest(method: "DELETE", url: origin.apiURL("/uploads/\(id)"),
                                               headers: [("Upload-Token", token)], timeout: 20))
        if resp.isSuccess { return }
        let e = ApiError.from(resp, uploadRoute: true, now: now())
        switch e.code {
        case ErrorCode.uploadTokenInvalid, ErrorCode.uploadExpired, ErrorCode.conflict, ErrorCode.notFound: return
        default: throw e
        }
    }

    /// Overall limit of an unpair call: the user is waiting, and an unreachable server only
    /// means "also remove the device in the browser".
    public static let unpairTimeout: TimeInterval = 20

    /// `DELETE /devices/self` (PROTOCOL.md §4.1): revokes this device server-side. A device
    /// that is already revoked (`401 device_revoked`, or `invalid_token` that a token refresh
    /// cannot cure) counts as success. No transport retry, and the whole call — a token
    /// refresh included — is bounded by `timeout` (a `TransportError` when it runs out).
    public func unpairSelf(timeout: TimeInterval = GalleryClient.unpairTimeout) async throws {
        try await withThrowingTaskGroup(of: Void.self) { group in
            group.addTask { try await self.revokeSelf(requestTimeout: timeout) }
            group.addTask {
                try await Task.sleep(nanoseconds: UInt64(max(0, timeout) * 1_000_000_000))
                throw TransportError("unpair: no answer within \(Int(timeout)) s")
            }
            defer { group.cancelAll() }
            _ = try await group.next()
        }
        token = nil
    }

    private func revokeSelf(requestTimeout: TimeInterval) async throws {
        do {
            _ = try await dpopCall("DELETE", "/devices/self", body: nil, withToken: true, retryTransport: false,
                                   timeout: requestTimeout)
        } catch let e as ApiError where e.isDeviceRevoked || e.code == ErrorCode.invalidToken {
        }
    }

    // MARK: people (PROTOCOL.md §7.3–7.4: the `people` device scope, or `library`)

    public func listPeople(query: String? = nil, cursor: String? = nil, limit: Int = 200) async throws -> Page<PersonSummary> {
        var path = "/people?limit=\(limit)"
        if let query, let q = query.addingPercentEncoding(withAllowedCharacters: .urlQueryValueAllowed) { path += "&q=\(q)" }
        if let cursor, let c = cursor.addingPercentEncoding(withAllowedCharacters: .urlQueryValueAllowed) { path += "&cursor=\(c)" }
        return try await dpopJSON("GET", path, body: nil, withToken: true, retryTransport: true)
    }

    public func person(id: Int64) async throws -> PersonDetail {
        try await dpopJSON("GET", "/people/\(id)", body: nil, withToken: true, retryTransport: true)
    }

    public func addPersonLink(personId: Int64, link: PersonLink) async throws -> PersonDetail {
        let body = try Wire.encoder().encode(link)
        return try await dpopJSON("POST", "/people/\(personId)/links", body: body, withToken: true, retryTransport: true)
    }

    /// `DELETE /people/{id}/links?source=&external_id=&device_id=` (PersonLinkQuery).
    public func removePersonLink(personId: Int64, link: PersonLink) async throws -> PersonDetail {
        guard let ext = link.externalId.addingPercentEncoding(withAllowedCharacters: .urlQueryValueAllowed) else {
            throw ProtocolViolation("external id cannot be encoded")
        }
        var path = "/people/\(personId)/links?source=\(link.source.rawValue)&external_id=\(ext)"
        if let d = link.deviceId { path += "&device_id=\(d)" }
        return try await dpopJSON("DELETE", path, body: nil, withToken: true, retryTransport: true)
    }

    /// §7.4: upload a contact photo (JPEG ≤ 1 MiB) as a reference face of the person.
    public func uploadReferenceFace(personId: Int64, contactId: String, jpeg: Data) async throws -> ReferenceFaceResponse {
        guard let c = contactId.addingPercentEncoding(withAllowedCharacters: .urlQueryValueAllowed) else {
            throw ProtocolViolation("contact id cannot be encoded")
        }
        return try await dpopJSON("POST", "/people/\(personId)/reference-faces?source=contact&external_id=\(c)",
                                  body: jpeg, contentType: "image/jpeg", withToken: true, retryTransport: true)
    }

    /// §7.4: server-proposed person ↔ contact matches from this device's reference faces.
    public func contactMatches() async throws -> [ContactMatchProposal] {
        let r: ContactMatchesResponse = try await dpopJSON("GET", "/people/contact-matches", body: nil,
                                                           withToken: true, retryTransport: true)
        return r.items
    }

    // MARK: upload-token requests (shared with background sessions and the upload extension)

    public static func headRequest(origin: ServerOrigin, id: Int64, token: String) -> HTTPRequest {
        HTTPRequest(method: "HEAD", url: origin.apiURL("/uploads/\(id)"), headers: [("Upload-Token", token)], timeout: 20)
    }

    /// The `PATCH` of PROTOCOL.md §6.4 without a body. Every header is fixed at creation,
    /// which is what a background `URLSession` upload task (or a PhotoKit upload job) needs.
    public static func backgroundPatchRequest(origin: ServerOrigin, id: Int64, token: String, offset: Int64,
                                              length: Int64) -> HTTPRequest {
        HTTPRequest(method: "PATCH", url: origin.apiURL("/uploads/\(id)"), headers: [
            ("Upload-Token", token),
            ("Upload-Offset", String(offset)),
            ("Content-Type", offsetContentType),
            ("Content-Length", String(length)),
        ], timeout: 300)
    }

    public static func finishRequest(origin: ServerOrigin, id: Int64, token: String) -> HTTPRequest {
        HTTPRequest(method: "POST", url: origin.apiURL("/uploads/\(id)/finish"),
                    headers: [("Upload-Token", token), ("Content-Length", "0")], body: Data(), timeout: finishTimeout)
    }

    /// `204` + `Upload-Offset` → the new offset; otherwise the mapped error.
    public static func interpretPatch(_ resp: HTTPResponse, now: Date = Date()) throws -> Int64 {
        guard resp.isSuccess else { throw ApiError.from(resp, uploadRoute: true, now: now) }
        guard let off = resp.header("Upload-Offset").flatMap({ Int64($0.trimmingCharacters(in: .whitespaces)) }), off >= 0 else {
            throw ProtocolViolation("PATCH without a valid Upload-Offset")
        }
        return off
    }

    public static func interpretFinish(_ resp: HTTPResponse, now: Date = Date()) throws -> FinishUploadResponse {
        guard resp.isSuccess else { throw ApiError.from(resp, uploadRoute: true, now: now) }
        do {
            return try Wire.decoder.decode(FinishUploadResponse.self, from: resp.body)
        } catch {
            throw ProtocolViolation("malformed finish response")
        }
    }

    // MARK: DPoP machinery

    private func plain(_ req: HTTPRequest) async throws -> HTTPResponse {
        try checkBackpressure()
        let resp = try await transport.send(req)
        noteBackpressure(resp)
        return resp
    }

    /// Fails fast while a `Retry-After` from an earlier response has not passed.
    private func checkBackpressure() throws {
        guard let b = backpressure else { return }
        let left = b.until.timeIntervalSince(now())
        if left <= 0 { backpressure = nil; return }
        throw ApiError(status: b.status, code: b.code, message: "waiting for Retry-After",
                       retryAfterSeconds: Int64(left.rounded(.up)))
    }

    /// Upper bound on a `Retry-After` honoured as given (30 days): only a guard against a
    /// garbage header value; any real delay is kept in full (PROTOCOL.md §0: wait at least).
    static let maxRetryAfterSeconds: Int64 = 30 * 24 * 3600

    private func noteBackpressure(_ resp: HTTPResponse) {
        guard resp.status == 429 || resp.status == 503 else { return }
        let e = ApiError.from(resp, uploadRoute: false, now: now())
        guard let secs = e.retryAfterSeconds, secs > 0 else { return }
        let until = now().addingTimeInterval(TimeInterval(min(secs, Self.maxRetryAfterSeconds)))
        if let b = backpressure, b.until >= until { return }
        backpressure = (until, resp.status, e.code)
    }

    private func dpopJSON<T: Decodable>(_ method: String, _ path: String, body: Data?,
                                        contentType: String = "application/json", withToken: Bool,
                                        retryTransport: Bool) async throws -> T {
        let resp = try await dpopCall(method, path, body: body, contentType: contentType, withToken: withToken,
                                      retryTransport: retryTransport)
        return try decode(T.self, resp.body)
    }

    private func decode<T: Decodable>(_ type: T.Type, _ data: Data) throws -> T {
        do {
            return try Wire.decoder.decode(T.self, from: data)
        } catch {
            throw ProtocolViolation("malformed \(T.self): \(error)")
        }
    }

    /// One logical request: at most one nonce retry, one token-refresh retry, one clock-skew
    /// retry and (when `retryTransport`) one transport retry — each attempt with a fresh proof.
    private func dpopCall(_ method: String, _ path: String, body: Data?, contentType: String = "application/json",
                          withToken: Bool, retryTransport: Bool, timeout: TimeInterval? = nil) async throws -> HTTPResponse {
        var nonceRetried = false
        var tokenRetried = false
        var skewRetried = false
        var transportRetried = !retryTransport
        while true {
            let accessToken = withToken ? try await currentToken().value : nil
            var req = HTTPRequest(method: method, url: origin.apiURL(path), body: body)
            if let timeout { req.timeout = timeout }
            if body != nil { req.setHeader("Content-Type", contentType) }
            let iat = Int64(now().timeIntervalSince1970.rounded(.down)) + skewSeconds
            let htu = DpopProofBuilder.htu(origin: origin.value, encodedPath: req.encodedPath)
            req.setHeader("DPoP", try proofs.build(method: method, htu: htu, iat: iat, nonce: nonce,
                                                   accessToken: accessToken))
            if let accessToken { req.setHeader("Authorization", "DPoP \(accessToken)") }
            let resp: HTTPResponse
            do {
                resp = try await plain(req)
            } catch let e as TransportError {
                if !transportRetried { transportRetried = true; continue }
                throw e
            }
            if let n = resp.header("DPoP-Nonce"), !n.isEmpty, n.count <= 128, n.allSatisfy({ $0.isASCII }) {
                nonce = n
            }
            if resp.isSuccess { return resp }
            let err = ApiError.from(resp, uploadRoute: false, now: now())
            if err.code == ErrorCode.useDpopNonce && !nonceRetried {
                nonceRetried = true
            } else if err.code == ErrorCode.invalidToken && withToken && !tokenRetried {
                tokenRetried = true
                if let accessToken { invalidate(accessToken) }
            } else if err.code == ErrorCode.invalidDpopProof && !skewRetried && adjustSkew(resp) {
                skewRetried = true
            } else {
                throw err
            }
        }
    }

    /// When a proof is rejected and the server's `Date` is far from the phone clock, `iat`
    /// is probably outside the 60 s window: correct it by the difference.
    private func adjustSkew(_ resp: HTTPResponse) -> Bool {
        guard let d = resp.header("Date").flatMap(HTTPDate.parse) else { return false }
        let diff = Int64((d.timeIntervalSince(now())).rounded())
        if abs(diff - skewSeconds) <= Self.skewToleranceSeconds { return false }
        skewSeconds = diff
        return true
    }
}

extension CharacterSet {
    /// RFC 3986 unreserved characters: safe inside a query value.
    static let urlQueryValueAllowed = CharacterSet(charactersIn:
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~")
}

import Foundation
import XCTest
@testable import GalleryCore

final class Clock: @unchecked Sendable {
    private let lock = NSLock()
    private var t: Date
    init(_ t: Date = Date()) { self.t = t }
    var now: Date { lock.lock(); defer { lock.unlock() }; return t }
    func advance(_ s: TimeInterval) { lock.lock(); t = t.addingTimeInterval(s); lock.unlock() }
    func set(_ d: Date) { lock.lock(); t = d; lock.unlock() }
}

/// A transport answering from a queue of canned responses (bodiless HEAD errors etc.).
final class CannedTransport: HTTPTransport, @unchecked Sendable {
    var responses: [HTTPResponse]
    var seen: [HTTPRequest] = []
    init(_ r: [HTTPResponse]) { responses = r }
    func send(_ request: HTTPRequest) async throws -> HTTPResponse {
        seen.append(request)
        return responses.isEmpty ? HTTPResponse(status: 500) : responses.removeFirst()
    }
}

final class GalleryClientTests: XCTestCase {
    var fake: FakeGalleryServer!
    let key = SoftwareDeviceKey()
    let clock = Clock()

    override func setUp() {
        fake = FakeGalleryServer()
        let c = clock
        fake.nowSeconds = { Int64(c.now.timeIntervalSince1970) }
    }

    private func client(_ k: SoftwareDeviceKey? = nil, clock: Clock? = nil) throws -> GalleryClient {
        let c = clock ?? self.clock
        return GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: k ?? key, transport: fake, now: { c.now })
    }

    private func tokenIssues() -> Int {
        fake.proofs.filter { ($0["htu"] as? String)?.hasSuffix("/devices/token") == true }.count
    }

    func testPairingDoesTheNonceDanceAndTheFailedAttemptDoesNotConsumeTheCode() async throws {
        let c = try client()
        let resp = try await c.pair(code: "M3T7Q2KXW7ZB4RFD2YHN6CPA5E", deviceName: "iPhone")
        XCTAssertEqual(resp.deviceId, 3)
        XCTAssertEqual(resp.user.username, "anna")
        XCTAssertEqual(resp.user.displayName, "Анна")
        XCTAssertEqual(resp.token.scopes, ["upload", "sync"])
        XCTAssertEqual(fake.nonceRejections, 1) // first attempt had no nonce
        XCTAssertEqual(fake.requests, ["POST /api/v1/devices/pair", "POST /api/v1/devices/pair"])
        XCTAssertEqual(fake.pairedJwk, key.publicJwk)
        XCTAssertTrue(fake.proofFailures.isEmpty, "\(fake.proofFailures)")
        // The pairing token is used directly: no /devices/token call needed.
        _ = try await c.syncState()
        XCTAssertEqual(fake.requests.last, "GET /api/v1/sync/state")
        XCTAssertEqual(tokenIssues(), 0)
    }

    func testPairingErrorsAreMappedToCodes() async throws {
        do {
            _ = try await client().pair(code: "AAAAAAAAAAAAAAAAAAAAAAAAAA", deviceName: "x")
            XCTFail("expected an error")
        } catch let e as ApiError {
            XCTAssertEqual(e.code, ErrorCode.pairingCodeInvalid)
            XCTAssertEqual(e.status, 401)
        }
        fake.registerDevice(key.publicJwk)
        do {
            _ = try await client().pair(code: fake.pairingCode, deviceName: "x")
            XCTFail("expected an error")
        } catch let e as ApiError {
            XCTAssertEqual(e.code, ErrorCode.alreadyExists)
        }
    }

    func testTokenIsCachedRefreshedBeforeExpiryAndAfterInvalidToken() async throws {
        fake.registerDevice(key.publicJwk)
        let c = try client()
        _ = try await c.syncState()
        _ = try await c.syncState()
        XCTAssertEqual(tokenIssues(), 1)

        clock.advance(600 - 59) // fewer than 60 s left → refresh first
        _ = try await c.syncState()
        XCTAssertEqual(tokenIssues(), 2)

        fake.expireAllTokens() // server forgot the token → 401 invalid_token → refresh → retry once
        _ = try await c.syncState()
        XCTAssertEqual(tokenIssues(), 3)
        XCTAssertTrue(fake.proofFailures.isEmpty, "\(fake.proofFailures)")
    }

    func testConcurrentCallsShareOneTokenRefresh() async throws {
        fake.registerDevice(key.publicJwk)
        let c = try client()
        try await withThrowingTaskGroup(of: Void.self) { g in
            for _ in 0..<8 { g.addTask { _ = try await c.syncState() } }
            try await g.waitForAll()
        }
        XCTAssertEqual(tokenIssues(), 1)
    }

    func testProofClaimsBindMethodURLAndToken() async throws {
        fake.registerDevice(key.publicJwk)
        let c = try client()
        _ = try await c.checkUploads([UploadCheckItem(sha256: String(repeating: "e", count: 64), size: 0)])
        let last = try XCTUnwrap(fake.proofs.last)
        XCTAssertEqual(last["htm"] as? String, "POST")
        XCTAssertEqual(last["htu"] as? String, fake.origin + "/api/v1/uploads/check")
        XCTAssertNotNil(last["ath"])
        let tokenProof = try XCTUnwrap(fake.proofs.first { ($0["htu"] as? String)?.hasSuffix("/devices/token") == true })
        XCTAssertNil(tokenProof["ath"])
        let jtis = fake.proofs.compactMap { $0["jti"] as? String }
        XCTAssertEqual(jtis.count, Set(jtis).count)
    }

    func testNonceRotationIsHandledWithOneRetry() async throws {
        fake.registerDevice(key.publicJwk)
        let c = try client()
        _ = try await c.syncState()
        let before = await c.currentNonce
        fake.rotateNonce()
        _ = try await c.syncState()
        let after = await c.currentNonce
        XCTAssertNotEqual(before, after)
        XCTAssertEqual(fake.nonceRejections, 2) // initial + after rotation
    }

    func testRevokedDeviceSurfacesAsDeviceRevoked() async throws {
        fake.registerDevice(key.publicJwk)
        fake.revoked.insert(key.publicJwk.thumbprint)
        do {
            _ = try await client().syncState()
            XCTFail("expected device_revoked")
        } catch let e as ApiError {
            XCTAssertTrue(e.isDeviceRevoked)
        }
    }

    func testPhoneClockFarOffIsCorrectedFromTheServerDateHeader() async throws {
        fake.registerDevice(key.publicJwk)
        let server = Clock()
        fake.nowSeconds = { Int64(server.now.timeIntervalSince1970) }
        let phone = Clock(server.now.addingTimeInterval(-3600)) // phone one hour behind
        let c = try client(clock: phone)
        _ = try await c.syncState() // nonce → invalid_dpop_proof (iat) → skew corrected → success
        XCTAssertFalse(fake.proofFailures.isEmpty)
        XCTAssertTrue(fake.proofFailures.allSatisfy { $0 == "iat skew" })
        let skew = await c.clockSkewSeconds
        XCTAssertEqual(Double(skew), 3600, accuracy: 2)
        // Subsequent calls need no further correction.
        let failures = fake.proofFailures.count
        _ = try await c.syncState()
        XCTAssertEqual(fake.proofFailures.count, failures)
    }

    func testTransportFailureIsRetriedOnceWithAFreshProof() async throws {
        fake.registerDevice(key.publicJwk)
        let c = try client()
        _ = try await c.syncState()
        fake.transportFailureFor = "GET /api/v1/sync/state"
        _ = try await c.syncState()
        let jtis = fake.proofs.compactMap { $0["jti"] as? String }
        XCTAssertEqual(jtis.count, Set(jtis).count)
    }

    func testPairingIsNotRetriedOnTransportErrors() async throws {
        fake.transportFailureFor = "POST /api/v1/devices/pair"
        do {
            _ = try await client().pair(code: fake.pairingCode, deviceName: "x")
            XCTFail("expected a transport error")
        } catch is TransportError {}
        XCTAssertEqual(fake.count("POST /api/v1/devices/pair"), 1)
    }

    func testBodilessHeadErrorsMapByStatusAnd429ExposesRetryAfter() async throws {
        let canned = CannedTransport([
            HTTPResponse(status: 401),
            HTTPResponse(status: 410),
            HTTPResponse(status: 429, headers: ["Retry-After": "17"],
                         body: Data(#"{"error":{"code":"rate_limited","message":"slow down"}}"#.utf8)),
        ])
        let c = GalleryClient(origin: try ServerOrigin.parse("https://h.example"), key: key, transport: canned)
        do { _ = try await c.uploadOffset(id: 1, token: "t"); XCTFail() } catch let e as ApiError {
            XCTAssertEqual(e.code, ErrorCode.uploadTokenInvalid)
        }
        do { _ = try await c.uploadOffset(id: 1, token: "t"); XCTFail() } catch let e as ApiError {
            XCTAssertEqual(e.code, ErrorCode.uploadExpired)
        }
        do { _ = try await c.finishUpload(id: 1, token: "t"); XCTFail() } catch let e as ApiError {
            XCTAssertEqual(e.code, ErrorCode.rateLimited)
            XCTAssertEqual(e.retryAfterSeconds, 17)
        }
        // Upload-token routes carry no DPoP and no Authorization.
        for r in canned.seen {
            XCTAssertNil(r.header("DPoP"))
            XCTAssertNil(r.header("Authorization"))
            XCTAssertEqual(r.header("Upload-Token"), "t")
        }
    }

    func testWWWAuthenticateGivesTheCodeWhenTheBodyIsMissing() {
        let r = HTTPResponse(status: 401, headers: ["WWW-Authenticate": #"DPoP error="use_dpop_nonce", algs="ES256""#])
        XCTAssertEqual(ApiError.from(r, uploadRoute: false).code, ErrorCode.useDpopNonce)
        let date = HTTPResponse(status: 503, headers: ["Retry-After": HTTPDate.format(Date().addingTimeInterval(120))])
        XCTAssertEqual(Double(ApiError.from(date, uploadRoute: false).retryAfterSeconds ?? 0), 120, accuracy: 2)
    }

    func testUnpairCallsDeleteDevicesSelf() async throws {
        fake.registerDevice(key.publicJwk)
        let c = try client()
        try await c.unpairSelf()
        XCTAssertEqual(fake.requests.last, "DELETE /api/v1/devices/self")
        XCTAssertTrue(fake.unpaired.contains(key.publicJwk.thumbprint))
        // A second unpair (device already revoked) is not an error.
        try await c.unpairSelf()
    }

    func testPeopleRoutesNeedThePeopleScope() async throws {
        fake.registerDevice(key.publicJwk)
        let c = try client()
        do {
            _ = try await c.listPeople()
            XCTFail("expected scope_missing")
        } catch let e as ApiError {
            XCTAssertEqual(e.code, ErrorCode.scopeMissing)
        }
        fake.scopes = ["upload", "sync", "people"]
        fake.expireAllTokens()
        let page = try await c.listPeople(query: "Мар")
        XCTAssertEqual(page.items.first?.name, "Мария")
        let link = PeopleLinking.albumLink(AlbumRef(id: "B84E/L0/040", title: "Маша"), deviceId: 3)
        let detail = try await c.addPersonLink(personId: 5, link: link)
        XCTAssertEqual(detail.links, [link])
        XCTAssertEqual(fake.personLinks[5]?.first?["source"] as? String, "album")
    }

    func testBackgroundPatchRequestHasEveryHeaderFixed() throws {
        let o = try ServerOrigin.parse("https://photos.example.org")
        let r = GalleryClient.backgroundPatchRequest(origin: o, id: 901, token: "tok", offset: 1_048_576, length: 2_431_536)
        XCTAssertEqual(r.method, "PATCH")
        XCTAssertEqual(r.url.absoluteString, "https://photos.example.org/api/v1/uploads/901")
        XCTAssertEqual(r.header("upload-token"), "tok")
        XCTAssertEqual(r.header("Upload-Offset"), "1048576")
        XCTAssertEqual(r.header("Content-Type"), "application/offset+octet-stream")
        XCTAssertEqual(r.header("Content-Length"), "2431536")
        XCTAssertNil(r.header("Authorization"))
        let ur = r.urlRequest(includeBody: false)
        XCTAssertEqual(ur.httpMethod, "PATCH")
        XCTAssertEqual(ur.value(forHTTPHeaderField: "Upload-Token"), "tok")
        let f = GalleryClient.finishRequest(origin: o, id: 901, token: "tok")
        XCTAssertEqual(f.url.path, "/api/v1/uploads/901/finish")
        XCTAssertGreaterThanOrEqual(f.timeout, 120)
    }
}

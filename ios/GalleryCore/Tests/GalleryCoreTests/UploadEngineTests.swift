import Foundation
import XCTest
@testable import GalleryCore

/// Calls `before` for every request, then forwards to the fake (with dropped-connection mapping).
struct HookTransport: HTTPTransport {
    let fake: FakeGalleryServer
    let before: @Sendable (HTTPRequest) -> Void
    func send(_ request: HTTPRequest) async throws -> HTTPResponse {
        before(request)
        return try await DroppingTransport(inner: fake).send(request)
    }
}

final class UploadEngineTests: XCTestCase {
    var h: Harness!

    override func setUpWithError() throws { h = try Harness() }

    private func run(_ e: UploadEngine, mode: RunMode = .foreground, until: @escaping @Sendable () -> Bool = { true })
        async throws -> RunSummary {
        try await e.run(mode: mode, allowNetworkDownload: true, shouldContinue: until)
    }

    func testNewFileIsHashedCheckedCreatedSentInChunksAndFinished() async throws {
        let data = try h.addAsset("A1", albums: ["Дача", "Camera"], favorite: true)[.original]!
        let s = try await run(h.engine())
        XCTAssertEqual(s.outcome, .completed)
        XCTAssertEqual(s.uploaded, 1)
        let r = try h.res("A1")
        XCTAssertEqual(r.state, .done)
        XCTAssertEqual(r.sha256, Hashing.sha256Hex(data))
        XCTAssertEqual(r.size, 3500)
        XCTAssertNil(r.uploadToken)
        XCTAssertNil(r.stagedFile)
        XCTAssertEqual(h.serverBytes(data), data)
        XCTAssertEqual(h.fake.count("PATCH"), 4) // 1000+1000+1000+500
        XCTAssertEqual(h.fake.count("POST /api/v1/uploads/901/finish"), 1)
        XCTAssertTrue(h.fake.proofFailures.isEmpty)
        XCTAssertEqual(h.fake.nonceRejections, 1)
        XCTAssertEqual(h.staging.totalBytes(), 0, "staged copy removed after the upload")
        // client_meta as sent
        let meta = try XCTUnwrap(h.fake.links.first)
        XCTAssertEqual(meta["local_id"] as? String, "A1")
        XCTAssertEqual(meta["platform"] as? String, "ios")
        XCTAssertEqual(meta["resource_role"] as? String, "original")
        XCTAssertEqual(meta["albums"] as? [String], ["Дача", "Camera"])
        XCTAssertEqual(meta["original_file_name"] as? String, "IMG_A1.JPG")
        XCTAssertEqual(meta["time_zone"] as? String, "Europe/Moscow")
        XCTAssertEqual(meta["utc_offset_min"] as? Int, 180)
        XCTAssertEqual(meta["taken_at"] as? String, "2024-05-17T09:30:00Z")
        XCTAssertEqual(meta["favorite"] as? Bool, true)
        XCTAssertNil(meta["hidden"], "only positive claims are sent")
        // The asset is linked with what client_meta carried.
        let a = try XCTUnwrap(try h.store.asset("A1"))
        XCTAssertTrue(a.linked)
        XCTAssertEqual(a.syncedAlbums, ["Дача", "Camera"])
        XCTAssertEqual(a.syncedFavorite, true)
        XCTAssertFalse(a.needsDelta)
        XCTAssertEqual(try h.store.history(limit: 10).first?.kind, .uploaded)
    }

    func testAllResourcesOfAnAssetShareTheLocalIdOriginalFirst() async throws {
        try h.addAsset("L1", sizes: [.liveMovie: 1200, .original: 900, .edited: 950])
        _ = try await run(h.engine())
        let roles = h.fake.links.map { $0["resource_role"] as? String }
        XCTAssertEqual(roles, ["original", "live_movie", "edited"])
        XCTAssertTrue(h.fake.links.allSatisfy { $0["local_id"] as? String == "L1" })
        for role in [ResourceRole.original, .liveMovie, .edited] { XCTAssertEqual(try h.res("L1", role).state, .done) }
    }

    func testDroppedConnectionMidPatchResumesFromTheHeadOffset() async throws {
        let data = try h.addAsset("A2", sizes: [.original: 3000])[.original]!
        let fake = h.fake
        final class Once: @unchecked Sendable { var armed = true }
        let once = Once()
        h.client = GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: h.key,
                                 transport: HookTransport(fake: fake, before: { r in
            if r.method == "PATCH" && r.header("Upload-Offset") == "1000" && once.armed {
                once.armed = false
                fake.dropNextPatchAfter = 300
            }
        }))
        let s = try await run(h.engine())
        XCTAssertEqual(s.uploaded, 1)
        XCTAssertEqual(try h.res("A2").state, .done)
        XCTAssertEqual(h.serverBytes(data), data)
        XCTAssertEqual(h.fake.count("HEAD"), 1)
        // offsets: 0, 1000 (dropped at 1300), HEAD → 1300, 2300 → done
        XCTAssertEqual(h.fake.count("PATCH"), 4)
    }

    func testStoppedRunKeepsTheOffsetAndALaterRunResumesWithTheStoredToken() async throws {
        let data = try h.addAsset("A3", sizes: [.original: 5000])[.original]!
        let fake = h.fake
        let first = try await run(h.engine(), until: { fake.count("PATCH") < 2 })
        XCTAssertEqual(first.outcome, .stopped)
        var mid = try h.res("A3")
        XCTAssertEqual(mid.state, .uploading)
        XCTAssertTrue((1...4999).contains(mid.uploadOffset ?? 0))
        let token = try XCTUnwrap(mid.uploadToken)

        // "Process restart": offset unknown, token kept → HEAD, no new POST /uploads.
        mid.uploadOffset = nil
        try h.store.upsertResource(mid)
        let creates = h.fake.requests.filter { $0 == "POST /api/v1/uploads" }.count
        let second = try await run(h.engine())
        XCTAssertEqual(second.uploaded, 1)
        XCTAssertEqual(h.fake.requests.filter { $0 == "POST /api/v1/uploads" }.count, creates)
        XCTAssertEqual(h.fake.uploads.values.first?.token, token)
        XCTAssertEqual(h.serverBytes(data), data)
    }

    func testResumeWithAStaleTokenReissuesInsteadOfBackingOffForever() async throws {
        let data = try h.addAsset("A30", sizes: [.original: 2500])[.original]!
        let fake = h.fake
        _ = try await run(h.engine(), until: { fake.count("PATCH") < 1 })
        var mid = try h.res("A30")
        XCTAssertEqual(mid.state, .uploading)
        mid.uploadOffset = nil
        mid.uploadToken = "stale" // HEAD → 401
        try h.store.upsertResource(mid)
        let s = try await run(h.engine())
        XCTAssertEqual(s.uploaded, 1)
        XCTAssertEqual(try h.res("A30").state, .done)
        XCTAssertGreaterThanOrEqual(h.fake.count("HEAD"), 1)
        XCTAssertEqual(h.serverBytes(data), data)
    }

    func testPartialUploadWithoutAKeptTokenIsReissuedByPostUploads() async throws {
        let data = try h.addAsset("A4", sizes: [.original: 2500])[.original]!
        let fake = h.fake
        _ = try await run(h.engine(), until: { fake.count("PATCH") < 1 })
        var row = try h.res("A4")
        row.state = .hashed
        row.clearUpload()
        try h.store.upsertResource(row)
        let s = try await run(h.engine())
        XCTAssertEqual(s.uploaded, 1)
        XCTAssertEqual(h.fake.uploads.count, 1, "same upload id resumed")
        XCTAssertEqual(h.serverBytes(data), data)
    }

    func testKnownContentIsLinkedWithoutTransferringBytes() async throws {
        let data = try h.addAsset("A5", sizes: [.original: 1200])[.original]!
        h.fake.library[Hashing.sha256Hex(data)] = 1201
        let s = try await run(h.engine())
        XCTAssertEqual(s.linkedKnown, 1)
        let r = try h.res("A5")
        XCTAssertEqual(r.state, .done)
        // Someone else's item: /uploads/check names no media id and POST /uploads answers an
        // opaque negative per-link handle, stored as it came (§6.1, §6.2).
        XCTAssertEqual(r.mediaId, h.fake.linkHandle("A5"))
        XCTAssertLessThan(r.mediaId ?? 0, 0)
        let a = try XCTUnwrap(try h.store.asset("A5"))
        XCTAssertEqual(a.mediaId, h.fake.linkHandle("A5"))
        XCTAssertTrue(a.linked)
        // Follow-up 4: the server applied this request's client_meta while linking.
        XCTAssertEqual(a.syncedAlbums, ["Camera"])
        XCTAssertFalse(a.needsDelta)
        XCTAssertEqual(h.fake.count("PATCH"), 0)
        XCTAssertEqual(h.fake.links.first?["local_id"] as? String, "A5")
        XCTAssertEqual(try h.store.history(limit: 1).first?.kind, .linked)
    }

    func testAnEditedRenditionIdenticalToTheUploadedOneIsNotSentAgain() async throws {
        let bytes = try h.addAsset("E1", sizes: [.original: 800, .edited: 900])
        _ = try await run(h.engine())
        var edited = try h.res("E1", .edited)
        XCTAssertEqual(edited.state, .done)
        // Re-export requested by a modification-date change, same bytes.
        edited.priorSha256 = edited.sha256
        edited.state = .discovered
        edited.sha256 = nil
        try h.store.upsertResource(edited)
        let before = h.fake.links.count
        _ = try await run(h.engine())
        XCTAssertEqual(h.fake.links.count, before)
        XCTAssertEqual(try h.res("E1", .edited).state, .done)
        // Changed bytes go out as a new edited upload.
        h.exporter.set(ResourceKey(localId: "E1", role: .edited), Bytes.make(901, seed: 99))
        var e2 = try h.res("E1", .edited)
        e2.priorSha256 = e2.sha256
        e2.state = .discovered
        try h.store.upsertResource(e2)
        _ = try await run(h.engine())
        XCTAssertEqual(h.fake.links.last?["resource_role"] as? String, "edited")
        XCTAssertNotNil(bytes[.edited])
    }

    func testIgnoredContentIsNeverUploaded() async throws {
        let data = try h.addAsset("A6", sizes: [.original: 900])[.original]!
        h.fake.ignored.insert(Hashing.sha256Hex(data))
        let s = try await run(h.engine())
        XCTAssertEqual(s.ignored, 1)
        XCTAssertEqual(try h.res("A6").state, .ignored)
        XCTAssertEqual(h.fake.requests.filter { $0 == "POST /api/v1/uploads" }.count, 0)
    }

    func testOffsetMismatchInvalidatedTokenAndDroppedFinishAreRecovered() async throws {
        let data = try h.addAsset("A7", sizes: [.original: 2200])[.original]!
        h.fake.offsetMismatchOnce = true
        h.fake.dropNextFinish = true
        let fake = h.fake
        final class Once: @unchecked Sendable { var armed = true }
        let once = Once()
        h.client = GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: h.key,
                                 transport: HookTransport(fake: fake, before: { r in
            if r.method == "PATCH" && r.header("Upload-Offset") == "1000" && once.armed {
                once.armed = false
                fake.invalidateUploadTokensBeforeNextPatch = true
            }
        }))
        let s = try await run(h.engine())
        XCTAssertEqual(s.uploaded, 1)
        XCTAssertEqual(try h.res("A7").state, .done)
        XCTAssertEqual(h.serverBytes(data), data)
        XCTAssertEqual(h.fake.count("POST /api/v1/uploads/901/finish"), 2, "repeated after the drop")
        XCTAssertEqual(h.fake.requests.filter { $0 == "POST /api/v1/uploads" }.count, 2, "re-issued token")
    }

    func testChangedContentOnReExportIsRehashedAndUploaded() async throws {
        try h.addAsset("A8", sizes: [.original: 1500])
        let fake = h.fake
        _ = try await run(h.engine(), until: { fake.count("PATCH") < 1 })
        var mid = try h.res("A8")
        XCTAssertEqual(mid.state, .uploading)
        // The staged copy was purged and the library now returns other bytes.
        if let f = mid.stagedFile { h.staging.remove(f) }
        mid.uploadOffset = 0
        try h.store.upsertResource(mid)
        let changed = Bytes.make(1500, seed: 4242)
        h.exporter.set(ResourceKey(localId: "A8", role: .original), changed)
        let s = try await run(h.engine())
        let r = try h.res("A8")
        XCTAssertEqual(r.state, .done)
        XCTAssertEqual(r.sha256, Hashing.sha256Hex(changed))
        XCTAssertEqual(r.hashMismatches, 1)
        XCTAssertNotNil(h.fake.library[Hashing.sha256Hex(changed)])
        XCTAssertEqual(s.uploaded, 1)
    }

    func testServerHashMismatchRehashes() async throws {
        let data = try h.addAsset("A9", sizes: [.original: 1500])[.original]!
        let fake = h.fake
        _ = try await run(h.engine(), until: { fake.count("PATCH") < 1 })
        let mid = try h.res("A9")
        // Corrupt the staged copy in place (same size): the server's hash check fails.
        let url = h.staging.url(try XCTUnwrap(mid.stagedFile))
        try Bytes.make(1500, seed: 7).write(to: url)
        let s = try await run(h.engine())
        XCTAssertEqual(try h.res("A9").state, .done)
        XCTAssertEqual(try h.res("A9").hashMismatches, 1)
        XCTAssertEqual(h.fake.library[Hashing.sha256Hex(data)] != nil, true)
        XCTAssertEqual(s.uploaded, 1)
    }

    func testServerStorageFullAndRateLimitsStopTheWholeRun() async throws {
        try h.addAsset("B1", sizes: [.original: 100])
        try h.addAsset("B2", sizes: [.original: 100])
        h.fake.failNextCreate = (507, "insufficient_storage")
        let s1 = try await run(h.engine())
        guard case .retryLater = s1.outcome else { return XCTFail("\(s1.outcome)") }
        XCTAssertEqual(h.fake.requests.filter { $0 == "POST /api/v1/uploads" }.count, 1)

        h.fake.failNextCreate = (429, "rate_limited")
        h.fake.retryAfterSeconds = 7
        let s2 = try await run(h.engine())
        XCTAssertEqual(s2.outcome, .retryLater(seconds: 7, reason: "rate limited"))
    }

    func testPermanentErrorsFailOnlyThatItem() async throws {
        try h.addAsset("C1", sizes: [.original: 100])
        try h.addAsset("C2", sizes: [.original: 100])
        h.fake.failNextCreate = (413, "upload_size_exceeded")
        let s = try await run(h.engine())
        XCTAssertEqual(s.outcome, .completed)
        let failed = try [h.res("C1"), h.res("C2")].filter { $0.state == .failed }
        XCTAssertEqual(failed.count, 1)
        XCTAssertTrue(failed[0].lastError?.contains("upload_size_exceeded") == true)
        XCTAssertEqual(try [h.res("C1"), h.res("C2")].filter { $0.state == .done }.count, 1)
        XCTAssertEqual(try h.store.history(limit: 10).filter { $0.kind == .failed }.count, 1)
    }

    func testAVanishedOrICloudOnlyResourceBacksOffWithoutStoppingTheRun() async throws {
        try h.addAsset("D1", sizes: [.original: 100])
        try h.addAsset("D2", sizes: [.original: 100])
        try h.addAsset("D3", sizes: [.original: 100])
        h.exporter.set(ResourceKey(localId: "D1", role: .original), nil)
        h.exporter.needsNetwork.insert("D3#original")
        let e = h.engine()
        let s = try await e.run(mode: .foreground, allowNetworkDownload: false, shouldContinue: { true })
        XCTAssertEqual(s.outcome, .completed)
        let gone = try h.res("D1")
        XCTAssertEqual(gone.state, .discovered)
        XCTAssertEqual(gone.attempts, 1)
        XCTAssertGreaterThan(gone.nextAttemptAt, h.clock.now)
        XCTAssertEqual(try h.res("D2").state, .done)
        XCTAssertTrue(try h.res("D3").lastError?.contains("iCloud") == true)
    }

    func testNonceRotationMidRunIsAbsorbed() async throws {
        try h.addAsset("F1", sizes: [.original: 100])
        try h.addAsset("F2", sizes: [.original: 100])
        let fake = h.fake, store = h.store
        final class Once: @unchecked Sendable { var done = false }
        let once = Once()
        _ = try await run(h.engine(), until: {
            if !once.done, (try? store.resource(ResourceKey(localId: "F1", role: .original)))??.state == .done {
                once.done = true
                fake.rotateNonce()
            }
            return true
        })
        XCTAssertEqual(try h.res("F2").state, .done)
        XCTAssertGreaterThanOrEqual(h.fake.nonceRejections, 2)
        XCTAssertTrue(h.fake.proofFailures.isEmpty)
    }

    func testRevokedDevicePropagatesOutOfTheRun() async throws {
        try h.addAsset("G1", sizes: [.original: 100])
        h.fake.revoked.insert(h.key.publicJwk.thumbprint)
        do {
            _ = try await run(h.engine())
            XCTFail("expected device_revoked")
        } catch let e as ApiError {
            XCTAssertTrue(e.isDeviceRevoked)
        }
    }

    func testPrepareOnlyStopsAtUploadingWithTheTokenKept() async throws {
        try h.addAsset("P1", sizes: [.original: 4000])
        let s = try await run(h.engine(), mode: .prepareOnly)
        XCTAssertEqual(s.outcome, .completed)
        let r = try h.res("P1")
        XCTAssertEqual(r.state, .uploading)
        XCTAssertNotNil(r.uploadToken)
        XCTAssertEqual(r.uploadOffset, 0)
        XCTAssertNotNil(r.stagedFile)
        XCTAssertEqual(h.fake.count("PATCH"), 0)
    }

    func testStagingCapLimitsExportsAhead() async throws {
        for i in 0..<5 { try h.addAsset("S\(i)", sizes: [.original: 1000]) }
        let s = try await run(h.engine(staged: 2500), mode: .prepareOnly)
        XCTAssertEqual(s.outcome, .completed)
        let uploading = try (0..<5).map { try h.res("S\($0)") }.filter { $0.state == .uploading }.count
        XCTAssertEqual(uploading, 3, "exports stop once the staged bytes reach the cap")
    }

    func testResourcesOfAReKeyedAssetWaitForTheDelta() async throws {
        try h.addAsset("R1", sizes: [.original: 100])
        var a = try XCTUnwrap(try h.store.asset("R1"))
        a.replacesLocalId = "OLD"
        try h.store.upsertAsset(a)
        _ = try await run(h.engine())
        XCTAssertEqual(try h.res("R1").state, .ready)
        XCTAssertEqual(h.fake.requests.filter { $0 == "POST /api/v1/uploads" }.count, 0)
    }

    func testVideosAreSkippedWhileNotAdmitted() async throws {
        try h.addAsset("PH", sizes: [.original: 300])
        try h.addAsset("VI", sizes: [.original: 300])
        var v = try XCTUnwrap(try h.store.asset("VI"))
        v.mediaKind = .video
        try h.store.upsertAsset(v)
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, admitVideo: { false },
                                         shouldContinue: { true })
        XCTAssertEqual(s.outcome, .completed)
        XCTAssertEqual(try h.res("PH").state, .done)
        XCTAssertEqual(try h.res("VI").state, .discovered, "skipped, not failed")
        XCTAssertEqual(try h.res("VI").attempts, 0)
        _ = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(try h.res("VI").state, .done)
    }

    func testResourcesClaimedElsewhereAreLeftAloneAndOwnClaimsAreReleased() async throws {
        try h.addAsset("K1", sizes: [.original: 300])
        try h.addAsset("K2", sizes: [.original: 300])
        _ = try h.store.claim(ResourceKey(localId: "K2", role: .original),
                              owner: TransferOwner(kind: .extensionJob, id: "K2#original", since: h.clock.now))
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.uploaded, 1)
        XCTAssertEqual(try h.res("K1").state, .done)
        XCTAssertEqual(try h.res("K2").state, .discovered, "owned by the extension: untouched")
        XCTAssertTrue(try h.store.ownedResources(kind: .foreground).isEmpty, "the run released its claims")
        // Stopped mid-run: claims are released too.
        try h.addAsset("K3", sizes: [.original: 5000])
        let fake = h.fake
        _ = try await h.engine().run(mode: .foreground, allowNetworkDownload: true,
                                     shouldContinue: { fake.count("PATCH") < 3 })
        XCTAssertEqual(try h.res("K3").state, .uploading)
        XCTAssertNil(try h.res("K3").owner)
    }

    func testTokenReissueKeepsTheRunsClaim() async throws {
        try h.addAsset("T1", sizes: [.original: 2200])
        let fake = h.fake, store = h.store
        final class Seen: @unchecked Sendable { var unownedUploading = false }
        let seen = Seen()
        h.client = GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: h.key,
                                 transport: HookTransport(fake: fake, before: { r in
            if r.method == "PATCH" && r.header("Upload-Offset") == "1000" && fake.count("POST /api/v1/uploads") == 1 {
                fake.invalidateUploadTokensBeforeNextPatch = true
            }
            if let rec = (try? store.resource(ResourceKey(localId: "T1", role: .original))) ?? nil,
               rec.state == .uploading, rec.owner == nil {
                seen.unownedUploading = true
            }
        }))
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.uploaded, 1)
        XCTAssertFalse(seen.unownedUploading, "never visible as an unowned upload while the run sends it")
    }

    /// Below-threshold note 1: a stalled run whose lease expired must not overwrite the new
    /// claimant. Interleaving: while the run PATCHes, another process reclaims the expired
    /// lease and takes the resource (offset re-learned as 1000 by its HEAD).
    func testARunThatLostItsClaimNeverOverwritesTheNewClaimant() async throws {
        try h.addAsset("LC", sizes: [.original: 3000])
        let fake = h.fake, store = h.store
        let key = ResourceKey(localId: "LC", role: .original)
        let other = TransferOwner(kind: .extensionJob, id: "job-other", since: Date())
        final class Once: @unchecked Sendable { var done = false }
        let once = Once()
        h.client = GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: h.key,
                                 transport: HookTransport(fake: fake, before: { r in
            guard r.method == "PATCH", r.header("Upload-Offset") == "1000", !once.done,
                  var rec = (try? store.resource(key)) ?? nil else { return }
            once.done = true
            rec.owner = other
            rec.uploadOffset = 0
            rec.lastError = "taken over"
            try? store.upsertResource(rec)
        }))
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.uploaded, 0)
        let r = try h.res("LC")
        XCTAssertTrue(other.sameClaim(r.owner), "the new claimant keeps the resource")
        XCTAssertEqual(r.uploadOffset, 0, "the stalled run did not write its offset")
        XCTAssertEqual(r.lastError, "taken over")
    }

    /// Codex follow-up v2: an export that outlives its claim never replaces the staged copy
    /// the new claimant committed (per-export generation names).
    func testAStaleExporterNeverReplacesTheCommittedStagedFile() async throws {
        let data = try h.addAsset("SX", sizes: [.original: 400])[.original]!
        let store = h.store, staging = h.staging
        let key = ResourceKey(localId: "SX", role: .original)
        let theirs = "theirs-committed.jpg"
        try Data("their bytes".utf8).write(to: staging.url(theirs))
        h.exporter.onExport = { _ in
            // While we export, our lease expires and another process commits its own export.
            guard var r = (try? store.resource(key)) ?? nil else { return }
            r.owner = TransferOwner(kind: .extensionJob, id: "job-new", since: Date())
            r.state = .hashed
            r.stagedFile = theirs
            r.sha256 = Hashing.sha256Hex(Data("their bytes".utf8))
            try? store.upsertResource(r)
        }
        _ = try await h.engine().run(mode: .prepareOnly, allowNetworkDownload: true, shouldContinue: { true })
        let r = try h.res("SX")
        XCTAssertEqual(r.stagedFile, theirs)
        XCTAssertEqual(try Data(contentsOf: staging.url(theirs)), Data("their bytes".utf8), "their file is untouched")
        let leftovers = try FileManager.default.contentsOfDirectory(atPath: staging.directory.path).filter { $0 != theirs }
        XCTAssertTrue(leftovers.isEmpty, "our unreferenced export was removed: \(leftovers)")
        _ = data
    }

    /// Below-threshold note 2: a row moved (re-keyed) away while the run works on it is not
    /// re-created under the old key.
    func testARunNeverResurrectsAMovedRow() async throws {
        try h.addAsset("MV", sizes: [.original: 3000])
        let fake = h.fake, store = h.store
        final class Once: @unchecked Sendable { var done = false }
        let once = Once()
        h.client = GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: h.key,
                                 transport: HookTransport(fake: fake, before: { r in
            guard r.method == "PATCH", !once.done else { return }
            once.done = true
            try? store.deleteAsset("MV") // what a completed move leaves behind for the old id
        }))
        _ = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertNil(try h.store.resource(ResourceKey(localId: "MV", role: .original)), "no orphan row")
        XCTAssertNil(try h.store.asset("MV"))
    }

    func testNegativeOffsetsFromTheServerAreRejected() async throws {
        let canned = CannedTransport([HTTPResponse(status: 200, headers: ["Upload-Offset": "-5"]),
                                      HTTPResponse(status: 204, headers: ["Upload-Offset": "-1"])])
        let c = GalleryClient(origin: try ServerOrigin.parse("https://h.example"), key: h.key, transport: canned)
        do { _ = try await c.uploadOffset(id: 1, token: "t"); XCTFail() } catch is ProtocolViolation {}
        do { _ = try await c.appendUpload(id: 1, token: "t", offset: 0, chunk: Data([1])); XCTFail() } catch is ProtocolViolation {}
        XCTAssertNil(ApiError.from(HTTPResponse(status: 409, headers: ["Upload-Offset": "-3"]), uploadRoute: true).serverOffset)
        XCTAssertThrowsError(try FileSlicer.read(URL(fileURLWithPath: "/dev/null"), offset: -1, length: 1))
    }

    func testBackoffGrowsExponentiallyAndIsCapped() {
        XCTAssertEqual(UploadEngine.backoff(attempt: 1, jitter: 0), 60)
        XCTAssertEqual(UploadEngine.backoff(attempt: 3, jitter: 0), 240)
        XCTAssertEqual(UploadEngine.backoff(attempt: 1, jitter: 1), 72)
        XCTAssertEqual(UploadEngine.backoff(attempt: 1, jitter: -1), 48)
        XCTAssertLessThanOrEqual(UploadEngine.backoff(attempt: 30, jitter: 1), 6 * 3600 * 1.2)
    }
}

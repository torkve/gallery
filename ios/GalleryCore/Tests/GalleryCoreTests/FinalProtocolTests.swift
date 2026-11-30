import Foundation
import XCTest
@testable import GalleryCore

/// The amended wire protocol (PROTOCOL.md §6–7, final revision) against the fake server:
/// per-item `/sync/assets` outcomes, the cursor rule, opaque link handles, `DELETE
/// /uploads/{id}`, `DELETE /devices/self`, the `people` scope and global request limits.
final class FinalProtocolTests: XCTestCase {
    var h: Harness!

    override func setUpWithError() throws { h = try Harness() }

    private func deltaSync() -> DeltaSync {
        let c = h.clock
        return DeltaSync(api: h.client, store: h.store, now: { c.now }, jitter: { 0 })
    }

    /// Uploads `ids` through the engine (this device creates the items) and returns them linked.
    private func uploaded(_ ids: [String]) async throws {
        for id in ids { try h.addAsset(id, sizes: [.original: 300]) }
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.uploaded, ids.count)
        for id in ids { XCTAssertEqual(try h.store.asset(id)?.linked, true) }
    }

    /// Links `id` to content someone else uploaded (`known` → opaque handle).
    private func linkedOnly(_ id: String) async throws {
        let data = try h.addAsset(id, sizes: [.original: 400])[.original]!
        h.fake.library[Hashing.sha256Hex(data)] = 4242
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.linkedKnown, 1)
    }

    private func update(_ id: String, _ change: (inout AssetRecord) -> Void) throws {
        var a = try XCTUnwrap(try h.store.asset(id))
        change(&a)
        try h.store.upsertAsset(a)
    }

    private func sentIds(_ call: Int) -> [String] {
        ((h.fake.syncCalls[call]["assets"] as? [[String: Any]]) ?? []).compactMap { $0["local_id"] as? String }
    }

    // MARK: item 1 — per-item outcomes

    /// Regression: a deletion rejected for the server's per-call cap must stay pending and be
    /// sent again — never acknowledged, dropped locally and forgotten (the old client decoded
    /// the unknown outcome as `unchanged`).
    func testADeletionRejectedForTheCapStaysPendingAndIsSentAgain() async throws {
        try await uploaded(["D1", "D2"])
        for id in ["D1", "D2"] { try update(id) { $0.deletedLocally = true } }
        h.fake.syncRules["propagate_deletions"] = true
        h.fake.syncRules["max_deletions_per_call"] = 1 // lower than the client believes
        let rules = SyncRules(propagateDeletions: true, maxDeletionsPerCall: 2)
        let s1 = try await deltaSync().run(rules: rules, userAllowsDeletions: true, cursor: "ptok:9")
        XCTAssertEqual(s1.deletionsSent, 2)
        XCTAssertEqual(s1.capRejected, 1)
        XCTAssertNil(try h.store.asset("D1"), "applied: trashed on the server, forgotten here")
        XCTAssertEqual(try h.store.asset("D2")?.deletedLocally, true, "rejected: still pending")
        XCTAssertNil(h.fake.storedCursor, "a call with a rejected item stores no cursor")
        XCTAssertNil(try h.store.codable(String.self, forKey: StoreKey.serverCursor), "the response's cursor is recorded")

        let s2 = try await deltaSync().run(rules: rules, userAllowsDeletions: true, cursor: "ptok:9")
        XCTAssertEqual(sentIds(1), ["D2"])
        XCTAssertEqual(s2.applied, 1)
        XCTAssertNil(try h.store.asset("D2"))
        XCTAssertEqual(h.fake.storedCursor, "ptok:9")
        XCTAssertEqual(try h.store.codable(String.self, forKey: StoreKey.serverCursor), "ptok:9")
        XCTAssertEqual(h.fake.trashed.count, 2)
    }

    /// An outcome this client does not know keeps the item pending (PROTOCOL.md §7.2).
    func testAnUnknownOutcomeKeepsTheItemPending() async throws {
        try await uploaded(["U1"])
        try update("U1") { $0.favorite = true }
        h.fake.outcomeOverrides["U1"] = ["outcome": "superseded"]
        let s1 = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(s1.keptPending, 1)
        XCTAssertEqual(try h.store.asset("U1")?.needsDelta, true)
        XCTAssertNotEqual(try h.store.asset("U1")?.syncedFavorite, true, "not acknowledged")
        h.fake.outcomeOverrides = [:]
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(sentIds(1), ["U1"])
        XCTAssertEqual(try h.store.asset("U1")?.needsDelta, false)
    }

    /// `not_owner`: the link's fields were applied, the creator-only ones never will be — the
    /// item is acknowledged, not resent, and the refusal does not hold back the cursor.
    func testNotOwnerIsAcknowledgedAndNotResent() async throws {
        try await linkedOnly("K1")
        try update("K1") { $0.favorite = true; $0.hidden = true; $0.albums = ["Дача"]; $0.albumIds = ["alb-1"] }
        let s1 = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: "ptok:3")
        XCTAssertEqual(s1.notOwner, 1)
        let sent = try XCTUnwrap((h.fake.syncCalls.first?["assets"] as? [[String: Any]])?.first)
        XCTAssertEqual(sent["album_ids"] as? [String], ["alb-1"], "album_ids parallel to albums")
        let a = try XCTUnwrap(try h.store.asset("K1"))
        XCTAssertFalse(a.needsDelta)
        XCTAssertEqual(a.syncedHidden, true)
        XCTAssertEqual(a.syncedAlbumIds, ["alb-1"])
        XCTAssertEqual(h.fake.storedCursor, "ptok:3", "not_owner does not count as a rejection")
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: "ptok:3")
        XCTAssertEqual(h.fake.syncCalls.count, 1, "nothing resent, cursor already stored")
    }

    /// `invalid`: a per-item error in the history, retried only after a backoff.
    func testInvalidIsSurfacedAndBackedOff() async throws {
        try await uploaded(["I1", "I2"])
        try update("I1") { $0.favorite = true }
        try update("I2") { $0.favorite = true }
        h.fake.outcomeOverrides["I1"] = ["outcome": "rejected", "reason": "invalid"]
        let s1 = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: "ptok:5")
        XCTAssertEqual(s1.refused, 1)
        XCTAssertNil(h.fake.storedCursor)
        let err = try XCTUnwrap(try h.store.history(limit: 20).first { $0.kind == .error })
        XCTAssertEqual(err.localId, "I1")
        XCTAssertTrue(err.message.contains("invalid"))
        let a = try XCTUnwrap(try h.store.asset("I1"))
        XCTAssertTrue(a.needsDelta)
        XCTAssertGreaterThan(a.deltaRetryAt ?? .distantPast, h.clock.now)
        XCTAssertEqual(try h.store.asset("I2")?.needsDelta, false)
        // Not in a tight loop: the next run within the backoff sends nothing (and no cursor).
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: "ptok:5")
        XCTAssertEqual(h.fake.syncCalls.count, 1)
        h.clock.advance(3600)
        h.fake.outcomeOverrides = [:]
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: "ptok:5")
        XCTAssertEqual(sentIds(1), ["I1"])
        XCTAssertEqual(try h.store.asset("I1")?.needsDelta, false)
        XCTAssertNil(try h.store.asset("I1")?.deltaRetryAt)
        XCTAssertEqual(h.fake.storedCursor, "ptok:5")
    }

    /// `rekey_conflict`: both ids are linked to different media. Surfaced, the re-key is
    /// dropped (it can never succeed, and the asset's uploads must not wait for it forever).
    func testRekeyConflictIsSurfacedAndTheReKeyDropped() async throws {
        try await uploaded(["OLD", "NEW"])
        try update("NEW") { $0.replacesLocalId = "OLD" }
        let s = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(s.refused, 1)
        XCTAssertNil(try h.store.asset("NEW")?.replacesLocalId)
        XCTAssertTrue(try h.store.history(limit: 20).contains { $0.kind == .error && $0.message.contains("rekey_conflict") })
    }

    /// `replaces_local_id` moves the server link; the next delta of the new id applies.
    func testReplacesLocalIdReKeysTheServerLink() async throws {
        try await uploaded(["R-OLD"])
        let a = try XCTUnwrap(try h.store.asset("R-OLD"))
        XCTAssertTrue(try h.store.rekey("R-OLD", to: "R-NEW", now: h.clock.now))
        XCTAssertEqual(try h.store.asset("R-NEW")?.replacesLocalId, "R-OLD")
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: nil)
        let sent = try XCTUnwrap((h.fake.syncCalls.first?["assets"] as? [[String: Any]])?.first)
        XCTAssertEqual(sent["replaces_local_id"] as? String, "R-OLD")
        XCTAssertNil(try h.store.asset("R-NEW")?.replacesLocalId)
        XCTAssertEqual(h.fake.linkMedia["R-NEW"], a.mediaId)
        XCTAssertNil(h.fake.linkMedia["R-OLD"])
    }

    // MARK: item 2 — opaque link handles

    func testOpaqueHandlesAreStoredAndNeverUsed() async throws {
        try await linkedOnly("H1")
        let r = try h.res("H1")
        XCTAssertEqual(r.mediaId, h.fake.linkHandle("H1"))
        XCTAssertLessThan(r.mediaId ?? 0, 0)
        // A later delta of the linked item works without any media id (the results carry none).
        try update("H1") { $0.favorite = true }
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(try h.store.asset("H1")?.needsDelta, false)
        XCTAssertEqual(try h.store.asset("H1")?.mediaId, h.fake.linkHandle("H1"), "kept as it came")
        // Nothing was ever addressed by that handle.
        XCTAssertFalse(h.fake.requests.contains { $0.contains("\(h.fake.linkHandle("H1"))") })
    }

    func testAFinishedDuplicateOfSomeoneElsesItemYieldsTheHandle() async throws {
        let data = try h.addAsset("DU", sizes: [.original: 600])[.original]!
        let fake = h.fake
        // The content lands in the library (someone else's upload) while this device sends it.
        h.client = GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: h.key,
                                 transport: HookTransport(fake: fake, before: { r in
            if r.method == "POST" && r.url.path.hasSuffix("/finish") { fake.library[Hashing.sha256Hex(data)] = 777 }
        }), now: { [clock = h.clock] in clock.now })
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.uploaded, 1)
        XCTAssertEqual(try h.res("DU").mediaId, fake.linkHandle("DU"))
        XCTAssertEqual(try h.store.asset("DU")?.linked, true)
    }

    // MARK: item 3 — cursor

    func testTheServerCursorRecordedIsTheOneTheResponseReports() async throws {
        h.fake.storedCursor = "ptok:server"
        // Nothing to send: a cursor-only call; the response's stored cursor is recorded.
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: "ptok:mine")
        XCTAssertEqual(try h.store.codable(String.self, forKey: StoreKey.serverCursor), "ptok:mine")
        // Absent cursor keeps the stored one.
        try await uploaded(["C1"])
        try update("C1") { $0.favorite = true }
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: nil)
        XCTAssertNil(h.fake.syncCalls.last?["cursor"])
        XCTAssertEqual(h.fake.storedCursor, "ptok:mine")
        XCTAssertEqual(try h.store.codable(String.self, forKey: StoreKey.serverCursor), "ptok:mine")
    }

    // MARK: item 4 — DELETE /uploads/{id}, DELETE /devices/self, 429/503

    func testUploadsGivenUpAreDiscardedOnTheServer() async throws {
        try h.addAsset("X1", sizes: [.original: 3000])
        _ = try await h.engine().run(mode: .prepareOnly, allowNetworkDownload: true, shouldContinue: { true })
        let r = try h.res("X1")
        XCTAssertEqual(r.state, .uploading)
        let id = try XCTUnwrap(r.uploadId)
        // The photo is deleted on the phone before its bytes went out.
        let ap = ScanApplier(store: h.store, staging: h.staging, now: { [clock = h.clock] in clock.now })
        try ap.applyChanges(deleted: ["X1"], upserted: [], settings: BackupSettings(), rules: SyncRules(), zone: nil)
        XCTAssertNil(try h.store.asset("X1"))
        let n = try await deltaSync().discardAbandonedUploads()
        XCTAssertEqual(n, 1)
        XCTAssertEqual(h.fake.discarded, [id])
        XCTAssertNil(h.fake.uploads[id])
        XCTAssertTrue(try h.store.takeAbandoned().isEmpty)
    }

    func testAnExcludedUploadIsDiscardedAndAFailedDiscardIsQueuedAgain() async throws {
        try h.addAsset("X2", sizes: [.original: 3000])
        _ = try await h.engine().run(mode: .prepareOnly, allowNetworkDownload: true, shouldContinue: { true })
        let id = try XCTUnwrap(try h.res("X2").uploadId)
        var videosOnly = BackupSettings()
        videosOnly.albumSelection = .albums(["somewhere-else"])
        try ScanApplier(store: h.store, staging: h.staging).reevaluateExclusions(settings: videosOnly, rules: SyncRules())
        XCTAssertEqual(try h.res("X2").state, .excluded)
        h.fake.transportFailureFor = "DELETE /api/v1/uploads/"
        do { _ = try await deltaSync().discardAbandonedUploads(); XCTFail("expected a transport error") } catch is TransportError {}
        XCTAssertEqual(try h.store.takeAbandoned().map(\.uploadId), [id], "queued again")
        try h.store.noteAbandoned([AbandonedUpload(uploadId: id, token: "x")])
        // A token that no longer works (401) counts as gone.
        let gone = try await deltaSync().discardAbandonedUploads()
        XCTAssertEqual(gone, 1)
    }

    func testUnpairRevokesAtOnceAndLaterCallsSeeTheRevocation() async throws {
        try await uploaded(["V1"])
        try await h.client.unpairSelf()
        XCTAssertTrue(h.fake.unpaired.contains(h.key.publicJwk.thumbprint))
        do {
            _ = try await h.client.syncState()
            XCTFail("expected device_revoked")
        } catch let e as ApiError {
            XCTAssertTrue(e.isDeviceRevoked, "invalid_token → token refresh → device_revoked: \(e)")
        }
        try await h.client.unpairSelf() // already revoked: not an error
    }

    func testRetryAfterHoldsBackEveryRequestOfTheClient() async throws {
        h.fake.registerDevice(h.key.publicJwk)
        _ = try await h.client.syncState()
        for (status, code) in [(429, "rate_limited"), (503, "service_unavailable")] {
            h.fake.failNextRequest = ("GET /api/v1/sync/state", status, code, "30")
            do { _ = try await h.client.syncState(); XCTFail() } catch let e as ApiError {
                XCTAssertEqual(e.status, status)
                XCTAssertEqual(e.retryAfterSeconds, 30)
            }
            let before = h.fake.requests.count
            // Every route, upload-token ones included, waits without touching the network.
            do { _ = try await h.client.checkUploads([UploadCheckItem(sha256: String(repeating: "a", count: 64), size: 1)])
                XCTFail() } catch let e as ApiError {
                XCTAssertTrue(e.isBackpressure)
                XCTAssertLessThanOrEqual(e.retryAfterSeconds ?? 0, 30)
            }
            do { _ = try await h.client.uploadOffset(id: 1, token: "t"); XCTFail() } catch let e as ApiError {
                XCTAssertEqual(e.status, status)
            }
            XCTAssertEqual(h.fake.requests.count, before)
            h.clock.advance(31)
            _ = try await h.client.syncState()
        }
    }

    /// "Wait at least Retry-After": a delay longer than a day is kept in full.
    func testALongRetryAfterIsHonouredInFull() async throws {
        h.fake.registerDevice(h.key.publicJwk)
        h.fake.failNextRequest = ("GET /api/v1/sync/state", 429, "rate_limited", "100000")
        do { _ = try await h.client.syncState(); XCTFail() } catch is ApiError {}
        h.clock.advance(25 * 3600)
        do { _ = try await h.client.syncState(); XCTFail("still within Retry-After") } catch let e as ApiError {
            XCTAssertEqual(e.retryAfterSeconds, 100_000 - 25 * 3600)
        }
        h.clock.advance(100_001 - 25 * 3600)
        _ = try await h.client.syncState()
    }

    /// Unpair against an unreachable server gives up quickly: one request, no transport retry,
    /// a short per-request timeout and an overall deadline.
    func testUnpairGivesUpQuicklyWhenTheServerDoesNotAnswer() async throws {
        final class Hang: HTTPTransport, @unchecked Sendable {
            var seen: [HTTPRequest] = []
            func send(_ request: HTTPRequest) async throws -> HTTPResponse {
                seen.append(request)
                try await Task.sleep(nanoseconds: 30_000_000_000) // cancelled by the deadline
                throw TransportError("timed out")
            }
        }
        let hang = Hang()
        let c = GalleryClient(origin: try ServerOrigin.parse(h.fake.origin), key: h.key, transport: hang)
        await c.setToken(DeviceTokenResponse(accessToken: "gat_x", tokenType: "DPoP", expiresIn: 600, scopes: ["sync"]))
        let start = Date()
        do { try await c.unpairSelf(timeout: 0.3); XCTFail("expected a transport error") } catch is TransportError {}
        XCTAssertLessThan(Date().timeIntervalSince(start), 5)
        XCTAssertEqual(hang.seen.count, 1, "no transport retry")
        XCTAssertEqual(hang.seen.first?.method, "DELETE")
        XCTAssertEqual(hang.seen.first?.timeout, 0.3)
    }

    func testACycleStopsOnAGlobalRequestLimit() async throws {
        try h.addAsset("Z1", sizes: [.original: 300])
        h.fake.failNextRequest = ("GET /api/v1/sync/state", 503, "service_unavailable", "120")
        let coord = SyncCoordinator(api: h.client, store: h.store, staging: h.staging,
                                    scanner: ScriptedScanner([]), exporter: h.exporter,
                                    now: { [clock = h.clock] in clock.now })
        let r = try await coord.runCycle(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(r.retryAfter, 120)
        XCTAssertEqual(r.uploaded, 0)
        XCTAssertEqual(h.fake.count("POST /api/v1/uploads"), 0, "no request before Retry-After passed")
    }

    // MARK: album_ids in client_meta

    func testClientMetaCarriesAlbumIdsParallelToAlbums() async throws {
        try h.addAsset("AL", sizes: [.original: 300], albums: ["Дача", "Дача"])
        try update("AL") { $0.albumIds = ["alb-a", "alb-b"] }
        _ = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        let meta = try XCTUnwrap(h.fake.links.first)
        XCTAssertEqual(meta["albums"] as? [String], ["Дача", "Дача"])
        XCTAssertEqual(meta["album_ids"] as? [String], ["alb-a", "alb-b"])
        XCTAssertEqual(try h.store.asset("AL")?.syncedAlbumIds, ["alb-a", "alb-b"])
        // Moving between two same-named albums is a change (by id).
        try update("AL") { $0.albumIds = ["alb-a", "alb-c"] }
        _ = try await deltaSync().run(rules: SyncRules(), userAllowsDeletions: false, cursor: nil)
        let d = try XCTUnwrap((h.fake.syncCalls.first?["assets"] as? [[String: Any]])?.first)
        XCTAssertEqual(d["album_ids"] as? [String], ["alb-a", "alb-c"])
    }

    func testMergeKeepsAlbumIdsParallelAndSameNamedAlbumsDistinct() {
        let s = AssetSnapshot(localId: "M", mediaKind: .photo,
                              albums: [AlbumRef(id: "z", title: "Дача"), AlbumRef(id: "a", title: "Дача"),
                                       AlbumRef(id: "c", title: "Camera"), AlbumRef(id: "a", title: "Дача")],
                              creationDate: nil, modificationDate: nil, resources: [])
        let r = LibraryMerge.merge(s, old: nil, oldResources: [], settings: BackupSettings(), rules: SyncRules(),
                                   now: Date(), zone: nil)
        XCTAssertEqual(r.asset.albums, ["Camera", "Дача", "Дача"])
        XCTAssertEqual(r.asset.albumIds, ["c", "a", "z"])
    }
}

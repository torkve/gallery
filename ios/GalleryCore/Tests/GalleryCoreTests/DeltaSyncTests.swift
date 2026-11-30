import Foundation
import XCTest
@testable import GalleryCore

final class FakeSyncAPI: GalleryAPI, @unchecked Sendable {
    let outcome: (AssetDelta) -> AssetOutcome
    var calls: [SyncAssetsRequest] = []
    var capError = false
    init(_ outcome: @escaping (AssetDelta) -> AssetOutcome = { _ in .applied }) { self.outcome = outcome }

    func syncAssets(_ request: SyncAssetsRequest) async throws -> SyncAssetsResponse {
        if capError { throw ApiError(status: 422, code: ErrorCode.deleteCapExceeded) }
        calls.append(request)
        return SyncAssetsResponse(results: request.assets.map { AssetResult(localId: $0.localId, outcome: outcome($0), mediaId: 1) },
                                  cursor: request.cursor)
    }
    func checkUploads(_ items: [UploadCheckItem]) async throws -> [UploadCheckResult] { fatalError("unused") }
    func createUpload(_ request: CreateUploadRequest) async throws -> CreateUploadResult { fatalError("unused") }
    func uploadOffset(id: Int64, token: String) async throws -> Int64 { fatalError("unused") }
    func appendUpload(id: Int64, token: String, offset: Int64, chunk: Data) async throws -> Int64 { fatalError("unused") }
    func finishUpload(id: Int64, token: String) async throws -> FinishUploadResponse { fatalError("unused") }
    func syncState() async throws -> SyncStateResponse { fatalError("unused") }
}

final class DeltaSyncTests: XCTestCase {
    let rulesNoDeletes = SyncRules(propagateDeletions: false, maxDeletionsPerCall: 50)
    let rulesDeletes = SyncRules(propagateDeletions: true, maxDeletionsPerCall: 2)

    func linked(_ id: String, albums: [String] = ["Camera"], fav: Bool = false) -> AssetRecord {
        var a = AssetRecord(localId: id, mediaKind: .photo, updatedAt: Date())
        a.albums = albums
        a.favorite = fav
        a.linked = true
        a.mediaId = 1
        a.syncedAlbums = albums
        a.syncedFavorite = fav
        a.syncedHidden = false
        return a
    }

    func testAlbumFavouriteAndHiddenChangesOfLinkedAssetsAreSentAndAcknowledged() async throws {
        let store = InMemoryStateStore()
        var a1 = linked("1"); a1.albums = ["Дача"]; store.upsertAsset(a1)
        var a2 = linked("2"); a2.favorite = true; store.upsertAsset(a2)
        store.upsertAsset(linked("3")) // unchanged
        var a4 = AssetRecord(localId: "4", mediaKind: .photo, updatedAt: Date()); a4.albums = ["Elsewhere"]
        store.upsertAsset(a4) // not linked: never sent
        var a5 = linked("5"); a5.hidden = true; store.upsertAsset(a5)
        let api = FakeSyncAPI()
        let s = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: true, cursor: "c1")
        XCTAssertEqual(s.sent, 3)
        let sent = try XCTUnwrap(api.calls.first)
        XCTAssertEqual(sent.cursor, "c1")
        XCTAssertEqual(sent.assets, [AssetDelta(localId: "1", albums: ["Дача"]), AssetDelta(localId: "2", favorite: true),
                                     AssetDelta(localId: "5", hidden: true)])
        XCTAssertEqual(store.asset("1")?.syncedAlbums, ["Дача"])
        XCTAssertEqual(store.asset("2")?.syncedFavorite, true)
        XCTAssertTrue(store.assetsNeedingDelta(limit: 10).isEmpty)
        XCTAssertEqual(store.value(forKey: StoreKey.serverCursor).map { String(decoding: $0, as: UTF8.self) }, "\"c1\"")
    }

    func testAlbumsAreTheCompleteSetAndAnEmptySetIsSent() async throws {
        let store = InMemoryStateStore()
        var a = linked("1", albums: ["A", "B"]); a.albums = []
        store.upsertAsset(a)
        let api = FakeSyncAPI()
        _ = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(api.calls.first?.assets, [AssetDelta(localId: "1", albums: [], albumIds: [])])
        // Encoded: cursor absent (follow-up 5), albums (and the parallel album_ids) an empty
        // array, nothing else.
        let json = String(decoding: try Wire.encoder().encode(api.calls[0]), as: UTF8.self)
        XCTAssertEqual(json, #"{"assets":[{"album_ids":[],"albums":[],"local_id":"1"}]}"#)
    }

    func testDateAndLocationChangesOnThePhoneAreSent() async throws {
        let store = InMemoryStateStore()
        var a = linked("1")
        a.creationDate = Date(timeIntervalSince1970: 1_715_938_200)
        a.syncedTakenAt = "2024-05-17T09:00:00Z"
        a.location = GeoPoint(lat: 59.9, lon: 30.3)
        a.syncedLocation = GeoPoint(lat: 1, lon: 2)
        store.upsertAsset(a)
        let api = FakeSyncAPI()
        _ = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(api.calls.first?.assets.first?.takenAt, "2024-05-17T09:30:00Z")
        XCTAssertEqual(api.calls.first?.assets.first?.location, GeoPoint(lat: 59.9, lon: 30.3))
        XCTAssertFalse(store.asset("1")?.needsDelta ?? true)
    }

    func testARevertedEditIsSentAsEditedFalseOnce() async throws {
        let store = InMemoryStateStore()
        var a = linked("1"); a.revertPending = true; store.upsertAsset(a)
        let api = FakeSyncAPI()
        _ = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(api.calls.first?.assets, [AssetDelta(localId: "1", edited: false)])
        XCTAssertEqual(store.asset("1")?.revertPending, false)
        _ = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(api.calls.count, 1)
    }

    func testDeletionsAreNeverSentUnlessBothServerAndUserAllowThem() async throws {
        for (rules, user) in [(rulesNoDeletes, true), (rulesDeletes, false)] {
            let store = InMemoryStateStore()
            var a = linked("1"); a.deletedLocally = true; store.upsertAsset(a)
            let api = FakeSyncAPI()
            let s = try await DeltaSync(api: api, store: store).run(rules: rules, userAllowsDeletions: user, cursor: nil)
            XCTAssertTrue(api.calls.isEmpty)
            XCTAssertNil(store.asset("1"), "forgotten locally, server untouched")
            XCTAssertEqual(s.forgotten, 1)
        }
    }

    func testDeletionsRespectThePerCallCap() async throws {
        let store = InMemoryStateStore()
        for i in 1...5 { var a = linked("\(i)"); a.deletedLocally = true; store.upsertAsset(a) }
        var six = linked("6"); six.albums = ["New"]; store.upsertAsset(six)
        let api = FakeSyncAPI()
        let s = try await DeltaSync(api: api, store: store).run(rules: rulesDeletes, userAllowsDeletions: true, cursor: "c")
        XCTAssertEqual(s.deletionsSent, 5)
        XCTAssertTrue(api.calls.allSatisfy { c in c.assets.filter { $0.deleted == true }.count <= 2 })
        XCTAssertEqual(api.calls.reduce(0) { $0 + $1.assets.count }, 6)
        XCTAssertTrue((1...5).allSatisfy { store.asset("\($0)") == nil })
    }

    func testNotLinkedAssetsAreQueuedForReLinking() async throws {
        let store = InMemoryStateStore()
        var a = linked("1"); a.favorite = true; store.upsertAsset(a)
        var r = ResourceRecord(localId: "1", role: .original, resourceType: 1, uti: nil, originalFilename: "x", state: .done,
                               updatedAt: Date())
        r.sha256 = String(repeating: "a", count: 64)
        r.size = 10
        r.mediaId = 1
        store.upsertResource(r)
        let s = try await DeltaSync(api: FakeSyncAPI { _ in .notLinked }, store: store)
            .run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(s.relinkNeeded, 1)
        XCTAssertEqual(store.asset("1")?.linked, false)
        XCTAssertEqual(store.resource(r.key)?.state, .discovered)
        XCTAssertNil(store.resource(r.key)?.mediaId)
    }

    func testReKeyIsSentAndClearedOnAcknowledgement() async throws {
        let store = InMemoryStateStore()
        var a = linked("NEW"); a.replacesLocalId = "OLD"; a.cloudId = "C1"; store.upsertAsset(a)
        let api = FakeSyncAPI()
        _ = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: nil)
        XCTAssertEqual(api.calls.first?.assets, [AssetDelta(localId: "NEW", cloudId: "C1", replacesLocalId: "OLD")])
        XCTAssertNil(store.asset("NEW")?.replacesLocalId)
    }

    func testALoweredServerCapSurfacesAsDeleteCapChanged() async throws {
        let store = InMemoryStateStore()
        var a = linked("1"); a.deletedLocally = true; store.upsertAsset(a)
        let api = FakeSyncAPI(); api.capError = true
        do {
            _ = try await DeltaSync(api: api, store: store).run(rules: rulesDeletes, userAllowsDeletions: true, cursor: nil)
            XCTFail("expected DeleteCapChanged")
        } catch is DeltaSync.DeleteCapChanged {}
    }

    func testPlannerSplitsByAssetCountAndDeletionCap() throws {
        let deltas = (1...2500).map { AssetDelta(localId: "\($0)", favorite: true) }
        XCTAssertEqual(try DeltaPlanner.plan(deltas, maxDeletions: 0).map(\.count), [1000, 1000, 500])
        let mixed = [AssetDelta(localId: "a", deleted: true), AssetDelta(localId: "b", favorite: true),
                     AssetDelta(localId: "c", deleted: true), AssetDelta(localId: "d", deleted: true)]
        XCTAssertEqual(try DeltaPlanner.plan(mixed, maxDeletions: 2).map { $0.map(\.localId) }, [["a", "b", "c"], ["d"]])
        XCTAssertThrowsError(try DeltaPlanner.plan(mixed, maxDeletions: 0))
    }

    /// A pass that could not read every pending asset (store holds more than its limit) never
    /// hands the server its cursor — neither with the last batch nor as a cursor-only call.
    func testATruncatedPassWithholdsTheCursor() async throws {
        let store = InMemoryStateStore()
        for i in 1...3 { var a = linked("\(i)"); a.favorite = true; store.upsertAsset(a) }
        let api = FakeSyncAPI()
        let sync = DeltaSync(api: api, store: store, fetchLimit: 2)
        _ = try await sync.run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: "c9")
        XCTAssertEqual(api.calls.map { $0.assets.count }, [2])
        XCTAssertNil(api.calls[0].cursor, "more pending than the pass read")
        _ = try await sync.run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: "c9")
        XCTAssertEqual(api.calls.count, 2)
        XCTAssertEqual(api.calls[1].cursor, "c9")

        // Local deletions that are only forgotten: no cursor-only call until all are gone.
        let store2 = InMemoryStateStore()
        for i in 1...3 { var a = linked("d\(i)"); a.deletedLocally = true; store2.upsertAsset(a) }
        let api2 = FakeSyncAPI()
        let sync2 = DeltaSync(api: api2, store: store2, fetchLimit: 2)
        _ = try await sync2.run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: "c1")
        XCTAssertTrue(api2.calls.isEmpty)
        XCTAssertEqual(store2.allAssetIds().count, 1)
        _ = try await sync2.run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: "c1")
        XCTAssertEqual(api2.calls.map(\.cursor), ["c1"])
        XCTAssertTrue(store2.allAssetIds().isEmpty)
    }

    func testCursorAloneIsStoredOnceWhenNothingChanged() async throws {
        let store = InMemoryStateStore()
        let api = FakeSyncAPI()
        _ = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: "ptok:1")
        _ = try await DeltaSync(api: api, store: store).run(rules: rulesNoDeletes, userAllowsDeletions: false, cursor: "ptok:1")
        XCTAssertEqual(api.calls.count, 1)
        XCTAssertEqual(api.calls.first?.assets, [])
        XCTAssertEqual(api.calls.first?.cursor, "ptok:1")
    }
}

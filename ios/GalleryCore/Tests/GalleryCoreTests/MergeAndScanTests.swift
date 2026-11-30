import Foundation
import XCTest
@testable import GalleryCore

final class MergeAndScanTests: XCTestCase {
    let now = Date(timeIntervalSince1970: 1_715_938_800)
    let rules = SyncRules()
    let settings = BackupSettings()

    func snap(_ id: String, kind: MediaKind = .photo, roles: [ResourceRole] = [.original], albums: [AlbumRef] = [],
              hidden: Bool = false, screenshot: Bool = false, favorite: Bool = false, cloud: String? = nil,
              modified: TimeInterval = 100, created: Date? = nil) -> AssetSnapshot {
        AssetSnapshot(localId: id, cloudId: cloud, mediaKind: kind, isScreenshot: screenshot, favorite: favorite,
                      hidden: hidden, albums: albums, creationDate: created ?? Date(timeIntervalSince1970: 1_700_000_000),
                      modificationDate: Date(timeIntervalSince1970: modified),
                      resources: roles.map { ResourceDescriptor(role: $0, resourceType: 1, uti: nil, originalFilename: "IMG.\($0)") })
    }

    func testResourceMappingPicksTheUploadedRoles() {
        let m = ResourceMapping.self
        let photo = m.descriptors([(m.photo, "public.heic", "IMG_1.HEIC"), (m.fullSizePhoto, "public.jpeg", "FullSizeRender.jpg"),
                                   (m.adjustmentData, nil, "Adjustments.plist"), (m.pairedVideo, "com.apple.quicktime-movie", "IMG_1.MOV"),
                                   (m.alternatePhoto, "com.adobe.raw-image", "IMG_1.DNG"), (m.fullSizePairedVideo, nil, "x.mov")],
                                  kind: .photo)
        XCTAssertEqual(photo.map(\.role), [.original, .alternate, .liveMovie, .edited])
        let video = m.descriptors([(m.video, nil, "IMG_2.MOV"), (m.fullSizeVideo, nil, "FullSizeRender.mov"),
                                   (m.adjustmentBaseVideo, nil, "b.mov")], kind: .video)
        XCTAssertEqual(video.map(\.role), [.original, .edited])
        XCTAssertTrue(m.descriptors([(m.photoProxy, nil, "p.jpg")], kind: .photo).isEmpty)
    }

    func testNewAssetStartsDiscoveredWithFreshCaptureZone() {
        let s = snap("A", roles: [.original, .liveMovie], albums: [AlbumRef(id: "a2", title: "Дача"), AlbumRef(id: "a1", title: "Camera")],
                     created: now.addingTimeInterval(-60))
        let r = LibraryMerge.merge(s, old: nil, oldResources: [], settings: settings, rules: rules, now: now,
                                   zone: CaptureZone(id: "Europe/Moscow", offsetMinutes: 180))
        XCTAssertEqual(r.upserts.map(\.role), [.original, .liveMovie])
        XCTAssertTrue(r.upserts.allSatisfy { $0.state == .discovered })
        XCTAssertEqual(r.asset.albums, ["Camera", "Дача"])
        XCTAssertEqual(r.asset.timeZone, "Europe/Moscow")
        // An old asset gets no guessed zone.
        let old = LibraryMerge.merge(snap("B"), old: nil, oldResources: [], settings: settings, rules: rules, now: now,
                                     zone: CaptureZone(id: "Europe/Moscow", offsetMinutes: 180))
        XCTAssertNil(old.asset.timeZone)
    }

    func testExclusionsFollowSettingsAndServerRules() {
        func reason(_ s: AssetSnapshot, _ st: BackupSettings = BackupSettings(), _ ru: SyncRules = SyncRules()) -> String? {
            LibraryMerge.merge(s, old: nil, oldResources: [], settings: st, rules: ru, now: now, zone: nil).asset.excludedReason
        }
        XCTAssertNil(reason(snap("a")))
        XCTAssertEqual(reason(snap("h", hidden: true)), Inclusion.excludedHidden) // upload_hidden false by default
        var r = SyncRules(); r.uploadHidden = true
        XCTAssertNil(reason(snap("h", hidden: true), BackupSettings(), r))
        var noHidden = BackupSettings(); noHidden.includeHidden = false
        XCTAssertEqual(reason(snap("h", hidden: true), noHidden, r), Inclusion.excludedHidden)
        var ex = SyncRules(); ex.screenshots = .exclude
        XCTAssertEqual(reason(snap("s", screenshot: true), BackupSettings(), ex), Inclusion.excludedScreenshot)
        var tag = SyncRules(); tag.screenshots = .tag
        XCTAssertNil(reason(snap("s", screenshot: true), BackupSettings(), tag))
        var noVideo = BackupSettings(); noVideo.includeVideos = false
        XCTAssertEqual(reason(snap("v", kind: .video), noVideo), Inclusion.excludedVideo)
        var albums = BackupSettings(); albums.albumSelection = .albums(["x"])
        XCTAssertEqual(reason(snap("a"), albums), Inclusion.excludedAlbum)
        XCTAssertNil(reason(snap("a", albums: [AlbumRef(id: "x", title: "X")]), albums))
        XCTAssertEqual(reason(snap("au", kind: .audio)), Inclusion.excludedKind)
        let excluded = LibraryMerge.merge(snap("h", hidden: true), old: nil, oldResources: [], settings: settings,
                                          rules: rules, now: now, zone: nil)
        XCTAssertEqual(excluded.upserts.first?.state, .excluded)
    }

    func testEditChangesAndRevertsOfUploadedAssets() {
        var first = LibraryMerge.merge(snap("E", roles: [.original, .edited], modified: 100), old: nil, oldResources: [],
                                       settings: settings, rules: rules, now: now, zone: nil)
        // Pretend both were uploaded.
        first.upserts = first.upserts.map { var r = $0; r.state = .done; r.sha256 = String(repeating: "a", count: 64); return r }
        first.asset.linked = true
        // Same modification date: nothing to do.
        let same = LibraryMerge.merge(snap("E", roles: [.original, .edited], modified: 100), old: first.asset,
                                      oldResources: first.upserts, settings: settings, rules: rules, now: now, zone: nil)
        XCTAssertTrue(same.upserts.isEmpty)
        // New modification date: the edited rendition is exported again, prior hash kept.
        let changed = LibraryMerge.merge(snap("E", roles: [.original, .edited], modified: 200), old: first.asset,
                                         oldResources: first.upserts, settings: settings, rules: rules, now: now, zone: nil)
        let e = changed.upserts.first { $0.role == .edited }
        XCTAssertEqual(e?.state, .discovered)
        XCTAssertEqual(e?.priorSha256, String(repeating: "a", count: 64))
        XCTAssertFalse(changed.upserts.contains { $0.role == .original })
        // Revert on the phone: the edited resource disappears → edited:false pending.
        let reverted = LibraryMerge.merge(snap("E", roles: [.original], modified: 300), old: first.asset,
                                          oldResources: first.upserts, settings: settings, rules: rules, now: now, zone: nil)
        XCTAssertTrue(reverted.asset.revertPending)
        XCTAssertEqual(reverted.deletes, [ResourceKey(localId: "E", role: .edited)])
        XCTAssertTrue(reverted.asset.needsDelta)
        // A new edit before the revert was reported supersedes it.
        let reedited = LibraryMerge.merge(snap("E", roles: [.original, .edited], modified: 400), old: reverted.asset,
                                          oldResources: first.upserts.filter { $0.role == .original }, settings: settings,
                                          rules: rules, now: now, zone: nil)
        XCTAssertFalse(reedited.asset.revertPending)
        XCTAssertEqual(reedited.upserts.first?.role, .edited)
    }

    func testFullScanDeletionsNeedFullAccessAndPlausibility() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        let all = (0..<50).map { snap("id\($0)") }
        try ap.applyFullScan(all, fullAccess: true, settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.allAssetIds().count, 50)
        // Limited access: the 40 invisible assets are not deletions.
        let limited = try ap.applyFullScan(Array(all.prefix(10)), fullAccess: false, settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(limited.deleted, 0)
        XCTAssertEqual(store.allAssetIds().count, 50)
        // Full access but 40 of 50 gone at once: held back.
        let implausible = try ap.applyFullScan(Array(all.prefix(10)), fullAccess: true, settings: settings, rules: rules, zone: nil)
        XCTAssertTrue(implausible.deletionsHeldBack)
        XCTAssertEqual(store.allAssetIds().count, 50)
        // A few: applied (never-uploaded assets are simply forgotten).
        let few = try ap.applyFullScan(Array(all.prefix(45)), fullAccess: true, settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(few.deleted, 5)
        XCTAssertEqual(store.allAssetIds().count, 45)
    }

    func testDeletionOfALinkedAssetIsKeptForTheDeltaSync() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("L")], settings: settings, rules: rules, zone: nil)
        var a = try XCTUnwrap(store.asset("L"))
        a.linked = true
        a.syncedAlbums = []
        store.upsertAsset(a)
        try ap.applyChanges(deleted: ["L"], upserted: [], settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.asset("L")?.deletedLocally, true)
        XCTAssertTrue(store.asset("L")?.needsDelta == true)
    }

    func testSameCloudIdUnderANewLocalIdIsReKeyed() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("OLD/L0/001", cloud: "CLOUD-1")], settings: settings, rules: rules, zone: nil)
        var a = try XCTUnwrap(store.asset("OLD/L0/001"))
        a.linked = true
        a.syncedAlbums = []
        store.upsertAsset(a)
        var r = try XCTUnwrap(store.resource(ResourceKey(localId: "OLD/L0/001", role: .original)))
        r.state = .done
        store.upsertResource(r)
        let s = try ap.applyChanges(deleted: ["OLD/L0/001"], upserted: [snap("NEW/L0/001", cloud: "CLOUD-1")],
                                    settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(s.rekeyed, 1)
        XCTAssertNil(store.asset("OLD/L0/001"))
        let moved = try XCTUnwrap(store.asset("NEW/L0/001"))
        XCTAssertEqual(moved.replacesLocalId, "OLD/L0/001")
        XCTAssertTrue(moved.linked)
        XCTAssertEqual(store.resource(ResourceKey(localId: "NEW/L0/001", role: .original))?.state, .done)
        XCTAssertEqual(DeltaPlanner.delta(for: moved, propagate: false)?.replacesLocalId, "OLD/L0/001")
    }

    func testMassRebuildIsReKeyedNotHeldBack() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        let old = (0..<40).map { snap("old\($0)", cloud: "C\($0)") }
        try ap.applyFullScan(old, fullAccess: true, settings: settings, rules: rules, zone: nil)
        for i in 0..<30 { // 30 linked, 10 never uploaded
            var a = try XCTUnwrap(store.asset("old\(i)"))
            a.linked = true
            a.syncedAlbums = []
            store.upsertAsset(a)
        }
        let rebuilt = (0..<40).map { snap("new\($0)", cloud: "C\($0)") }
        let s = try ap.applyFullScan(rebuilt, fullAccess: true, settings: settings, rules: rules, zone: nil)
        XCTAssertFalse(s.deletionsHeldBack)
        XCTAssertEqual(s.rekeyed, 30)
        XCTAssertEqual(Set(try store.allAssetIds()), Set((0..<40).map { "new\($0)" }))
        XCTAssertEqual(store.asset("new3")?.replacesLocalId, "old3")
        XCTAssertTrue(store.assetsNeedingDelta(limit: 100).allSatisfy { !$0.deletedLocally },
                      "no re-keyed asset was ever stored as deleted")
        XCTAssertNil(store.asset("new35")?.replacesLocalId)
    }

    func testReKeyWaitsWhileATransferOwnsAResource() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("O1", cloud: "CC")], settings: settings, rules: rules, zone: nil)
        var a = try XCTUnwrap(store.asset("O1"))
        a.linked = true
        a.syncedAlbums = []
        store.upsertAsset(a)
        var r = try XCTUnwrap(store.resource(ResourceKey(localId: "O1", role: .original)))
        r.state = .uploading
        r.owner = TransferOwner(kind: .foreground, id: "run-z", since: now)
        store.upsertResource(r)
        try ap.applyChanges(deleted: ["O1"], upserted: [snap("N1", cloud: "CC")], settings: settings, rules: rules, zone: nil)
        XCTAssertNotNil(store.asset("O1"), "untouched while owned")
        XCTAssertEqual(store.asset("O1")?.deletedLocally, false)
        XCTAssertNil(store.asset("N1"), "no duplicate record under the new id")
        r.owner = nil
        store.upsertResource(r)
        try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil)
        XCTAssertNil(store.asset("O1"))
        XCTAssertEqual(store.asset("N1")?.replacesLocalId, "O1")
        XCTAssertEqual(store.resource(ResourceKey(localId: "N1", role: .original))?.state, .uploading)
    }

    /// Finding 96: a later scan reporting the new id while the move still waits must neither
    /// create a second asset nor drop the pair; its state is merged when the move completes.
    func testDeferredReKeySurvivesLaterScansOfTheNewId() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("O2", cloud: "C2")], settings: settings, rules: rules, zone: nil)
        var a = try XCTUnwrap(store.asset("O2"))
        a.linked = true
        a.syncedAlbums = []
        store.upsertAsset(a)
        let key = ResourceKey(localId: "O2", role: .original)
        var r = try XCTUnwrap(store.resource(key))
        r.state = .uploading
        r.owner = TransferOwner(kind: .backgroundTask, id: "9", since: now)
        store.upsertResource(r)
        try ap.applyChanges(deleted: ["O2"], upserted: [snap("N2", cloud: "C2")], settings: settings, rules: rules, zone: nil)
        // Later scans (change history and a full enumeration) report the new id again.
        let favourite = snap("N2", albums: [AlbumRef(id: "a", title: "Дача")], favorite: true, cloud: "C2")
        try ap.applyChanges(deleted: [], upserted: [favourite], settings: settings, rules: rules, zone: nil)
        try ap.applyFullScan([favourite], fullAccess: true, settings: settings, rules: rules, zone: nil)
        XCTAssertNil(store.asset("N2"), "no duplicate asset while the move waits")
        XCTAssertNotNil(store.asset("O2"))
        XCTAssertEqual(store.pendingRekeys().map(\.newId), ["N2"], "the pair survives")
        XCTAssertEqual(store.pendingRekeys().first?.snapshot?.favorite, true, "latest snapshot kept")
        // Still owned: housekeeping keeps waiting.
        XCTAssertEqual(try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil), 0)
        r = try XCTUnwrap(store.resource(key))
        r.owner = nil
        store.upsertResource(r)
        XCTAssertEqual(try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil), 1)
        XCTAssertNil(store.asset("O2"))
        let moved = try XCTUnwrap(store.asset("N2"))
        XCTAssertEqual(moved.replacesLocalId, "O2")
        XCTAssertTrue(moved.favorite)
        XCTAssertEqual(moved.albums, ["Дача"])
        XCTAssertTrue(store.pendingRekeys().isEmpty)
    }

    /// Reviewer F-1: the photo is deleted on the phone while its re-key still waits — the old
    /// record is that photo, so it is marked deleted and never moved/resurrected.
    func testDeletingTheDestinationOfAWaitingReKeyDeletesTheOldRecord() throws {
        for fullScan in [false, true] {
            let store = InMemoryStateStore()
            let ap = ScanApplier(store: store, staging: nil, now: { self.now })
            try ap.applyChanges(deleted: [], upserted: [snap("O4", cloud: "C4")], settings: settings, rules: rules, zone: nil)
            var a = try XCTUnwrap(store.asset("O4"))
            a.linked = true
            a.syncedAlbums = []
            store.upsertAsset(a)
            let key = ResourceKey(localId: "O4", role: .original)
            var r = try XCTUnwrap(store.resource(key))
            r.state = .uploading
            r.owner = TransferOwner(kind: .extensionJob, id: "job-1", since: now)
            store.upsertResource(r)
            try ap.applyChanges(deleted: ["O4"], upserted: [snap("N4", cloud: "C4")], settings: settings, rules: rules, zone: nil)
            XCTAssertEqual(store.pendingRekeys().count, 1)
            if fullScan {
                // A later full enumeration no longer contains the photo at all.
                let others = (0..<30).map { snap("x\($0)") }
                try ap.applyFullScan(others, fullAccess: true, settings: settings, rules: rules, zone: nil)
            } else {
                try ap.applyChanges(deleted: ["N4"], upserted: [], settings: settings, rules: rules, zone: nil)
            }
            XCTAssertEqual(store.asset("O4")?.deletedLocally, true, "fullScan=\(fullScan)")
            r = try XCTUnwrap(store.resource(key))
            r.owner = nil
            store.upsertResource(r)
            try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil)
            XCTAssertNil(store.asset("N4"), "never resurrected under the new id")
            XCTAssertEqual(store.asset("O4")?.deletedLocally, true)
            XCTAssertTrue(store.pendingRekeys().isEmpty)
            XCTAssertEqual(DeltaPlanner.delta(for: try XCTUnwrap(store.asset("O4")), propagate: true)?.deleted, true)
        }
    }

    /// Codex follow-up v2: an owned destination created concurrently is never overwritten by
    /// the immediate move; the move waits.
    func testImmediateMoveNeverOverwritesAnOwnedDestination() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("O5", cloud: "C5")], settings: settings, rules: rules, zone: nil)
        var a = try XCTUnwrap(store.asset("O5"))
        a.linked = true
        store.upsertAsset(a)
        // The other process created N5 and is uploading it — after this process's check.
        let racer = RacingCreateStore(inner: store, newId: "N5")
        let ap2 = ScanApplier(store: racer, staging: nil, now: { self.now })
        try ap2.applyChanges(deleted: ["O5"], upserted: [snap("N5", cloud: "C5")], settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.resource(ResourceKey(localId: "N5", role: .original))?.owner?.id, "run-other",
                       "the other process's upload is untouched")
        XCTAssertNotNil(store.asset("O5"), "the move waits")
        XCTAssertEqual(store.pendingRekeys().map(\.newId), ["N5"])
    }

    /// Codex follow-up v3: a pending row replaced with a newer destination by the other
    /// process is not completed with the stale destination.
    func testPendingRekeyCompletesOnlyTheQueuedDestination() throws {
        let store = InMemoryStateStore()
        store.upsertAsset({ var a = AssetRecord(localId: "O7", mediaKind: .photo, updatedAt: now); a.linked = true; return a }())
        store.addPendingRekey(PendingRekey(oldId: "O7", newId: "N7", snapshot: nil))
        store.addPendingRekey(PendingRekey(oldId: "O7", newId: "N7b", snapshot: nil)) // the other process, later
        XCTAssertNil(store.completePendingRekey("O7", to: "N7", now: now))
        XCTAssertNotNil(store.asset("O7"))
        XCTAssertNotNil(store.completePendingRekey("O7", to: "N7b", now: now))
        XCTAssertEqual(store.asset("N7b")?.replacesLocalId, "O7")
    }

    /// Codex follow-up v4: N deleted and N2 (same iCloud asset) inserted in one batch while
    /// O→N waits: the move is retargeted to N2, the photo is not deleted.
    func testChainedReKeyIsRetargetedNotDeleted() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("O8", cloud: "C8")], settings: settings, rules: rules, zone: nil)
        store.upsertAsset({ var a = try! XCTUnwrap(store.asset("O8")); a.linked = true; a.syncedAlbums = []; return a }())
        let key = ResourceKey(localId: "O8", role: .original)
        var r = try XCTUnwrap(store.resource(key))
        r.owner = TransferOwner(kind: .backgroundTask, id: "3", since: now)
        store.upsertResource(r)
        try ap.applyChanges(deleted: ["O8"], upserted: [snap("N8", cloud: "C8")], settings: settings, rules: rules, zone: nil)
        try ap.applyChanges(deleted: ["N8"], upserted: [snap("N8b", favorite: true, cloud: "C8")],
                            settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.asset("O8")?.deletedLocally, false, "not a deletion")
        XCTAssertEqual(store.pendingRekeys().map(\.newId), ["N8b"])
        r.owner = nil
        store.upsertResource(r)
        try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.asset("N8b")?.replacesLocalId, "O8")
        XCTAssertEqual(store.asset("N8b")?.favorite, true)
    }

    /// Codex follow-up v4: a snapshot for an old destination never rewrites a row the other
    /// process retargeted meanwhile.
    func testStaleDestinationSnapshotDoesNotRewriteARetargetedRow() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        store.upsertAsset({ var a = AssetRecord(localId: "O9", mediaKind: .photo, updatedAt: now); a.linked = true; return a }())
        var res = ResourceRecord(localId: "O9", role: .original, resourceType: 1, uti: nil, originalFilename: "o",
                                 state: .uploading, updatedAt: now)
        res.owner = TransferOwner(kind: .backgroundTask, id: "4", since: now)
        store.upsertResource(res)
        store.addPendingRekey(PendingRekey(oldId: "O9", newId: "N9", snapshot: nil))
        // The applier loads the pending cache (O9→N9) …
        let racing = RetargetOnApply(inner: store)
        let ap2 = ScanApplier(store: racing, staging: nil, now: { self.now })
        // … and the other process retargets to N9b right after that load.
        try ap2.applyChanges(deleted: [], upserted: [snap("N9", cloud: "C9")], settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.pendingRekeys().map(\.newId), ["N9b"], "latest destination kept")
        XCTAssertNil(store.asset("N9"), "a stale id gets no asset")
        _ = ap
    }

    /// Codex follow-up v5: completion merges the snapshot the row holds at completion time,
    /// not the one read before.
    func testCompletionUsesTheLatestRowSnapshot() throws {
        let store = InMemoryStateStore()
        store.upsertAsset({ var a = AssetRecord(localId: "OA", mediaKind: .photo, updatedAt: now); a.linked = true; return a }())
        store.addPendingRekey(PendingRekey(oldId: "OA", newId: "NA", snapshot: snap("NA", cloud: "CA")))
        let latest = snap("NA", favorite: true, cloud: "CA")
        XCTAssertTrue(store.updatePendingRekeySnapshot(oldId: "OA", newId: "NA", snapshot: latest))
        XCTAssertEqual(store.completePendingRekey("OA", to: "NA", now: now)?.snapshot, latest)
    }

    /// Codex follow-up v7: crash recovery never overwrites state a scan merged after the move.
    func testCrashRecoveryKeepsNewerScanState() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        store.upsertAsset({ var a = AssetRecord(localId: "OB", mediaKind: .photo, updatedAt: now); a.linked = true; return a }())
        store.addPendingRekey(PendingRekey(oldId: "OB", newId: "NB", snapshot: snap("NB", favorite: false, cloud: "CB")))
        XCTAssertNotNil(store.completePendingRekey("OB", to: "NB", now: now.addingTimeInterval(-10))) // ... crash
        // Another process's scan merged newer state (favourite) into the moved asset.
        try ap.applyChanges(deleted: [], upserted: [snap("NB", favorite: true, cloud: "CB")], settings: settings,
                            rules: rules, zone: nil)
        try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.asset("NB")?.favorite, true, "the stale pending snapshot was not re-applied")
        XCTAssertTrue(store.pendingRekeys().isEmpty)
    }

    /// Codex follow-up v8: a deletion of the old destination does not delete the photo when the
    /// other process retargeted the move after this scan loaded its cache.
    func testDeletionOfAStaleDestinationKeepsTheRetargetedMove() throws {
        let store = InMemoryStateStore()
        store.upsertAsset({ var a = AssetRecord(localId: "O9", mediaKind: .photo, updatedAt: now); a.linked = true; return a }())
        store.addPendingRekey(PendingRekey(oldId: "O9", newId: "N9", snapshot: nil))
        let ap = ScanApplier(store: RetargetOnApply(inner: store), staging: nil, now: { self.now })
        try ap.applyChanges(deleted: ["N9"], upserted: [], settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.asset("O9")?.deletedLocally, false)
        XCTAssertEqual(store.pendingRekeys().map(\.newId), ["N9b"])
    }

    /// Codex follow-up v2: a crash after the move but before the snapshot merge/dequeue is
    /// recovered on the next housekeeping.
    func testCrashBetweenMoveAndMergeIsRecovered() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("O6", cloud: "C6")], settings: settings, rules: rules, zone: nil)
        var a = try XCTUnwrap(store.asset("O6"))
        a.linked = true
        store.upsertAsset(a)
        let fav = snap("N6", albums: [AlbumRef(id: "b", title: "Море")], favorite: true, cloud: "C6")
        store.addPendingRekey(PendingRekey(oldId: "O6", newId: "N6", snapshot: fav))
        XCTAssertNotNil(store.completePendingRekey("O6", to: "N6", now: now)) // ... and the process dies here
        try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil)
        XCTAssertTrue(store.pendingRekeys().isEmpty)
        XCTAssertEqual(store.asset("N6")?.favorite, true, "the kept snapshot was merged")
        XCTAssertEqual(store.asset("N6")?.albums, ["Море"])
    }

    /// A destination created by a scan that had not seen the pair yet is folded into the move.
    func testFreshDestinationCreatedMeanwhileIsFoldedIn() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("O3", cloud: "C3"), snap("N3", cloud: "C3")],
                            settings: settings, rules: rules, zone: nil)
        var a = try XCTUnwrap(store.asset("O3"))
        a.linked = true
        store.upsertAsset(a)
        store.addPendingRekey(PendingRekey(oldId: "O3", newId: "N3", snapshot: nil))
        XCTAssertEqual(try ap.applyPendingRekeys(settings: settings, rules: rules, zone: nil), 1)
        XCTAssertEqual(store.asset("N3")?.replacesLocalId, "O3")
        XCTAssertEqual(store.asset("N3")?.linked, true)
        XCTAssertNil(store.asset("O3"))
    }

    func testOwnedEditedResourceGetsPendingActionsAppliedWhenReleased() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("P", roles: [.original, .edited], modified: 100)],
                            settings: settings, rules: rules, zone: nil)
        let key = ResourceKey(localId: "P", role: .edited)
        var e = try XCTUnwrap(store.resource(key))
        e.state = .uploading
        e.sha256 = String(repeating: "b", count: 64)
        e.owner = TransferOwner(kind: .backgroundTask, id: "7", since: now)
        store.upsertResource(e)
        // New edit while owned: not lost, applied after release.
        try ap.applyChanges(deleted: [], upserted: [snap("P", roles: [.original, .edited], modified: 200)],
                            settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.resource(key)?.state, .uploading)
        XCTAssertEqual(store.resource(key)?.pendingAction, .restart(signature: "200.000"))
        e = try XCTUnwrap(store.resource(key))
        e.state = .done
        e.owner = nil
        store.upsertResource(e)
        try ap.applyPendingActions()
        XCTAssertEqual(store.resource(key)?.state, .discovered)
        XCTAssertEqual(store.resource(key)?.priorSha256, String(repeating: "b", count: 64))
        XCTAssertEqual(store.resource(key)?.editSignature, "200.000")
        // Revert while owned: the record stays until released, then goes and edited:false is due.
        e = try XCTUnwrap(store.resource(key))
        e.state = .done
        e.owner = TransferOwner(kind: .backgroundTask, id: "8", since: now)
        store.upsertResource(e)
        var a = try XCTUnwrap(store.asset("P"))
        a.linked = true
        a.syncedAlbums = []
        store.upsertAsset(a)
        try ap.applyChanges(deleted: [], upserted: [snap("P", roles: [.original], modified: 300)],
                            settings: settings, rules: rules, zone: nil)
        XCTAssertNotNil(store.resource(key))
        XCTAssertEqual(store.resource(key)?.pendingAction, .remove)
        e = try XCTUnwrap(store.resource(key))
        e.owner = nil
        store.upsertResource(e)
        try ap.applyPendingActions()
        XCTAssertNil(store.resource(key))
        XCTAssertEqual(store.asset("P")?.revertPending, true)
    }

    func testRuleChangesReevaluateExclusions() throws {
        let store = InMemoryStateStore()
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: [], upserted: [snap("H", hidden: true)], settings: settings, rules: rules, zone: nil)
        XCTAssertEqual(store.resource(ResourceKey(localId: "H", role: .original))?.state, .excluded)
        var r = SyncRules(); r.uploadHidden = true
        try ap.reevaluateExclusions(settings: settings, rules: r)
        XCTAssertEqual(store.resource(ResourceKey(localId: "H", role: .original))?.state, .discovered)
        XCTAssertNil(store.asset("H")?.excludedReason)
    }
}

/// Codex 94 (chained re-key): the stored row is re-checked atomically before acting.
final class ChainedRekeyRaceTests: XCTestCase {
    let now = Date(timeIntervalSince1970: 1_715_938_800)

    func snap(_ id: String, cloud: String) -> AssetSnapshot {
        AssetSnapshot(localId: id, cloudId: cloud, mediaKind: .photo, creationDate: Date(timeIntervalSince1970: 1_700_000_000),
                      modificationDate: Date(timeIntervalSince1970: 100),
                      resources: [ResourceDescriptor(role: .original, resourceType: 1, uti: nil, originalFilename: "IMG")])
    }

    /// Runs `hook` (once) when the applier first reads asset `id`: "the other process" acts
    /// between this scan's start (its pending list is loaded) and its chained move.
    final class InterleavingStore: InMemoryStateStore, @unchecked Sendable {
        var hookId: String?
        var hook: (() -> Void)?
        override func asset(_ localId: String) -> AssetRecord? {
            if localId == hookId, let h = hook {
                hook = nil
                h()
            }
            return super.asset(localId)
        }
    }

    private func linkedOld(_ store: StateStore, _ id: String, cloud: String) throws {
        var a = AssetRecord(localId: id, mediaKind: .photo, updatedAt: now)
        a.cloudId = cloud
        a.linked = true
        a.syncedAlbums = []
        try store.upsertAsset(a)
        try store.upsertResource(ResourceRecord(localId: id, role: .original, resourceType: 1, uti: nil,
                                                originalFilename: "o", state: .done, updatedAt: now))
    }

    func testChainedReKeyReChecksTheStoredRowBeforeMoving() throws {
        let store = InterleavingStore()
        try linkedOld(store, "OC", cloud: "CC")
        // O→N waited for a transfer (released since); this scan sees N deleted and the same
        // iCloud asset reappear as N2.
        store.addPendingRekey(PendingRekey(oldId: "OC", newId: "N", snapshot: nil))
        // Right after the scan loaded O→N, the other process retargets it to X.
        store.hookId = "OC"
        store.hook = { store.addPendingRekey(PendingRekey(oldId: "OC", newId: "X", snapshot: nil)) }
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        try ap.applyChanges(deleted: ["N"], upserted: [snap("N2", cloud: "CC")], settings: BackupSettings(),
                            rules: SyncRules(), zone: nil)
        XCTAssertNil(store.hook, "the interleaving happened")
        XCTAssertEqual(store.pendingRekeys().map(\.newId), ["X"], "the other process's destination is kept")
        XCTAssertNotNil(store.asset("OC"), "not moved behind the other process's back")
        XCTAssertEqual(store.asset("OC")?.deletedLocally, false)
        XCTAssertNil(store.asset("OC")?.replacesLocalId)
    }

    func testChainedReKeyMovesOrRetargetsWhenTheRowStillMatches() throws {
        // Unowned old record: moved at once, row gone.
        let store = InMemoryStateStore()
        try linkedOld(store, "O1", cloud: "C1")
        store.addPendingRekey(PendingRekey(oldId: "O1", newId: "N1", snapshot: nil))
        let ap = ScanApplier(store: store, staging: nil, now: { self.now })
        let s = try ap.applyChanges(deleted: ["N1"], upserted: [snap("N1b", cloud: "C1")], settings: BackupSettings(),
                                    rules: SyncRules(), zone: nil)
        XCTAssertEqual(s.rekeyed, 1)
        XCTAssertEqual(store.asset("N1b")?.replacesLocalId, "O1")
        XCTAssertTrue(store.pendingRekeys().isEmpty)
    }

    /// The store operation itself, on both implementations.
    func testRetargetPendingRekeyIsConditionalOnBothStores() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("retarget-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let stores: [StateStore] = [InMemoryStateStore(), try SQLiteStateStore(path: dir.appendingPathComponent("s.sqlite").path)]
        for store in stores {
            let name = "\(type(of: store))"
            try linkedOld(store, "O", cloud: "C")
            try store.addPendingRekey(PendingRekey(oldId: "O", newId: "N", snapshot: nil))
            // The row names another destination: stale, nothing changes.
            XCTAssertEqual(try store.retargetPendingRekey(oldId: "O", from: "M", to: "N2", snapshot: nil, now: now), .stale, name)
            XCTAssertNotNil(try store.asset("O"), name)
            // Old record owned: the row is retargeted (with the snapshot), nothing moves.
            var r = try XCTUnwrap(try store.resource(ResourceKey(localId: "O", role: .original)))
            r.owner = TransferOwner(kind: .backgroundTask, id: "7", since: now)
            try store.upsertResource(r)
            XCTAssertEqual(try store.retargetPendingRekey(oldId: "O", from: "N", to: "N2", snapshot: snap("N2", cloud: "C"),
                                                          now: now), .deferred, name)
            XCTAssertEqual(try store.pendingRekeys().map(\.newId), ["N2"], name)
            XCTAssertEqual(try store.pendingRekeys().first?.snapshot?.localId, "N2", name)
            // A record already exists under the expected id (the move completed): stale.
            try store.upsertAsset(AssetRecord(localId: "N2", mediaKind: .photo, updatedAt: now))
            XCTAssertEqual(try store.retargetPendingRekey(oldId: "O", from: "N2", to: "N3", snapshot: nil, now: now), .stale, name)
            try store.deleteAsset("N2")
            // Released: moved now, row removed.
            r.owner = nil
            try store.upsertResource(r)
            XCTAssertEqual(try store.retargetPendingRekey(oldId: "O", from: "N2", to: "N3", snapshot: nil, now: now),
                           .moved(stagedFiles: []), name)
            XCTAssertNil(try store.asset("O"), name)
            XCTAssertEqual(try store.asset("N3")?.replacesLocalId, "O", name)
            XCTAssertTrue(try store.pendingRekeys().isEmpty, name)
            // Completed rows are never retargeted.
            try linkedOld(store, "P", cloud: "D")
            try store.addPendingRekey(PendingRekey(oldId: "P", newId: "Q", snapshot: nil, completed: true))
            XCTAssertEqual(try store.retargetPendingRekey(oldId: "P", from: "Q", to: "R", snapshot: nil, now: now), .stale, name)
        }
    }
}

/// Wraps a store: right before the first `rekeyFolding` into `newId`, another process creates
/// `newId` with an owned resource (deterministic interleaving after this process's checks).
final class RacingCreateStore: StateStore, @unchecked Sendable {
    let inner: InMemoryStateStore
    let newId: String
    private var raced = false
    init(inner: InMemoryStateStore, newId: String) { self.inner = inner; self.newId = newId }

    func rekeyFolding(_ oldId: String, to newId: String, now: Date) throws -> [String]? {
        if newId == self.newId && !raced {
            raced = true
            inner.upsertAsset(AssetRecord(localId: newId, mediaKind: .photo, updatedAt: now))
            var r = ResourceRecord(localId: newId, role: .original, resourceType: 1, uti: nil, originalFilename: "n",
                                   state: .uploading, updatedAt: now)
            r.owner = TransferOwner(kind: .foreground, id: "run-other", since: now)
            inner.upsertResource(r)
        }
        return inner.rekeyFolding(oldId, to: newId, now: now)
    }
    func asset(_ localId: String) throws -> AssetRecord? { inner.asset(localId) }
    func upsertAsset(_ asset: AssetRecord) throws { inner.upsertAsset(asset) }
    func deleteAsset(_ localId: String) throws { inner.deleteAsset(localId) }
    func allAssetIds() throws -> [String] { inner.allAssetIds() }
    func assetsNeedingDelta(limit: Int) throws -> [AssetRecord] { inner.assetsNeedingDelta(limit: limit) }
    func asset(cloudId: String) throws -> AssetRecord? { inner.asset(cloudId: cloudId) }
    func resource(_ key: ResourceKey) throws -> ResourceRecord? { inner.resource(key) }
    func resources(of localId: String) throws -> [ResourceRecord] { inner.resources(of: localId) }
    func upsertResource(_ resource: ResourceRecord, preservingPendingAction: Bool) throws {
        inner.upsertResource(resource, preservingPendingAction: preservingPendingAction)
    }
    func deleteResource(_ key: ResourceKey) throws { inner.deleteResource(key) }
    func dueResources(state: ResourceState, now: Date, limit: Int, ownedBy: String?) throws -> [ResourceRecord] {
        inner.dueResources(state: state, now: now, limit: limit, ownedBy: ownedBy)
    }
    func claim(_ key: ResourceKey, owner: TransferOwner) throws -> ResourceRecord? { inner.claim(key, owner: owner) }
    func modifyIfOwned(_ key: ResourceKey, by expected: TransferOwner, exactLease: Bool,
                       _ change: (inout ResourceRecord) -> Void) throws -> Bool {
        inner.modifyIfOwned(key, by: expected, exactLease: exactLease, change)
    }
    func completeIfOwned(_ r: ResourceRecord, by expected: TransferOwner,
                         updateAsset: (inout AssetRecord) -> Void) throws -> Bool {
        inner.completeIfOwned(r, by: expected, updateAsset: updateAsset)
    }
    func resourcesWithPendingAction() throws -> [ResourceRecord] { inner.resourcesWithPendingAction() }
    func rekey(_ oldId: String, to newId: String, now: Date) throws -> Bool { inner.rekey(oldId, to: newId, now: now) }
    func completePendingRekey(_ oldId: String, to newId: String, now: Date) throws -> CompletedRekey? {
        inner.completePendingRekey(oldId, to: newId, now: now)
    }
    func addPendingRekey(_ p: PendingRekey) throws { inner.addPendingRekey(p) }
    func pendingRekeys() throws -> [PendingRekey] { inner.pendingRekeys() }
    func removePendingRekey(oldId: String, newId: String) throws -> Bool { inner.removePendingRekey(oldId: oldId, newId: newId) }
    func updatePendingRekeySnapshot(oldId: String, newId: String, snapshot: AssetSnapshot) throws -> Bool {
        inner.updatePendingRekeySnapshot(oldId: oldId, newId: newId, snapshot: snapshot)
    }
    func referencedStagedFiles() throws -> Set<String> { inner.referencedStagedFiles() }
    func ownedResources(kind: TransferOwner.Kind) throws -> [ResourceRecord] { inner.ownedResources(kind: kind) }
    func resourceCounts() throws -> [ResourceState: Int] { inner.resourceCounts() }
    func value(forKey key: String) throws -> Data? { inner.value(forKey: key) }
    func setValue(_ value: Data?, forKey key: String) throws { inner.setValue(value, forKey: key) }
    func updateValue(forKey key: String, _ change: (Data?) throws -> Data?) throws {
        try inner.updateValue(forKey: key, change)
    }
    func retargetPendingRekey(oldId: String, from expected: String, to newId: String, snapshot: AssetSnapshot?,
                              now: Date) throws -> RetargetOutcome {
        inner.retargetPendingRekey(oldId: oldId, from: expected, to: newId, snapshot: snapshot, now: now)
    }
    func appendHistory(_ entry: HistoryEntry) throws { inner.appendHistory(entry) }
    func history(limit: Int) throws -> [HistoryEntry] { inner.history(limit: limit) }
    func pruneHistory(keep: Int) throws { inner.pruneHistory(keep: keep) }
}

/// Retargets the pending row O9→N9 to O9→N9b right after the applier loaded its cache.
final class RetargetOnApply: StateStore, @unchecked Sendable {
    let inner: InMemoryStateStore
    private var loads = 0
    init(inner: InMemoryStateStore) { self.inner = inner }
    func pendingRekeys() throws -> [PendingRekey] {
        let rows = inner.pendingRekeys()
        loads += 1
        if loads == 1 { inner.addPendingRekey(PendingRekey(oldId: "O9", newId: "N9b", snapshot: nil)) }
        return rows
    }
    func asset(_ localId: String) throws -> AssetRecord? { inner.asset(localId) }
    func upsertAsset(_ asset: AssetRecord) throws { inner.upsertAsset(asset) }
    func deleteAsset(_ localId: String) throws { inner.deleteAsset(localId) }
    func allAssetIds() throws -> [String] { inner.allAssetIds() }
    func assetsNeedingDelta(limit: Int) throws -> [AssetRecord] { inner.assetsNeedingDelta(limit: limit) }
    func asset(cloudId: String) throws -> AssetRecord? { inner.asset(cloudId: cloudId) }
    func resource(_ key: ResourceKey) throws -> ResourceRecord? { inner.resource(key) }
    func resources(of localId: String) throws -> [ResourceRecord] { inner.resources(of: localId) }
    func upsertResource(_ resource: ResourceRecord, preservingPendingAction: Bool) throws {
        inner.upsertResource(resource, preservingPendingAction: preservingPendingAction)
    }
    func deleteResource(_ key: ResourceKey) throws { inner.deleteResource(key) }
    func dueResources(state: ResourceState, now: Date, limit: Int, ownedBy: String?) throws -> [ResourceRecord] {
        inner.dueResources(state: state, now: now, limit: limit, ownedBy: ownedBy)
    }
    func claim(_ key: ResourceKey, owner: TransferOwner) throws -> ResourceRecord? { inner.claim(key, owner: owner) }
    func modifyIfOwned(_ key: ResourceKey, by expected: TransferOwner, exactLease: Bool,
                       _ change: (inout ResourceRecord) -> Void) throws -> Bool {
        inner.modifyIfOwned(key, by: expected, exactLease: exactLease, change)
    }
    func completeIfOwned(_ r: ResourceRecord, by expected: TransferOwner,
                         updateAsset: (inout AssetRecord) -> Void) throws -> Bool {
        inner.completeIfOwned(r, by: expected, updateAsset: updateAsset)
    }
    func resourcesWithPendingAction() throws -> [ResourceRecord] { inner.resourcesWithPendingAction() }
    func rekey(_ oldId: String, to newId: String, now: Date) throws -> Bool { inner.rekey(oldId, to: newId, now: now) }
    func rekeyFolding(_ oldId: String, to newId: String, now: Date) throws -> [String]? {
        inner.rekeyFolding(oldId, to: newId, now: now)
    }
    func completePendingRekey(_ oldId: String, to newId: String, now: Date) throws -> CompletedRekey? {
        inner.completePendingRekey(oldId, to: newId, now: now)
    }
    func addPendingRekey(_ p: PendingRekey) throws { inner.addPendingRekey(p) }
    func removePendingRekey(oldId: String, newId: String) throws -> Bool { inner.removePendingRekey(oldId: oldId, newId: newId) }
    func updatePendingRekeySnapshot(oldId: String, newId: String, snapshot: AssetSnapshot) throws -> Bool {
        inner.updatePendingRekeySnapshot(oldId: oldId, newId: newId, snapshot: snapshot)
    }
    func referencedStagedFiles() throws -> Set<String> { inner.referencedStagedFiles() }
    func ownedResources(kind: TransferOwner.Kind) throws -> [ResourceRecord] { inner.ownedResources(kind: kind) }
    func resourceCounts() throws -> [ResourceState: Int] { inner.resourceCounts() }
    func value(forKey key: String) throws -> Data? { inner.value(forKey: key) }
    func setValue(_ value: Data?, forKey key: String) throws { inner.setValue(value, forKey: key) }
    func updateValue(forKey key: String, _ change: (Data?) throws -> Data?) throws {
        try inner.updateValue(forKey: key, change)
    }
    func retargetPendingRekey(oldId: String, from expected: String, to newId: String, snapshot: AssetSnapshot?,
                              now: Date) throws -> RetargetOutcome {
        inner.retargetPendingRekey(oldId: oldId, from: expected, to: newId, snapshot: snapshot, now: now)
    }
    func appendHistory(_ entry: HistoryEntry) throws { inner.appendHistory(entry) }
    func history(limit: Int) throws -> [HistoryEntry] { inner.history(limit: limit) }
    func pruneHistory(keep: Int) throws { inner.pruneHistory(keep: keep) }
}

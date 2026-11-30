import CSQLite
import Foundation
import XCTest
@testable import GalleryCore

/// The same contract tests run against both store implementations.
class StateStoreContract: XCTestCase {
    func makeStore() throws -> StateStore { InMemoryStateStore() }

    func testAssetsResourcesAndDueOrder() throws {
        let s = try makeStore()
        let t0 = Date(timeIntervalSince1970: 1000)
        var a = AssetRecord(localId: "A/L0/001", mediaKind: .photo, updatedAt: t0)
        a.cloudId = "C1"
        a.albums = ["Дача"]
        try s.upsertAsset(a)
        XCTAssertEqual(try s.asset("A/L0/001"), a)
        XCTAssertEqual(try s.asset(cloudId: "C1")?.localId, "A/L0/001")
        XCTAssertNil(try s.asset(cloudId: "nope"))

        var live = ResourceRecord(localId: "A/L0/001", role: .liveMovie, resourceType: 9, uti: nil, originalFilename: "a.mov",
                                  updatedAt: t0)
        var orig = ResourceRecord(localId: "A/L0/001", role: .original, resourceType: 1, uti: "public.heic",
                                  originalFilename: "a.heic", updatedAt: t0.addingTimeInterval(5))
        try s.upsertResource(live)
        try s.upsertResource(orig)
        XCTAssertEqual(try s.resources(of: "A/L0/001").map(\.role), [.original, .liveMovie])
        XCTAssertEqual(try s.dueResources(state: .discovered, now: t0, limit: 10).map(\.role), [.original, .liveMovie],
                       "originals first")
        live.nextAttemptAt = t0.addingTimeInterval(60)
        try s.upsertResource(live)
        XCTAssertEqual(try s.dueResources(state: .discovered, now: t0, limit: 10).map(\.role), [.original])
        orig.owner = TransferOwner(kind: .backgroundTask, id: "7")
        try s.upsertResource(orig)
        XCTAssertTrue(try s.dueResources(state: .discovered, now: t0, limit: 10).isEmpty, "owned resources are not due")
        XCTAssertEqual(try s.ownedResources(kind: .backgroundTask).map(\.role), [.original])
        XCTAssertEqual(try s.resourceCounts()[.discovered], 2)

        var b = AssetRecord(localId: "B", mediaKind: .video, updatedAt: t0)
        b.linked = true
        b.favorite = true
        try s.upsertAsset(b)
        XCTAssertEqual(try s.assetsNeedingDelta(limit: 10).map(\.localId), ["B"])
        XCTAssertEqual(try s.allAssetIds(), ["A/L0/001", "B"])
        try s.deleteAsset("A/L0/001")
        XCTAssertTrue(try s.resources(of: "A/L0/001").isEmpty)
        XCTAssertNil(try s.asset("A/L0/001"))
    }

    func testClaimsAreExclusive() throws {
        let s = try makeStore()
        let r = ResourceRecord(localId: "C", role: .original, resourceType: 1, uti: nil, originalFilename: "c",
                               state: .ready, updatedAt: Date(timeIntervalSince1970: 0))
        try s.upsertResource(r)
        let a = TransferOwner(kind: .foreground, id: "run-a", since: Date())
        let b = TransferOwner(kind: .extensionJob, id: "C#original", since: Date())
        XCTAssertNotNil(try s.claim(r.key, owner: a))
        XCTAssertNotNil(try s.claim(r.key, owner: TransferOwner(kind: .foreground, id: "run-a", since: Date())), "re-claim renews")
        XCTAssertNil(try s.claim(r.key, owner: b))
        XCTAssertTrue(try s.dueResources(state: .ready, now: Date(), limit: 5).isEmpty)
        XCTAssertEqual(try s.dueResources(state: .ready, now: Date(), limit: 5, ownedBy: "run-a").count, 1)
        var pending = try XCTUnwrap(try s.resource(r.key))
        pending.pendingAction = .remove
        pending.stagedFile = "x.jpg"
        try s.upsertResource(pending)
        XCTAssertEqual(try s.resourcesWithPendingAction().map(\.key), [r.key])
        XCTAssertEqual(try s.referencedStagedFiles(), ["x.jpg"])
    }

    func testStaleWritesKeepAPendingActionRecordedMeanwhile() throws {
        let s = try makeStore()
        let stale = ResourceRecord(localId: "E", role: .edited, resourceType: 5, uti: nil, originalFilename: "e",
                                   state: .uploading, updatedAt: Date())
        try s.upsertResource(stale)
        var merged = stale
        merged.pendingAction = .restart(signature: "2")
        try s.upsertResource(merged, preservingPendingAction: false) // the merge (other process)
        var engineWrite = stale // an older snapshot written after a long upload step
        engineWrite.uploadOffset = 10
        try s.upsertResource(engineWrite)
        XCTAssertEqual(try s.resource(stale.key)?.pendingAction, .restart(signature: "2"))
        XCTAssertEqual(try s.resource(stale.key)?.uploadOffset, 10)
        var applied = try XCTUnwrap(try s.resource(stale.key))
        applied.pendingAction = nil
        try s.upsertResource(applied, preservingPendingAction: false)
        XCTAssertNil(try s.resource(stale.key)?.pendingAction)
    }

    /// Codex follow-up: folding a destination and moving are one atomic step — if the old
    /// record is owned, the destination is not deleted.
    func testRekeyFoldingIsAllOrNothing() throws {
        let s = try makeStore()
        var old = AssetRecord(localId: "OLD", mediaKind: .photo, updatedAt: Date())
        old.linked = true
        try s.upsertAsset(old)
        var oldRes = ResourceRecord(localId: "OLD", role: .original, resourceType: 1, uti: nil, originalFilename: "o",
                                    state: .uploading, updatedAt: Date())
        oldRes.owner = TransferOwner(kind: .foreground, id: "run", since: Date())
        try s.upsertResource(oldRes)
        try s.upsertAsset(AssetRecord(localId: "NEW", mediaKind: .photo, updatedAt: Date()))
        var newRes = ResourceRecord(localId: "NEW", role: .original, resourceType: 1, uti: nil, originalFilename: "n",
                                    state: .hashed, updatedAt: Date())
        newRes.stagedFile = "n.heic"
        try s.upsertResource(newRes)
        XCTAssertNil(try s.rekeyFolding("OLD", to: "NEW", now: Date()), "old owned: nothing changes")
        XCTAssertNotNil(try s.asset("NEW"))
        XCTAssertNotNil(try s.resource(newRes.key))
        oldRes.owner = nil
        try s.upsertResource(oldRes)
        XCTAssertEqual(try s.rekeyFolding("OLD", to: "NEW", now: Date()), ["n.heic"])
        XCTAssertEqual(try s.asset("NEW")?.replacesLocalId, "OLD")
        XCTAssertEqual(try s.resource(newRes.key)?.originalFilename, "o", "the old record's resource took the key")
        XCTAssertNil(try s.asset("OLD"))
        // A linked destination is never folded.
        try s.upsertAsset({ var a = AssetRecord(localId: "X", mediaKind: .photo, updatedAt: Date()); a.linked = true; return a }())
        try s.upsertAsset({ var a = AssetRecord(localId: "Y", mediaKind: .photo, updatedAt: Date()); a.linked = true; return a }())
        XCTAssertNil(try s.rekeyFolding("X", to: "Y", now: Date()))
    }

    func testPendingRekeyCompletionIsAtomicAndConsumesTheRow() throws {
        let s = try makeStore()
        var a = AssetRecord(localId: "PO", mediaKind: .photo, updatedAt: Date())
        a.linked = true
        try s.upsertAsset(a)
        try s.upsertResource(ResourceRecord(localId: "PO", role: .original, resourceType: 1, uti: nil,
                                            originalFilename: "p", state: .done, updatedAt: Date()))
        let snap1 = AssetSnapshot(localId: "PN", mediaKind: .photo, resources: [])
        var snap2 = snap1
        snap2.favorite = true
        try s.addPendingRekey(PendingRekey(oldId: "PO", newId: "PN", snapshot: snap1))
        XCTAssertTrue(try s.updatePendingRekeySnapshot(oldId: "PO", newId: "PN", snapshot: snap2))
        let done = try XCTUnwrap(try s.completePendingRekey("PO", to: "PN", now: Date()))
        XCTAssertEqual(done.snapshot, snap2, "the latest row snapshot")
        XCTAssertEqual(try s.asset("PN")?.replacesLocalId, "PO")
        XCTAssertNotNil(try s.resource(ResourceKey(localId: "PN", role: .original)))
        XCTAssertFalse(try s.updatePendingRekeySnapshot(oldId: "PO", newId: "PN", snapshot: snap1),
                       "a completed row refuses later snapshot updates")
        XCTAssertNil(try s.completePendingRekey("PO", to: "PN", now: Date()), "completes once")
    }

    /// Codex follow-up v9: a stale completion (lost claim) writes neither resource nor asset.
    func testCompleteIfOwnedIsAllOrNothing() throws {
        let s = try makeStore()
        try s.upsertAsset(AssetRecord(localId: "CO", mediaKind: .photo, updatedAt: Date()))
        var r = ResourceRecord(localId: "CO", role: .original, resourceType: 1, uti: nil, originalFilename: "c",
                               state: .uploading, updatedAt: Date())
        r.owner = TransferOwner(kind: .extensionJob, id: "job-new", since: Date())
        try s.upsertResource(r)
        var done = r
        done.state = .done
        done.owner = nil
        let stale = TransferOwner(kind: .foreground, id: "run-old")
        XCTAssertFalse(try s.completeIfOwned(done, by: stale) { $0.linked = true; $0.mediaId = 99 })
        XCTAssertEqual(try s.asset("CO")?.linked, false)
        XCTAssertEqual(try s.resource(r.key)?.state, .uploading)
        XCTAssertTrue(try s.completeIfOwned(done, by: TransferOwner(kind: .extensionJob, id: "job-new")) {
            $0.linked = true; $0.mediaId = 7
        })
        XCTAssertEqual(try s.asset("CO")?.mediaId, 7)
        XCTAssertEqual(try s.resource(r.key)?.state, .done)
    }

    func testKeyValueAndHistory() throws {
        let s = try makeStore()
        try s.setCodable("ptok:abc", forKey: StoreKey.syncCursor)
        XCTAssertEqual(try s.codable(String.self, forKey: StoreKey.syncCursor), "ptok:abc")
        try s.setValue(nil, forKey: StoreKey.syncCursor)
        XCTAssertNil(try s.value(forKey: StoreKey.syncCursor))
        for i in 0..<10 {
            try s.appendHistory(HistoryEntry(at: Date(timeIntervalSince1970: Double(i)), kind: .info, message: "m\(i)"))
        }
        XCTAssertEqual(try s.history(limit: 3).map(\.message), ["m9", "m8", "m7"])
        try s.pruneHistory(keep: 4)
        XCTAssertEqual(try s.history(limit: 100).count, 4)
    }
}

final class InMemoryStoreTests: StateStoreContract {}

final class SQLiteStoreTests: StateStoreContract {
    var dir: URL!
    override func setUpWithError() throws {
        dir = FileManager.default.temporaryDirectory.appendingPathComponent("sqlite-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    }
    override func tearDown() { try? FileManager.default.removeItem(at: dir) }
    override func makeStore() throws -> StateStore { try SQLiteStateStore(path: dir.appendingPathComponent("s.sqlite").path) }

    func testConcurrentWritesDuringDeleteTransactionsAreNotLost() throws {
        let s = try SQLiteStateStore(path: dir.appendingPathComponent("c.sqlite").path)
        for i in 0..<50 {
            try s.upsertAsset(AssetRecord(localId: "del\(i)", mediaKind: .photo, updatedAt: Date()))
        }
        DispatchQueue.concurrentPerform(iterations: 100) { i in
            if i % 2 == 0 {
                try? s.deleteAsset("del\(i / 2)")
            } else {
                try? s.upsertAsset(AssetRecord(localId: "keep\(i)", mediaKind: .photo, updatedAt: Date()))
            }
        }
        let ids = try s.allAssetIds()
        XCTAssertEqual(ids.filter { $0.hasPrefix("keep") }.count, 50)
        XCTAssertEqual(ids.filter { $0.hasPrefix("del") }.count, 0)
    }

    /// Finding 91: app and extension (two connections) add pending re-keys concurrently; none
    /// is lost, and removal only drops the pair it names.
    func testPendingRekeyQueueIsAtomicAcrossConnections() throws {
        let path = dir.appendingPathComponent("rk.sqlite").path
        let app = try SQLiteStateStore(path: path)
        let ext = try SQLiteStateStore(path: path)
        DispatchQueue.concurrentPerform(iterations: 40) { i in
            let store: StateStore = i % 2 == 0 ? app : ext
            try? store.addPendingRekey(PendingRekey(oldId: "old\(i)", newId: "new\(i)", snapshot: nil))
        }
        XCTAssertEqual(try app.pendingRekeys().count, 40)
        try ext.addPendingRekey(PendingRekey(oldId: "old1", newId: "newer1", snapshot: nil))
        XCTAssertFalse(try app.removePendingRekey(oldId: "old1", newId: "new1"), "stale removal: newer destination stays")
        XCTAssertEqual(try app.pendingRekeys().first { $0.oldId == "old1" }?.newId, "newer1")
        XCTAssertTrue(try app.removePendingRekey(oldId: "old1", newId: "newer1"))
        XCTAssertNil(try ext.pendingRekeys().first { $0.oldId == "old1" })
    }

    func testVersionOneDatabaseIsMigratedWithItsLegacyQueue() throws {
        let path = dir.appendingPathComponent("v1.sqlite").path
        let v1 = try SQLiteStateStore(path: path)
        // Simulate a v1 file: the queue lived in kv, there was no pending_rekeys table.
        try v1.setCodable([["old-a", "new-a"], ["old-b", "new-b"]], forKey: "sync.pendingRekeys")
        var db: OpaquePointer?
        _ = path.withCString { sqlite3_open($0, &db) }
        sqlite3_exec(db, "DROP TABLE pending_rekeys; PRAGMA user_version = 1;", nil, nil, nil)
        sqlite3_close(db)
        let reopened = try SQLiteStateStore(path: path)
        XCTAssertEqual(try reopened.pendingRekeys().map { [$0.oldId, $0.newId] }, [["old-a", "new-a"], ["old-b", "new-b"]])
        XCTAssertNil(try reopened.value(forKey: "sync.pendingRekeys"))
        try reopened.addPendingRekey(PendingRekey(oldId: "c", newId: "d", snapshot: nil))
        XCTAssertEqual(try reopened.pendingRekeys().count, 3)
    }

    func testReopeningKeepsStateAndTwoConnectionsSeeEachOther() throws {
        let path = dir.appendingPathComponent("shared.sqlite").path
        let app = try SQLiteStateStore(path: path)
        let ext = try SQLiteStateStore(path: path) // the upload extension opens the same file
        try app.upsertAsset(AssetRecord(localId: "X", mediaKind: .photo, updatedAt: Date()))
        XCTAssertNotNil(try ext.asset("X"))
        var r = ResourceRecord(localId: "X", role: .original, resourceType: 1, uti: nil, originalFilename: "x",
                               state: .uploading, updatedAt: Date())
        r.uploadToken = "tok"
        r.nextAttemptAt = .distantPast
        try ext.upsertResource(r)
        XCTAssertEqual(try app.dueResources(state: .uploading, now: Date(), limit: 5).first?.uploadToken, "tok")
        let reopened = try SQLiteStateStore(path: path)
        XCTAssertEqual(try reopened.resource(r.key)?.uploadToken, "tok")
    }
}

final class PolicyTests: XCTestCase {
    func testConstraints() {
        var s = BackupSettings()
        let wifi = DeviceConditions(network: .wifiOrWired)
        let cell = DeviceConditions(network: .cellular)
        XCTAssertEqual(TransferPolicy.evaluate(s, wifi), .allowed)
        XCTAssertEqual(TransferPolicy.evaluate(s, cell), .blocked("waitingForWifi"))
        XCTAssertEqual(TransferPolicy.evaluate(s, DeviceConditions(network: .none)), .blocked("offline"))
        s.allowCellular = true
        XCTAssertEqual(TransferPolicy.evaluate(s, cell), .allowed)
        XCTAssertEqual(TransferPolicy.evaluate(s, cell, isVideo: true), .blocked("waitingForWifiVideo"))
        XCTAssertEqual(TransferPolicy.evaluate(s, DeviceConditions(network: .cellular, lowDataMode: true)), .blocked("lowDataMode"))
        XCTAssertEqual(TransferPolicy.evaluate(s, DeviceConditions(network: .wifiOrWired, lowDataMode: true)), .blocked("lowDataMode"))
        XCTAssertEqual(TransferPolicy.evaluate(s, DeviceConditions(network: .wifiOrWired, lowPowerMode: true)),
                       .blocked("lowPowerMode"))
        s.allowInLowPowerMode = true
        XCTAssertEqual(TransferPolicy.evaluate(s, DeviceConditions(network: .wifiOrWired, lowPowerMode: true)), .allowed)
        s.requireCharging = true
        XCTAssertEqual(TransferPolicy.evaluate(s, wifi), .blocked("waitingForPower"))
        XCTAssertEqual(TransferPolicy.evaluate(s, DeviceConditions(network: .wifiOrWired, charging: true)), .allowed)
        s.backupEnabled = false
        XCTAssertEqual(TransferPolicy.evaluate(s, wifi), .blocked("paused"))
        var icloud = BackupSettings(); icloud.allowICloudDownload = false
        XCTAssertFalse(TransferPolicy.iCloudDownloadAllowed(icloud, wifi))
        XCTAssertTrue(TransferPolicy.iCloudDownloadAllowed(BackupSettings(), wifi))
    }

    func testSettingsDecodeWithMissingKeys() throws {
        let s = try JSONDecoder().decode(BackupSettings.self, from: Data(#"{"allowCellular":true}"#.utf8))
        XCTAssertTrue(s.allowCellular)
        XCTAssertTrue(s.includeVideos)
        let round = try JSONDecoder().decode(BackupSettings.self, from: JSONEncoder().encode(s))
        XCTAssertEqual(round, s)
        var albums = BackupSettings(); albums.albumSelection = .albums(["a", "b"])
        XCTAssertEqual(try JSONDecoder().decode(BackupSettings.self, from: JSONEncoder().encode(albums)), albums)
    }
}

final class PeopleLinkingTests: XCTestCase {
    let people = [PersonSummary(id: 5, name: "Мария"), PersonSummary(id: 6, name: "Ivan Petrov"),
                  PersonSummary(id: 7, name: "Anna"), PersonSummary(id: 8, name: "Hidden", hidden: true)]
    let contacts = [ContactCandidate(id: "c1", givenName: "Мария", familyName: "", hasThumbnail: true),
                    ContactCandidate(id: "c2", givenName: "ivan", familyName: "PETROV", hasThumbnail: false),
                    ContactCandidate(id: "c3", givenName: "Anna", familyName: "A", hasThumbnail: true),
                    ContactCandidate(id: "c4", givenName: "Anna", familyName: "B", hasThumbnail: true),
                    ContactCandidate(id: "c5", givenName: "Hidden", familyName: "", hasThumbnail: true)]

    func testNameMatchesSkipAmbiguousHiddenAndLinked() {
        let p = PeopleLinking.proposals(people: people, contacts: contacts, existingLinks: [:], deviceId: 3)
        XCTAssertEqual(p.map(\.id), ["5/c1", "6/c2"])
        XCTAssertEqual(p.first { $0.personId == 6 }?.score, 0.9)
        let linked = PeopleLinking.proposals(people: people, contacts: contacts,
                                             existingLinks: [5: [PersonLink(source: .contact, externalId: "c1", deviceId: 3, label: nil)]],
                                             deviceId: 3)
        XCTAssertEqual(linked.map(\.id), ["6/c2"])
        let dismissed = PeopleLinking.proposals(people: people, contacts: contacts, existingLinks: [:], deviceId: 3,
                                                dismissed: ["5/c1"])
        XCTAssertEqual(dismissed.map(\.id), ["6/c2"])
    }

    func testServerProposalsWinAndUnknownContactsAreDropped() {
        let server = [ContactMatchProposal(personId: 7, externalId: "c4", score: 0.97),
                      ContactMatchProposal(personId: 5, externalId: "gone", score: 0.99)]
        let p = PeopleLinking.proposals(people: people, contacts: contacts, existingLinks: [:], deviceId: 3,
                                        serverProposals: server)
        XCTAssertEqual(p.first?.id, "7/c4")
        XCTAssertEqual(p.first?.origin, .server)
        XCTAssertTrue(p.contains { $0.id == "5/c1" && $0.origin == .nameMatch })
    }

    func testLinksAndNormalisation() throws {
        let c = PeopleLinking.contactLink(contacts[1], deviceId: 3)
        XCTAssertEqual(c, PersonLink(source: .contact, externalId: "c2", deviceId: 3, label: "ivan PETROV"))
        let a = PeopleLinking.albumLink(AlbumRef(id: "B84E/L0/040", title: "Маша"), deviceId: 3)
        let json = String(decoding: try Wire.encoder().encode(a), as: UTF8.self)
        XCTAssertEqual(json, #"{"device_id":3,"external_id":"B84E/L0/040","label":"Маша","source":"album"}"#)
        XCTAssertEqual(PeopleLinking.normalize("  Пётр  Ильич-Чайковский "), PeopleLinking.normalize("петр ильич чайковский"))
    }
}

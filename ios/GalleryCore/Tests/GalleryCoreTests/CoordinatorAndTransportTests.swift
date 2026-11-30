import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif
import XCTest
@testable import GalleryCore

/// Scripted library: returns the next result on each scan.
final class ScriptedScanner: LibraryScanner, @unchecked Sendable {
    var results: [ScanResult]
    var seenCursors: [String?] = []
    init(_ r: [ScanResult]) { results = r }
    func scan(since cursor: String?, allowFull: Bool) async throws -> ScanResult {
        seenCursors.append(cursor)
        return results.isEmpty ? .changes(deleted: [], upserted: [], cursor: cursor ?? "") : results.removeFirst()
    }
}

final class SyncCoordinatorTests: XCTestCase {
    func snap(_ id: String, albums: [AlbumRef] = [], favorite: Bool = false, roles: [ResourceRole] = [.original]) -> AssetSnapshot {
        AssetSnapshot(localId: id, mediaKind: .photo, favorite: favorite, albums: albums,
                      creationDate: Date(timeIntervalSince1970: 1_700_000_000), modificationDate: Date(timeIntervalSince1970: 1),
                      resources: roles.map { ResourceDescriptor(role: $0, resourceType: 1, uti: nil, originalFilename: "IMG_\(id).HEIC") })
    }

    func testFullCycleUploadsThenSendsLaterChangesAsDeltas() async throws {
        let h = try Harness()
        for (id, size) in [("A", 1500), ("B", 700)] {
            h.exporter.set(ResourceKey(localId: id, role: .original), Bytes.make(size, seed: UInt64(size)))
        }
        h.exporter.set(ResourceKey(localId: "A", role: .edited), Bytes.make(900, seed: 5))
        let camera = AlbumRef(id: "alb1", title: "Camera")
        let scanner = ScriptedScanner([
            .full(snapshots: [snap("A", albums: [camera], roles: [.original, .edited]), snap("B")], fullAccess: true,
                  cursor: "ptok:1"),
            // Later: A favourited and moved to another album, edit reverted; B deleted.
            .changes(deleted: ["B"], upserted: [snap("A", albums: [AlbumRef(id: "alb2", title: "Дача")], favorite: true)],
                     cursor: "ptok:2"),
        ])
        var cfg = UploadConfig()
        cfg.chunkSize = 1000
        let c = h.clock
        let coord = SyncCoordinator(api: h.client, store: h.store, staging: h.staging, scanner: scanner, exporter: h.exporter,
                                    config: cfg, now: { c.now })
        let r1 = try await coord.runCycle(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertNil(r1.stopReason)
        XCTAssertEqual(r1.uploaded, 3)
        XCTAssertEqual(h.fake.storedCursor, "ptok:1")
        XCTAssertEqual(try h.store.codable(String.self, forKey: StoreKey.syncCursor), "ptok:1")

        let r2 = try await coord.runCycle(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(scanner.seenCursors, [nil, "ptok:1"])
        XCTAssertEqual(r2.deltasSent, 1) // A's delta; B's deletion is not propagated (rules + settings)
        let delta = try XCTUnwrap((h.fake.syncCalls.last?["assets"] as? [[String: Any]])?.first)
        XCTAssertEqual(delta["local_id"] as? String, "A")
        XCTAssertEqual(delta["favorite"] as? Bool, true)
        XCTAssertEqual(delta["albums"] as? [String], ["Дача"])
        XCTAssertEqual(delta["edited"] as? Bool, false)
        XCTAssertEqual(h.fake.storedCursor, "ptok:2")
        XCTAssertNil(try h.store.asset("B"), "deleted on the phone, forgotten locally, server untouched")
        XCTAssertEqual(try coord.status().done, 1) // A original; B forgotten, A edited dropped on revert
    }

    func testCyclesDoNotOverlap() async throws {
        let h = try Harness()
        final class Gate: LibraryScanner, @unchecked Sendable {
            let entered = DispatchSemaphore(value: 0)
            let release = DispatchSemaphore(value: 0)
            func scan(since cursor: String?, allowFull: Bool) async throws -> ScanResult {
                entered.signal()
                await withCheckedContinuation { c in DispatchQueue.global().async { self.release.wait(); c.resume() } }
                return .changes(deleted: [], upserted: [], cursor: "c")
            }
        }
        let gate = Gate()
        let coord = SyncCoordinator(api: h.client, store: h.store, staging: h.staging, scanner: gate, exporter: h.exporter)
        let first = Task { try await coord.runCycle(mode: .foreground, allowNetworkDownload: false, shouldContinue: { true }) }
        await withCheckedContinuation { c in DispatchQueue.global().async { gate.entered.wait(); c.resume() } }
        let second = try await coord.runCycle(mode: .prepareOnly, allowNetworkDownload: false, shouldContinue: { true })
        XCTAssertEqual(second.stopReason, SyncCoordinator.busy)
        gate.release.signal()
        let r1 = try await first.value
        XCTAssertNil(r1.stopReason)
    }

    func testFailingSyncAssetsDoesNotBlockUploads() async throws {
        let h = try Harness()
        h.exporter.set(ResourceKey(localId: "N", role: .original), Bytes.make(100, seed: 3))
        h.fake.failSyncAssets = (403, "scope_missing")
        let coord = SyncCoordinator(api: h.client, store: h.store, staging: h.staging,
                                    scanner: ScriptedScanner([.full(snapshots: [snap("N")], fullAccess: true, cursor: "c1")]),
                                    exporter: h.exporter)
        let r = try await coord.runCycle(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(r.uploaded, 1)
        XCTAssertNotNil(r.deltaError)
    }

    func testHousekeepingRemovesOrphanedStagingFiles() async throws {
        let h = try Harness()
        try Data([1]).write(to: h.staging.url("orphan.heic"))
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSinceNow: -7200)],
                                              ofItemAtPath: h.staging.url("orphan.heic").path)
        try Data([3]).write(to: h.staging.url("just-published.heic")) // reference being committed
        let young = h.staging.temporaryName(for: "x.heic")
        try Data([2]).write(to: h.staging.url(young))
        let coord = SyncCoordinator(api: h.client, store: h.store, staging: h.staging, scanner: ScriptedScanner([]),
                                    exporter: h.exporter)
        try coord.housekeeping()
        XCTAssertFalse(h.staging.exists("orphan.heic"))
        XCTAssertTrue(h.staging.exists(young), "another process may still be exporting it")
        XCTAssertTrue(h.staging.exists("just-published.heic"), "a fresh export awaiting its database reference")
    }

    func testRuleChangeFromTheServerReachesExclusions() async throws {
        let h = try Harness()
        h.exporter.set(ResourceKey(localId: "S", role: .original), Bytes.make(100, seed: 1))
        h.fake.syncRules["screenshots"] = "exclude"
        var shot = snap("S")
        shot.isScreenshot = true
        let coord = SyncCoordinator(api: h.client, store: h.store, staging: h.staging,
                                    scanner: ScriptedScanner([.full(snapshots: [shot], fullAccess: true, cursor: "c")]),
                                    exporter: h.exporter)
        _ = try await coord.runCycle(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(try h.res("S").state, .excluded)
        h.fake.syncRules["screenshots"] = "tag"
        _ = try await coord.runCycle(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(try h.res("S").state, .done)
        XCTAssertEqual(h.fake.links.last?["screenshot"] as? Bool, true)
    }
}

/// URLProtocol stub for exercising `URLSessionTransport` (FoundationNetworking on Linux).
final class StubProtocol: URLProtocol {
    nonisolated(unsafe) static var handler: ((URLRequest, Data) -> (Int, [String: String], Data))?
    nonisolated(unsafe) static var lastRequest: URLRequest?
    nonisolated(unsafe) static var lastBody = Data()

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        var body = request.httpBody ?? Data()
        if body.isEmpty, let stream = request.httpBodyStream {
            stream.open()
            var buf = [UInt8](repeating: 0, count: 4096)
            while stream.hasBytesAvailable {
                let n = stream.read(&buf, maxLength: buf.count)
                if n <= 0 { break }
                body.append(buf, count: n)
            }
            stream.close()
        }
        StubProtocol.lastRequest = request
        StubProtocol.lastBody = body
        let (status, headers, data) = StubProtocol.handler?(request, body) ?? (500, [:], Data())
        let resp = HTTPURLResponse(url: request.url!, statusCode: status, httpVersion: "HTTP/1.1", headerFields: headers)!
        client?.urlProtocol(self, didReceive: resp, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}

final class URLSessionTransportTests: XCTestCase {
    func testHeadersBodyAndResponseMapping() async throws {
        let cfg = URLSessionTransport.defaultConfiguration()
        cfg.protocolClasses = [StubProtocol.self]
        let t = URLSessionTransport(configuration: cfg)
        StubProtocol.handler = { _, body in (204, ["Upload-Offset": String(body.count), "DPoP-Nonce": "n1"], Data()) }
        let o = try ServerOrigin.parse("https://photos.example.org")
        var req = GalleryClient.backgroundPatchRequest(origin: o, id: 901, token: "tok", offset: 0, length: 5)
        req.body = Data("hello".utf8)
        let resp = try await t.send(req)
        XCTAssertEqual(resp.status, 204)
        XCTAssertEqual(resp.header("upload-offset"), "5")
        XCTAssertEqual(resp.header("DPOP-NONCE"), "n1")
        XCTAssertEqual(StubProtocol.lastRequest?.httpMethod, "PATCH")
        XCTAssertEqual(StubProtocol.lastRequest?.value(forHTTPHeaderField: "Upload-Token"), "tok")
        XCTAssertEqual(StubProtocol.lastRequest?.value(forHTTPHeaderField: "Content-Type"), "application/offset+octet-stream")
        XCTAssertEqual(StubProtocol.lastBody, Data("hello".utf8))
        XCTAssertEqual(try GalleryClient.interpretPatch(resp), 5)
    }
}

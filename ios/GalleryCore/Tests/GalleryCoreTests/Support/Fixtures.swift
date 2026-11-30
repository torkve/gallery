import Foundation
import XCTest
@testable import GalleryCore

/// Resource bytes by key; written to the destination file like PHAssetResourceManager would.
final class MemoryExporter: ResourceExporter, @unchecked Sendable {
    private let lock = NSLock()
    var files: [String: Data] = [:]
    var exports = 0
    var needsNetwork = Set<String>()
    var onExport: ((ResourceRecord) -> Void)?

    func set(_ key: ResourceKey, _ data: Data?) { lock.lock(); files[key.id] = data; lock.unlock() }

    private func snapshot(_ id: String) -> (Data?, Bool, ((ResourceRecord) -> Void)?) {
        lock.lock(); defer { lock.unlock() }
        exports += 1
        return (files[id], needsNetwork.contains(id), onExport)
    }

    func export(_ resource: ResourceRecord, to destination: URL, allowNetwork: Bool,
                progress: @escaping @Sendable (Double) -> Void) async throws {
        let (data, cloud, hook) = snapshot(resource.key.id)
        hook?(resource)
        if cloud && !allowNetwork { throw ExportError.needsNetwork }
        guard let data else { throw ExportError.notFound }
        try data.write(to: destination)
        progress(1)
    }
}

/// Deterministic pseudo-random bytes.
struct Bytes {
    static func make(_ n: Int, seed: UInt64) -> Data {
        var x = seed &* 6364136223846793005 &+ 1442695040888963407
        var out = Data(capacity: n)
        for _ in 0..<n {
            x = x &* 6364136223846793005 &+ 1442695040888963407
            out.append(UInt8(truncatingIfNeeded: x >> 33))
        }
        return out
    }
}

/// Parent of every harness directory of this test process, removed when the process
/// exits: a harness that is never deallocated (a retained closure, a crashed test) must
/// not leave its state database behind in the temp directory.
private func harnessRootPath() -> String {
    FileManager.default.temporaryDirectory
        .appendingPathComponent("gallerycore-tests-\(ProcessInfo.processInfo.processIdentifier)").path
}

private let harnessRoot: URL = {
    let url = URL(fileURLWithPath: harnessRootPath())
    try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    atexit { try? FileManager.default.removeItem(atPath: harnessRootPath()) }
    return url
}()

final class Harness {
    let fake = FakeGalleryServer()
    let key = SoftwareDeviceKey()
    let store: StateStore
    let staging: StagingArea
    let exporter = MemoryExporter()
    let clock = Clock()
    let dir: URL
    var client: GalleryClient!
    var seed: UInt64 = 1

    init(store: StateStore? = nil, dropping: Bool = true) throws {
        dir = harnessRoot.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        self.store = try store ?? SQLiteStateStore(path: dir.appendingPathComponent("state.sqlite").path)
        staging = try StagingArea(directory: dir.appendingPathComponent("staging"))
        fake.registerDevice(key.publicJwk)
        let c = clock
        fake.nowSeconds = { Int64(c.now.timeIntervalSince1970) }
        let transport: HTTPTransport = dropping ? DroppingTransport(inner: fake) : fake
        client = GalleryClient(origin: try ServerOrigin.parse(fake.origin), key: key, transport: transport,
                               now: { c.now })
    }

    deinit { try? FileManager.default.removeItem(at: dir) }

    func engine(chunk: Int = 1000, retries: Int = 3, staged: Int64 = 1 << 30) -> UploadEngine {
        var cfg = UploadConfig()
        cfg.chunkSize = chunk
        cfg.maxTransferRetries = retries
        cfg.maxStagedBytes = staged
        let c = clock
        return UploadEngine(api: client, store: store, staging: staging, exporter: exporter, config: cfg,
                            now: { c.now }, jitter: { 0 })
    }

    /// Seeds an asset with the given resources (all `discovered`) and returns their bytes.
    @discardableResult
    func addAsset(_ id: String, sizes: [ResourceRole: Int] = [.original: 3500], albums: [String] = ["Camera"],
                  favorite: Bool = false) throws -> [ResourceRole: Data] {
        var a = AssetRecord(localId: id, mediaKind: .photo, updatedAt: clock.now)
        a.albums = albums
        a.favorite = favorite
        a.creationDate = Date(timeIntervalSince1970: 1_715_938_200)
        a.timeZone = "Europe/Moscow"
        a.utcOffsetMin = 180
        try store.upsertAsset(a)
        var out: [ResourceRole: Data] = [:]
        for (role, size) in sizes {
            seed += 1
            let data = Bytes.make(size, seed: seed)
            out[role] = data
            let r = ResourceRecord(localId: id, role: role, resourceType: role == .liveMovie ? 9 : 1, uti: "public.jpeg",
                                   originalFilename: role == .liveMovie ? "IMG_\(id).MOV" : "IMG_\(id).JPG",
                                   updatedAt: clock.now)
            try store.upsertResource(r)
            exporter.set(r.key, data)
        }
        return out
    }

    func res(_ id: String, _ role: ResourceRole = .original) throws -> ResourceRecord {
        try XCTUnwrap(try store.resource(ResourceKey(localId: id, role: role)))
    }

    func serverBytes(_ data: Data) -> Data? { fake.upload(sha: Hashing.sha256Hex(data))?.bytes }
}

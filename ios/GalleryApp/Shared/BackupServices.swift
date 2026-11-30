// UNVERIFIED (needs Xcode): wiring of GalleryCore with the Apple implementations.
import Foundation
import GalleryCore

/// Everything a backup run needs, built from the pairing record. One instance per process
/// (app or upload extension); both open the same SQLite file and staging directory in the
/// app-group container.
final class BackupServices: @unchecked Sendable {
    let pairing: PairingRecord
    let key: DeviceSigningKey
    let client: GalleryClient
    let store: StateStore
    let staging: StagingArea
    let exporter: PhotoKitExporter
    let scanner: PhotoKitScanner
    let coordinator: SyncCoordinator
    let background: BackgroundTransferCoordinator
    let extensionPlanner: ExtensionJobPlanner

    init(pairing: PairingRecord, key: DeviceSigningKey, listener: UploadListener = NoListener()) throws {
        self.pairing = pairing
        self.key = key
        let store = try SQLiteStateStore(path: SharedFiles.databaseURL.path)
        let staging = try StagingArea(directory: SharedFiles.stagingURL)
        let client = GalleryClient(origin: pairing.origin, key: key, transport: URLSessionTransport())
        self.store = store
        self.staging = staging
        self.client = client
        exporter = PhotoKitExporter()
        scanner = PhotoKitScanner(store: store)
        coordinator = SyncCoordinator(api: client, store: store, staging: staging, scanner: scanner, exporter: exporter,
                                      listener: listener)
        background = BackgroundTransferCoordinator(origin: pairing.origin, store: store, staging: staging)
        extensionPlanner = ExtensionJobPlanner(origin: pairing.origin, store: store)
    }

    /// The services of the current pairing, or nil when the device is not paired or the
    /// Secure Enclave key is gone (restored to another device: pair again).
    static func load(listener: UploadListener = NoListener()) -> BackupServices? {
        guard let record = PairingStore.load(), let key = try? SecureEnclaveKey.load() else { return nil }
        return try? BackupServices(pairing: record, key: key, listener: listener)
    }

    /// Progress callbacks for engines created by `shared()` (the app installs its own).
    nonisolated(unsafe) static var defaultListener: UploadListener = NoListener()

    private static let cacheLock = NSLock()
    private static var cached: BackupServices?

    /// One shared instance per process (one SQLite connection, one token cache).
    static func shared() -> BackupServices? {
        cacheLock.lock()
        defer { cacheLock.unlock() }
        // Pairing changes always go through resetShared() (pair, unpair, revoke).
        if let c = cached { return c }
        cached = load(listener: defaultListener)
        return cached
    }

    static func resetShared() {
        cacheLock.lock()
        cached = nil
        cacheLock.unlock()
    }

    /// The PhotoKit upload extension may only be used when the paired server is the origin
    /// compiled into the extension's `BackgroundUploadURLBase`.
    var uploadExtensionAllowed: Bool {
        guard let compiled = AppConfig.uploadExtensionOrigin, let o = try? ServerOrigin.parse(compiled) else { return false }
        return o == pairing.origin
    }

    /// Removes every local trace of the pairing (after unpair or `device_revoked`). With
    /// `revoked`, the app tells the user at its next launch/activation that the server
    /// revoked the device (the upload extension may be the process that found out).
    static func wipeLocalState(revoked: Bool = false) {
        RevocationNotice.pending = revoked
        resetShared()
        SecureEnclaveKey.delete()
        PairingStore.clear()
        let fm = FileManager.default
        try? fm.removeItem(at: SharedFiles.databaseURL)
        try? fm.removeItem(at: URL(fileURLWithPath: SharedFiles.databaseURL.path + "-wal"))
        try? fm.removeItem(at: URL(fileURLWithPath: SharedFiles.databaseURL.path + "-shm"))
        try? fm.removeItem(at: SharedFiles.stagingURL)
    }
}

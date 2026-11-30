// UNVERIFIED (needs Xcode and a device): orchestration of PhotoKit, background sessions,
// BG tasks and the upload extension around GalleryCore.
import Foundation
import GalleryCore
import Photos
import UIKit

/// UI-facing state and the four background mechanisms of DESIGN.md §11.3:
/// (a) PhotoKit background resource upload extension (iOS 26.1+), (b) background
/// `URLSession` uploads, (c) `BGAppRefreshTask` / `BGProcessingTask`, (d) photo-library
/// change observation while the app runs.
@MainActor
final class BackupController: NSObject, ObservableObject, PHPhotoLibraryChangeObserver {
    static let shared = BackupController()

    @Published private(set) var pairing: PairingRecord?
    @Published private(set) var photoAccess: PhotoAccess.State = PhotoAccess.state
    @Published private(set) var status: BackupStatus?
    @Published private(set) var running = false
    @Published private(set) var currentItem: String?
    @Published private(set) var currentProgress: Double?
    @Published private(set) var blockedReason: String?
    @Published private(set) var lastError: String?
    @Published private(set) var revokedNotice = false
    @Published private(set) var uploadExtensionActive = false
    @Published var settings = BackupSettings()

    private var runTask: Task<Void, Never>?
    private var stopFlag = CancelFlag()
    private var changeDebounce: Task<Void, Never>?
    private var observing = false

    override private init() {
        // Before the first BackupServices.shared(): engines get the progress listener.
        BackupServices.defaultListener = ProgressListener()
        super.init()
        pairing = PairingStore.load()
        revokedNotice = RevocationNotice.pending
        if let s = services { settings = s.coordinator.settings }
        ConditionsMonitor.shared.onChange = { [weak self] in
            Task { @MainActor in self?.refreshBlockedReason() }
        }
    }

    var services: BackupServices? { BackupServices.shared() }

    // MARK: pairing

    enum PairingError: LocalizedError {
        case secureEnclave(String)
        case keyAlreadyRegistered
        /// `403`: the server refused the scopes of the code (its creator's role cannot grant
        /// them, PROTOCOL.md §3.1).
        case scopeRefused
        var errorDescription: String? {
            switch self {
            case .secureEnclave(let m): return String(format: NSLocalizedString("error.secureEnclave", comment: ""), m)
            case .keyAlreadyRegistered: return NSLocalizedString("error.keyAlreadyRegistered", comment: "")
            case .scopeRefused: return NSLocalizedString("pairing.forbidden", comment: "")
            }
        }
    }

    /// PROTOCOL.md §3.2: create the Secure Enclave key, `POST /devices/pair` with the nonce
    /// dance, store the pairing, then start backing up.
    func pair(_ payload: PairingPayload, deviceName: String) async throws {
        let key: SecureEnclaveKey
        do {
            key = try SecureEnclaveKey.create()
        } catch {
            throw PairingError.secureEnclave(String(describing: error))
        }
        let client = GalleryClient(origin: payload.server, key: key, transport: URLSessionTransport())
        let resp: PairDeviceResponse
        do {
            resp = try await client.pair(code: payload.code, deviceName: deviceName)
        } catch let e as ApiError where e.code == ErrorCode.alreadyExists {
            SecureEnclaveKey.delete() // a fresh key with a new code next time
            throw PairingError.keyAlreadyRegistered
        } catch let e as ApiError where e.code == ErrorCode.forbidden || e.code == ErrorCode.scopeMissing {
            SecureEnclaveKey.delete()
            throw PairingError.scopeRefused
        } catch {
            SecureEnclaveKey.delete()
            throw error
        }
        let record = PairingRecord(origin: payload.server, deviceId: resp.deviceId, deviceName: deviceName,
                                   scopes: resp.token.scopes, userDisplayName: resp.user.displayName, pairedAt: Date())
        try PairingStore.save(record)
        BackupServices.resetShared()
        pairing = record
        revokedNotice = false
        RevocationNotice.pending = false
        if let s = services { await s.client.setToken(resp.token) }
        await requestPhotoAccess()
        BackgroundTasks.schedule(settings: settings)
        runNow()
    }

    /// "Unpair": `DELETE /devices/self` (PROTOCOL.md §4.1, best effort; a device the server
    /// already revoked counts as told), then forget everything locally. Returns false when
    /// the server could not be told (the UI asks the user to remove the device in the browser).
    @discardableResult
    func unpair() async -> Bool {
        stopRun()
        var told = false
        if let s = services {
            do {
                try await s.client.unpairSelf()
                told = true
            } catch {
                told = false
            }
        }
        await forget()
        return told
    }

    private func forget() async {
        await BackgroundUploadSession.shared.cancelAll()
        setUploadExtension(enabled: false)
        BackgroundTasks.schedule(settings: { var s = BackupSettings(); s.backupEnabled = false; return s }())
        BackupServices.wipeLocalState()
        pairing = nil
        status = nil
        settings = BackupSettings()
    }

    func dismissRevokedNotice() {
        revokedNotice = false
        RevocationNotice.pending = false
    }

    /// `401 device_revoked` from any call (also the People screen): stop, forget the pairing
    /// and tell the user; nothing is retried with the dead key.
    func handleRevoked() async {
        stopRun()
        await forget()
        RevocationNotice.pending = true
        revokedNotice = true
    }

    // MARK: photo access

    func requestPhotoAccess() async {
        photoAccess = await PhotoAccess.request()
        startObserving()
        updateUploadExtension()
    }

    func presentLimitedPicker() {
        guard let root = UIApplication.shared.connectedScenes.compactMap({ ($0 as? UIWindowScene)?.keyWindow }).first?
            .rootViewController else { return }
        PHPhotoLibrary.shared().presentLimitedLibraryPicker(from: root)
    }

    private func startObserving() {
        guard !observing, photoAccess == .full || photoAccess == .limited else { return }
        PHPhotoLibrary.shared().register(self)
        observing = true
    }

    /// (d) Library changes while the app runs: debounce, then a cycle.
    nonisolated func photoLibraryDidChange(_ changeInstance: PHChange) {
        Task { @MainActor in
            self.changeDebounce?.cancel()
            self.changeDebounce = Task { @MainActor in
                try? await Task.sleep(nanoseconds: 5_000_000_000)
                if !Task.isCancelled { self.runNow() }
            }
        }
    }

    // MARK: settings

    func apply(_ new: BackupSettings) {
        let old = settings
        settings = new
        if let coordinator = services?.coordinator {
            // Re-evaluating exclusions decodes every record: not on the main thread.
            Task.detached { try? coordinator.updateSettings(new) }
        }
        let networkStricter = (old.allowCellular && !new.allowCellular)
            || (old.allowCellularForVideos && !new.allowCellularForVideos)
        if !new.backupEnabled || networkStricter {
            // Background tasks carry the network rules they were created with: cancel them
            // (their offsets are re-learned with HEAD) and, if still enabled, re-plan.
            Task { @MainActor in
                await BackgroundUploadSession.shared.cancelAll()
                if new.backupEnabled, let s = self.services {
                    await BackgroundUploadSession.shared.scheduleTransfers(services: s, settings: new)
                }
            }
        }
        if old != new && runTask != nil {
            // The running cycle captured the old settings: stop it and start again.
            stopRun()
            let previous = runTask
            Task { @MainActor in
                await previous?.value
                if self.settings.backupEnabled { self.runNow() }
            }
        }
        BackgroundTasks.schedule(settings: new)
        updateUploadExtension()
        refreshStatus()
        refreshBlockedReason()
    }

    // MARK: foreground runs

    func sceneBecameActive() {
        if pairing != nil && PairingStore.load() == nil {
            // The upload extension found the device revoked and wiped the pairing.
            BackupServices.resetShared()
            pairing = nil
            status = nil
            revokedNotice = RevocationNotice.pending
        }
        photoAccess = PhotoAccess.state
        startObserving()
        updateUploadExtension()
        refreshStatus()
        runNow()
    }

    /// Going to the background: stop the in-process run between steps and hand the
    /// remaining uploads to the background session (b).
    func sceneEnteredBackground() {
        let app = UIApplication.shared
        var bgID = UIBackgroundTaskIdentifier.invalid
        func end() {
            if bgID != .invalid { app.endBackgroundTask(bgID); bgID = .invalid }
        }
        bgID = app.beginBackgroundTask(withName: "gallery.handoff") { end() }
        stopFlag.cancel()
        let running = runTask
        Task { @MainActor in
            await running?.value
            if let s = self.services {
                await BackgroundUploadSession.shared.scheduleTransfers(services: s, settings: self.settings)
            }
            BackgroundTasks.schedule(settings: self.settings)
            end()
        }
    }

    func runNow() {
        guard runTask == nil, let s = services, photoAccess == .full || photoAccess == .limited else {
            refreshBlockedReason()
            return
        }
        refreshBlockedReason()
        guard blockedReason == nil else { return }
        let flag = CancelFlag() // one-shot: a fresh flag per run
        stopFlag = flag
        running = true
        lastError = nil
        let settings = self.settings
        try? s.extensionPlanner.reclaim(extensionEnabled: BackgroundUploadSession.uploadExtensionEnabled)
        runTask = Task { @MainActor in
            defer {
                self.running = false
                self.currentItem = nil
                self.currentProgress = nil
                self.runTask = nil
                self.refreshStatus()
            }
            let conditions = ConditionsMonitor.shared
            await conditions.ready()
            do {
                let report = try await s.coordinator.runCycle(
                    mode: .foreground,
                    allowNetworkDownload: TransferPolicy.iCloudDownloadAllowed(settings, conditions.current),
                    admitVideo: { TransferPolicy.evaluate(settings, conditions.current, isVideo: true) == .allowed },
                    shouldContinue: {
                        !flag.isCancelled && TransferPolicy.evaluate(settings, conditions.current) == .allowed
                    })
                if let why = report.stopReason, why != "stopped", why != SyncCoordinator.busy { self.lastError = why }
            } catch let e as ApiError where e.isDeviceRevoked {
                await self.handleRevoked()
            } catch {
                self.lastError = String(describing: error)
            }
        }
    }

    func stopRun() {
        stopFlag.cancel()
        runTask?.cancel()
    }

    // MARK: background entry points (BGTaskScheduler)

    /// (c) A `BGAppRefreshTask` prepares uploads (scan, deltas, `POST /uploads`) and hands the
    /// bytes to the background session; a `BGProcessingTask` also sends bytes in process.
    func runInBackground(kind: BackgroundTasks.Kind, cancel: CancelFlag) async -> Bool {
        defer { BackgroundTasks.schedule(settings: settings) }
        guard let s = services, PhotoAccess.state == .full || PhotoAccess.state == .limited else { return false }
        let settings = self.settings
        let conditions = ConditionsMonitor.shared
        await conditions.ready()
        guard TransferPolicy.evaluate(settings, conditions.current) == .allowed else { return true }
        try? s.extensionPlanner.reclaim(extensionEnabled: BackgroundUploadSession.uploadExtensionEnabled)
        let deadline = Date().addingTimeInterval(kind == .refresh ? 22 : 10 * 60)
        do {
            _ = try await s.background.resolveUnknownOffsets(api: s.client, limit: 8)
            _ = try await s.coordinator.runCycle(
                mode: kind == .refresh ? .prepareOnly : .foreground,
                allowNetworkDownload: kind == .processing && TransferPolicy.iCloudDownloadAllowed(settings, conditions.current),
                admitVideo: { TransferPolicy.evaluate(settings, conditions.current, isVideo: true) == .allowed },
                shouldContinue: {
                    !cancel.isCancelled && Date() < deadline && TransferPolicy.evaluate(settings, conditions.current) == .allowed
                })
            await BackgroundUploadSession.shared.scheduleTransfers(services: s, settings: settings)
            refreshStatus()
            return true
        } catch let e as ApiError where e.isDeviceRevoked {
            await handleRevoked()
            return true
        } catch {
            await BackgroundUploadSession.shared.scheduleTransfers(services: s, settings: settings)
            return false
        }
    }

    // MARK: (a) PhotoKit upload extension

    /// Enabled only on iOS 26.1+, with full library access, when the user allows it and the
    /// paired server is the origin compiled into `BackgroundUploadURLBase`.
    func updateUploadExtension() {
        let want = settings.backupEnabled && settings.useUploadExtension && photoAccess == .full
            && (services?.uploadExtensionAllowed ?? false)
        setUploadExtension(enabled: want)
    }

    private func setUploadExtension(enabled: Bool) {
        guard #available(iOS 26.1, *) else {
            uploadExtensionActive = false
            return
        }
        let lib = PHPhotoLibrary.shared()
        do {
            if #available(iOS 27.0, *) {
                if enabled {
                    let o = PHAssetResourceUploadJobOptions()
                    o.preventsExpensiveNetworkAccess = !settings.allowCellular
                    try lib.enableUploadJobExtension(with: o)
                } else if lib.uploadJobExtensionEnabled {
                    try lib.disableUploadJobExtension()
                }
            } else if lib.uploadJobExtensionEnabled != enabled {
                try lib.setUploadJobExtensionEnabled(enabled)
            }
            uploadExtensionActive = lib.uploadJobExtensionEnabled
        } catch {
            uploadExtensionActive = false
        }
    }

    // MARK: status

    func refreshStatus() {
        status = try? services?.coordinator.status()
    }

    func refreshBlockedReason() {
        if pairing == nil { blockedReason = nil; return }
        switch photoAccess {
        case .denied, .restricted: blockedReason = "photoAccessDenied"; return
        case .notDetermined: blockedReason = "photoAccessNeeded"; return
        default: break
        }
        if case .blocked(let why) = TransferPolicy.evaluate(settings, ConditionsMonitor.shared.current) {
            blockedReason = why
        } else {
            blockedReason = nil
        }
    }

    /// Progress from the engine (called on arbitrary threads).
    nonisolated func report(item: String?, progress: Double?) {
        Task { @MainActor in
            self.currentItem = item
            self.currentProgress = progress
        }
    }
}

/// Bridges engine callbacks to the controller.
struct ProgressListener: UploadListener {
    func itemStarted(_ r: ResourceRecord) {
        BackupController.shared.report(item: r.originalFilename, progress: nil)
    }
    func bytesSent(_ r: ResourceRecord, sent: Int64, total: Int64) {
        BackupController.shared.report(item: r.originalFilename, progress: total > 0 ? Double(sent) / Double(total) : nil)
    }
    func exportProgress(_ r: ResourceRecord, fraction: Double) {
        BackupController.shared.report(item: r.originalFilename, progress: fraction)
    }
}

// UNVERIFIED (needs Xcode and a device): background URLSession behaviour.
import Foundation
import GalleryCore
import Photos
import UIKit

/// Background `URLSession` upload tasks from files (DESIGN.md §11.3 (b), PROTOCOL.md §6.7).
///
/// - Every task is a `PATCH /uploads/{id}` (or `finish`) whose headers — `Upload-Token`,
///   `Upload-Offset`, `Content-Type` — are fixed at creation; that is why the upload token
///   exists: no `Authorization`/`DPoP` header could be fresh when the system sends it later.
/// - `taskDescription` carries the `BackgroundTaskDescriptor`, so completions are matched to
///   their resource after the app was relaunched for session events.
/// - When the system relaunches the app for `handleEventsForBackgroundURLSession`, the
///   delegate receives the completions; unknown offsets are learned with `HEAD` (upload
///   token only) and the next tasks are created before the completion handler is called.
final class BackgroundUploadSession: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    static let shared = BackgroundUploadSession()

    /// Most tasks kept in flight at once.
    static let maxTasks = 4

    private let lock = NSLock()
    private var responseData: [Int: Data] = [:]
    private var scheduling = false
    private var scheduleAgain = false
    private var eventsCompletion: (() -> Void)?
    private lazy var session: URLSession = {
        let c = URLSessionConfiguration.background(withIdentifier: AppConfig.backgroundSessionID)
        c.sessionSendsLaunchEvents = true
        c.isDiscretionary = false
        c.sharedContainerIdentifier = AppConfig.appGroup
        c.timeoutIntervalForResource = 7 * 24 * 3600
        c.httpShouldSetCookies = false
        c.httpCookieAcceptPolicy = .never
        c.urlCache = nil
        return URLSession(configuration: c, delegate: self, delegateQueue: nil)
    }()

    /// Re-attaches to the session (call at launch and from `handleEventsForBackgroundURLSession`).
    func activate() { _ = session }

    func setEventsCompletion(_ handler: @escaping () -> Void) {
        lock.lock(); eventsCompletion = handler; lock.unlock()
    }

    /// Creates tasks for everything that is ready, respecting the user's network settings.
    /// Serialised: a call while another one runs makes that one plan again afterwards
    /// (two planners would reconcile away each other's freshly created tasks).
    func scheduleTransfers(services: BackupServices, settings: BackupSettings) async {
        guard settings.backupEnabled else { return }
        guard beginScheduling() else { return }
        repeat {
            await scheduleOnce(services: services, settings: settings)
        } while !endScheduling()
    }

    private func beginScheduling() -> Bool {
        lock.lock(); defer { lock.unlock() }
        if scheduling { scheduleAgain = true; return false }
        scheduling = true
        return true
    }

    /// Returns true when done, false when another request arrived meanwhile.
    private func endScheduling() -> Bool {
        lock.lock(); defer { lock.unlock() }
        if scheduleAgain { scheduleAgain = false; return false }
        scheduling = false
        return true
    }

    private func scheduleOnce(services: BackupServices, settings: BackupSettings) async {
        // Jobs the upload extension will never report (extension off / never scheduled) go
        // back to the pool before planning.
        try? services.extensionPlanner.reclaim(extensionEnabled: Self.uploadExtensionEnabled)
        let tasks = await session.allTasks
        let live = Set(tasks.map(\.taskIdentifier))
        try? services.background.reconcile(liveTaskIdentifiers: live)
        let free = Self.freeDiskBytes()
        let slots = Self.maxTasks - tasks.filter { $0.state == .running || $0.state == .suspended }.count
        guard slots > 0, let plans = try? services.background.plan(maxTasks: slots, freeDiskBytes: free) else { return }
        for p in plans {
            var req = p.request.urlRequest(includeBody: false)
            let cellular = settings.allowCellular && (!p.isVideo || settings.allowCellularForVideos)
            req.allowsCellularAccess = cellular
            req.allowsExpensiveNetworkAccess = cellular
            req.allowsConstrainedNetworkAccess = false // Low Data Mode
            let task = session.uploadTask(with: req, fromFile: p.bodyURL)
            task.taskDescription = p.descriptor.encoded()
            task.countOfBytesClientExpectsToSend = p.descriptor.length + 1024
            task.countOfBytesClientExpectsToReceive = 4096
            do {
                try services.background.taskCreated(p.descriptor, taskIdentifier: task.taskIdentifier)
                task.resume()
            } catch {
                task.cancel()
                services.background.taskCreationFailed(p.descriptor)
            }
        }
    }

    /// Cancels every task (unpair, backup switched off).
    func cancelAll() async {
        for t in await session.allTasks { t.cancel() }
    }

    static var uploadExtensionEnabled: Bool {
        if #available(iOS 26.1, *) { return PHPhotoLibrary.shared().uploadJobExtensionEnabled }
        return false
    }

    static func freeDiskBytes() -> Int64 {
        let values = try? SharedFiles.container.resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey])
        return values?.volumeAvailableCapacityForImportantUsage ?? 0
    }

    // MARK: URLSessionDataDelegate

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock()
        responseData[dataTask.taskIdentifier, default: Data()].append(data)
        lock.unlock()
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        lock.lock()
        let body = responseData.removeValue(forKey: task.taskIdentifier) ?? Data()
        lock.unlock()
        guard let d = BackgroundTaskDescriptor.decode(task.taskDescription), let services = BackupServices.shared() else { return }
        var result = BackgroundTaskResult(status: nil)
        if let http = task.response as? HTTPURLResponse {
            var headers: [String: String] = [:]
            for (k, v) in http.allHeaderFields { if let k = k as? String, let v = v as? String { headers[k] = v } }
            result = BackgroundTaskResult(status: http.statusCode, headers: headers, body: body)
        }
        if let error, result.status == nil || (error as? URLError)?.code == .cancelled {
            let code = (error as? URLError)?.code.rawValue
            result = BackgroundTaskResult(status: nil, transportError: TransportError(error.localizedDescription, urlErrorCode: code))
        }
        _ = try? services.background.complete(d, taskIdentifier: task.taskIdentifier, result: result)
    }

    func urlSessionDidFinishEvents(forBackgroundURLSession session: URLSession) {
        // Relaunched for session events: learn unknown offsets, queue the next tasks, then
        // tell the system we are done (it suspends the app again soon after).
        // Bounded: at most 3 HEADs (20 s timeout each, usually far less), wrapped in a
        // background task so the system does not suspend us half-way.
        Task { @MainActor in
            var bgID = UIBackgroundTaskIdentifier.invalid
            bgID = UIApplication.shared.beginBackgroundTask(withName: "gallery.session-events") {
                if bgID != .invalid { UIApplication.shared.endBackgroundTask(bgID); bgID = .invalid }
            }
            if let services = BackupServices.shared() {
                let settings = services.coordinator.settings
                _ = try? await services.background.resolveUnknownOffsets(api: services.client, limit: 3)
                await self.scheduleTransfers(services: services, settings: settings)
            }
            self.callEventsCompletion()
            if bgID != .invalid { UIApplication.shared.endBackgroundTask(bgID); bgID = .invalid }
        }
    }

    private func callEventsCompletion() {
        lock.lock()
        let completion = eventsCompletion
        eventsCompletion = nil
        lock.unlock()
        completion?()
    }
}

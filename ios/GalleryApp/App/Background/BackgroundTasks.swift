// UNVERIFIED (needs Xcode and a device): BackgroundTasks framework.
import BackgroundTasks
import Foundation
import GalleryCore

/// `BGAppRefreshTask` (short, ~30 s: scan, deltas, create uploads, hand bytes to the
/// background session) and `BGProcessingTask` (minutes, needs network, optionally external
/// power: export, hash and upload in process). The system decides when they run; backup is
/// reliable but not instantaneous (DESIGN.md §11.3).
enum BackgroundTasks {
    /// Must run before `application(_:didFinishLaunchingWithOptions:)` returns.
    static func register() {
        BGTaskScheduler.shared.register(forTaskWithIdentifier: AppConfig.refreshTaskID, using: nil) { task in
            run(task, kind: .refresh)
        }
        BGTaskScheduler.shared.register(forTaskWithIdentifier: AppConfig.processingTaskID, using: nil) { task in
            run(task, kind: .processing)
        }
    }

    static func schedule(settings: BackupSettings) {
        guard settings.backupEnabled else {
            BGTaskScheduler.shared.cancelAllTaskRequests()
            return
        }
        let refresh = BGAppRefreshTaskRequest(identifier: AppConfig.refreshTaskID)
        refresh.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
        try? BGTaskScheduler.shared.submit(refresh)

        let processing = BGProcessingTaskRequest(identifier: AppConfig.processingTaskID)
        processing.requiresNetworkConnectivity = true
        processing.requiresExternalPower = settings.requireCharging
        processing.earliestBeginDate = Date(timeIntervalSinceNow: 5 * 60)
        try? BGTaskScheduler.shared.submit(processing)
    }

    enum Kind { case refresh, processing }

    /// Completes the task exactly once, whichever of expiration and work comes first.
    private final class Completion: @unchecked Sendable {
        private let lock = NSLock()
        private var done = false
        let cancelled = CancelFlag()
        let task: BGTask
        init(_ task: BGTask) { self.task = task }
        func finish(_ success: Bool) {
            lock.lock(); defer { lock.unlock() }
            if done { return }
            done = true
            task.setTaskCompleted(success: success)
        }
    }

    private static func run(_ task: BGTask, kind: Kind) {
        let completion = Completion(task)
        let work = Task {
            let ok = await BackupController.shared.runInBackground(kind: kind, cancel: completion.cancelled)
            completion.finish(ok)
        }
        task.expirationHandler = {
            completion.cancelled.cancel()
            work.cancel()
            // Give the run a moment to persist its state; the engine stops between steps.
            DispatchQueue.global().asyncAfter(deadline: .now() + 2) { completion.finish(false) }
        }
    }
}

final class CancelFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var value = false
    func cancel() { lock.lock(); value = true; lock.unlock() }
    var isCancelled: Bool { lock.lock(); defer { lock.unlock() }; return value }
}

// UNVERIFIED (needs Xcode 27 and a physical device on iOS 26.1+; the extension does not run in
// the simulator). PhotoKit background resource upload extension, written against
// developer.apple.com "Uploading asset resources in the background" and the symbol pages of
// PHBackgroundResourceUploadExtension, PHAssetResourceUploadJob(ChangeRequest) (fetched
// 2026-11-29). DESIGN.md §11.3 mechanism (a).
//
// How it maps onto PROTOCOL.md: a job uploads one PHAssetResource in a single request to a
// fixed URLRequest. Our `PATCH /uploads/{id}` with `Upload-Token` + `Upload-Offset: 0` +
// `Content-Type: application/offset+octet-stream` is such a request, so the extension
//  1. maps finished jobs back onto resources (finish with the upload token, acknowledge),
//  2. runs a bounded backup cycle in prepare-only mode (rules, persistent-change scan, deltas,
//     export + hash, `POST /uploads` with DPoP signed by the shared Secure Enclave key),
//  3. creates jobs for uploads at offset 0 until `jobLimit`.
// Resources whose jobs keep failing fall back to background URLSession tasks (app side).
//
// The deprecated iOS 26.1 protocol is adopted because it is the only one available on
// 26.1–26.x; on iOS 27 it still works (deprecated). Migrate to
// PHBackgroundResourceUploadJobExtension (async processJobs/willTerminate) when the
// deployment target becomes 27.
import ExtensionFoundation
import Foundation
import GalleryCore
import Photos

@main
final class GalleryUploadExtension: PHBackgroundResourceUploadExtension {
    /// The flag of the invocation in flight (fresh per `process()`; a timed-out or terminated
    /// invocation must not poison the next one).
    private let flagLock = NSLock()
    private var current: ExtensionCancelFlag?

    required init() {}

    /// One run per process: a `process()` that timed out leaves its task finishing up.
    private static let inFlightLock = NSLock()
    private static var running = false

    private static func begin() -> Bool {
        inFlightLock.lock(); defer { inFlightLock.unlock() }
        if running { return false }
        running = true
        return true
    }

    private static func end() {
        inFlightLock.lock(); running = false; inFlightLock.unlock()
    }

    func process() -> PHBackgroundResourceUploadProcessingResult {
        guard Self.begin() else { return .processing }
        // `process()` is synchronous; the async work runs on a detached task and this thread
        // waits for it with a deadline (the system's per-invocation runtime limit is short).
        let box = ResultBox()
        let sem = DispatchSemaphore(value: 0)
        let flag = ExtensionCancelFlag()
        flagLock.lock(); current = flag; flagLock.unlock()
        Task.detached {
            box.value = await Self.run(cancelled: flag)
            Self.end()
            sem.signal()
        }
        if sem.wait(timeout: .now() + 25) == .timedOut {
            flag.cancel()
            _ = sem.wait(timeout: .now() + 3)
            return .processing
        }
        return box.value ?? .failure
    }

    func notifyTermination() {
        flagLock.lock(); let f = current; flagLock.unlock()
        f?.cancel()
    }

    // MARK: work

    private static func run(cancelled: ExtensionCancelFlag) async -> PHBackgroundResourceUploadProcessingResult {
        guard let services = BackupServices.shared(), services.uploadExtensionAllowed else {
            // Not paired, or paired with a server other than BackgroundUploadURLBase.
            return .completed
        }
        let settings = services.coordinator.settings
        guard settings.backupEnabled, settings.useUploadExtension else { return .completed }
        // The extension's own requests (POST /uploads, HEAD, finish, iCloud downloads) obey
        // the same network/power rules as the app.
        let conditions = await NetworkSnapshot.conditions()
        let allowed = TransferPolicy.evaluate(settings, conditions) == .allowed
        let videosAllowed = TransferPolicy.evaluate(settings, conditions, isVideo: true) == .allowed
        var progressed = false
        do {
            progressed = try await acknowledgeFinishedJobs(services, networkAllowed: allowed) || progressed
            if cancelled.isCancelled { return .processing }
            guard allowed else { return .completed }
            let deadline = Date().addingTimeInterval(12)
            // No full enumeration here (unbounded on large libraries); the app does those.
            let report = try await services.coordinator.runCycle(
                mode: .prepareOnly,
                allowNetworkDownload: TransferPolicy.iCloudDownloadAllowed(settings, conditions),
                allowFullScan: false,
                admitVideo: { videosAllowed },
                shouldContinue: { !cancelled.isCancelled && Date() < deadline })
            if report.uploaded + report.linked > 0 { progressed = true }
            if cancelled.isCancelled { return .processing }
            // Uploads whose job failed (offset unknown) or whose finish failed (offset = size)
            // are completed here too, with the upload token only.
            _ = try? await services.background.resolveUnknownOffsets(api: services.client, limit: 10)
            if let n = try? await services.background.finishPending(api: services.client, limit: 10), n > 0 {
                progressed = true
            }
            if cancelled.isCancelled { return .processing }
            let created = try createJobs(services, settings: settings)
            progressed = progressed || created > 0
            let pending = (try? services.store.resourceCounts()) ?? [:]
            let remaining = [ResourceState.discovered, .hashed, .ready, .uploading].reduce(0) { $0 + (pending[$1] ?? 0) }
            // `.processing` only when progress was made (Apple: return it only on progress).
            return remaining > 0 && progressed ? .processing : .completed
        } catch let e as PHPhotosError where e.code == .limitExceeded {
            return .processing
        } catch let e as ApiError where e.isDeviceRevoked {
            BackupServices.wipeLocalState(revoked: true)
            try? PHPhotoLibrary.shared().setUploadJobExtensionEnabled(false)
            return .completed
        } catch {
            return progressed ? .processing : .failure
        }
    }

    /// The resource of a job, as our key.
    private static func key(for job: PHAssetResourceUploadJob) -> ResourceKey? {
        let resource: PHAssetResource?
        if #available(iOS 27.0, *) {
            resource = PHAssetResource.assetResource(forUploadJob: job)
        } else {
            resource = job.resource
        }
        guard let r = resource, let type = ResourceTypes.constant(r.type) else { return nil }
        let role: ResourceRole
        switch type {
        case ResourceMapping.photo, ResourceMapping.video: role = .original
        case ResourceMapping.alternatePhoto: role = .alternate
        case ResourceMapping.fullSizePhoto, ResourceMapping.fullSizeVideo: role = .edited
        case ResourceMapping.pairedVideo: role = .liveMovie
        default: return nil
        }
        return ResourceKey(localId: r.assetLocalIdentifier, role: role)
    }

    /// Succeeded and failed jobs (`.acknowledge`) and retryable failures (`.retry`) are mapped
    /// onto their resources, finished with the upload token when complete, and acknowledged
    /// to free `jobLimit`. Failed jobs are not retried by the system: the next attempt uses a
    /// fresh offset from `HEAD`.
    private static func acknowledgeFinishedJobs(_ s: BackupServices, networkAllowed: Bool) async throws -> Bool {
        var any = false
        for action in [PHAssetResourceUploadJob.Action.acknowledge, .retry] {
            let jobs = PHAssetResourceUploadJob.fetchJobs(action: action, options: nil)
            for i in 0..<jobs.count {
                let job = jobs.object(at: i)
                if let key = key(for: job) {
                    let succeeded = job.state == .succeeded
                    // The attempt's generation travels in the destination request.
                    let jobId = job.destination.value(forHTTPHeaderField: ExtensionJobPlanner.jobHeader)
                    let result = try s.extensionPlanner.jobFinished(key, jobId: jobId, succeeded: succeeded,
                                                                   responseHeaders: job.responseHeaderFields,
                                                                   error: job.error.map { String(describing: $0) })
                    if case .finishNeeded(let id, let token) = result, let jobId {
                        if networkAllowed {
                            do {
                                let fin = try await s.client.finishUpload(id: id, token: token)
                                try s.extensionPlanner.finishCompleted(key, jobId: jobId, response: fin, staging: s.staging)
                            } catch let e as ApiError {
                                try s.extensionPlanner.finishFailed(key, jobId: jobId, error: e, staging: s.staging)
                            } catch {
                                // Transport: stays `uploading` at full offset; finishPending retries.
                                try s.extensionPlanner.finishSkipped(key, jobId: jobId)
                            }
                        } else {
                            try s.extensionPlanner.finishSkipped(key, jobId: jobId)
                        }
                    }
                }
                try PHPhotoLibrary.shared().performChangesAndWait {
                    PHAssetResourceUploadJobChangeRequest(for: job)?.acknowledge()
                }
                any = true
            }
        }
        return any
    }

    /// One job per resource at offset 0, up to the system's in-flight limit.
    private static func createJobs(_ s: BackupServices, settings: BackupSettings) throws -> Int {
        let inflight = PHAssetResourceUploadJob.fetchJobs(action: .process, options: nil).count
        let room = PHAssetResourceUploadJob.jobLimit - inflight
        guard room > 0 else { return 0 }
        var created = 0
        for plan in try s.extensionPlanner.plan(limit: room) {
            let options = PHFetchOptions()
            options.includeHiddenAssets = true
            options.includeAllBurstAssets = true
            guard let asset = PHAsset.fetchAssets(withLocalIdentifiers: [plan.key.localId], options: options).firstObject,
                  let record = try s.store.resource(plan.key),
                  let resource = ResourceTypes.resource(for: record, of: asset) else { continue }
            // Claimed one at a time, right before the job: an aborted loop leaks no claims.
            guard let claimed = try s.extensionPlanner.claim(plan), let jobId = claimed.jobId else { continue }
            var destination = claimed.request.urlRequest(includeBody: false)
            // Whether the system honours these per-request flags for upload jobs is not
            // documented (UNVERIFIED); on iOS 27 the app also sets
            // PHAssetResourceUploadJobOptions.preventsExpensiveNetworkAccess.
            let cellular = settings.allowCellular && (!plan.isVideo || settings.allowCellularForVideos)
            destination.allowsCellularAccess = cellular
            destination.allowsExpensiveNetworkAccess = cellular
            destination.allowsConstrainedNetworkAccess = false
            do {
                try PHPhotoLibrary.shared().performChangesAndWait {
                    if #available(iOS 26.4, *) {
                        _ = PHAssetResourceUploadJobChangeRequest.creationRequestForJob(destination: destination,
                                                                                        resource: resource)
                    } else {
                        PHAssetResourceUploadJobChangeRequest.createJob(destination: destination, resource: resource)
                    }
                }
            } catch {
                try? s.extensionPlanner.jobCreationFailed(plan.key, jobId: jobId)
                throw error
            }
            created += 1
        }
        return created
    }
}

private final class ResultBox: @unchecked Sendable {
    var value: PHBackgroundResourceUploadProcessingResult?
}

final class ExtensionCancelFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var value = false
    func cancel() { lock.lock(); value = true; lock.unlock() }
    var isCancelled: Bool { lock.lock(); defer { lock.unlock() }; return value }
}

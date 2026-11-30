import Foundation

/// What a background `URLSession` upload task carries in its `taskDescription`, so the
/// completion can be matched to its resource after the app was relaunched for session events.
public struct BackgroundTaskDescriptor: Codable, Equatable, Sendable {
    public enum Kind: String, Codable, Sendable { case patch, finish }
    public let resourceKey: String
    public let kind: Kind
    public let uploadId: Int64
    public let offset: Int64
    public let length: Int64
    /// Body file name inside the staging directory.
    public let bodyFile: String
    /// The body file is a temporary copy (remainder or empty finish body) deleted afterwards.
    public let bodyIsTemporary: Bool

    public func encoded() -> String {
        (try? String(decoding: JSONEncoder().encode(self), as: UTF8.self)) ?? ""
    }

    public static func decode(_ text: String?) -> BackgroundTaskDescriptor? {
        guard let text else { return nil }
        return try? JSONDecoder().decode(BackgroundTaskDescriptor.self, from: Data(text.utf8))
    }
}

public struct BackgroundTransferPlan: Sendable {
    public let descriptor: BackgroundTaskDescriptor
    /// Method, URL and every header (`Upload-Token`, `Upload-Offset`, `Content-Type`), fixed
    /// at task creation; the body is `bodyURL`.
    public let request: HTTPRequest
    public let bodyURL: URL
    /// The resource belongs to a video asset (the "videos over cellular" setting applies).
    public let isVideo: Bool
}

/// The outcome of one background task, as the session delegate saw it.
public struct BackgroundTaskResult: Sendable {
    public var status: Int?
    public var headers: [String: String]
    public var body: Data
    public var transportError: TransportError?

    public init(status: Int?, headers: [String: String] = [:], body: Data = Data(), transportError: TransportError? = nil) {
        self.status = status; self.headers = headers; self.body = body; self.transportError = transportError
    }
}

public enum TransferCompletion: Equatable, Sendable {
    /// Bytes moved (or the offset was learned); plan the next task.
    case progressed
    /// `mediaId` is opaque (`OpaqueMediaRef`).
    case finished(mediaId: OpaqueMediaRef?)
    /// Needs a DPoP-authenticated step (`POST /uploads` re-issue, re-hash): foreground or
    /// `BGProcessingTask`.
    case needsForeground(String)
    /// Backed off for this resource only.
    case transient(String)
    /// A server-wide condition: stop scheduling for this long.
    case retryLater(seconds: TimeInterval, reason: String)
    case failed(String)
    case ignored
    /// The task no longer matches its resource (re-keyed, deleted, superseded).
    case stale
}

/// Drives uploads that are already `uploading` (created with a token) through background
/// `URLSession` upload tasks (PROTOCOL.md §6.7): plans `PATCH` tasks from files, maps their
/// completions back onto the state machine, and finds out offsets with `HEAD` when the app
/// runs again. Pure logic over the store; the app layer owns the actual session.
public final class BackgroundTransferCoordinator: @unchecked Sendable {
    public static let emptyBodyFile = "finish-empty.bin"

    private let origin: ServerOrigin
    private let store: StateStore
    private let staging: StagingArea
    private let chunkPolicy: BackgroundChunkPolicy
    private let maxHashMismatches: Int
    private let now: @Sendable () -> Date
    private let jitter: @Sendable () -> Double

    public init(origin: ServerOrigin, store: StateStore, staging: StagingArea,
                chunkPolicy: BackgroundChunkPolicy = BackgroundChunkPolicy(), maxHashMismatches: Int = 3,
                now: @escaping @Sendable () -> Date = { Date() },
                jitter: @escaping @Sendable () -> Double = { Double.random(in: -1...1) }) {
        self.origin = origin
        self.store = store
        self.staging = staging
        self.chunkPolicy = chunkPolicy
        self.maxHashMismatches = maxHashMismatches
        self.now = now
        self.jitter = jitter
    }

    // MARK: planning

    /// Up to `maxTasks` tasks for unowned `uploading` resources whose offset is known and whose
    /// staged copy exists. Resources needing a `HEAD` or a re-export are skipped (see
    /// `resolveUnknownOffsets` and the foreground engine).
    public func plan(maxTasks: Int, freeDiskBytes: Int64) throws -> [BackgroundTransferPlan] {
        var out: [BackgroundTransferPlan] = []
        var free = freeDiskBytes
        for candidate in try store.dueResources(state: .uploading, now: now(), limit: max(maxTasks * 4, 20)) {
            if out.count >= maxTasks { break }
            guard candidate.uploadId != nil, candidate.uploadToken != nil, candidate.size != nil,
                  candidate.uploadOffset != nil else { continue }
            // Claim provisionally (`planning-…`); `taskCreated` swaps in the task identifier.
            // An unclaimed resource is being worked on elsewhere (engine run, extension).
            guard let r = try store.claim(candidate.key, owner: TransferOwner(kind: .backgroundTask,
                                                                               id: "planning-\(UUID().uuidString)",
                                                                               since: now())),
                  let id = r.uploadId, let token = r.uploadToken, let size = r.size, let offset = r.uploadOffset
            else { continue }
            if offset >= size {
                let empty = try emptyBody()
                let d = BackgroundTaskDescriptor(resourceKey: r.key.id, kind: .finish, uploadId: id, offset: offset,
                                                 length: 0, bodyFile: Self.emptyBodyFile, bodyIsTemporary: false)
                out.append(BackgroundTransferPlan(descriptor: d,
                                                  request: GalleryClient.finishRequest(origin: origin, id: id, token: token),
                                                  bodyURL: empty, isVideo: false))
                continue
            }
            guard let staged = r.stagedFile, staging.exists(staged), staging.size(staged) == size else {
                try release(r.key)
                continue
            }
            let body: String
            let length: Int64
            let temporary: Bool
            switch chunkPolicy.plan(size: size, offset: offset, freeDiskBytes: free) {
            case .wholeFile:
                body = staged
                length = size
                temporary = false
            case .remainder(let len):
                body = "\(staged).from\(offset)"
                try FileSlicer.copy(staging.url(staged), offset: offset, length: len, to: staging.url(body))
                length = len
                temporary = true
                free -= len
            case .noSpace:
                try release(r.key)
                continue
            }
            let d = BackgroundTaskDescriptor(resourceKey: r.key.id, kind: .patch, uploadId: id, offset: offset,
                                             length: length, bodyFile: body, bodyIsTemporary: temporary)
            out.append(BackgroundTransferPlan(
                descriptor: d,
                request: GalleryClient.backgroundPatchRequest(origin: origin, id: id, token: token, offset: offset,
                                                              length: length),
                bodyURL: staging.url(body), isVideo: try isVideo(r.localId)))
        }
        return out
    }

    private func isVideo(_ localId: String) throws -> Bool {
        (try store.asset(localId))?.mediaKind == .video
    }

    /// Records that a task now owns the resource (call before `resume()`).
    public func taskCreated(_ d: BackgroundTaskDescriptor, taskIdentifier: Int) throws {
        guard let key = ResourceKey(id: d.resourceKey), var r = try store.resource(key),
              r.owner?.kind == .backgroundTask else { return }
        r.owner = TransferOwner(kind: .backgroundTask, id: String(taskIdentifier), since: now())
        r.updatedAt = now()
        try store.upsertResource(r)
    }

    /// A task could not be created: give the resource back.
    public func taskCreationFailed(_ d: BackgroundTaskDescriptor) {
        if d.bodyIsTemporary { staging.remove(d.bodyFile) }
        if let key = ResourceKey(id: d.resourceKey) { try? release(key) }
    }

    private func release(_ key: ResourceKey) throws {
        guard var r = try store.resource(key), r.owner?.kind == .backgroundTask, r.owner?.id.hasPrefix("planning-") == true
        else { return }
        r.owner = nil
        try store.upsertResource(r)
    }

    // MARK: completion

    public func complete(_ d: BackgroundTaskDescriptor, taskIdentifier: Int,
                         result: BackgroundTaskResult) throws -> TransferCompletion {
        defer { if d.bodyIsTemporary { staging.remove(d.bodyFile) } }
        let task = TransferOwner(kind: .backgroundTask, id: String(taskIdentifier))
        guard let key = ResourceKey(id: d.resourceKey), var r = try store.resource(key),
              task.sameClaim(r.owner), r.uploadId == d.uploadId, r.state == .uploading
        else { return .stale }
        r.owner = nil
        r.updatedAt = now()
        // Every write is conditional on the task still owning the row (a relaunch reconcile,
        // a re-key or a reclaim may have happened since it was read).
        let t = now()
        let save: (ResourceRecord) throws -> Bool = { [store] rec in
            guard try store.replaceIfOwned(rec, by: task) else { return false }
            UploadBookkeeping.recordTerminal(rec, store: store, now: t)
            return true
        }
        let outcome = try apply(&r, kind: d.kind, expectedOffset: d.offset, result: result, claim: task)
        if r.state != .done { guard try save(r) else { return .stale } }
        if case .finished = outcome, r.state != .done { return .stale }
        return outcome
    }

    func apply(_ r: inout ResourceRecord, kind: BackgroundTaskDescriptor.Kind, expectedOffset: Int64,
               result: BackgroundTaskResult,
               claim: TransferOwner? = nil) throws -> TransferCompletion {
        if let t = result.transportError {
            // The body may have partly arrived; the server keeps it (§6.4): ask with HEAD.
            r.uploadOffset = nil
            if kind == .finish, let size = r.size { r.uploadOffset = size } // finish is idempotent
            backoff(&r, t.description)
            return .transient(t.description)
        }
        guard let status = result.status else {
            r.uploadOffset = nil
            backoff(&r, "no response")
            return .transient("no response")
        }
        let resp = HTTPResponse(status: status, headers: result.headers, body: result.body)
        do {
            switch kind {
            case .patch:
                let next = try GalleryClient.interpretPatch(resp, now: now())
                guard let size = r.size, next >= expectedOffset, next <= size else {
                    r.uploadOffset = nil
                    backoff(&r, "server reported offset \(next)")
                    return .transient("server reported offset \(next)")
                }
                r.uploadOffset = next
                r.attempts = 0
                r.lastError = nil
                return .progressed
            case .finish:
                let fin = try GalleryClient.interpretFinish(resp, now: now())
                guard try UploadBookkeeping.done(&r, mediaId: fin.mediaId, uploaded: true, store: store, staging: staging,
                                                 now: now(), claim: claim) else { return .stale }
                return .finished(mediaId: fin.mediaId)
            }
        } catch let e as ApiError {
            return handle(&r, e)
        } catch let e as ProtocolViolation {
            r.uploadOffset = nil
            backoff(&r, e.description)
            return .transient(e.description)
        }
    }

    private func handle(_ r: inout ResourceRecord, _ e: ApiError) -> TransferCompletion {
        switch e.code {
        case ErrorCode.uploadOffsetMismatch, ErrorCode.uploadIncomplete:
            r.uploadOffset = e.serverOffset
            return .progressed
        case ErrorCode.uploadTokenInvalid, ErrorCode.uploadExpired:
            // POST /uploads again (DPoP): same id + current offset + fresh token, or a new upload.
            r.state = .ready
            r.clearUpload()
            r.nextAttemptAt = .distantPast
            return .needsForeground("upload token no longer valid")
        case ErrorCode.uploadHashMismatch:
            _ = UploadBookkeeping.rehash(&r, "server: bytes did not match the hash", maxMismatches: maxHashMismatches,
                                         store: store, staging: staging, now: now())
            return r.state == .failed ? .failed(r.lastError ?? "") : .needsForeground("content changed")
        case ErrorCode.contentIgnored:
            UploadBookkeeping.markIgnored(&r, store: store, staging: staging, now: now())
            return .ignored
        default:
            if UploadEngine.permanent.contains(e.code) {
                UploadBookkeeping.fail(&r, e.description, store: store, staging: staging, now: now())
                return .failed(e.description)
            }
            backoff(&r, e.description)
            if let stop = UploadEngine.runWideStop(e), case .retryLater(let s, let why) = stop {
                return .retryLater(seconds: s, reason: why)
            }
            return .transient(e.description)
        }
    }

    private func backoff(_ r: inout ResourceRecord, _ why: String) {
        r.attempts += 1
        r.nextAttemptAt = now().addingTimeInterval(UploadEngine.backoff(attempt: r.attempts, jitter: jitter()))
        r.lastError = why
    }

    // MARK: relaunch

    /// After a relaunch: resources owned by tasks the session no longer has lose their owner
    /// and their offset (→ `HEAD`). `liveTaskIdentifiers`: `getAllTasks` of the session.
    public func reconcile(liveTaskIdentifiers: Set<Int>) throws {
        for r in try store.ownedResources(kind: .backgroundTask) {
            guard let o = r.owner else { continue }
            if let id = Int(o.id), liveTaskIdentifiers.contains(id) { continue }
            // A `planning-…` claim younger than a minute may belong to a planner that is just
            // creating its task.
            if o.id.hasPrefix("planning-"), let since = o.since, now().timeIntervalSince(since) < 60 { continue }
            let t = now()
            _ = try store.modifyIfOwned(r.key, by: o, exactLease: true) { rec in
                rec.owner = nil
                rec.uploadOffset = nil
                rec.updatedAt = t
            }
        }
    }

    /// `HEAD /uploads/{id}` for unowned uploads with an unknown offset (upload token only, so
    /// it also works from the short relaunch window of a background-session event).
    @discardableResult
    public func resolveUnknownOffsets(api: GalleryAPI, limit: Int = 20) async throws -> Int {
        var resolved = 0
        var tried = 0
        for candidate in try store.dueResources(state: .uploading, now: now(), limit: 200) where candidate.uploadOffset == nil {
            if tried >= limit { break }
            let claimant = TransferOwner(kind: .foreground, id: "head-\(UUID().uuidString)", since: now())
            guard var r = try store.claim(candidate.key, owner: claimant), let id = r.uploadId, let token = r.uploadToken
            else { continue }
            tried += 1
            defer {
                r.owner = nil
                r.updatedAt = now()
                if (try? store.replaceIfOwned(r, by: claimant)) == true {
                    UploadBookkeeping.recordTerminal(r, store: store, now: now())
                }
            }
            do {
                let off = try await api.uploadOffset(id: id, token: token)
                if let size = r.size, off > size {
                    backoff(&r, "server offset \(off) beyond size \(size)")
                } else {
                    r.uploadOffset = off
                    resolved += 1
                }
            } catch let e as ApiError {
                _ = handle(&r, e)
            } catch let e as ProtocolViolation {
                backoff(&r, e.description)
            }
        }
        return resolved
    }

    /// `finish` for unowned uploads whose bytes are all on the server (offset = size), with the
    /// upload token only — e.g. after an upload-extension job whose finish failed. Returns
    /// how many finished.
    @discardableResult
    public func finishPending(api: GalleryAPI, limit: Int = 20) async throws -> Int {
        var finished = 0
        var tried = 0
        for candidate in try store.dueResources(state: .uploading, now: now(), limit: 200) {
            if tried >= limit { break }
            guard let size = candidate.size, candidate.uploadOffset == size else { continue }
            let claimant = TransferOwner(kind: .foreground, id: "finish-\(UUID().uuidString)", since: now())
            guard var r = try store.claim(candidate.key, owner: claimant), let id = r.uploadId, let token = r.uploadToken
            else { continue }
            tried += 1
            let t = now()
            let save: (ResourceRecord) throws -> Bool = { [store] rec in
                guard try store.replaceIfOwned(rec, by: claimant) else { return false }
                UploadBookkeeping.recordTerminal(rec, store: store, now: t)
                return true
            }
            do {
                let fin = try await api.finishUpload(id: id, token: token)
                if try UploadBookkeeping.done(&r, mediaId: fin.mediaId, uploaded: true, store: store, staging: staging,
                                              now: now(), claim: claimant) {
                    finished += 1
                }
                continue
            } catch let e as ApiError {
                _ = handle(&r, e)
            } catch let e as ProtocolViolation {
                backoff(&r, e.description)
            } catch {
                r.owner = nil
                _ = try? save(r)
                throw error
            }
            r.owner = nil
            r.updatedAt = now()
            _ = try save(r)
        }
        return finished
    }

    /// Removes staged files no record references (crash leftovers, bodies of resources
    /// deleted while a task was sending them).
    public func cleanupStaging() throws {
        var keep = try store.referencedStagedFiles()
        keep.insert(Self.emptyBodyFile)
        staging.clean(keep: keep, now: now())
    }

    private func emptyBody() throws -> URL {
        let u = staging.url(Self.emptyBodyFile)
        if !FileManager.default.fileExists(atPath: u.path) {
            guard FileManager.default.createFile(atPath: u.path, contents: Data()) else { throw CocoaError(.fileWriteUnknown) }
        }
        return u
    }
}

/// One PhotoKit background upload job (iOS 26.1+, `com.apple.photos.background-upload`):
/// the system sends the asset resource itself as the body of `request`.
public struct ExtensionJobPlan: Sendable {
    public let key: ResourceKey
    public let resourceType: Int
    public let request: HTTPRequest
    public let isVideo: Bool
    /// Set by `claim`: the generation of this job attempt, also carried in the destination's
    /// `X-Gallery-Job` header so a completion can be matched to its attempt (iOS 26.1 gives the
    /// extension no job identifier at creation).
    public let jobId: String?
}

/// Planning and result mapping for the PhotoKit upload extension. A job uploads the whole
/// resource in one request with fixed headers, so only uploads at offset 0 qualify; the
/// `PATCH` with the upload token and `Upload-Offset: 0` is exactly such a request. A job
/// result carries only (lower-cased) response headers and a sanitised `URLError`, not the
/// status, so a failure resets the offset (→ `HEAD`) and, after repeated failures, routes
/// the resource to background `URLSession` tasks instead.
public final class ExtensionJobPlanner: @unchecked Sendable {
    public static let maxFailuresBeforeFallback = 2
    /// Request header carrying the job generation (ignored by the server).
    public static let jobHeader = "X-Gallery-Job"

    private let origin: ServerOrigin
    private let store: StateStore
    private let now: @Sendable () -> Date

    public init(origin: ServerOrigin, store: StateStore, now: @escaping @Sendable () -> Date = { Date() }) {
        self.origin = origin
        self.store = store
        self.now = now
    }

    /// Candidates (not claimed: `claim` is called per job right before it is created).
    public func plan(limit: Int) throws -> [ExtensionJobPlan] {
        var out: [ExtensionJobPlan] = []
        for r in try store.dueResources(state: .uploading, now: now(), limit: max(limit * 4, 20)) {
            if out.count >= limit { break }
            guard !r.extensionIneligible, r.uploadOffset == 0, let id = r.uploadId, let token = r.uploadToken,
                  let size = r.size, size > 0 else { continue }
            out.append(ExtensionJobPlan(key: r.key, resourceType: r.resourceType,
                                        request: GalleryClient.backgroundPatchRequest(origin: origin, id: id, token: token,
                                                                                      offset: 0, length: size),
                                        isVideo: (try store.asset(r.localId))?.mediaKind == .video, jobId: nil))
        }
        return out
    }

    private func owner(_ jobId: String) -> TransferOwner { TransferOwner(kind: .extensionJob, id: jobId) }

    /// Claims a planned resource for a new job attempt and returns the plan to create the job
    /// with (destination carries the generation header). nil when someone else got it first,
    /// it moved on, or its token changed.
    public func claim(_ plan: ExtensionJobPlan) throws -> ExtensionJobPlan? {
        let jobId = "job-\(UUID().uuidString)"
        guard let r = try store.claim(plan.key, owner: TransferOwner(kind: .extensionJob, id: jobId, since: now()))
        else { return nil }
        guard r.state == .uploading, r.uploadOffset == 0, r.uploadId != nil,
              r.uploadToken == plan.request.header("Upload-Token") else {
            try jobCreationFailed(plan.key, jobId: jobId)
            return nil
        }
        var req = plan.request
        req.setHeader(Self.jobHeader, jobId)
        return ExtensionJobPlan(key: plan.key, resourceType: plan.resourceType, request: req, isVideo: plan.isVideo,
                                jobId: jobId)
    }

    /// The job could not be created: give the resource back.
    public func jobCreationFailed(_ key: ResourceKey, jobId: String) throws {
        _ = try store.modifyIfOwned(key, by: owner(jobId), exactLease: false) { $0.owner = nil }
    }

    /// Takes back resources whose job will never be reported: the extension is off (or the
    /// system never runs it), or the claim is older than `maxAge` (counted as a job failure;
    /// repeated failures route the resource to background sessions). Their offset becomes
    /// unknown (→ `HEAD`).
    @discardableResult
    public func reclaim(extensionEnabled: Bool, maxAge: TimeInterval = 24 * 3600) throws -> Int {
        var n = 0
        for r in try store.ownedResources(kind: .extensionJob) {
            guard let o = r.owner else { continue }
            let age = o.since.map { now().timeIntervalSince($0) } ?? .infinity
            guard !extensionEnabled || age > maxAge else { continue }
            let t = now()
            let expired = extensionEnabled
            if try store.modifyIfOwned(r.key, by: o, exactLease: true, { rec in
                rec.owner = nil
                rec.uploadOffset = nil
                rec.updatedAt = t
                if expired {
                    rec.extensionFailures += 1
                    if rec.extensionFailures >= Self.maxFailuresBeforeFallback { rec.extensionIneligible = true }
                }
            }) { n += 1 }
        }
        return n
    }

    public enum JobResult: Equatable, Sendable {
        /// The bytes are on the server; call `finish` next and report it with `finishCompleted`
        /// / `finishFailed` / `finishSkipped` (the job's claim is held until then).
        case finishNeeded(uploadId: Int64, token: String)
        case retry
        case fellBack
        /// The completion does not belong to the current attempt (reclaimed, superseded).
        case stale
    }

    /// Maps a finished job (`.succeeded` / `.failed`) onto the resource. `jobId`: the
    /// `X-Gallery-Job` header of the job's destination. Check and write are one atomic,
    /// owner-conditional step (`modifyIfOwned`): a reclaimed / superseded attempt changes nothing.
    public func jobFinished(_ key: ResourceKey, jobId: String?, succeeded: Bool,
                            responseHeaders: [String: String]?, error: String?) throws -> JobResult {
        guard let jobId else { return .stale }
        let headers = HTTPResponse(status: 204, headers: responseHeaders ?? [:])
        let offset = headers.header("Upload-Offset").flatMap { Int64($0.trimmingCharacters(in: .whitespaces)) }
        let t = now()
        var result = JobResult.stale
        _ = try store.modifyIfOwned(key, by: owner(jobId), exactLease: false) { r in
            guard r.state == .uploading else { return }
            r.updatedAt = t
            if succeeded, let offset, let size = r.size, offset == size, let id = r.uploadId, let token = r.uploadToken {
                r.uploadOffset = size
                r.lastError = nil
                result = .finishNeeded(uploadId: id, token: token) // still owned by this job until finish is reported
                return
            }
            r.owner = nil
            r.uploadOffset = nil // ask the server with HEAD
            r.extensionFailures += 1
            r.lastError = "upload extension: \(error ?? (succeeded ? "no Upload-Offset in the response" : "failed"))"
            if r.extensionFailures >= Self.maxFailuresBeforeFallback {
                r.extensionIneligible = true
                result = .fellBack
            } else {
                result = .retry
            }
        }
        return result
    }

    /// `finish` succeeded after the job delivered all bytes (applied only while this job's
    /// claim is held).
    public func finishCompleted(_ key: ResourceKey, jobId: String, response: FinishUploadResponse,
                                staging: StagingArea?) throws {
        guard var r = try store.resource(key), owner(jobId).sameClaim(r.owner), r.state == .uploading else { return }
        let claim = owner(jobId)
        try UploadBookkeeping.done(&r, mediaId: response.mediaId, uploaded: true, store: store, staging: staging, now: now(),
                                   claim: claim)
    }

    /// `finish` failed with a server error: map it like a background-task completion
    /// (owner-conditional).
    public func finishFailed(_ key: ResourceKey, jobId: String, error: ApiError, staging: StagingArea) throws {
        let t = now()
        var failedStaged: String?
        var failed: ResourceRecord?
        _ = try store.modifyIfOwned(key, by: owner(jobId), exactLease: false) { r in
            guard r.state == .uploading else { return }
            r.owner = nil
            switch error.code {
            case ErrorCode.uploadIncomplete, ErrorCode.uploadOffsetMismatch:
                r.uploadOffset = error.serverOffset
            case ErrorCode.uploadTokenInvalid, ErrorCode.uploadExpired:
                r.state = .ready
                r.clearUpload()
            case ErrorCode.unsupportedFormat:
                failedStaged = r.stagedFile
                r.state = .failed
                r.clearUpload()
                r.stagedFile = nil
                r.lastError = error.description
                failed = r
            default:
                r.lastError = error.description
                r.attempts += 1
                r.nextAttemptAt = t.addingTimeInterval(UploadEngine.backoff(attempt: r.attempts, jitter: 0))
            }
            r.updatedAt = t
        }
        if let f = failedStaged { staging.remove(f) }
        if let r = failed {
            try? store.appendHistory(HistoryEntry(at: t, kind: .failed, localId: r.localId, role: r.role,
                                                  fileName: r.originalFilename, message: error.description))
        }
    }

    /// `finish` was not attempted or hit a transport error: release the claim; the resource
    /// stays `uploading` at full offset and `finishPending` completes it later.
    public func finishSkipped(_ key: ResourceKey, jobId: String) throws {
        _ = try store.modifyIfOwned(key, by: owner(jobId), exactLease: false) { $0.owner = nil }
    }
}

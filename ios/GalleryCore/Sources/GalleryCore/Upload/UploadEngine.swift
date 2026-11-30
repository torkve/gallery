import Foundation

public struct UploadConfig: Sendable {
    /// PATCH body size in the foreground (PROTOCOL.md §6.7 suggests 8–64 MiB).
    public var chunkSize: Int = 16 << 20
    /// Items per `/uploads/check` call (≤ 500).
    public var checkBatch: Int = 200
    /// Resources exported + hashed before the next check round.
    public var hashBatch: Int = 20
    /// Consecutive failures on one upload without progress before giving up for now.
    public var maxTransferRetries: Int = 4
    /// Consecutive transient failures that stop the whole run (network down).
    public var maxConsecutiveFailures: Int = 3
    /// Hash mismatches (content keeps changing) before a resource is marked failed.
    public var maxHashMismatches: Int = 3
    /// Exported copies kept at once (each waits for its upload).
    public var maxStagedBytes: Int64 = 2 << 30
    public init() {}
}

/// Progress callbacks for the UI. All optional.
public protocol UploadListener: Sendable {
    func itemStarted(_ r: ResourceRecord)
    func bytesSent(_ r: ResourceRecord, sent: Int64, total: Int64)
    func exportProgress(_ r: ResourceRecord, fraction: Double)
    func itemFinished(_ r: ResourceRecord)
}

public extension UploadListener {
    func itemStarted(_ r: ResourceRecord) {}
    func bytesSent(_ r: ResourceRecord, sent: Int64, total: Int64) {}
    func exportProgress(_ r: ResourceRecord, fraction: Double) {}
    func itemFinished(_ r: ResourceRecord) {}
}

public struct NoListener: UploadListener { public init() {} }

public enum RunOutcome: Equatable, Sendable {
    /// Nothing due remains.
    case completed
    /// `shouldContinue` returned false (constraints changed, task expiring).
    case stopped
    /// A server- or network-wide condition: try the whole run again after `seconds`.
    case retryLater(seconds: TimeInterval, reason: String)
}

public struct RunSummary: Equatable, Sendable {
    public var hashed = 0
    public var uploaded = 0
    public var linkedKnown = 0
    public var failed = 0
    public var ignored = 0
    public var bytesSent: Int64 = 0
    public var outcome: RunOutcome = .completed
    public init() {}
}

public enum RunMode: Sendable {
    /// Export, hash, check, create and send the bytes in this process.
    case foreground
    /// Stop each resource at `uploading` (token kept): a background `URLSession` task or the
    /// PhotoKit upload extension sends the bytes (PROTOCOL.md §6.7, iOS).
    case prepareOnly
}

/// The per-resource upload state machine of PROTOCOL.md §6: export + hash once →
/// `/uploads/check` (batched) → `POST /uploads` → `PATCH` chunks with `HEAD` offset recovery →
/// `finish`. Every transition is persisted before the next network call, so a killed process
/// resumes where it stopped. Resources owned by a background task or an extension job are
/// never touched here.
public actor UploadEngine {
    private let api: GalleryAPI
    private let store: StateStore
    private let staging: StagingArea
    private let exporter: ResourceExporter
    private let config: UploadConfig
    private let listener: UploadListener
    private let now: @Sendable () -> Date
    private let jitter: @Sendable () -> Double

    private var summary = RunSummary()
    private var consecutiveFailures = 0
    private var admitVideo: @Sendable () -> Bool = { true }
    /// Claim of the current run: resources are claimed before work starts on them, so the
    /// background planner, the upload extension (other process) and a later run skip them.
    private var owner = TransferOwner(kind: .foreground, id: "")
    private var videoAssets: [String: Bool] = [:]

    private struct StopRun: Error { let outcome: RunOutcome }

    public init(api: GalleryAPI, store: StateStore, staging: StagingArea, exporter: ResourceExporter,
                config: UploadConfig = UploadConfig(), listener: UploadListener = NoListener(),
                now: @escaping @Sendable () -> Date = { Date() },
                jitter: @escaping @Sendable () -> Double = { Double.random(in: -1...1) }) {
        self.api = api
        self.store = store
        self.staging = staging
        self.exporter = exporter
        self.config = config
        self.listener = listener
        self.now = now
        self.jitter = jitter
    }

    /// Processes everything due. A `device_revoked` `ApiError` propagates (the caller unpairs).
    /// `admitVideo`: whether resources of video assets may be exported and sent now (the
    /// "videos over cellular" setting); when false they are skipped, not failed.
    public func run(mode: RunMode, allowNetworkDownload: Bool,
                    admitVideo: @escaping @Sendable () -> Bool = { true },
                    shouldContinue: @escaping @Sendable () -> Bool) async throws -> RunSummary {
        summary = RunSummary()
        consecutiveFailures = 0
        self.admitVideo = admitVideo
        videoAssets = [:]
        owner = TransferOwner(kind: .foreground, id: "run-\(UUID().uuidString)", since: now())
        defer { releaseClaims() }
        do {
            summary.outcome = try await loop(mode: mode, allowNetwork: allowNetworkDownload, shouldContinue)
        } catch let stop as StopRun {
            summary.outcome = stop.outcome
        }
        return summary
    }

    /// Lets go of every resource this run still holds.
    private func releaseClaims() {
        for r in (try? store.ownedResources(kind: .foreground)) ?? [] where owner.sameClaim(r.owner) {
            _ = try? store.modifyIfOwned(r.key, by: owner, exactLease: false) { $0.owner = nil }
        }
    }

    /// The run no longer holds a resource it was working on (its lease expired and another
    /// claimant took over, or the row was moved/deleted): drop it without writing.
    struct LostClaim: Error {}

    /// Writes a record this run holds — only while it still holds it, so a stalled run whose
    /// lease expired can never overwrite the new claimant's state or resurrect a moved row.
    private func persist(_ r: ResourceRecord) throws {
        guard try store.replaceIfOwned(r, by: owner) else { throw LostClaim() }
        UploadBookkeeping.recordTerminal(r, store: store, now: now())
        // Counters advance only for committed transitions.
        if r.state == .failed { summary.failed += 1 }
        if r.state == .ignored { summary.ignored += 1 }
    }

    /// `persist` for batch steps: a resource whose claim was lost is skipped, the rest go on.
    private func persistIfHeld(_ r: ResourceRecord) throws {
        do { try persist(r) } catch is LostClaim {}
    }

    /// Claims `r` for this run (lease renewed to now); nil when another run, task, job or
    /// process owns it.
    private func claim(_ r: ResourceRecord) throws -> ResourceRecord? {
        try store.claim(r.key, owner: TransferOwner(kind: .foreground, id: owner.id, since: now()))
    }

    private func loop(mode: RunMode, allowNetwork: Bool, _ shouldContinue: @escaping @Sendable () -> Bool)
        async throws -> RunOutcome {
        while true {
            if !shouldContinue() { return .stopped }
            var progressed = false
            if mode == .foreground {
                // Resume transfers first: they hold server staging space.
                for candidate in try due(.uploading, 20) {
                    if !shouldContinue() { return .stopped }
                    guard let r = try claim(candidate) else { continue }
                    do { try await transfer(r, mode: mode, allowNetwork: allowNetwork, shouldContinue) } catch is LostClaim {}
                    progressed = true
                }
            }
            for candidate in try due(.ready, 20) {
                if !shouldContinue() { return .stopped }
                guard let r = try claim(candidate) else { continue }
                do { try await transfer(r, mode: mode, allowNetwork: allowNetwork, shouldContinue) } catch is LostClaim {}
                progressed = true
            }
            if progressed { continue }
            let toCheck = try due(.hashed, max(1, min(500, config.checkBatch)))
            if !toCheck.isEmpty {
                let claimed = try toCheck.compactMap { try claim($0) }
                if !claimed.isEmpty {
                    do { try await check(claimed) } catch is LostClaim {}
                }
                continue
            }
            let toHash = try due(.discovered, config.hashBatch)
            if toHash.isEmpty { return .completed }
            var hashedAny = false
            for candidate in toHash {
                if !shouldContinue() { return .stopped }
                if staging.totalBytes() >= config.maxStagedBytes { break }
                guard let r = try claim(candidate) else { continue }
                do {
                    if try await hash(r, allowNetwork: allowNetwork, shouldContinue) { hashedAny = true }
                } catch is LostClaim {}
            }
            if !hashedAny {
                // Nothing could be exported now (staging full, all items backing off).
                let stillDue = try due(.discovered, 1)
                if stillDue.isEmpty || staging.totalBytes() >= config.maxStagedBytes { return .completed }
            }
        }
    }

    /// Due resources, without those of video assets while videos are not admitted.
    private func due(_ state: ResourceState, _ limit: Int) throws -> [ResourceRecord] {
        if admitVideo() { return try store.dueResources(state: state, now: now(), limit: limit, ownedBy: owner.id) }
        var out: [ResourceRecord] = []
        for r in try store.dueResources(state: state, now: now(), limit: limit * 10, ownedBy: owner.id) where out.count < limit {
            let video: Bool
            if let v = videoAssets[r.localId] {
                video = v
            } else {
                video = (try store.asset(r.localId))?.mediaKind == .video
                videoAssets[r.localId] = video
            }
            if !video { out.append(r) }
        }
        return out
    }

    // MARK: export + hash

    /// Returns whether the resource moved on (hashed or finished).
    private func hash(_ start: ResourceRecord, allowNetwork: Bool, _ shouldContinue: @escaping @Sendable () -> Bool)
        async throws -> Bool {
        var r = start
        let name = staging.fileName(for: r.key, uti: r.uti, originalFilename: r.originalFilename)
        // Export under a unique temporary name and rename only a completely written, hashed
        // file into place: a concurrent exporter (other process) never sees a partial file.
        let temp = staging.temporaryName(for: name)
        let dest = staging.url(temp)
        let digest: FileDigest
        do {
            let snapshot = r
            try await exporter.export(r, to: dest, allowNetwork: allowNetwork) { [listener] f in
                listener.exportProgress(snapshot, fraction: f)
            }
            digest = try Hashing.sha256(fileAt: dest, shouldContinue: shouldContinue)
            try staging.moveIntoPlace(temp, as: name)
        } catch is Hashing.Cancelled {
            staging.remove(temp)
            throw StopRun(outcome: .stopped)
        } catch let e as ExportError {
            staging.remove(temp)
            if e == .notFound {
                // Gone from the library; the next scan records the deletion.
                transient(&r, e.description, countsTowardsStop: false)
            } else {
                transient(&r, e.description, countsTowardsStop: false)
            }
            try persist(r)
            return false
        } catch {
            staging.remove(temp)
            transient(&r, "read failed: \(error)", countsTowardsStop: false)
            try persist(r)
            return false
        }
        if r.role == .edited, let prior = r.priorSha256, prior == digest.sha256 {
            // Touched but the rendition is byte-identical to the uploaded one.
            staging.remove(name)
            r.state = .done
            r.sha256 = digest.sha256
            r.size = digest.size
            r.priorSha256 = nil
            r.attempts = 0
            r.lastError = nil
            r.updatedAt = now()
            try persist(r)
            summary.hashed += 1
            return true
        }
        r.state = .hashed
        r.sha256 = digest.sha256
        r.size = digest.size
        let previous = r.stagedFile
        r.stagedFile = name
        r.clearUpload()
        r.attempts = 0
        r.lastError = nil
        r.updatedAt = now()
        do {
            try persist(r)
        } catch let lost as LostClaim {
            staging.remove(name) // never referenced: ours alone
            throw lost
        }
        if let previous, previous != name { staging.remove(previous) }
        summary.hashed += 1
        return true
    }

    /// Makes sure the staged copy exists and still has the hashed content.
    private func ensureStaged(_ r: inout ResourceRecord, allowNetwork: Bool) async throws -> URL {
        if let f = r.stagedFile, staging.exists(f), staging.size(f) == r.size { return staging.url(f) }
        let name = staging.fileName(for: r.key, uti: r.uti, originalFilename: r.originalFilename)
        let temp = staging.temporaryName(for: name)
        do {
            try await exporter.export(r, to: staging.url(temp), allowNetwork: allowNetwork) { _ in }
            let digest = try Hashing.sha256(fileAt: staging.url(temp))
            guard digest.sha256 == r.sha256 && digest.size == r.size else {
                throw ContentChanged("the photo library returned different bytes than were hashed")
            }
            try staging.moveIntoPlace(temp, as: name)
        } catch {
            staging.remove(temp)
            throw error
        }
        let previous = r.stagedFile
        r.stagedFile = name
        do {
            try persist(r)
        } catch let lost as LostClaim {
            staging.remove(name)
            throw lost
        }
        if let previous, previous != name { staging.remove(previous) }
        return staging.url(name)
    }

    struct ContentChanged: Error, CustomStringConvertible {
        let description: String
        init(_ d: String) { description = d }
    }

    // MARK: dedupe check

    private func check(_ all: [ResourceRecord]) async throws {
        var batch: [ResourceRecord] = []
        for var r in all {
            if let s = r.sha256, Hex.isSHA256(s), r.size != nil {
                batch.append(r)
            } else {
                // Defensive: an entry without a valid hash would make the whole batch 422.
                r.state = .discovered
                r.sha256 = nil
                r.size = nil
                r.updatedAt = now()
                try persistIfHeld(r)
            }
        }
        if batch.isEmpty { return }
        let results: [UploadCheckResult]
        do {
            results = try await api.checkUploads(batch.map { UploadCheckItem(sha256: $0.sha256 ?? "", size: $0.size ?? 0) })
        } catch {
            try handleRunWide(error)
            for var r in batch {
                transient(&r, describe(error))
                try persistIfHeld(r)
            }
            return
        }
        consecutiveFailures = 0
        for (var r, res) in zip(batch, results) {
            r.updatedAt = now()
            switch res.status {
            case .known(let mediaId, let ignored):
                if ignored {
                    markIgnored(&r)
                } else {
                    // Still POST /uploads: that records this device's asset link and applies
                    // its client_meta (PROTOCOL.md §6.1, follow-up 4).
                    r.state = .ready
                    r.mediaId = mediaId
                }
            case .partial(let uploadId, let offset):
                if uploadId == r.uploadId && r.uploadToken != nil {
                    r.state = .uploading
                    r.uploadOffset = offset
                } else {
                    r.state = .ready
                    r.clearUpload()
                }
            case .new:
                r.state = .ready
                r.clearUpload()
            }
            try persistIfHeld(r)
        }
    }

    // MARK: create + transfer + finish

    private func clientMeta(_ r: ResourceRecord, _ a: AssetRecord?) -> (ClientMeta, SentMeta) {
        var m = ClientMeta()
        m.platform = .ios
        m.localId = r.localId
        m.resourceRole = r.role
        m.originalFileName = r.originalFilename
        let sent = SentMeta(favorite: a?.favorite ?? false, hidden: a?.hidden ?? false, albums: a?.albums ?? [],
                            takenAt: a?.takenAtString, location: a?.location, albumIds: a?.albumIds ?? [])
        if let a {
            m.cloudId = a.cloudId
            m.albums = a.albums
            // Parallel to `albums` (PROTOCOL.md §6.2 `album_ids`).
            m.albumIds = a.albumIds.count == a.albums.count ? a.albumIds : []
            // Only positive claims: `favorite: false` would reset a rating 5 set elsewhere
            // when the content is already known (PROTOCOL.md §7.2).
            m.favorite = a.favorite ? true : nil
            m.hidden = a.hidden ? true : nil
            m.screenshot = a.screenshot ? true : nil
            m.burstId = a.burstId
            m.burstPicked = a.burstId != nil ? a.burstPicked : nil
            m.takenAt = a.takenAtString
            m.timeZone = a.timeZone
            m.utcOffsetMin = a.utcOffsetMin
            m.location = a.location
        }
        return (m, sent)
    }

    private func createRequest(_ r: ResourceRecord, _ a: AssetRecord?) -> (CreateUploadRequest, SentMeta) {
        let (meta, sent) = clientMeta(r, a)
        let mtime = a?.modificationDate.map(RFC3339.format)
        return (CreateUploadRequest(sha256: r.sha256 ?? "", size: r.size ?? 0, fileName: r.originalFilename,
                                    mtime: mtime, clientMeta: meta), sent)
    }

    /// `POST /uploads`; returns the updated record (uploading, done, or unchanged when deferred).
    private func create(_ start: ResourceRecord) async throws -> ResourceRecord {
        var r = start
        let asset = try store.asset(r.localId)
        if asset?.replacesLocalId != nil {
            // Wait until the server moved the link (delta sync runs first): otherwise this
            // resource would be attached to a fresh, unlinked local id.
            r.nextAttemptAt = now().addingTimeInterval(60)
            try persist(r)
            return r
        }
        let (request, sent) = createRequest(r, asset)
        let result = try await api.createUpload(request)
        r.sentMeta = sent
        switch result {
        case .known(let mediaId):
            try done(&r, mediaId: mediaId, uploaded: false)
            summary.linkedKnown += 1
        case .created(let id, let offset, let expires, let token):
            r.state = .uploading
            r.uploadId = id
            r.uploadToken = token
            r.uploadOffset = offset
            r.uploadExpires = expires
            r.updatedAt = now()
            try persist(r)
        }
        return r
    }

    private func done(_ r: inout ResourceRecord, mediaId: OpaqueMediaRef?, uploaded: Bool) throws {
        let claimant = owner
        let ok = try UploadBookkeeping.done(&r, mediaId: mediaId, uploaded: uploaded, store: store, staging: staging,
                                            now: now(), claim: claimant)
        if !ok { throw LostClaim() }
    }

    private func transfer(_ start: ResourceRecord, mode: RunMode, allowNetwork: Bool,
                          _ shouldContinue: @escaping @Sendable () -> Bool) async throws {
        listener.itemStarted(start)
        var r = start
        do {
            if r.state == .ready {
                r = try await create(r)
                if r.state != .uploading || mode == .prepareOnly {
                    consecutiveFailures = 0
                    listener.itemFinished(r)
                    return
                }
            }
            r = try await sendAndFinish(r, allowNetwork: allowNetwork, shouldContinue)
            consecutiveFailures = 0
            listener.itemFinished(r)
        } catch let stop as StopRun {
            throw stop
        } catch let e as ApiError where e.isDeviceRevoked {
            throw e
        } catch let lost as LostClaim {
            throw lost
        } catch {
            let latest: ResourceRecord = ((try? store.resource(r.key)) ?? nil) ?? r
            try handleItemError(latest, error)
        }
    }

    /// Sends the remaining bytes and finishes. `initial` is uploading with id and token.
    private func sendAndFinish(_ initial: ResourceRecord, allowNetwork: Bool,
                               _ shouldContinue: @escaping @Sendable () -> Bool) async throws -> ResourceRecord {
        var r = initial
        guard let size = r.size else { throw ProtocolViolation("uploading without a size") }
        var known: Int64? = r.uploadOffset
        var failuresWithoutProgress = 0
        var finishFailures = 0
        while true {
            if !shouldContinue() {
                r.uploadOffset = known
                r.updatedAt = now()
                try persist(r)
                throw StopRun(outcome: .stopped)
            }
            guard let id = r.uploadId, let token = r.uploadToken else {
                throw ProtocolViolation("uploading without an id or token")
            }
            do {
                let offset: Int64
                if let k = known {
                    offset = k
                } else {
                    offset = try await api.uploadOffset(id: id, token: token)
                    known = offset
                }
                if offset > size { throw ProtocolViolation("server offset \(offset) beyond size \(size)") }
                if offset < size {
                    let file = try await ensureStaged(&r, allowNetwork: allowNetwork)
                    let len = Int(min(Int64(config.chunkSize), size - offset))
                    let chunk = try FileSlicer.read(file, offset: offset, length: len)
                    let next = try await api.appendUpload(id: id, token: token, offset: offset, chunk: chunk)
                    if next < offset || next > size { throw ProtocolViolation("server reported offset \(next) after \(offset)") }
                    if next > offset {
                        failuresWithoutProgress = 0
                    } else {
                        failuresWithoutProgress += 1
                        if failuresWithoutProgress > config.maxTransferRetries {
                            throw TransportError("server accepts no bytes at offset \(offset)")
                        }
                    }
                    summary.bytesSent += next - offset
                    known = next
                    r.uploadOffset = next
                    r.owner = TransferOwner(kind: .foreground, id: owner.id, since: now()) // renew the lease
                    r.updatedAt = now()
                    try persist(r)
                    listener.bytesSent(r, sent: next, total: size)
                    continue
                }
                let res: FinishUploadResponse
                do {
                    res = try await api.finishUpload(id: id, token: token)
                } catch let e as TransportError {
                    // finish is idempotent (§6.5): repeat it after a transport error.
                    finishFailures += 1
                    if finishFailures > config.maxTransferRetries { throw e }
                    continue
                }
                try done(&r, mediaId: res.mediaId, uploaded: true)
                summary.uploaded += 1
                return r
            } catch let e as ApiError {
                switch e.code {
                case ErrorCode.uploadOffsetMismatch, ErrorCode.uploadIncomplete:
                    failuresWithoutProgress += 1
                    if failuresWithoutProgress > config.maxTransferRetries { throw e }
                    known = e.serverOffset // nil → HEAD on the next iteration
                case ErrorCode.uploadTokenInvalid, ErrorCode.uploadExpired:
                    failuresWithoutProgress += 1
                    if failuresWithoutProgress > config.maxTransferRetries { throw e }
                    // Re-issue: same id with the current offset and a fresh token, a new upload
                    // if it expired, or `known` if it was finished meanwhile.
                    r.state = .ready
                    r.clearUpload()
                    r = try await create(r)
                    if r.state != .uploading { return r }
                    known = r.uploadOffset
                default:
                    throw e
                }
            } catch let e as TransportError {
                // Dropped connection: the server keeps what arrived; ask how much (§6.4).
                failuresWithoutProgress += 1
                if failuresWithoutProgress > config.maxTransferRetries { throw e }
                known = nil
            }
        }
    }

    // MARK: error classification

    /// Throws `StopRun` for errors that concern the whole server, not this item.
    private func handleRunWide(_ error: Error) throws {
        if let e = error as? ApiError {
            if e.isDeviceRevoked { throw e }
            if let stop = UploadEngine.runWideStop(e) { throw StopRun(outcome: stop) }
            if e.status >= 500 {
                consecutiveFailures += 1
                if consecutiveFailures >= config.maxConsecutiveFailures {
                    throw StopRun(outcome: .retryLater(seconds: 15 * 60, reason: "server error \(e.status)"))
                }
            }
            return
        }
        if error is TransportError {
            consecutiveFailures += 1
            if consecutiveFailures >= config.maxConsecutiveFailures {
                throw StopRun(outcome: .retryLater(seconds: 5 * 60, reason: describe(error)))
            }
        }
    }

    /// Server-wide conditions (shared with the background coordinator).
    static func runWideStop(_ e: ApiError) -> RunOutcome? {
        switch e.code {
        case ErrorCode.rateLimited:
            return .retryLater(seconds: TimeInterval(max(1, e.retryAfterSeconds ?? 60)), reason: "rate limited")
        case _ where e.status == 429:
            return .retryLater(seconds: TimeInterval(max(1, e.retryAfterSeconds ?? 60)), reason: "rate limited")
        case _ where e.status == 503:
            // Global request limits / maintenance (any 503 code): wait at least Retry-After.
            return .retryLater(seconds: TimeInterval(max(1, e.retryAfterSeconds ?? 15 * 60)),
                               reason: "server unavailable")
        case ErrorCode.insufficientStorage, ErrorCode.quotaExceeded:
            return .retryLater(seconds: 30 * 60, reason: "server storage full (\(e.code))")
        case ErrorCode.scopeMissing:
            return .retryLater(seconds: 6 * 3600, reason: "this device lacks the upload scope")
        case ErrorCode.invalidDpopProof:
            return .retryLater(seconds: 3600, reason: "server rejected the device proof (check the phone's clock)")
        case ErrorCode.serviceUnavailable:
            return .retryLater(seconds: TimeInterval(max(60, e.retryAfterSeconds ?? 15 * 60)), reason: "server unavailable")
        default:
            return nil
        }
    }

    /// Item errors that retrying cannot fix.
    static let permanent: Set<String> = [ErrorCode.uploadSizeExceeded, ErrorCode.unsupportedFormat,
                                         ErrorCode.unsupportedMediaType, ErrorCode.validationFailed]

    private func handleItemError(_ start: ResourceRecord, _ error: Error) throws {
        var r = start
        if error is ContentChanged || error is FileSlicer.ShortFile {
            rehash(&r, String(describing: error))
        } else if let e = error as? ExportError {
            transient(&r, e.description, countsTowardsStop: false)
        } else if let e = error as? ApiError, e.code == ErrorCode.uploadHashMismatch {
            rehash(&r, "server: bytes did not match the hash")
        } else if let e = error as? ApiError, e.code == ErrorCode.contentIgnored {
            markIgnored(&r)
        } else if let e = error as? ApiError, UploadEngine.permanent.contains(e.code) {
            fail(&r, describe(e))
        } else {
            try handleRunWide(error)
            transient(&r, describe(error))
        }
        try persist(r)
    }

    private func markIgnored(_ r: inout ResourceRecord) {
        UploadBookkeeping.markIgnored(&r, store: store, staging: staging, now: now())
    }

    private func fail(_ r: inout ResourceRecord, _ why: String) {
        UploadBookkeeping.fail(&r, why, store: store, staging: staging, now: now())
    }

    private func rehash(_ r: inout ResourceRecord, _ why: String) {
        // A rehash that gives up ends in `.failed`; `persist` counts it once committed.
        _ = UploadBookkeeping.rehash(&r, why, maxMismatches: config.maxHashMismatches, store: store,
                                     staging: staging, now: now())
    }

    private func transient(_ r: inout ResourceRecord, _ why: String, countsTowardsStop: Bool = true) {
        if !countsTowardsStop { consecutiveFailures = 0 }
        r.attempts += 1
        r.nextAttemptAt = now().addingTimeInterval(UploadEngine.backoff(attempt: r.attempts, jitter: jitter()))
        r.lastError = why
        r.updatedAt = now()
    }

    private func describe(_ e: Error) -> String { String(describing: e) }

    /// Exponential backoff 1 min · 2^(n−1), capped at 6 h, ±20 % jitter (`jitter` ∈ [−1, 1]).
    public static func backoff(attempt: Int, jitter: Double) -> TimeInterval {
        let base = 60.0 * pow(2.0, Double(max(0, min(9, attempt - 1))))
        let capped = min(base, 6 * 3600)
        return capped + capped * 0.2 * max(-1, min(1, jitter))
    }
}

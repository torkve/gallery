import Foundation

/// What a library scan found (built by the PhotoKit layer).
public enum ScanResult: Sendable {
    /// Persistent-change history since the stored token.
    case changes(deleted: [String], upserted: [AssetSnapshot], cursor: String)
    /// Full enumeration (first run, expired/unknown token).
    case full(snapshots: [AssetSnapshot], fullAccess: Bool, cursor: String)
    /// A full enumeration was needed but not allowed (upload extension: bounded runtime).
    case skipped
}

public protocol LibraryScanner: Sendable {
    /// `cursor`: the serialised change token stored after the previous scan, or nil.
    /// `allowFull`: a full enumeration may be done when the history cannot be used.
    func scan(since cursor: String?, allowFull: Bool) async throws -> ScanResult
}

public struct CycleReport: Codable, Equatable, Sendable {
    public var startedAt: Date
    public var finishedAt: Date?
    public var scanned: Int = 0
    public var deletionsHeldBack = false
    public var deltasSent = 0
    /// `/sync/assets` failed (uploads went ahead anyway).
    public var deltaError: String?
    /// Library changes the server refused (`invalid`, `rekey_conflict`; see the history).
    public var deltasRefused: Int?
    public var uploaded = 0
    public var linked = 0
    public var failed = 0
    public var bytesSent: Int64 = 0
    /// nil = completed; otherwise why the cycle stopped early.
    public var stopReason: String?
    public var retryAfter: TimeInterval?
}

/// One backup cycle: rules → scan → deltas → uploads → deltas. Used by the foreground app,
/// `BGProcessingTask` / `BGAppRefreshTask` handlers and the upload extension.
public final class SyncCoordinator: @unchecked Sendable {
    private let api: GalleryAPI
    private let store: StateStore
    private let staging: StagingArea
    private let scanner: LibraryScanner
    private let engine: UploadEngine
    private let applier: ScanApplier
    private let deltas: DeltaSync
    private let now: @Sendable () -> Date
    private let cycleLock = NSLock()
    private var cycleRunning = false

    public init(api: GalleryAPI, store: StateStore, staging: StagingArea, scanner: LibraryScanner,
                exporter: ResourceExporter, config: UploadConfig = UploadConfig(),
                listener: UploadListener = NoListener(), now: @escaping @Sendable () -> Date = { Date() }) {
        self.api = api
        self.store = store
        self.staging = staging
        self.scanner = scanner
        self.now = now
        self.engine = UploadEngine(api: api, store: store, staging: staging, exporter: exporter, config: config,
                                   listener: listener, now: now)
        self.applier = ScanApplier(store: store, staging: staging, now: now)
        self.deltas = DeltaSync(api: api, store: store, staging: staging, now: now)
    }

    public var settings: BackupSettings {
        ((try? store.codable(BackupSettings.self, forKey: StoreKey.settings)) ?? nil) ?? BackupSettings()
    }

    public var rules: SyncRules {
        ((try? store.codable(SyncRules.self, forKey: StoreKey.syncRules)) ?? nil) ?? SyncRules()
    }

    /// `GET /sync/state`; re-evaluates exclusions when the rules changed.
    @discardableResult
    public func refreshRules() async throws -> SyncRules {
        let state = try await api.syncState()
        let old = try store.codable(SyncRules.self, forKey: StoreKey.syncRules)
        try store.setCodable(state.rules, forKey: StoreKey.syncRules)
        if old != state.rules {
            try applier.reevaluateExclusions(settings: settings, rules: state.rules)
        }
        return state.rules
    }

    public func updateSettings(_ s: BackupSettings) throws {
        try store.setCodable(s, forKey: StoreKey.settings)
        try applier.reevaluateExclusions(settings: s, rules: rules)
    }

    /// Reason given when a cycle is requested while another one runs in this process.
    public static let busy = "busy"

    /// One cycle. `allowNetworkDownload`: iCloud originals may be fetched now. Cycles do not
    /// overlap within a process (a foreground run and a BG task would otherwise work on the
    /// same resources); a concurrent request returns at once with `stopReason == busy`.
    public func runCycle(mode: RunMode, allowNetworkDownload: Bool, allowFullScan: Bool = true,
                         admitVideo: @escaping @Sendable () -> Bool = { true },
                         shouldContinue: @escaping @Sendable () -> Bool) async throws -> CycleReport {
        guard beginCycle() else {
            var busy = CycleReport(startedAt: now())
            busy.stopReason = Self.busy
            busy.finishedAt = now()
            return busy
        }
        defer { endCycle() }
        return try await cycle(mode: mode, allowNetworkDownload: allowNetworkDownload, allowFullScan: allowFullScan,
                               admitVideo: admitVideo, shouldContinue: shouldContinue)
    }

    private func beginCycle() -> Bool {
        cycleLock.lock()
        defer { cycleLock.unlock() }
        if cycleRunning { return false }
        cycleRunning = true
        return true
    }

    private func endCycle() {
        cycleLock.lock()
        cycleRunning = false
        cycleLock.unlock()
    }

    /// Claims of runs that died (crash, kill) expire after this long. Running engines renew
    /// their lease on every uploaded chunk; a single export can take long (iCloud video).
    public static let staleClaimAge: TimeInterval = 6 * 3600

    /// Start-of-cycle housekeeping: expired engine claims, pending merge actions, staging
    /// files nobody references.
    public func housekeeping() throws {
        for r in try store.ownedResources(kind: .foreground) {
            guard let o = r.owner else { continue }
            let age = o.since.map { now().timeIntervalSince($0) } ?? .infinity
            if age > Self.staleClaimAge {
                // Conditional on the lease being unchanged: a run that renewed it keeps it.
                _ = try store.modifyIfOwned(r.key, by: o, exactLease: true) { $0.owner = nil }
            }
        }
        try applier.applyPendingRekeys(settings: settings, rules: rules, zone: CaptureZone.current(at: now()))
        try applier.applyPendingActions()
        var keep = try store.referencedStagedFiles()
        keep.insert(BackgroundTransferCoordinator.emptyBodyFile)
        staging.clean(keep: keep, now: now())
    }

    private func cycle(mode: RunMode, allowNetworkDownload: Bool, allowFullScan: Bool,
                       admitVideo: @escaping @Sendable () -> Bool,
                       shouldContinue: @escaping @Sendable () -> Bool) async throws -> CycleReport {
        var report = CycleReport(startedAt: now())
        defer { try? store.setCodable(report, forKey: StoreKey.lastRun) }
        try housekeeping()
        let currentRules: SyncRules
        do {
            currentRules = try await refreshRules()
        } catch let e as ApiError where e.isDeviceRevoked {
            throw e
        } catch let e as ApiError where e.isBackpressure {
            // 429 / 503 + Retry-After (global request limits): no request before it passed.
            stop(&report, e)
            return report
        } catch {
            // Offline or server trouble: work with the stored rules; uploads will tell.
            currentRules = rules
        }
        let s = settings

        let cursor = try store.codable(String.self, forKey: StoreKey.syncCursor)
        let scan = try await scanner.scan(since: cursor, allowFull: allowFullScan)
        var newCursor: String?
        switch scan {
        case .skipped:
            newCursor = nil
        case .changes(let deleted, let upserted, let c):
            try applier.applyChanges(deleted: deleted, upserted: upserted, settings: s, rules: currentRules,
                                     zone: CaptureZone.current(at: now()))
            report.scanned = upserted.count + deleted.count
            newCursor = c
        case .full(let snapshots, let fullAccess, let c):
            let summary = try applier.applyFullScan(snapshots, fullAccess: fullAccess, settings: s, rules: currentRules,
                                                    zone: CaptureZone.current(at: now()))
            report.scanned = snapshots.count
            report.deletionsHeldBack = summary.deletionsHeldBack
            newCursor = c
        }
        if let newCursor { try store.setCodable(newCursor, forKey: StoreKey.syncCursor) }
        if !shouldContinue() { report.stopReason = "stopped"; report.finishedAt = now(); return report }

        // Deltas first (a re-keyed asset must move its link before more uploads), but a
        // failing /sync/assets (no `sync` scope, server trouble) must not block uploads.
        do {
            report.deltasSent += try await sendDeltas(rules: currentRules, settings: s, cursor: newCursor, report: &report)
        } catch let e as ApiError where e.isDeviceRevoked {
            throw e
        } catch let e as ApiError where e.isBackpressure {
            stop(&report, e)
            return report
        } catch {
            report.deltaError = String(describing: error)
        }
        // Unfinished uploads given up since the last cycle: free their server staging.
        do {
            try await deltas.discardAbandonedUploads()
        } catch let e as ApiError where e.isBackpressure {
            stop(&report, e)
            return report
        } catch {
            // Best effort: queued again, the server also expires them.
        }

        let run = try await engine.run(mode: mode, allowNetworkDownload: allowNetworkDownload, admitVideo: admitVideo,
                                       shouldContinue: shouldContinue)
        report.uploaded = run.uploaded
        report.linked = run.linkedKnown
        report.failed = run.failed
        report.bytesSent = run.bytesSent
        switch run.outcome {
        case .completed: break
        case .stopped: report.stopReason = "stopped"
        case .retryLater(let secs, let why):
            report.stopReason = why
            report.retryAfter = secs
        }
        if run.uploaded + run.linkedKnown > 0 && shouldContinue() && report.retryAfter == nil {
            do {
                report.deltasSent += try await sendDeltas(rules: currentRules, settings: s, cursor: nil, report: &report)
            } catch let e as ApiError where e.isDeviceRevoked {
                throw e
            } catch let e as ApiError where e.isBackpressure {
                stop(&report, e)
            } catch {
                report.deltaError = String(describing: error)
            }
        }
        try? store.pruneHistory(keep: 2000)
        report.finishedAt = now()
        return report
    }

    private func stop(_ report: inout CycleReport, _ e: ApiError) {
        let outcome = UploadEngine.runWideStop(e) ?? .retryLater(seconds: 60, reason: e.description)
        if case .retryLater(let secs, let why) = outcome {
            report.stopReason = why
            report.retryAfter = secs
        }
        report.finishedAt = now()
    }

    /// One delta pass; when the server refused deletions for its per-call cap (it is lower
    /// than the stored rules say), the rules are refreshed and the pass repeated once.
    private func sendDeltas(rules: SyncRules, settings s: BackupSettings, cursor: String?,
                            report: inout CycleReport) async throws -> Int {
        var summary: DeltaSummary
        do {
            summary = try await deltas.run(rules: rules, userAllowsDeletions: s.propagateDeletions, cursor: cursor)
            if summary.capRejected > 0 {
                let fresh = try await refreshRules()
                let again = try await deltas.run(rules: fresh, userAllowsDeletions: s.propagateDeletions, cursor: cursor)
                merge(&summary, again)
            }
        } catch is DeltaSync.DeleteCapChanged {
            let fresh = try await refreshRules()
            summary = try await deltas.run(rules: fresh, userAllowsDeletions: s.propagateDeletions, cursor: cursor)
        }
        if summary.refused > 0 { report.deltasRefused = (report.deltasRefused ?? 0) + summary.refused }
        return summary.sent
    }

    private func merge(_ a: inout DeltaSummary, _ b: DeltaSummary) {
        a.sent += b.sent
        a.applied += b.applied
        a.refused += b.refused
    }

    /// Status for the UI.
    public func status() throws -> BackupStatus {
        let counts = try store.resourceCounts()
        return BackupStatus(counts: counts, lastRun: try store.codable(CycleReport.self, forKey: StoreKey.lastRun),
                            recent: try store.history(limit: 200))
    }
}

public struct BackupStatus: Equatable, Sendable {
    public var counts: [ResourceState: Int]
    public var lastRun: CycleReport?
    public var recent: [HistoryEntry]

    public var pending: Int {
        [.discovered, .hashed, .ready, .uploading].reduce(0) { $0 + (counts[$1] ?? 0) }
    }
    public var done: Int { counts[.done] ?? 0 }
    public var failed: Int { counts[.failed] ?? 0 }
}

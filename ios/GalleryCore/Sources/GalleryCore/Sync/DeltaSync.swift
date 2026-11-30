import Foundation

/// Splits deltas into `/sync/assets` calls: ≤ `maxAssets` assets and ≤ `maxDeletions`
/// deletions each (PROTOCOL.md §7.2).
public enum DeltaPlanner {
    public static let maxAssetsPerCall = 1000

    public struct DeletionsNotAllowed: Error {}

    public static func plan(_ deltas: [AssetDelta], maxDeletions: Int,
                            maxAssets: Int = maxAssetsPerCall) throws -> [[AssetDelta]] {
        precondition(maxAssets > 0)
        var batches: [[AssetDelta]] = []
        var current: [AssetDelta] = []
        var deletions = 0
        for d in deltas {
            if d.isDeletion && maxDeletions <= 0 { throw DeletionsNotAllowed() }
            if current.count == maxAssets || (d.isDeletion && deletions == maxDeletions) {
                batches.append(current)
                current = []
                deletions = 0
            }
            current.append(d)
            if d.isDeletion { deletions += 1 }
        }
        if !current.isEmpty { batches.append(current) }
        return batches
    }

    /// The delta for one asset, or nil when nothing needs saying. Deletions only when both
    /// the server rules and the user allow them (`propagate`).
    public static func delta(for a: AssetRecord, propagate: Bool) -> AssetDelta? {
        guard a.linked else { return nil }
        if a.deletedLocally {
            return propagate ? AssetDelta(localId: a.localId, deleted: true) : nil
        }
        var d = AssetDelta(localId: a.localId)
        var any = false
        if let old = a.replacesLocalId { d.replacesLocalId = old; d.cloudId = a.cloudId; any = true }
        if a.favorite != (a.syncedFavorite ?? false) { d.favorite = a.favorite; any = true }
        if a.hidden != (a.syncedHidden ?? false) { d.hidden = a.hidden; any = true }
        if a.albumsChanged {
            d.albums = a.albums
            // `album_ids` only when parallel (same length and order), else the item is invalid.
            if a.albumIds.count == a.albums.count { d.albumIds = a.albumIds }
            any = true
        }
        if a.revertPending { d.edited = false; any = true }
        if let t = a.takenAtString, a.syncedTakenAt != nil, t != a.syncedTakenAt { d.takenAt = t; any = true }
        if let l = a.location, a.syncedLocation != nil, l != a.syncedLocation { d.location = l; any = true }
        return any ? d : nil
    }
}

public struct DeltaSummary: Equatable, Sendable {
    public var sent = 0
    public var applied = 0
    public var deletionsSent = 0
    public var relinkNeeded = 0
    public var forgotten = 0
    /// `rejected`/`not_owner`: the creator-only fields were dropped (final, acknowledged).
    public var notOwner = 0
    /// Kept pending for a later call: `delete_cap_exceeded` and outcomes this client does not know.
    public var keptPending = 0
    /// Deletions the server refused for its per-call cap (the caller refreshes the rules).
    public var capRejected = 0
    /// Refused as `invalid` / `rekey_conflict` (surfaced in the history, retried with backoff).
    public var refused = 0
    public init() {}
}

/// Sends album / favourite / hidden / date / location changes, reverted edits, re-keyed
/// ids and deletions of already-uploaded assets (PROTOCOL.md §7.2). Device-scope rules:
///
/// - only assets this device uploaded or linked are ever sent;
/// - a deletion is sent only when the server's `propagate_deletions` is true **and** the
///   user enabled it in the app; the server then only moves the item to its trash;
/// - deletions per call never exceed `max_deletions_per_call`.
///
/// Per-item outcomes: `applied`/`unchanged`/`ignored` and `rejected`+`not_owner` acknowledge
/// what was sent (a `not_owner` refusal is final: the server never accepts creator-only
/// fields for an item this device merely linked); `rejected`+`delete_cap_exceeded` and
/// unknown outcomes keep the item pending for the next call; `invalid`/`rekey_conflict`
/// are recorded as per-item errors and retried with exponential backoff.
///
/// A local deletion that will not be propagated just forgets the asset locally.
public final class DeltaSync: @unchecked Sendable {
    public struct DeleteCapChanged: Error {}
    public static let limit = 20_000

    private let api: GalleryAPI
    private let store: StateStore
    private let staging: StagingArea?
    private let now: @Sendable () -> Date
    private let jitter: @Sendable () -> Double
    /// Assets read per pass (`limit`; tests use small values).
    private let fetchLimit: Int

    public init(api: GalleryAPI, store: StateStore, staging: StagingArea? = nil,
                now: @escaping @Sendable () -> Date = { Date() },
                jitter: @escaping @Sendable () -> Double = { Double.random(in: -1...1) },
                fetchLimit: Int = DeltaSync.limit) {
        self.api = api
        self.store = store
        self.staging = staging
        self.now = now
        self.jitter = jitter
        self.fetchLimit = max(1, fetchLimit)
    }

    /// `cursor`: the serialised PhotoKit change token that the local state now reflects, or
    /// nil to keep the stored one. The server stores a cursor only for a call in which no
    /// item was rejected (§7.2 "Cursor"), so it is sent only with the last call of the run
    /// and only when no earlier call left an item pending; the server cursor recorded
    /// locally is always the one the response reports.
    public func run(rules: SyncRules, userAllowsDeletions: Bool, cursor: String?) async throws -> DeltaSummary {
        let propagate = rules.propagateDeletions && userAllowsDeletions && rules.maxDeletionsPerCall > 0
        var summary = DeltaSummary()
        var deltas: [AssetDelta] = []
        var byId: [String: AssetRecord] = [:]
        let t = now()
        // One more than the pass handles: when the store holds more, this pass does not
        // reflect the whole local state and must not hand the server its cursor.
        var due = try store.assetsNeedingDelta(limit: fetchLimit + 1)
        let truncated = due.count > fetchLimit
        if truncated {
            due.removeLast(due.count - fetchLimit)
            summary.keptPending += 1
        }
        for a in due {
            guard let d = DeltaPlanner.delta(for: a, propagate: propagate) else {
                if a.deletedLocally {
                    try store.deleteAsset(a.localId)
                    summary.forgotten += 1
                }
                continue
            }
            // Backing off after the server refused this item (invalid / rekey_conflict).
            if let at = a.deltaRetryAt, at > t { summary.keptPending += 1; continue }
            deltas.append(d)
            byId[a.localId] = a
        }
        if deltas.isEmpty {
            if let cursor, summary.keptPending == 0 { try await storeCursorOnly(cursor) }
            return summary
        }
        let batches = try DeltaPlanner.plan(deltas, maxDeletions: propagate ? rules.maxDeletionsPerCall : 0)
        for (i, batch) in batches.enumerated() {
            let sendCursor = i == batches.count - 1 && summary.keptPending == 0 && summary.refused == 0 ? cursor : nil
            let resp: SyncAssetsResponse
            do {
                resp = try await api.syncAssets(SyncAssetsRequest(cursor: sendCursor, assets: batch))
            } catch let e as ApiError where e.code == ErrorCode.deleteCapExceeded {
                // An older server failing the whole call for a lowered cap: the caller
                // refreshes the rules and retries.
                throw DeleteCapChanged()
            }
            summary.sent += batch.count
            summary.deletionsSent += batch.filter(\.isDeletion).count
            let sent = Dictionary(batch.map { ($0.localId, $0) }, uniquingKeysWith: { x, _ in x })
            var answered = Set<String>()
            for res in resp.results {
                guard let a = byId[res.localId], let d = sent[res.localId], answered.insert(res.localId).inserted
                else { continue }
                switch res.outcome {
                case .applied, .unchanged, .ignored:
                    if res.outcome == .applied { summary.applied += 1 }
                    try acknowledge(a, d)
                case .rejected:
                    switch res.reason {
                    case .notOwner?:
                        // The link's own fields were applied; creator-only fields never will be.
                        summary.notOwner += 1
                        try acknowledge(a, d)
                    case .deleteCapExceeded?:
                        summary.keptPending += 1
                        summary.capRejected += 1
                    case .invalid?, .rekeyConflict?, .unknown?, nil:
                        summary.refused += 1
                        try refuse(a, d, reason: res.reason)
                    }
                case .notLinked:
                    if d.isDeletion {
                        try store.deleteAsset(a.localId)
                    } else {
                        // The server lost the link (media purged, re-key unknown): check and
                        // POST /uploads again, which re-links or re-uploads as appropriate.
                        summary.relinkNeeded += 1
                        try relink(a)
                    }
                case .unknown:
                    // A newer server's outcome: never acknowledged, sent again later.
                    summary.keptPending += 1
                }
            }
            // Items the response did not mention stay pending.
            summary.keptPending += batch.filter { !answered.contains($0.localId) }.count
            try recordServerCursor(resp.cursor)
            try store.appendHistory(HistoryEntry(at: now(), kind: .deltaSent,
                                                 message: "sent \(batch.count) library changes"))
        }
        return summary
    }

    /// The response always carries the cursor stored after the call (nil: none stored).
    private func recordServerCursor(_ c: String?) throws {
        try store.setCodable(c, forKey: StoreKey.serverCursor)
    }

    private func storeCursorOnly(_ cursor: String) async throws {
        let stored = try store.codable(String.self, forKey: StoreKey.serverCursor)
        if stored == cursor { return }
        let resp = try await api.syncAssets(SyncAssetsRequest(cursor: cursor, assets: []))
        try recordServerCursor(resp.cursor)
    }

    private func acknowledge(_ a: AssetRecord, _ d: AssetDelta) throws {
        if d.isDeletion {
            try store.deleteAsset(a.localId)
            return
        }
        // Re-read: the asset may have changed while the call was in flight; only what was
        // actually sent is marked as synced.
        guard var cur = try store.asset(a.localId) else { return }
        if let f = d.favorite { cur.syncedFavorite = f }
        if let h = d.hidden { cur.syncedHidden = h }
        if let al = d.albums {
            cur.syncedAlbums = al
            cur.syncedAlbumIds = d.albumIds
        }
        if d.edited == false { cur.revertPending = false }
        if let t = d.takenAt { cur.syncedTakenAt = t }
        if let l = d.location { cur.syncedLocation = l }
        if d.replacesLocalId != nil && cur.replacesLocalId == d.replacesLocalId { cur.replacesLocalId = nil }
        cur.deltaFailures = nil
        cur.deltaRetryAt = nil
        cur.deltaError = nil
        cur.updatedAt = now()
        try store.upsertAsset(cur)
    }

    /// `invalid` / `rekey_conflict`: nothing was applied. Shown as a per-item error and sent
    /// again only after an exponential backoff (the phone state may change meanwhile). A
    /// `rekey_conflict` can never succeed — the new id already has its own link — so the
    /// re-key is dropped (uploads of the asset no longer wait for it) and only the rest of
    /// the delta is retried.
    private func refuse(_ a: AssetRecord, _ d: AssetDelta, reason: AssetRejection?) throws {
        let why = reason?.wire ?? "rejected"
        guard var cur = try store.asset(a.localId) else { return }
        let failures = (cur.deltaFailures ?? 0) + 1
        cur.deltaFailures = failures
        cur.deltaRetryAt = now().addingTimeInterval(UploadEngine.backoff(attempt: failures, jitter: jitter()))
        cur.deltaError = "server refused the library change: \(why)"
        if reason == .rekeyConflict, d.replacesLocalId != nil, cur.replacesLocalId == d.replacesLocalId {
            cur.replacesLocalId = nil
        }
        cur.updatedAt = now()
        try store.upsertAsset(cur)
        try store.appendHistory(HistoryEntry(at: now(), kind: .error, localId: a.localId,
                                             message: cur.deltaError ?? why))
    }

    private func relink(_ a: AssetRecord) throws {
        guard var cur = try store.asset(a.localId) else { return }
        cur.linked = false
        cur.mediaId = nil
        cur.syncedAlbums = nil
        cur.syncedAlbumIds = nil
        cur.syncedFavorite = nil
        cur.syncedHidden = nil
        cur.syncedTakenAt = nil
        cur.syncedLocation = nil
        cur.revertPending = false
        cur.replacesLocalId = nil
        cur.deltaFailures = nil
        cur.deltaRetryAt = nil
        cur.deltaError = nil
        cur.updatedAt = now()
        try store.upsertAsset(cur)
        var abandoned: [AbandonedUpload] = []
        for var r in try store.resources(of: a.localId) where r.owner == nil {
            if let u = AbandonedUpload.dropped(r, nil) { abandoned.append(u) }
            if r.state == .done || r.state == .failed {
                r.state = .discovered
                r.sha256 = nil
                r.size = nil
            } else if r.state == .ready || r.state == .uploading {
                r.state = r.sha256 != nil && r.stagedFile != nil ? .hashed : .discovered
            }
            r.clearUpload()
            r.mediaId = nil
            r.priorSha256 = nil
            r.attempts = 0
            r.nextAttemptAt = .distantPast
            r.updatedAt = now()
            try store.upsertResource(r)
        }
        try store.noteAbandoned(abandoned)
    }

    /// `DELETE /uploads/{id}` for uploads this device gave up (`AbandonedUpload`), at most
    /// `limit` per call (bounded background runtime), best effort: a transport failure or
    /// server trouble queues the rest again. Returns how many were discarded (or already gone).
    @discardableResult
    public func discardAbandonedUploads(limit: Int = 50) async throws -> Int {
        let all = try store.takeAbandoned()
        let queued = Array(all.prefix(max(0, limit)))
        try store.noteAbandoned(Array(all.dropFirst(queued.count)))
        var done = 0
        for (i, u) in queued.enumerated() {
            do {
                try await api.discardUpload(id: u.uploadId, token: u.token)
                done += 1
            } catch let e as ApiError where !e.isBackpressure && e.status < 500 {
                done += 1 // refused for good (e.g. bad request): nothing more to do
            } catch {
                try store.noteAbandoned(Array(queued[i...]))
                throw error
            }
        }
        return done
    }
}

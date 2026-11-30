import Foundation

/// Persistence the engine, the delta sync and the UI need. The app uses [SQLiteStateStore]
/// in the shared app-group container (the upload extension opens the same file); tests use
/// [InMemoryStateStore]. Implementations are thread-safe; every call is atomic.
public protocol StateStore: AnyObject, Sendable {
    func asset(_ localId: String) throws -> AssetRecord?
    func upsertAsset(_ asset: AssetRecord) throws
    /// Deletes the asset and all its resources.
    func deleteAsset(_ localId: String) throws
    func allAssetIds() throws -> [String]
    func assetsNeedingDelta(limit: Int) throws -> [AssetRecord]
    func asset(cloudId: String) throws -> AssetRecord?

    func resource(_ key: ResourceKey) throws -> ResourceRecord?
    func resources(of localId: String) throws -> [ResourceRecord]
    /// Writes `resource`. With `preservingPendingAction` (the default) a pending action that
    /// was recorded meanwhile (by the merge, possibly in another process) survives a write of
    /// an older snapshot that has none; only the merge and `applyPendingActions` pass false.
    func upsertResource(_ resource: ResourceRecord, preservingPendingAction: Bool) throws
    func deleteResource(_ key: ResourceKey) throws
    /// Resources in `state` whose `nextAttemptAt` ≤ `now`, unowned or (with `ownedBy`) claimed
    /// by that owner id, originals first, then oldest.
    func dueResources(state: ResourceState, now: Date, limit: Int, ownedBy: String?) throws -> [ResourceRecord]
    /// Atomically (also across processes) sets `owner` when the resource is unowned or already
    /// held by the same claimant; returns the claimed record, or nil when someone else owns it.
    func claim(_ key: ResourceKey, owner: TransferOwner) throws -> ResourceRecord?
    /// Atomically applies `change` to the current row when it is still held by `expected`
    /// (same claimant; with `exactLease` also the same lease time). Returns whether it did.
    /// Used to release / take back claims without overwriting newer fields.
    func modifyIfOwned(_ key: ResourceKey, by expected: TransferOwner, exactLease: Bool,
                       _ change: (inout ResourceRecord) -> Void) throws -> Bool
    func resourcesWithPendingAction() throws -> [ResourceRecord]
    /// One atomic step: while `expected` still holds the resource, replace it with `r` (the
    /// stored pending action survives) and apply `updateAsset` to its asset. False (nothing
    /// written) when the claim was lost or the row is gone.
    func completeIfOwned(_ r: ResourceRecord, by expected: TransferOwner,
                         updateAsset: (inout AssetRecord) -> Void) throws -> Bool
    /// Atomically moves asset `oldId` and its resources to `newId` (re-keying, follow-up 7),
    /// remembering `oldId` as `replacesLocalId` when the asset is linked. Refuses (returns
    /// false, nothing changed) while any resource of the asset is owned: the transfer (maybe
    /// in the other process) still writes under the old key.
    func rekey(_ oldId: String, to newId: String, now: Date) throws -> Bool
    /// `rekey`, but a record already present under `newId` (created by a scan that had not
    /// seen the pending pair) is removed in the same atomic step — only when it is fresh
    /// (never linked) and unowned. Returns the staged files of that removed record to delete,
    /// or nil when nothing changed (old owned, destination linked/owned, old missing).
    func rekeyFolding(_ oldId: String, to newId: String, now: Date) throws -> [String]?
    /// `rekeyFolding` that also requires, in the same atomic step, that the pending row for
    /// `oldId` still names `newId` (another process may have queued a newer destination), and
    /// returns the row's snapshot as of that step (the latest one any scan stored).
    func completePendingRekey(_ oldId: String, to newId: String, now: Date) throws -> CompletedRekey?

    /// Pending re-keys (moves that wait for a transfer to let go), one row per old id, kept
    /// atomically in the store so the app and the extension cannot overwrite each other.
    /// Adding again for the same old id replaces the destination/snapshot (latest wins).
    func addPendingRekey(_ p: PendingRekey) throws
    func pendingRekeys() throws -> [PendingRekey]
    /// Removes the row only if it still names `newId` (a newer destination stays). Returns
    /// whether it removed it.
    @discardableResult
    func removePendingRekey(oldId: String, newId: String) throws -> Bool
    /// Replaces the snapshot of the pending row for `oldId` only while it still names `newId`.
    func updatePendingRekeySnapshot(oldId: String, newId: String, snapshot: AssetSnapshot) throws -> Bool
    /// Chained re-key (the pending destination `expected` vanished and the same asset
    /// reappeared as `newId`), as one atomic step that re-checks the stored state: only while
    /// the pending row for `oldId` still names `expected` (not completed) and no record exists
    /// under `expected`, either moves `oldId` → `newId` now (as `rekeyFolding`; the row is
    /// removed) or — while the move must wait — retargets the row to `newId` with `snapshot`.
    /// Otherwise nothing changes (`.stale`): another process completed or retargeted it.
    func retargetPendingRekey(oldId: String, from expected: String, to newId: String, snapshot: AssetSnapshot?,
                              now: Date) throws -> RetargetOutcome
    /// Staged file names referenced by any resource.
    func referencedStagedFiles() throws -> Set<String>
    /// Resources with a transfer owner of `kind`.
    func ownedResources(kind: TransferOwner.Kind) throws -> [ResourceRecord]
    func resourceCounts() throws -> [ResourceState: Int]

    func value(forKey key: String) throws -> Data?
    func setValue(_ value: Data?, forKey key: String) throws
    /// Atomic read-modify-write of one key/value entry (also across processes); `change`
    /// returns the new value (nil removes the entry).
    func updateValue(forKey key: String, _ change: (Data?) throws -> Data?) throws

    func appendHistory(_ entry: HistoryEntry) throws
    func history(limit: Int) throws -> [HistoryEntry]
    func pruneHistory(keep: Int) throws
}

public extension StateStore {
    /// Replaces the stored record with `r` only while `expected` still holds it (a pending
    /// action recorded meanwhile survives). False when the claim was lost or the row is gone.
    func replaceIfOwned(_ r: ResourceRecord, by expected: TransferOwner) throws -> Bool {
        try modifyIfOwned(r.key, by: expected, exactLease: false) { cur in
            // Claimants never set pending actions (only the merge does, on unowned rows), so
            // the stored one is always the current one.
            let pending = cur.pendingAction
            cur = r
            cur.pendingAction = pending
        }
    }

    func upsertResource(_ resource: ResourceRecord) throws {
        try upsertResource(resource, preservingPendingAction: true)
    }

    func dueResources(state: ResourceState, now: Date, limit: Int) throws -> [ResourceRecord] {
        try dueResources(state: state, now: now, limit: limit, ownedBy: nil)
    }

    func codable<T: Decodable>(_ type: T.Type, forKey key: String) throws -> T? {
        guard let d = try value(forKey: key) else { return nil }
        return try JSONDecoder().decode(T.self, from: d)
    }

    func setCodable<T: Encodable>(_ value: T?, forKey key: String) throws {
        try setValue(value.map { try JSONEncoder().encode($0) }, forKey: key)
    }

    /// Queues uploads to discard with `DELETE /uploads/{id}` (see `AbandonedUpload`).
    func noteAbandoned(_ uploads: [AbandonedUpload]) throws {
        guard !uploads.isEmpty else { return }
        try updateValue(forKey: StoreKey.abandonedUploads) { data in
            var list = (data.flatMap { try? JSONDecoder().decode([AbandonedUpload].self, from: $0) }) ?? []
            for u in uploads where !list.contains(u) { list.append(u) }
            // Bounded: the server expires forgotten uploads by itself (about 24 h).
            return try JSONEncoder().encode(Array(list.suffix(500)))
        }
    }

    /// Atomically takes the queued uploads out of the store.
    func takeAbandoned() throws -> [AbandonedUpload] {
        var out: [AbandonedUpload] = []
        try updateValue(forKey: StoreKey.abandonedUploads) { data in
            out = (data.flatMap { try? JSONDecoder().decode([AbandonedUpload].self, from: $0) }) ?? []
            return nil
        }
        return out
    }
}

/// Result of `StateStore.retargetPendingRekey`.
public enum RetargetOutcome: Equatable, Sendable {
    /// Moved now (the pending row is gone); staged files of a folded destination to delete.
    case moved(stagedFiles: [String])
    /// The old record cannot move yet: the row now names the new destination.
    case deferred
    /// The stored row no longer matches (completed or retargeted elsewhere): nothing changed.
    case stale
}

/// A re-key `oldId` → `newId` that waits for a transfer to release the old resources. The
/// latest snapshot of the new id is kept so nothing a later scan reported is lost.
public struct PendingRekey: Codable, Equatable, Sendable {
    public var oldId: String
    public var newId: String
    public var snapshot: AssetSnapshot?
    /// The move was done (row kept until its snapshot is merged); snapshot updates refused.
    public var completed: Bool
    /// When the move was done (= the moved asset's `updatedAt` until a scan merges into it).
    public var completedAt: Date?
    public init(oldId: String, newId: String, snapshot: AssetSnapshot?, completed: Bool = false) {
        self.oldId = oldId; self.newId = newId; self.snapshot = snapshot; self.completed = completed
    }
    enum CodingKeys: String, CodingKey { case oldId, newId, snapshot, completed, completedAt }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        oldId = try c.decode(String.self, forKey: .oldId)
        newId = try c.decode(String.self, forKey: .newId)
        snapshot = try c.decodeIfPresent(AssetSnapshot.self, forKey: .snapshot)
        completed = try c.decodeIfPresent(Bool.self, forKey: .completed) ?? false
        completedAt = try c.decodeIfPresent(Date.self, forKey: .completedAt)
    }
}

public struct CompletedRekey: Equatable, Sendable {
    /// Staged files of a folded destination record, to delete.
    public var stagedFiles: [String]
    public var snapshot: AssetSnapshot?
}

/// Keys of the key/value part of the store.
public enum StoreKey {
    public static let syncCursor = "sync.cursor"           // String: serialised PhotoKit change token
    public static let serverCursor = "sync.serverCursor"   // String: cursor last acknowledged by the server
    public static let syncRules = "sync.rules"             // SyncRules
    public static let settings = "settings"                // BackupSettings
    public static let lastRun = "run.last"                 // RunReport
    public static let abandonedUploads = "uploads.abandoned" // [AbandonedUpload]
}

func resourceSortKey(_ r: ResourceRecord) -> (Int, Date) { (r.role.rank, r.updatedAt) }

/// In-memory store with the same semantics as [SQLiteStateStore]. Not final: tests subclass
/// it to interleave "another process" between a caller's reads and its atomic step.
public class InMemoryStateStore: StateStore, @unchecked Sendable {
    private let lock = NSLock()
    private var assets: [String: AssetRecord] = [:]
    private var resourcesByKey: [ResourceKey: ResourceRecord] = [:]
    private var kv: [String: Data] = [:]
    private var log: [HistoryEntry] = []
    private var rekeys: [String: PendingRekey] = [:]

    public init() {}

    private func locked<T>(_ body: () throws -> T) rethrows -> T {
        lock.lock()
        defer { lock.unlock() }
        return try body()
    }

    public func asset(_ localId: String) -> AssetRecord? { locked { assets[localId] } }
    public func upsertAsset(_ asset: AssetRecord) { locked { assets[asset.localId] = asset } }
    public func deleteAsset(_ localId: String) {
        locked {
            assets[localId] = nil
            resourcesByKey = resourcesByKey.filter { $0.key.localId != localId }
        }
    }
    public func allAssetIds() -> [String] { locked { Array(assets.keys).sorted() } }
    public func assetsNeedingDelta(limit: Int) -> [AssetRecord] {
        locked { Array(assets.values.filter(\.needsDelta).sorted { $0.localId < $1.localId }.prefix(limit)) }
    }
    public func asset(cloudId: String) -> AssetRecord? {
        locked { assets.values.filter { $0.cloudId == cloudId }.min { $0.localId < $1.localId } }
    }

    public func resource(_ key: ResourceKey) -> ResourceRecord? { locked { resourcesByKey[key] } }
    public func resources(of localId: String) -> [ResourceRecord] {
        locked { resourcesByKey.values.filter { $0.localId == localId }.sorted { $0.role < $1.role } }
    }
    public func upsertResource(_ resource: ResourceRecord) { upsertResource(resource, preservingPendingAction: true) }
    public func upsertResource(_ resource: ResourceRecord, preservingPendingAction: Bool) {
        locked {
            var r = resource
            if preservingPendingAction, r.pendingAction == nil, let p = resourcesByKey[r.key]?.pendingAction {
                r.pendingAction = p
            }
            resourcesByKey[r.key] = r
        }
    }
    public func deleteResource(_ key: ResourceKey) { locked { resourcesByKey[key] = nil } }
    public func dueResources(state: ResourceState, now: Date, limit: Int, ownedBy: String?) -> [ResourceRecord] {
        locked {
            Array(resourcesByKey.values
                .filter { $0.state == state && $0.nextAttemptAt <= now
                    && ($0.owner == nil || (ownedBy != nil && $0.owner?.id == ownedBy)) }
                .sorted { resourceSortKey($0) < resourceSortKey($1) }
                .prefix(limit))
        }
    }
    public func claim(_ key: ResourceKey, owner: TransferOwner) -> ResourceRecord? {
        locked {
            guard var r = resourcesByKey[key], r.owner == nil || owner.sameClaim(r.owner) else { return nil }
            r.owner = owner
            resourcesByKey[key] = r
            return r
        }
    }
    public func modifyIfOwned(_ key: ResourceKey, by expected: TransferOwner, exactLease: Bool,
                              _ change: (inout ResourceRecord) -> Void) -> Bool {
        locked {
            guard var r = resourcesByKey[key], expected.sameClaim(r.owner),
                  !exactLease || r.owner?.since == expected.since else { return false }
            change(&r)
            resourcesByKey[key] = r
            return true
        }
    }
    public func rekey(_ oldId: String, to newId: String, now: Date) -> Bool {
        locked {
            guard var a = assets[oldId] else { return false }
            let rs = resourcesByKey.values.filter { $0.localId == oldId }
            if rs.contains(where: { $0.owner != nil }) { return false }
            let moved = Rekey.moved(&a, rs, to: newId, now: now)
            assets[oldId] = nil
            for r in rs { resourcesByKey[r.key] = nil }
            assets[newId] = a
            for r in moved { resourcesByKey[r.key] = r }
            return true
        }
    }
    public func completePendingRekey(_ oldId: String, to newId: String, now: Date) -> CompletedRekey? {
        locked {
            guard let row = rekeys[oldId], row.newId == newId, !row.completed,
                  let staged = foldLocked(oldId, to: newId, now: now) else { return nil }
            rekeys[oldId]?.completed = true
            rekeys[oldId]?.completedAt = now
            return CompletedRekey(stagedFiles: staged, snapshot: row.snapshot)
        }
    }

    public func rekeyFolding(_ oldId: String, to newId: String, now: Date) -> [String]? {
        locked { foldLocked(oldId, to: newId, now: now) }
    }

    private func foldLocked(_ oldId: String, to newId: String, now: Date) -> [String]? {
        guard var a = assets[oldId] else { return nil }
        let rs = resourcesByKey.values.filter { $0.localId == oldId }
        if rs.contains(where: { $0.owner != nil }) { return nil }
        var staged: [String] = []
        if let dest = assets[newId] {
            let ds = resourcesByKey.values.filter { $0.localId == newId }
            if dest.linked || ds.contains(where: { $0.owner != nil }) { return nil }
            staged = ds.compactMap(\.stagedFile)
            assets[newId] = nil
            for r in ds { resourcesByKey[r.key] = nil }
        }
        let moved = Rekey.moved(&a, rs, to: newId, now: now)
        assets[oldId] = nil
        for r in rs { resourcesByKey[r.key] = nil }
        assets[newId] = a
        for r in moved { resourcesByKey[r.key] = r }
        return staged
    }
    public func addPendingRekey(_ p: PendingRekey) { locked { rekeys[p.oldId] = p } }
    public func pendingRekeys() -> [PendingRekey] { locked { rekeys.values.sorted { $0.oldId < $1.oldId } } }
    public func updatePendingRekeySnapshot(oldId: String, newId: String, snapshot: AssetSnapshot) -> Bool {
        locked {
            guard rekeys[oldId]?.newId == newId, rekeys[oldId]?.completed == false else { return false }
            rekeys[oldId]?.snapshot = snapshot
            return true
        }
    }
    public func retargetPendingRekey(oldId: String, from expected: String, to newId: String,
                                     snapshot: AssetSnapshot?, now: Date) -> RetargetOutcome {
        locked {
            guard let row = rekeys[oldId], row.newId == expected, !row.completed, assets[expected] == nil,
                  assets[oldId] != nil else { return .stale }
            if let staged = foldLocked(oldId, to: newId, now: now) {
                rekeys[oldId] = nil
                return .moved(stagedFiles: staged)
            }
            rekeys[oldId] = PendingRekey(oldId: oldId, newId: newId, snapshot: snapshot)
            return .deferred
        }
    }
    @discardableResult
    public func removePendingRekey(oldId: String, newId: String) -> Bool {
        locked {
            guard rekeys[oldId]?.newId == newId else { return false }
            rekeys[oldId] = nil
            return true
        }
    }
    public func completeIfOwned(_ r: ResourceRecord, by expected: TransferOwner,
                                updateAsset: (inout AssetRecord) -> Void) -> Bool {
        locked {
            guard let cur = resourcesByKey[r.key], expected.sameClaim(cur.owner) else { return false }
            var next = r
            next.pendingAction = cur.pendingAction
            resourcesByKey[r.key] = next
            if var a = assets[r.localId] {
                updateAsset(&a)
                assets[r.localId] = a
            }
            return true
        }
    }
    public func resourcesWithPendingAction() -> [ResourceRecord] {
        locked { resourcesByKey.values.filter { $0.pendingAction != nil }.sorted { $0.key.id < $1.key.id } }
    }
    public func referencedStagedFiles() -> Set<String> {
        locked { Set(resourcesByKey.values.compactMap(\.stagedFile)) }
    }
    public func ownedResources(kind: TransferOwner.Kind) -> [ResourceRecord] {
        locked { resourcesByKey.values.filter { $0.owner?.kind == kind }.sorted { $0.key.id < $1.key.id } }
    }
    public func resourceCounts() -> [ResourceState: Int] {
        locked { Dictionary(grouping: resourcesByKey.values, by: \.state).mapValues(\.count) }
    }

    public func value(forKey key: String) -> Data? { locked { kv[key] } }
    public func setValue(_ value: Data?, forKey key: String) { locked { kv[key] = value } }
    public func updateValue(forKey key: String, _ change: (Data?) throws -> Data?) throws {
        try locked { kv[key] = try change(kv[key]) }
    }

    public func appendHistory(_ entry: HistoryEntry) { locked { log.append(entry) } }
    public func history(limit: Int) -> [HistoryEntry] { locked { Array(log.reversed().prefix(limit)) } }
    public func pruneHistory(keep: Int) { locked { if log.count > keep { log.removeFirst(log.count - keep) } } }
}

enum Rekey {
    /// The moved records (pure).
    static func moved(_ a: inout AssetRecord, _ rs: [ResourceRecord], to newId: String, now: Date) -> [ResourceRecord] {
        let oldId = a.localId
        a.localId = newId
        a.deletedLocally = false
        if a.linked { a.replacesLocalId = a.replacesLocalId ?? oldId }
        a.updatedAt = now
        return rs.map { r in
            var m = r
            m.localId = newId
            m.updatedAt = now
            return m
        }
    }
}

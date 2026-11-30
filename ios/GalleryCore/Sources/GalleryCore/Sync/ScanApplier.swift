import Foundation

public struct ScanSummary: Equatable, Sendable {
    public var inserted = 0
    public var updated = 0
    public var deleted = 0
    public var rekeyed = 0
    /// A full scan found so many assets missing that deletions were held back.
    public var deletionsHeldBack = false
    public init() {}
}

/// Applies PhotoKit scan results (persistent-change deltas or a full enumeration) to the
/// store. The app layer turns `PHPersistentChange`s / fetch results into snapshots and ids.
public final class ScanApplier: @unchecked Sendable {
    private let store: StateStore
    private let staging: StagingArea?
    private let now: @Sendable () -> Date
    /// Destinations of deferred re-keys (loaded at the start of each apply call).
    private var pendingByNew: [String: PendingRekey] = [:]

    public init(store: StateStore, staging: StagingArea?, now: @escaping @Sendable () -> Date = { Date() }) {
        self.store = store
        self.staging = staging
        self.now = now
    }

    /// Change-history path: `deleted` are authoritative deletions, `upserted` inserted or
    /// updated assets. Deletions are applied first so a re-keyed asset (same cloud id, new
    /// local id) finds its predecessor.
    @discardableResult
    public func applyChanges(deleted: [String], upserted: [AssetSnapshot], settings: BackupSettings, rules: SyncRules,
                             zone: CaptureZone?) throws -> ScanSummary {
        var summary = ScanSummary()
        try loadPending()
        let newByCloud = try newIdsByCloud(upserted)
        let byId = Dictionary(upserted.map { ($0.localId, $0) }, uniquingKeysWith: { _, b in b })
        var deferred = Set<String>()
        for id in deleted {
            if let p = pendingByNew[id], try store.asset(id) == nil {
                pendingByNew[id] = nil
                if let c = try store.asset(p.oldId)?.cloudId, let next = newByCloud[c], next != id {
                    // Chained: the same iCloud asset reappears under yet another id in this
                    // batch — retarget the move instead of deleting the photo. `p` was loaded
                    // when this scan started: the store re-checks, in the same atomic step,
                    // that the row still names `id` before it moves or retargets anything.
                    switch try store.retargetPendingRekey(oldId: p.oldId, from: id, to: next, snapshot: byId[next],
                                                          now: now()) {
                    case .moved(let staged):
                        for f in staged { staging?.remove(f) }
                        summary.rekeyed += 1
                        continue
                    case .deferred:
                        deferred.insert(next)
                        pendingByNew[next] = PendingRekey(oldId: p.oldId, newId: next, snapshot: byId[next])
                        continue
                    case .stale:
                        // Another process completed the move to `id` (then `id` is handled
                        // below like any deleted/re-keyed asset) or retargeted the row to a
                        // newer id (its move goes on; `id` is not ours to touch).
                        break
                    }
                } else {
                    // The destination of a waiting re-key was deleted on the phone: the old
                    // record *is* that photo — the pair is dropped and the old record marked
                    // deleted, but only if the row still named this id (the other process may
                    // have retargeted it to a newer id, whose move must go on).
                    guard try store.removePendingRekey(oldId: p.oldId, newId: id) else { continue }
                    if try markDeleted(p.oldId) {
                        summary.deleted += 1
                    } else if try store.asset(p.oldId) == nil, try markDeleted(id) {
                        // The other process completed the move in between: the deletion
                        // applies to the moved asset.
                        summary.deleted += 1
                    }
                    continue
                }
            }
            if let a = try store.asset(id), a.linked, let c = a.cloudId, let newId = newByCloud[c] {
                // Re-key inline: never stored as "deleted".
                if try move(id, to: newId, snapshot: byId[newId]) { summary.rekeyed += 1 } else { deferred.insert(newId) }
            } else if try markDeleted(id) {
                summary.deleted += 1
            }
        }
        for s in upserted where !deferred.contains(s.localId) { try apply(s, settings: settings, rules: rules, zone: zone, summary: &summary) }
        return summary
    }

    /// Full-enumeration fallback (no or expired change token). Assets not seen are deletions
    /// only with full library access and when plausible; with limited access, assets outside
    /// the selection are merely invisible.
    @discardableResult
    public func applyFullScan(_ snapshots: [AssetSnapshot], fullAccess: Bool, settings: BackupSettings,
                              rules: SyncRules, zone: CaptureZone?) throws -> ScanSummary {
        var summary = ScanSummary()
        try loadPending()
        let byId = Dictionary(snapshots.map { ($0.localId, $0) }, uniquingKeysWith: { _, b in b })
        let seen = Set(snapshots.map(\.localId))
        let known = try store.allAssetIds()
        var missing = known.filter { !seen.contains($0) }
        // A rebuilt library (restore, iCloud re-download) gives every asset a new local id:
        // missing linked assets whose iCloud id reappears under a new id are re-keyed, not
        // deleted, and do not count against the plausibility check.
        let newByCloud = try newIdsByCloud(snapshots)
        var deferred = Set<String>()
        if !newByCloud.isEmpty {
            var rekey = Set<String>()
            for id in missing {
                guard let a = try store.asset(id), let c = a.cloudId, let newId = newByCloud[c] else { continue }
                if a.linked {
                    // Move now: a linked asset must never sit in the store as "deleted" for a
                    // re-key (a delta sync in between would report the deletion).
                    if try move(id, to: newId, snapshot: byId[newId]) { summary.rekeyed += 1 } else { deferred.insert(newId) }
                } else if try markDeleted(id) {
                    summary.deleted += 1 // never uploaded: nothing to move, start fresh
                }
                rekey.insert(id)
            }
            missing.removeAll { rekey.contains($0) }
        }
        if fullAccess && LibraryMerge.deletionsPlausible(missing: missing.count, known: known.count) {
            for id in missing where try markDeleted(id) { summary.deleted += 1 }
        } else if !missing.isEmpty {
            summary.deletionsHeldBack = fullAccess
        }
        for s in snapshots where !deferred.contains(s.localId) {
            try apply(s, settings: settings, rules: rules, zone: zone, summary: &summary)
        }
        return summary
    }

    /// Applies merge decisions that waited for a transfer to let go of a resource
    /// (`PendingAction`): a newer edit is exported again, a reverted edit is dropped.
    public func applyPendingActions() throws {
        for var r in try store.resourcesWithPendingAction() where r.owner == nil {
            guard let action = r.pendingAction else { continue }
            let before = r
            r.pendingAction = nil
            switch action {
            case .restart(let signature):
                if r.state == .done { r.priorSha256 = r.sha256 }
                if [.done, .hashed, .ready, .uploading, .failed].contains(r.state) {
                    if let f = r.stagedFile { staging?.remove(f) }
                    r.state = .discovered
                    r.sha256 = nil
                    r.size = nil
                    r.stagedFile = nil
                    r.clearUpload()
                    r.attempts = 0
                    r.hashMismatches = 0
                    r.nextAttemptAt = .distantPast
                    r.lastError = nil
                }
                r.editSignature = signature
                r.updatedAt = now()
                try store.noteAbandoned([AbandonedUpload.dropped(before, r)].compactMap { $0 })
                try store.upsertResource(r, preservingPendingAction: false)
            case .remove:
                if r.state == .done || r.priorSha256 != nil, var a = try store.asset(r.localId) {
                    a.revertPending = true
                    a.updatedAt = now()
                    try store.upsertAsset(a)
                }
                if let f = r.stagedFile { staging?.remove(f) }
                try store.noteAbandoned([AbandonedUpload.dropped(before, nil)].compactMap { $0 })
                try store.deleteResource(r.key)
            }
        }
    }

    /// Settings or server rules changed: re-evaluate exclusions without a rescan.
    public func reevaluateExclusions(settings: BackupSettings, rules: SyncRules) throws {
        for id in try store.allAssetIds() {
            guard var a = try store.asset(id), !a.deletedLocally else { continue }
            let reason = Inclusion.exclusion(a, settings: settings, rules: rules)
            var changed = reason != a.excludedReason
            a.excludedReason = reason
            for var r in try store.resources(of: id) {
                if let reason, LibraryMerge.excludable.contains(r.state), r.owner == nil {
                    if let f = r.stagedFile { staging?.remove(f) }
                    try store.noteAbandoned([AbandonedUpload.dropped(r, nil)].compactMap { $0 })
                    r.state = .excluded
                    r.clearUpload()
                    r.stagedFile = nil
                    r.lastError = "excluded: \(reason)"
                } else if reason == nil && r.state == .excluded {
                    r.state = .discovered
                    r.sha256 = nil
                    r.size = nil
                    r.attempts = 0
                    r.nextAttemptAt = .distantPast
                    r.lastError = nil
                } else {
                    continue
                }
                r.updatedAt = now()
                changed = true
                try store.upsertResource(r)
            }
            if changed {
                a.updatedAt = now()
                try store.upsertAsset(a)
            }
        }
    }

    private func loadPending() throws {
        pendingByNew = Dictionary(try store.pendingRekeys().map { ($0.newId, $0) }, uniquingKeysWith: { a, _ in a })
    }

    private func apply(_ s: AssetSnapshot, settings: BackupSettings, rules: SyncRules, zone: CaptureZone?,
                       summary: inout ScanSummary) throws {
        if let p = pendingByNew[s.localId], try store.asset(s.localId) == nil {
            // The destination of a deferred re-key: never a second asset. The latest snapshot
            // travels with the pair (only while the row still names this id) and is merged
            // when the move completes.
            if try store.updatePendingRekeySnapshot(oldId: p.oldId, newId: s.localId, snapshot: s) {
                pendingByNew[s.localId] = PendingRekey(oldId: p.oldId, newId: s.localId, snapshot: s)
                return
            }
            // The row changed meanwhile: the other process completed the move (merge normally
            // below) or retargeted it to a newer id (this id is no longer current: skip).
            pendingByNew[s.localId] = nil
            guard try store.asset(s.localId) != nil else { return }
        }
        if try store.asset(s.localId) == nil, let cloud = s.cloudId, let pred = try store.asset(cloudId: cloud),
           pred.localId != s.localId, pred.deletedLocally {
            // Same iCloud asset under a new local identifier, whose old id was reported deleted
            // in an earlier scan: move it now (or later, while a transfer owns it).
            guard try move(pred.localId, to: s.localId, snapshot: s) else { return }
            summary.rekeyed += 1
        }
        let old = try store.asset(s.localId)
        let oldResources = try store.resources(of: s.localId)
        let result = LibraryMerge.merge(s, old: old, oldResources: oldResources, settings: settings, rules: rules,
                                        now: now(), zone: zone)
        for f in result.stagedFilesToDelete { staging?.remove(f) }
        // Unfinished uploads the merge dropped (excluded, changed or reverted edit, resource
        // gone) are discarded on the server too.
        let newByKey = Dictionary(result.upserts.map { ($0.key, $0) }, uniquingKeysWith: { _, b in b })
        let removed = Set(result.deletes)
        try store.noteAbandoned(oldResources.compactMap { old in
            if removed.contains(old.key) { return AbandonedUpload.dropped(old, nil) }
            return newByKey[old.key].flatMap { AbandonedUpload.dropped(old, $0) }
        })
        for k in result.deletes { try store.deleteResource(k) }
        for r in result.upserts { try store.upsertResource(r, preservingPendingAction: false) }
        if old == nil || result.asset != old {
            try store.upsertAsset(result.asset)
            if old == nil { summary.inserted += 1 } else { summary.updated += 1 }
        }
    }

    /// cloud id → local id of snapshots whose local id the store does not know yet.
    private func newIdsByCloud(_ snapshots: [AssetSnapshot]) throws -> [String: String] {
        var out: [String: String] = [:]
        for s in snapshots {
            guard let c = s.cloudId, out[c] == nil, try store.asset(s.localId) == nil else { continue }
            out[c] = s.localId
        }
        return out
    }

    /// Re-keys `oldId` → `newId` now, or — while a transfer owns one of its resources —
    /// records the pair (atomically, in the store) for `applyPendingRekeys`; the old record
    /// stays untouched meanwhile, never marked deleted, and no record is created for `newId`.
    /// Returns whether it moved now.
    @discardableResult
    private func move(_ oldId: String, to newId: String, snapshot: AssetSnapshot?) throws -> Bool {
        // Destination-aware and atomic: a record another process created for `newId` in the
        // meantime is folded in only when fresh and unowned; otherwise the move waits.
        if let folded = try store.rekeyFolding(oldId, to: newId, now: now()) {
            for f in folded { staging?.remove(f) }
            return true
        }
        let p = PendingRekey(oldId: oldId, newId: newId, snapshot: snapshot)
        try store.addPendingRekey(p)
        pendingByNew[newId] = p
        return false
    }

    /// Completes re-keys that waited for a transfer to let go (housekeeping), then merges the
    /// latest snapshot the scans reported for the new id.
    @discardableResult
    public func applyPendingRekeys(settings: BackupSettings, rules: SyncRules, zone: CaptureZone?) throws -> Int {
        var done = 0
        var summary = ScanSummary()
        pendingByNew = [:]
        for p in try store.pendingRekeys() {
            guard let old = try store.asset(p.oldId), !p.completed else {
                // Already moved (an earlier run crashed after the move, before dequeuing):
                // merge the kept snapshot now — merging is idempotent — then dequeue.
                // Only while no scan merged newer state since the move (updatedAt unchanged).
                if let snap = p.snapshot, let moved = try store.asset(p.newId), moved.replacesLocalId == p.oldId,
                   let at = p.completedAt, moved.updatedAt == at {
                    try apply(snap, settings: settings, rules: rules, zone: zone, summary: &summary)
                }
                try store.removePendingRekey(oldId: p.oldId, newId: p.newId)
                continue
            }
            guard !old.deletedLocally else {
                // Deleted on the phone since (a full scan no longer saw the new id): never
                // resurrect it by moving.
                try store.removePendingRekey(oldId: p.oldId, newId: p.newId)
                continue
            }
            // One atomic step: a destination created meanwhile by a scan that had not seen the
            // pair yet is folded in when fresh and unowned; otherwise (or while the old record
            // is owned) nothing changes and the pair waits.
            let foldTime = now()
            guard let completed = try store.completePendingRekey(p.oldId, to: p.newId, now: foldTime) else { continue }
            for f in completed.stagedFiles { staging?.remove(f) }
            // Merge the row's latest snapshot — unless a scan already merged newer state into
            // the moved asset (its updatedAt changed since the move). Merge first, dequeue
            // last: a crash in between is recovered above.
            if let snap = completed.snapshot, try store.asset(p.newId)?.updatedAt == foldTime {
                try apply(snap, settings: settings, rules: rules, zone: zone, summary: &summary)
            }
            try store.removePendingRekey(oldId: p.oldId, newId: p.newId)
            done += 1
        }
        return done
    }

    /// Marks `localId` deleted on the phone. Never-uploaded assets are forgotten at once;
    /// linked ones stay for the delta sync (which forgets them or reports the deletion).
    private func markDeleted(_ localId: String) throws -> Bool {
        guard var a = try store.asset(localId), !a.deletedLocally else { return false }
        let resources = try store.resources(of: localId)
        // A file a running background task reads is removed by its completion handler.
        for r in resources where r.owner == nil { if let f = r.stagedFile { staging?.remove(f) } }
        // Unfinished uploads of the deleted photo are discarded on the server too (owned ones
        // finish or fail on their own).
        try store.noteAbandoned(resources.filter { $0.owner == nil }.compactMap { AbandonedUpload.dropped($0, nil) })
        if !a.linked {
            try store.deleteAsset(localId)
            return true
        }
        a.deletedLocally = true
        a.updatedAt = now()
        for var r in resources where r.state != .done {
            if r.owner != nil { continue } // finishes or fails on its own; the record is dropped with the asset
            r.state = .excluded
            r.clearUpload()
            r.stagedFile = nil
            r.lastError = "deleted on the phone"
            r.updatedAt = now()
            try store.upsertResource(r)
        }
        try store.upsertAsset(a)
        return true
    }
}

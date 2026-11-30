import Foundation

/// State transitions shared by the foreground engine, the background-session coordinator
/// and the upload-extension planner.
enum UploadBookkeeping {
    /// Marks a resource finished and, for the original, records the asset as linked with the
    /// state carried in its client_meta. With `claim`, the resource and asset are committed in
    /// one owner-checked transaction; when the claim was lost nothing is written and false is
    /// returned.
    @discardableResult
    /// `mediaId` is opaque (`OpaqueMediaRef`: a negative per-link handle for content this
    /// device only linked, possibly absent); it is stored as it came.
    static func done(_ r: inout ResourceRecord, mediaId: OpaqueMediaRef?, uploaded: Bool, store: StateStore,
                     staging: StagingArea?, now: Date, claim: TransferOwner? = nil) throws -> Bool {
        let staged = r.stagedFile
        r.state = .done
        r.mediaId = mediaId
        r.clearUpload()
        r.owner = nil
        r.stagedFile = nil
        r.priorSha256 = nil
        r.attempts = 0
        r.nextAttemptAt = .distantPast
        r.lastError = nil
        r.updatedAt = now
        r.doneAt = now
        let finished = r
        if let claim {
            guard try store.completeIfOwned(finished, by: claim, updateAsset: { a in
                applyLink(&a, resource: finished, mediaId: mediaId, now: now)
            }) else { return false }
        } else {
            try store.upsertResource(finished)
            try recordLink(store: store, resource: finished, mediaId: mediaId, now: now)
        }
        if let f = staged { staging?.remove(f) }
        try store.appendHistory(HistoryEntry(at: now, kind: uploaded ? .uploaded : .linked, localId: r.localId,
                                             role: r.role, fileName: r.originalFilename,
                                             message: uploaded ? "uploaded" : "already on the server; linked"))
        return true
    }

    static func applyLink(_ a: inout AssetRecord, resource r: ResourceRecord, mediaId: OpaqueMediaRef?, now: Date) {
        if r.role == .original {
            a.linked = true
            a.mediaId = mediaId
            if let s = r.sentMeta {
                a.syncedFavorite = s.favorite
                a.syncedHidden = s.hidden
                a.syncedAlbums = s.albums
                a.syncedAlbumIds = s.albumIds
                a.syncedTakenAt = s.takenAt
                a.syncedLocation = s.location
            }
        }
        if r.role == .edited { a.revertPending = false }
        a.updatedAt = now
    }

    static func recordLink(store: StateStore, resource r: ResourceRecord, mediaId: OpaqueMediaRef?, now: Date) throws {
        guard var a = try store.asset(r.localId) else { return }
        applyLink(&a, resource: r, mediaId: mediaId, now: now)
        try store.upsertAsset(a)
    }

    // markIgnored / fail / rehash only change the record. The caller's write may be refused
    // (claim lost): deleting the staged copy is left to housekeeping (it removes files no
    // record references) and the history line is written by `recordTerminal` only after the
    // write succeeded.

    /// History for a write that just committed a terminal failure/ignore transition.
    static func recordTerminal(_ r: ResourceRecord, store: StateStore, now: Date) {
        guard r.state == .failed || r.state == .ignored else { return }
        try? store.appendHistory(HistoryEntry(at: now, kind: r.state == .failed ? .failed : .ignored, localId: r.localId,
                                              role: r.role, fileName: r.originalFilename, message: r.lastError ?? ""))
    }

    static func markIgnored(_ r: inout ResourceRecord, store: StateStore, staging: StagingArea?, now: Date) {
        r.state = .ignored
        r.clearUpload()
        r.owner = nil
        r.stagedFile = nil
        r.lastError = "removed on the server; not uploaded again"
        r.updatedAt = now
    }

    static func fail(_ r: inout ResourceRecord, _ why: String, store: StateStore, staging: StagingArea?, now: Date) {
        r.state = .failed
        r.clearUpload()
        r.owner = nil
        r.stagedFile = nil
        r.lastError = why
        r.updatedAt = now
    }

    /// Back to `discovered` so the content is exported and hashed again.
    static func rehash(_ r: inout ResourceRecord, _ why: String, maxMismatches: Int, store: StateStore,
                       staging: StagingArea?, now: Date) -> Bool {
        r.hashMismatches += 1
        if r.hashMismatches >= maxMismatches {
            fail(&r, "\(why) (content keeps changing)", store: store, staging: staging, now: now)
            return false
        }
        r.state = .discovered
        r.sha256 = nil
        r.size = nil
        r.stagedFile = nil
        r.clearUpload()
        r.lastError = why
        r.updatedAt = now
        return true
    }
}

import Foundation

/// The zone recorded for freshly captured items (PhotoKit exposes no capture time zone).
public struct CaptureZone: Equatable, Sendable {
    public var id: String
    public var offsetMinutes: Int
    public init(id: String, offsetMinutes: Int) { self.id = id; self.offsetMinutes = offsetMinutes }

    public static func current(at date: Date = Date()) -> CaptureZone {
        let tz = TimeZone.current
        return CaptureZone(id: tz.identifier, offsetMinutes: tz.secondsFromGMT(for: date) / 60)
    }
}

/// Which assets are uploaded (settings + server rules from `GET /sync/state`).
public enum Inclusion {
    public static let excludedKind = "kind"
    public static let excludedVideo = "video"
    public static let excludedHidden = "hidden"
    public static let excludedScreenshot = "screenshot"
    public static let excludedAlbum = "album"

    public static func exclusion(kind: MediaKind, hidden: Bool, screenshot: Bool, albumIds: [String],
                                 settings: BackupSettings, rules: SyncRules) -> String? {
        if kind != .photo && kind != .video { return excludedKind }
        if kind == .video && !settings.includeVideos { return excludedVideo }
        if hidden && !(rules.uploadHidden && settings.includeHidden) { return excludedHidden }
        if screenshot && (rules.screenshots == .exclude || !settings.includeScreenshots) { return excludedScreenshot }
        if case .albums(let ids) = settings.albumSelection, Set(ids).isDisjoint(with: albumIds) { return excludedAlbum }
        return nil
    }

    public static func exclusion(_ a: AssetRecord, settings: BackupSettings, rules: SyncRules) -> String? {
        exclusion(kind: a.mediaKind, hidden: a.hidden, screenshot: a.screenshot, albumIds: a.albumIds,
                  settings: settings, rules: rules)
    }
}

public struct MergeResult: Equatable, Sendable {
    public var asset: AssetRecord
    public var upserts: [ResourceRecord]
    public var deletes: [ResourceKey]
    /// Staged files that are no longer needed.
    public var stagedFilesToDelete: [String]
}

/// Folds one PhotoKit snapshot into the stored state (pure function; tested on Linux).
///
/// - New resources start `discovered` (or `excluded`).
/// - A changed edit (new modification date while an edited rendition exists) re-exports the
///   `edited` resource; when its bytes equal the uploaded one nothing is sent (engine).
/// - An edit that disappeared (reverted on the phone) after upload sets `revertPending`
///   (→ `edited: false` delta, PROTOCOL.md §7.2); a pending edited upload is dropped.
/// - Album, favourite, hidden, date and location changes of uploaded assets are left for
///   the delta sync.
public enum LibraryMerge {
    /// Assets created at most this long ago get the phone's current zone as capture zone.
    public static let freshWindow: TimeInterval = 3600

    static let excludable: Set<ResourceState> = [.discovered, .hashed, .ready, .uploading, .failed]

    public static func merge(_ s: AssetSnapshot, old: AssetRecord?, oldResources: [ResourceRecord],
                             settings: BackupSettings, rules: SyncRules, now: Date, zone: CaptureZone?) -> MergeResult {
        var a = old ?? AssetRecord(localId: s.localId, mediaKind: s.mediaKind, updatedAt: now)
        let before = a
        a.cloudId = s.cloudId ?? a.cloudId
        a.mediaKind = s.mediaKind
        a.favorite = s.favorite
        a.hidden = s.hidden
        // One entry per album (by id), sorted by name then id: `albums` and `albumIds` stay
        // parallel (`album_ids`), and two albums with the same name stay distinct.
        let refs = Dictionary(s.albums.map { ($0.id, $0) }, uniquingKeysWith: { a, _ in a }).values
            .sorted { ($0.title, $0.id) < ($1.title, $1.id) }
        a.albums = refs.map(\.title)
        a.albumIds = refs.map(\.id)
        a.screenshot = s.isScreenshot
        a.burstId = s.burstId
        a.burstPicked = s.burstPicked
        a.creationDate = s.creationDate
        a.location = s.location
        a.modificationDate = s.modificationDate
        a.hasEdit = s.hasEdit
        a.deletedLocally = false
        if old == nil, let zone, let created = s.creationDate,
           (0...freshWindow).contains(now.timeIntervalSince(created)) {
            a.timeZone = zone.id
            a.utcOffsetMin = zone.offsetMinutes
        }
        let exclusion = Inclusion.exclusion(a, settings: settings, rules: rules)
        a.excludedReason = exclusion

        var upserts: [ResourceRecord] = []
        var deletes: [ResourceKey] = []
        var staged: [String] = []
        let byRole = Dictionary(oldResources.map { ($0.role, $0) }, uniquingKeysWith: { x, _ in x })
        let editSignature = s.modificationDate.map { String(format: "%.3f", $0.timeIntervalSince1970) } ?? "none"

        for d in s.resources {
            var r: ResourceRecord
            if let existing = byRole[d.role] {
                r = existing
                r.resourceType = d.resourceType
                r.uti = d.uti
                r.originalFilename = d.originalFilename
                if d.role == .edited && r.owner != nil && r.pendingAction != .restart(signature: editSignature)
                    && (r.editSignature != editSignature || r.pendingAction == .remove) {
                    // A transfer owns the old rendition: apply the new edit once it lets go.
                    r.pendingAction = .restart(signature: editSignature)
                } else if d.role == .edited && r.owner == nil && r.pendingAction != nil {
                    r.pendingAction = nil
                }
                if d.role == .edited && r.editSignature != editSignature && r.owner == nil {
                    switch r.state {
                    case .done:
                        r.priorSha256 = r.sha256
                        restart(&r, &staged)
                        r.editSignature = editSignature
                    case .hashed, .ready, .uploading, .failed:
                        restart(&r, &staged)
                        r.editSignature = editSignature
                    case .discovered, .excluded, .ignored:
                        r.editSignature = editSignature
                    }
                }
            } else {
                r = ResourceRecord(localId: s.localId, role: d.role, resourceType: d.resourceType, uti: d.uti,
                                   originalFilename: d.originalFilename, state: .discovered, updatedAt: now)
                if d.role == .edited {
                    r.editSignature = editSignature
                    // A new edit supersedes a revert that was not yet reported.
                    a.revertPending = false
                }
            }
            if let exclusion, excludable.contains(r.state), r.owner == nil {
                if let f = r.stagedFile { staged.append(f) }
                r.state = .excluded
                r.clearUpload()
                r.stagedFile = nil
                r.lastError = "excluded: \(exclusion)"
            } else if exclusion == nil && r.state == .excluded {
                r.state = .discovered
                r.sha256 = nil
                r.size = nil
                r.attempts = 0
                r.nextAttemptAt = .distantPast
                r.lastError = nil
            }
            if existingDiffers(byRole[d.role], r) {
                r.updatedAt = now
                upserts.append(r)
            }
        }

        let present = Set(s.resources.map(\.role))
        for (role, var r) in byRole where !present.contains(role) {
            if r.owner != nil {
                // Never delete a record (or its staged file) a running transfer still uses.
                if role == .edited && r.pendingAction != .remove {
                    r.pendingAction = .remove
                    r.updatedAt = now
                    upserts.append(r)
                }
                continue
            }
            if role == .edited {
                if r.state == .done || r.priorSha256 != nil { a.revertPending = true }
                deletes.append(r.key)
                if let f = r.stagedFile { staged.append(f) }
            } else if r.state != .done {
                deletes.append(r.key)
                if let f = r.stagedFile { staged.append(f) }
            }
        }
        if a != before || old == nil { a.updatedAt = now }
        return MergeResult(asset: a, upserts: upserts, deletes: deletes, stagedFilesToDelete: staged)
    }

    private static func restart(_ r: inout ResourceRecord, _ staged: inout [String]) {
        if let f = r.stagedFile { staged.append(f) }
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

    private static func existingDiffers(_ old: ResourceRecord?, _ new: ResourceRecord) -> Bool {
        guard var o = old else { return true }
        o.updatedAt = new.updatedAt
        return o != new
    }

    /// Whether vanished assets may be treated as deleted: a large share disappearing at once
    /// (iCloud sign-out, library rebuild, access downgrade) is held back.
    public static func deletionsPlausible(missing: Int, known: Int) -> Bool { missing <= 20 || missing * 2 <= known }
}

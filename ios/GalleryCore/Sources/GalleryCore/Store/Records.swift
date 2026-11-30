import Foundation

/// Life cycle of one resource upload (one file of one phone asset).
public enum ResourceState: String, Codable, CaseIterable, Sendable {
    /// Known, not yet exported/hashed.
    case discovered
    /// Exported to staging and hashed; waiting for `/uploads/check`.
    case hashed
    /// Checked; `POST /uploads` next.
    case ready
    /// Upload created; bytes go out with the upload token (foreground, background session or extension).
    case uploading
    case done
    /// Permanent error (see `lastError`).
    case failed
    /// The server says a user removed this content: never upload it again.
    case ignored
    /// Excluded by the source selection or the server rules.
    case excluded
}

/// Who currently moves the bytes of an `uploading` resource. The foreground engine never
/// touches a resource that a background task or an upload-extension job owns.
public struct TransferOwner: Codable, Equatable, Hashable, Sendable {
    public enum Kind: String, Codable, Sendable {
        /// An in-process engine run (`id` = run id); also claims resources against the
        /// other process (app vs. upload extension) sharing the database.
        case foreground
        case backgroundTask
        case extensionJob
    }
    public let kind: Kind
    public let id: String
    /// When the claim was taken (leases of crashed processes / lost jobs expire).
    public let since: Date?
    public init(kind: Kind, id: String, since: Date? = nil) { self.kind = kind; self.id = id; self.since = since }

    /// Same claimant (the lease time does not matter).
    public func sameClaim(_ o: TransferOwner?) -> Bool { o?.kind == kind && o?.id == id }
}

/// A change the merge could not apply because a transfer owned the resource; applied when
/// the owner lets go (`ScanApplier.applyPendingActions`).
public enum PendingAction: Codable, Equatable, Sendable {
    /// The edit changed: export the rendition again (signature = new modification date).
    case restart(signature: String)
    /// The edit was reverted: drop the resource (and report `edited: false` if it was uploaded).
    case remove
}

public struct ResourceKey: Hashable, Codable, Sendable, CustomStringConvertible {
    public let localId: String
    public let role: ResourceRole
    public init(localId: String, role: ResourceRole) { self.localId = localId; self.role = role }
    public var id: String { "\(localId)#\(role.rawValue)" }
    public var description: String { id }

    public init?(id: String) {
        guard let hash = id.lastIndex(of: "#"), let role = ResourceRole(rawValue: String(id[id.index(after: hash)...]))
        else { return nil }
        self.init(localId: String(id[..<hash]), role: role)
    }
}

public struct ResourceRecord: Codable, Equatable, Sendable {
    public var localId: String
    public var role: ResourceRole
    /// `PHAssetResourceType.rawValue` of the source resource (app layer interprets it).
    public var resourceType: Int
    public var uti: String?
    public var originalFilename: String
    public var state: ResourceState
    public var sha256: String?
    public var size: Int64?
    /// File name inside the staging directory, while an exported copy exists.
    public var stagedFile: String?
    /// Hash of the version already uploaded (an edited rendition that was re-exported).
    public var priorSha256: String?
    /// For `edited`: the asset modification date the rendition was exported for.
    public var editSignature: String?
    public var uploadId: Int64?
    public var uploadToken: String?
    /// Bytes the server holds; nil = unknown (ask with `HEAD`).
    public var uploadOffset: Int64?
    public var uploadExpires: String?
    /// Opaque `media_id` of the finished upload or link (`OpaqueMediaRef`): never sent back.
    public var mediaId: OpaqueMediaRef?
    public var attempts: Int = 0
    public var nextAttemptAt: Date = .distantPast
    public var lastError: String?
    public var hashMismatches: Int = 0
    public var owner: TransferOwner?
    /// The upload extension failed for this resource in a way a retry there cannot fix.
    public var extensionIneligible: Bool = false
    /// The asset state carried in `client_meta` of the last `POST /uploads` (becomes the
    /// asset's synced state when the server confirms the upload or the link).
    public var sentMeta: SentMeta?
    public var pendingAction: PendingAction?
    /// Upload-extension job failures (falls back to background sessions after a few).
    public var extensionFailures: Int = 0
    public var updatedAt: Date
    public var doneAt: Date?

    public var key: ResourceKey { ResourceKey(localId: localId, role: role) }

    public init(localId: String, role: ResourceRole, resourceType: Int, uti: String?, originalFilename: String,
                state: ResourceState = .discovered, updatedAt: Date) {
        self.localId = localId
        self.role = role
        self.resourceType = resourceType
        self.uti = uti
        self.originalFilename = originalFilename
        self.state = state
        self.updatedAt = updatedAt
    }

    /// Forget everything about the current upload attempt (the claim is kept: whoever holds
    /// it keeps working on the resource; releasing is explicit).
    mutating func clearUpload() {
        uploadId = nil
        uploadToken = nil
        uploadOffset = nil
        uploadExpires = nil
    }
}

public struct SentMeta: Codable, Equatable, Sendable {
    public var favorite: Bool
    public var hidden: Bool
    public var albums: [String]
    public var takenAt: String?
    public var location: GeoPoint?
    /// Parallel to `albums` (nil in records written before `album_ids` existed).
    public var albumIds: [String]? = nil
}

/// An upload this device gave up while it was unfinished (the asset was deleted or excluded,
/// the edit changed or was reverted, the server lost the link): `DELETE /uploads/{id}`
/// frees its staged bytes on the server (best effort; the server also expires it).
public struct AbandonedUpload: Codable, Equatable, Hashable, Sendable {
    public var uploadId: Int64
    public var token: String
    public init(uploadId: Int64, token: String) { self.uploadId = uploadId; self.token = token }

    /// The upload `old` carried, when `new` (nil: the record is gone) no longer carries it.
    static func dropped(_ old: ResourceRecord, _ new: ResourceRecord?) -> AbandonedUpload? {
        guard let id = old.uploadId, let token = old.uploadToken, old.state != .done,
              new?.uploadId != id || new?.uploadToken == nil else { return nil }
        return AbandonedUpload(uploadId: id, token: token)
    }
}

public enum MediaKind: String, Codable, Sendable { case photo, video, audio, unknown }

public struct AssetRecord: Codable, Equatable, Sendable {
    public var localId: String
    public var cloudId: String?
    public var mediaKind: MediaKind
    public var favorite: Bool
    public var hidden: Bool
    /// Names of the user albums containing the asset, sorted by name (then id); parallel to
    /// `albumIds` (two albums may share a name).
    public var albums: [String]
    /// `PHAssetCollection.localIdentifier`s of those albums, same length and order as
    /// `albums` (`album_ids`; source selection, album → person links).
    public var albumIds: [String]
    public var screenshot: Bool
    public var burstId: String?
    public var burstPicked: Bool
    public var creationDate: Date?
    public var location: GeoPoint?
    public var timeZone: String?
    public var utcOffsetMin: Int?
    public var modificationDate: Date?
    public var hasEdit: Bool
    public var excludedReason: String?

    /// The original was uploaded (or linked) and the server knows the asset.
    public var linked: Bool = false
    /// Opaque `media_id` from the server (`OpaqueMediaRef`): the media id when this device
    /// created the item, a negative per-link handle when it only linked it, or nil. Stored,
    /// never used in another call.
    public var mediaId: OpaqueMediaRef?
    /// What the server was last told (client_meta at upload, then acknowledged deltas).
    public var syncedFavorite: Bool?
    public var syncedHidden: Bool?
    public var syncedAlbums: [String]?
    /// The `album_ids` last acknowledged (nil: not known — records from before `album_ids`).
    public var syncedAlbumIds: [String]?
    public var syncedTakenAt: String?
    public var syncedLocation: GeoPoint?
    /// The phone reverted an uploaded edit: send `edited: false` once.
    public var revertPending: Bool = false
    public var deletedLocally: Bool = false
    /// Protocol follow-up 7: this asset took over the link of an older local id.
    public var replacesLocalId: String?
    /// A delta the server refused (`invalid`, `rekey_conflict`): consecutive refusals, the
    /// next attempt (backoff, not before) and the reason shown in the UI.
    public var deltaFailures: Int?
    public var deltaRetryAt: Date?
    public var deltaError: String?
    public var updatedAt: Date

    public init(localId: String, mediaKind: MediaKind, updatedAt: Date) {
        self.localId = localId
        self.mediaKind = mediaKind
        self.favorite = false
        self.hidden = false
        self.albums = []
        self.albumIds = []
        self.screenshot = false
        self.burstPicked = false
        self.hasEdit = false
        self.updatedAt = updatedAt
    }

    public var takenAtString: String? { creationDate.map(RFC3339.format) }

    /// The album set (names, or ids once the server was told ids) differs from the synced one.
    public var albumsChanged: Bool {
        guard let s = syncedAlbums else { return !albums.isEmpty }
        if s != albums { return true }
        if let ids = syncedAlbumIds, ids != albumIds { return true }
        return false
    }

    /// Whether a `/sync/assets` delta is due for this asset.
    public var needsDelta: Bool {
        guard linked else { return false }
        if deletedLocally || revertPending || replacesLocalId != nil { return true }
        if favorite != (syncedFavorite ?? false) { return true }
        if hidden != (syncedHidden ?? false) { return true }
        if albumsChanged { return true }
        if let t = takenAtString, syncedTakenAt != nil, t != syncedTakenAt { return true }
        if let l = location, syncedLocation != nil, l != syncedLocation { return true }
        return false
    }
}

/// One line of the history shown in the UI (per-item errors included).
public struct HistoryEntry: Codable, Equatable, Sendable {
    public enum Kind: String, Codable, Sendable { case uploaded, linked, failed, ignored, deltaSent, info, error }
    public var at: Date
    public var kind: Kind
    public var localId: String?
    public var role: ResourceRole?
    public var fileName: String?
    public var message: String
    public init(at: Date, kind: Kind, localId: String? = nil, role: ResourceRole? = nil, fileName: String? = nil,
                message: String) {
        self.at = at; self.kind = kind; self.localId = localId; self.role = role; self.fileName = fileName
        self.message = message
    }
}

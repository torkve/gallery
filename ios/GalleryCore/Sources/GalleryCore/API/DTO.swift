import Foundation

// Wire DTOs of docs/API.md (generated from `gallery_types::api`) plus the decided protocol
// follow-ups (docs/protocol-followups.md: `replaces_local_id`, `DELETE /devices/self`).
// Optional members are omitted when nil (synthesised Codable uses encodeIfPresent).

public enum Platform: String, Codable, Sendable { case android, ios, other }

public enum Role: String, Codable, Sendable { case admin, editor, viewer }

public enum DeviceScope: String, Codable, Sendable, Hashable { case upload, sync, library, people }

public struct UserInfo: Codable, Equatable, Sendable {
    public let id: Int64
    public let username: String
    public let displayName: String
    public let role: String
    enum CodingKeys: String, CodingKey { case id, username, role, displayName = "display_name" }
}

public struct PairDeviceRequest: Codable, Sendable {
    public let code: String
    public let name: String
    public let platform: Platform
    public let publicKeyJwk: EcPublicJwk
    enum CodingKeys: String, CodingKey { case code, name, platform, publicKeyJwk = "public_key_jwk" }
}

public struct DeviceTokenResponse: Codable, Equatable, Sendable {
    public let accessToken: String
    public let tokenType: String
    public let expiresIn: Int64
    /// Kept as strings: an unknown future scope must not break token parsing.
    public let scopes: [String]
    enum CodingKeys: String, CodingKey {
        case scopes, accessToken = "access_token", tokenType = "token_type", expiresIn = "expires_in"
    }
}

public struct PairDeviceResponse: Codable, Equatable, Sendable {
    public let deviceId: Int64
    public let user: UserInfo
    public let token: DeviceTokenResponse
    enum CodingKeys: String, CodingKey { case user, token, deviceId = "device_id" }
}

// MARK: - uploads

public struct UploadCheckItem: Codable, Equatable, Sendable {
    public let sha256: String
    public let size: Int64
    public init(sha256: String, size: Int64) { self.sha256 = sha256; self.size = size }
}

public struct UploadCheckRequest: Codable, Sendable { public let items: [UploadCheckItem] }

public enum UploadCheckStatus: Equatable, Sendable {
    /// In the library or removed by a user (`ignored`). `mediaId` is absent for ignored
    /// content and for content this device did not create (PROTOCOL.md §6.1); it is stored
    /// opaquely and never used in another call.
    case known(mediaId: Int64?, ignored: Bool)
    case partial(uploadId: Int64, offset: Int64)
    case new
}

public struct UploadCheckResult: Decodable, Equatable, Sendable {
    public let sha256: String
    public let size: Int64
    public let status: UploadCheckStatus

    enum CodingKeys: String, CodingKey {
        case sha256, size, status, ignored, offset, mediaId = "media_id", uploadId = "upload_id"
    }

    public init(sha256: String, size: Int64, status: UploadCheckStatus) {
        self.sha256 = sha256; self.size = size; self.status = status
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        sha256 = try c.decode(String.self, forKey: .sha256)
        size = try c.decode(Int64.self, forKey: .size)
        switch try c.decode(String.self, forKey: .status) {
        case "known":
            status = .known(mediaId: try c.decodeIfPresent(Int64.self, forKey: .mediaId),
                            ignored: try c.decodeIfPresent(Bool.self, forKey: .ignored) ?? false)
        case "partial":
            status = .partial(uploadId: try c.decode(Int64.self, forKey: .uploadId),
                              offset: try c.decode(Int64.self, forKey: .offset))
        default:
            // "new", or a status this client does not know: uploading is always safe.
            status = .new
        }
    }
}

public struct UploadCheckResponse: Decodable, Sendable { public let items: [UploadCheckResult] }

public struct GeoPoint: Codable, Equatable, Hashable, Sendable {
    public var lat: Double
    public var lon: Double
    public var alt: Double?
    public init(lat: Double, lon: Double, alt: Double? = nil) { self.lat = lat; self.lon = lon; self.alt = alt }
}

/// `client_meta.resource_role` (`asset_links.variant`).
public enum ResourceRole: String, Codable, Sendable, CaseIterable, Comparable {
    case original, edited, alternate
    case liveMovie = "live_movie"

    /// Upload order: originals first (the server holds other roles until the original arrives).
    var rank: Int {
        switch self { case .original: return 0; case .alternate: return 1; case .liveMovie: return 2; case .edited: return 3 }
    }
    public static func < (a: ResourceRole, b: ResourceRole) -> Bool { a.rank < b.rank }
}

public struct ClientMeta: Codable, Equatable, Sendable {
    public var platform: Platform? = .ios
    public var localId: String?
    public var cloudId: String?
    public var resourceRole: ResourceRole?
    public var originalFileName: String?
    public var albums: [String] = []
    /// `PHAssetCollection.localIdentifier`s parallel to `albums` (same length and order).
    public var albumIds: [String] = []
    public var favorite: Bool?
    public var hidden: Bool?
    public var screenshot: Bool?
    public var livePhotoId: String?
    public var burstId: String?
    public var burstPicked: Bool?
    public var takenAt: String?
    public var timeZone: String?
    public var utcOffsetMin: Int?
    public var location: GeoPoint?

    public init() {}

    enum CodingKeys: String, CodingKey {
        case platform, albums, favorite, hidden, screenshot, location
        case localId = "local_id", cloudId = "cloud_id", resourceRole = "resource_role"
        case originalFileName = "original_file_name", livePhotoId = "live_photo_id", albumIds = "album_ids"
        case burstId = "burst_id", burstPicked = "burst_picked", takenAt = "taken_at"
        case timeZone = "time_zone", utcOffsetMin = "utc_offset_min"
    }
}

public struct CreateUploadRequest: Codable, Sendable {
    public let sha256: String
    public let size: Int64
    public let fileName: String
    public let mtime: String?
    public let clientMeta: ClientMeta
    public init(sha256: String, size: Int64, fileName: String, mtime: String?, clientMeta: ClientMeta) {
        self.sha256 = sha256; self.size = size; self.fileName = fileName; self.mtime = mtime; self.clientMeta = clientMeta
    }
    enum CodingKeys: String, CodingKey {
        case sha256, size, mtime, fileName = "file_name", clientMeta = "client_meta"
    }
}

/// A `media_id` as a device without the `library` scope receives it (PROTOCOL.md §6.2, §6.5):
/// the media id of an item this device created, or — for content it merely linked — an
/// opaque negative per-link handle. Clients store it as it came and never use it in another
/// call; it may also be absent (`/uploads/check`, `/sync/assets`).
public typealias OpaqueMediaRef = Int64

public enum CreateUploadResult: Equatable, Sendable {
    /// `201`: the token comes from the `Upload-Token` response header.
    case created(id: Int64, offset: Int64, expires: String, token: String)
    /// `200`: nothing to upload; the asset link (and its client_meta) was recorded.
    case known(mediaId: OpaqueMediaRef?)
}

public enum FinishState: String, Codable, Sendable { case imported, duplicate }

public struct FinishUploadResponse: Codable, Equatable, Sendable {
    public let state: String
    /// Opaque (see `OpaqueMediaRef`): negative for a `duplicate` of someone else's item.
    public let mediaId: OpaqueMediaRef?
    public init(state: String, mediaId: OpaqueMediaRef?) { self.state = state; self.mediaId = mediaId }
    enum CodingKeys: String, CodingKey { case state, mediaId = "media_id" }
}

// MARK: - sync

public enum FavoriteMapping: String, Codable, Sendable { case rating5, flagged }
public enum ScreenshotPolicy: String, Codable, Sendable { case include, exclude, tag }

public struct SyncRules: Codable, Equatable, Sendable {
    public var albumTagRoot: String
    public var favorite: FavoriteMapping
    public var uploadHidden: Bool
    public var screenshots: ScreenshotPolicy
    public var propagateDeletions: Bool
    public var maxDeletionsPerCall: Int

    public init(albumTagRoot: String = "Albums", favorite: FavoriteMapping = .rating5, uploadHidden: Bool = false,
                screenshots: ScreenshotPolicy = .include, propagateDeletions: Bool = false, maxDeletionsPerCall: Int = 50) {
        self.albumTagRoot = albumTagRoot; self.favorite = favorite; self.uploadHidden = uploadHidden
        self.screenshots = screenshots; self.propagateDeletions = propagateDeletions
        self.maxDeletionsPerCall = maxDeletionsPerCall
    }

    enum CodingKeys: String, CodingKey {
        case favorite, screenshots
        case albumTagRoot = "album_tag_root", uploadHidden = "upload_hidden"
        case propagateDeletions = "propagate_deletions", maxDeletionsPerCall = "max_deletions_per_call"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        albumTagRoot = try c.decode(String.self, forKey: .albumTagRoot)
        // Unknown enum values from a newer server fall back to the conservative default.
        favorite = FavoriteMapping(rawValue: try c.decode(String.self, forKey: .favorite)) ?? .rating5
        uploadHidden = try c.decode(Bool.self, forKey: .uploadHidden)
        screenshots = ScreenshotPolicy(rawValue: try c.decode(String.self, forKey: .screenshots)) ?? .include
        propagateDeletions = try c.decode(Bool.self, forKey: .propagateDeletions)
        maxDeletionsPerCall = try c.decode(Int.self, forKey: .maxDeletionsPerCall)
    }
}

public struct SyncStateResponse: Codable, Equatable, Sendable {
    public let deviceId: Int64?
    public let cursor: String?
    public let rules: SyncRules
    public let serverTime: String
    enum CodingKeys: String, CodingKey { case cursor, rules, deviceId = "device_id", serverTime = "server_time" }
}

public struct AssetDelta: Codable, Equatable, Sendable {
    public var localId: String
    public var cloudId: String?
    public var deleted: Bool?
    public var favorite: Bool?
    public var hidden: Bool?
    public var albums: [String]?
    /// Parallel to `albums` (same length and order); sent together with it.
    public var albumIds: [String]?
    public var edited: Bool?
    public var livePhotoId: String?
    public var takenAt: String?
    public var location: GeoPoint?
    /// Protocol follow-up 7: move the link of `replaces_local_id` to `local_id`.
    public var replacesLocalId: String?

    public init(localId: String, cloudId: String? = nil, deleted: Bool? = nil, favorite: Bool? = nil,
                hidden: Bool? = nil, albums: [String]? = nil, albumIds: [String]? = nil, edited: Bool? = nil,
                takenAt: String? = nil, location: GeoPoint? = nil, replacesLocalId: String? = nil) {
        self.localId = localId; self.cloudId = cloudId; self.deleted = deleted; self.favorite = favorite
        self.hidden = hidden; self.albums = albums; self.albumIds = albumIds; self.edited = edited; self.takenAt = takenAt
        self.location = location; self.replacesLocalId = replacesLocalId
    }

    var isDeletion: Bool { deleted == true }

    enum CodingKeys: String, CodingKey {
        case deleted, favorite, hidden, albums, edited, location
        case localId = "local_id", cloudId = "cloud_id", livePhotoId = "live_photo_id", takenAt = "taken_at"
        case replacesLocalId = "replaces_local_id", albumIds = "album_ids"
    }
}

public struct SyncAssetsRequest: Codable, Sendable {
    /// nil keeps the stored cursor (protocol follow-up 5); encoded as absent.
    public let cursor: String?
    public let assets: [AssetDelta]
    public init(cursor: String?, assets: [AssetDelta]) { self.cursor = cursor; self.assets = assets }
}

/// Outcome of one `/sync/assets` item (PROTOCOL.md §7.2). Unknown values from a newer
/// server decode as `.unknown`, which keeps the item pending (never acknowledged).
public enum AssetOutcome: Equatable, Sendable, Codable {
    case applied, unchanged, ignored, notLinked, rejected
    case unknown(String)

    public init(wire: String) {
        switch wire {
        case "applied": self = .applied
        case "unchanged": self = .unchanged
        case "ignored": self = .ignored
        case "not_linked": self = .notLinked
        case "rejected": self = .rejected
        default: self = .unknown(wire)
        }
    }

    public var wire: String {
        switch self {
        case .applied: return "applied"
        case .unchanged: return "unchanged"
        case .ignored: return "ignored"
        case .notLinked: return "not_linked"
        case .rejected: return "rejected"
        case .unknown(let s): return s
        }
    }

    public init(from decoder: Decoder) throws { self.init(wire: try decoder.singleValueContainer().decode(String.self)) }
    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(wire)
    }
}

/// Why an item was `rejected` (`AssetRejection`).
public enum AssetRejection: Equatable, Sendable, Codable {
    /// Creator-only fields were dropped, the link's own fields applied: final, acknowledge.
    case notOwner
    /// Over `max_deletions_per_call`: send again in a later call.
    case deleteCapExceeded
    /// Malformed item: nothing applied.
    case invalid
    /// `replaces_local_id` and `local_id` are linked to different media.
    case rekeyConflict
    case unknown(String)

    public init(wire: String) {
        switch wire {
        case "not_owner": self = .notOwner
        case "delete_cap_exceeded": self = .deleteCapExceeded
        case "invalid": self = .invalid
        case "rekey_conflict": self = .rekeyConflict
        default: self = .unknown(wire)
        }
    }

    public var wire: String {
        switch self {
        case .notOwner: return "not_owner"
        case .deleteCapExceeded: return "delete_cap_exceeded"
        case .invalid: return "invalid"
        case .rekeyConflict: return "rekey_conflict"
        case .unknown(let s): return s
        }
    }

    public init(from decoder: Decoder) throws { self.init(wire: try decoder.singleValueContainer().decode(String.self)) }
    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(wire)
    }
}

public struct AssetResult: Codable, Equatable, Sendable {
    public let localId: String
    public let outcome: AssetOutcome
    /// Present only for items this device created (opaque, never used in another call).
    public let mediaId: OpaqueMediaRef?
    /// Why the item was rejected (outcome `rejected` only).
    public let reason: AssetRejection?
    public init(localId: String, outcome: AssetOutcome, mediaId: OpaqueMediaRef? = nil, reason: AssetRejection? = nil) {
        self.localId = localId; self.outcome = outcome; self.mediaId = mediaId; self.reason = reason
    }
    enum CodingKeys: String, CodingKey { case outcome, reason, localId = "local_id", mediaId = "media_id" }
}

public struct SyncAssetsResponse: Codable, Sendable {
    public let results: [AssetResult]
    public let cursor: String?
    public init(results: [AssetResult], cursor: String?) { self.results = results; self.cursor = cursor }
}

// MARK: - people

public enum PersonLinkSource: String, Codable, Sendable { case contact, album, apple }

public struct PersonLink: Codable, Equatable, Hashable, Sendable {
    public var source: PersonLinkSource
    public var externalId: String
    public var deviceId: Int64?
    public var label: String?
    public init(source: PersonLinkSource, externalId: String, deviceId: Int64?, label: String?) {
        self.source = source; self.externalId = externalId; self.deviceId = deviceId; self.label = label
    }
    enum CodingKeys: String, CodingKey { case source, label, externalId = "external_id", deviceId = "device_id" }
}

public struct PersonSummary: Codable, Equatable, Identifiable, Sendable {
    public let id: Int64
    public let name: String
    public let hidden: Bool
    public let coverFaceId: Int64?
    public let faceCount: Int64
    public let suggestionCount: Int64
    public init(id: Int64, name: String, hidden: Bool = false, coverFaceId: Int64? = nil, faceCount: Int64 = 0,
                suggestionCount: Int64 = 0) {
        self.id = id; self.name = name; self.hidden = hidden; self.coverFaceId = coverFaceId
        self.faceCount = faceCount; self.suggestionCount = suggestionCount
    }
    enum CodingKeys: String, CodingKey {
        case id, name, hidden, coverFaceId = "cover_face_id", faceCount = "face_count", suggestionCount = "suggestion_count"
    }
}

public struct PersonDetail: Codable, Equatable, Identifiable, Sendable {
    public let id: Int64
    public let name: String
    public let hidden: Bool
    public let coverFaceId: Int64?
    public let faceCount: Int64
    public let suggestionCount: Int64
    public let links: [PersonLink]
    public let createdAt: String
    enum CodingKeys: String, CodingKey {
        case id, name, hidden, links, coverFaceId = "cover_face_id", faceCount = "face_count",
             suggestionCount = "suggestion_count", createdAt = "created_at"
    }
}

public struct Page<T: Decodable & Sendable>: Decodable, Sendable {
    public let items: [T]
    public let next: String?
}

/// PROTOCOL.md §7.4: `POST /people/{id}/reference-faces`, body = JPEG bytes (`Content-Type: image/jpeg`),
/// query `source=contact&external_id=<contact id>`; answers `201 {"face_id": …}`.
public struct ReferenceFaceResponse: Codable, Equatable, Sendable {
    public let faceId: Int64
    enum CodingKeys: String, CodingKey { case faceId = "face_id" }
}

/// PROTOCOL.md §7.4: `GET /people/contact-matches` →
/// `{"items": [{"person_id", "external_id", "score"}]}` — server-proposed person ↔ contact
/// matches computed from reference faces, for the user to confirm.
public struct ContactMatchProposal: Codable, Equatable, Hashable, Sendable {
    public let personId: Int64
    public let externalId: String
    public let score: Double
    public init(personId: Int64, externalId: String, score: Double) {
        self.personId = personId; self.externalId = externalId; self.score = score
    }
    enum CodingKeys: String, CodingKey { case score, personId = "person_id", externalId = "external_id" }
}

public struct ContactMatchesResponse: Codable, Sendable { public let items: [ContactMatchProposal] }

enum Wire {
    static func encoder() -> JSONEncoder {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        return e
    }
    static let decoder = JSONDecoder()
}

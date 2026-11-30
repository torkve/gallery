import Foundation

/// One resource of a phone asset as the app layer reads it from `PHAssetResource`.
public struct ResourceDescriptor: Codable, Equatable, Sendable {
    public var role: ResourceRole
    /// `PHAssetResourceType.rawValue`.
    public var resourceType: Int
    public var uti: String?
    public var originalFilename: String
    public init(role: ResourceRole, resourceType: Int, uti: String?, originalFilename: String) {
        self.role = role; self.resourceType = resourceType; self.uti = uti; self.originalFilename = originalFilename
    }
}

public struct AlbumRef: Equatable, Hashable, Codable, Sendable {
    public var id: String
    public var title: String
    public init(id: String, title: String) { self.id = id; self.title = title }
}

/// The platform-independent view of a `PHAsset` that the merge works on. The app layer
/// builds it; everything after that is tested on Linux.
public struct AssetSnapshot: Codable, Equatable, Sendable {
    public var localId: String
    public var cloudId: String?
    public var mediaKind: MediaKind
    /// `.photoScreenshot` or `.videoScreenRecording` subtype.
    public var isScreenshot: Bool
    public var favorite: Bool
    public var hidden: Bool
    public var albums: [AlbumRef]
    public var burstId: String?
    /// The user picked this frame (or it is the burst's representative).
    public var burstPicked: Bool
    public var creationDate: Date?
    public var modificationDate: Date?
    public var location: GeoPoint?
    /// Resources to upload, already mapped to roles (see `ResourceMapping`).
    public var resources: [ResourceDescriptor]

    public init(localId: String, cloudId: String? = nil, mediaKind: MediaKind, isScreenshot: Bool = false,
                favorite: Bool = false, hidden: Bool = false, albums: [AlbumRef] = [], burstId: String? = nil,
                burstPicked: Bool = false, creationDate: Date? = nil, modificationDate: Date? = nil,
                location: GeoPoint? = nil, resources: [ResourceDescriptor]) {
        self.localId = localId; self.cloudId = cloudId; self.mediaKind = mediaKind; self.isScreenshot = isScreenshot
        self.favorite = favorite; self.hidden = hidden; self.albums = albums; self.burstId = burstId
        self.burstPicked = burstPicked; self.creationDate = creationDate; self.modificationDate = modificationDate
        self.location = location; self.resources = resources
    }

    /// An edited rendition exists (the asset has adjustments).
    public var hasEdit: Bool { resources.contains { $0.role == .edited } }
}

/// `PHAssetResourceType` raw values (Photos framework, stable since iOS 9/10) and their
/// upload roles (DESIGN.md §11.3 "Per asset").
public enum ResourceMapping {
    public static let photo = 1
    public static let video = 2
    public static let audio = 3
    public static let alternatePhoto = 4
    public static let fullSizePhoto = 5
    public static let fullSizeVideo = 6
    public static let adjustmentData = 7
    public static let adjustmentBasePhoto = 8
    public static let pairedVideo = 9
    public static let fullSizePairedVideo = 10
    public static let adjustmentBasePairedVideo = 11
    public static let adjustmentBaseVideo = 12
    public static let photoProxy = 19

    /// Picks the uploaded resources from an asset's resource list:
    /// original photo/video → `original`; RAW+JPEG second photo → `alternate`; full-size
    /// edited rendition → `edited`; Live Photo movie → `live_movie`. Adjustment data,
    /// adjustment bases, proxies and the edited paired video are not uploaded.
    public static func descriptors(_ resources: [(type: Int, uti: String?, filename: String)], kind: MediaKind)
        -> [ResourceDescriptor] {
        var out: [ResourceDescriptor] = []
        func add(_ role: ResourceRole, _ r: (type: Int, uti: String?, filename: String)) {
            if !out.contains(where: { $0.role == role }) {
                out.append(ResourceDescriptor(role: role, resourceType: r.type, uti: r.uti, originalFilename: r.filename))
            }
        }
        let primaryType = kind == .video ? video : photo
        for r in resources where r.type == primaryType { add(.original, r) }
        if !out.contains(where: { $0.role == .original }) {
            // An asset whose primary resource is missing (e.g. only a proxy): nothing to upload.
            return []
        }
        for r in resources {
            switch r.type {
            case alternatePhoto where kind == .photo: add(.alternate, r)
            case fullSizePhoto where kind == .photo: add(.edited, r)
            case fullSizeVideo where kind == .video: add(.edited, r)
            case pairedVideo where kind == .photo: add(.liveMovie, r)
            default: break
            }
        }
        return out.sorted { $0.role < $1.role }
    }
}

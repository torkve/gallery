// UNVERIFIED (needs Xcode and a device): PhotoKit. Shared by the app and the upload extension.
import CoreLocation
import Foundation
import GalleryCore
import Photos

/// Photo library authorisation, stated honestly:
/// - `.authorized`: the whole library is backed up and deletions can be detected.
/// - `.limited`: only the photos the user selected are visible; the rest is not backed up,
///   and assets leaving the selection are never treated as deletions. The PhotoKit upload
///   extension requires full access and stays off.
enum PhotoAccess {
    enum State: Equatable { case notDetermined, denied, restricted, limited, full }

    static var state: State {
        switch PHPhotoLibrary.authorizationStatus(for: .readWrite) {
        case .authorized: return .full
        case .limited: return .limited
        case .denied: return .denied
        case .restricted: return .restricted
        case .notDetermined: return .notDetermined
        @unknown default: return .denied
        }
    }

    /// `.readWrite` is the only level that grants reading (`.addOnly` cannot see the library).
    static func request() async -> State {
        _ = await PHPhotoLibrary.requestAuthorization(for: .readWrite)
        return state
    }
}

/// Maps `PHAssetResourceType` (by case, not by raw value) to the core's resource constants.
enum ResourceTypes {
    static func constant(_ t: PHAssetResourceType) -> Int? {
        switch t {
        case .photo: return ResourceMapping.photo
        case .video: return ResourceMapping.video
        case .audio: return ResourceMapping.audio
        case .alternatePhoto: return ResourceMapping.alternatePhoto
        case .fullSizePhoto: return ResourceMapping.fullSizePhoto
        case .fullSizeVideo: return ResourceMapping.fullSizeVideo
        case .adjustmentData: return ResourceMapping.adjustmentData
        case .adjustmentBasePhoto: return ResourceMapping.adjustmentBasePhoto
        case .pairedVideo: return ResourceMapping.pairedVideo
        case .fullSizePairedVideo: return ResourceMapping.fullSizePairedVideo
        case .adjustmentBasePairedVideo: return ResourceMapping.adjustmentBasePairedVideo
        case .adjustmentBaseVideo: return ResourceMapping.adjustmentBaseVideo
        default: return nil // .photoProxy (iOS 17) and future types are not uploaded
        }
    }

    static func resource(for record: ResourceRecord, of asset: PHAsset) -> PHAssetResource? {
        PHAssetResource.assetResources(for: asset).first { constant($0.type) == record.resourceType }
    }
}

/// Builds `AssetSnapshot`s from `PHAsset`s and implements the core's `LibraryScanner` with
/// persistent change tokens (`fetchPersistentChanges(since:)`, iOS 16+), falling back to a
/// full enumeration when there is no token or it expired.
final class PhotoKitScanner: LibraryScanner, @unchecked Sendable {
    static let cursorPrefix = "ptok:"
    private let store: StateStore

    init(store: StateStore) { self.store = store }

    // MARK: cursor <-> PHPersistentChangeToken

    static func encode(_ token: PHPersistentChangeToken) -> String? {
        guard let d = try? NSKeyedArchiver.archivedData(withRootObject: token, requiringSecureCoding: true) else { return nil }
        return cursorPrefix + d.base64EncodedString()
    }

    static func decode(_ cursor: String?) -> PHPersistentChangeToken? {
        guard let c = cursor, c.hasPrefix(cursorPrefix), let d = Data(base64Encoded: String(c.dropFirst(cursorPrefix.count))) else {
            return nil
        }
        return try? NSKeyedUnarchiver.unarchivedObject(ofClass: PHPersistentChangeToken.self, from: d)
    }

    // MARK: LibraryScanner

    func scan(since cursor: String?, allowFull: Bool) async throws -> ScanResult {
        let library = PHPhotoLibrary.shared()
        guard PhotoAccess.state == .full || PhotoAccess.state == .limited else { throw ExportError.accessDenied }
        let current = library.currentChangeToken
        guard let currentCursor = Self.encode(current) else { throw ExportError.failed("cannot serialise change token") }
        if let token = Self.decode(cursor) {
            do {
                return try changes(since: token, library: library, newCursor: currentCursor)
            } catch let e as PHPhotosError where e.code == .persistentChangeTokenExpired
                || e.code == .persistentChangeDetailsUnavailable {
                // History pruned past our token: enumerate everything.
            }
        }
        guard allowFull else { return .skipped }
        return .full(snapshots: fullEnumeration(), fullAccess: PhotoAccess.state == .full, cursor: currentCursor)
    }

    private func changes(since token: PHPersistentChangeToken, library: PHPhotoLibrary, newCursor: String) throws -> ScanResult {
        var inserted = Set<String>(), updated = Set<String>(), deleted = Set<String>()
        var changedAlbums = Set<String>()
        for change in try library.fetchPersistentChanges(since: token) {
            let assets = try change.changeDetails(for: .asset)
            inserted.formUnion(assets.insertedLocalIdentifiers)
            updated.formUnion(assets.updatedLocalIdentifiers)
            deleted.formUnion(assets.deletedLocalIdentifiers)
            // Album membership changes show up on the collection, not on the asset.
            if let albums = try? change.changeDetails(for: .assetCollection) {
                changedAlbums.formUnion(albums.insertedLocalIdentifiers)
                changedAlbums.formUnion(albums.updatedLocalIdentifiers)
                changedAlbums.formUnion(albums.deletedLocalIdentifiers)
            }
        }
        var touched = inserted.union(updated)
        if !changedAlbums.isEmpty {
            touched.formUnion(assetsInAlbums(changedAlbums))
            // Assets that left a changed album: the store remembers their old membership.
            for id in (try? store.allAssetIds()) ?? [] {
                if let a = try? store.asset(id), !Set(a.albumIds).isDisjoint(with: changedAlbums) { touched.insert(id) }
            }
        }
        touched.subtract(deleted)
        let snapshots = snapshots(forLocalIds: Array(touched))
        // Identifiers that no longer resolve (deleted in between) are deletions too.
        let found = Set(snapshots.map(\.localId))
        let vanished = touched.subtracting(found).filter { (try? store.asset($0)) != nil }
        // With limited access, assets leaving the selection look deleted or unfetchable:
        // never report deletions then (README: limited access never infers deletions).
        let deletions = PhotoAccess.state == .full ? deleted.union(vanished) : []
        return .changes(deleted: Array(deletions), upserted: snapshots, cursor: newCursor)
    }

    private func fetchOptions() -> PHFetchOptions {
        let o = PHFetchOptions()
        o.includeHiddenAssets = true      // the server rule decides about hidden assets
        o.includeAllBurstAssets = true    // every frame of a burst is uploaded
        o.sortDescriptors = [NSSortDescriptor(key: "creationDate", ascending: true)]
        return o
    }

    private func fullEnumeration() -> [AssetSnapshot] {
        let albumsByAsset = albumMembership()
        let result = PHAsset.fetchAssets(with: fetchOptions())
        var assets: [PHAsset] = []
        assets.reserveCapacity(result.count)
        result.enumerateObjects { a, _, _ in assets.append(a) }
        return build(assets, albums: albumsByAsset)
    }

    func snapshots(forLocalIds ids: [String]) -> [AssetSnapshot] {
        guard !ids.isEmpty else { return [] }
        var assets: [PHAsset] = []
        for chunk in stride(from: 0, to: ids.count, by: 500).map({ Array(ids[$0..<min($0 + 500, ids.count)]) }) {
            let r = PHAsset.fetchAssets(withLocalIdentifiers: chunk, options: fetchOptions())
            r.enumerateObjects { a, _, _ in assets.append(a) }
        }
        var albums: [String: [AlbumRef]] = [:]
        for a in assets {
            let cols = PHAssetCollection.fetchAssetCollectionsContaining(a, with: .album, options: nil)
            cols.enumerateObjects { c, _, _ in
                if c.assetCollectionSubtype == .albumRegular {
                    albums[a.localIdentifier, default: []].append(AlbumRef(id: c.localIdentifier, title: c.localizedTitle ?? ""))
                }
            }
        }
        return build(assets, albums: albums)
    }

    /// User albums ("User album" row of DESIGN.md §11.3) → member asset ids.
    private func albumMembership() -> [String: [AlbumRef]] {
        var out: [String: [AlbumRef]] = [:]
        let cols = PHAssetCollection.fetchAssetCollections(with: .album, subtype: .albumRegular, options: nil)
        cols.enumerateObjects { c, _, _ in
            let ref = AlbumRef(id: c.localIdentifier, title: c.localizedTitle ?? "")
            let o = PHFetchOptions()
            o.includeHiddenAssets = true
            PHAsset.fetchAssets(in: c, options: o).enumerateObjects { a, _, _ in out[a.localIdentifier, default: []].append(ref) }
        }
        return out
    }

    private func assetsInAlbums(_ ids: Set<String>) -> Set<String> {
        var out = Set<String>()
        let cols = PHAssetCollection.fetchAssetCollections(withLocalIdentifiers: Array(ids), options: nil)
        cols.enumerateObjects { c, _, _ in
            let o = PHFetchOptions()
            o.includeHiddenAssets = true
            PHAsset.fetchAssets(in: c, options: o).enumerateObjects { a, _, _ in out.insert(a.localIdentifier) }
        }
        return out
    }

    private func build(_ assets: [PHAsset], albums: [String: [AlbumRef]]) -> [AssetSnapshot] {
        let cloud = cloudIds(assets.map(\.localIdentifier))
        return assets.compactMap { a in
            let kind: MediaKind
            switch a.mediaType {
            case .image: kind = .photo
            case .video: kind = .video
            case .audio: kind = .audio
            default: kind = .unknown
            }
            let resources = PHAssetResource.assetResources(for: a).compactMap { r -> (type: Int, uti: String?, filename: String)? in
                guard let c = ResourceTypes.constant(r.type) else { return nil }
                return (c, r.uniformTypeIdentifier, r.originalFilename)
            }
            let descriptors = ResourceMapping.descriptors(resources, kind: kind)
            let screenshot = a.mediaSubtypes.contains(.photoScreenshot) || a.mediaSubtypes.contains(.videoScreenRecording)
            let picked = a.burstSelectionTypes.contains(.userPick) || (a.burstIdentifier != nil && a.representsBurst)
            return AssetSnapshot(
                localId: a.localIdentifier, cloudId: cloud[a.localIdentifier], mediaKind: kind, isScreenshot: screenshot,
                favorite: a.isFavorite, hidden: a.isHidden, albums: albums[a.localIdentifier] ?? [],
                burstId: a.burstIdentifier, burstPicked: picked, creationDate: a.creationDate,
                modificationDate: a.modificationDate,
                location: a.location.map { GeoPoint(lat: $0.coordinate.latitude, lon: $0.coordinate.longitude,
                                                    alt: $0.verticalAccuracy >= 0 ? $0.altitude : nil) },
                resources: descriptors)
        }
    }

    /// `PHCloudIdentifier` strings (iOS 15+) for iCloud Photos assets, used to re-key assets
    /// whose local identifier changed (follow-up 7).
    private func cloudIds(_ ids: [String]) -> [String: String] {
        guard !ids.isEmpty else { return [:] }
        var out: [String: String] = [:]
        for chunk in stride(from: 0, to: ids.count, by: 1000).map({ Array(ids[$0..<min($0 + 1000, ids.count)]) }) {
            for (local, result) in PHPhotoLibrary.shared().cloudIdentifierMappings(forLocalIdentifiers: chunk) {
                if case .success(let c) = result { out[local] = c.stringValue }
            }
        }
        return out
    }
}

/// Streams a resource to a file with `PHAssetResourceManager.writeData(for:toFile:options:)`.
/// iCloud-only originals are downloaded when network access is allowed, with progress.
final class PhotoKitExporter: ResourceExporter, @unchecked Sendable {
    func export(_ resource: ResourceRecord, to destination: URL, allowNetwork: Bool,
                progress: @escaping @Sendable (Double) -> Void) async throws {
        guard PhotoAccess.state == .full || PhotoAccess.state == .limited else { throw ExportError.accessDenied }
        let fetched = PHAsset.fetchAssets(withLocalIdentifiers: [resource.localId], options: {
            let o = PHFetchOptions()
            o.includeHiddenAssets = true
            o.includeAllBurstAssets = true
            return o
        }())
        guard let asset = fetched.firstObject, let res = ResourceTypes.resource(for: resource, of: asset) else {
            throw ExportError.notFound
        }
        let opts = PHAssetResourceRequestOptions()
        opts.isNetworkAccessAllowed = allowNetwork
        opts.progressHandler = { p in progress(p) }
        try? FileManager.default.removeItem(at: destination)
        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
            PHAssetResourceManager.default().writeData(for: res, toFile: destination, options: opts) { error in
                if let error {
                    cont.resume(throwing: Self.map(error))
                } else {
                    cont.resume()
                }
            }
        }
    }

    private static func map(_ error: Error) -> ExportError {
        if let e = error as? PHPhotosError {
            switch e.code {
            case .networkAccessRequired: return .needsNetwork
            case .accessUserDenied, .accessRestricted: return .accessDenied
            default: break
            }
        }
        let ns = error as NSError
        if ns.domain == NSCocoaErrorDomain && ns.code == NSFileNoSuchFileError { return .notFound }
        return .failed(ns.localizedDescription)
    }
}

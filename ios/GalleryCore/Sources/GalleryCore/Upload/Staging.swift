import Foundation

/// Directory for exported resource copies and background-upload body files. On iOS it is
/// inside the app-group container (so the upload extension and background sessions can
/// read it) and excluded from backups by the app layer.
public final class StagingArea: @unchecked Sendable {
    public let directory: URL
    private let fm = FileManager.default

    public init(directory: URL) throws {
        self.directory = directory
        try fm.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    /// A file-system-safe name for one export of a resource. Every export gets its own
    /// generation suffix: a stale exporter (lost claim) can never replace the file a record
    /// references; its own file stays unreferenced and housekeeping removes it.
    public func fileName(for key: ResourceKey, uti: String?, originalFilename: String) -> String {
        let ext = (originalFilename as NSString).pathExtension.lowercased().filter { $0.isLetter || $0.isNumber }
        let safe = Hashing.sha256Hex(Data(key.id.utf8)).prefix(24)
        let generation = UUID().uuidString.replacingOccurrences(of: "-", with: "").prefix(12).lowercased()
        return ext.isEmpty ? "\(safe)-\(generation)" : "\(safe)-\(generation).\(ext.prefix(8))"
    }

    public func url(_ name: String) -> URL { directory.appendingPathComponent(name, isDirectory: false) }

    static let temporaryMarker = ".tmp-"

    /// A unique name for an export in progress (renamed into place when complete).
    public func temporaryName(for name: String) -> String { "\(name)\(Self.temporaryMarker)\(UUID().uuidString)" }

    /// Atomically replaces `name` with the completed file `temp`.
    public func moveIntoPlace(_ temp: String, as name: String) throws {
        let fm = FileManager.default
        if fm.fileExists(atPath: url(name).path) {
            _ = try fm.replaceItemAt(url(name), withItemAt: url(temp))
        } else {
            try fm.moveItem(at: url(temp), to: url(name))
        }
    }

    /// Removes files no record references: crash leftovers, bodies of deleted resources,
    /// abandoned exports. Any unreferenced file younger than `temporaryGrace` is kept: it may
    /// be another process's export in progress, or a completed export whose database
    /// reference is being committed right now. `keep`: names referenced by records; a remainder copy
    /// `<staged>.from<offset>` is kept while its staged file is kept.
    public func clean(keep: Set<String>, now: Date = Date(), temporaryGrace: TimeInterval = 3600) {
        let fm = FileManager.default
        let items = (try? fm.contentsOfDirectory(atPath: directory.path)) ?? []
        for n in items where !keep.contains(n) {
            let modified = (try? fm.attributesOfItem(atPath: url(n).path)[.modificationDate] as? Date) ?? .distantPast
            if now.timeIntervalSince(modified) < temporaryGrace { continue }
            if let r = n.range(of: ".from"), keep.contains(String(n[..<r.lowerBound])) { continue }
            remove(n)
        }
    }

    public func exists(_ name: String) -> Bool { fm.fileExists(atPath: url(name).path) }

    public func remove(_ name: String) { try? fm.removeItem(at: url(name)) }

    public func size(_ name: String) -> Int64? {
        (try? fm.attributesOfItem(atPath: url(name).path)[.size] as? NSNumber)?.int64Value
    }

    /// Bytes currently staged.
    public func totalBytes() -> Int64 {
        let items = (try? fm.contentsOfDirectory(atPath: directory.path)) ?? []
        return items.reduce(Int64(0)) { $0 + (size($1) ?? 0) }
    }

}

/// Exporting a resource's bytes (PhotoKit in the app; plain files in tests).
public protocol ResourceExporter: Sendable {
    /// Writes the bytes of `resource` to `destination` (which does not exist yet).
    /// `allowNetwork`: iCloud-only originals may be downloaded.
    func export(_ resource: ResourceRecord, to destination: URL, allowNetwork: Bool,
                progress: @escaping @Sendable (Double) -> Void) async throws
}

public enum ExportError: Error, Equatable, CustomStringConvertible {
    /// The asset or resource no longer exists.
    case notFound
    /// The original is only in iCloud and network access is not allowed now.
    case needsNetwork
    /// Photo library access was revoked or is limited for this asset.
    case accessDenied
    case failed(String)

    public var description: String {
        switch self {
        case .notFound: return "no longer in the photo library"
        case .needsNetwork: return "in iCloud; waiting for a network that allows downloading it"
        case .accessDenied: return "no permission to read this item"
        case .failed(let m): return "export failed: \(m)"
        }
    }
}

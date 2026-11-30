import Foundation

/// User settings (persisted in the store under `StoreKey.settings`).
public struct BackupSettings: Codable, Equatable, Sendable {
    public enum AlbumSelection: Codable, Equatable, Sendable {
        /// The whole library (everything the app can see).
        case allPhotos
        /// Only assets in at least one of these albums (`PHAssetCollection.localIdentifier`).
        case albums([String])
    }

    public var backupEnabled = true
    public var albumSelection: AlbumSelection = .allPhotos
    public var includeVideos = true
    /// The user's own choice; the server's `rules.screenshots = exclude` always wins.
    public var includeScreenshots = true
    /// Only effective when the server's `rules.upload_hidden` is true.
    public var includeHidden = true
    public var allowCellular = false
    public var allowCellularForVideos = false
    /// Upload while Low Power Mode is on.
    public var allowInLowPowerMode = false
    /// Only upload while charging (BGProcessingTask `requiresExternalPower`, foreground check).
    public var requireCharging = false
    /// Download iCloud-only originals for upload.
    public var allowICloudDownload = true
    /// Report phone deletions (the server only trashes, and only if its rules allow).
    public var propagateDeletions = false
    /// Use the PhotoKit background upload extension where the OS provides it.
    public var useUploadExtension = true

    public init() {}

    enum CodingKeys: String, CodingKey {
        case backupEnabled, albumSelection, includeVideos, includeScreenshots, includeHidden, allowCellular,
             allowCellularForVideos, allowInLowPowerMode, requireCharging, allowICloudDownload, propagateDeletions,
             useUploadExtension
    }

    /// Tolerates settings written by older versions (missing keys keep their defaults).
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        func v<T: Decodable>(_ k: CodingKeys, _ d: T) -> T { (try? c.decodeIfPresent(T.self, forKey: k)) ?? d }
        let d = BackupSettings()
        backupEnabled = v(.backupEnabled, d.backupEnabled)
        albumSelection = v(.albumSelection, d.albumSelection)
        includeVideos = v(.includeVideos, d.includeVideos)
        includeScreenshots = v(.includeScreenshots, d.includeScreenshots)
        includeHidden = v(.includeHidden, d.includeHidden)
        allowCellular = v(.allowCellular, d.allowCellular)
        allowCellularForVideos = v(.allowCellularForVideos, d.allowCellularForVideos)
        allowInLowPowerMode = v(.allowInLowPowerMode, d.allowInLowPowerMode)
        requireCharging = v(.requireCharging, d.requireCharging)
        allowICloudDownload = v(.allowICloudDownload, d.allowICloudDownload)
        propagateDeletions = v(.propagateDeletions, d.propagateDeletions)
        useUploadExtension = v(.useUploadExtension, d.useUploadExtension)
    }
}

/// The device state the constraints are evaluated against (filled by the app from
/// `NWPathMonitor`, `ProcessInfo.isLowPowerModeEnabled`, `UIDevice.batteryState`).
public struct DeviceConditions: Equatable, Sendable {
    public enum Network: String, Sendable { case none, wifiOrWired, cellular }
    public var network: Network
    /// `NWPath.isConstrained` (Low Data Mode).
    public var lowDataMode: Bool
    public var lowPowerMode: Bool
    public var charging: Bool

    public init(network: Network, lowDataMode: Bool = false, lowPowerMode: Bool = false, charging: Bool = false) {
        self.network = network; self.lowDataMode = lowDataMode; self.lowPowerMode = lowPowerMode
        self.charging = charging
    }
}

public enum TransferDecision: Equatable, Sendable {
    case allowed
    /// Wait; the string is a stable reason key the UI localises.
    case blocked(String)
}

public enum TransferPolicy {
    public static func evaluate(_ s: BackupSettings, _ c: DeviceConditions, isVideo: Bool = false) -> TransferDecision {
        if !s.backupEnabled { return .blocked("paused") }
        switch c.network {
        case .none: return .blocked("offline")
        case .cellular:
            if !s.allowCellular { return .blocked("waitingForWifi") }
            if isVideo && !s.allowCellularForVideos { return .blocked("waitingForWifiVideo") }
        case .wifiOrWired:
            break
        }
        // Low Data Mode is the user's "save data" signal on any network (background tasks are
        // created with allowsConstrainedNetworkAccess = false to match).
        if c.lowDataMode { return .blocked("lowDataMode") }
        if c.lowPowerMode && !s.allowInLowPowerMode { return .blocked("lowPowerMode") }
        if s.requireCharging && !c.charging { return .blocked("waitingForPower") }
        return .allowed
    }

    /// Whether PhotoKit may download iCloud-only originals now.
    public static func iCloudDownloadAllowed(_ s: BackupSettings, _ c: DeviceConditions) -> Bool {
        guard s.allowICloudDownload else { return false }
        if case .allowed = evaluate(s, c) { return true }
        return false
    }
}

/// Body sizes for background `URLSession` PATCH tasks. A background task's body must be a
/// file, so a resumed upload needs a copy of the remainder: the copy is capped by free disk.
public struct BackgroundChunkPolicy: Equatable, Sendable {
    public var maxChunkBytes: Int64 = 1 << 30
    public var minChunkBytes: Int64 = 8 << 20
    /// Fraction of free space one remainder copy may use.
    public var freeSpaceShare: Double = 0.25

    public init() {}

    public enum Plan: Equatable, Sendable {
        /// Send the staged file itself (offset 0, whole file fits in one task).
        case wholeFile
        /// Copy `[offset, offset+length)` to a temporary file and send that.
        case remainder(length: Int64)
        /// Not enough disk for even a minimal chunk.
        case noSpace
    }

    public func plan(size: Int64, offset: Int64, freeDiskBytes: Int64) -> Plan {
        let remaining = max(0, size - offset)
        if offset == 0 && remaining <= maxChunkBytes { return .wholeFile }
        let byDisk = Int64(Double(max(0, freeDiskBytes)) * freeSpaceShare)
        let len = min(remaining, maxChunkBytes, byDisk)
        if len < min(remaining, minChunkBytes) { return .noSpace }
        return .remainder(length: len)
    }
}

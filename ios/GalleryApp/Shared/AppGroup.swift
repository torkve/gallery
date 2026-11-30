// UNVERIFIED (needs Xcode): compiled only for iOS. Shared by the app and the upload extension.
import Foundation

/// Identifiers that come from build settings through Info.plist (see project.yml).
enum AppConfig {
    private static func info(_ key: String) -> String? {
        (Bundle.main.object(forInfoDictionaryKey: key) as? String).flatMap { $0.isEmpty ? nil : $0 }
    }

    static var bundleID: String { info("GalleryBundleID") ?? "org.gallery.backup" }
    static var appGroup: String { info("GalleryAppGroup") ?? "group.\(bundleID)" }
    /// `$(AppIdentifierPrefix)<bundle id>.shared` — the team-prefixed keychain access group.
    static var keychainGroup: String? { info("GalleryKeychainGroup") }
    /// The origin the PhotoKit upload extension is allowed to reach (`BackgroundUploadURLBase`).
    static var uploadExtensionOrigin: String? { info("GalleryUploadExtensionOrigin") }

    static var refreshTaskID: String { "\(bundleID).refresh" }
    static var processingTaskID: String { "\(bundleID).processing" }
    static var backgroundSessionID: String { "\(bundleID).background-upload" }
}

/// "The server revoked this device" survives until the user saw it, also when the upload
/// extension (another process) found out (`401 device_revoked`).
enum RevocationNotice {
    private static let key = "pairing.revokedNotice"
    static var pending: Bool {
        get { UserDefaults(suiteName: AppConfig.appGroup)?.bool(forKey: key) ?? false }
        set { UserDefaults(suiteName: AppConfig.appGroup)?.set(newValue, forKey: key) }
    }
}

/// Files in the shared app-group container (falls back to Application Support when the
/// entitlement is missing, e.g. in an unsigned simulator build).
enum SharedFiles {
    static var container: URL {
        if let u = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: AppConfig.appGroup) {
            return u
        }
        return FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    }

    static var databaseURL: URL { directory("State").appendingPathComponent("gallery-state.sqlite") }
    static var stagingURL: URL { directory("Staging") }

    private static func directory(_ name: String) -> URL {
        var u = container.appendingPathComponent(name, isDirectory: true)
        try? FileManager.default.createDirectory(at: u, withIntermediateDirectories: true)
        // Exported copies and state must not go into iCloud/iTunes backups.
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? u.setResourceValues(values)
        // Readable after first unlock (background sessions and BG tasks run while locked).
        try? FileManager.default.setAttributes([.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
                                               ofItemAtPath: u.path)
        return u
    }
}

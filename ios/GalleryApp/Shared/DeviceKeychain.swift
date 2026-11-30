// UNVERIFIED (needs Xcode and a device): Security.framework, Secure Enclave.
import Foundation
import GalleryCore
import Security

/// The device key of PROTOCOL.md §1 in the Secure Enclave:
/// `kSecAttrTokenIDSecureEnclave`, `kSecAttrKeyTypeECSECPrimeRandom`, 256 bits, permanent,
/// non-exportable, access control `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` +
/// `.privateKeyUsage` and no user-presence flag, so background uploads can sign while the
/// device is locked. Stored in the shared keychain access group so the upload extension
/// signs with the same key. The Secure Enclave is not available in the simulator.
final class SecureEnclaveKey: DeviceSigningKey, @unchecked Sendable {
    static let tag = Data("\(AppConfig.bundleID).device-key".utf8)

    private let privateKey: SecKey
    let publicJwk: EcPublicJwk

    private init(privateKey: SecKey) throws {
        guard let pub = SecKeyCopyPublicKey(privateKey) else { throw KeyError.badPublicKey }
        var err: Unmanaged<CFError>?
        guard let raw = SecKeyCopyExternalRepresentation(pub, &err) as Data? else {
            throw KeyError.keyUnavailable(err?.takeRetainedValue().localizedDescription ?? "no public key")
        }
        self.privateKey = privateKey
        self.publicJwk = try EcPublicJwk(x963: raw) // 04 || X || Y
    }

    private static func baseQuery() -> [String: Any] {
        var q: [String: Any] = [
            kSecClass as String: kSecClassKey,
            kSecAttrApplicationTag as String: tag,
            kSecAttrKeyType as String: kSecAttrKeyTypeECSECPrimeRandom,
        ]
        if let g = AppConfig.keychainGroup { q[kSecAttrAccessGroup as String] = g }
        return q
    }

    /// The existing key, if any.
    static func load() throws -> SecureEnclaveKey? {
        var q = baseQuery()
        q[kSecReturnRef as String] = true
        var item: CFTypeRef?
        let status = SecItemCopyMatching(q as CFDictionary, &item)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let item, CFGetTypeID(item) == SecKeyGetTypeID() else {
            throw KeyError.keyUnavailable("keychain status \(status)")
        }
        return try SecureEnclaveKey(privateKey: item as! SecKey) // swiftlint:disable:this force_cast
    }

    /// Creates a new key (replacing any old one).
    static func create() throws -> SecureEnclaveKey {
        delete()
        var err: Unmanaged<CFError>?
        guard let access = SecAccessControlCreateWithFlags(kCFAllocatorDefault,
                                                           kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
                                                           .privateKeyUsage, &err) else {
            throw KeyError.keyUnavailable(err?.takeRetainedValue().localizedDescription ?? "access control")
        }
        var priv: [String: Any] = [
            kSecAttrIsPermanent as String: true,
            kSecAttrApplicationTag as String: tag,
            kSecAttrAccessControl as String: access,
        ]
        if let g = AppConfig.keychainGroup { priv[kSecAttrAccessGroup as String] = g }
        let attrs: [String: Any] = [
            kSecAttrKeyType as String: kSecAttrKeyTypeECSECPrimeRandom,
            kSecAttrKeySizeInBits as String: 256,
            kSecAttrTokenID as String: kSecAttrTokenIDSecureEnclave,
            kSecPrivateKeyAttrs as String: priv,
        ]
        guard let key = SecKeyCreateRandomKey(attrs as CFDictionary, &err) else {
            throw KeyError.keyUnavailable(err?.takeRetainedValue().localizedDescription ?? "Secure Enclave key creation failed")
        }
        return try SecureEnclaveKey(privateKey: key)
    }

    static func delete() {
        SecItemDelete(baseQuery() as CFDictionary)
    }

    func signDER(_ message: Data) throws -> Data {
        var err: Unmanaged<CFError>?
        guard let sig = SecKeyCreateSignature(privateKey, .ecdsaSignatureMessageX962SHA256, message as CFData, &err) as Data? else {
            throw KeyError.signingFailed(err?.takeRetainedValue().localizedDescription ?? "signing failed")
        }
        return sig // DER; DpopProofBuilder converts it to R || S
    }
}

/// What the app remembers about its pairing (keychain, shared access group, available
/// after first unlock). The private key itself never leaves the Secure Enclave.
struct PairingRecord: Codable, Equatable {
    var origin: ServerOrigin
    var deviceId: Int64
    var deviceName: String
    var scopes: [String]
    var userDisplayName: String
    var pairedAt: Date

    var hasLibraryScope: Bool { scopes.contains(DeviceScope.library.rawValue) }
}

enum PairingStore {
    private static let service = "\(AppConfig.bundleID).pairing"
    private static let account = "pairing"

    private static func query() -> [String: Any] {
        var q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        if let g = AppConfig.keychainGroup { q[kSecAttrAccessGroup as String] = g }
        return q
    }

    static func load() -> PairingRecord? {
        var q = query()
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var item: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &item) == errSecSuccess, let data = item as? Data else { return nil }
        return try? JSONDecoder().decode(PairingRecord.self, from: data)
    }

    static func save(_ record: PairingRecord) throws {
        let data = try JSONEncoder().encode(record)
        SecItemDelete(query() as CFDictionary)
        var add = query()
        add[kSecValueData as String] = data
        add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(add as CFDictionary, nil)
        guard status == errSecSuccess else { throw KeyError.keyUnavailable("keychain status \(status)") }
    }

    static func clear() {
        SecItemDelete(query() as CFDictionary)
    }
}

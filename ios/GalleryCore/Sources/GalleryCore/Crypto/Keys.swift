import Crypto
import Foundation

/// A P-256 public key as the exact JWK of PROTOCOL.md §1:
/// `{"kty":"EC","crv":"P-256","x":…,"y":…}` with 32-byte big-endian coordinates.
public struct EcPublicJwk: Codable, Equatable, Hashable, Sendable {
    public var kty: String
    public var crv: String
    public var x: String
    public var y: String

    public init(x: String, y: String) {
        self.kty = "EC"
        self.crv = "P-256"
        self.x = x
        self.y = y
    }

    /// From the ANSI X9.63 uncompressed point `04 || X || Y` (what
    /// `SecKeyCopyExternalRepresentation` returns for an EC public key).
    public init(x963 point: Data) throws {
        let b = [UInt8](point)
        guard b.count == 65, b[0] == 0x04 else { throw KeyError.badPublicKey }
        self.init(x: Base64URL.encode(Data(b[1...32])), y: Base64URL.encode(Data(b[33...64])))
    }

    /// RFC 7638 thumbprint input: required members in lexicographic order, no whitespace.
    public var canonicalJSON: String {
        JSONText.object([("crv", JSONText.string(crv)), ("kty", JSONText.string(kty)),
                         ("x", JSONText.string(x)), ("y", JSONText.string(y))])
    }

    /// The JWK as it appears in the DPoP header: `kty, crv, x, y` in this order.
    var headerJSON: String {
        JSONText.object([("kty", JSONText.string(kty)), ("crv", JSONText.string(crv)),
                         ("x", JSONText.string(x)), ("y", JSONText.string(y))])
    }

    /// `jkt` = base64url(SHA-256(canonical JSON)).
    public var thumbprint: String {
        Base64URL.encode(Data(SHA256.hash(data: Data(canonicalJSON.utf8))))
    }
}

public enum KeyError: Error, Equatable {
    case badPublicKey
    case keyUnavailable(String)
    case signingFailed(String)
}

/// The device's long-term P-256 key (PROTOCOL.md §1). The app implements it with a
/// non-exportable Secure Enclave key; tests (and the simulator) use [SoftwareDeviceKey].
public protocol DeviceSigningKey: Sendable {
    var publicJwk: EcPublicJwk { get }
    /// ECDSA P-256 / SHA-256 over `message`, DER-encoded (X9.62), exactly what
    /// `SecKeyCreateSignature(.ecdsaSignatureMessageX962SHA256)` returns.
    func signDER(_ message: Data) throws -> Data
}

/// A software P-256 key (swift-crypto). It is exportable and therefore **not** the
/// credential PROTOCOL.md §1 asks for: tests and simulator builds only.
public struct SoftwareDeviceKey: DeviceSigningKey {
    public let privateKey: P256.Signing.PrivateKey

    public init(privateKey: P256.Signing.PrivateKey = .init()) {
        self.privateKey = privateKey
    }

    public var publicJwk: EcPublicJwk {
        // x963Representation is 04 || X || Y with fixed 32-byte coordinates.
        // swiftlint:disable:next force_try
        (try? EcPublicJwk(x963: privateKey.publicKey.x963Representation)) ?? EcPublicJwk(x: "", y: "")
    }

    public func signDER(_ message: Data) throws -> Data {
        do {
            return try privateKey.signature(for: message).derRepresentation
        } catch {
            throw KeyError.signingFailed(String(describing: error))
        }
    }

    /// Verifies a JWS `R || S` signature against a JWK (independent of the client code).
    public static func verifyRaw(jwk: EcPublicJwk, message: Data, raw: Data) -> Bool {
        guard let x = Base64URL.decode(jwk.x), let y = Base64URL.decode(jwk.y), x.count == 32, y.count == 32,
              let key = try? P256.Signing.PublicKey(x963Representation: Data([0x04]) + x + y),
              let sig = try? P256.Signing.ECDSASignature(rawRepresentation: raw)
        else { return false }
        return key.isValidSignature(sig, for: message)
    }
}

/// Source of random bytes (injectable for tests).
public protocol RandomBytes: Sendable {
    func bytes(_ count: Int) -> Data
}

public struct SystemRandom: RandomBytes {
    public init() {}
    public func bytes(_ count: Int) -> Data {
        var g = SystemRandomNumberGenerator()
        return Data((0..<count).map { _ in UInt8.random(in: 0...255, using: &g) })
    }
}

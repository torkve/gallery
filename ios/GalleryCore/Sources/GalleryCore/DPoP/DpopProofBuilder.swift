import Crypto
import Foundation

/// Builds DPoP proofs exactly as PROTOCOL.md §2 profiles RFC 9449:
/// header `{"typ":"dpop+jwt","alg":"ES256","jwk":{kty,crv,x,y}}`, payload
/// `{jti, htm, htu, iat, nonce?, ath?}`, ES256 signature as 64-byte `R || S`
/// (converted from the DER the key produces).
public struct DpopProofBuilder: Sendable {
    /// 16 random bytes → 22 base64url characters (≥ 16 bytes, ≤ 64 chars required).
    public static let jtiBytes = 16

    private let key: DeviceSigningKey
    private let random: RandomBytes
    private let headerB64: String

    public init(key: DeviceSigningKey, random: RandomBytes = SystemRandom()) {
        self.key = key
        self.random = random
        let header = JSONText.object([("typ", JSONText.string("dpop+jwt")),
                                      ("alg", JSONText.string("ES256")),
                                      ("jwk", key.publicJwk.headerJSON)])
        self.headerB64 = Base64URL.encode(header)
    }

    public enum BuildError: Error, Equatable {
        case htuHasQueryOrFragment
        case signing(String)
    }

    /// A fresh proof for one request.
    /// - Parameters:
    ///   - method: HTTP method; upper-cased into `htm`.
    ///   - htu: origin + path as sent on the wire, without query or fragment.
    ///   - iat: Unix seconds (already skew-corrected by the caller).
    ///   - nonce: the latest `DPoP-Nonce` seen, or nil on the very first request.
    ///   - accessToken: the token sent in `Authorization: DPoP …`, if any.
    public func build(method: String, htu: String, iat: Int64, nonce: String?, accessToken: String?) throws -> String {
        guard !htu.contains("?"), !htu.contains("#") else { throw BuildError.htuHasQueryOrFragment }
        var members: [(String, String)] = [
            ("jti", JSONText.string(Base64URL.encode(random.bytes(Self.jtiBytes)))),
            ("htm", JSONText.string(method.uppercased())),
            ("htu", JSONText.string(htu)),
            ("iat", String(iat)),
        ]
        if let nonce { members.append(("nonce", JSONText.string(nonce))) }
        if let accessToken { members.append(("ath", JSONText.string(Self.ath(accessToken)))) }
        let signingInput = headerB64 + "." + Base64URL.encode(JSONText.object(members))
        let raw: Data
        do {
            let der = try key.signDER(Data(signingInput.utf8))
            raw = try ECDSASignature.derToRaw(der)
        } catch {
            throw BuildError.signing(String(describing: error))
        }
        return signingInput + "." + Base64URL.encode(raw)
    }

    /// `ath` = base64url(SHA-256(ASCII(access_token))).
    public static func ath(_ accessToken: String) -> String {
        Base64URL.encode(Data(SHA256.hash(data: Data(accessToken.utf8))))
    }

    /// `htu` for `origin` (no trailing slash) and the raw, percent-encoded request path.
    public static func htu(origin: String, encodedPath: String) -> String {
        var path = Substring(encodedPath)
        if let q = path.firstIndex(where: { $0 == "?" || $0 == "#" }) { path = path[..<q] }
        var o = origin
        while o.hasSuffix("/") { o.removeLast() }
        return o + path
    }
}

import Foundation

/// RFC 4648 §5 base64url **without padding** (PROTOCOL.md §0).
public enum Base64URL {
    public static func encode(_ data: Data) -> String {
        var s = data.base64EncodedString()
        s = s.replacingOccurrences(of: "+", with: "-")
        s = s.replacingOccurrences(of: "/", with: "_")
        while s.hasSuffix("=") { s.removeLast() }
        return s
    }

    public static func encode(_ string: String) -> String { encode(Data(string.utf8)) }

    /// Decodes unpadded base64url. Returns nil for padding, characters outside the
    /// alphabet, impossible lengths, or non-canonical trailing bits.
    public static func decode(_ text: String) -> Data? {
        if text.isEmpty { return Data() }
        guard text.allSatisfy({ c in
            c.isASCII && (c.isLetter || c.isNumber || c == "-" || c == "_")
        }) else { return nil }
        let rem = text.count % 4
        if rem == 1 { return nil }
        var s = text.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        if rem > 0 { s += String(repeating: "=", count: 4 - rem) }
        guard let data = Data(base64Encoded: s) else { return nil }
        // Canonical form only: re-encoding must give the input back (rejects set trailing bits).
        return encode(data) == text ? data : nil
    }
}

/// Lower-case hexadecimal (PROTOCOL.md §0: SHA-256 digests are 64 lower-case hex digits).
public enum Hex {
    private static let digits = Array("0123456789abcdef".utf8)

    public static func encode<D: Sequence>(_ bytes: D) -> String where D.Element == UInt8 {
        var out = [UInt8]()
        out.reserveCapacity(64)
        for b in bytes {
            out.append(digits[Int(b >> 4)])
            out.append(digits[Int(b & 0x0f)])
        }
        return String(decoding: out, as: UTF8.self)
    }

    /// `^[0-9a-f]{64}$`
    public static func isSHA256(_ s: String) -> Bool {
        s.utf8.count == 64 && s.utf8.allSatisfy { (0x30...0x39).contains($0) || (0x61...0x66).contains($0) }
    }
}

/// Minimal JSON string literal encoder, used where member order matters (JWS header and
/// payload, RFC 7638 thumbprint input) and `JSONEncoder` gives no ordering guarantee.
enum JSONText {
    static func string(_ s: String) -> String {
        var out = "\""
        for scalar in s.unicodeScalars {
            switch scalar {
            case "\"": out += "\\\""
            case "\\": out += "\\\\"
            case "\n": out += "\\n"
            case "\r": out += "\\r"
            case "\t": out += "\\t"
            default:
                if scalar.value < 0x20 {
                    out += String(format: "\\u%04x", scalar.value)
                } else {
                    out.unicodeScalars.append(scalar)
                }
            }
        }
        return out + "\""
    }

    /// `{"k1":v1,"k2":v2}` with values already encoded as JSON.
    static func object(_ members: [(String, String)]) -> String {
        "{" + members.map { string($0.0) + ":" + $0.1 }.joined(separator: ",") + "}"
    }
}

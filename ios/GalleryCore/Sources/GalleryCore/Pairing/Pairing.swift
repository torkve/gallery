import Foundation

public struct PairingFormatError: Error, Equatable, CustomStringConvertible {
    public let reason: String
    public init(_ reason: String) { self.reason = reason }
    public var description: String { reason }
}

/// A normalised server origin `https://host[:port]` (PROTOCOL.md §0 "Origin"): lower-case
/// scheme and host, default port removed, no path, query, fragment or user info. Plain
/// `http` is accepted only with `allowHTTP` (tests); the app relies on ATS defaults.
public struct ServerOrigin: Hashable, Codable, Sendable, CustomStringConvertible {
    public static let apiPrefix = "/api/v1"
    public let value: String

    private init(value: String) { self.value = value }

    public var description: String { value }

    /// Absolute URL of an API route, e.g. `apiURL("/uploads/check")`.
    public func apiURL(_ path: String) -> URL {
        precondition(path.hasPrefix("/"), "path must start with /")
        // The origin and the fixed route templates are valid URL text by construction.
        return URL(string: value + Self.apiPrefix + path)!
    }

    public static func parse(_ text: String, allowHTTP: Bool = false) throws -> ServerOrigin {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let comps = URLComponents(string: trimmed) else { throw PairingFormatError("server is not a URL") }
        guard let scheme = comps.scheme?.lowercased() else { throw PairingFormatError("server URL has no scheme") }
        guard scheme == "https" || (allowHTTP && scheme == "http") else {
            throw PairingFormatError("server URL must use https")
        }
        if comps.percentEncodedUser != nil || comps.percentEncodedPassword != nil {
            throw PairingFormatError("server URL must not contain user info")
        }
        guard let host = comps.percentEncodedHost?.lowercased(), !host.isEmpty else {
            throw PairingFormatError("server URL has no host")
        }
        let path = comps.percentEncodedPath
        if !path.isEmpty && path != "/" { throw PairingFormatError("server URL must be an origin without a path") }
        if comps.percentEncodedQuery != nil || comps.percentEncodedFragment != nil {
            throw PairingFormatError("server URL must not have a query or fragment")
        }
        let defaultPort = scheme == "https" ? 443 : 80
        let authority: String
        if let port = comps.port, port != defaultPort {
            guard (1...65535).contains(port) else { throw PairingFormatError("server URL has an invalid port") }
            authority = "\(host):\(port)"
        } else {
            authority = host
        }
        let value = "\(scheme)://\(authority)"
        // Guarantees that apiURL(_:) can always build a URL from this origin.
        guard URL(string: value + apiPrefix + "/") != nil else { throw PairingFormatError("server URL is not valid") }
        return ServerOrigin(value: value)
    }

    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = try ServerOrigin.parse(raw, allowHTTP: raw.hasPrefix("http://"))
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        try c.encode(value)
    }
}

/// Parsed `gallery-pair:v1?server=<origin>&code=<code>` (PROTOCOL.md §3.1).
public struct PairingPayload: Equatable, Sendable {
    public static let scheme = "gallery-pair"
    public static let version = "v1"
    /// RFC 4648 base32 alphabet, 26 characters = 128 bits (§3.1, protocol follow-up 1).
    static let codeAlphabet = Set("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567")

    public let server: ServerOrigin
    public let code: String

    public init(server: ServerOrigin, code: String) {
        self.server = server
        self.code = code
    }

    /// Manual-entry rule: upper-case, strip spaces and `-`, then validate.
    public static func normalizeCode(_ raw: String) throws -> String {
        let code = String(raw.uppercased().filter { $0 != " " && $0 != "-" && $0 != "\t" })
        guard code.count == 26, code.allSatisfy({ codeAlphabet.contains($0) }) else {
            throw PairingFormatError("pairing code must be 26 characters A–Z, 2–7")
        }
        return code
    }

    public static func parse(_ text: String, allowHTTP: Bool = false) throws -> PairingPayload {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let colon = trimmed.firstIndex(of: ":"), colon != trimmed.startIndex,
              trimmed[..<colon].lowercased() == scheme
        else { throw PairingFormatError("not a gallery pairing code") }
        let rest = trimmed[trimmed.index(after: colon)...]
        let q = rest.firstIndex(of: "?")
        let ver = q.map { rest[..<$0] } ?? rest
        guard ver == version else { throw PairingFormatError("unsupported pairing version '\(ver)'") }
        guard let q else { throw PairingFormatError("pairing payload has no parameters") }
        var params: [String: String] = [:]
        for part in rest[rest.index(after: q)...].split(separator: "&", omittingEmptySubsequences: true) {
            guard let eq = part.firstIndex(of: "="), eq != part.startIndex else {
                throw PairingFormatError("malformed pairing parameter")
            }
            let name = String(part[..<eq])
            guard let value = String(part[part.index(after: eq)...]).removingPercentEncoding else {
                throw PairingFormatError("malformed percent-encoding")
            }
            if params.updateValue(value, forKey: name) != nil {
                throw PairingFormatError("duplicate parameter '\(name)'")
            }
        }
        guard let server = params["server"] else { throw PairingFormatError("pairing payload has no server") }
        guard let code = params["code"] else { throw PairingFormatError("pairing payload has no code") }
        return PairingPayload(server: try ServerOrigin.parse(server, allowHTTP: allowHTTP),
                              code: try normalizeCode(code))
    }
}

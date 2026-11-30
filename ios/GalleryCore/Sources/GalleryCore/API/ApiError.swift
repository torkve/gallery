import Foundation

/// Error codes the client branches on (docs/API.md §Error codes). Clients branch on the
/// envelope `code`, never on the message (PROTOCOL.md §0).
public enum ErrorCode {
    public static let useDpopNonce = "use_dpop_nonce"
    public static let invalidDpopProof = "invalid_dpop_proof"
    public static let invalidToken = "invalid_token"
    public static let deviceRevoked = "device_revoked"
    public static let pairingCodeInvalid = "pairing_code_invalid"
    public static let alreadyExists = "already_exists"
    public static let validationFailed = "validation_failed"
    public static let rateLimited = "rate_limited"
    public static let scopeMissing = "scope_missing"
    public static let forbidden = "forbidden"
    public static let notFound = "not_found"
    public static let conflict = "conflict"
    public static let methodNotAllowed = "method_not_allowed"
    public static let notImplemented = "not_implemented"
    public static let uploadTokenInvalid = "upload_token_invalid"
    public static let uploadOffsetMismatch = "upload_offset_mismatch"
    public static let uploadIncomplete = "upload_incomplete"
    public static let uploadHashMismatch = "upload_hash_mismatch"
    public static let uploadSizeExceeded = "upload_size_exceeded"
    public static let uploadExpired = "upload_expired"
    public static let contentIgnored = "content_ignored"
    public static let unsupportedFormat = "unsupported_format"
    public static let unsupportedMediaType = "unsupported_media_type"
    public static let insufficientStorage = "insufficient_storage"
    public static let quotaExceeded = "quota_exceeded"
    public static let deleteCapExceeded = "delete_cap_exceeded"
    public static let serviceUnavailable = "service_unavailable"
    public static let unauthenticated = "unauthenticated"
    public static let unknown = "unknown"
}

/// A JSON value (used for `error.details`).
public enum JSONValue: Codable, Equatable, Sendable {
    case null, bool(Bool), number(Double), string(String), array([JSONValue]), object([String: JSONValue])

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() { self = .null }
        else if let b = try? c.decode(Bool.self) { self = .bool(b) }
        else if let n = try? c.decode(Double.self) { self = .number(n) }
        else if let s = try? c.decode(String.self) { self = .string(s) }
        else if let a = try? c.decode([JSONValue].self) { self = .array(a) }
        else { self = .object(try c.decode([String: JSONValue].self)) }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .null: try c.encodeNil()
        case .bool(let b): try c.encode(b)
        case .number(let n): try c.encode(n)
        case .string(let s): try c.encode(s)
        case .array(let a): try c.encode(a)
        case .object(let o): try c.encode(o)
        }
    }

    public var int64: Int64? {
        if case .number(let n) = self, n >= 0, n == n.rounded(), n < 9.0e15 { return Int64(n) }
        return nil
    }
}

/// A non-2xx answer. `code` is the envelope's `error.code`; `HEAD` errors carry no body, so
/// their code is derived from the status (and `WWW-Authenticate`) alone.
public struct ApiError: Error, CustomStringConvertible, Sendable {
    public let status: Int
    public let code: String
    public let message: String
    public let details: [String: JSONValue]?
    /// `Retry-After` seconds (429, 503).
    public let retryAfterSeconds: Int64?
    /// `Upload-Offset` response header (409 offset mismatch).
    public let uploadOffsetHeader: Int64?

    public init(status: Int, code: String, message: String = "", details: [String: JSONValue]? = nil,
                retryAfterSeconds: Int64? = nil, uploadOffsetHeader: Int64? = nil) {
        self.status = status
        self.code = code
        self.message = message
        self.details = details
        self.retryAfterSeconds = retryAfterSeconds
        self.uploadOffsetHeader = uploadOffsetHeader
    }

    /// The server's offset from `details.offset` or the `Upload-Offset` header.
    public var serverOffset: Int64? { details?["offset"]?.int64 ?? uploadOffsetHeader }

    public var isDeviceRevoked: Bool { code == ErrorCode.deviceRevoked }

    /// The server asks every client to slow down (`429`, or `503` from the global request
    /// limits / maintenance): wait at least `Retry-After` before the next request.
    public var isBackpressure: Bool { status == 429 || status == 503 }

    public var description: String { "server: \(code) (HTTP \(status))" }

    private struct Envelope: Decodable {
        struct Body: Decodable {
            let code: String
            let message: String?
            let details: JSONValue?
        }
        let error: Body
    }

    /// Maps an error response to an `ApiError`. `uploadRoute`: the request carried an
    /// `Upload-Token` (bodiless 401 then means `upload_token_invalid`).
    public static func from(_ resp: HTTPResponse, uploadRoute: Bool, now: Date = Date()) -> ApiError {
        let env = resp.body.isEmpty ? nil : try? JSONDecoder().decode(Envelope.self, from: resp.body)
        let code = env?.error.code ?? wwwAuthenticateError(resp) ?? codeForStatus(resp.status, uploadRoute: uploadRoute)
        var details: [String: JSONValue]?
        if case .object(let o)? = env?.error.details { details = o }
        let retryAfter: Int64? = resp.header("Retry-After").flatMap { v in
            let t = v.trimmingCharacters(in: .whitespaces)
            if let s = Int64(t) { return max(0, s) }
            return HTTPDate.parse(t).map { max(0, Int64($0.timeIntervalSince(now))) }
        }
        let offset = resp.header("Upload-Offset").flatMap { Int64($0.trimmingCharacters(in: .whitespaces)) }
            .flatMap { $0 >= 0 ? $0 : nil }
        return ApiError(status: resp.status, code: code, message: env?.error.message ?? "HTTP \(resp.status)",
                        details: details, retryAfterSeconds: retryAfter, uploadOffsetHeader: offset)
    }

    private static func wwwAuthenticateError(_ resp: HTTPResponse) -> String? {
        guard let h = resp.header("WWW-Authenticate"), let r = h.range(of: "error=\"") else { return nil }
        let rest = h[r.upperBound...]
        guard let end = rest.firstIndex(of: "\"") else { return nil }
        let code = String(rest[..<end])
        return code.allSatisfy({ $0.isASCII && ($0.isLowercase || $0 == "_") }) && !code.isEmpty ? code : nil
    }

    /// Status-only mapping, for bodiless responses (`HEAD`, proxies).
    static func codeForStatus(_ status: Int, uploadRoute: Bool) -> String {
        switch status {
        case 401: return uploadRoute ? ErrorCode.uploadTokenInvalid : ErrorCode.unauthenticated
        case 404: return ErrorCode.notFound
        case 405: return ErrorCode.methodNotAllowed
        case 410: return ErrorCode.uploadExpired
        case 413: return ErrorCode.uploadSizeExceeded
        case 415: return ErrorCode.unsupportedMediaType
        case 429: return ErrorCode.rateLimited
        case 501: return ErrorCode.notImplemented
        case 503: return ErrorCode.serviceUnavailable
        case 507: return ErrorCode.insufficientStorage
        default: return ErrorCode.unknown
        }
    }
}

/// The response could not be understood (malformed JSON, missing header).
public struct ProtocolViolation: Error, CustomStringConvertible, Sendable {
    public let message: String
    public init(_ message: String) { self.message = message }
    public var description: String { "unexpected server response: \(message)" }
}

import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

/// One HTTP exchange, independent of URLSession so the protocol logic can be tested with
/// an in-process fake server and reused to describe background-session requests.
public struct HTTPRequest: Sendable {
    public var method: String
    public var url: URL
    /// Header names as sent; looked up case-insensitively.
    public var headers: [(String, String)]
    public var body: Data?
    public var timeout: TimeInterval

    public init(method: String, url: URL, headers: [(String, String)] = [], body: Data? = nil,
                timeout: TimeInterval = 90) {
        self.method = method
        self.url = url
        self.headers = headers
        self.body = body
        self.timeout = timeout
    }

    public func header(_ name: String) -> String? {
        headers.first { $0.0.caseInsensitiveCompare(name) == .orderedSame }?.1
    }

    public mutating func setHeader(_ name: String, _ value: String) {
        headers.removeAll { $0.0.caseInsensitiveCompare(name) == .orderedSame }
        headers.append((name, value))
    }

    /// The path as sent on the wire (percent-encoding preserved), for `htu`.
    public var encodedPath: String {
        URLComponents(url: url, resolvingAgainstBaseURL: false)?.percentEncodedPath ?? url.path
    }

    /// A `URLRequest` with the same method, headers and body (used by the transports and
    /// by background upload tasks, whose body comes from a file instead).
    /// `Content-Length` is left out: it is reserved for the URL loading system, which sets it
    /// from the body or the upload file.
    public func urlRequest(includeBody: Bool = true) -> URLRequest {
        var r = URLRequest(url: url, timeoutInterval: timeout)
        r.httpMethod = method
        for (k, v) in headers where k.caseInsensitiveCompare("Content-Length") != .orderedSame {
            r.setValue(v, forHTTPHeaderField: k)
        }
        if includeBody { r.httpBody = body }
        return r
    }
}

public struct HTTPResponse: Sendable {
    public var status: Int
    /// Header names lower-cased.
    public var headers: [String: String]
    public var body: Data

    public init(status: Int, headers: [String: String] = [:], body: Data = Data()) {
        self.status = status
        var h: [String: String] = [:]
        for (k, v) in headers { h[k.lowercased()] = v }
        self.headers = h
        self.body = body
    }

    public func header(_ name: String) -> String? { headers[name.lowercased()] }
    public var isSuccess: Bool { (200..<300).contains(status) }
}

/// A transport-level failure (no HTTP response): DNS, TLS, connection drop, timeout.
public struct TransportError: Error, CustomStringConvertible, Sendable {
    public let message: String
    /// `URLError.Code.rawValue` when the failure came from URLSession.
    public let urlErrorCode: Int?
    public init(_ message: String, urlErrorCode: Int? = nil) {
        self.message = message
        self.urlErrorCode = urlErrorCode
    }
    public var description: String { "network: \(message)" }
}

public protocol HTTPTransport: Sendable {
    func send(_ request: HTTPRequest) async throws -> HTTPResponse
}

/// `URLSession` transport for foreground (and extension) requests. Redirects are not
/// followed (a DPoP proof is bound to one URL), cookies are not used.
public final class URLSessionTransport: NSObject, HTTPTransport, URLSessionTaskDelegate, @unchecked Sendable {
    private var session: URLSession!

    public init(configuration: URLSessionConfiguration = URLSessionTransport.defaultConfiguration()) {
        super.init()
        session = URLSession(configuration: configuration, delegate: self, delegateQueue: nil)
    }

    public static func defaultConfiguration() -> URLSessionConfiguration {
        let c = URLSessionConfiguration.ephemeral
        c.timeoutIntervalForRequest = 90
        c.timeoutIntervalForResource = 60 * 60
        c.httpShouldSetCookies = false
        c.httpCookieAcceptPolicy = .never
        c.urlCache = nil
        c.requestCachePolicy = .reloadIgnoringLocalCacheData
        return c
    }

    public func send(_ request: HTTPRequest) async throws -> HTTPResponse {
        let (data, response): (Data, URLResponse)
        do {
            (data, response) = try await session.data(for: request.urlRequest())
        } catch let e as URLError {
            throw TransportError(e.localizedDescription, urlErrorCode: e.code.rawValue)
        } catch {
            throw TransportError(String(describing: error))
        }
        guard let http = response as? HTTPURLResponse else { throw TransportError("not an HTTP response") }
        var headers: [String: String] = [:]
        for (k, v) in http.allHeaderFields {
            if let k = k as? String, let v = v as? String { headers[k] = v }
        }
        return HTTPResponse(status: http.statusCode, headers: headers, body: data)
    }

    public func urlSession(_ session: URLSession, task: URLSessionTask,
                           willPerformHTTPRedirection response: HTTPURLResponse,
                           newRequest request: URLRequest,
                           completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(nil)
    }
}

enum HTTPDate {
    private static let formats = ["EEE, dd MMM yyyy HH:mm:ss zzz", "EEEE, dd-MMM-yy HH:mm:ss zzz", "EEE MMM d HH:mm:ss yyyy"]

    static func parse(_ s: String) -> Date? {
        for f in formats {
            let df = DateFormatter()
            df.locale = Locale(identifier: "en_US_POSIX")
            df.timeZone = TimeZone(identifier: "GMT")
            df.dateFormat = f
            if let d = df.date(from: s) { return d }
        }
        return nil
    }

    static func format(_ d: Date) -> String {
        let df = DateFormatter()
        df.locale = Locale(identifier: "en_US_POSIX")
        df.timeZone = TimeZone(identifier: "GMT")
        df.dateFormat = "EEE, dd MMM yyyy HH:mm:ss 'GMT'"
        return df.string(from: d)
    }
}

enum RFC3339 {
    static func format(_ d: Date) -> String {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f.string(from: Date(timeIntervalSince1970: d.timeIntervalSince1970.rounded(.down)))
    }

    static func parse(_ s: String) -> Date? {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        if let d = f.date(from: s) { return d }
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f.date(from: s)
    }
}

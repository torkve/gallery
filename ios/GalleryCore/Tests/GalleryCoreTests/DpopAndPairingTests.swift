import Foundation
import XCTest
@testable import GalleryCore

/// Fixed random bytes, so the jti is predictable where a test needs it.
struct CountingRandom: RandomBytes {
    final class Box: @unchecked Sendable { var n: UInt8 = 0 }
    let box = Box()
    func bytes(_ count: Int) -> Data {
        box.n &+= 1
        return Data((0..<count).map { UInt8(truncatingIfNeeded: Int(box.n) &* 31 &+ $0) })
    }
}

final class DpopProofBuilderTests: XCTestCase {
    let key = SoftwareDeviceKey()
    let iat: Int64 = 1_715_938_230 // PROTOCOL.md §3.2 example

    private func decode(_ part: Substring) throws -> [String: Any] {
        XCTAssertFalse(part.contains("="), "no padding")
        let d = try XCTUnwrap(Base64URL.decode(String(part)))
        return try XCTUnwrap(try JSONSerialization.jsonObject(with: d) as? [String: Any])
    }

    func testPairingProofMatchesTheProtocolShapeAndVerifies() throws {
        let b = DpopProofBuilder(key: key)
        let proof = try b.build(method: "post", htu: "https://photos.example.org/api/v1/devices/pair", iat: iat,
                                nonce: "n_3qT9xW1yZ", accessToken: nil)
        let parts = proof.split(separator: ".", omittingEmptySubsequences: false)
        XCTAssertEqual(parts.count, 3)

        // Member order of the header is exactly typ, alg, jwk (kty, crv, x, y).
        let headerText = String(decoding: Base64URL.decode(String(parts[0]))!, as: UTF8.self)
        XCTAssertEqual(headerText, #"{"typ":"dpop+jwt","alg":"ES256","jwk":{"kty":"EC","crv":"P-256","x":""#
                       + key.publicJwk.x + #"","y":""# + key.publicJwk.y + #""}}"#)
        let header = try decode(parts[0])
        let jwk = try XCTUnwrap(header["jwk"] as? [String: Any])
        XCTAssertEqual(Set(jwk.keys), ["kty", "crv", "x", "y"]) // no "d"

        let payload = try decode(parts[1])
        XCTAssertEqual(Set(payload.keys), ["jti", "htm", "htu", "iat", "nonce"]) // no ath without a token
        XCTAssertEqual(payload["htm"] as? String, "POST")
        XCTAssertEqual(payload["htu"] as? String, "https://photos.example.org/api/v1/devices/pair")
        XCTAssertEqual((payload["iat"] as? NSNumber)?.int64Value, iat)
        XCTAssertTrue(String(decoding: Base64URL.decode(String(parts[1]))!, as: UTF8.self).contains("\"iat\":1715938230"),
                      "iat is a JSON integer")
        XCTAssertEqual(payload["nonce"] as? String, "n_3qT9xW1yZ")
        let jti = try XCTUnwrap(payload["jti"] as? String)
        XCTAssertLessThanOrEqual(jti.count, 64)
        XCTAssertGreaterThanOrEqual(Base64URL.decode(jti)?.count ?? 0, 16)

        let sig = try XCTUnwrap(Base64URL.decode(String(parts[2])))
        XCTAssertEqual(sig.count, 64)
        XCTAssertTrue(SoftwareDeviceKey.verifyRaw(jwk: key.publicJwk, message: Data((parts[0] + "." + parts[1]).utf8), raw: sig))
        let tampered = Base64URL.encode(String(decoding: Base64URL.decode(String(parts[1]))!, as: UTF8.self)
            .replacingOccurrences(of: "POST", with: "GET"))
        XCTAssertFalse(SoftwareDeviceKey.verifyRaw(jwk: key.publicJwk, message: Data((parts[0] + "." + tampered).utf8), raw: sig))
    }

    func testApiProofCarriesAthOfTheAccessToken() throws {
        let b = DpopProofBuilder(key: key)
        // RFC 9449 §7.1 example token and its ath.
        let p = try b.build(method: "GET", htu: "https://photos.example.org/api/v1/sync/state", iat: iat, nonce: "n1",
                            accessToken: "Kz~8mXK1EalYznwH-LC-1fBAo.4Ljp~zsPE_NeO.gxU")
        let payload = try decode(p.split(separator: ".")[1])
        XCTAssertEqual(payload["ath"] as? String, "fUHyO2r2Z3DZ53EsNrWBb0xWXoaNy59IiKCAqksmQEo")
        // PROTOCOL.md example token (same value the Android tests check).
        XCTAssertEqual(DpopProofBuilder.ath("gat_Zq0yX2m4K8uQ1vW7sR3tB6nP9cL5dF0hJ"), "uRMdfQCjp9xP1Kv6lGW2wdkXZuP-aWOpoBBZm4d8xH8")
    }

    func testFirstRequestWithoutANonceOmitsTheClaim() throws {
        let p = try DpopProofBuilder(key: key).build(method: "POST", htu: "https://h/api/v1/devices/token", iat: iat,
                                                     nonce: nil, accessToken: nil)
        XCTAssertNil(try decode(p.split(separator: ".")[1])["nonce"])
    }

    func testJtiIsNeverReused() throws {
        let b = DpopProofBuilder(key: key)
        var seen = Set<String>()
        for _ in 0..<2000 {
            let p = try decode(try b.build(method: "POST", htu: "https://h/api/v1/x", iat: iat, nonce: "n",
                                           accessToken: nil).split(separator: ".")[1])
            XCTAssertTrue(seen.insert(p["jti"] as? String ?? "").inserted)
        }
    }

    func testHtuKeepsTheEncodedPathAndDropsQueryAndFragment() {
        XCTAssertEqual(DpopProofBuilder.htu(origin: "https://photos.example.org/", encodedPath: "/api/v1/uploads/901?x=1#f"),
                       "https://photos.example.org/api/v1/uploads/901")
        XCTAssertEqual(DpopProofBuilder.htu(origin: "https://h", encodedPath: "/api/v1/tags/a%2Fb"), "https://h/api/v1/tags/a%2Fb")
        XCTAssertThrowsError(try DpopProofBuilder(key: key).build(method: "GET", htu: "https://h/a?b", iat: 1, nonce: nil,
                                                                  accessToken: nil))
        let req = HTTPRequest(method: "GET", url: URL(string: "https://h/api/v1/people?q=%D0%9C&limit=5")!)
        XCTAssertEqual(req.encodedPath, "/api/v1/people")
    }

    func testJSONStringEscaping() {
        XCTAssertEqual(JSONText.string("a\"b\\c\n\u{1}"), #""a\"b\\c\n\u0001""#)
        XCTAssertEqual(JSONText.string("Дача"), "\"Дача\"")
    }
}

final class PairingPayloadTests: XCTestCase {
    // Follow-up 1: the §3.1 example contains 8 and 9; a valid base32 code is used here.
    let code = "M3T7Q2KXW7ZB4RFD2YHN6CPA5E"

    func testParsesTheProtocolPayloadForm() throws {
        let p = try PairingPayload.parse("gallery-pair:v1?server=https%3A%2F%2Fphotos.example.org&code=\(code)")
        XCTAssertEqual(p.server.value, "https://photos.example.org")
        XCTAssertEqual(p.code, code)
        XCTAssertEqual(p.server.apiURL("/devices/pair").absoluteString, "https://photos.example.org/api/v1/devices/pair")
    }

    func testManualCodeEntryIsNormalised() throws {
        XCTAssertEqual(try PairingPayload.normalizeCode("m3t7-q2kx w7zb-4rfd 2yhn-6cpa-5e"), code)
        XCTAssertThrowsError(try PairingPayload.normalizeCode(String(code.dropLast())))   // 25
        XCTAssertThrowsError(try PairingPayload.normalizeCode(String(code.dropLast()) + "_"))
        // The §3.1 example itself is not base32 (8, 9).
        XCTAssertThrowsError(try PairingPayload.normalizeCode("M3T7Q2KXW9ZB4RFD8YHN6CPA5E"))
    }

    func testOriginIsNormalised() throws {
        XCTAssertEqual(try ServerOrigin.parse("HTTPS://Photos.Example.ORG:443/").value, "https://photos.example.org")
        XCTAssertEqual(try ServerOrigin.parse("https://photos.example.org:8443").value, "https://photos.example.org:8443")
        XCTAssertEqual(try ServerOrigin.parse(" https://a.org ").value, "https://a.org")
    }

    func testRejectsOtherSchemesVersionsAndNonOriginServers() {
        let bad = [
            "otherapp-pair:v1?server=https%3A%2F%2Fa.org&code=\(code)",
            "gallery-pair:v2?server=https%3A%2F%2Fa.org&code=\(code)",
            "gallery-pair:v1?server=http%3A%2F%2Fa.org&code=\(code)",
            "gallery-pair:v1?server=https%3A%2F%2Fa.org%2Fphotos&code=\(code)",
            "gallery-pair:v1?server=https%3A%2F%2Fuser%40a.org&code=\(code)",
            "gallery-pair:v1?server=https%3A%2F%2Fa.org%3Fx%3D1&code=\(code)",
            "gallery-pair:v1?server=https%3A%2F%2Fa.org",
            "gallery-pair:v1?code=\(code)",
            "gallery-pair:v1?server=https%3A%2F%2Fa.org&server=https%3A%2F%2Fb.org&code=\(code)",
            "gallery-pair:v1",
            "https://a.org",
            "",
        ]
        for b in bad { XCTAssertThrowsError(try PairingPayload.parse(b), b) }
    }
}

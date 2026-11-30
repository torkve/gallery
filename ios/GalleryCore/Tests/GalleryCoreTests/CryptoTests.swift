import Crypto
import Foundation
import XCTest
@testable import GalleryCore

final class EncodingTests: XCTestCase {
    func testBase64URLRoundTripWithoutPadding() {
        for n in 0..<40 {
            let d = Data((0..<n).map { UInt8(truncatingIfNeeded: $0 * 37 + 11) })
            let s = Base64URL.encode(d)
            XCTAssertFalse(s.contains("="))
            XCTAssertFalse(s.contains("+"))
            XCTAssertFalse(s.contains("/"))
            XCTAssertEqual(Base64URL.decode(s), d)
        }
    }

    func testBase64URLRejectsPaddingAndForeignCharacters() {
        XCTAssertNil(Base64URL.decode("AA=="))
        XCTAssertNil(Base64URL.decode("A+B/"))
        XCTAssertNil(Base64URL.decode("A"))
        // Non-canonical trailing bits ("AB" decodes to 0x00 with set low bits).
        XCTAssertNil(Base64URL.decode("AB"))
        XCTAssertEqual(Base64URL.decode("AA"), Data([0]))
    }

    func testHex() {
        XCTAssertEqual(Hex.encode([0x00, 0xab, 0xff]), "00abff")
        XCTAssertTrue(Hex.isSHA256(String(repeating: "a", count: 64)))
        XCTAssertFalse(Hex.isSHA256(String(repeating: "A", count: 64)))
        XCTAssertFalse(Hex.isSHA256(String(repeating: "a", count: 63)))
        XCTAssertEqual(Hashing.sha256Hex(Data()), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
    }

    func testStreamingFileHash() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let data = Data((0..<(3 << 20) + 17).map { UInt8(truncatingIfNeeded: $0) })
        let f = dir.appendingPathComponent("x.bin")
        try data.write(to: f)
        let d = try Hashing.sha256(fileAt: f)
        XCTAssertEqual(d.size, Int64(data.count))
        XCTAssertEqual(d.sha256, Hashing.sha256Hex(data))
        XCTAssertThrowsError(try Hashing.sha256(fileAt: f, shouldContinue: { false }))
        // slices
        XCTAssertEqual(try FileSlicer.read(f, offset: 1000, length: 5000), data.subdata(in: 1000..<6000))
        let part = dir.appendingPathComponent("p.bin")
        try FileSlicer.copy(f, offset: 7, length: 2_000_000, to: part)
        XCTAssertEqual(try Data(contentsOf: part), data.subdata(in: 7..<2_000_007))
        XCTAssertThrowsError(try FileSlicer.read(f, offset: Int64(data.count) - 2, length: 10))
    }
}

final class ECDSASignatureTests: XCTestCase {
    private func der(_ r: [UInt8], _ s: [UInt8]) -> Data {
        let body = [0x02, UInt8(r.count)] + r + [0x02, UInt8(s.count)] + s
        return Data([0x30, UInt8(body.count)] + body)
    }

    func testDERSignaturesConvertToRawThatAnIndependentVerifierAccepts() throws {
        let key = SoftwareDeviceKey()
        let half = ECDSASignature.p256HalfOrder
        for i in 0..<300 {
            let msg = Data("message \(i)".utf8)
            let raw = try ECDSASignature.derToRaw(try key.signDER(msg))
            XCTAssertEqual(raw.count, 64)
            XCTAssertTrue(SoftwareDeviceKey.verifyRaw(jwk: key.publicJwk, message: msg, raw: raw), "signature \(i)")
            XCTAssertLessThanOrEqual(ECDSASignature.compare(Array(raw.suffix(32)), half), 0, "low-S")
        }
    }

    func testRawToDERRoundTripIsStrictDER() throws {
        let key = SoftwareDeviceKey()
        for i in 0..<100 {
            let d = try key.signDER(Data("m\(i)".utf8))
            let raw = try ECDSASignature.derToRaw(d, normalizeLowS: false)
            XCTAssertEqual(try ECDSASignature.rawToDer(raw), d)
        }
    }

    func testShortAndZeroPrefixedIntegersArePadded() throws {
        let r31 = (1...31).map { UInt8($0) }
        let s33 = [UInt8(0)] + [UInt8](repeating: 0x80, count: 32)
        let raw = [UInt8](try ECDSASignature.derToRaw(der(r31, s33), normalizeLowS: false))
        XCTAssertEqual(raw[0], 0)
        XCTAssertEqual(Array(raw[1..<32]), r31)
        XCTAssertEqual(Array(raw[32..<64]), [UInt8](repeating: 0x80, count: 32))
    }

    func testHighSIsReplacedByNMinusS() throws {
        let n = ECDSASignature.p256Order
        var ten = [UInt8](repeating: 0, count: 32); ten[31] = 10
        let sHigh = ECDSASignature.subtract(n, ten)
        let raw = [UInt8](try ECDSASignature.derToRaw(der([1], [0] + sHigh)))
        XCTAssertEqual(Array(raw[32..<64]), ten)
    }

    func testMalformedDERIsRejected() {
        let good = der([1], [2])
        let cases: [Data] = [
            Data(),
            Data([0x31]) + good.dropFirst(),               // not a SEQUENCE
            good + Data([0]),                               // trailing byte
            good.dropLast(),                                // truncated
            der([0x80], [2]),                               // negative integer
            der([0, 1], [2]),                               // non-minimal integer
            der([0], [2]),                                  // zero
            der([UInt8](repeating: 1, count: 33), [2]),     // wider than 32 bytes
        ]
        for (i, c) in cases.enumerated() {
            XCTAssertThrowsError(try ECDSASignature.derToRaw(Data(c)), "case \(i)")
        }
    }
}

final class JWKTests: XCTestCase {
    /// PROTOCOL.md §3.2 example key; RFC 9449 §6.1 gives the same key and its thumbprint.
    func testThumbprintOfTheProtocolExampleKey() {
        let jwk = EcPublicJwk(x: "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs", y: "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA")
        XCTAssertEqual(jwk.canonicalJSON,
                       #"{"crv":"P-256","kty":"EC","x":"l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs","y":"9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA"}"#)
        XCTAssertEqual(jwk.thumbprint, "0ZcOCORZNYy-DWpqq30jZyJGHTN0d2HglBV3uiguA4I")
        // The example point is on P-256.
        let x = Base64URL.decode(jwk.x)!, y = Base64URL.decode(jwk.y)!
        XCTAssertNoThrow(try P256.Signing.PublicKey(x963Representation: Data([4]) + x + y))
    }

    func testCoordinatesAreAlways32Bytes() throws {
        var found = false
        for _ in 0..<4000 where !found {
            let k = SoftwareDeviceKey()
            let x = Base64URL.decode(k.publicJwk.x)!
            XCTAssertEqual(x.count, 32)
            XCTAssertEqual(Base64URL.decode(k.publicJwk.y)!.count, 32)
            if x.first == 0 { found = true }
        }
        XCTAssertTrue(found, "a key with a leading-zero X coordinate was generated")
        XCTAssertThrowsError(try EcPublicJwk(x963: Data([4] + [UInt8](repeating: 1, count: 63))))
        XCTAssertThrowsError(try EcPublicJwk(x963: Data([2] + [UInt8](repeating: 1, count: 64))))
    }

    func testJWKEncodesExactlyTheFourMembers() throws {
        let k = SoftwareDeviceKey()
        let obj = try JSONSerialization.jsonObject(with: JSONEncoder().encode(k.publicJwk)) as? [String: Any]
        XCTAssertEqual(Set(obj.map { Array($0.keys) } ?? []), ["kty", "crv", "x", "y"])
    }
}

import Foundation

/// Conversion between the ASN.1 DER ECDSA signature that `SecKeyCreateSignature(...,
/// .ecdsaSignatureMessageX962SHA256, ...)` produces (`SEQUENCE { INTEGER r, INTEGER s }`)
/// and the fixed-width JWS form `R || S` that ES256 requires (PROTOCOL.md §2,
/// RFC 7518 §3.4).
public enum ECDSASignature {
    public static let p256ScalarBytes = 32

    /// Order n of the P-256 group, big-endian.
    public static let p256Order: [UInt8] = hexBytes(
        "FFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551")
    static let p256HalfOrder: [UInt8] = shiftRight1(p256Order)

    public enum Error: Swift.Error, Equatable, CustomStringConvertible {
        case malformed(String)
        public var description: String {
            switch self { case .malformed(let why): return "invalid DER signature: \(why)" }
        }
    }

    /// DER → `R || S`, each half left-padded to 32 bytes. Rejects anything that is not a
    /// strict DER encoding of two positive integers that fit 32 bytes. With
    /// `normalizeLowS`, S is replaced by n − S when it lies in the upper half of the
    /// group order (both are valid; low-S is what strict verifiers accept).
    public static func derToRaw(_ der: Data, normalizeLowS: Bool = true) throws -> Data {
        let bytes = [UInt8](der)
        var pos = 0

        func byte(_ i: Int) throws -> UInt8 {
            guard i < bytes.count else { throw Error.malformed("truncated") }
            return bytes[i]
        }
        func readLength() throws -> Int {
            let first = try byte(pos); pos += 1
            if first < 0x80 { return Int(first) }
            guard first == 0x81 else { throw Error.malformed("unsupported length form") }
            let len = try byte(pos); pos += 1
            guard len >= 0x80 else { throw Error.malformed("non-minimal length") }
            return Int(len)
        }
        func readInteger() throws -> [UInt8] {
            guard try byte(pos) == 0x02 else { throw Error.malformed("expected INTEGER") }
            pos += 1
            let len = try readLength()
            guard len > 0, pos + len <= bytes.count else { throw Error.malformed("bad INTEGER length") }
            let value = Array(bytes[pos..<(pos + len)])
            pos += len
            if value[0] & 0x80 != 0 { throw Error.malformed("negative INTEGER") }
            if len > 1 && value[0] == 0 && value[1] & 0x80 == 0 { throw Error.malformed("non-minimal INTEGER") }
            var mag = value
            while mag.count > 1 && mag[0] == 0 { mag.removeFirst() }
            if mag == [0] { throw Error.malformed("zero INTEGER") }
            guard mag.count <= p256ScalarBytes else { throw Error.malformed("INTEGER wider than 32 bytes") }
            return [UInt8](repeating: 0, count: p256ScalarBytes - mag.count) + mag
        }

        guard try byte(pos) == 0x30 else { throw Error.malformed("expected SEQUENCE") }
        pos += 1
        let seqLen = try readLength()
        guard pos + seqLen == bytes.count else { throw Error.malformed("SEQUENCE length mismatch") }
        let r = try readInteger()
        var s = try readInteger()
        guard pos == bytes.count else { throw Error.malformed("trailing bytes") }
        if normalizeLowS && compare(s, p256HalfOrder) > 0 {
            s = subtract(p256Order, s)
        }
        return Data(r + s)
    }

    /// `R || S` → strict DER (used by tests and to verify with DER-only APIs).
    public static func rawToDer(_ raw: Data) throws -> Data {
        guard !raw.isEmpty, raw.count % 2 == 0 else { throw Error.malformed("raw signature must have even length") }
        let half = raw.count / 2
        let r = encodeInteger(Array(raw.prefix(half)))
        let s = encodeInteger(Array(raw.suffix(half)))
        let body = r + s
        return Data([0x30] + (try encodeLength(body.count)) + body)
    }

    // MARK: - fixed-width big-endian arithmetic

    static func compare(_ a: [UInt8], _ b: [UInt8]) -> Int {
        precondition(a.count == b.count)
        for i in 0..<a.count where a[i] != b[i] { return a[i] < b[i] ? -1 : 1 }
        return 0
    }

    /// a − b for a ≥ b, same width.
    static func subtract(_ a: [UInt8], _ b: [UInt8]) -> [UInt8] {
        precondition(a.count == b.count)
        var out = [UInt8](repeating: 0, count: a.count)
        var borrow = 0
        for i in stride(from: a.count - 1, through: 0, by: -1) {
            var d = Int(a[i]) - Int(b[i]) - borrow
            borrow = d < 0 ? 1 : 0
            if d < 0 { d += 256 }
            out[i] = UInt8(d)
        }
        return out
    }

    static func shiftRight1(_ a: [UInt8]) -> [UInt8] {
        var out = [UInt8](repeating: 0, count: a.count)
        var carry: UInt8 = 0
        for i in 0..<a.count {
            out[i] = (a[i] >> 1) | (carry << 7)
            carry = a[i] & 1
        }
        return out
    }

    private static func encodeInteger(_ fixed: [UInt8]) -> [UInt8] {
        var mag = fixed
        while mag.count > 1 && mag[0] == 0 { mag.removeFirst() }
        if mag[0] & 0x80 != 0 { mag.insert(0, at: 0) }
        return [0x02, UInt8(mag.count)] + mag
    }

    private static func encodeLength(_ len: Int) throws -> [UInt8] {
        if len < 0x80 { return [UInt8(len)] }
        if len <= 0xff { return [0x81, UInt8(len)] }
        throw Error.malformed("length too large")
    }

    static func hexBytes(_ hex: String) -> [UInt8] {
        var out = [UInt8]()
        var it = hex.makeIterator()
        while let hi = it.next(), let lo = it.next() {
            out.append(UInt8(String([hi, lo]), radix: 16) ?? 0)
        }
        return out
    }
}

import Crypto
import Foundation

public struct FileDigest: Equatable, Sendable {
    public let sha256: String
    public let size: Int64
}

public enum Hashing {
    public static func sha256Hex(_ data: Data) -> String { Hex.encode(SHA256.hash(data: data)) }

    public struct Cancelled: Error {}

    /// Streams `url` through SHA-256 in 1 MiB blocks. `shouldContinue` is polled per block.
    public static func sha256(fileAt url: URL, shouldContinue: () -> Bool = { true }) throws -> FileDigest {
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        var hasher = SHA256()
        var size: Int64 = 0
        while true {
            if !shouldContinue() { throw Cancelled() }
            let block = try handle.read(upToCount: 1 << 20) ?? Data()
            if block.isEmpty { break }
            hasher.update(data: block)
            size += Int64(block.count)
        }
        return FileDigest(sha256: Hex.encode(hasher.finalize()), size: size)
    }
}

/// Reads byte ranges of a staged file (PATCH chunks, background-upload remainder files).
public enum FileSlicer {
    public struct ShortFile: Error, CustomStringConvertible {
        public let expected: Int64
        public let available: Int64
        public var description: String { "file is shorter than when it was hashed (\(available) < \(expected))" }
    }

    public struct BadRange: Error {}

    public static func read(_ url: URL, offset: Int64, length: Int) throws -> Data {
        guard offset >= 0, length >= 0 else { throw BadRange() }
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        try handle.seek(toOffset: UInt64(offset))
        var out = Data()
        out.reserveCapacity(length)
        while out.count < length {
            let part = try handle.read(upToCount: min(1 << 20, length - out.count)) ?? Data()
            if part.isEmpty { throw ShortFile(expected: offset + Int64(length), available: offset + Int64(out.count)) }
            out.append(part)
        }
        return out
    }

    /// Copies `[offset, offset+length)` of `source` into a new file at `destination`.
    public static func copy(_ source: URL, offset: Int64, length: Int64, to destination: URL) throws {
        guard offset >= 0, length >= 0 else { throw BadRange() }
        let fm = FileManager.default
        if fm.fileExists(atPath: destination.path) { try fm.removeItem(at: destination) }
        guard fm.createFile(atPath: destination.path, contents: nil) else {
            throw CocoaError(.fileWriteUnknown)
        }
        let input = try FileHandle(forReadingFrom: source)
        defer { try? input.close() }
        let output = try FileHandle(forWritingTo: destination)
        defer { try? output.close() }
        try input.seek(toOffset: UInt64(offset))
        var left = length
        while left > 0 {
            let part = try input.read(upToCount: Int(min(Int64(1 << 20), left))) ?? Data()
            if part.isEmpty { throw ShortFile(expected: offset + length, available: offset + length - left) }
            try output.write(contentsOf: part)
            left -= Int64(part.count)
        }
        try output.synchronize()
    }
}

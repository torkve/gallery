// EXPERIMENTAL. The Photos library database is an undocumented Core Data store whose table
// and column names change between macOS releases. Everything here discovers columns at run
// time and refuses to guess when a needed column is missing. It only ever opens a private
// copy, read-only; the user's library is never opened.
import CSQLite3
import Foundation

public struct ExportError: Error, CustomStringConvertible {
    public let description: String
    public init(_ d: String) { description = d }
}

public struct ExportedFace: Codable, Equatable {
    /// `ZASSET.ZUUID` — the asset's local identifier prefix on this Mac (`<uuid>/L0/001`).
    public var assetUUID: String
    /// `ZASSET.ZCLOUDASSETGUID`, when the library syncs with iCloud Photos.
    public var cloudGUID: String?
    public var originalFilename: String?
    /// Normalised face centre and size as stored by Photos (coordinate origin unverified).
    public var centerX: Double?
    public var centerY: Double?
    public var size: Double?

    enum CodingKeys: String, CodingKey {
        case assetUUID = "asset_uuid", cloudGUID = "cloud_guid", originalFilename = "original_filename"
        case centerX = "center_x", centerY = "center_y", size
    }
}

public struct ExportedPerson: Codable, Equatable {
    public var uuid: String
    public var name: String
    public var faces: [ExportedFace]
}

public struct ExportDocument: Codable, Equatable {
    public var format = "gallery-apple-people/v0-experimental"
    public var schema: [String: [String]]
    public var persons: [ExportedPerson]
}

/// Copies `Photos.sqlite` (and its WAL/SHM) to a temporary directory and reads the copy.
public enum PhotosLibraryCopy {
    /// `input`: a `.photoslibrary` bundle or a `Photos.sqlite` file.
    public static func makeCopy(of input: URL) throws -> URL {
        var db = input
        if input.pathExtension == "photoslibrary" {
            db = input.appendingPathComponent("database/Photos.sqlite")
        }
        let fm = FileManager.default
        guard fm.fileExists(atPath: db.path) else { throw ExportError("no Photos.sqlite at \(db.path)") }
        let dir = fm.temporaryDirectory.appendingPathComponent("apple-people-\(UUID().uuidString)")
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        let copy = dir.appendingPathComponent("Photos.sqlite")
        try fm.copyItem(at: db, to: copy)
        for suffix in ["-wal", "-shm"] {
            let side = URL(fileURLWithPath: db.path + suffix)
            if fm.fileExists(atPath: side.path) { try fm.copyItem(at: side, to: URL(fileURLWithPath: copy.path + suffix)) }
        }
        return copy
    }
}

public final class PhotosDatabase {
    private var db: OpaquePointer?

    /// Opens a COPY. `SQLITE_OPEN_READONLY`; the WAL copied alongside is read by SQLite.
    public init(copyAt url: URL) throws {
        let rc = sqlite3_open_v2(url.path, &db, SQLITE_OPEN_READONLY, nil)
        guard rc == SQLITE_OK else {
            let msg = db.map { String(cString: sqlite3_errmsg($0)) } ?? "open failed"
            sqlite3_close(db)
            db = nil
            throw ExportError("cannot open \(url.path): \(msg)")
        }
        _ = try? rows("PRAGMA query_only = 1")
    }

    deinit { sqlite3_close(db) }

    func columns(_ table: String) throws -> [String] {
        guard table.allSatisfy({ $0.isLetter || $0.isNumber || $0 == "_" }) else { throw ExportError("bad table name") }
        return try rows("PRAGMA table_info(\(table))").compactMap { $0.count > 1 ? $0[1] : nil }
    }

    func rows(_ sql: String) throws -> [[String?]] {
        var stmt: OpaquePointer?
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK, let stmt else {
            throw ExportError("query failed: \(db.map { String(cString: sqlite3_errmsg($0)) } ?? "") — \(sql)")
        }
        defer { sqlite3_finalize(stmt) }
        var out: [[String?]] = []
        while true {
            let rc = sqlite3_step(stmt)
            if rc == SQLITE_DONE { break }
            guard rc == SQLITE_ROW else { throw ExportError("step failed: \(rc)") }
            var row: [String?] = []
            for i in 0..<sqlite3_column_count(stmt) {
                if sqlite3_column_type(stmt, i) == SQLITE_NULL {
                    row.append(nil)
                } else if let t = sqlite3_column_text(stmt, i) {
                    row.append(String(cString: t))
                } else {
                    row.append(nil)
                }
            }
            out.append(row)
        }
        return out
    }
}

/// Builds the export from the discovered schema. Known variants: the face → person column is
/// `ZPERSONFORFACE` (newer) or `ZPERSON` (older); face → asset is `ZASSETFORFACE` or `ZASSET`;
/// assets live in `ZASSET` (newer) or `ZGENERICASSET` (older).
public enum PeopleExporter {
    public static func export(_ db: PhotosDatabase) throws -> ExportDocument {
        func pick(_ cols: [String], _ options: [String], _ what: String, required: Bool = true) throws -> String? {
            if let c = options.first(where: cols.contains) { return c }
            if required { throw ExportError("cannot find \(what) (tried \(options.joined(separator: ", ")))") }
            return nil
        }
        let personCols = try db.columns("ZPERSON")
        let faceCols = try db.columns("ZDETECTEDFACE")
        guard !personCols.isEmpty, !faceCols.isEmpty else { throw ExportError("ZPERSON / ZDETECTEDFACE not found") }
        let assetTable = try db.columns("ZASSET").isEmpty ? "ZGENERICASSET" : "ZASSET"
        let assetCols = try db.columns(assetTable)
        guard !assetCols.isEmpty else { throw ExportError("no asset table") }
        let attrCols = try db.columns("ZADDITIONALASSETATTRIBUTES")

        let pUUID = try pick(personCols, ["ZPERSONUUID"], "person uuid")!
        let pName = try pick(personCols, ["ZFULLNAME", "ZDISPLAYNAME"], "person name")!
        let fPerson = try pick(faceCols, ["ZPERSONFORFACE", "ZPERSON"], "face → person")!
        let fAsset = try pick(faceCols, ["ZASSETFORFACE", "ZASSET"], "face → asset")!
        let fX = try pick(faceCols, ["ZCENTERX"], "face centre x", required: false)
        let fY = try pick(faceCols, ["ZCENTERY"], "face centre y", required: false)
        let fSize = try pick(faceCols, ["ZSIZE"], "face size", required: false)
        let aUUID = try pick(assetCols, ["ZUUID"], "asset uuid")!
        let aCloud = try pick(assetCols, ["ZCLOUDASSETGUID"], "cloud guid", required: false)
        let aTrashed = try pick(assetCols, ["ZTRASHEDSTATE"], "trashed state", required: false)
        let attrAsset = try pick(attrCols, ["ZASSET"], "attributes → asset", required: false)
        let attrName = try pick(attrCols, ["ZORIGINALFILENAME"], "original filename", required: false)

        func col(_ table: String, _ c: String?) -> String { c.map { "\(table).\($0)" } ?? "NULL" }
        var sql = """
            SELECT p.\(pUUID), p.\(pName), a.\(aUUID), \(col("a", aCloud)), \(attrName != nil && attrAsset != nil ? "x.\(attrName!)" : "NULL"),
                   \(col("f", fX)), \(col("f", fY)), \(col("f", fSize))
            FROM ZDETECTEDFACE f
            JOIN ZPERSON p ON p.Z_PK = f.\(fPerson)
            JOIN \(assetTable) a ON a.Z_PK = f.\(fAsset)
            """
        if let attrAsset, attrName != nil { sql += "\nLEFT JOIN ZADDITIONALASSETATTRIBUTES x ON x.\(attrAsset) = a.Z_PK" }
        sql += "\nWHERE p.\(pName) IS NOT NULL AND p.\(pName) != ''"
        if let aTrashed { sql += " AND COALESCE(a.\(aTrashed), 0) = 0" }
        sql += "\nORDER BY p.\(pName), a.\(aUUID)"

        var persons: [String: ExportedPerson] = [:]
        var order: [String] = []
        for r in try db.rows(sql) {
            guard r.count == 8, let uuid = r[0], let name = r[1], let asset = r[2] else { continue }
            if persons[uuid] == nil {
                persons[uuid] = ExportedPerson(uuid: uuid, name: name, faces: [])
                order.append(uuid)
            }
            persons[uuid]?.faces.append(ExportedFace(assetUUID: asset, cloudGUID: r[3], originalFilename: r[4],
                                                     centerX: r[5].flatMap(Double.init), centerY: r[6].flatMap(Double.init),
                                                     size: r[7].flatMap(Double.init)))
        }
        let schema = ["ZPERSON": [pUUID, pName], "ZDETECTEDFACE": [fPerson, fAsset] + [fX, fY, fSize].compactMap { $0 },
                      assetTable: [aUUID] + [aCloud, aTrashed].compactMap { $0 }]
        return ExportDocument(schema: schema, persons: order.compactMap { persons[$0] })
    }
}

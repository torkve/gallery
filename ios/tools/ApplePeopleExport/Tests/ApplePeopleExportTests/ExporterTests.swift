import CSQLite3
import Foundation
import XCTest
@testable import ApplePeopleExportCore

/// Synthetic databases with the two known column layouts (no real Photos library is used).
final class ExporterTests: XCTestCase {
    private func makeDB(newSchema: Bool) throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ape-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let url = dir.appendingPathComponent("Photos.sqlite")
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(url.path, &db), SQLITE_OK)
        defer { sqlite3_close(db) }
        let faceP = newSchema ? "ZPERSONFORFACE" : "ZPERSON"
        let faceA = newSchema ? "ZASSETFORFACE" : "ZASSET"
        let asset = newSchema ? "ZASSET" : "ZGENERICASSET"
        let sql = """
        CREATE TABLE ZPERSON (Z_PK INTEGER PRIMARY KEY, ZPERSONUUID TEXT, ZFULLNAME TEXT, ZDISPLAYNAME TEXT);
        CREATE TABLE ZDETECTEDFACE (Z_PK INTEGER PRIMARY KEY, \(faceP) INTEGER, \(faceA) INTEGER, ZCENTERX REAL, ZCENTERY REAL, ZSIZE REAL);
        CREATE TABLE \(asset) (Z_PK INTEGER PRIMARY KEY, ZUUID TEXT, ZCLOUDASSETGUID TEXT, ZTRASHEDSTATE INTEGER);
        CREATE TABLE ZADDITIONALASSETATTRIBUTES (Z_PK INTEGER PRIMARY KEY, ZASSET INTEGER, ZORIGINALFILENAME TEXT);
        INSERT INTO ZPERSON VALUES (1, 'P-1', 'Мария Иванова', 'Маша'), (2, 'P-2', NULL, NULL), (3, 'P-3', 'Ivan', 'Ivan');
        INSERT INTO \(asset) VALUES (10, 'A-10', 'G-10', 0), (11, 'A-11', NULL, 0), (12, 'A-12', 'G-12', 1);
        INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (1, 10, 'IMG_0010.HEIC'), (2, 11, 'IMG_0011.JPG');
        INSERT INTO ZDETECTEDFACE VALUES (100, 1, 10, 0.5, 0.4, 0.1), (101, 1, 11, 0.2, 0.3, 0.05),
                                         (102, 2, 10, 0.7, 0.7, 0.1), (103, 3, 12, 0.1, 0.1, 0.1),
                                         (104, 3, 11, 0.9, 0.9, 0.2);
        """
        XCTAssertEqual(sqlite3_exec(db, sql, nil, nil, nil), SQLITE_OK)
        return url
    }

    func testBothSchemaVariantsExportNamedPeopleOnCopies() throws {
        for newSchema in [true, false] {
            let original = try makeDB(newSchema: newSchema)
            let before = try Data(contentsOf: original)
            let copy = try PhotosLibraryCopy.makeCopy(of: original)
            XCTAssertNotEqual(copy.path, original.path)
            let doc = try PeopleExporter.export(PhotosDatabase(copyAt: copy))
            XCTAssertEqual(doc.persons.map(\.name), ["Ivan", "Мария Иванова"]) // unnamed person skipped
            let maria = try XCTUnwrap(doc.persons.first { $0.uuid == "P-1" })
            XCTAssertEqual(maria.faces.map(\.assetUUID), ["A-10", "A-11"])
            XCTAssertEqual(maria.faces.first?.cloudGUID, "G-10")
            XCTAssertEqual(maria.faces.first?.originalFilename, "IMG_0010.HEIC")
            XCTAssertEqual(maria.faces.first?.centerX, 0.5)
            // Trashed assets are left out.
            XCTAssertEqual(doc.persons.first { $0.uuid == "P-3" }?.faces.map(\.assetUUID), ["A-11"])
            XCTAssertEqual(try Data(contentsOf: original), before, "the original is never written")
        }
    }

    func testMissingTablesAreReportedNotGuessed() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ape-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let url = dir.appendingPathComponent("Photos.sqlite")
        var db: OpaquePointer?
        XCTAssertEqual(sqlite3_open(url.path, &db), SQLITE_OK)
        XCTAssertEqual(sqlite3_exec(db, "CREATE TABLE ZPERSON (Z_PK INTEGER PRIMARY KEY, ZPERSONUUID TEXT);", nil, nil, nil), SQLITE_OK)
        sqlite3_close(db)
        XCTAssertThrowsError(try PeopleExporter.export(PhotosDatabase(copyAt: url)))
    }
}

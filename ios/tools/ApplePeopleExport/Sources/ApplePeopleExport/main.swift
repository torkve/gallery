// EXPERIMENTAL command-line tool: see ../../README.md.
import ApplePeopleExportCore
import Foundation

let args = CommandLine.arguments.dropFirst()
guard let input = args.first else {
    FileHandle.standardError.write(Data("""
        usage: apple-people-export <Photos Library.photoslibrary | Photos.sqlite> [output.json]
        EXPERIMENTAL: reads a private COPY of the undocumented Photos database, read-only.

        """.utf8))
    exit(2)
}
let output = args.dropFirst().first

do {
    let copy = try PhotosLibraryCopy.makeCopy(of: URL(fileURLWithPath: input))
    defer { try? FileManager.default.removeItem(at: copy.deletingLastPathComponent()) }
    let db = try PhotosDatabase(copyAt: copy)
    let doc = try PeopleExporter.export(db)
    let enc = JSONEncoder()
    enc.outputFormatting = [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
    let data = try enc.encode(doc)
    if let output {
        try data.write(to: URL(fileURLWithPath: output))
    } else {
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data("\n".utf8))
    }
    FileHandle.standardError.write(Data("exported \(doc.persons.count) people, \(doc.persons.reduce(0) { $0 + $1.faces.count }) faces\n".utf8))
} catch {
    FileHandle.standardError.write(Data("error: \(error)\n".utf8))
    exit(1)
}

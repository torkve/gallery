// swift-tools-version:5.9
// EXPERIMENTAL, UNVERIFIED against a real macOS Photos library.
// Reads person names and face regions from a COPY of a macOS Photos library database
// (undocumented Core Data schema) and writes them as JSON for the server-side
// `gallery apple-people import` (DESIGN.md §11.3 "Mac importer"). Kept separate from the
// app on purpose: nothing here ships in the iOS app.
import PackageDescription

let package = Package(
    name: "ApplePeopleExport",
    platforms: [.macOS(.v13)],
    products: [.executable(name: "apple-people-export", targets: ["ApplePeopleExport"])],
    targets: [
        .systemLibrary(name: "CSQLite3", path: "Sources/CSQLite3", providers: [.apt(["libsqlite3-dev"])]),
        .target(name: "ApplePeopleExportCore", dependencies: ["CSQLite3"]),
        .executableTarget(name: "ApplePeopleExport", dependencies: ["ApplePeopleExportCore"]),
        .testTarget(name: "ApplePeopleExportTests", dependencies: ["ApplePeopleExportCore"]),
    ]
)

// swift-tools-version:5.9
// GalleryCore: the platform-independent part of the iOS client (PROTOCOL.md client side).
// Builds and tests on Linux (Foundation + FoundationNetworking + swift-crypto + system
// SQLite) and on Apple platforms, where the app links it as a local package.
import PackageDescription

let package = Package(
    name: "GalleryCore",
    platforms: [.iOS(.v16), .macOS(.v13)],
    products: [
        .library(name: "GalleryCore", targets: ["GalleryCore"]),
    ],
    dependencies: [
        .package(url: "https://github.com/apple/swift-crypto.git", "3.0.0"..<"6.0.0"),
    ],
    targets: [
        // libsqlite3 ships with the iOS/macOS SDKs and is `libsqlite3-dev` on Linux.
        .systemLibrary(name: "CSQLite", path: "Sources/CSQLite",
                       providers: [.apt(["libsqlite3-dev"])]),
        .target(
            name: "GalleryCore",
            dependencies: [
                .product(name: "Crypto", package: "swift-crypto"),
                "CSQLite",
            ]
        ),
        .testTarget(name: "GalleryCoreTests", dependencies: ["GalleryCore"]),
    ]
)

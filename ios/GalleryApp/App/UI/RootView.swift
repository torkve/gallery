// UNVERIFIED (needs Xcode): SwiftUI views.
import GalleryCore
import Photos
import SwiftUI

struct RootView: View {
    @EnvironmentObject private var controller: BackupController

    var body: some View {
        Group {
            if controller.pairing == nil {
                NavigationStack { PairingView() }
            } else {
                TabView {
                    NavigationStack { StatusView() }
                        .tabItem { Label("tab.status", systemImage: "arrow.up.circle") }
                    NavigationStack { SourcesView() }
                        .tabItem { Label("tab.sources", systemImage: "photo.on.rectangle") }
                    NavigationStack { PeopleView() }
                        .tabItem { Label("tab.people", systemImage: "person.2") }
                    NavigationStack { SettingsView() }
                        .tabItem { Label("tab.settings", systemImage: "gear") }
                }
            }
        }
        .alert("revoked.title", isPresented: Binding(get: { controller.revokedNotice && controller.pairing == nil },
                                                    set: { if !$0 { controller.dismissRevokedNotice() } })) {
            Button("common.ok", role: .cancel) {}
        } message: {
            Text("revoked.message")
        }
    }
}

/// User albums for source selection and album → person links.
enum AlbumCatalog {
    static func userAlbums() -> [AlbumRef] {
        var out: [AlbumRef] = []
        let cols = PHAssetCollection.fetchAssetCollections(with: .album, subtype: .albumRegular, options: nil)
        cols.enumerateObjects { c, _, _ in out.append(AlbumRef(id: c.localIdentifier, title: c.localizedTitle ?? "")) }
        return out.sorted { $0.title.localizedStandardCompare($1.title) == .orderedAscending }
    }
}

/// Localised text for the stable reason keys produced by TransferPolicy / the controller.
func reasonText(_ key: String) -> LocalizedStringKey { LocalizedStringKey("reason.\(key)") }

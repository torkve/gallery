// UNVERIFIED (needs Xcode): source selection.
import GalleryCore
import SwiftUI

struct SourcesView: View {
    @EnvironmentObject private var controller: BackupController
    @State private var albums: [AlbumRef] = []

    private var rules: SyncRules { controller.services?.coordinator.rules ?? SyncRules() }

    var body: some View {
        Form {
            Section {
                Picker("sources.scope", selection: scopeBinding) {
                    Text("sources.allPhotos").tag(true)
                    Text("sources.selectedAlbums").tag(false)
                }
                .pickerStyle(.segmented)
            } footer: {
                Text("sources.scopeFooter")
            }
            if case .albums(let selected) = controller.settings.albumSelection {
                Section("sources.albums") {
                    if albums.isEmpty { Text("sources.noAlbums").foregroundStyle(.secondary) }
                    ForEach(albums, id: \.id) { a in
                        Toggle(a.title, isOn: Binding(
                            get: { selected.contains(a.id) },
                            set: { on in
                                var s = controller.settings
                                var ids = Set(selected)
                                if on { ids.insert(a.id) } else { ids.remove(a.id) }
                                s.albumSelection = .albums(Array(ids).sorted())
                                controller.apply(s)
                            }))
                    }
                }
            }
            Section {
                Toggle("sources.videos", isOn: binding(\.includeVideos))
                Toggle("sources.screenshots", isOn: binding(\.includeScreenshots))
                    .disabled(rules.screenshots == .exclude)
                Toggle("sources.hidden", isOn: binding(\.includeHidden))
                    .disabled(!rules.uploadHidden)
            } header: {
                Text("sources.kinds")
            } footer: {
                VStack(alignment: .leading, spacing: 4) {
                    if rules.screenshots == .exclude { Text("sources.screenshotsExcludedByServer") }
                    if rules.screenshots == .tag { Text("sources.screenshotsTagged") }
                    Text(rules.uploadHidden ? "sources.hiddenAllowed" : "sources.hiddenNotUploaded")
                }
            }
            Section("sources.serverRules") {
                LabeledContent("sources.albumTag", value: "\(rules.albumTagRoot)/…")
                LabeledContent("sources.favourite",
                               value: NSLocalizedString(rules.favorite == .rating5 ? "rules.rating5" : "rules.flagged", comment: ""))
                LabeledContent("sources.deletions",
                               value: NSLocalizedString(rules.propagateDeletions ? "rules.deletionsTrash" : "rules.deletionsIgnored",
                                                        comment: ""))
            }
        }
        .navigationTitle("sources.title")
        .onAppear { albums = AlbumCatalog.userAlbums() }
    }

    private var scopeBinding: Binding<Bool> {
        Binding(get: {
            if case .allPhotos = controller.settings.albumSelection { return true }
            return false
        }, set: { all in
            var s = controller.settings
            s.albumSelection = all ? .allPhotos : .albums([])
            controller.apply(s)
        })
    }

    private func binding(_ kp: WritableKeyPath<BackupSettings, Bool>) -> Binding<Bool> {
        Binding(get: { controller.settings[keyPath: kp] }, set: { v in
            var s = controller.settings
            s[keyPath: kp] = v
            controller.apply(s)
        })
    }
}

// UNVERIFIED (needs Xcode): people linking UI (DESIGN.md §11.3 "People").
import GalleryCore
import SwiftUI

struct PeopleView: View {
    @StateObject private var model = PeopleModel()

    var body: some View {
        List {
            Section {
                // Stated plainly: there is no public API for the Photos People data on iOS.
                Text("people.noApple").font(.footnote)
            }
            if model.needsPeopleScope {
                Section { Text("people.needsPeopleScope").font(.footnote).foregroundStyle(.orange) }
            } else {
                Section {
                    Toggle("people.contactsConsent", isOn: Binding(
                        get: { model.contactsConsent },
                        set: { on in Task { await model.setConsent(on) } }))
                } footer: {
                    Text("people.contactsConsentFooter")
                }
                if model.serverMatchingSupported == false {
                    Section { Text("people.serverMatchingMissing").font(.footnote).foregroundStyle(.secondary) }
                }
                if !model.proposals.isEmpty {
                    Section("people.proposals") {
                        ForEach(model.proposals) { p in
                            ProposalRow(model: model, proposal: p)
                        }
                    }
                }
                Section("people.people") {
                    if model.loading { ProgressView() }
                    ForEach(model.people) { person in
                        NavigationLink {
                            PersonLinkView(model: model, person: person)
                        } label: {
                            HStack {
                                Text(person.name)
                                Spacer()
                                ForEach(Array(Set((model.links[person.id] ?? []).map(\.source))), id: \.self) { src in
                                    Image(systemName: src == .contact ? "person.crop.circle" : src == .album ? "rectangle.stack" : "applelogo")
                                        .foregroundStyle(.secondary)
                                }
                            }
                        }
                    }
                }
            }
            if let e = model.error {
                Section { Text(e).font(.footnote).foregroundStyle(.red) }
            }
        }
        .navigationTitle("people.title")
        .task { await model.load() }
        .refreshable { await model.load() }
    }
}

private struct ProposalRow: View {
    @ObservedObject var model: PeopleModel
    let proposal: LinkProposal

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("\(model.person(proposal.personId)?.name ?? "?") ↔ \(model.contact(proposal.contactId)?.displayName ?? "?")")
            Text(proposal.origin == .server ? "people.proposalServer" : "people.proposalName")
                .font(.caption).foregroundStyle(.secondary)
            HStack {
                Button("people.confirm") {
                    if let c = model.contact(proposal.contactId) {
                        Task { await model.linkContact(personId: proposal.personId, contact: c) }
                    }
                }
                .buttonStyle(.borderedProminent)
                Button("people.dismiss") { model.dismiss(proposal) }
                    .buttonStyle(.bordered)
            }
        }
    }
}

private struct PersonLinkView: View {
    @ObservedObject var model: PeopleModel
    let person: PersonSummary
    @State private var albums: [AlbumRef] = []
    @State private var contactQuery = ""

    var body: some View {
        List {
            Section("people.links") {
                let links = model.links[person.id] ?? []
                if links.isEmpty { Text("people.noLinks").foregroundStyle(.secondary) }
                ForEach(links, id: \.self) { l in
                    LabeledContent(LocalizedStringKey("people.source.\(l.source.rawValue)"), value: l.label ?? l.externalId)
                        .swipeActions {
                            if l.source != .apple && l.deviceId == model.deviceId {
                                Button("people.unlink", role: .destructive) {
                                    Task { await model.unlink(personId: person.id, link: l) }
                                }
                            }
                        }
                }
            }
            if model.contactsConsent {
                Section("people.linkContact") {
                    TextField("people.searchContacts", text: $contactQuery)
                    ForEach(model.contacts.filter { contactQuery.isEmpty || $0.displayName.localizedCaseInsensitiveContains(contactQuery) }
                        .prefix(50)) { c in
                        Button(c.displayName) { Task { await model.linkContact(personId: person.id, contact: c) } }
                    }
                }
            }
            Section {
                ForEach(albums, id: \.id) { a in
                    Button(a.title) { Task { await model.linkAlbum(a, personId: person.id) } }
                }
            } header: {
                Text("people.linkAlbum")
            } footer: {
                Text("people.linkAlbumFooter")
            }
        }
        .navigationTitle(person.name)
        .onAppear { albums = AlbumCatalog.userAlbums() }
    }
}

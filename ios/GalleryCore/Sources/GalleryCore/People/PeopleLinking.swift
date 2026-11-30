import Foundation

/// A phone contact as the People screen needs it (filled from `CNContact` by the app).
public struct ContactCandidate: Equatable, Hashable, Identifiable, Sendable {
    /// `CNContact.identifier` (device-local).
    public var id: String
    public var givenName: String
    public var familyName: String
    public var nickname: String
    public var hasThumbnail: Bool

    public init(id: String, givenName: String, familyName: String, nickname: String = "", hasThumbnail: Bool) {
        self.id = id; self.givenName = givenName; self.familyName = familyName; self.nickname = nickname
        self.hasThumbnail = hasThumbnail
    }

    public var displayName: String {
        let full = [givenName, familyName].filter { !$0.isEmpty }.joined(separator: " ")
        return full.isEmpty ? nickname : full
    }
}

/// A proposed person ↔ contact match for the user to confirm or dismiss.
public struct LinkProposal: Equatable, Hashable, Identifiable, Sendable {
    public enum Origin: String, Sendable { case server, nameMatch }
    public var personId: Int64
    public var contactId: String
    public var score: Double
    public var origin: Origin
    public var id: String { "\(personId)/\(contactId)" }
}

/// The person-link model of DESIGN.md §11.3 "People". Apple exposes no public API for the
/// Photos People data on iOS, so links are made through contacts (with explicit consent)
/// and albums ("this album is person X"); `person_links` on the server keeps them.
public enum PeopleLinking {
    public static func contactLink(_ c: ContactCandidate, deviceId: Int64?) -> PersonLink {
        PersonLink(source: .contact, externalId: c.id, deviceId: deviceId, label: c.displayName)
    }

    /// `label` carries the album title: the server mirrors albums as tags
    /// `<album_tag_root>/<title>` (client_meta sends names, not album ids).
    public static func albumLink(_ album: AlbumRef, deviceId: Int64?) -> PersonLink {
        PersonLink(source: .album, externalId: album.id, deviceId: deviceId, label: album.title)
    }

    /// Case-, diacritic- and whitespace-insensitive form of a name (`ё` = `е`).
    public static func normalize(_ s: String) -> String {
        let folded = s.folding(options: [.caseInsensitive, .diacriticInsensitive, .widthInsensitive],
                               locale: Locale(identifier: "en_US_POSIX"))
            .replacingOccurrences(of: "ё", with: "е")
        return folded.split(whereSeparator: { $0.isWhitespace || $0 == "-" || $0 == "." }).joined(separator: " ")
    }

    /// Proposals for people and contacts that are not linked yet. Server proposals (from
    /// reference faces) come first; name matches fill in for people the server has none for.
    public static func proposals(people: [PersonSummary], contacts: [ContactCandidate],
                                 existingLinks: [Int64: [PersonLink]], deviceId: Int64?,
                                 serverProposals: [ContactMatchProposal] = [],
                                 dismissed: Set<String> = []) -> [LinkProposal] {
        func linkedToContact(_ pid: Int64) -> Bool {
            (existingLinks[pid] ?? []).contains { $0.source == .contact && ($0.deviceId == nil || $0.deviceId == deviceId) }
        }
        let linkedContacts = Set(existingLinks.values.flatMap { $0 }.filter { $0.source == .contact }.map(\.externalId))
        let contactIds = Set(contacts.map(\.id))
        var out: [LinkProposal] = []
        var proposedPeople = Set<Int64>()
        var proposedContacts = Set<String>()
        for p in serverProposals.sorted(by: { $0.score > $1.score }) {
            let prop = LinkProposal(personId: p.personId, contactId: p.externalId, score: p.score, origin: .server)
            guard contactIds.contains(p.externalId), !linkedToContact(p.personId), !linkedContacts.contains(p.externalId),
                  !dismissed.contains(prop.id), !proposedPeople.contains(p.personId),
                  !proposedContacts.contains(p.externalId) else { continue }
            out.append(prop)
            proposedPeople.insert(p.personId)
            proposedContacts.insert(p.externalId)
        }
        var byName: [String: [ContactCandidate]] = [:]
        for c in contacts {
            for n in Set([c.displayName, c.givenName, c.nickname].map(normalize)) where !n.isEmpty {
                byName[n, default: []].append(c)
            }
        }
        for person in people.sorted(by: { $0.id < $1.id }) where !person.hidden {
            if proposedPeople.contains(person.id) || linkedToContact(person.id) { continue }
            let key = normalize(person.name)
            guard !key.isEmpty, let matches = byName[key] else { continue }
            let free = matches.filter { !linkedContacts.contains($0.id) && !proposedContacts.contains($0.id) }
            // Ambiguous names (two "Anna"s) are not proposed.
            guard Set(free.map(\.id)).count == 1, let c = free.first else { continue }
            let exactFull = normalize(c.displayName) == key && key.contains(" ")
            let prop = LinkProposal(personId: person.id, contactId: c.id, score: exactFull ? 0.9 : 0.6, origin: .nameMatch)
            if dismissed.contains(prop.id) { continue }
            out.append(prop)
            proposedPeople.insert(person.id)
            proposedContacts.insert(c.id)
        }
        return out
    }
}

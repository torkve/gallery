// UNVERIFIED (needs Xcode and a device): Contacts framework and people linking.
import Contacts
import Foundation
import GalleryCore
import UIKit

/// Contacts are read only after the user switched "Link contacts" on and iOS granted access.
enum ContactsService {
    enum Access { case notDetermined, denied, granted }

    static var access: Access {
        switch CNContactStore.authorizationStatus(for: .contacts) {
        case .authorized: return .granted
        case .notDetermined: return .notDetermined
        case .denied, .restricted: return .denied
        default: return .granted // .limited (iOS 18): only the contacts the user shared
        }
    }

    static func request() async -> Access {
        _ = try? await CNContactStore().requestAccess(for: .contacts)
        return access
    }

    static func fetch() throws -> [ContactCandidate] {
        let keys = [CNContactGivenNameKey, CNContactFamilyNameKey, CNContactNicknameKey,
                    CNContactImageDataAvailableKey] as [CNKeyDescriptor]
        let req = CNContactFetchRequest(keysToFetch: keys)
        req.sortOrder = .userDefault
        var out: [ContactCandidate] = []
        try CNContactStore().enumerateContacts(with: req) { c, _ in
            out.append(ContactCandidate(id: c.identifier, givenName: c.givenName, familyName: c.familyName,
                                        nickname: c.nickname, hasThumbnail: c.imageDataAvailable))
        }
        return out
    }

    /// The contact's thumbnail as JPEG (the reference face sent to the server).
    static func thumbnailJPEG(_ id: String) -> Data? {
        guard let c = try? CNContactStore().unifiedContact(withIdentifier: id,
                                                           keysToFetch: [CNContactThumbnailImageDataKey as CNKeyDescriptor]),
              let data = c.thumbnailImageData, let img = UIImage(data: data) else { return nil }
        return img.jpegData(compressionQuality: 0.9)
    }
}

/// People screen state: server persons, their links, contacts and match proposals.
@MainActor
final class PeopleModel: ObservableObject {
    @Published private(set) var people: [PersonSummary] = []
    @Published private(set) var links: [Int64: [PersonLink]] = [:]
    @Published private(set) var contacts: [ContactCandidate] = []
    @Published private(set) var proposals: [LinkProposal] = []
    @Published private(set) var loading = false
    @Published private(set) var error: String?
    /// The device lacks the `people` scope (PROTOCOL.md §7.3): only a new pairing code that
    /// grants it helps — a device cannot ask for scopes itself.
    @Published private(set) var needsPeopleScope = false
    /// nil = unknown; false = the server lacks the reference-face / match routes (older server).
    @Published private(set) var serverMatchingSupported: Bool?
    @Published var contactsConsent: Bool {
        didSet { UserDefaults.standard.set(contactsConsent, forKey: Self.consentKey) }
    }

    private static let consentKey = "people.contactsConsent"
    private static let dismissedKey = "people.dismissed"
    private var dismissed: Set<String> {
        get { Set(UserDefaults.standard.stringArray(forKey: Self.dismissedKey) ?? []) }
        set { UserDefaults.standard.set(Array(newValue), forKey: Self.dismissedKey) }
    }

    init() {
        contactsConsent = UserDefaults.standard.bool(forKey: Self.consentKey)
    }

    private var services: BackupServices? { BackupController.shared.services }

    func load() async {
        guard let s = services else { return }
        // People routes take the narrow `people` device scope (or `library`); it is chosen
        // when the pairing code is created in the browser. The live token's scopes win over
        // the ones recorded at pairing (an admin may have re-paired the device meanwhile).
        let scopes = (try? await s.client.scopes()) ?? s.pairing.scopes
        guard scopes.contains(DeviceScope.people.rawValue) || scopes.contains(DeviceScope.library.rawValue) else {
            needsPeopleScope = true
            return
        }
        needsPeopleScope = false
        loading = true
        defer { loading = false }
        do {
            var all: [PersonSummary] = []
            var cursor: String?
            repeat {
                let page = try await s.client.listPeople(cursor: cursor)
                all += page.items
                cursor = page.next
            } while cursor != nil && all.count < 5000
            people = all.filter { !$0.hidden }
            var l: [Int64: [PersonLink]] = [:]
            for p in people.prefix(300) {
                l[p.id] = (try? await s.client.person(id: p.id))?.links ?? []
            }
            links = l
            error = nil
        } catch {
            await handle(error)
            if needsPeopleScope { return }
        }
        await loadContacts()
    }

    /// Maps a failed people call to what the screen says: missing scope, the server asking to
    /// wait (`429`/`503` + `Retry-After`), a revoked device (handled by the controller).
    private func handle(_ error: Error) async {
        guard let e = error as? ApiError else {
            self.error = String(describing: error)
            return
        }
        if e.code == ErrorCode.scopeMissing || e.code == ErrorCode.forbidden {
            needsPeopleScope = true
        } else if e.isBackpressure {
            self.error = String(format: NSLocalizedString("people.rateLimited", comment: ""), Int(e.retryAfterSeconds ?? 60))
        } else if e.isDeviceRevoked {
            await BackupController.shared.handleRevoked()
        } else {
            self.error = String(describing: e)
        }
    }

    func setConsent(_ on: Bool) async {
        if on && ContactsService.access != .granted {
            guard await ContactsService.request() == .granted else {
                contactsConsent = false
                return
            }
        }
        contactsConsent = on
        await loadContacts()
    }

    private func loadContacts() async {
        guard contactsConsent, ContactsService.access == .granted else {
            contacts = []
            proposals = []
            return
        }
        contacts = (try? await Task.detached { try ContactsService.fetch() }.value) ?? []
        var server: [ContactMatchProposal] = []
        if let s = services {
            do {
                server = try await s.client.contactMatches()
                serverMatchingSupported = true
            } catch let e as ApiError where [ErrorCode.notFound, ErrorCode.methodNotAllowed, ErrorCode.notImplemented].contains(e.code) {
                serverMatchingSupported = false
            } catch {}
        }
        proposals = PeopleLinking.proposals(people: people, contacts: contacts, existingLinks: links,
                                            deviceId: services?.pairing.deviceId, serverProposals: server,
                                            dismissed: dismissed)
    }

    func contact(_ id: String) -> ContactCandidate? { contacts.first { $0.id == id } }
    func person(_ id: Int64) -> PersonSummary? { people.first { $0.id == id } }

    /// Confirms a person ↔ contact link; with consent, the contact photo is sent as a
    /// reference face (PROTOCOL.md §7.4).
    func linkContact(personId: Int64, contact: ContactCandidate) async {
        guard let s = services else { return }
        do {
            let d = try await s.client.addPersonLink(personId: personId,
                                                     link: PeopleLinking.contactLink(contact, deviceId: s.pairing.deviceId))
            links[personId] = d.links
            if contactsConsent, contact.hasThumbnail, serverMatchingSupported != false,
               let jpeg = await Task.detached(operation: { ContactsService.thumbnailJPEG(contact.id) }).value {
                do {
                    _ = try await s.client.uploadReferenceFace(personId: personId, contactId: contact.id, jpeg: jpeg)
                } catch let e as ApiError where [ErrorCode.notFound, ErrorCode.methodNotAllowed,
                                                  ErrorCode.notImplemented].contains(e.code) {
                    serverMatchingSupported = false
                }
            }
            proposals.removeAll { $0.personId == personId || $0.contactId == contact.id }
        } catch {
            await handle(error)
        }
    }

    func dismiss(_ p: LinkProposal) {
        dismissed.insert(p.id)
        proposals.removeAll { $0.id == p.id }
    }

    /// `DELETE /people/{id}/links` — only links of this device (contact/album) are offered.
    func unlink(personId: Int64, link: PersonLink) async {
        guard let s = services else { return }
        do {
            links[personId] = try await s.client.removePersonLink(personId: personId, link: link).links
        } catch {
            await handle(error)
        }
    }

    var deviceId: Int64? { services?.pairing.deviceId }

    /// "This album is person X": its assets become confirmed seeds on the server.
    func linkAlbum(_ album: AlbumRef, personId: Int64) async {
        guard let s = services else { return }
        do {
            let d = try await s.client.addPersonLink(personId: personId,
                                                     link: PeopleLinking.albumLink(album, deviceId: s.pairing.deviceId))
            links[personId] = d.links
        } catch {
            await handle(error)
        }
    }
}

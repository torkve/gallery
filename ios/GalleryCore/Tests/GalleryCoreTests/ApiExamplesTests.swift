import Foundation
import XCTest
@testable import GalleryCore

/// Decodes the generated examples in docs/api-examples (the frozen contract) with the
/// client DTOs, and checks that the client encodes requests the same way.
final class ApiExamplesTests: XCTestCase {
    private func example(_ name: String) throws -> Data {
        let docs = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("docs/api-examples/\(name).json")
        guard FileManager.default.fileExists(atPath: docs.path) else {
            throw XCTSkip("docs/api-examples not found at \(docs.path)")
        }
        return try Data(contentsOf: docs)
    }

    private func object(_ d: Data) throws -> NSDictionary {
        try XCTUnwrap(try JSONSerialization.jsonObject(with: d) as? NSDictionary)
    }

    func testResponsesDecode() throws {
        let pair = try Wire.decoder.decode(PairDeviceResponse.self, from: example("post_devices_pair.response"))
        XCTAssertEqual(pair.deviceId, 3)
        XCTAssertEqual(pair.token.tokenType, "DPoP")
        XCTAssertEqual(pair.token.expiresIn, 600)
        let token = try Wire.decoder.decode(DeviceTokenResponse.self, from: example("post_devices_token.response"))
        XCTAssertEqual(token.scopes, ["upload", "sync"])
        let check = try Wire.decoder.decode(UploadCheckResponse.self, from: example("post_uploads_check.response"))
        XCTAssertEqual(check.items.map(\.status), [.partial(uploadId: 901, offset: 1_048_576), .known(mediaId: 1201, ignored: false)])
        let fin = try Wire.decoder.decode(FinishUploadResponse.self, from: example("post_uploads_id_finish.response"))
        XCTAssertEqual(fin, FinishUploadResponse(state: "imported", mediaId: 1306))
        let state = try Wire.decoder.decode(SyncStateResponse.self, from: example("get_sync_state.response"))
        XCTAssertEqual(state.rules, SyncRules())
        XCTAssertEqual(state.cursor, "ptok:AAAAAQAAAB4AAAAA")
        let sync = try Wire.decoder.decode(SyncAssetsResponse.self, from: example("post_sync_assets.response"))
        XCTAssertEqual(sync.results.map(\.outcome), [.applied, .ignored])
        let people = try Wire.decoder.decode(Page<PersonSummary>.self, from: example("get_people.response"))
        XCTAssertEqual(people.items.first?.name, "Мария")
        let person = try Wire.decoder.decode(PersonDetail.self, from: example("post_people_id_links.response"))
        XCTAssertEqual(person.links.first?.source, .album)
    }

    func testRequestsEncodeLikeTheExamples() throws {
        // PROTOCOL.md §7.2 example request.
        let sync = SyncAssetsRequest(cursor: "ptok:AAAAAQAAAB4AAAAA", assets: [
            AssetDelta(localId: "9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001", favorite: true, albums: ["Дача"]),
            AssetDelta(localId: "1B2C3D4E-0000-4F55-9A11-3E2B1C0D9F88/L0/001", deleted: true),
            AssetDelta(localId: "48213", edited: false, replacesLocalId: "1077"),
        ])
        XCTAssertEqual(try object(Wire.encoder().encode(sync)), try object(example("post_sync_assets.request")))

        let link = PersonLink(source: .album, externalId: "B84E1E5C-3E0A-4F1B-9D7E-2C1A3B4D5E6F/L0/040", deviceId: 3,
                              label: "Маша")
        XCTAssertEqual(try object(Wire.encoder().encode(link)), try object(example("post_people_id_links.request")))

        var meta = ClientMeta()
        meta.platform = .ios
        meta.localId = "9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001"
        meta.resourceRole = .original
        meta.originalFileName = "IMG_4211.HEIC"
        meta.albums = ["Дача", "Family"]
        meta.albumIds = ["B84E1E5C-3E0A-4F1B-9D7E-2C1A3B4D5E6F/L0/040", "0D4E3E5C-1A2B-4C3D-8E9F-102030405060/L0/040"]
        meta.favorite = true
        meta.livePhotoId = "6A1F3C2B-0D4E-4F55-9A11-3E2B1C0D9F88"
        meta.takenAt = "2024-05-17T09:30:00Z"
        meta.timeZone = "Europe/Moscow"
        meta.utcOffsetMin = 180
        meta.location = GeoPoint(lat: 59.9398, lon: 30.3146, alt: 12.0)
        let create = CreateUploadRequest(sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                                         size: 3_480_112, fileName: "IMG_4211.HEIC", mtime: "2024-05-17T09:30:05Z",
                                         clientMeta: meta)
        XCTAssertEqual(try object(Wire.encoder().encode(create)), try object(example("post_uploads.request")))

        let pair = PairDeviceRequest(code: "M3T7Q2KXW9ZB4RFD8YHN6CPA5E", name: "Anna's iPhone", platform: .ios,
                                     publicKeyJwk: EcPublicJwk(x: "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs",
                                                               y: "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA"))
        XCTAssertEqual(try object(Wire.encoder().encode(pair)), try object(example("post_devices_pair.request")))
    }

    func testUnknownEnumValuesFromANewerServerAreTolerated() throws {
        let rules = try Wire.decoder.decode(SyncRules.self, from: Data("""
            {"album_tag_root":"A","favorite":"stars","upload_hidden":true,"screenshots":"blur",
             "propagate_deletions":false,"max_deletions_per_call":5}
            """.utf8))
        XCTAssertEqual(rules.favorite, .rating5)
        XCTAssertEqual(rules.screenshots, .include)
        let r = try Wire.decoder.decode(UploadCheckResult.self, from: Data(#"{"sha256":"x","size":1,"status":"future"}"#.utf8))
        XCTAssertEqual(r.status, .new)
    }

    /// PROTOCOL.md §7.2 (final): `rejected` with a `reason`, results without `media_id`, and an
    /// outcome or reason this client does not know — which must never read as acknowledged.
    func testSyncResultsDecodeRejectionsAbsentMediaIdsAndUnknownValues() throws {
        let json = """
            {"results": [
              {"local_id": "a", "outcome": "applied", "media_id": 1306},
              {"local_id": "b", "outcome": "rejected", "media_id": 1290, "reason": "delete_cap_exceeded"},
              {"local_id": "c", "outcome": "rejected", "reason": "not_owner"},
              {"local_id": "d", "outcome": "rejected", "reason": "invalid"},
              {"local_id": "e", "outcome": "rejected", "reason": "rekey_conflict"},
              {"local_id": "f", "outcome": "rejected", "reason": "too_new"},
              {"local_id": "g", "outcome": "superseded"},
              {"local_id": "h", "outcome": "unchanged"}
            ], "cursor": null}
            """
        let r = try Wire.decoder.decode(SyncAssetsResponse.self, from: Data(json.utf8))
        XCTAssertEqual(r.results.map(\.outcome), [.applied, .rejected, .rejected, .rejected, .rejected, .rejected,
                                                 .unknown("superseded"), .unchanged])
        XCTAssertEqual(r.results.map(\.reason), [nil, .deleteCapExceeded, .notOwner, .invalid, .rekeyConflict,
                                                .unknown("too_new"), nil, nil])
        XCTAssertEqual(r.results.map(\.mediaId), [1306, 1290, nil, nil, nil, nil, nil, nil])
        XCTAssertNil(r.cursor)
        XCTAssertNotEqual(AssetOutcome(wire: "superseded"), .unchanged, "an unknown outcome is not 'unchanged'")
    }

    /// Opaque link handles (§6.2, §6.5): negative or absent `media_id` values decode as they are.
    func testNegativeAndAbsentMediaIdsDecode() throws {
        let fin = try Wire.decoder.decode(FinishUploadResponse.self,
                                          from: Data(#"{"state":"duplicate","media_id":-8817263544}"#.utf8))
        XCTAssertEqual(fin.mediaId, -8_817_263_544)
        let bare = try Wire.decoder.decode(FinishUploadResponse.self, from: Data(#"{"state":"duplicate"}"#.utf8))
        XCTAssertNil(bare.mediaId)
        let check = try Wire.decoder.decode(UploadCheckResult.self, from: Data(
            #"{"sha256":"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08","size":3,"status":"known","ignored":false}"#.utf8))
        XCTAssertEqual(check.status, .known(mediaId: nil, ignored: false))
    }
}

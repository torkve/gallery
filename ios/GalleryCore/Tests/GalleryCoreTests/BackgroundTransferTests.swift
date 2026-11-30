import Foundation
import XCTest
@testable import GalleryCore

/// Simulates a background `URLSession`: each plan becomes a task whose body is read from
/// the plan's file and whose headers are exactly the plan's (fixed at creation).
final class SimulatedBackgroundSession {
    let fake: FakeGalleryServer
    var nextId = 1
    var created: [(Int, BackgroundTaskDescriptor, HTTPRequest, URL)] = []
    init(fake: FakeGalleryServer) { self.fake = fake }

    func create(_ plans: [BackgroundTransferPlan], _ c: BackgroundTransferCoordinator) throws {
        for p in plans {
            let id = nextId
            nextId += 1
            try c.taskCreated(p.descriptor, taskIdentifier: id)
            created.append((id, p.descriptor, p.request, p.bodyURL))
        }
    }

    /// Runs every created task; `interrupt` may cut a task off after some bytes.
    func runAll(_ c: BackgroundTransferCoordinator, interrupt: ((BackgroundTaskDescriptor) -> Int?)? = nil)
        async throws -> [TransferCompletion] {
        var out: [TransferCompletion] = []
        let tasks = created
        created = []
        for (id, d, req, body) in tasks {
            var r = req
            r.body = try Data(contentsOf: body)
            XCTAssertEqual(r.header("Content-Length").flatMap(Int.init) ?? r.body?.count, r.body?.count)
            let result: BackgroundTaskResult
            if let keep = interrupt?(d) {
                fake.dropNextPatchAfter = keep
                _ = try? await fake.send(r)
                result = BackgroundTaskResult(status: nil, transportError: TransportError("network connection was lost"))
            } else {
                do {
                    let resp = try await fake.send(r)
                    result = BackgroundTaskResult(status: resp.status, headers: resp.headers, body: resp.body)
                } catch let e as TransportError {
                    result = BackgroundTaskResult(status: nil, transportError: e)
                }
            }
            out.append(try c.complete(d, taskIdentifier: id, result: result))
        }
        return out
    }
}

final class BackgroundTransferTests: XCTestCase {
    var h: Harness!
    var coordinator: BackgroundTransferCoordinator!
    var session: SimulatedBackgroundSession!

    override func setUpWithError() throws {
        h = try Harness()
        var policy = BackgroundChunkPolicy()
        policy.maxChunkBytes = 3000
        policy.minChunkBytes = 100
        let c = h.clock
        coordinator = BackgroundTransferCoordinator(origin: try ServerOrigin.parse(h.fake.origin), store: h.store,
                                                    staging: h.staging, chunkPolicy: policy, now: { c.now }, jitter: { 0 })
        session = SimulatedBackgroundSession(fake: h.fake)
    }

    private func prepare() async throws {
        _ = try await h.engine().run(mode: .prepareOnly, allowNetworkDownload: true, shouldContinue: { true })
    }

    func testWholeFileInOnePatchThenFinishAsABackgroundTask() async throws {
        let data = try h.addAsset("W1", sizes: [.original: 2500])[.original]!
        try await prepare()
        let plans = try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30)
        XCTAssertEqual(plans.count, 1)
        XCTAssertEqual(plans[0].descriptor.kind, .patch)
        XCTAssertFalse(plans[0].descriptor.bodyIsTemporary, "offset 0: the staged file itself is the body")
        XCTAssertNil(plans[0].request.header("Authorization"))
        XCTAssertNil(plans[0].request.header("DPoP"))
        try session.create(plans, coordinator)
        XCTAssertEqual(try h.res("W1").owner?.kind, .backgroundTask)
        // The foreground engine leaves an owned resource alone.
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.uploaded, 0)
        let first = try await session.runAll(coordinator)
        XCTAssertEqual(first, [.progressed])
        XCTAssertEqual(try h.res("W1").uploadOffset, 2500)
        let fin = try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30)
        XCTAssertEqual(fin.map(\.descriptor.kind), [.finish])
        try session.create(fin, coordinator)
        guard case .finished(let m)? = try await session.runAll(coordinator).first else { return XCTFail() }
        XCTAssertEqual(try h.res("W1").state, .done)
        XCTAssertEqual(try h.res("W1").mediaId, m)
        XCTAssertEqual(h.serverBytes(data), data)
        XCTAssertTrue(try XCTUnwrap(try h.store.asset("W1")).linked)
        XCTAssertEqual(h.fake.count("PATCH"), 1)
    }

    func testInterruptedTaskResumesWithHeadAndARemainderFile() async throws {
        let data = try h.addAsset("W2", sizes: [.original: 2800])[.original]!
        try await prepare()
        try session.create(try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30), coordinator)
        let r1 = try await session.runAll(coordinator, interrupt: { _ in 1100 })
        guard case .transient? = r1.first else { return XCTFail("\(r1)") }
        XCTAssertNil(try h.res("W2").uploadOffset, "offset unknown after a broken task")
        // Nothing to plan until HEAD learned the offset (relaunch for session events).
        h.clock.advance(3600)
        XCTAssertTrue(try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30).isEmpty)
        let resolved = try await coordinator.resolveUnknownOffsets(api: h.client)
        XCTAssertEqual(resolved, 1)
        XCTAssertEqual(try h.res("W2").uploadOffset, 1100)
        let plans = try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30)
        XCTAssertEqual(plans.first?.descriptor.offset, 1100)
        XCTAssertEqual(plans.first?.descriptor.length, 1700)
        XCTAssertTrue(plans.first?.descriptor.bodyIsTemporary == true)
        XCTAssertEqual(plans.first?.request.header("Upload-Offset"), "1100")
        let bodyURL = try XCTUnwrap(plans.first?.bodyURL)
        try session.create(plans, coordinator)
        let again = try await session.runAll(coordinator)
        XCTAssertEqual(again, [.progressed])
        XCTAssertFalse(FileManager.default.fileExists(atPath: bodyURL.path), "temporary remainder removed")
        try session.create(try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30), coordinator)
        _ = try await session.runAll(coordinator)
        XCTAssertEqual(try h.res("W2").state, .done)
        XCTAssertEqual(h.serverBytes(data), data)
    }

    func testLargeFilesAreSentInCappedChunksAndRemaindersRespectFreeSpace() throws {
        let p = BackgroundChunkPolicy()
        XCTAssertEqual(p.plan(size: 100 << 20, offset: 0, freeDiskBytes: 1 << 30), .wholeFile)
        XCTAssertEqual(p.plan(size: 100 << 20, offset: 10 << 20, freeDiskBytes: 1 << 34), .remainder(length: 90 << 20))
        XCTAssertEqual(p.plan(size: 100 << 20, offset: 10 << 20, freeDiskBytes: 100 << 20), .remainder(length: 25 << 20))
        XCTAssertEqual(p.plan(size: 100 << 20, offset: 10 << 20, freeDiskBytes: 1 << 20), .noSpace)
        XCTAssertEqual(p.plan(size: 3 << 30, offset: 0, freeDiskBytes: 1 << 40), .remainder(length: 1 << 30))
    }

    func testRejectedTokenNeedsAForegroundReissue() async throws {
        try h.addAsset("W3", sizes: [.original: 1000])
        try await prepare()
        try session.create(try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30), coordinator)
        for u in h.fake.uploads.values { u.token = "revoked" }
        let r = try await session.runAll(coordinator)
        guard case .needsForeground? = r.first else { return XCTFail("\(r)") }
        let res = try h.res("W3")
        XCTAssertEqual(res.state, .ready)
        XCTAssertNil(res.uploadToken)
        // The foreground (or BGProcessingTask) engine re-issues and finishes.
        let s = try await h.engine().run(mode: .foreground, allowNetworkDownload: true, shouldContinue: { true })
        XCTAssertEqual(s.uploaded, 1)
    }

    func testOffsetMismatchTellsTheServerOffset() async throws {
        try h.addAsset("W4", sizes: [.original: 1000])
        try await prepare()
        try session.create(try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30), coordinator)
        h.fake.offsetMismatchOnce = true
        let again = try await session.runAll(coordinator)
        XCTAssertEqual(again, [.progressed])
        XCTAssertEqual(try h.res("W4").uploadOffset, 0)
    }

    func testRateLimitedTaskAsksToStopScheduling() throws {
        var r = ResourceRecord(localId: "x", role: .original, resourceType: 1, uti: nil, originalFilename: "x",
                               state: .uploading, updatedAt: h.clock.now)
        r.size = 10
        r.uploadOffset = 0
        let resp = BackgroundTaskResult(status: 429, headers: ["Retry-After": "30"],
                                        body: Data(#"{"error":{"code":"rate_limited","message":"m"}}"#.utf8))
        XCTAssertEqual(try coordinator.apply(&r, kind: .patch, expectedOffset: 0, result: resp),
                       .retryLater(seconds: 30, reason: "rate limited"))
        XCTAssertEqual(r.attempts, 1)
    }

    /// A background completion that arrives after reconcile released its claim is stale and
    /// writes nothing (no stale owner/state restored).
    func testCompletionAfterReconcileIsStaleAndWritesNothing() async throws {
        try h.addAsset("RC", sizes: [.original: 900])
        try await prepare()
        let plans = try coordinator.plan(maxTasks: 1, freeDiskBytes: 1 << 30)
        try session.create(plans, coordinator)
        try coordinator.reconcile(liveTaskIdentifiers: []) // relaunch: the session lost the task
        let before = try h.res("RC")
        let r = try coordinator.complete(plans[0].descriptor, taskIdentifier: 1,
                                         result: BackgroundTaskResult(status: 204, headers: ["Upload-Offset": "900"]))
        XCTAssertEqual(r, .stale)
        XCTAssertEqual(try h.res("RC"), before)
    }

    /// Codex follow-up: a refused (stale) completion leaves no history line and no deleted file.
    func testRefusedCompletionHasNoSideEffects() async throws {
        let data = try h.addAsset("SE", sizes: [.original: 900])[.original]!
        try await prepare()
        let plans = try coordinator.plan(maxTasks: 1, freeDiskBytes: 1 << 30)
        try session.create(plans, coordinator)
        let staged = try XCTUnwrap(try h.res("SE").stagedFile)
        // Ownership changes between the guard and the write: simulate with a store wrapper
        // that hands the row to another claimant right before the conditional write.
        try h.store.upsertResource({ var r = try h.res("SE"); r.owner = TransferOwner(kind: .backgroundTask, id: "1", since: Date()); return r }())
        let historyBefore = try h.store.history(limit: 100).count
        let racing = RacingStore(inner: h.store, key: ResourceKey(localId: "SE", role: .original),
                                 thief: TransferOwner(kind: .foreground, id: "run-thief", since: Date()))
        let c = h.clock
        let co = BackgroundTransferCoordinator(origin: try ServerOrigin.parse(h.fake.origin), store: racing,
                                               staging: h.staging, now: { c.now }, jitter: { 0 })
        let body = Data(#"{"error":{"code":"content_ignored","message":"m"}}"#.utf8)
        let r = try co.complete(plans[0].descriptor, taskIdentifier: 1, result: BackgroundTaskResult(status: 409, body: body))
        XCTAssertEqual(r, .stale)
        XCTAssertEqual(try h.store.history(limit: 100).count, historyBefore, "no false history")
        XCTAssertTrue(h.staging.exists(staged), "the new claimant's file is untouched")
        XCTAssertEqual(try h.res("SE").owner?.id, "run-thief")
        XCTAssertEqual(try h.res("SE").state, .uploading)
        _ = data
    }

    func testStaleCompletionsAndOrphansAfterRelaunch() async throws {
        try h.addAsset("W5", sizes: [.original: 1000])
        try h.addAsset("W6", sizes: [.original: 1000])
        try await prepare()
        let plans = try coordinator.plan(maxTasks: 4, freeDiskBytes: 1 << 30)
        try session.create(plans, coordinator)
        // A completion for a task identifier that does not own the resource is ignored.
        XCTAssertEqual(try coordinator.complete(plans[0].descriptor, taskIdentifier: 999,
                                                result: BackgroundTaskResult(status: 204)), .stale)
        // Relaunch: the session only knows task 1; task 2's resource loses owner and offset.
        try coordinator.reconcile(liveTaskIdentifiers: [1])
        let owned = try h.store.ownedResources(kind: .backgroundTask)
        XCTAssertEqual(owned.count, 1)
        let other = try [h.res("W5"), h.res("W6")].first { $0.owner == nil }
        XCTAssertNil(other?.uploadOffset)
    }

    func testPendingFinishesAreCompletedWithTheTokenOnly() async throws {
        let data = try h.addAsset("W8", sizes: [.original: 900])[.original]!
        try await prepare()
        // All bytes arrived (e.g. through an upload-extension job) but finish failed.
        let r0 = try h.res("W8")
        let u = try XCTUnwrap(h.fake.uploads[try XCTUnwrap(r0.uploadId)])
        u.bytes = data
        var r = r0
        r.uploadOffset = 900
        try h.store.upsertResource(r)
        let n = try await coordinator.finishPending(api: h.client)
        XCTAssertEqual(n, 1)
        XCTAssertEqual(try h.res("W8").state, .done)
        XCTAssertTrue(try XCTUnwrap(try h.store.asset("W8")).linked)
    }

    func testVideoFlagOnPlans() async throws {
        try h.addAsset("V1", sizes: [.original: 900])
        var a = try XCTUnwrap(try h.store.asset("V1"))
        a.mediaKind = .video
        try h.store.upsertAsset(a)
        try await prepare()
        XCTAssertEqual(try coordinator.plan(maxTasks: 2, freeDiskBytes: 1 << 30).first?.isVideo, true)
    }

    func testForegroundClaimsAreNotPlannedAndExtensionLeasesAreReclaimed() async throws {
        try h.addAsset("Q1", sizes: [.original: 900])
        try await prepare()
        let key = ResourceKey(localId: "Q1", role: .original)
        _ = try h.store.claim(key, owner: TransferOwner(kind: .foreground, id: "run-x", since: h.clock.now))
        XCTAssertTrue(try coordinator.plan(maxTasks: 2, freeDiskBytes: 1 << 30).isEmpty)
        var r = try h.res("Q1")
        r.owner = TransferOwner(kind: .extensionJob, id: key.id, since: h.clock.now)
        try h.store.upsertResource(r)
        let c = h.clock
        let planner = ExtensionJobPlanner(origin: try ServerOrigin.parse(h.fake.origin), store: h.store, now: { c.now })
        XCTAssertEqual(try planner.reclaim(extensionEnabled: true), 0, "fresh lease, extension on")
        h.clock.advance(25 * 3600)
        XCTAssertEqual(try planner.reclaim(extensionEnabled: true), 1, "lease expired")
        XCTAssertNil(try h.res("Q1").owner)
        XCTAssertNil(try h.res("Q1").uploadOffset, "→ HEAD")
        r = try h.res("Q1")
        r.owner = TransferOwner(kind: .extensionJob, id: key.id, since: h.clock.now)
        try h.store.upsertResource(r)
        XCTAssertEqual(try planner.reclaim(extensionEnabled: false), 1, "extension off")
        XCTAssertEqual(try h.res("Q1").extensionFailures, 1, "only the expired lease counts as a failure")
        // A second never-reported job → fall back to background sessions.
        r = try h.res("Q1")
        r.owner = TransferOwner(kind: .extensionJob, id: key.id, since: h.clock.now)
        try h.store.upsertResource(r)
        h.clock.advance(25 * 3600)
        XCTAssertEqual(try planner.reclaim(extensionEnabled: true), 1)
        XCTAssertTrue(try h.res("Q1").extensionIneligible)
    }

    func testExpiryOfARenewedLeaseIsANoOp() throws {
        let r = ResourceRecord(localId: "L", role: .original, resourceType: 1, uti: nil, originalFilename: "l",
                               state: .uploading, updatedAt: h.clock.now)
        try h.store.upsertResource(r)
        let old = TransferOwner(kind: .foreground, id: "run-1", since: h.clock.now)
        _ = try h.store.claim(r.key, owner: old)
        _ = try h.store.claim(r.key, owner: TransferOwner(kind: .foreground, id: "run-1", since: h.clock.now.addingTimeInterval(5)))
        XCTAssertFalse(try h.store.modifyIfOwned(r.key, by: old, exactLease: true) { $0.owner = nil })
        XCTAssertNotNil(try h.res("L").owner)
        XCTAssertTrue(try h.store.modifyIfOwned(r.key, by: old, exactLease: false) { $0.owner = nil })
        XCTAssertNil(try h.res("L").owner)
    }

    func testHeadWithoutAnOffsetBacksOffThatRecordOnly() async throws {
        try h.addAsset("Z1", sizes: [.original: 900])
        try await prepare()
        var r = try h.res("Z1")
        r.uploadOffset = nil
        try h.store.upsertResource(r)
        let canned = CannedTransport([HTTPResponse(status: 200)])
        let c = GalleryClient(origin: try ServerOrigin.parse(h.fake.origin), key: h.key, transport: canned)
        let n = try await coordinator.resolveUnknownOffsets(api: c)
        XCTAssertEqual(n, 0)
        XCTAssertEqual(try h.res("Z1").attempts, 1)
        XCTAssertNil(try h.res("Z1").owner)
    }

    func testCleanupKeepsReferencedFilesOnly() async throws {
        try h.addAsset("W7", sizes: [.original: 1000])
        try await prepare()
        try Data([1, 2, 3]).write(to: h.staging.url("leftover.bin"))
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSinceNow: -7200)],
                                              ofItemAtPath: h.staging.url("leftover.bin").path)
        try coordinator.cleanupStaging()
        XCTAssertFalse(h.staging.exists("leftover.bin"))
        XCTAssertTrue(h.staging.exists(try XCTUnwrap(try h.res("W7").stagedFile)))
    }

    func testDescriptorRoundTripsThroughTaskDescription() {
        let d = BackgroundTaskDescriptor(resourceKey: "9F98/L0/001#original", kind: .patch, uploadId: 901, offset: 5,
                                         length: 10, bodyFile: "a.heic", bodyIsTemporary: false)
        XCTAssertEqual(BackgroundTaskDescriptor.decode(d.encoded()), d)
        XCTAssertNil(BackgroundTaskDescriptor.decode("not json"))
        XCTAssertEqual(ResourceKey(id: d.resourceKey), ResourceKey(localId: "9F98/L0/001", role: .original))
    }
}

final class ExtensionJobPlannerTests: XCTestCase {
    func testJobsAreClaimedPerAttemptMatchedByGenerationAndFallBack() async throws {
        let h = try Harness()
        try h.addAsset("X1", sizes: [.original: 1000])
        try h.addAsset("X2", sizes: [.original: 1000])
        _ = try await h.engine().run(mode: .prepareOnly, allowNetworkDownload: true, shouldContinue: { true })
        var x2 = try h.res("X2")
        x2.uploadOffset = 500
        try h.store.upsertResource(x2)
        let c = h.clock
        let planner = ExtensionJobPlanner(origin: try ServerOrigin.parse(h.fake.origin), store: h.store, now: { c.now })
        let plans = try planner.plan(limit: 10)
        XCTAssertEqual(plans.map(\.key.localId), ["X1"])
        XCTAssertNil(try h.res("X1").owner, "planning claims nothing")
        let key = plans[0].key
        let job1 = try XCTUnwrap(try planner.claim(plans[0]))
        XCTAssertEqual(job1.request.method, "PATCH")
        XCTAssertEqual(job1.request.header("Upload-Offset"), "0")
        XCTAssertEqual(job1.request.header(ExtensionJobPlanner.jobHeader), job1.jobId)
        XCTAssertNil(try planner.claim(plans[0]), "already claimed by job1")
        XCTAssertTrue(try planner.plan(limit: 10).isEmpty)

        // A completion of another attempt is stale.
        XCTAssertEqual(try planner.jobFinished(key, jobId: "job-other", succeeded: true,
                                               responseHeaders: ["upload-offset": "1000"], error: nil), .stale)
        XCTAssertEqual(try planner.jobFinished(key, jobId: nil, succeeded: true, responseHeaders: nil, error: nil), .stale)

        // Success: the claim is held through finish.
        let ok = try planner.jobFinished(key, jobId: job1.jobId, succeeded: true,
                                         responseHeaders: ["upload-offset": "1000"], error: nil)
        guard case .finishNeeded(let id, let token) = ok else { return XCTFail("\(ok)") }
        XCTAssertEqual(try h.res("X1").owner?.id, job1.jobId)
        h.fake.uploads[id]?.bytes = h.exporter.files[key.id] ?? Data()
        let fin = try await h.client.finishUpload(id: id, token: token)
        try planner.finishCompleted(key, jobId: try XCTUnwrap(job1.jobId), response: fin, staging: h.staging)
        XCTAssertEqual(try h.res("X1").state, .done)
        XCTAssertNil(try h.res("X1").owner)

        // Failures on the other resource: HEAD, then fall back to background sessions.
        x2 = try h.res("X2")
        x2.uploadOffset = 0
        try h.store.upsertResource(x2)
        let k2 = x2.key
        for (i, expected) in [ExtensionJobPlanner.JobResult.retry, .fellBack].enumerated() {
            var r = try h.res("X2")
            r.uploadOffset = 0
            try h.store.upsertResource(r)
            let p = try XCTUnwrap(try planner.plan(limit: 10).first { $0.key == k2 }, "attempt \(i)")
            let job = try XCTUnwrap(try planner.claim(p))
            XCTAssertEqual(try planner.jobFinished(k2, jobId: job.jobId, succeeded: false, responseHeaders: nil,
                                                   error: "NSURLErrorDomain -1005"), expected)
            XCTAssertNil(try h.res("X2").uploadOffset)
            XCTAssertNil(try h.res("X2").owner)
        }
        XCTAssertTrue(try h.res("X2").extensionIneligible)
    }

    /// Finding 88: a completion of an attempt whose lease was reclaimed (and re-claimed by a
    /// newer attempt) changes nothing; finish results of a lost claim change nothing either.
    func testCompletionsOfAReclaimedAttemptChangeNothing() async throws {
        let h = try Harness()
        try h.addAsset("G1", sizes: [.original: 100])
        _ = try await h.engine().run(mode: .prepareOnly, allowNetworkDownload: true, shouldContinue: { true })
        let c = h.clock
        let planner = ExtensionJobPlanner(origin: try ServerOrigin.parse(h.fake.origin), store: h.store, now: { c.now })
        let old = try XCTUnwrap(try planner.claim(try XCTUnwrap(try planner.plan(limit: 1).first)))
        // The old attempt finished uploading; finish is in flight when the app reclaims the
        // (expired) lease and a newer attempt claims the resource.
        let ok = try planner.jobFinished(old.key, jobId: old.jobId, succeeded: true,
                                         responseHeaders: ["upload-offset": "100"], error: nil)
        guard case .finishNeeded = ok else { return XCTFail("\(ok)") }
        h.clock.advance(25 * 3600)
        XCTAssertEqual(try planner.reclaim(extensionEnabled: true), 1)
        var rec = try XCTUnwrap(try h.store.resource(old.key))
        rec.uploadOffset = 0
        try h.store.upsertResource(rec)
        let newer = try XCTUnwrap(try planner.claim(try XCTUnwrap(try planner.plan(limit: 1).first)))
        let before = try XCTUnwrap(try h.store.resource(old.key))

        XCTAssertEqual(try planner.jobFinished(old.key, jobId: old.jobId, succeeded: false, responseHeaders: nil,
                                               error: "late"), .stale)
        try planner.finishCompleted(old.key, jobId: try XCTUnwrap(old.jobId),
                                    response: FinishUploadResponse(state: "imported", mediaId: 7), staging: h.staging)
        try planner.finishFailed(old.key, jobId: try XCTUnwrap(old.jobId),
                                 error: ApiError(status: 410, code: ErrorCode.uploadExpired), staging: h.staging)
        try planner.finishSkipped(old.key, jobId: try XCTUnwrap(old.jobId))
        let after = try XCTUnwrap(try h.store.resource(old.key))
        XCTAssertEqual(after, before, "the newer attempt's state is untouched")
        XCTAssertEqual(after.owner?.id, newer.jobId)
        XCTAssertFalse(try XCTUnwrap(try h.store.asset("G1")).linked)
    }

    func testFinishSkippedReleasesTheClaim() async throws {
        let h = try Harness()
        try h.addAsset("Y1", sizes: [.original: 100])
        _ = try await h.engine().run(mode: .prepareOnly, allowNetworkDownload: true, shouldContinue: { true })
        let planner = ExtensionJobPlanner(origin: try ServerOrigin.parse(h.fake.origin), store: h.store)
        let job = try XCTUnwrap(try planner.claim(try XCTUnwrap(try planner.plan(limit: 1).first)))
        _ = try planner.jobFinished(job.key, jobId: job.jobId, succeeded: true, responseHeaders: ["upload-offset": "100"],
                                    error: nil)
        try planner.finishSkipped(job.key, jobId: try XCTUnwrap(job.jobId))
        let r = try h.res("Y1")
        XCTAssertNil(r.owner)
        XCTAssertEqual(r.uploadOffset, 100, "finishPending completes it later")
    }
}

/// Delegates to a store but, on the first owner-conditional write for `key`, hands the row
/// to `thief` first (a deterministic "claim lost between read and write" interleaving).
final class RacingStore: StateStore, @unchecked Sendable {
    let inner: StateStore
    let key: ResourceKey
    let thief: TransferOwner
    private var stolen = false
    init(inner: StateStore, key: ResourceKey, thief: TransferOwner) { self.inner = inner; self.key = key; self.thief = thief }

    func modifyIfOwned(_ k: ResourceKey, by expected: TransferOwner, exactLease: Bool,
                       _ change: (inout ResourceRecord) -> Void) throws -> Bool {
        if k == key && !stolen, var r = try inner.resource(k) {
            stolen = true
            r.owner = thief
            try inner.upsertResource(r)
        }
        return try inner.modifyIfOwned(k, by: expected, exactLease: exactLease, change)
    }
    func asset(_ localId: String) throws -> AssetRecord? { try inner.asset(localId) }
    func upsertAsset(_ asset: AssetRecord) throws { try inner.upsertAsset(asset) }
    func deleteAsset(_ localId: String) throws { try inner.deleteAsset(localId) }
    func allAssetIds() throws -> [String] { try inner.allAssetIds() }
    func assetsNeedingDelta(limit: Int) throws -> [AssetRecord] { try inner.assetsNeedingDelta(limit: limit) }
    func asset(cloudId: String) throws -> AssetRecord? { try inner.asset(cloudId: cloudId) }
    func resource(_ key: ResourceKey) throws -> ResourceRecord? { try inner.resource(key) }
    func resources(of localId: String) throws -> [ResourceRecord] { try inner.resources(of: localId) }
    func upsertResource(_ resource: ResourceRecord, preservingPendingAction: Bool) throws {
        try inner.upsertResource(resource, preservingPendingAction: preservingPendingAction)
    }
    func deleteResource(_ key: ResourceKey) throws { try inner.deleteResource(key) }
    func dueResources(state: ResourceState, now: Date, limit: Int, ownedBy: String?) throws -> [ResourceRecord] {
        try inner.dueResources(state: state, now: now, limit: limit, ownedBy: ownedBy)
    }
    func claim(_ key: ResourceKey, owner: TransferOwner) throws -> ResourceRecord? { try inner.claim(key, owner: owner) }
    func completeIfOwned(_ r: ResourceRecord, by expected: TransferOwner,
                         updateAsset: (inout AssetRecord) -> Void) throws -> Bool {
        try inner.completeIfOwned(r, by: expected, updateAsset: updateAsset)
    }
    func resourcesWithPendingAction() throws -> [ResourceRecord] { try inner.resourcesWithPendingAction() }
    func rekey(_ oldId: String, to newId: String, now: Date) throws -> Bool { try inner.rekey(oldId, to: newId, now: now) }
    func rekeyFolding(_ oldId: String, to newId: String, now: Date) throws -> [String]? {
        try inner.rekeyFolding(oldId, to: newId, now: now)
    }
    func completePendingRekey(_ oldId: String, to newId: String, now: Date) throws -> CompletedRekey? {
        try inner.completePendingRekey(oldId, to: newId, now: now)
    }
    func addPendingRekey(_ p: PendingRekey) throws { try inner.addPendingRekey(p) }
    func pendingRekeys() throws -> [PendingRekey] { try inner.pendingRekeys() }
    func removePendingRekey(oldId: String, newId: String) throws -> Bool { try inner.removePendingRekey(oldId: oldId, newId: newId) }
    func updatePendingRekeySnapshot(oldId: String, newId: String, snapshot: AssetSnapshot) throws -> Bool {
        try inner.updatePendingRekeySnapshot(oldId: oldId, newId: newId, snapshot: snapshot)
    }
    func referencedStagedFiles() throws -> Set<String> { try inner.referencedStagedFiles() }
    func ownedResources(kind: TransferOwner.Kind) throws -> [ResourceRecord] { try inner.ownedResources(kind: kind) }
    func resourceCounts() throws -> [ResourceState: Int] { try inner.resourceCounts() }
    func value(forKey key: String) throws -> Data? { try inner.value(forKey: key) }
    func setValue(_ value: Data?, forKey key: String) throws { try inner.setValue(value, forKey: key) }
    func updateValue(forKey key: String, _ change: (Data?) throws -> Data?) throws {
        try inner.updateValue(forKey: key, change)
    }
    func retargetPendingRekey(oldId: String, from expected: String, to newId: String, snapshot: AssetSnapshot?,
                              now: Date) throws -> RetargetOutcome {
        try inner.retargetPendingRekey(oldId: oldId, from: expected, to: newId, snapshot: snapshot, now: now)
    }
    func appendHistory(_ entry: HistoryEntry) throws { try inner.appendHistory(entry) }
    func history(limit: Int) throws -> [HistoryEntry] { try inner.history(limit: limit) }
    func pruneHistory(keep: Int) throws { try inner.pruneHistory(keep: keep) }
}

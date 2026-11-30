package org.gallery.android.core.upload

import kotlinx.serialization.json.jsonPrimitive
import org.gallery.android.core.api.DeviceRevokedException
import org.gallery.android.core.api.GalleryClient
import org.gallery.android.core.crypto.Hex
import org.gallery.android.core.pairing.ServerOrigin
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import org.gallery.android.testing.FakeGalleryServer
import org.gallery.android.testing.SoftwareDeviceKey
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.FileNotFoundException
import java.io.InputStream
import java.security.MessageDigest
import kotlin.random.Random

/** In-memory [AssetStore] with the same "due" semantics as the Room DAO. */
class MemoryStore : AssetStore {
    val rows = LinkedHashMap<Long, AssetEntity>()
    override fun due(state: AssetState, now: Long, limit: Int) =
        rows.values.filter { it.state == state && !it.deletedLocally && it.nextAttemptAt <= now }.take(limit)
    override fun get(localId: Long) = rows[localId]
    override fun update(asset: AssetEntity) { rows[asset.localId] = asset }
    override fun delete(localId: Long) { rows.remove(localId) }
    override fun pendingDeltas(limit: Int) = rows.values.filter {
        it.linked && (it.deletedLocally || it.revertPending || it.replacesLocalId != null ||
            (it.favorite != null && it.favorite != it.syncedFavorite) || it.bucketName != it.syncedAlbum ||
            (it.bucketName != null && it.syncedAlbumId != null && it.bucketId != it.syncedAlbumId))
    }.sortedBy { it.localId }.take(limit)
    override fun isRekeySource(localId: Long) = rows.values.any { it.replacesLocalId == localId }
    override fun updateUploadOffset(localId: Long, uploadId: Long, offset: Long?, now: Long): Boolean {
        val r = rows[localId] ?: return false
        if (r.state != AssetState.UPLOADING || r.uploadId != uploadId) return false
        rows[localId] = r.copy(uploadOffset = offset, updatedAt = now)
        return true
    }
    val discards = LinkedHashMap<Long, PendingDiscard>()
    override fun addDiscard(discard: PendingDiscard) { discards[discard.uploadId] = discard }
    override fun pendingDiscards(limit: Int) = discards.values.take(limit)
    override fun removeDiscard(uploadId: Long) { discards.remove(uploadId) }
}

/** Files by local id; [uploadOverride] serves different bytes for the upload than for hashing. */
class MemoryContent : ContentSource {
    val files = HashMap<Long, ByteArray>()
    val uploadOverride = HashMap<Long, ByteArray>()
    var opens = 0
    override fun open(asset: AssetEntity, offset: Long): InputStream {
        opens++
        val data = (if (offset > 0 || asset.state == AssetState.UPLOADING) uploadOverride[asset.localId] else null)
            ?: files[asset.localId] ?: throw FileNotFoundException("gone")
        return ByteArrayInputStream(data, offset.toInt(), data.size - offset.toInt())
    }
}

fun asset(id: Long, bucket: String = "Camera", favorite: Boolean? = false) = AssetEntity(
    localId = id, volume = "external_primary", isVideo = false, displayName = "IMG_$id.jpg", mimeType = "image/jpeg",
    relativePath = "DCIM/$bucket/", bucketId = bucket.hashCode().toLong(), bucketName = bucket, mediaStoreSize = 0,
    dateAddedSec = 1_700_000_000 + id, dateModifiedSec = 1_700_000_000 + id, dateTakenMs = 1_700_000_000_000 + id,
    generation = id, favorite = favorite, screenshot = false, timeZone = "Europe/Moscow", utcOffsetMin = 180,
    state = AssetState.DISCOVERED, updatedAt = 0,
)

class UploadEngineTest {
    private lateinit var fake: FakeGalleryServer
    private lateinit var client: GalleryClient
    private val key = SoftwareDeviceKey()
    private val store = MemoryStore()
    private val content = MemoryContent()
    private val rnd = Random(7)

    @Before
    fun setUp() {
        fake = FakeGalleryServer().start()
        fake.registerDevice(key.publicJwk)
        client = GalleryClient(ServerOrigin.parse(fake.origin, allowHttp = true), key, GalleryClient.defaultHttpClient())
    }

    @After
    fun tearDown() = fake.stop()

    private fun engine(chunk: Long = 1000) = UploadEngine(client, store, content,
        config = UploadConfig(chunkSize = chunk, maxTransferRetries = 3), random = Random(1))

    private fun addFile(id: Long, size: Int, bucket: String = "Camera"): ByteArray {
        val data = ByteArray(size).also(rnd::nextBytes)
        content.files[id] = data
        store.update(asset(id, bucket))
        return data
    }

    private fun sha(b: ByteArray) = Hex.encode(MessageDigest.getInstance("SHA-256").digest(b))

    private fun serverBytes(data: ByteArray) = fake.uploads.values.first { it.sha256 == sha(data) }.bytes.toByteArray()

    @Test
    fun `new file is hashed, checked, created, sent in chunks and finished`() {
        val data = addFile(1, 3500)
        val summary = engine().run { true }

        assertEquals(RunOutcome.Completed, summary.outcome)
        assertEquals(1, summary.uploaded)
        val row = store.get(1)!!
        assertEquals(AssetState.DONE, row.state)
        assertEquals(sha(data), row.sha256)
        assertEquals(3500L, row.size)
        assertTrue(row.linked)
        assertEquals("Camera", row.syncedAlbum)
        assertNull(row.uploadToken)
        assertArrayEquals(data, serverBytes(data))
        assertEquals(4, fake.requests.count { it.startsWith("PATCH") }) // 1000+1000+1000+500
        assertEquals(1, fake.requests.count { it.endsWith("/finish") })
        assertTrue(fake.proofFailures.isEmpty())
        assertEquals(1, fake.nonceRejections) // the very first DPoP request
        // client_meta as sent
        val meta = fake.links.single()
        assertEquals("1", meta["local_id"]!!.jsonPrimitive.content)
        assertEquals("android", meta["platform"]!!.jsonPrimitive.content)
        assertEquals("original", meta["resource_role"]!!.jsonPrimitive.content)
        assertEquals("[\"Camera\"]", meta["albums"].toString())
        assertEquals("[\"${"Camera".hashCode()}\"]", meta["album_ids"].toString()) // bucket id, parallel to albums
        assertEquals("Camera".hashCode().toLong(), row.syncedAlbumId)
        assertEquals("IMG_1.jpg", meta["original_file_name"]!!.jsonPrimitive.content)
        assertEquals("Europe/Moscow", meta["time_zone"]!!.jsonPrimitive.content)
        assertEquals("false", meta["favorite"]!!.jsonPrimitive.content)
    }

    @Test
    fun `dropped connection mid-PATCH resumes from the HEAD offset`() {
        val data = addFile(2, 3000)
        // The second PATCH (offset 1000) delivers only 300 bytes, then the connection drops.
        var patches = 0
        val e = UploadEngine(client, store, object : ContentSource by content {
            override fun open(asset: AssetEntity, offset: Long): InputStream {
                if (offset == 1000L && patches++ == 0) fake.dropNextPatchAfter = 300
                return content.open(asset, offset)
            }
        }, config = UploadConfig(chunkSize = 1000))
        val summary = e.run { true }

        assertEquals(1, summary.uploaded)
        assertEquals(AssetState.DONE, store.get(2)!!.state)
        assertArrayEquals(data, serverBytes(data))
        val heads = fake.requests.count { it.startsWith("HEAD") }
        assertEquals(1, heads)
        // offsets: 0, 1000 (dropped at 1300), HEAD → 1300, 2300 → done
        assertEquals(4, fake.requests.count { it.startsWith("PATCH") })
    }

    @Test
    fun `stopped run keeps the offset and a later run resumes with the stored token`() {
        val data = addFile(3, 5000)
        val first = engine().run { fake.requests.count { it.startsWith("PATCH") } < 2 } // stop after two chunks
        assertEquals(RunOutcome.Stopped, first.outcome)
        val mid = store.get(3)!!
        assertEquals(AssetState.UPLOADING, mid.state)
        assertTrue((mid.uploadOffset ?: 0) in 1..4999)
        val token = mid.uploadToken!!

        // "Process restart": offset unknown, token kept → HEAD, no new POST /uploads.
        store.update(mid.copy(uploadOffset = null))
        val creates = fake.requests.count { it == "POST /api/v1/uploads" }
        val second = engine().run { true }
        assertEquals(1, second.uploaded)
        assertEquals(creates, fake.requests.count { it == "POST /api/v1/uploads" })
        assertEquals(token, fake.uploads.values.single().token)
        assertArrayEquals(data, serverBytes(data))
    }

    @Test
    fun `resume with a stale token re-issues instead of backing off forever`() {
        val data = addFile(30, 2500)
        engine().run { fake.requests.count { it.startsWith("PATCH") } < 1 }
        val mid = store.get(30)!!
        assertEquals(AssetState.UPLOADING, mid.state)
        // Restart with an unknown offset and a token the server no longer accepts: HEAD → 401.
        store.update(mid.copy(uploadOffset = null, uploadToken = "stale"))
        val summary = engine().run { true }
        assertEquals(1, summary.uploaded)
        assertEquals(AssetState.DONE, store.get(30)!!.state)
        assertTrue(fake.requests.any { it.startsWith("HEAD") })
        assertArrayEquals(data, serverBytes(data))
    }

    @Test
    fun `partial upload without a kept token is re-issued by POST uploads`() {
        val data = addFile(4, 2500)
        engine().run { fake.requests.count { it.startsWith("PATCH") } < 1 }
        // Lose the token (e.g. reinstall kept the DB but not the token): back to HASHED.
        val row = store.get(4)!!
        store.update(row.copy(state = AssetState.HASHED, uploadToken = null, uploadId = null, uploadOffset = null))
        val summary = engine().run { true }
        assertEquals(1, summary.uploaded)
        assertEquals(1, fake.uploads.size) // same upload id resumed
        assertArrayEquals(data, serverBytes(data))
    }

    @Test
    fun `known content is linked without transferring bytes`() {
        val data = addFile(5, 1200)
        fake.library[sha(data)] = 1201 // uploaded by someone else
        val summary = engine().run { true }
        assertEquals(1, summary.linkedKnown)
        val row = store.get(5)!!
        assertEquals(AssetState.DONE, row.state)
        // Not this device's item: `check` gave no id, `POST /uploads` an opaque negative
        // per-link handle (§6.2), which is stored as is and never used as a media id.
        assertEquals(fake.linkHandle(key.publicJwk.thumbprint(), "5"), row.mediaId)
        assertTrue(row.mediaId!! < 0)
        assertTrue(row.linked)
        // The server only linked it (client_meta not applied): album goes out as a delta;
        // favourite=false is not sent (it would reset a rating set elsewhere).
        assertNull(row.syncedAlbum)
        assertEquals(false, row.syncedFavorite)
        assertEquals(listOf(5L), store.pendingDeltas(10).map { it.localId })
        assertEquals(0, fake.requests.count { it.startsWith("PATCH") })
        assertEquals("5", fake.links.single()["local_id"]!!.jsonPrimitive.content)
    }

    @Test
    fun `edit in place is uploaded as edited and a revert is recognised without upload`() {
        val original = addFile(40, 1200)
        engine().run { true }
        val done = store.get(40)!!
        assertEquals(sha(original), done.originalSha256)
        // Edited in place (what AssetMerge produces for a content change of a DONE item).
        val edited = ByteArray(1300).also(rnd::nextBytes)
        content.files[40] = edited
        store.update(done.copy(state = AssetState.DISCOVERED, resourceRole = AssetEntity.ROLE_EDITED,
            priorSha256 = done.sha256, sha256 = null, size = null))
        engine().run { true }
        assertEquals("edited", fake.links.last()["resource_role"]!!.jsonPrimitive.content)
        val afterEdit = store.get(40)!!
        assertEquals(sha(original), afterEdit.originalSha256)
        // Reverted on the phone: same bytes as the original.
        content.files[40] = original
        store.update(afterEdit.copy(state = AssetState.DISCOVERED, resourceRole = AssetEntity.ROLE_EDITED,
            priorSha256 = afterEdit.sha256, sha256 = null, size = null))
        val uploadsBefore = fake.links.size
        engine().run { true }
        val reverted = store.get(40)!!
        assertEquals(AssetState.DONE, reverted.state)
        assertEquals(AssetEntity.ROLE_ORIGINAL, reverted.resourceRole)
        assertTrue(reverted.revertPending)
        assertEquals(uploadsBefore, fake.links.size) // nothing uploaded
        assertEquals(listOf(40L), store.pendingDeltas(10).map { it.localId })
    }

    @Test
    fun `ignored content is never uploaded`() {
        val data = addFile(6, 900)
        fake.ignored += sha(data)
        val summary = engine().run { true }
        assertEquals(1, summary.ignored)
        assertEquals(AssetState.IGNORED, store.get(6)!!.state)
        assertEquals(0, fake.requests.count { it == "POST /api/v1/uploads" })
    }

    @Test
    fun `offset mismatch, invalidated token and dropped finish are recovered`() {
        val data = addFile(7, 2200)
        fake.offsetMismatchOnce = true
        fake.dropNextFinish = true
        var armed = false
        val e = UploadEngine(client, store, object : ContentSource by content {
            override fun open(asset: AssetEntity, offset: Long): InputStream {
                if (offset == 1000L && !armed) {
                    armed = true
                    fake.invalidateUploadTokensBeforeNextPatch = true
                }
                return content.open(asset, offset)
            }
        }, config = UploadConfig(chunkSize = 1000))
        val summary = e.run { true }
        assertEquals(1, summary.uploaded)
        assertEquals(AssetState.DONE, store.get(7)!!.state)
        assertArrayEquals(data, serverBytes(data))
        assertEquals(2, fake.requests.count { it.endsWith("/finish") }) // repeated after the drop
        assertEquals(2, fake.requests.count { it == "POST /api/v1/uploads" }) // re-issued token
    }

    @Test
    fun `hash mismatch re-hashes and uploads the current content`() {
        val original = addFile(8, 1500)
        val changed = ByteArray(1500).also(rnd::nextBytes)
        content.uploadOverride[8] = changed // the file changed after hashing
        val summary = engine().run {
            // after the first failed attempt the file is consistently the new one
            if (store.get(8)?.hashMismatches == 1) content.files[8] = changed
            true
        }
        val row = store.get(8)!!
        assertEquals(AssetState.DONE, row.state)
        assertEquals(sha(changed), row.sha256)
        assertEquals(1, row.hashMismatches)
        assertTrue(fake.library.containsKey(sha(changed)))
        assertTrue(!fake.library.containsKey(sha(original)))
        assertEquals(1, summary.uploaded)
    }

    @Test
    fun `server storage full and rate limits stop the whole run`() {
        addFile(9, 100)
        addFile(10, 100)
        fake.failNextCreate = 507 to "insufficient_storage"
        val s1 = engine().run { true }
        assertTrue(s1.outcome is RunOutcome.RetryLater)
        assertEquals(1, fake.requests.count { it == "POST /api/v1/uploads" })

        fake.failNextCreate = 429 to "rate_limited"
        fake.retryAfterSeconds = 7
        val s2 = engine().run { true }
        assertEquals(RunOutcome.RetryLater(7000, "rate limited"), s2.outcome)
    }

    @Test
    fun `permanent errors fail only that item`() {
        addFile(11, 100)
        addFile(12, 100)
        fake.failNextCreate = 413 to "upload_size_exceeded"
        val s = engine().run { true }
        assertEquals(RunOutcome.Completed, s.outcome)
        assertEquals(AssetState.FAILED, store.get(11)!!.state)
        assertTrue(store.get(11)!!.lastError!!.contains("upload_size_exceeded"))
        assertEquals(AssetState.DONE, store.get(12)!!.state)
    }

    @Test
    fun `a vanished file backs off without stopping the run`() {
        addFile(13, 100)
        addFile(14, 100)
        content.files.remove(13)
        val s = engine().run { true }
        assertEquals(RunOutcome.Completed, s.outcome)
        val gone = store.get(13)!!
        assertEquals(AssetState.DISCOVERED, gone.state)
        assertEquals(1, gone.attempts)
        assertTrue(gone.nextAttemptAt > System.currentTimeMillis())
        assertEquals(AssetState.DONE, store.get(14)!!.state)
    }

    @Test
    fun `nonce rotation mid-run is absorbed`() {
        addFile(15, 100)
        addFile(16, 100)
        var rotated = false
        engine().run {
            if (!rotated && store.get(15)?.state == AssetState.DONE) {
                rotated = true
                fake.rotateNonce()
            }
            true
        }
        assertEquals(AssetState.DONE, store.get(16)!!.state)
        assertTrue(fake.nonceRejections >= 2)
        assertTrue(fake.proofFailures.isEmpty())
    }

    @Test
    fun `revoked device propagates out of the run`() {
        addFile(17, 100)
        fake.revoked += key.publicJwk.thumbprint()
        assertThrows(DeviceRevokedException::class.java) { engine().run { true } }
    }

    @Test
    fun `known answers without media_id are tolerated`() {
        val data = addFile(30, 500)
        fake.library[sha(data)] = 4000
        fake.omitHandles = true
        val s = engine().run { true }
        assertEquals(1, s.linkedKnown)
        val row = store.get(30)!!
        assertEquals(AssetState.DONE, row.state)
        assertTrue(row.linked)
        assertNull(row.mediaId)
    }

    @Test
    fun `finish answered duplicate keeps the opaque handle`() {
        val data = addFile(31, 2500)
        var injected = false
        val s = engine().run {
            // Someone else's upload of the same bytes finishes while ours is in flight.
            if (!injected && store.get(31)?.state == AssetState.UPLOADING) {
                injected = true
                fake.library[sha(data)] = 4100
            }
            true
        }
        assertEquals(1, s.uploaded)
        val row = store.get(31)!!
        assertEquals(AssetState.DONE, row.state)
        assertEquals(fake.linkHandle(key.publicJwk.thumbprint(), "31"), row.mediaId)
        assertTrue(row.mediaId!! < 0)
        // Only linked: album and favourite go out as deltas.
        assertNull(row.syncedAlbum)
        assertEquals(listOf(31L), store.pendingDeltas(10).map { it.localId })
    }

    @Test
    fun `abandoned uploads are discarded on the server`() {
        val data = addFile(32, 2500)
        engine().run { store.get(32)?.uploadOffset == null } // stop after the first chunk
        val row = store.get(32)!!
        assertEquals(AssetState.UPLOADING, row.state)
        // The folder gets excluded: the scanner drops the upload and queues the discard.
        store.update(row.copy(state = AssetState.EXCLUDED, uploadId = null, uploadToken = null, uploadOffset = null))
        store.addDiscard(PendingDiscard(row.uploadId!!, row.uploadToken!!))
        store.addDiscard(PendingDiscard(12345, "unknown")) // gone already: 401, dropped too
        engine().run { true }
        assertEquals(listOf(row.uploadId), fake.discardedUploads)
        assertTrue(store.discards.isEmpty())
        assertTrue(fake.uploads.values.none { it.sha256 == sha(data) })
    }

    @Test
    fun `a discard that cannot reach the server is kept for the next run`() {
        store.addDiscard(PendingDiscard(901, "t"))
        fake.failNext["DELETE /uploads/901"] = 503 to "service_unavailable"
        fake.retryAfterSeconds = 120
        val s = engine().run { true }
        assertEquals(RunOutcome.RetryLater(120_000, "server unavailable"), s.outcome)
        assertEquals(1, store.discards.size)
    }

    @Test
    fun `an exclusion during the transfer cancels it without being overwritten`() {
        addFile(33, 3500)
        var cancelled = false
        engine().run {
            val r = store.get(33)
            if (!cancelled && r?.state == AssetState.UPLOADING && (r.uploadOffset ?: 0) > 0) {
                cancelled = true
                store.update(r.copy(state = AssetState.EXCLUDED, uploadId = null, uploadToken = null))
            }
            true
        }
        assertEquals(AssetState.EXCLUDED, store.get(33)!!.state)
        assertEquals(0, fake.requests.count { it.endsWith("/finish") })
    }

    @Test
    fun `503 with Retry-After from the global limits stops the run for that long`() {
        addFile(34, 2500)
        fake.failNext["POST /uploads/check"] = 503 to "service_unavailable"
        fake.retryAfterSeconds = 90
        assertEquals(RunOutcome.RetryLater(90_000, "server unavailable"), engine().run { true }.outcome)

        // ... and on an Upload-Token route (bodiless HEAD included).
        fake.failNext["PATCH /uploads/901"] = 429 to "rate_limited"
        fake.retryAfterSeconds = 33
        assertEquals(RunOutcome.RetryLater(33_000, "rate limited"), engine().run { true }.outcome)
        assertEquals(AssetState.UPLOADING, store.get(34)!!.state)
        assertEquals(RunOutcome.Completed, engine().run { true }.outcome)
        assertEquals(AssetState.DONE, store.get(34)!!.state)
    }

    @Test
    fun `a role that no longer allows uploads stops the run instead of failing every item`() {
        addFile(35, 100)
        addFile(36, 100)
        fake.failNextCreate = 403 to "forbidden"
        val s = engine().run { true }
        assertTrue(s.outcome is RunOutcome.RetryLater)
        assertEquals(1, fake.requests.count { it == "POST /api/v1/uploads" })
        assertEquals(0, store.get(36)!!.attempts)
    }

    @Test
    fun `an id whose old link is not moved yet is not linked to other content`() {
        val data = addFile(37, 100)
        fake.library[sha(data)] = 4200
        // After a rebuild, item 99 used to be 37 on the server; its re-key is still pending.
        store.update(asset(99).copy(state = AssetState.DONE, linked = true, replacesLocalId = 37))
        engine().run { true }
        val row = store.get(37)!!
        assertEquals(AssetState.READY, row.state)
        assertTrue(row.nextAttemptAt > System.currentTimeMillis())
        assertEquals(0, fake.requests.count { it == "POST /api/v1/uploads" })
        // Once the re-key went through, it links normally.
        store.update(store.get(99)!!.copy(replacesLocalId = null))
        store.update(row.copy(nextAttemptAt = 0))
        engine().run { true }
        assertEquals(AssetState.DONE, store.get(37)!!.state)
    }

    @Test
    fun `an item's own uploads wait until its re-key went through`() {
        val data = addFile(39, 100)
        store.update(store.get(39)!!.copy(replacesLocalId = 7))
        engine().run { true }
        assertEquals(AssetState.READY, store.get(39)!!.state)
        assertEquals(0, fake.requests.count { it == "POST /api/v1/uploads" })
        assertTrue(fake.uploads.values.none { it.sha256 == sha(data) })
    }

    @Test
    fun `revoked upload token and device stop the run`() {
        addFile(38, 2500)
        engine().run { store.get(38)?.uploadOffset == null }
        fake.invalidateUploadTokensBeforeNextPatch = true
        fake.revoked += key.publicJwk.thumbprint()
        // 401 upload_token_invalid → POST /uploads for a fresh token → device_revoked.
        assertThrows(DeviceRevokedException::class.java) { engine().run { true } }
        assertEquals(2, fake.requests.count { it == "POST /api/v1/uploads" })
    }

    @Test
    fun `backoff grows exponentially and is capped`() {
        val r = Random(3)
        assertTrue(UploadEngine.backoffMillis(1, r) in 48_000L..72_000L)
        assertTrue(UploadEngine.backoffMillis(3, r) in 192_000L..288_000L)
        assertTrue(UploadEngine.backoffMillis(30, r) <= (6 * 3600_000L * 1.2).toLong())
    }
}

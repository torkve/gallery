package org.gallery.android.core.sync

import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import kotlinx.serialization.json.buildJsonObject
import org.gallery.android.core.api.ApiException
import org.gallery.android.core.api.AssetDelta
import org.gallery.android.core.api.GalleryClient
import org.gallery.android.core.api.SyncRules
import org.gallery.android.core.pairing.ServerOrigin
import org.gallery.android.core.upload.MemoryStore
import org.gallery.android.core.upload.asset
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import org.gallery.android.testing.FakeGalleryServer
import org.gallery.android.testing.SoftwareDeviceKey
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import kotlin.random.Random

/**
 * [DeltaSync] against [FakeGalleryServer], which implements the final `/sync/assets`
 * semantics (PROTOCOL.md §7.2): per-item `rejected` outcomes with a `reason`, the cursor
 * stored only when nothing was rejected, no `media_id` for merely linked items.
 */
class DeltaSyncProtocolTest {
    private lateinit var fake: FakeGalleryServer
    private lateinit var client: GalleryClient
    private val key = SoftwareDeviceKey()
    private val store = MemoryStore()
    private var now = 1_000_000_000L

    @Before
    fun setUp() {
        fake = FakeGalleryServer().start()
        fake.registerDevice(key.publicJwk)
        client = GalleryClient(ServerOrigin.parse(fake.origin, allowHttp = true), key, GalleryClient.defaultHttpClient())
    }

    @After
    fun tearDown() = fake.stop()

    private fun sync() = DeltaSync(client, store, clock = { now }, random = Random(1))

    private fun rules(propagate: Boolean = false, cap: Int = 50) = SyncRules(propagateDeletions = propagate, maxDeletionsPerCall = cap)

    private fun serverRules(propagate: Boolean, cap: Int) {
        fake.syncRules = buildJsonObject {
            put("album_tag_root", "Albums"); put("favorite", "rating5"); put("upload_hidden", false)
            put("screenshots", "include"); put("propagate_deletions", propagate); put("max_deletions_per_call", cap)
        }
    }

    /** A linked item: [owned] = created by this device's upload, else merely linked known content. */
    private fun linked(id: Long, owned: Boolean = true, bucket: String = "Camera"): AssetEntity {
        fake.assetLinks[id.toString()] = FakeGalleryServer.Link(mediaId = 5000 + id, owned = owned)
        return asset(id, bucket).copy(state = AssetState.DONE, linked = true, syncedAlbum = bucket,
            syncedAlbumId = bucket.hashCode().toLong(), syncedFavorite = false)
            .also { store.update(it) }
    }

    private fun results(call: Int = fake.syncCalls.lastIndex) = fake.syncCalls[call]["assets"]!!.jsonArray

    @Test
    fun `not_owner on a merely linked item acknowledges what was sent and does not hold the cursor`() {
        val a = linked(1, owned = false)
        store.update(a.copy(favorite = true, bucketName = "Дача", bucketId = 77, revertPending = true))
        val s = sync().run(rules(), userAllowsDeletions = false, cursor = "ms:1")
        assertEquals(1, s.sent)
        val d = results().single().jsonObject
        assertEquals("false", d["edited"]!!.jsonPrimitive.content)
        assertEquals(listOf("77"), d["album_ids"]!!.jsonArray.map { it.jsonPrimitive.content })
        // The link's own fields were applied, the creator-only `edited` refused for good.
        val row = store.get(1)!!
        assertEquals(true, row.syncedFavorite)
        assertEquals("Дача", row.syncedAlbum)
        assertEquals(77L, row.syncedAlbumId)
        assertFalse(row.revertPending)
        assertTrue(store.pendingDeltas(10).isEmpty())
        assertTrue(s.rejected.isEmpty())
        assertEquals(true, s.cursorStored)
        assertEquals("ms:1", fake.storedCursor)
        assertEquals(listOf("Дача"), fake.assetLinks["1"]!!.albums)
    }

    @Test
    fun `deletions over the server cap stay pending and the cursor is not stored`() {
        serverRules(propagate = true, cap = 1)
        (1L..3L).forEach { store.update(linked(it).copy(deletedLocally = true)) }
        // The client still has a stale, higher cap: all three go in one call.
        val s = sync().run(rules(propagate = true, cap = 5), true, "ms:2")
        assertEquals(1, fake.syncCalls.size)
        assertEquals(3, s.deletionsSent)
        assertEquals(2, s.deferred)
        assertNull(store.get(1)) // trashed and forgotten
        assertNotNull(store.get(2))
        assertNotNull(store.get(3))
        assertEquals(false, s.cursorStored)
        assertNull(fake.storedCursor)

        // Next run (with the refreshed cap): one per call, everything done, cursor stored.
        val s2 = sync().run(rules(propagate = true, cap = 1), true, "ms:3")
        assertEquals(2, s2.deletionsSent)
        assertNull(store.get(2))
        assertNull(store.get(3))
        assertEquals(setOf(5002L, 5003L, 5001L), fake.trashed)
        assertEquals("ms:3", fake.storedCursor)
        // Only the last call carried the cursor.
        assertNull(fake.syncCalls[1]["cursor"]?.jsonPrimitive?.contentOrNullSafe())
        assertEquals("ms:3", fake.syncCalls[2]["cursor"]!!.jsonPrimitive.content)
    }

    @Test
    fun `an unknown outcome keeps the item pending and it is sent again`() {
        store.update(linked(1).copy(deletedLocally = true))
        serverRules(propagate = true, cap = 50)
        fake.forcedOutcome["1"] = "postponed"
        val s = sync().run(rules(propagate = true), true, null)
        assertEquals(1, s.unknown)
        assertEquals(listOf(1L), store.pendingDeltas(10).map { it.localId })
        fake.forcedOutcome.clear()
        sync().run(rules(propagate = true), true, null)
        assertEquals(2, fake.syncCalls.size)
        assertNull(store.get(1))
    }

    @Test
    fun `invalid and rekey_conflict are reported and backed off, not retried in a loop`() {
        // rekey_conflict: both ids linked to different media.
        linked(10)
        store.update(linked(11).copy(replacesLocalId = 10, favorite = true))
        fake.assetLinks["11"] = FakeGalleryServer.Link(mediaId = 9999, owned = true)
        // invalid: the client cannot build a malformed item, so the server is told to say so.
        store.update(linked(12).copy(favorite = true))
        fake.forcedOutcome["12"] = "rejected:invalid"
        val s = sync().run(rules(), false, "ms:4")
        assertEquals(setOf(11L, 12L), s.rejected.map { it.localId }.toSet())
        assertEquals("rekey_conflict", s.rejected.single { it.localId == 11L }.reason)
        assertEquals("invalid", s.rejected.single { it.localId == 12L }.reason)
        assertEquals(false, s.cursorStored) // a rejection holds the server cursor back
        val r11 = store.get(11)!!
        assertEquals("rekey_conflict", r11.deltaError)
        assertEquals(10L, r11.replacesLocalId) // retried later: an earlier re-key may free the id
        assertTrue(r11.deltaNextAt > now)

        // An immediate second run sends nothing for them and withholds the cursor.
        val calls = fake.syncCalls.size
        val s2 = sync().run(rules(), false, "ms:5")
        assertEquals(0, s2.sent)
        assertEquals(calls, fake.syncCalls.size)

        // After the back-off they are sent again.
        fake.assetLinks.remove("11")
        fake.forcedOutcome.clear()
        now += 7 * 3_600_000L
        val s3 = sync().run(rules(), false, "ms:6")
        assertEquals(2, s3.sent)
        assertTrue(store.pendingDeltas(10).isEmpty())
        assertEquals("ms:6", fake.storedCursor)
        assertEquals(0, store.get(11)!!.deltaAttempts)
    }

    @Test
    fun `a rejection in an earlier call of the run keeps the cursor off the last call`() {
        (1L..3L).forEach { store.update(linked(it).copy(favorite = true)) }
        fake.forcedOutcome["1"] = "rejected:invalid"
        // Three calls of one asset each (via the deletion cap trick: plan with maxAssets = 1 is internal,
        // so force batching by deletions instead).
        serverRules(propagate = true, cap = 1)
        (11L..12L).forEach { store.update(linked(it).copy(deletedLocally = true)) }
        sync().run(rules(propagate = true, cap = 1), true, "ms:10")
        assertTrue(fake.syncCalls.size >= 2)
        assertTrue(fake.syncCalls.none { it.containsKey("cursor") })
        assertNull(fake.storedCursor)
    }

    @Test
    fun `a persistent rekey_conflict gives up the re-key and re-links the item`() {
        linked(10)
        store.update(linked(11).copy(replacesLocalId = 10, favorite = true, sha256 = "a".repeat(64), size = 10))
        fake.assetLinks["11"] = FakeGalleryServer.Link(mediaId = 9999, owned = true)
        repeat(DeltaSync.REKEY_ATTEMPTS) {
            sync().run(rules(), false, null)
            now += 7 * 3_600_000L
        }
        val row = store.get(11)!!
        assertNull(row.replacesLocalId) // no longer blocks uploads under id 10
        // Not sent under 11 (linked to other media): re-linked to its own content instead.
        assertFalse(row.linked)
        assertEquals(AssetState.HASHED, row.state)
        assertTrue(fake.syncCalls.all { c -> c["assets"]!!.jsonArray.all { it.jsonObject.containsKey("replaces_local_id") } })
        assertEquals(null, fake.assetLinks["11"]!!.favorite) // media 9999 untouched
        assertEquals(5010L, fake.assetLinks["10"]!!.mediaId) // the old link was left alone
    }

    @Test
    fun `a deletion whose re-key keeps conflicting is forgotten`() {
        serverRules(propagate = true, cap = 50)
        linked(10)
        store.update(linked(11).copy(replacesLocalId = 10, deletedLocally = true))
        fake.assetLinks["11"] = FakeGalleryServer.Link(mediaId = 9999, owned = true)
        repeat(DeltaSync.REKEY_ATTEMPTS) {
            sync().run(rules(propagate = true), true, null)
            now += 7 * 3_600_000L
        }
        assertNull(store.get(11))
        assertTrue(9999L !in fake.trashed && 5010L !in fake.trashed)
    }

    @Test
    fun `a conflict that a pending re-key of the chain may resolve is not given up`() {
        // 11 replaces 10, but 11 is still linked until 12 (replacing 11) moves it away; 12 backs off.
        linked(10)
        fake.assetLinks["11"] = FakeGalleryServer.Link(mediaId = 9999, owned = true)
        store.update(linked(11).copy(replacesLocalId = 10, favorite = true))
        store.update(linked(12).copy(replacesLocalId = 11, deltaNextAt = Long.MAX_VALUE, deltaAttempts = 1))
        fake.assetLinks.remove("12")
        repeat(DeltaSync.REKEY_ATTEMPTS + 1) {
            sync().run(rules(), false, null)
            now += 7 * 3_600_000L
        }
        assertEquals(10L, store.get(11)!!.replacesLocalId)
        assertTrue(store.get(11)!!.linked)
    }

    @Test
    fun `with nothing to send a new cursor goes out alone, once`() {
        linked(1) // in sync
        val s = sync().run(rules(), false, "ms:20", storedCursor = "ms:19")
        assertEquals(1, fake.syncCalls.size)
        assertEquals(0, fake.syncCalls.single()["assets"]!!.jsonArray.size)
        assertEquals("ms:20", s.serverCursor)
        assertEquals("ms:20", fake.storedCursor)
        sync().run(rules(), false, "ms:20", storedCursor = "ms:20")
        assertEquals(1, fake.syncCalls.size)
        // Held back while something waits in a back-off.
        store.update(store.get(1)!!.copy(favorite = true, deltaNextAt = now + 60_000))
        sync().run(rules(), false, "ms:21", storedCursor = "ms:20")
        assertEquals(1, fake.syncCalls.size)
    }

    @Test
    fun `a pending item in back-off keeps the cursor out of the call`() {
        store.update(linked(1).copy(favorite = true, deltaNextAt = now + 60_000, deltaAttempts = 1))
        store.update(linked(2).copy(favorite = true))
        val s = sync().run(rules(), false, "ms:7")
        assertEquals(1, s.sent)
        assertNull(s.cursorStored)
        assertNull(fake.storedCursor)
        assertFalse(fake.syncCalls.single().containsKey("cursor"))
    }

    @Test
    fun `re-keys move links in dependency order and are acknowledged`() {
        // MediaStore rebuild with re-used ids: A was 20 and is now 21, B was 21 and is now 22.
        fake.assetLinks["20"] = FakeGalleryServer.Link(5020, owned = true)
        fake.assetLinks["21"] = FakeGalleryServer.Link(5021, owned = true)
        store.update(asset(22).copy(state = AssetState.DONE, linked = true, syncedAlbum = "Camera",
            syncedAlbumId = "Camera".hashCode().toLong(), syncedFavorite = false, replacesLocalId = 21))
        store.update(asset(21).copy(state = AssetState.DONE, linked = true, syncedAlbum = "Camera",
            syncedAlbumId = "Camera".hashCode().toLong(), syncedFavorite = false, replacesLocalId = 20))
        val s = sync().run(rules(), false, "ms:8")
        assertEquals(2, s.applied)
        val order = results().map { it.jsonObject["local_id"]!!.jsonPrimitive.content }
        assertEquals(listOf("22", "21"), order) // 21's link moves to 22 before 20's moves into 21
        assertEquals(5021L, fake.assetLinks["22"]!!.mediaId)
        assertEquals(5020L, fake.assetLinks["21"]!!.mediaId)
        assertNull(fake.assetLinks["20"])
        assertNull(store.get(21)!!.replacesLocalId)
        assertNull(store.get(22)!!.replacesLocalId)
        assertTrue(store.pendingDeltas(10).isEmpty())
    }

    @Test
    fun `results without media_id are handled`() {
        linked(1, owned = false)
        store.update(store.get(1)!!.copy(favorite = true))
        sync().run(rules(), false, null)
        assertTrue(store.pendingDeltas(10).isEmpty())
        assertEquals(5001L, fake.assetLinks["1"]!!.mediaId)
    }

    @Test
    fun `a busy server fails the call with its Retry-After and leaves everything pending`() {
        store.update(linked(1).copy(favorite = true))
        fake.failNext["POST /sync/assets"] = 503 to "service_unavailable"
        fake.retryAfterSeconds = 42
        val e = runCatching { sync().run(rules(), false, "ms:9") }.exceptionOrNull() as ApiException
        assertEquals(503, e.status)
        assertEquals(42L, e.retryAfterSeconds)
        assertEquals(listOf(1L), store.pendingDeltas(10).map { it.localId })
    }

    @Test
    fun `planner orders chained re-keys and leaves cycles at the end`() {
        val deltas = listOf(
            AssetDelta("2", replacesLocalId = "3"),
            AssetDelta("1", replacesLocalId = "2"),
            AssetDelta("x", favorite = true),
            AssetDelta("7", replacesLocalId = "8"),
            AssetDelta("8", replacesLocalId = "7"),
        )
        val ordered = DeltaPlanner.orderRekeys(deltas).map { it.localId }
        assertEquals(listOf("1", "2", "x", "7", "8"), ordered)
    }

    private fun kotlinx.serialization.json.JsonPrimitive.contentOrNullSafe(): String? = if (isString) content else null
}

package org.gallery.android.core.sync

import org.gallery.android.core.api.ApiException
import org.gallery.android.core.api.AssetDelta
import org.gallery.android.core.api.AssetResult
import org.gallery.android.core.api.ChunkSource
import org.gallery.android.core.api.CreateUploadRequest
import org.gallery.android.core.api.CreateUploadResult
import org.gallery.android.core.api.FinishUploadResponse
import org.gallery.android.core.api.GalleryApi
import org.gallery.android.core.api.SyncAssetsRequest
import org.gallery.android.core.api.SyncAssetsResponse
import org.gallery.android.core.api.SyncRules
import org.gallery.android.core.api.SyncStateResponse
import org.gallery.android.core.api.UploadCheckItem
import org.gallery.android.core.api.UploadCheckResult
import org.gallery.android.core.upload.MemoryStore
import org.gallery.android.core.upload.asset
import org.gallery.android.data.AssetState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class DeltaSyncTest {
    private class FakeApi(val result: (AssetDelta) -> AssetResult = { AssetResult(it.localId, "applied") }) : GalleryApi {
        constructor(outcome: String) : this({ AssetResult(it.localId, outcome) })

        val calls = ArrayList<SyncAssetsRequest>()
        var wholeCallError: ApiException? = null
        override fun syncAssets(request: SyncAssetsRequest): SyncAssetsResponse {
            wholeCallError?.let { throw it }
            calls += request
            return SyncAssetsResponse(request.assets.map(result), request.cursor)
        }
        override fun discardUpload(id: Long, uploadToken: String) = error("unused")
        override fun revokeSelf() = error("unused")
        override fun checkUploads(items: List<UploadCheckItem>): List<UploadCheckResult> = error("unused")
        override fun createUpload(request: CreateUploadRequest): CreateUploadResult = error("unused")
        override fun uploadOffset(id: Long, uploadToken: String): Long = error("unused")
        override fun appendUpload(id: Long, uploadToken: String, offset: Long, chunk: ChunkSource): Long = error("unused")
        override fun finishUpload(id: Long, uploadToken: String): FinishUploadResponse = error("unused")
        override fun syncState(): SyncStateResponse = error("unused")
    }

    private fun linked(id: Long, bucket: String = "Camera", fav: Boolean? = false) =
        asset(id, bucket, fav).copy(state = AssetState.DONE, linked = true, syncedAlbum = bucket,
            syncedAlbumId = bucket.hashCode().toLong(), syncedFavorite = fav)

    private val rulesNoDeletes = SyncRules(propagateDeletions = false, maxDeletionsPerCall = 50)
    private val rulesDeletes = SyncRules(propagateDeletions = true, maxDeletionsPerCall = 2)

    @Test
    fun `album and favourite changes of linked items are sent and acknowledged`() {
        val store = MemoryStore()
        store.update(linked(1).copy(bucketName = "Дача"))
        store.update(linked(2).copy(favorite = true))
        store.update(linked(3)) // unchanged
        store.update(asset(4).copy(bucketName = "Elsewhere")) // not linked: never sent
        val api = FakeApi()
        val s = DeltaSync(api, store).run(rulesNoDeletes, userAllowsDeletions = true, cursor = "c1")
        assertEquals(2, s.sent)
        val sent = api.calls.single()
        assertEquals("c1", sent.cursor)
        assertEquals(AssetDelta("1", albums = listOf("Дача"), albumIds = listOf("Camera".hashCode().toString())), sent.assets[0])
        assertEquals(AssetDelta("2", favorite = true), sent.assets[1])
        assertEquals("Дача", store.get(1)!!.syncedAlbum)
        assertEquals(true, store.get(2)!!.syncedFavorite)
        assertTrue(store.pendingDeltas(10).isEmpty())
    }

    @Test
    fun `a reverted edit is sent as edited false once`() {
        val store = MemoryStore()
        store.update(linked(1).copy(revertPending = true))
        val api = FakeApi()
        DeltaSync(api, store).run(rulesNoDeletes, false, null)
        assertEquals(AssetDelta("1", edited = false), api.calls.single().assets.single())
        assertEquals(false, store.get(1)!!.revertPending)
        assertTrue(store.pendingDeltas(10).isEmpty())
    }

    @Test
    fun `deletions are never sent unless both server and user allow them`() {
        for ((rules, user) in listOf(rulesNoDeletes to true, rulesDeletes to false)) {
            val store = MemoryStore()
            store.update(linked(1).copy(deletedLocally = true))
            val api = FakeApi()
            DeltaSync(api, store).run(rules, user, null)
            assertTrue(api.calls.isEmpty())
            assertNull(store.get(1)) // forgotten locally, server untouched
        }
    }

    @Test
    fun `deletions respect the per-call cap`() {
        val store = MemoryStore()
        (1L..5L).forEach { store.update(linked(it).copy(deletedLocally = true)) }
        store.update(linked(6).copy(bucketName = "New"))
        val api = FakeApi()
        val s = DeltaSync(api, store).run(rulesDeletes, true, "c")
        assertEquals(5, s.deletionsSent)
        assertTrue(api.calls.all { c -> c.assets.count { it.deleted == true } <= 2 })
        assertEquals(6, api.calls.sumOf { it.assets.size })
        assertTrue((1L..5L).all { store.get(it) == null })
    }

    @Test
    fun `not_linked items are queued for re-linking`() {
        val store = MemoryStore()
        store.update(linked(1).copy(favorite = true, sha256 = "a".repeat(64), size = 10))
        // Edited in place after upload (no hash yet, role edited).
        store.update(linked(2).copy(favorite = true, state = AssetState.DISCOVERED, resourceRole = "edited"))
        DeltaSync(FakeApi("not_linked"), store).run(rulesNoDeletes, false, null)
        val row = store.get(1)!!
        assertEquals(AssetState.HASHED, row.state)
        assertEquals(false, row.linked)
        val edited = store.get(2)!!
        assertEquals(AssetState.DISCOVERED, edited.state) // never sent to /uploads/check without a hash
        assertEquals("original", edited.resourceRole)
    }

    @Test
    fun `a failed call leaves everything pending`() {
        val store = MemoryStore()
        store.update(linked(1).copy(deletedLocally = true))
        val api = FakeApi().apply { wholeCallError = ApiException(422, "validation_failed", "bad cursor") }
        assertThrows(ApiException::class.java) { DeltaSync(api, store).run(rulesDeletes, true, null) }
        assertEquals(listOf(1L), store.pendingDeltas(10).map { it.localId })
    }

    @Test
    fun `planner splits by asset count and deletion cap`() {
        val deltas = (1..2500).map { AssetDelta(it.toString(), favorite = true) }
        assertEquals(listOf(1000, 1000, 500), DeltaPlanner.plan(deltas, maxDeletions = 0).map { it.size })
        val mixed = listOf(AssetDelta("a", deleted = true), AssetDelta("b", favorite = true), AssetDelta("c", deleted = true),
            AssetDelta("d", deleted = true))
        val batches = DeltaPlanner.plan(mixed, maxDeletions = 2)
        assertEquals(listOf(listOf("a", "b", "c"), listOf("d")), batches.map { b -> b.map { it.localId } })
        assertThrows(IllegalArgumentException::class.java) { DeltaPlanner.plan(mixed, maxDeletions = 0) }
    }
}

package org.gallery.android.core.scan

import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AssetMergeTest {
    private val now = 1_800_000_000_000L
    private val zone = CaptureZone("Europe/Moscow", 180)

    private fun row(id: Long = 1, size: Long = 100, modified: Long = 1000, addedSec: Long = now / 1000 - 10,
                    bucket: String = "Camera", path: String = "DCIM/Camera/", fav: Boolean? = false, video: Boolean = false) =
        ScannedRow(id, "external_primary", video, "IMG_$id.jpg", "image/jpeg", path, bucket.hashCode().toLong(), bucket,
            size, addedSec, modified, null, 5, fav)

    @Test
    fun `fresh item records the capture zone, old item does not`() {
        val fresh = AssetMerge.merge(null, row(), null, now, zone)!!
        assertEquals(AssetState.DISCOVERED, fresh.state)
        assertEquals("Europe/Moscow", fresh.timeZone)
        assertEquals(180, fresh.utcOffsetMin)
        val old = AssetMerge.merge(null, row(addedSec = now / 1000 - 86_400), null, now, zone)!!
        assertNull(old.timeZone)
    }

    @Test
    fun `an item found again after a MediaStore rebuild keeps its state and the id the server knows`() {
        val done = AssetMerge.merge(null, row(id = 500), null, now, zone)!!
            .copy(state = AssetState.DONE, sha256 = "a".repeat(64), size = 100, linked = true, mediaId = -77)
        assertEquals(AssetMerge.rebuildKey(done), AssetMerge.rebuildKey(row(id = 3).copy(displayName = "IMG_500.jpg")))
        assertTrue(AssetMerge.rebuildKey(done) != AssetMerge.rebuildKey(row(id = 3)))
        val moved = AssetMerge.rekey(done, 3, now)
        assertEquals(3L, moved.localId)
        assertEquals(500L, moved.replacesLocalId)
        assertEquals(AssetState.DONE, moved.state)
        assertEquals(-77L, moved.mediaId)
        // Rebuilt again before the re-key was sent: the server still knows 500.
        assertEquals(500L, AssetMerge.rekey(moved, 9, now).replacesLocalId)
        // Back to the id the server knows: nothing to move.
        assertNull(AssetMerge.rekey(moved, 500, now).replacesLocalId)
        assertNull(AssetMerge.rebuildKey(true, null, "x", 10))
        // An edited rendition in flight under the old id restarts under the new one.
        val inFlight = done.copy(state = AssetState.UPLOADING, resourceRole = AssetEntity.ROLE_EDITED,
            sha256 = "b".repeat(64), uploadId = 901, uploadToken = "t", uploadOffset = 10)
        val restarted = AssetMerge.rekey(inFlight, 4, now)
        assertEquals(AssetState.HASHED, restarted.state)
        assertNull(restarted.uploadId)
        assertNull(restarted.uploadToken)
        assertEquals(901L, AssetMerge.abandonedUpload(inFlight, restarted)!!.uploadId)
    }

    @Test
    fun `an upload dropped by exclusion or deletion is queued for discarding`() {
        val uploading = AssetMerge.merge(null, row(), null, now, zone)!!
            .copy(state = AssetState.UPLOADING, sha256 = "a".repeat(64), size = 100, uploadId = 901, uploadToken = "t")
        val excluded = AssetMerge.merge(uploading, row(), AssetEntity.EXCLUDED_FOLDER, now, zone)!!
        assertEquals(AssetState.EXCLUDED, excluded.state)
        assertEquals(901L, AssetMerge.abandonedUpload(uploading, excluded)!!.uploadId)
        assertEquals("t", AssetMerge.abandonedUpload(uploading, null)!!.token)
        val changed = AssetMerge.merge(uploading, row(size = 200), null, now, zone)!!
        assertEquals(901L, AssetMerge.abandonedUpload(uploading, changed)!!.uploadId)
        assertNull(AssetMerge.abandonedUpload(uploading, uploading.copy(uploadOffset = 50)))
    }

    @Test
    fun `unchanged row yields no write`() {
        val e = AssetMerge.merge(null, row(), null, now, zone)!!
        assertNull(AssetMerge.merge(e, row(), null, now + 5, zone))
    }

    @Test
    fun `content change of an uploaded item re-uploads it as edited`() {
        val done = AssetMerge.merge(null, row(), null, now, zone)!!
            .copy(state = AssetState.DONE, sha256 = "a".repeat(64), size = 100, linked = true)
        val m = AssetMerge.merge(done, row(size = 120, modified = 2000), null, now, zone)!!
        assertEquals(AssetState.DISCOVERED, m.state)
        assertEquals(AssetEntity.ROLE_EDITED, m.resourceRole)
        assertEquals("a".repeat(64), m.priorSha256)
        assertNull(m.sha256)
    }

    @Test
    fun `album change of an uploaded item keeps it done (delta sync handles it)`() {
        val done = AssetMerge.merge(null, row(), null, now, zone)!!
            .copy(state = AssetState.DONE, linked = true, syncedAlbum = "Camera")
        val m = AssetMerge.merge(done, row(bucket = "Дача"), null, now, zone)!!
        assertEquals(AssetState.DONE, m.state)
        assertEquals("Дача", m.bucketName)
        assertEquals("Camera", m.syncedAlbum)
    }

    @Test
    fun `exclusion follows folder, video and screenshot rules`() {
        val r = row(path = "Pictures/Screenshots/", bucket = "Screenshots")
        assertTrue(AssetMerge.isScreenshot(r.relativePath, r.bucketName))
        assertEquals(AssetEntity.EXCLUDED_SCREENSHOT, AssetMerge.exclusion(r, true, screenshotsExcluded = true, videosIncluded = true))
        assertNull(AssetMerge.exclusion(r, true, screenshotsExcluded = false, videosIncluded = true))
        assertEquals(AssetEntity.EXCLUDED_FOLDER, AssetMerge.exclusion(row(), false, false, true))
        assertEquals(AssetMerge.EXCLUDED_VIDEO, AssetMerge.exclusion(row(video = true), true, false, false))

        val discovered = AssetMerge.merge(null, row(), null, now, zone)!!
        val excluded = AssetMerge.merge(discovered, row(), AssetEntity.EXCLUDED_FOLDER, now, zone)!!
        assertEquals(AssetState.EXCLUDED, excluded.state)
        val back = AssetMerge.merge(excluded, row(), null, now, zone)!!
        assertEquals(AssetState.DISCOVERED, back.state)
        // Already uploaded items are not excluded retroactively.
        val done = discovered.copy(state = AssetState.DONE)
        assertNull(AssetMerge.merge(done, row(), AssetEntity.EXCLUDED_FOLDER, now, zone))
    }

    @Test
    fun `a reappearing item is no longer marked deleted`() {
        val e = AssetMerge.merge(null, row(), null, now, zone)!!.copy(deletedLocally = true)
        assertFalse(AssetMerge.merge(e, row(), null, now, zone)!!.deletedLocally)
    }

    @Test
    fun `mass disappearance is not plausible as deletion`() {
        assertTrue(AssetMerge.deletionsPlausible(5, 10))
        assertTrue(AssetMerge.deletionsPlausible(40, 100))
        assertFalse(AssetMerge.deletionsPlausible(60, 100))
        assertFalse(AssetMerge.deletionsPlausible(1000, 1000))
    }
}

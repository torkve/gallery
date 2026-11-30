package org.gallery.android

import androidx.room.Room
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import org.gallery.android.data.GalleryDatabase
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith

/** Room queries on the device's SQLite: the retry wake-up time of backed-off items. */
@RunWith(AndroidJUnit4::class)
class AssetDaoInstrumentedTest {
    private val db = Room.inMemoryDatabaseBuilder(
        InstrumentationRegistry.getInstrumentation().targetContext, GalleryDatabase::class.java,
    ).build()
    private val dao = db.assets()

    @After
    fun close() = db.close()

    private fun asset(id: Long, state: AssetState, nextAttemptAt: Long = 0, deltaNextAt: Long = 0, linked: Boolean = false,
                      deletedLocally: Boolean = false) = AssetEntity(
        localId = id, volume = "external_primary", isVideo = false, displayName = "IMG_$id.jpg", mimeType = "image/jpeg",
        relativePath = "DCIM/Camera/", bucketId = 1, bucketName = "Camera", mediaStoreSize = 1, dateAddedSec = 1,
        dateModifiedSec = 1, dateTakenMs = null, generation = 1, favorite = null, screenshot = false, timeZone = null,
        utcOffsetMin = null, state = state, linked = linked, nextAttemptAt = nextAttemptAt, deltaNextAt = deltaNextAt,
        deletedLocally = deletedLocally, updatedAt = 1,
    )

    @Test
    fun nextRetryAtIsTheEarliestRetryOfPendingWork() {
        val now = 1_000_000L
        assertNull(dao.nextRetryAt(now))
        dao.insert(asset(1, AssetState.UPLOADING, nextAttemptAt = now + 60_000))
        dao.insert(asset(2, AssetState.HASHED, nextAttemptAt = now + 30_000))
        // Not counted: never backed off, finished/failed items, items gone from the phone.
        dao.insert(asset(3, AssetState.DISCOVERED))
        dao.insert(asset(4, AssetState.DONE, nextAttemptAt = now + 1_000, linked = true))
        dao.insert(asset(5, AssetState.FAILED, nextAttemptAt = now + 1_000))
        dao.insert(asset(6, AssetState.READY, nextAttemptAt = now + 1_000, deletedLocally = true))
        assertEquals(now + 30_000, dao.nextRetryAt(now))
        // A backed-off delta of a linked item counts too; a past one does not.
        dao.insert(asset(7, AssetState.DONE, deltaNextAt = now + 10_000, linked = true))
        dao.insert(asset(8, AssetState.DONE, deltaNextAt = now - 1, linked = true))
        assertEquals(now + 10_000, dao.nextRetryAt(now))
        // An upload that became due after the engine last looked counts (the caller floors it).
        dao.insert(asset(9, AssetState.READY, nextAttemptAt = now - 5))
        assertEquals(now - 5, dao.nextRetryAt(now))
    }

    @Test
    fun uploadsHeldBackForAPendingRekeyAreLeftOut() {
        val now = 1_000_000L
        // 10 still has to move the server link of id 11; 12 waits for its own re-key.
        dao.insert(asset(10, AssetState.DONE, linked = true).copy(replacesLocalId = 11))
        dao.insert(asset(11, AssetState.READY, nextAttemptAt = now + 15 * 60_000))
        dao.insert(asset(12, AssetState.READY, nextAttemptAt = now + 15 * 60_000).copy(replacesLocalId = 99))
        assertNull(dao.nextRetryAt(now))
        // Once the re-key went through, the waiting upload counts again.
        dao.update(dao.get(10)!!.copy(replacesLocalId = null))
        assertEquals(now + 15 * 60_000, dao.nextRetryAt(now))
    }
}

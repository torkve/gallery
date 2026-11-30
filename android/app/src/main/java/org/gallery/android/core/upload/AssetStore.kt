package org.gallery.android.core.upload

import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import java.io.IOException
import java.io.InputStream

/** Persistence the upload engine needs (Room in the app, a map in tests). */
interface AssetStore {
    /** Items in [state] whose `next_attempt_at` ≤ [now], oldest first. */
    fun due(state: AssetState, now: Long, limit: Int): List<AssetEntity>
    fun get(localId: Long): AssetEntity?
    fun update(asset: AssetEntity)
    fun delete(localId: Long)
    /**
     * Linked items whose favourite/album differ from what the server knows, that were
     * deleted, re-keyed or reverted — including those still in a delta backoff
     * ([AssetEntity.deltaNextAt]); ordered by local id.
     */
    fun pendingDeltas(limit: Int): List<AssetEntity>
    /**
     * Atomically records transfer progress, only while the row is still UPLOADING with
     * [uploadId] (not cancelled meanwhile by an exclusion or deletion). Returns whether it was.
     */
    fun updateUploadOffset(localId: Long, uploadId: Long, offset: Long?, now: Long): Boolean
    /** Whether some item still has to move the server's link of [localId] (`replaces_local_id`). */
    fun isRekeySource(localId: Long): Boolean
    /** Queues an abandoned upload for `DELETE /uploads/{id}`. */
    fun addDiscard(discard: PendingDiscard)
    fun pendingDiscards(limit: Int): List<PendingDiscard>
    fun removeDiscard(uploadId: Long)
}

/** An abandoned upload whose staged bytes the server should drop. */
data class PendingDiscard(val uploadId: Long, val token: String)

/** Access to the bytes of an item. */
interface ContentSource {
    /**
     * Opens the item's bytes positioned at [offset].
     * @throws java.io.FileNotFoundException when the item is gone.
     * @throws SecurityException when media permission was revoked.
     */
    fun open(asset: AssetEntity, offset: Long = 0): InputStream
}

/** The bytes on disk no longer match what was hashed (shorter than declared). */
class ContentChangedException(message: String) : IOException(message)

/** The item exists but cannot be opened (permission revoked for it, provider refused). */
class ContentAccessException(message: String, cause: Throwable) : IOException(message, cause)

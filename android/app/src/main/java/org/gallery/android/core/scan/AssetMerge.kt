package org.gallery.android.core.scan

import org.gallery.android.core.upload.PendingDiscard
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import java.util.Locale

/** One MediaStore row, already read from the cursor. */
data class ScannedRow(
    val localId: Long,
    val volume: String,
    val isVideo: Boolean,
    val displayName: String,
    val mimeType: String?,
    val relativePath: String?,
    val bucketId: Long?,
    val bucketName: String?,
    val size: Long,
    val dateAddedSec: Long,
    val dateModifiedSec: Long,
    val dateTakenMs: Long?,
    val generation: Long?,
    val favorite: Boolean?,
)

/** The zone to record for freshly captured items. */
data class CaptureZone(val id: String, val offsetMinutes: Int)

object AssetMerge {
    /** Items added at most this long ago are "fresh": the phone's current zone is the capture zone. */
    const val FRESH_WINDOW_MILLIS = 60 * 60 * 1000L
    const val EXCLUDED_VIDEO = "video"

    private val SCREENSHOT_HINTS = listOf("screenshot", "screen recording", "screenrecord", "screen_record", "скриншот")

    fun isScreenshot(relativePath: String?, bucketName: String?): Boolean {
        val hay = ((relativePath ?: "") + "/" + (bucketName ?: "")).lowercase(Locale.ROOT)
        return SCREENSHOT_HINTS.any { hay.contains(it) }
    }

    /** Why [row] must not be uploaded, or null. */
    fun exclusion(row: ScannedRow, bucketIncluded: Boolean, screenshotsExcluded: Boolean, videosIncluded: Boolean): String? =
        when {
            row.isVideo && !videosIncluded -> EXCLUDED_VIDEO
            !bucketIncluded -> AssetEntity.EXCLUDED_FOLDER
            screenshotsExcluded && isScreenshot(row.relativePath, row.bucketName) -> AssetEntity.EXCLUDED_SCREENSHOT
            else -> null
        }

    /**
     * Folds a scanned row into the stored entity. Returns the entity to write, or null when
     * nothing changed.
     *
     * - New rows start DISCOVERED (or EXCLUDED).
     * - Content changes (size or `DATE_MODIFIED`) restart the pipeline; an item already
     *   uploaded is then sent again as `resource_role: edited` (the original stays on the
     *   server, the edit is shown — PROTOCOL.md §6.6).
     * - Album/favourite changes of uploaded items are left for the delta sync.
     */
    fun merge(old: AssetEntity?, row: ScannedRow, exclusion: String?, now: Long, zone: CaptureZone?): AssetEntity? {
        val screenshot = isScreenshot(row.relativePath, row.bucketName)
        if (old == null) {
            val fresh = now - row.dateAddedSec * 1000 in 0..FRESH_WINDOW_MILLIS
            return AssetEntity(
                localId = row.localId, volume = row.volume, isVideo = row.isVideo, displayName = row.displayName,
                mimeType = row.mimeType, relativePath = row.relativePath, bucketId = row.bucketId,
                bucketName = row.bucketName, mediaStoreSize = row.size, dateAddedSec = row.dateAddedSec,
                dateModifiedSec = row.dateModifiedSec, dateTakenMs = row.dateTakenMs, generation = row.generation,
                favorite = row.favorite, screenshot = screenshot,
                timeZone = if (fresh) zone?.id else null, utcOffsetMin = if (fresh) zone?.offsetMinutes else null,
                state = if (exclusion != null) AssetState.EXCLUDED else AssetState.DISCOVERED,
                excludedReason = exclusion, updatedAt = now,
            )
        }
        val contentChanged = row.size != old.mediaStoreSize || row.dateModifiedSec != old.dateModifiedSec
        var e = old.copy(
            volume = row.volume, isVideo = row.isVideo, displayName = row.displayName, mimeType = row.mimeType,
            relativePath = row.relativePath, bucketId = row.bucketId, bucketName = row.bucketName,
            mediaStoreSize = row.size, dateAddedSec = row.dateAddedSec, dateModifiedSec = row.dateModifiedSec,
            dateTakenMs = row.dateTakenMs, generation = row.generation, favorite = row.favorite,
            screenshot = screenshot, deletedLocally = false,
        )
        if (contentChanged) {
            e = when (old.state) {
                AssetState.DONE -> e.copy(
                    state = AssetState.DISCOVERED, resourceRole = AssetEntity.ROLE_EDITED, priorSha256 = old.sha256,
                    sha256 = null, size = null, attempts = 0, hashMismatches = 0, nextAttemptAt = 0, lastError = null,
                )
                AssetState.HASHED, AssetState.READY, AssetState.UPLOADING, AssetState.FAILED, AssetState.IGNORED -> e.copy(
                    state = AssetState.DISCOVERED, sha256 = null, size = null, uploadId = null, uploadToken = null,
                    uploadOffset = null, uploadExpires = null, attempts = 0, hashMismatches = 0, nextAttemptAt = 0,
                    lastError = null,
                )
                AssetState.DISCOVERED, AssetState.EXCLUDED -> e
            }
        }
        if (exclusion != null && e.state in EXCLUDABLE) {
            e = e.copy(state = AssetState.EXCLUDED, excludedReason = exclusion, uploadId = null, uploadToken = null,
                uploadOffset = null, uploadExpires = null, lastError = null)
        } else if (exclusion == null && e.state == AssetState.EXCLUDED) {
            e = e.copy(state = AssetState.DISCOVERED, excludedReason = null, sha256 = null, size = null,
                attempts = 0, nextAttemptAt = 0)
        } else if (exclusion != null && e.state == AssetState.EXCLUDED && e.excludedReason != exclusion) {
            e = e.copy(excludedReason = exclusion)
        }
        return if (e == old) null else e.copy(updatedAt = now)
    }

    private val EXCLUDABLE = setOf(AssetState.DISCOVERED, AssetState.HASHED, AssetState.READY, AssetState.UPLOADING, AssetState.FAILED)

    /**
     * The upload [old] had in flight that [new] (null: the row is gone) abandoned — folder
     * excluded, file deleted or changed mid-upload — so the server can drop its staged
     * bytes (`DELETE /uploads/{id}`). Null when nothing was abandoned.
     */
    fun abandonedUpload(old: AssetEntity?, new: AssetEntity?): PendingDiscard? {
        val id = old?.uploadId ?: return null
        val token = old.uploadToken ?: return null
        return if (new == null || new.uploadId != id) PendingDiscard(id, token) else null
    }

    /**
     * Identity of a file across a MediaStore rebuild (which reassigns `_ID`s but keeps the
     * files): type, folder, name and size. Null when there is not enough to be sure.
     */
    fun rebuildKey(isVideo: Boolean, relativePath: String?, displayName: String, size: Long): String? =
        if (relativePath == null || size <= 0) null else "${if (isVideo) "v" else "i"}|$relativePath|$displayName|$size"

    fun rebuildKey(a: AssetEntity): String? = rebuildKey(a.isVideo, a.relativePath, a.displayName, a.mediaStoreSize)

    fun rebuildKey(r: ScannedRow): String? = rebuildKey(r.isVideo, r.relativePath, r.displayName, r.size)

    /**
     * A linked item found again under [newLocalId] after a MediaStore rebuild: keeps its
     * upload state and remembers the id the server's link still uses, so the next delta
     * moves the link (`replaces_local_id`, §7.2) instead of creating a second one. If an
     * earlier re-key was not sent yet, the server still knows the oldest id: keep that one.
     */
    fun rekey(retired: AssetEntity, newLocalId: Long, now: Long): AssetEntity {
        // An upload in flight (an edited rendition) was created under the old id: its finish
        // would link that id. Start it again under the new one (the caller discards it).
        val restart = retired.state in RESTARTED_ON_REKEY
        return retired.copy(
            localId = newLocalId,
            // The same id again (or back to the one the server knows): nothing to move.
            replacesLocalId = (retired.replacesLocalId ?: retired.localId).takeIf { it != newLocalId },
            state = if (!restart) retired.state else if (retired.sha256 != null && retired.size != null) AssetState.HASHED else AssetState.DISCOVERED,
            uploadId = if (restart) null else retired.uploadId,
            uploadToken = if (restart) null else retired.uploadToken,
            uploadOffset = if (restart) null else retired.uploadOffset,
            uploadExpires = if (restart) null else retired.uploadExpires,
            deltaAttempts = 0, deltaNextAt = 0, deltaError = null,
            updatedAt = now,
        )
    }

    private val RESTARTED_ON_REKEY = setOf(AssetState.READY, AssetState.UPLOADING)

    /**
     * Whether vanished items may be treated as deleted. A large share disappearing at
     * once (SD card glitch, MediaStore rebuild, permission downgrade) is held back.
     */
    fun deletionsPlausible(missing: Int, known: Int): Boolean = missing <= 20 || missing * 2 <= known
}

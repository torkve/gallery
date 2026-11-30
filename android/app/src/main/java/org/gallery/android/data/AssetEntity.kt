package org.gallery.android.data

import androidx.room.ColumnInfo
import androidx.room.Entity
import androidx.room.Index
import androidx.room.PrimaryKey
import kotlinx.serialization.Serializable

/**
 * Upload pipeline state of one MediaStore item.
 *
 * DISCOVERED → (hash) → HASHED → (`/uploads/check`) → READY | UPLOADING | IGNORED
 * READY → (`POST /uploads`) → UPLOADING | DONE; UPLOADING → (`PATCH`…, `finish`) → DONE.
 * FAILED is terminal until the user retries; EXCLUDED items are not uploaded (folder
 * selection or the server's screenshot rule) and are re-evaluated on every scan.
 */
enum class AssetState { DISCOVERED, HASHED, READY, UPLOADING, DONE, IGNORED, FAILED, EXCLUDED }

@Serializable // also kept as JSON in [RetiredAssetEntity]
@Entity(
    tableName = "assets",
    indices = [Index("state"), Index("bucket_id"), Index("updated_at"), Index("replaces_local_id")],
)
data class AssetEntity(
    /** MediaStore `_ID`; sent as `client_meta.local_id`. */
    @PrimaryKey @ColumnInfo(name = "local_id") val localId: Long,
    val volume: String,
    @ColumnInfo(name = "is_video") val isVideo: Boolean,
    @ColumnInfo(name = "display_name") val displayName: String,
    @ColumnInfo(name = "mime_type") val mimeType: String?,
    @ColumnInfo(name = "relative_path") val relativePath: String?,
    @ColumnInfo(name = "bucket_id") val bucketId: Long?,
    @ColumnInfo(name = "bucket_name") val bucketName: String?,
    /** MediaStore `SIZE` (a hint; the hashed byte count in [size] is authoritative). */
    @ColumnInfo(name = "ms_size") val mediaStoreSize: Long,
    @ColumnInfo(name = "date_added") val dateAddedSec: Long,
    @ColumnInfo(name = "date_modified") val dateModifiedSec: Long,
    @ColumnInfo(name = "date_taken_ms") val dateTakenMs: Long?,
    /** `GENERATION_MODIFIED` (API 30+). */
    val generation: Long?,
    /** `IS_FAVORITE` (API 30+), null when the platform does not know. */
    val favorite: Boolean?,
    val screenshot: Boolean,
    /** Zone recorded only for items discovered right after capture (see MediaScanner). */
    @ColumnInfo(name = "time_zone") val timeZone: String?,
    @ColumnInfo(name = "utc_offset_min") val utcOffsetMin: Int?,

    val state: AssetState,
    @ColumnInfo(name = "excluded_reason") val excludedReason: String? = null,
    /** `original`, or `edited` after the file was modified in place once uploaded. */
    @ColumnInfo(name = "resource_role") val resourceRole: String = ROLE_ORIGINAL,
    val sha256: String? = null,
    val size: Long? = null,
    /** Hash of the previously uploaded content (to recognise a touch without change). */
    @ColumnInfo(name = "prior_sha256") val priorSha256: String? = null,
    /** Hash of the uploaded original, to recognise a revert of an in-place edit. */
    @ColumnInfo(name = "original_sha256") val originalSha256: String? = null,
    /** The phone reverted an uploaded edit: `edited: false` is due in the next delta. */
    @ColumnInfo(name = "revert_pending") val revertPending: Boolean = false,
    @ColumnInfo(name = "upload_id") val uploadId: Long? = null,
    @ColumnInfo(name = "upload_token") val uploadToken: String? = null,
    @ColumnInfo(name = "upload_offset") val uploadOffset: Long? = null,
    @ColumnInfo(name = "upload_expires") val uploadExpires: String? = null,
    /**
     * What `finish`/`known` returned: the media id when this device created the item,
     * otherwise an opaque negative per-link handle (PROTOCOL.md §6.2). Informational only;
     * never sent back or used as a media id.
     */
    @ColumnInfo(name = "media_id") val mediaId: Long? = null,
    /** The server has an asset link (device, local_id) for this item. */
    val linked: Boolean = false,
    /** Album (bucket) and favourite as last told to the server. */
    @ColumnInfo(name = "synced_album") val syncedAlbum: String? = null,
    @ColumnInfo(name = "synced_favorite") val syncedFavorite: Boolean? = null,
    /** Bucket id last told to the server as `album_ids` (parallel to [syncedAlbum]). */
    @ColumnInfo(name = "synced_album_id") val syncedAlbumId: Long? = null,
    /**
     * The MediaStore id this item had before a MediaStore rebuild while the server still
     * keys its link by it: the next delta sends it as `replaces_local_id` (§7.2).
     */
    @ColumnInfo(name = "replaces_local_id") val replacesLocalId: Long? = null,
    /** Delta rejections (`invalid`, `rekey_conflict`) in a row, for the backoff. */
    @ColumnInfo(name = "delta_attempts", defaultValue = "0") val deltaAttempts: Int = 0,
    /** No delta for this item before this time (backoff after a rejection). */
    @ColumnInfo(name = "delta_next_at", defaultValue = "0") val deltaNextAt: Long = 0,
    /** Why the server last rejected this item's delta. */
    @ColumnInfo(name = "delta_error") val deltaError: String? = null,
    /** Gone from MediaStore while linked: a deletion delta may be due. */
    @ColumnInfo(name = "deleted_locally") val deletedLocally: Boolean = false,
    val attempts: Int = 0,
    @ColumnInfo(name = "hash_mismatches") val hashMismatches: Int = 0,
    @ColumnInfo(name = "next_attempt_at") val nextAttemptAt: Long = 0,
    @ColumnInfo(name = "last_error") val lastError: String? = null,
    @ColumnInfo(name = "updated_at") val updatedAt: Long,
    @ColumnInfo(name = "done_at") val doneAt: Long? = null,
) {
    companion object {
        const val ROLE_ORIGINAL = "original"
        const val ROLE_EDITED = "edited"
        const val EXCLUDED_FOLDER = "folder"
        const val EXCLUDED_SCREENSHOT = "screenshot"
    }
}

/** A MediaStore bucket (folder) and whether the user wants it backed up. */
@Entity(tableName = "buckets")
data class BucketEntity(
    @PrimaryKey @ColumnInfo(name = "bucket_id") val bucketId: Long,
    val name: String,
    @ColumnInfo(name = "relative_path") val relativePath: String?,
    val included: Boolean,
    /** The user changed [included] explicitly (otherwise the "new folders" default applies). */
    @ColumnInfo(name = "user_set") val userSet: Boolean = false,
)

/**
 * An upload the app abandoned (folder excluded, file deleted or changed mid-upload): its
 * staged bytes are discarded on the server with `DELETE /uploads/{id}` at the next run.
 */
@Entity(tableName = "upload_discards")
data class UploadDiscardEntity(
    @PrimaryKey @ColumnInfo(name = "upload_id") val uploadId: Long,
    val token: String,
    @ColumnInfo(name = "created_at") val createdAt: Long,
)

/**
 * A linked item of a volume whose MediaStore was rebuilt (ids reassigned), kept until the
 * item is found again under its new id (same [rebuildKey], see `AssetMerge.rebuildKey`) or
 * a complete scan of its type shows it is gone. While it exists, [serverLocalId] is still
 * the server's key for the item's link: no other content may be linked under it, and the
 * new row sends it as `replaces_local_id`. Persisted so that an interrupted or partial scan
 * (failed query, a media type not granted, process death) does not lose it.
 */
@Entity(tableName = "retired_assets", indices = [Index(value = ["volume", "rebuild_key"]), Index("server_local_id")])
data class RetiredAssetEntity(
    @PrimaryKey(autoGenerate = true) val id: Long = 0,
    /** The id the item had before the rebuild. */
    @ColumnInfo(name = "old_local_id") val oldLocalId: Long,
    /** The id the server's link uses: [oldLocalId], or an older one whose re-key was never sent. */
    @ColumnInfo(name = "server_local_id") val serverLocalId: Long,
    val volume: String,
    @ColumnInfo(name = "is_video") val isVideo: Boolean,
    /** Null when not unique among the retired items (never matched, released by a full scan). */
    @ColumnInfo(name = "rebuild_key") val rebuildKey: String?,
    /** The [AssetEntity] as JSON. */
    val data: String,
    @ColumnInfo(name = "retired_at", defaultValue = "0") val retiredAt: Long = 0,
)

/** One line of the run history shown in the UI. */
@Entity(tableName = "run_log", indices = [Index("at")])
data class RunLogEntity(
    @PrimaryKey(autoGenerate = true) val id: Long = 0,
    val at: Long,
    val summary: String,
    val error: Boolean,
)

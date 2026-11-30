package org.gallery.android.media

import android.content.ContentResolver
import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.MediaStore
import android.util.Log
import androidx.core.content.edit
import org.gallery.android.core.scan.AssetMerge
import org.gallery.android.core.scan.CaptureZone
import org.gallery.android.core.scan.ScannedRow
import org.gallery.android.core.upload.PendingDiscard
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.BucketEntity
import org.gallery.android.data.GalleryDatabase
import org.gallery.android.data.RetiredAssetEntity
import org.gallery.android.data.UploadDiscardEntity
import org.gallery.android.settings.UploadSettings
import java.util.TimeZone

data class ScanResult(
    val added: Int = 0,
    val changed: Int = 0,
    val deleted: Int = 0,
    /** Deletions were not inferred because too many items vanished at once. */
    val deletionsHeld: Boolean = false,
)

/**
 * Finds new and changed photos/videos cheaply:
 *
 * - API 30+: per external volume, `GENERATION_MODIFIED > last generation`; a changed
 *   `MediaStore.getVersion` (database rebuilt, ids reassigned) forces a full rescan of
 *   that volume and drops its old rows without sending deletions. Linked items found
 *   again (same folder, name and size) keep their state under the new id and remember the
 *   old one, which the next delta sends as `replaces_local_id` (PROTOCOL.md §7.2).
 * - API 26–29: `DATE_ADDED`/`DATE_MODIFIED` ≥ the last scan time (seconds, with overlap).
 *
 * Deletions are found by comparing the ids MediaStore still lists with the stored ones;
 * only with full media access (under "selected photos" everything else just looks
 * deleted) and only when the share that vanished is plausible.
 */
class MediaScanner(
    private val context: Context,
    private val db: GalleryDatabase,
    private val clock: () -> Long = System::currentTimeMillis,
) {
    private val resolver: ContentResolver = context.contentResolver
    private val prefs = context.getSharedPreferences("scan_state", Context.MODE_PRIVATE)

    fun scan(settings: UploadSettings, screenshotsExcluded: Boolean, full: Boolean): ScanResult {
        val perms = MediaPermissions.of(context)
        if (perms.access == MediaAccess.NONE) return ScanResult()
        var added = 0
        var changed = 0
        var deleted = 0
        var held = false
        val startedAtSec = clock() / 1000
        val zone = TimeZone.getDefault().let { CaptureZone(it.id, it.getOffset(clock()) / 60_000) }
        // Without full access to a type (selected photos, one type granted, volume gone) a
        // retired item may never be listed again; do not hold its old id back forever.
        db.retired().releaseOlderThan(clock() - RETIRED_MAX_AGE_MILLIS)

        for (volume in volumes()) {
            val version = mediaStoreVersion(volume)
            val storedVersion = prefs.getString("ver:$volume", null)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R && version != storedVersion) {
                if (storedVersion != null) {
                    Log.i(TAG, "MediaStore version of $volume changed; ids are not comparable, rescanning")
                    forgetVolume(volume) // also resets this volume's checkpoints
                }
                prefs.edit { putString("ver:$volume", version) }
            }
            val generationNow = generation(volume)

            val types = buildList {
                if (perms.images) add(false)
                if (perms.videos) add(true)
            }
            var allQueried = true
            for (isVideo in types) {
                // Checkpoints are per volume and media type, and advance only after a
                // successful query: a failed query or a type granted later is rescanned.
                val t = typeKey(isVideo)
                val sinceGen = if (full) -1L else prefs.getLong("gen:$volume:$t", -1L)
                val sinceSec = if (full) -1L else prefs.getLong("date:$volume:$t", -1L)
                val res = upsertRows(volume, isVideo, sinceGen, sinceSec, settings, screenshotsExcluded, zone)
                if (res == null) {
                    allQueried = false
                    continue
                }
                if (sinceGen < 0 && sinceSec < 0 && perms.access == MediaAccess.FULL) {
                    // A complete listing of this type: retired items not found again are gone.
                    val released = db.retired().release(volume, isVideo)
                    if (released > 0) Log.i(TAG, "$released retired items of $volume were not found again after the rebuild")
                }
                added += res.first
                changed += res.second
                prefs.edit {
                    if (generationNow != null) putLong("gen:$volume:$t", generationNow)
                    putLong("date:$volume:$t", startedAtSec - DATE_OVERLAP_SECONDS)
                }
            }
            if (perms.access == MediaAccess.FULL && allQueried) {
                val d = inferDeletions(volume, types)
                if (d < 0) held = true else deleted += d
            }
        }
        reevaluateExclusions(settings, screenshotsExcluded)
        return ScanResult(added, changed, deleted, held)
    }

    /** The opaque cursor sent with `/sync/assets` (MediaStore generations per volume). */
    fun cursor(): String {
        val parts = volumes().map { v ->
            val marks = listOf(false, true).joinToString(",") { isVideo ->
                val t = typeKey(isVideo)
                "$t${prefs.getLong("gen:$v:$t", prefs.getLong("date:$v:$t", -1))}"
            }
            "$v=${prefs.getString("ver:$v", "")}:$marks"
        }
        return "android-ms:1;" + parts.joinToString(";")
    }

    fun clear() = prefs.edit { clear() }

    // ---- MediaStore access ---------------------------------------------------------

    private fun volumes(): List<String> =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            MediaStore.getExternalVolumeNames(context).sorted()
        } else {
            listOf(LEGACY_VOLUME)
        }

    private fun mediaStoreVersion(volume: String): String? = when {
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.R -> MediaStore.getVersion(context, volume)
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q -> MediaStore.getVersion(context)
        else -> null
    }

    private fun generation(volume: String): Long? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) MediaStore.getGeneration(context, volume) else null

    private fun upsertRows(
        volume: String,
        isVideo: Boolean,
        sinceGen: Long,
        sinceSec: Long,
        settings: UploadSettings,
        screenshotsExcluded: Boolean,
        zone: CaptureZone,
    ): Pair<Int, Int>? {
        val uri = collection(volume, isVideo)
        val projection = buildList {
            addAll(listOf(C_ID, C_DISPLAY_NAME, C_MIME, C_SIZE, C_DATE_ADDED, C_DATE_MODIFIED, C_DATE_TAKEN, C_BUCKET_ID, C_BUCKET_NAME))
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) add(C_RELATIVE_PATH)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) addAll(listOf(C_GENERATION, C_FAVORITE))
        }.toTypedArray()
        val selection = ArrayList<String>()
        val args = ArrayList<String>()
        if (Build.VERSION.SDK_INT == Build.VERSION_CODES.Q) selection += "$C_IS_PENDING = 0"
        if (sinceGen >= 0) {
            selection += "$C_GENERATION > ?"
            args += sinceGen.toString()
        } else if (sinceSec >= 0) {
            selection += "($C_DATE_ADDED >= ? OR $C_DATE_MODIFIED >= ?)"
            args += sinceSec.toString()
            args += sinceSec.toString()
        }
        var added = 0
        var changed = 0
        val bucketCache = HashMap<Long, Boolean>()
        val cursor = query(uri, projection, selection.joinToString(" AND ").ifEmpty { null }, args.toTypedArray())
            ?: return null
        cursor.use { c ->
            val batch = ArrayList<ScannedRow>(BATCH)
            fun flush() {
                if (batch.isEmpty()) return
                db.runInTransaction {
                    val existing = db.assets().getAll(batch.map { it.localId }).associateBy { it.localId }
                    for (row in batch) {
                        val included = bucketIncluded(row, settings, bucketCache)
                        val excl = AssetMerge.exclusion(row, included, screenshotsExcluded, settings.backupVideos)
                        val old = existing[row.localId]
                        val found = if (old == null) findRetired(row) else null
                        if (found != null) {
                            val (retiredId, match) = found
                            // Found again after a MediaStore rebuild: same item, new id.
                            val base = AssetMerge.rekey(match, row.localId, clock())
                            val merged = AssetMerge.merge(base, row, excl, clock(), null) ?: base
                            AssetMerge.abandonedUpload(match, merged)?.let(::queueDiscard)
                            db.assets().insert(merged)
                            db.retired().delete(retiredId)
                            changed++
                            continue
                        }
                        val merged = AssetMerge.merge(old, row, excl, clock(), zone) ?: continue
                        AssetMerge.abandonedUpload(old, merged)?.let(::queueDiscard)
                        if (old == null) {
                            db.assets().insert(merged)
                            added++
                        } else {
                            db.assets().update(merged)
                            changed++
                        }
                    }
                }
                batch.clear()
            }
            while (c.moveToNext()) {
                readRow(c, volume, isVideo)?.let { batch += it }
                if (batch.size >= BATCH) flush()
            }
            flush()
        }
        return added to changed
    }

    private fun bucketIncluded(row: ScannedRow, settings: UploadSettings, cache: HashMap<Long, Boolean>): Boolean {
        val id = row.bucketId ?: return settings.includeNewFolders
        cache[id]?.let { return it }
        val dao = db.buckets()
        val existing = dao.get(id)
        val included = existing?.included ?: settings.includeNewFolders
        val name = row.bucketName ?: row.relativePath ?: "?"
        if (existing == null || existing.name != name) {
            dao.upsert(BucketEntity(id, name, row.relativePath, included, existing?.userSet ?: false))
        }
        cache[id] = included
        return included
    }

    private fun readRow(c: Cursor, volume: String, isVideo: Boolean): ScannedRow? {
        val id = c.getLongOrNull(C_ID) ?: return null
        val name = c.getStringOrNull(C_DISPLAY_NAME) ?: return null
        return ScannedRow(
            localId = id,
            volume = volume,
            isVideo = isVideo,
            displayName = name,
            mimeType = c.getStringOrNull(C_MIME),
            relativePath = c.getStringOrNull(C_RELATIVE_PATH),
            bucketId = c.getLongOrNull(C_BUCKET_ID),
            bucketName = c.getStringOrNull(C_BUCKET_NAME),
            size = c.getLongOrNull(C_SIZE) ?: 0,
            dateAddedSec = c.getLongOrNull(C_DATE_ADDED) ?: 0,
            dateModifiedSec = c.getLongOrNull(C_DATE_MODIFIED) ?: 0,
            dateTakenMs = c.getLongOrNull(C_DATE_TAKEN)?.takeIf { it > 0 },
            generation = c.getLongOrNull(C_GENERATION),
            favorite = c.getLongOrNull(C_FAVORITE)?.let { it != 0L },
        )
    }

    /** Marks vanished ids; returns the count, or −1 when deletions were held back. */
    private fun inferDeletions(volume: String, types: List<Boolean>): Int {
        // With only images or only videos visible (API 33+), items of the other type would
        // look deleted: only stored items of the visible types are compared.
        val present = HashSet<Long>()
        for (isVideo in types) {
            val uri = collection(volume, isVideo)
            val c = idsIncludingTrash(uri) ?: return -1
            c.use { while (it.moveToNext()) present += it.getLong(0) }
        }
        // Only stored items of the visible types count, also in the plausibility check.
        val stored = types.flatMap { db.assets().idsOnVolume(volume, it) }
        val candidates = stored.filter { it !in present }
        if (candidates.isEmpty()) return 0
        val rows = candidates.chunked(500).flatMap { db.assets().getAll(it) }
        if (rows.isEmpty()) return 0
        if (!AssetMerge.deletionsPlausible(rows.size, stored.size)) {
            Log.w(TAG, "${rows.size} of ${stored.size} items vanished from $volume; not treating them as deleted")
            return -1
        }
        db.runInTransaction {
            for (r in rows) {
                AssetMerge.abandonedUpload(r, null)?.let(::queueDiscard)
                if (r.linked) {
                    db.assets().update(r.copy(deletedLocally = true, updatedAt = clock()))
                } else {
                    db.assets().delete(r.localId)
                }
            }
        }
        return rows.size
    }

    private fun queueDiscard(d: PendingDiscard) =
        db.discards().insert(UploadDiscardEntity(d.uploadId, d.token, clock()))

    /** The retired item (MediaStore rebuild) that [row] is, if exactly one matches. */
    private fun findRetired(row: ScannedRow): Pair<Long, AssetEntity>? {
        val key = AssetMerge.rebuildKey(row) ?: return null
        val r = db.retired().byKey(row.volume, key).singleOrNull() ?: return null
        return try {
            r.id to RETIRED_JSON.decodeFromString(AssetEntity.serializer(), r.data)
        } catch (e: kotlinx.serialization.SerializationException) {
            Log.w(TAG, "unreadable retired item ${r.oldLocalId}", e)
            null
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "unreadable retired item ${r.oldLocalId}", e)
            null
        }
    }

    /**
     * Drops the volume's rows (their ids mean nothing after a rebuild), keeping the linked
     * ones as [RetiredAssetEntity] in the same transaction, to be matched by
     * [AssetMerge.rebuildKey] (ambiguous keys are never matched). Unfinished uploads of
     * unlinked items are not discarded: `POST /uploads` resumes them by content.
     */
    private fun forgetVolume(volume: String) {
        db.runInTransaction {
            val linked = ArrayList<AssetEntity>()
            for (isVideo in listOf(false, true)) {
                val ids = db.assets().idsOnVolume(volume, isVideo)
                for (chunk in ids.chunked(500)) linked += db.assets().getAll(chunk).filter { it.linked }
            }
            val keyCounts = linked.groupingBy { AssetMerge.rebuildKey(it) }.eachCount()
            db.retired().insertAll(linked.map { a ->
                val key = AssetMerge.rebuildKey(a)?.takeIf { keyCounts[it] == 1 }
                RetiredAssetEntity(oldLocalId = a.localId, serverLocalId = a.replacesLocalId ?: a.localId, volume = volume,
                    isVideo = a.isVideo, rebuildKey = key, data = RETIRED_JSON.encodeToString(AssetEntity.serializer(), a),
                    retiredAt = clock())
            })
            // Also rows already gone locally: a new item may reuse their id, and must not
            // inherit their state. Their pending deletions are dropped (never sent).
            db.assets().deleteVolume(volume)
        }
        prefs.edit {
            for (isVideo in listOf(false, true)) {
                remove("gen:$volume:${typeKey(isVideo)}")
                remove("date:$volume:${typeKey(isVideo)}")
            }
        }
    }

    private fun typeKey(isVideo: Boolean) = if (isVideo) "v" else "i"

    /**
     * Applies changed folder/video/screenshot rules to items not yet uploaded. An in-flight
     * upload of a newly excluded item is cancelled: the engine notices the changed row and
     * stops, and the server is asked to discard the staged bytes.
     */
    fun reevaluateExclusions(settings: UploadSettings, screenshotsExcluded: Boolean) {
        val buckets = db.buckets().all().associateBy { it.bucketId }
        val now = clock()
        val updates = ArrayList<AssetEntity>()
        for (a in db.assets().notUploaded()) {
            val row = ScannedRow(a.localId, a.volume, a.isVideo, a.displayName, a.mimeType, a.relativePath,
                a.bucketId, a.bucketName, a.mediaStoreSize, a.dateAddedSec, a.dateModifiedSec, a.dateTakenMs,
                a.generation, a.favorite)
            val included = a.bucketId?.let { buckets[it]?.included } ?: settings.includeNewFolders
            val excl = AssetMerge.exclusion(row, included, screenshotsExcluded, settings.backupVideos)
            AssetMerge.merge(a, row, excl, now, null)?.let {
                AssetMerge.abandonedUpload(a, it)?.let(::queueDiscard)
                updates += it
            }
        }
        if (updates.isNotEmpty()) db.assets().updateAll(updates)
    }

    /**
     * All ids of a collection. On API 30+ items in the phone's trash are included: moving a
     * photo to the trash (restorable for 30 days) is not a deletion; only when it is
     * really gone may a deletion delta be sent.
     */
    private fun idsIncludingTrash(uri: Uri): Cursor? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
            val sel = if (Build.VERSION.SDK_INT == Build.VERSION_CODES.Q) "$C_IS_PENDING = 0" else null
            return query(uri, arrayOf(C_ID), sel, emptyArray())
        }
        val args = Bundle().apply { putInt(MediaStore.QUERY_ARG_MATCH_TRASHED, MediaStore.MATCH_INCLUDE) }
        return try {
            resolver.query(uri, arrayOf(C_ID), args, null)
        } catch (e: SecurityException) {
            Log.w(TAG, "media permission missing for $uri", e)
            null
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "query failed for $uri", e)
            null
        }
    }

    private fun query(uri: Uri, projection: Array<String>, selection: String?, args: Array<String>): Cursor? = try {
        resolver.query(uri, projection, selection, args.takeIf { it.isNotEmpty() }, "$C_ID ASC")
    } catch (e: SecurityException) {
        Log.w(TAG, "media permission missing for $uri", e)
        null
    } catch (e: IllegalArgumentException) {
        Log.w(TAG, "query failed for $uri", e)
        null
    }

    private fun Cursor.getLongOrNull(column: String): Long? {
        val i = getColumnIndex(column)
        return if (i < 0 || isNull(i)) null else getLong(i)
    }

    private fun Cursor.getStringOrNull(column: String): String? {
        val i = getColumnIndex(column)
        return if (i < 0 || isNull(i)) null else getString(i)
    }

    companion object {
        private const val TAG = "MediaScanner"
        private const val RETIRED_MAX_AGE_MILLIS = 30L * 24 * 3600 * 1000
        private val RETIRED_JSON = kotlinx.serialization.json.Json { ignoreUnknownKeys = true }
        private const val BATCH = 200
        private const val DATE_OVERLAP_SECONDS = 2L
        const val LEGACY_VOLUME = "external"

        // Column names as literals: several exist only on newer API levels and are
        // added to the projection conditionally.
        private const val C_ID = "_id"
        private const val C_DISPLAY_NAME = "_display_name"
        private const val C_MIME = "mime_type"
        private const val C_SIZE = "_size"
        private const val C_DATE_ADDED = "date_added"
        private const val C_DATE_MODIFIED = "date_modified"
        private const val C_DATE_TAKEN = "datetaken"
        private const val C_BUCKET_ID = "bucket_id"
        private const val C_BUCKET_NAME = "bucket_display_name"
        private const val C_RELATIVE_PATH = "relative_path"
        private const val C_GENERATION = "generation_modified"
        private const val C_FAVORITE = "is_favorite"
        private const val C_IS_PENDING = "is_pending"

        fun collection(volume: String, isVideo: Boolean): Uri =
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                if (isVideo) MediaStore.Video.Media.getContentUri(volume) else MediaStore.Images.Media.getContentUri(volume)
            } else {
                if (isVideo) MediaStore.Video.Media.EXTERNAL_CONTENT_URI else MediaStore.Images.Media.EXTERNAL_CONTENT_URI
            }
    }
}

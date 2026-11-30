package org.gallery.android.data

import android.content.Context
import androidx.room.AutoMigration
import androidx.room.Dao
import androidx.room.Database
import androidx.room.Insert
import androidx.room.OnConflictStrategy
import androidx.room.Query
import androidx.room.Room
import androidx.room.RoomDatabase
import androidx.room.Update
import androidx.room.Upsert
import kotlinx.coroutines.flow.Flow
import org.gallery.android.core.upload.AssetStore
import org.gallery.android.core.upload.PendingDiscard

data class StateCount(val state: AssetState, val count: Int)

@Dao
interface AssetDao {
    @Query("SELECT * FROM assets WHERE state = :state AND deleted_locally = 0 AND next_attempt_at <= :now ORDER BY date_added ASC, local_id ASC LIMIT :limit")
    fun due(state: AssetState, now: Long, limit: Int): List<AssetEntity>

    @Query("SELECT * FROM assets WHERE local_id = :localId")
    fun get(localId: Long): AssetEntity?

    @Query("SELECT * FROM assets WHERE local_id IN (:ids)")
    fun getAll(ids: List<Long>): List<AssetEntity>

    @Query("SELECT local_id FROM assets WHERE volume = :volume AND is_video = :isVideo AND deleted_locally = 0")
    fun idsOnVolume(volume: String, isVideo: Boolean): List<Long>

    /** Items not yet uploaded (including in-flight ones), whose exclusion rules may have changed. */
    @Query("SELECT * FROM assets WHERE state IN ('EXCLUDED', 'DISCOVERED', 'HASHED', 'READY', 'UPLOADING', 'FAILED') AND deleted_locally = 0")
    fun notUploaded(): List<AssetEntity>

    @Insert(onConflict = OnConflictStrategy.IGNORE)
    fun insert(asset: AssetEntity): Long

    @Update
    fun update(asset: AssetEntity)

    @Update
    fun updateAll(assets: List<AssetEntity>)

    @Query("DELETE FROM assets WHERE local_id = :localId")
    fun delete(localId: Long)

    /** Every row of [volume], including items gone locally (MediaStore rebuild: ids are meaningless). */
    @Query("DELETE FROM assets WHERE volume = :volume")
    fun deleteVolume(volume: String)

    @Query(
        "SELECT * FROM assets WHERE linked = 1 AND (deleted_locally = 1 OR revert_pending = 1 " +
            "OR replaces_local_id IS NOT NULL " +
            "OR (favorite IS NOT NULL AND favorite IS NOT synced_favorite) " +
            "OR bucket_name IS NOT synced_album " +
            "OR (bucket_name IS NOT NULL AND synced_album_id IS NOT NULL AND bucket_id IS NOT synced_album_id)) " +
            "ORDER BY local_id LIMIT :limit",
    )
    fun pendingDeltas(limit: Int): List<AssetEntity>

    @Query(
        "UPDATE assets SET upload_offset = :offset, updated_at = :now " +
            "WHERE local_id = :localId AND state = 'UPLOADING' AND upload_id = :uploadId",
    )
    fun updateUploadOffset(localId: Long, uploadId: Long, offset: Long?, now: Long): Int

    /** Some item still has to move the server's link of [localId], or a retired item still owns it. */
    @Query(
        "SELECT EXISTS(SELECT 1 FROM assets WHERE replaces_local_id = :localId) " +
            "OR EXISTS(SELECT 1 FROM retired_assets WHERE server_local_id = :localId)",
    )
    fun isRekeySource(localId: Long): Boolean

    @Query("SELECT state, COUNT(*) AS count FROM assets WHERE deleted_locally = 0 GROUP BY state")
    fun stateCounts(): Flow<List<StateCount>>

    @Query("SELECT COUNT(*) FROM assets WHERE linked = 1 AND deleted_locally = 0")
    fun linkedCount(): Int

    @Query("SELECT * FROM assets WHERE deleted_locally = 0 AND state != 'EXCLUDED' ORDER BY updated_at DESC LIMIT :limit")
    fun recent(limit: Int): Flow<List<AssetEntity>>

    @Query("SELECT * FROM assets WHERE state = 'FAILED' OR (last_error IS NOT NULL AND state NOT IN ('DONE', 'EXCLUDED')) ORDER BY updated_at DESC LIMIT :limit")
    fun problems(limit: Int): Flow<List<AssetEntity>>

    @Query("UPDATE assets SET state = 'DISCOVERED', sha256 = NULL, size = NULL, attempts = 0, hash_mismatches = 0, next_attempt_at = 0, last_error = NULL WHERE state = 'FAILED'")
    fun retryFailed(): Int

    @Query("UPDATE assets SET next_attempt_at = 0 WHERE next_attempt_at > 0")
    fun clearBackoff(): Int

    /**
     * When a backed-off item is due again: an upload still to do after a transient error
     * (also one that became due after the engine last looked, hence no lower bound) or a
     * delta the server rejected (after [now]); null when there is none. Uploads held back
     * for a re-key that is still pending are left out: they can only proceed after a delta
     * pass (whose own back-off counts here) or a sweep releases the retired id, so their
     * fixed 15-minute re-check would only cause useless wake-ups.
     */
    @Query(
        "SELECT MIN(t) FROM (" +
            "SELECT a.next_attempt_at AS t FROM assets a WHERE a.state IN ('DISCOVERED', 'HASHED', 'READY', 'UPLOADING') " +
            "AND a.deleted_locally = 0 AND a.next_attempt_at > 0 " +
            "AND NOT (a.state = 'READY' AND (a.replaces_local_id IS NOT NULL " +
            "OR EXISTS(SELECT 1 FROM assets b WHERE b.replaces_local_id = a.local_id) " +
            "OR EXISTS(SELECT 1 FROM retired_assets r WHERE r.server_local_id = a.local_id))) " +
            "UNION ALL SELECT delta_next_at AS t FROM assets WHERE linked = 1 AND delta_next_at > :now)",
    )
    fun nextRetryAt(now: Long): Long?

    @Query("DELETE FROM assets")
    fun deleteAll()
}

@Dao
interface UploadDiscardDao {
    @Insert(onConflict = OnConflictStrategy.REPLACE)
    fun insert(discard: UploadDiscardEntity)

    @Query("SELECT * FROM upload_discards ORDER BY created_at LIMIT :limit")
    fun pending(limit: Int): List<UploadDiscardEntity>

    @Query("DELETE FROM upload_discards WHERE upload_id = :uploadId")
    fun delete(uploadId: Long)

    @Query("DELETE FROM upload_discards")
    fun deleteAll()
}

@Dao
interface RetiredAssetDao {
    @Insert
    fun insertAll(rows: List<RetiredAssetEntity>)

    @Query("SELECT * FROM retired_assets WHERE volume = :volume AND rebuild_key = :key")
    fun byKey(volume: String, key: String): List<RetiredAssetEntity>

    @Query("DELETE FROM retired_assets WHERE id = :id")
    fun delete(id: Long)

    /** After a complete scan of a type: whatever was not found again is gone. */
    @Query("DELETE FROM retired_assets WHERE volume = :volume AND is_video = :isVideo")
    fun release(volume: String, isVideo: Boolean): Int

    /** Retired items never seen again within the bound (partial access, unmounted volume, …). */
    @Query("DELETE FROM retired_assets WHERE retired_at < :before")
    fun releaseOlderThan(before: Long): Int

    @Query("DELETE FROM retired_assets")
    fun deleteAll()
}

@Dao
interface BucketDao {
    @Query("SELECT * FROM buckets ORDER BY name COLLATE NOCASE")
    fun observeAll(): Flow<List<BucketEntity>>

    @Query("SELECT * FROM buckets")
    fun all(): List<BucketEntity>

    @Query("SELECT * FROM buckets WHERE bucket_id = :id")
    fun get(id: Long): BucketEntity?

    @Upsert
    fun upsert(bucket: BucketEntity)

    @Query("DELETE FROM buckets")
    fun deleteAll()
}

@Dao
interface RunLogDao {
    @Insert
    fun insert(entry: RunLogEntity)

    @Query("SELECT * FROM run_log ORDER BY at DESC LIMIT :limit")
    fun recent(limit: Int): Flow<List<RunLogEntity>>

    @Query("DELETE FROM run_log WHERE id NOT IN (SELECT id FROM run_log ORDER BY at DESC LIMIT :keep)")
    fun trim(keep: Int)

    @Query("DELETE FROM run_log")
    fun deleteAll()
}

@Database(
    entities = [AssetEntity::class, BucketEntity::class, RunLogEntity::class, UploadDiscardEntity::class, RetiredAssetEntity::class],
    version = 2,
    exportSchema = true,
    // 2: album ids, re-keying (retired items), delta backoff, abandoned-upload discards (final protocol).
    autoMigrations = [AutoMigration(from = 1, to = 2)],
)
abstract class GalleryDatabase : RoomDatabase() {
    abstract fun assets(): AssetDao
    abstract fun buckets(): BucketDao
    abstract fun runLog(): RunLogDao
    abstract fun discards(): UploadDiscardDao
    abstract fun retired(): RetiredAssetDao

    /** Clears all local state (unpair). */
    fun wipe() = runInTransaction {
        assets().deleteAll()
        buckets().deleteAll()
        runLog().deleteAll()
        discards().deleteAll()
        retired().deleteAll()
    }

    companion object {
        fun open(context: Context): GalleryDatabase =
            Room.databaseBuilder(context, GalleryDatabase::class.java, "gallery.db")
                .fallbackToDestructiveMigration(dropAllTables = true)
                .build()
    }
}

/** [AssetStore] over Room. */
class RoomAssetStore(private val dao: AssetDao, private val discardDao: UploadDiscardDao) : AssetStore {
    constructor(db: GalleryDatabase) : this(db.assets(), db.discards())

    override fun due(state: AssetState, now: Long, limit: Int) = dao.due(state, now, limit)
    override fun get(localId: Long) = dao.get(localId)
    override fun update(asset: AssetEntity) = dao.update(asset)
    override fun delete(localId: Long) = dao.delete(localId)
    override fun pendingDeltas(limit: Int) = dao.pendingDeltas(limit)
    override fun updateUploadOffset(localId: Long, uploadId: Long, offset: Long?, now: Long) =
        dao.updateUploadOffset(localId, uploadId, offset, now) > 0
    override fun isRekeySource(localId: Long) = dao.isRekeySource(localId)
    override fun addDiscard(discard: PendingDiscard) =
        discardDao.insert(UploadDiscardEntity(discard.uploadId, discard.token, System.currentTimeMillis()))
    override fun pendingDiscards(limit: Int) = discardDao.pending(limit).map { PendingDiscard(it.uploadId, it.token) }
    override fun removeDiscard(uploadId: Long) = discardDao.delete(uploadId)
}

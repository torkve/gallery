package org.gallery.android.core.sync

import org.gallery.android.core.api.AssetDelta
import org.gallery.android.core.api.AssetResult
import org.gallery.android.core.api.GalleryApi
import org.gallery.android.core.api.SyncAssetsRequest
import org.gallery.android.core.api.SyncOutcomes
import org.gallery.android.core.api.SyncRules
import org.gallery.android.core.upload.AssetStore
import org.gallery.android.core.upload.UploadEngine
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import kotlin.random.Random

/** Splits deltas into `/sync/assets` calls: ≤ [maxAssets] assets and ≤ [maxDeletions] deletions each. */
object DeltaPlanner {
    const val MAX_ASSETS_PER_CALL = 1000

    fun plan(deltas: List<AssetDelta>, maxDeletions: Int, maxAssets: Int = MAX_ASSETS_PER_CALL): List<List<AssetDelta>> {
        require(maxAssets > 0)
        val batches = ArrayList<List<AssetDelta>>()
        var current = ArrayList<AssetDelta>()
        var deletions = 0
        for (d in orderRekeys(deltas)) {
            val isDeletion = d.deleted == true
            require(!isDeletion || maxDeletions > 0) { "deletions are not allowed" }
            if (current.size == maxAssets || (isDeletion && deletions == maxDeletions)) {
                batches += current
                current = ArrayList()
                deletions = 0
            }
            current += d
            if (isDeletion) deletions++
        }
        if (current.isNotEmpty()) batches += current
        return batches
    }

    /**
     * After a MediaStore rebuild new ids reuse old ones, so re-keys chain: `{X ← Y}` must
     * reach the server before `{Y ← Z}` (Y's link has to move away before Z's moves in),
     * else the second is a `rekey_conflict`. Orders every delta after the one that frees its
     * id; otherwise keeps the input order. Members of a cycle (ids swapped) keep their
     * relative order at the end — the server rejects them and they are retried later.
     */
    fun orderRekeys(deltas: List<AssetDelta>): List<AssetDelta> {
        if (deltas.none { it.replacesLocalId != null }) return deltas
        // freedBy[id] = the delta that moves the link of `id` away (its replaces_local_id).
        val freedBy = HashMap<String, Int>()
        deltas.forEachIndexed { i, d -> d.replacesLocalId?.let { freedBy.putIfAbsent(it, i) } }
        val emitted = BooleanArray(deltas.size)
        val visiting = BooleanArray(deltas.size)
        val out = ArrayList<AssetDelta>(deltas.size)
        val cyclic = ArrayList<Int>()
        // Iterative DFS: emit the delta that frees our id before us.
        for (start in deltas.indices) {
            if (emitted[start]) continue
            val chain = ArrayList<Int>()
            var i: Int? = start
            while (i != null && !emitted[i] && !visiting[i]) {
                visiting[i] = true
                chain += i
                i = freedBy[deltas[i].localId]?.takeIf { it != i }
            }
            val cycle = i != null && visiting[i] && !emitted[i]
            for (j in chain.asReversed()) {
                visiting[j] = false
                if (cycle) cyclic += j else {
                    emitted[j] = true
                    out += deltas[j]
                }
            }
            if (cycle) chain.forEach { emitted[it] = true }
        }
        cyclic.sorted().forEach { out += deltas[it] }
        return out
    }
}

/** A delta the server refused (outcome `rejected`, reason `invalid` or `rekey_conflict`). */
data class DeltaRejection(val localId: Long, val name: String, val reason: String)

data class DeltaSummary(
    val sent: Int = 0,
    val applied: Int = 0,
    val deletionsSent: Int = 0,
    val relinkNeeded: Int = 0,
    /** Refused items, now in a backoff; surfaced in the history. */
    val rejected: List<DeltaRejection> = emptyList(),
    /** Deletions over the server's per-call cap, left pending for a later call. */
    val deferred: Int = 0,
    /** Items whose result was missing or had an unknown outcome: left pending. */
    val unknown: Int = 0,
    /** Whether the server stored the cursor this run sent (null: none was sent). */
    val cursorStored: Boolean? = null,
    /** The cursor the server reported as stored by the last call of this run (null: no call). */
    val serverCursor: String? = null,
)

/**
 * Sends album/favourite changes, re-keys, reverts and deletions of linked items
 * (PROTOCOL.md §7.2). Device-scope rules:
 *
 * - only items this device uploaded or linked are ever sent;
 * - a deletion is sent only when the server's `propagate_deletions` is true **and** the
 *   user enabled it in the app; the server then only moves the item to its trash;
 * - deletions per call never exceed `max_deletions_per_call`; deletions the server still
 *   refuses with `delete_cap_exceeded` stay pending for a later call.
 *
 * Results are handled per item: `applied`/`unchanged`/`ignored` and the final
 * `rejected`+`not_owner` (the link's own fields were applied, creator-only ones never will
 * be) acknowledge what was sent; `invalid` and `rekey_conflict` back the item off and are
 * reported; an unknown outcome keeps the item pending.
 *
 * The cursor (the MediaStore position the deltas reflect) is sent only with the last call
 * of a run that carries every pending delta; the server stores it only when nothing was
 * rejected, and answers with the cursor it has stored.
 *
 * A local deletion that will not be propagated just forgets the item locally.
 */
class DeltaSync(
    private val api: GalleryApi,
    private val store: AssetStore,
    private val clock: () -> Long = System::currentTimeMillis,
    private val random: Random = Random.Default,
) {
    /**
     * @param rekeysOnly send only items with a pending `replaces_local_id` (the pass before
     *   uploads, so that re-used ids are moved before new uploads link them; no cursor).
     */
    fun run(
        rules: SyncRules,
        userAllowsDeletions: Boolean,
        cursor: String?,
        rekeysOnly: Boolean = false,
        storedCursor: String? = null,
    ): DeltaSummary {
        val propagate = rules.propagateDeletions && userAllowsDeletions && rules.maxDeletionsPerCall > 0
        val now = clock()
        val pending = store.pendingDeltas(LIMIT)
        val deltas = ArrayList<AssetDelta>()
        val byId = HashMap<String, AssetEntity>()
        // Something pending stays out of this run: the server must not store a cursor past it.
        var withheld = rekeysOnly || pending.size >= LIMIT
        for (a in pending) {
            val id = a.localId.toString()
            val replaces = a.replacesLocalId?.toString()
            if (rekeysOnly && replaces == null) continue
            if (a.deltaNextAt > now) {
                withheld = true
                continue
            }
            if (a.deletedLocally) {
                if (!propagate) {
                    store.delete(a.localId)
                    continue
                }
                deltas += AssetDelta(localId = id, replacesLocalId = replaces, deleted = true)
            } else {
                val favorite = a.favorite?.takeIf { it != a.syncedFavorite }
                // A bucket id is compared only once one was synced: items synced before album
                // ids existed are not re-sent just to add them (the server keeps its mapping).
                val albumsChanged = a.bucketName != a.syncedAlbum ||
                    (a.bucketName != null && a.syncedAlbumId != null && a.bucketId != a.syncedAlbumId)
                val albums = if (albumsChanged) listOfNotNull(a.bucketName) else null
                val albumIds = if (albumsChanged) albumIdsFor(a) else null
                val edited = if (a.revertPending) false else null
                if (favorite == null && albums == null && edited == null && replaces == null) continue
                deltas += AssetDelta(localId = id, replacesLocalId = replaces, favorite = favorite, albums = albums,
                    albumIds = albumIds, edited = edited)
            }
            byId[id] = a
        }
        if (deltas.isEmpty()) {
            // Nothing to send, nothing held back: let the server store the new position.
            if (withheld || cursor == null || cursor == storedCursor) return DeltaSummary()
            val resp = api.syncAssets(SyncAssetsRequest(cursor = cursor, assets = emptyList()))
            return DeltaSummary(cursorStored = resp.cursor == cursor, serverCursor = resp.cursor)
        }

        var sent = 0
        var applied = 0
        var deletionsSent = 0
        var relink = 0
        var deferred = 0
        var unknown = 0
        var cursorStored: Boolean? = null
        var serverCursor: String? = null
        val rejected = ArrayList<DeltaRejection>()
        val batches = DeltaPlanner.plan(deltas, rules.maxDeletionsPerCall)
        batches.forEachIndexed { index, batch ->
            // Also withheld once an earlier call of this run left something pending.
            val sendCursor = if (index == batches.lastIndex && !withheld) cursor else null
            val pendingBefore = deferred + unknown + rejected.size
            val resp = api.syncAssets(SyncAssetsRequest(cursor = sendCursor, assets = batch))
            sent += batch.size
            deletionsSent += batch.count { it.deleted == true }
            if (sendCursor != null) cursorStored = resp.cursor == sendCursor
            serverCursor = resp.cursor
            val results = HashMap<String, AssetResult>()
            resp.results.forEach { results.putIfAbsent(it.localId, it) }
            for (d in batch) {
                val a = byId[d.localId] ?: continue
                val r = results[d.localId]
                when (r?.outcome) {
                    SyncOutcomes.APPLIED, SyncOutcomes.UNCHANGED, SyncOutcomes.IGNORED -> {
                        if (r.outcome == SyncOutcomes.APPLIED) applied++
                        acknowledge(a, d)
                    }
                    SyncOutcomes.REJECTED -> when (r.reason) {
                        // Final: the link's own fields (albums, favourite, re-key) were applied;
                        // the creator-only `edited` never will be — do not resend it.
                        SyncOutcomes.REASON_NOT_OWNER -> acknowledge(a, d)
                        // Over the server's cap: unchanged locally, sent again next run.
                        SyncOutcomes.REASON_DELETE_CAP_EXCEEDED -> deferred++
                        else -> {
                            val reason = r.reason ?: "rejected"
                            rejected += DeltaRejection(a.localId, a.displayName, reason)
                            // A conflict may still resolve while a pending re-key or a retired
                            // item (MediaStore rebuild) has to move this id's link away.
                            if (reason == SyncOutcomes.REASON_REKEY_CONFLICT && a.deltaAttempts + 1 >= REKEY_ATTEMPTS &&
                                !store.isRekeySource(a.localId)
                            ) {
                                // Give up the re-key, see relink(); a deletion is just forgotten.
                                if (d.deleted == true) store.delete(a.localId) else relink(a)
                                relink++
                            } else {
                                backOff(a, reason)
                            }
                        }
                    }
                    SyncOutcomes.NOT_LINKED -> if (d.deleted == true) {
                        store.delete(a.localId)
                    } else {
                        // The server lost the link (e.g. the media was purged): check and
                        // POST /uploads again, which re-links or re-uploads as appropriate.
                        relink++
                        relink(a)
                    }
                    // Missing or unknown outcome: keep the item pending (§7.2).
                    else -> unknown++
                }
            }
            if (deferred + unknown + rejected.size > pendingBefore) withheld = true
        }
        return DeltaSummary(sent, applied, deletionsSent, relink, rejected, deferred, unknown, cursorStored, serverCursor)
    }

    private fun acknowledge(a: AssetEntity, d: AssetDelta) {
        if (d.deleted == true) {
            store.delete(a.localId)
            return
        }
        store.update(a.copy(
            syncedAlbum = if (d.albums != null) a.bucketName else a.syncedAlbum,
            syncedAlbumId = if (d.albums != null) a.bucketId.takeIf { a.bucketName != null } else a.syncedAlbumId,
            syncedFavorite = d.favorite ?: a.syncedFavorite,
            revertPending = if (d.edited == false) false else a.revertPending,
            replacesLocalId = if (d.replacesLocalId != null) null else a.replacesLocalId,
            deltaAttempts = 0, deltaNextAt = 0, deltaError = null,
            updatedAt = clock(),
        ))
    }

    /** `invalid` / `rekey_conflict`: nothing applied; retried after a growing back-off. */
    private fun backOff(a: AssetEntity, reason: String) {
        val attempts = a.deltaAttempts + 1
        store.update(a.copy(deltaAttempts = attempts, deltaNextAt = clock() + UploadEngine.backoffMillis(attempts, random),
            deltaError = reason, updatedAt = clock()))
    }

    /**
     * Forgets the server link and queues the item for `/uploads/check` + `POST /uploads`
     * again, which re-links (known content) or re-uploads it under its current id. Used for
     * `not_linked`, and to give up a re-key that kept conflicting ([REKEY_ATTEMPTS] times
     * while no pending re-key of a chain could still free the id): the new id is then linked
     * to other media, and sending this item's fields under it would change that media, so it
     * is re-linked to its own content instead (the old link stays on the server).
     */
    private fun relink(a: AssetEntity) {
        // Without a server item there is nothing an `edited` resource could attach to:
        // upload as the original again.
        store.update(a.copy(linked = false,
            state = if (a.sha256 != null && a.size != null) AssetState.HASHED else AssetState.DISCOVERED,
            resourceRole = AssetEntity.ROLE_ORIGINAL, priorSha256 = null,
            uploadId = null, uploadToken = null, uploadOffset = null,
            syncedAlbum = null, syncedAlbumId = null, syncedFavorite = null, revertPending = false,
            originalSha256 = null, replacesLocalId = null, deltaAttempts = 0, deltaNextAt = 0,
            deltaError = null, nextAttemptAt = 0, updatedAt = clock()))
    }

    companion object {
        private const val LIMIT = 20_000
        const val REKEY_ATTEMPTS = 3

        /** `album_ids` parallel to `albums`: the bucket id, when the bucket has a name and an id. */
        fun albumIdsFor(a: AssetEntity): List<String>? =
            if (a.bucketName != null && a.bucketId != null) listOf(a.bucketId.toString()) else null
    }
}

package org.gallery.android.core.upload

import org.gallery.android.core.api.ApiException
import org.gallery.android.core.api.ChunkSource
import org.gallery.android.core.api.ClientMeta
import org.gallery.android.core.api.CreateUploadRequest
import org.gallery.android.core.api.CreateUploadResult
import org.gallery.android.core.api.DeviceRevokedException
import org.gallery.android.core.api.ErrorCodes
import org.gallery.android.core.api.GalleryApi
import org.gallery.android.core.api.UploadCheckItem
import org.gallery.android.core.api.busyDelayMillis
import org.gallery.android.core.api.isServerBusy
import org.gallery.android.core.sync.DeltaSync
import org.gallery.android.core.crypto.Hashing
import org.gallery.android.core.crypto.Hex
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import java.io.FileNotFoundException
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.time.Instant
import java.time.temporal.ChronoUnit
import kotlin.random.Random

data class UploadConfig(
    /** PATCH body size (PROTOCOL.md §6.7 suggests 8–64 MiB). */
    val chunkSize: Long = 16L * 1024 * 1024,
    /** Items per `/uploads/check` call (≤ 500). */
    val checkBatch: Int = 200,
    /** Items hashed before the next check round. */
    val hashBatch: Int = 50,
    /** Consecutive transport failures on one upload without progress before giving up for now. */
    val maxTransferRetries: Int = 4,
    /** Consecutive per-item transient failures that make the whole run stop (network down). */
    val maxConsecutiveFailures: Int = 3,
    /** Hash mismatches (file keeps changing) before an item is marked failed. */
    val maxHashMismatches: Int = 3,
)

/** Progress callbacks for notifications/UI. All optional. */
interface UploadListener {
    fun onItemStarted(asset: AssetEntity) {}
    fun onBytes(asset: AssetEntity, sent: Long, total: Long) {}
    fun onItemFinished(asset: AssetEntity) {}

    companion object {
        val NONE = object : UploadListener {}
    }
}

/** Why a run ended. */
sealed interface RunOutcome {
    /** Nothing due remains. */
    data object Completed : RunOutcome

    /** [UploadEngine.run]'s `shouldContinue` returned false (constraints, worker stopped). */
    data object Stopped : RunOutcome

    /** A server- or network-wide condition: try the whole run again after [delayMillis]. */
    data class RetryLater(val delayMillis: Long, val reason: String) : RunOutcome
}

data class RunSummary(
    val hashed: Int = 0,
    val uploaded: Int = 0,
    val linkedKnown: Int = 0,
    val failed: Int = 0,
    val ignored: Int = 0,
    val bytesSent: Long = 0,
    val outcome: RunOutcome = RunOutcome.Completed,
)

/**
 * The per-asset upload state machine of PROTOCOL.md §6: hash once → `/uploads/check`
 * (batched) → `POST /uploads` → `PATCH` chunks with `HEAD` offset recovery → `finish`.
 * Every transition is persisted before the next network call, so a killed process
 * resumes where it stopped. Blocking; call it from a background thread.
 */
class UploadEngine(
    private val api: GalleryApi,
    private val store: AssetStore,
    private val source: ContentSource,
    private val clock: () -> Long = System::currentTimeMillis,
    private val config: UploadConfig = UploadConfig(),
    private val listener: UploadListener = UploadListener.NONE,
    private val random: Random = Random.Default,
) {
    private class StopRun(val outcome: RunOutcome) : Exception()

    private var hashed = 0
    private var uploaded = 0
    private var linkedKnown = 0
    private var failed = 0
    private var ignored = 0
    private var bytesSent = 0L
    private var consecutiveFailures = 0

    /**
     * Processes everything due. [DeviceRevokedException] propagates (the caller unpairs).
     */
    fun run(shouldContinue: () -> Boolean): RunSummary {
        val outcome = try {
            flushDiscards()
            loop(shouldContinue)
        } catch (e: StopRun) {
            e.outcome
        }
        return RunSummary(hashed, uploaded, linkedKnown, failed, ignored, bytesSent, outcome)
    }

    /**
     * `DELETE /uploads/{id}` for uploads the app abandoned (folder excluded, file deleted or
     * changed mid-upload), so their staged bytes do not count against the device quota
     * until they expire. Best effort: an upload that is gone, finished or importing
     * (`401`/`404`/`409`/`410`) needs nothing more; anything else is retried next run.
     */
    private fun flushDiscards() {
        for (d in store.pendingDiscards(DISCARD_BATCH)) {
            try {
                api.discardUpload(d.uploadId, d.token)
                store.removeDiscard(d.uploadId)
            } catch (e: ApiException) {
                if (e.status in DISCARD_DONE_STATUSES) {
                    store.removeDiscard(d.uploadId)
                } else {
                    handleRunWide(e)
                    return
                }
            } catch (e: IOException) {
                return // network: try again next run
            }
        }
    }

    private fun discardOnServer(a: AssetEntity) {
        val id = a.uploadId ?: return
        val token = a.uploadToken ?: return
        store.addDiscard(PendingDiscard(id, token))
    }

    private fun loop(shouldContinue: () -> Boolean): RunOutcome {
        while (true) {
            if (!shouldContinue()) return RunOutcome.Stopped
            var progressed = false
            // Resume transfers first: they hold server staging space.
            for (a in store.due(AssetState.UPLOADING, clock(), 20)) {
                if (!shouldContinue()) return RunOutcome.Stopped
                transfer(a, shouldContinue)
                progressed = true
            }
            for (a in store.due(AssetState.READY, clock(), 20)) {
                if (!shouldContinue()) return RunOutcome.Stopped
                transfer(a, shouldContinue)
                progressed = true
            }
            if (progressed) continue
            val toCheck = store.due(AssetState.HASHED, clock(), config.checkBatch.coerceIn(1, 500))
            if (toCheck.isNotEmpty()) {
                check(toCheck)
                continue
            }
            val toHash = store.due(AssetState.DISCOVERED, clock(), config.hashBatch)
            if (toHash.isEmpty()) return RunOutcome.Completed
            for (a in toHash) {
                if (!shouldContinue()) return RunOutcome.Stopped
                hash(a, shouldContinue)
            }
        }
    }

    // ---- hashing -------------------------------------------------------------------

    private fun hash(asset: AssetEntity, shouldContinue: () -> Boolean) {
        val digest = try {
            openContent(asset, 0).use { Hashing.sha256(it, shouldContinue) }
        } catch (e: Hashing.HashCancelledException) {
            throw StopRun(RunOutcome.Stopped)
        } catch (e: FileNotFoundException) {
            transient(asset, "file not found: ${e.message}", countTowardsStop = false)
            return
        } catch (e: IOException) {
            // ContentAccessException included: this item only, the next one may be readable.
            transient(asset, "read failed: ${e.message}", countTowardsStop = false)
            return
        }
        hashed++
        if (asset.linked && asset.resourceRole == AssetEntity.ROLE_EDITED && asset.originalSha256 == digest.sha256) {
            // Reverted to the original on the phone: nothing to upload; the delta sync sends
            // `edited: false` so the server renders the original again (§7.2).
            store.update(asset.copy(state = AssetState.DONE, resourceRole = AssetEntity.ROLE_ORIGINAL,
                sha256 = digest.sha256, size = digest.size, priorSha256 = null, revertPending = true,
                attempts = 0, lastError = null, updatedAt = clock()))
            return
        }
        if (asset.priorSha256 != null && asset.priorSha256 == digest.sha256 && asset.linked) {
            // Touched but unchanged since it was uploaded: nothing to send.
            store.update(asset.copy(state = AssetState.DONE, sha256 = digest.sha256, size = digest.size,
                priorSha256 = null, attempts = 0, lastError = null, updatedAt = clock()))
            return
        }
        store.update(asset.copy(state = AssetState.HASHED, sha256 = digest.sha256, size = digest.size,
            uploadId = null, uploadToken = null, uploadOffset = null, attempts = 0, lastError = null,
            updatedAt = clock()))
    }

    // ---- dedupe check --------------------------------------------------------------

    private fun check(all: List<AssetEntity>) {
        val (batch, unhashed) = all.partition { it.sha256 != null && Hex.isSha256(it.sha256) && it.size != null }
        // Defensive: an entity without a valid hash would make the whole batch 422.
        unhashed.forEach { store.update(it.copy(state = AssetState.DISCOVERED, sha256 = null, size = null, updatedAt = clock())) }
        if (batch.isEmpty()) return
        val results = try {
            api.checkUploads(batch.map { UploadCheckItem(it.sha256 ?: "", it.size ?: 0) })
        } catch (e: IOException) {
            handleRunWide(e)
            batch.forEach { transient(it, describe(e)) }
            return
        }
        consecutiveFailures = 0
        batch.zip(results).forEach { (a, r) ->
            val now = clock()
            when (r.status) {
                "known" -> if (r.ignored) {
                    ignored++
                    store.update(a.copy(state = AssetState.IGNORED, lastError = "removed on the server; not uploaded again", updatedAt = now))
                } else {
                    // Still POST /uploads: that records this device's asset link (§6.1). No
                    // media id here for content another device created.
                    store.update(a.copy(state = AssetState.READY, updatedAt = now))
                }
                "partial" -> if (r.uploadId != null && r.uploadId == a.uploadId && a.uploadToken != null) {
                    store.update(a.copy(state = AssetState.UPLOADING, uploadOffset = r.offset, updatedAt = now))
                } else {
                    store.update(a.copy(state = AssetState.READY, uploadId = null, uploadToken = null, updatedAt = now))
                }
                else -> store.update(a.copy(state = AssetState.READY, uploadId = null, uploadToken = null, updatedAt = now))
            }
        }
    }

    // ---- create + transfer + finish -----------------------------------------------

    private fun clientMeta(a: AssetEntity) = ClientMeta(
        platform = "android",
        localId = a.localId.toString(),
        resourceRole = a.resourceRole,
        originalFileName = a.displayName,
        albums = listOfNotNull(a.bucketName),
        albumIds = DeltaSync.albumIdsFor(a) ?: emptyList(),
        favorite = a.favorite,
        screenshot = if (a.screenshot) true else null,
        takenAt = a.dateTakenMs?.let { Instant.ofEpochMilli(it).truncatedTo(ChronoUnit.SECONDS).toString() },
        timeZone = a.timeZone,
        utcOffsetMin = a.utcOffsetMin,
    )

    private fun createRequest(a: AssetEntity) = CreateUploadRequest(
        sha256 = a.sha256 ?: "",
        size = a.size ?: 0,
        fileName = a.displayName,
        mtime = if (a.dateModifiedSec > 0) Instant.ofEpochSecond(a.dateModifiedSec).toString() else null,
        clientMeta = clientMeta(a),
    )

    /** `POST /uploads`; returns the updated entity (UPLOADING, DONE, IGNORED or FAILED). */
    private fun create(a: AssetEntity): AssetEntity {
        val result = api.createUpload(createRequest(a))
        val now = clock()
        val next = when (result) {
            is CreateUploadResult.Known -> {
                linkedKnown++
                done(a, result.mediaId, metaApplied = false)
            }
            is CreateUploadResult.Created -> a.copy(
                state = AssetState.UPLOADING, uploadId = result.id, uploadToken = result.token,
                uploadOffset = result.offset, uploadExpires = result.expires, updatedAt = now,
            )
        }
        store.update(next)
        return next
    }

    /**
     * [metaApplied]: the server created the media from this upload and applied
     * `client_meta`. For `known`/`duplicate` it only recorded the asset link (DESIGN §7.1),
     * so album and favourite are left for the delta sync — favourite only when true, since
     * `false` would reset an existing rating of 5 set elsewhere.
     */
    private fun done(a: AssetEntity, mediaId: Long?, metaApplied: Boolean): AssetEntity = a.copy(
        // An id or an opaque per-link handle (§6.2): stored, never used as a media id.
        state = AssetState.DONE, mediaId = mediaId, linked = true,
        syncedAlbum = if (metaApplied) a.bucketName else null,
        syncedAlbumId = if (metaApplied && a.bucketName != null) a.bucketId else null,
        syncedFavorite = if (metaApplied || a.favorite != true) a.favorite else null,
        uploadId = null, uploadToken = null, uploadOffset = null, uploadExpires = null, priorSha256 = null,
        originalSha256 = if (a.resourceRole == AssetEntity.ROLE_ORIGINAL) a.sha256 else a.originalSha256,
        // A newly uploaded edit supersedes a revert that was not yet reported.
        revertPending = if (a.resourceRole == AssetEntity.ROLE_EDITED) false else a.revertPending,
        attempts = 0, lastError = null, updatedAt = clock(), doneAt = clock(),
    )

    private fun transfer(start: AssetEntity, shouldContinue: () -> Boolean) {
        listener.onItemStarted(start)
        var a = start
        try {
            if (a.state == AssetState.READY) {
                if (a.replacesLocalId != null || store.isRekeySource(a.localId)) {
                    // After a MediaStore rebuild this id belonged to another item whose server
                    // link has not been moved yet (`replaces_local_id`): linking it now would
                    // re-point that link to this content. Likewise this item's own uploads
                    // wait until its old link has moved to its new id. Wait for the re-key.
                    store.update(a.copy(nextAttemptAt = clock() + REKEY_WAIT_MILLIS,
                        lastError = "waiting for the server to move this id's previous link", updatedAt = clock()))
                    return
                }
                a = create(a)
                if (a.state != AssetState.UPLOADING) {
                    consecutiveFailures = 0
                    listener.onItemFinished(a)
                    return
                }
            }
            a = sendAndFinish(a, shouldContinue)
            consecutiveFailures = 0
            listener.onItemFinished(a)
        } catch (e: StopRun) {
            throw e
        } catch (e: DeviceRevokedException) {
            throw e
        } catch (e: IOException) {
            val latest = store.get(a.localId) ?: a
            handleItemError(latest, e)
        }
    }

    /** Sends the remaining bytes and finishes. [a] is UPLOADING with id and token. */
    private fun sendAndFinish(initial: AssetEntity, shouldContinue: () -> Boolean): AssetEntity {
        var a = initial
        val size = a.size ?: throw IllegalStateException("uploading without a size")
        // null = unknown: ask the server (HEAD) inside the handled block below, so token
        // problems on resume lead to a re-issue like any other.
        var known: Long? = a.uploadOffset
        var failuresWithoutProgress = 0
        var finishFailures = 0
        while (true) {
            if (!shouldContinue()) {
                persistIfStillUploading(a.copy(uploadOffset = known, updatedAt = clock()))
                throw StopRun(RunOutcome.Stopped)
            }
            val id = a.uploadId ?: throw IllegalStateException("uploading without an id")
            val token = a.uploadToken ?: throw IllegalStateException("uploading without a token")
            // Cancelled meanwhile (folder excluded, file gone): whoever changed the row queued
            // the discard; stop without overwriting it.
            val current = store.get(a.localId)
            if (current == null || current.state != AssetState.UPLOADING || current.uploadId != id) {
                return current ?: a.copy(state = AssetState.EXCLUDED)
            }
            try {
                val offset = known ?: api.uploadOffset(id, token).also { known = it }
                if (offset > size) throw IOException("server offset $offset beyond size $size")
                if (offset < size) {
                    val len = minOf(config.chunkSize, size - offset)
                    val next = api.appendUpload(id, token, offset, chunk(a, offset, len))
                    if (next < offset || next > size) throw IOException("server reported offset $next after $offset")
                    if (next > offset) {
                        failuresWithoutProgress = 0
                    } else if (++failuresWithoutProgress > config.maxTransferRetries) {
                        throw IOException("server accepts no bytes at offset $offset")
                    }
                    bytesSent += next - offset
                    known = next
                    a = a.copy(uploadOffset = next, updatedAt = clock())
                    if (!persistIfStillUploading(a)) return store.get(a.localId) ?: a.copy(state = AssetState.EXCLUDED)
                    listener.onBytes(a, next, size)
                    continue
                }
                val res = try {
                    api.finishUpload(id, token)
                } catch (e: ApiException) {
                    throw e
                } catch (e: IOException) {
                    // finish is idempotent (§6.5): repeat it after a transport error.
                    finishFailures++
                    if (finishFailures > config.maxTransferRetries) throw e
                    continue
                }
                uploaded++
                // Unconditional on purpose: even if the item was excluded meanwhile, the server
                // has imported it and linked it to this device; DONE + linked is the truth
                // (the queued discard then answers 409 and is dropped).
                val finished = done(a, res.mediaId, metaApplied = res.state == "imported")
                store.update(finished)
                return finished
            } catch (e: ApiException) {
                when (e.code) {
                    // null → HEAD on the next iteration; bounded like any other non-progress
                    ErrorCodes.UPLOAD_OFFSET_MISMATCH, ErrorCodes.UPLOAD_INCOMPLETE -> {
                        failuresWithoutProgress++
                        if (failuresWithoutProgress > config.maxTransferRetries) throw e
                        known = e.serverOffset
                    }
                    ErrorCodes.UPLOAD_TOKEN_INVALID, ErrorCodes.UPLOAD_EXPIRED -> {
                        failuresWithoutProgress++
                        if (failuresWithoutProgress > config.maxTransferRetries) throw e
                        // Re-issue: same id with the current offset and a fresh token, or a
                        // new upload if it expired; `known` if it was finished meanwhile.
                        a = create(a.copy(state = AssetState.READY, uploadId = null, uploadToken = null, uploadOffset = null))
                        if (a.state != AssetState.UPLOADING) return a
                        known = a.uploadOffset
                    }
                    else -> throw e
                }
            } catch (e: ContentChangedException) {
                throw e
            } catch (e: FileNotFoundException) {
                throw e
            } catch (e: ContentAccessException) {
                throw e
            } catch (e: IOException) {
                // Dropped connection: the server keeps what arrived; ask how much (§6.4).
                failuresWithoutProgress++
                if (failuresWithoutProgress > config.maxTransferRetries) throw e
                known = null
            }
        }
    }

    /**
     * Records [a]'s offset unless the row was cancelled meanwhile (another state or upload):
     * one conditional write, so a concurrent exclusion is never overwritten. Returns whether written.
     */
    private fun persistIfStillUploading(a: AssetEntity): Boolean {
        val id = a.uploadId ?: return false
        return store.updateUploadOffset(a.localId, id, a.uploadOffset, a.updatedAt)
    }

    private fun chunk(a: AssetEntity, offset: Long, len: Long) = object : ChunkSource {
        override val length: Long = len

        override fun writeTo(out: OutputStream) {
            openContent(a, offset).use { input -> copyExactly(input, out, len) }
        }
    }

    /** Opens content, turning provider runtime failures into an [IOException] for this item. */
    private fun openContent(a: AssetEntity, offset: Long): InputStream = try {
        source.open(a, offset)
    } catch (e: SecurityException) {
        throw ContentAccessException("no permission to read this item: ${e.message}", e)
    } catch (e: UnsupportedOperationException) {
        throw ContentAccessException("cannot open this item: ${e.message}", e)
    } catch (e: IllegalArgumentException) {
        throw ContentAccessException("cannot open this item: ${e.message}", e)
    } catch (e: IllegalStateException) {
        throw ContentAccessException("cannot open this item: ${e.message}", e)
    }

    private fun copyExactly(input: InputStream, out: OutputStream, len: Long) {
        val buf = ByteArray(COPY_BUFFER)
        var left = len
        while (left > 0) {
            val n = input.read(buf, 0, minOf(buf.size.toLong(), left).toInt())
            if (n < 0) throw ContentChangedException("file is shorter than when it was hashed")
            out.write(buf, 0, n)
            left -= n
        }
    }

    // ---- error classification --------------------------------------------------------

    /** Throws [StopRun] for errors that concern the whole server, not this item. */
    private fun handleRunWide(e: IOException) {
        if (e is DeviceRevokedException) throw e
        if (e is ApiException) {
            // Global request limits and overload: `429`/`503` with `Retry-After` (§0).
            if (e.status == 429 || e.code == ErrorCodes.RATE_LIMITED) {
                throw StopRun(RunOutcome.RetryLater(e.busyDelayMillis(MINUTE), "rate limited"))
            }
            if (e.isServerBusy) throw StopRun(RunOutcome.RetryLater(e.busyDelayMillis(15 * MINUTE), "server unavailable"))
            when (e.code) {
                ErrorCodes.INSUFFICIENT_STORAGE, ErrorCodes.QUOTA_EXCEEDED ->
                    throw StopRun(RunOutcome.RetryLater(e.busyDelayMillis(30 * MINUTE), "server storage full (${e.code})"))
                ErrorCodes.SCOPE_MISSING ->
                    throw StopRun(RunOutcome.RetryLater(6 * HOUR, "this device lacks the upload scope"))
                ErrorCodes.FORBIDDEN ->
                    throw StopRun(RunOutcome.RetryLater(6 * HOUR, "the account's role no longer allows uploads"))
                ErrorCodes.INVALID_DPOP_PROOF ->
                    throw StopRun(RunOutcome.RetryLater(HOUR, "server rejected the device proof (check the phone's clock)"))
            }
            // A device-token 401 that survived the token refresh (not an upload token, which
            // is re-issued per item): every further item would fail the same way.
            if (e.status == 401 && e.code != ErrorCodes.UPLOAD_TOKEN_INVALID) {
                throw StopRun(RunOutcome.RetryLater(HOUR, "server refused the device token (${e.code})"))
            }
            if (e.status >= 500) {
                consecutiveFailures++
                if (consecutiveFailures >= config.maxConsecutiveFailures) {
                    throw StopRun(RunOutcome.RetryLater(15 * MINUTE, "server error ${e.status}"))
                }
            }
            return
        }
        consecutiveFailures++
        if (consecutiveFailures >= config.maxConsecutiveFailures) {
            throw StopRun(RunOutcome.RetryLater(5 * MINUTE, "network: ${e.message}"))
        }
    }

    private fun handleItemError(a: AssetEntity, e: IOException) {
        val now = clock()
        when {
            e is ContentChangedException -> {
                discardOnServer(a) // the staged bytes belong to the old content
                rehash(a, e.message ?: "file changed")
            }
            e is FileNotFoundException -> transient(a, "file not found", countTowardsStop = false)
            e is ContentAccessException -> transient(a, e.message ?: "cannot read", countTowardsStop = false)
            e is ApiException && e.code == ErrorCodes.UPLOAD_HASH_MISMATCH -> rehash(a, "server: bytes did not match the hash")
            e is ApiException && e.code == ErrorCodes.CONTENT_IGNORED -> {
                ignored++
                store.update(a.copy(state = AssetState.IGNORED, uploadId = null, uploadToken = null,
                    lastError = "removed on the server; not uploaded again", updatedAt = now))
            }
            e is ApiException && e.code in PERMANENT -> {
                failed++
                discardOnServer(a)
                store.update(a.copy(state = AssetState.FAILED, uploadId = null, uploadToken = null,
                    lastError = describe(e), updatedAt = now))
            }
            else -> {
                handleRunWide(e)
                transient(a, describe(e))
            }
        }
    }

    private fun rehash(a: AssetEntity, why: String) {
        val mismatches = a.hashMismatches + 1
        if (mismatches >= config.maxHashMismatches) {
            failed++
            store.update(a.copy(state = AssetState.FAILED, hashMismatches = mismatches, uploadId = null,
                uploadToken = null, lastError = "$why (file keeps changing)", updatedAt = clock()))
        } else {
            store.update(a.copy(state = AssetState.DISCOVERED, sha256 = null, size = null, uploadId = null,
                uploadToken = null, uploadOffset = null, hashMismatches = mismatches, lastError = why,
                updatedAt = clock()))
        }
    }

    private fun transient(a: AssetEntity, why: String, countTowardsStop: Boolean = true) {
        if (!countTowardsStop) consecutiveFailures = 0
        val attempts = a.attempts + 1
        store.update(a.copy(attempts = attempts, nextAttemptAt = clock() + backoffMillis(attempts, random),
            lastError = why, updatedAt = clock()))
    }

    private fun describe(e: IOException): String =
        if (e is ApiException) "server: ${e.code} (HTTP ${e.status})" else "network: ${e.message ?: e.javaClass.simpleName}"

    companion object {
        private const val COPY_BUFFER = 64 * 1024
        private const val DISCARD_BATCH = 100
        private val DISCARD_DONE_STATUSES = setOf(401, 404, 409, 410)
        const val REKEY_WAIT_MILLIS = 15 * 60_000L
        const val MINUTE = 60_000L
        const val HOUR = 60 * MINUTE

        /** Item errors that retrying cannot fix. */
        private val PERMANENT = setOf(
            ErrorCodes.UPLOAD_SIZE_EXCEEDED, ErrorCodes.UNSUPPORTED_FORMAT,
            ErrorCodes.UNSUPPORTED_MEDIA_TYPE, ErrorCodes.VALIDATION_FAILED,
        )

        /** Exponential backoff 1 min · 2^(n−1), capped at 6 h, ±20 % jitter. */
        fun backoffMillis(attempt: Int, random: Random = Random.Default): Long {
            val base = MINUTE shl (attempt - 1).coerceIn(0, 9)
            val capped = minOf(base, 6 * HOUR)
            val jitter = (capped * 0.2 * (random.nextDouble() * 2 - 1)).toLong()
            return capped + jitter
        }
    }
}

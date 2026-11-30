package org.gallery.android.work

import android.app.Notification
import android.text.format.DateUtils
import android.util.Log
import kotlinx.coroutines.sync.withLock
import org.gallery.android.AppGraph
import org.gallery.android.LiveStatus
import org.gallery.android.R
import org.gallery.android.core.api.ApiException
import org.gallery.android.core.api.DeviceRevokedException
import org.gallery.android.core.api.ErrorCodes
import org.gallery.android.core.api.SyncRules
import org.gallery.android.core.api.busyDelayMillis
import org.gallery.android.core.api.isServerBusy
import org.gallery.android.core.sync.DeltaSummary
import org.gallery.android.core.sync.DeltaSync
import org.gallery.android.core.upload.RunOutcome
import org.gallery.android.core.upload.RunSummary
import org.gallery.android.core.upload.UploadEngine
import org.gallery.android.core.upload.UploadListener
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import org.gallery.android.data.RoomAssetStore
import org.gallery.android.data.RunLogEntity
import org.gallery.android.media.MediaStoreContentSource
import org.gallery.android.media.ScanResult
import java.io.IOException
import java.time.Duration

/** What a run did (for the worker result and the history). */
data class SyncReport(
    val scan: ScanResult = ScanResult(),
    val upload: RunSummary? = null,
    val deltas: DeltaSummary? = null,
    val waitReason: String? = null,
    val revoked: Boolean = false,
    val notPaired: Boolean = false,
    val error: String? = null,
)

/**
 * One sync: MediaStore scan → constraint check → `/sync/state` rules → upload engine →
 * `/sync/assets` deltas; repeated while new media arrived during the run. Shared by the
 * WorkManager worker (both modes) and the system-mode in-process trigger.
 */
class SyncRunner(private val graph: AppGraph) {
    private val app = graph.app

    /** A `/sync/assets` call of the current run failed without a server back-off. */
    private var deltasFailed = false

    /**
     * @param isStopped polled between files and chunks.
     * @param foreground puts the run into a foreground service / updates its notification;
     *   returns false when the platform refused.
     */
    suspend fun run(full: Boolean, isStopped: () -> Boolean, foreground: (Notification) -> Boolean): SyncReport =
        graph.syncMutex.withLock { runLocked(full, isStopped, foreground) }

    private fun runLocked(fullRequested: Boolean, isStopped: () -> Boolean, foreground: (Notification) -> Boolean): SyncReport {
        val client = graph.client() ?: return SyncReport(notPaired = true)
        val constraints = RunConstraints(app) { graph.settings.current }
        var report = SyncReport()
        var full = fullRequested
        deltasFailed = false
        try {
            while (true) {
                val settings = graph.settings.current
                var rules: SyncRules? = graph.settings.cachedRules
                // Constraints first: a run that cannot upload does not scan either (the scan
                // flag stays set, so the next run that can upload picks the changes up).
                constraints.violation()?.let { reason ->
                    setLive { it.copy(running = false, waitReason = reason) }
                    // SSID and exact battery level are invisible to WorkManager: look again later,
                    // never earlier than a pending server back-off (both share `sync-later`).
                    if (!settings.paused) {
                        val delay = maxOf(WAIT_RECHECK_MINUTES * 60_000, SyncWorker.notBefore(app) - System.currentTimeMillis())
                        graph.scheduler.syncLater(settings, Duration.ofMillis(delay))
                    }
                    if (full) SyncWorker.markRescanRequested(app, full = true)
                    return report.copy(waitReason = reason)
                }
                full = SyncWorker.consumeRescan(app) || full
                setLive { it.copy(running = true, phase = app.getString(R.string.phase_scanning), waitReason = null) }
                val scan = graph.scanner.scan(settings, rules?.screenshots == SCREENSHOTS_EXCLUDE, full)
                report = report.copy(scan = scan)
                full = false

                // Every entry point (triggers, sweep, network, UI) honours a server back-off;
                // the delayed `sync-later` work runs when it ends.
                val notBefore = SyncWorker.notBefore(app)
                if (System.currentTimeMillis() < notBefore) {
                    val reason = app.getString(R.string.wait_server,
                        DateUtils.formatDateTime(app, notBefore, DateUtils.FORMAT_SHOW_TIME))
                    setLive { it.copy(running = false, waitReason = reason) }
                    // (Re-)schedule the wake-up at the deadline: another path may have replaced it.
                    graph.scheduler.syncLater(settings, Duration.ofMillis(notBefore - System.currentTimeMillis()))
                    return report.copy(waitReason = reason)
                }

                try {
                    val state = client.syncState()
                    if (state.rules != rules) {
                        val screenshotsChanged = state.rules.screenshots != rules?.screenshots
                        graph.settings.cachedRules = state.rules
                        rules = state.rules
                        if (screenshotsChanged) {
                            graph.scanner.reevaluateExclusions(settings, state.rules.screenshots == SCREENSHOTS_EXCLUDE)
                        }
                    }
                } catch (e: DeviceRevokedException) {
                    throw e
                } catch (e: IOException) {
                    serverBackoffMillis(e)?.let { delay ->
                        applyBackoff(delay)
                        return report.copy(error = "server: ${(e as ApiException).code}").also { log(it) }
                    }
                    Log.w(TAG, "sync/state failed; using cached rules", e)
                }

                // Re-keys first: after a MediaStore rebuild a re-used id must be moved on the
                // server before an upload links it to other content.
                var rekeyFailed = false
                rules?.let { r ->
                    val pre = deltas(client, r, settings.propagateDeletions, rekeysOnly = true)
                    if (pre == null) rekeyFailed = true
                    report = report.copy(deltas = pre)
                }
                if (rekeyFailed && System.currentTimeMillis() < SyncWorker.notBefore(app)) {
                    return report.copy(error = app.getString(R.string.log_server_busy)).also { log(it) }
                }

                val upload = upload(client, constraints, isStopped, foreground)
                report = report.copy(upload = upload)

                if (upload.outcome !is RunOutcome.RetryLater) {
                    rules?.let { r ->
                        val post = deltas(client, r, settings.propagateDeletions, rekeysOnly = false)
                        report = report.copy(deltas = merge(report.deltas, post))
                    }
                }

                when (val o = upload.outcome) {
                    is RunOutcome.RetryLater -> {
                        applyBackoff(o.delayMillis)
                        return report.copy(error = o.reason).also { log(it) }
                    }
                    RunOutcome.Stopped -> return report.copy(waitReason = constraints.violation()).also { log(it) }
                    RunOutcome.Completed -> Unit
                }
                if (!SyncWorker.rescanPending(app) || isStopped()) break
            }
            scheduleRetryWakeUp()
            log(report)
            return report
        } catch (e: DeviceRevokedException) {
            Log.w(TAG, "device revoked by the server")
            graph.unpairLocked() // this run holds syncMutex
            Notifications.alert(app, app.getString(R.string.revoked_title), app.getString(R.string.revoked_text))
            return SyncReport(revoked = true)
        } finally {
            setLive { it.copy(running = false, currentItem = null, bytesSent = 0, bytesTotal = 0) }
        }
    }

    private fun upload(
        client: org.gallery.android.core.api.GalleryApi,
        constraints: RunConstraints,
        isStopped: () -> Boolean,
        foreground: (Notification) -> Boolean,
    ): RunSummary {
        val dao = graph.db.assets()
        val pending = PENDING.sumOf { dao.due(it, Long.MAX_VALUE, 1).size }
        if (pending > 0) {
            foreground(Notifications.progress(app, app.getString(R.string.notif_uploading), "", 0, 0))
        }
        var lastConstraintCheck = 0L
        var constraintsOk = true
        var lastNotify = 0L
        var finishedItems = 0
        val listener = object : UploadListener {
            override fun onItemStarted(asset: AssetEntity) {
                setLive { it.copy(phase = app.getString(R.string.phase_uploading), currentItem = asset.displayName, bytesSent = 0, bytesTotal = asset.size ?: 0) }
            }

            override fun onBytes(asset: AssetEntity, sent: Long, total: Long) {
                setLive { it.copy(bytesSent = sent, bytesTotal = total) }
                val now = System.currentTimeMillis()
                if (now - lastNotify > NOTIFY_INTERVAL_MILLIS) {
                    lastNotify = now
                    val pct = if (total > 0) (sent * 100 / total).toInt() else 0
                    foreground(Notifications.progress(app, app.getString(R.string.notif_uploading), asset.displayName, pct, 100))
                }
            }

            override fun onItemFinished(asset: AssetEntity) {
                finishedItems++
            }
        }
        val engine = UploadEngine(client, RoomAssetStore(graph.db), MediaStoreContentSource(app), listener = listener)
        return engine.run {
            if (isStopped()) return@run false
            val now = System.currentTimeMillis()
            if (now - lastConstraintCheck > CONSTRAINT_CHECK_MILLIS) {
                lastConstraintCheck = now
                constraintsOk = constraints.violation() == null
            }
            constraintsOk
        }
    }

    /** `/sync/assets`; null when the call failed (a server-wide back-off is applied). */
    private fun deltas(
        client: org.gallery.android.core.api.GalleryClient,
        rules: SyncRules,
        allowDeletions: Boolean,
        rekeysOnly: Boolean,
    ): DeltaSummary? {
        val sync = DeltaSync(client, RoomAssetStore(graph.db))
        return try {
            sync.run(rules, allowDeletions, graph.scanner.cursor(), rekeysOnly, graph.settings.serverCursor).also { s ->
                s.serverCursor?.let { graph.settings.serverCursor = it }
            }
        } catch (e: DeviceRevokedException) {
            throw e
        } catch (e: IOException) {
            Log.w(TAG, "sync/assets failed", e)
            val backoff = serverBackoffMillis(e)
            if (backoff != null) applyBackoff(backoff) else deltasFailed = true
            null
        }
    }

    private fun merge(a: DeltaSummary?, b: DeltaSummary?): DeltaSummary? {
        if (a == null) return b
        if (b == null) return a
        return DeltaSummary(
            sent = a.sent + b.sent, applied = a.applied + b.applied, deletionsSent = a.deletionsSent + b.deletionsSent,
            relinkNeeded = a.relinkNeeded + b.relinkNeeded, rejected = a.rejected + b.rejected,
            deferred = a.deferred + b.deferred, unknown = a.unknown + b.unknown, cursorStored = b.cursorStored ?: a.cursorStored,
            serverCursor = b.serverCursor ?: a.serverCursor,
        )
    }

    /** A server-wide back-off: persisted deadline every run honours + a wake-up at its end. */
    private fun applyBackoff(delayMillis: Long) {
        SyncWorker.setNotBefore(app, System.currentTimeMillis() + delayMillis)
        graph.scheduler.syncLater(graph.settings.current, Duration.ofMillis(delayMillis))
    }

    /**
     * Items backed off after a transient error (a dropped connection mid-upload, a server
     * restart, a rejected delta) are due again at their `next_attempt_at`, but nothing else
     * may run the app for hours (the sweep is 6-hourly): wake it at the earliest one. Only on
     * a completed run without a server back-off, so the `sync-later` it replaces was waiting
     * for something this run has done (a constraint re-check, an earlier retry).
     */
    private fun scheduleRetryWakeUp() {
        val now = System.currentTimeMillis()
        // A server back-off applied during this run (post-upload deltas) already scheduled
        // its wake-up; the run at that deadline schedules the item retries.
        if (SyncWorker.notBefore(app) > now) return
        val itemsAt = graph.db.assets().nextRetryAt(now)
        // `/sync/assets` failed without a server back-off (connection refused/reset): the
        // deltas are not backed off per item, so look again in a few minutes.
        val deltasAt = if (deltasFailed) now + DELTA_RETRY_MILLIS else null
        val at = listOfNotNull(itemsAt, deltasAt).minOrNull() ?: return
        // Floor: an item already due again (it became due after the engine last looked) gets
        // a short delay, never a tight loop.
        graph.scheduler.syncLater(graph.settings.current, Duration.ofMillis(maxOf(at - now, MIN_WAKE_UP_MILLIS)))
    }

    /** Back-off for errors that concern the whole server (same classes as the upload engine). */
    private fun serverBackoffMillis(e: IOException): Long? {
        val api = e as? ApiException ?: return null
        return when {
            api.status == 429 || api.code == ErrorCodes.RATE_LIMITED -> api.busyDelayMillis(UploadEngine.MINUTE)
            api.isServerBusy -> api.busyDelayMillis(15 * UploadEngine.MINUTE)
            api.code == ErrorCodes.INSUFFICIENT_STORAGE || api.code == ErrorCodes.QUOTA_EXCEEDED ->
                api.busyDelayMillis(30 * UploadEngine.MINUTE)
            // The account's role no longer allows it: same back-off as the upload engine.
            api.code == ErrorCodes.FORBIDDEN -> 6 * UploadEngine.HOUR
            // A device-token 401 that survived the token refresh (device_revoked is handled
            // separately and unpairs).
            api.status == 401 -> UploadEngine.HOUR
            // scope_missing (no `sync` scope) is left alone: uploads may still work.
            else -> null
        }
    }

    private fun log(r: SyncReport) {
        val u = r.upload
        val parts = buildList {
            if (r.scan.added > 0) add(app.resources.getQuantityString(R.plurals.log_found, r.scan.added, r.scan.added))
            if (u != null && u.uploaded > 0) add(app.resources.getQuantityString(R.plurals.log_uploaded, u.uploaded, u.uploaded))
            if (u != null && u.linkedKnown > 0) add(app.resources.getQuantityString(R.plurals.log_known, u.linkedKnown, u.linkedKnown))
            if (u != null && u.failed > 0) add(app.resources.getQuantityString(R.plurals.log_failed, u.failed, u.failed))
            if (r.deltas != null && r.deltas.sent > 0) add(app.resources.getQuantityString(R.plurals.log_deltas, r.deltas.sent, r.deltas.sent))
            if (r.deltas != null && r.deltas.deferred > 0) {
                add(app.resources.getQuantityString(R.plurals.log_deltas_deferred, r.deltas.deferred, r.deltas.deferred))
            }
            if (r.scan.deletionsHeld) add(app.getString(R.string.log_deletions_held))
            r.error?.let { add(it) }
            r.waitReason?.let { add(it) }
        }
        if (parts.isEmpty() && r.deltas?.rejected.isNullOrEmpty()) return
        val dao = graph.db.runLog()
        val now = System.currentTimeMillis()
        if (parts.isNotEmpty()) {
            dao.insert(RunLogEntity(at = now, summary = parts.joinToString(" · "),
                error = r.error != null || (u?.failed ?: 0) > 0))
        }
        // Items the server refused (`invalid`, `rekey_conflict`): one history line each (a
        // few at most), retried with a growing back-off.
        r.deltas?.rejected?.let { rejected ->
            rejected.take(MAX_REJECTION_LINES).forEach { x ->
                dao.insert(RunLogEntity(at = now, summary = app.getString(R.string.log_delta_rejected, x.name, x.reason), error = true))
            }
            if (rejected.size > MAX_REJECTION_LINES) {
                val more = rejected.size - MAX_REJECTION_LINES
                dao.insert(RunLogEntity(at = now, summary = app.resources.getQuantityString(R.plurals.log_delta_rejected_more, more, more), error = true))
            }
        }
        dao.trim(200)
    }

    private inline fun setLive(f: (LiveStatus) -> LiveStatus) {
        graph.live.value = f(graph.live.value)
    }

    companion object {
        private const val TAG = "SyncRunner"
        private const val SCREENSHOTS_EXCLUDE = "exclude"
        private const val CONSTRAINT_CHECK_MILLIS = 15_000L
        private const val WAIT_RECHECK_MINUTES = 30L
        private const val NOTIFY_INTERVAL_MILLIS = 2_000L
        private const val MAX_REJECTION_LINES = 5
        private const val DELTA_RETRY_MILLIS = 5 * UploadEngine.MINUTE
        private const val MIN_WAKE_UP_MILLIS = UploadEngine.MINUTE
        private val PENDING = listOf(AssetState.DISCOVERED, AssetState.HASHED, AssetState.READY, AssetState.UPLOADING)
    }
}

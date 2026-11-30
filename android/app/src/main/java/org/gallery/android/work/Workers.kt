package org.gallery.android.work

import android.app.Notification
import android.content.Context
import android.util.Log
import androidx.core.content.edit
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.WorkerParameters
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.gallery.android.graph
import java.util.concurrent.ExecutionException

/**
 * Scan + upload + deltas. Runs as a dataSync foreground service while there is
 * something to upload (standard mode needs the battery-optimisation exemption for the
 * platform to allow that from the background; the persistent system app is exempt).
 */
class SyncWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result = withContext(Dispatchers.IO) {
        val graph = applicationContext.graph
        if (graph.pairing.value == null) return@withContext Result.success()
        var foregroundRefused = false
        val report = SyncRunner(graph).run(
            full = inputData.getBoolean(KEY_FULL, false),
            isStopped = { isStopped },
            foreground = { n -> if (foregroundRefused) false else tryForeground(n).also { if (!it) foregroundRefused = true } },
        )
        // Re-arm the one-shot content trigger (no-op if one is already queued).
        if (graph.pairing.value != null) graph.scheduler.armMediaTrigger(ExistingWorkPolicy.KEEP)
        if (!report.revoked && !report.notPaired &&
            report.upload?.outcome == org.gallery.android.core.upload.RunOutcome.Stopped && !isStopped
        ) {
            // Stopped by a constraint change: no Result.retry() — its growing back-off would keep
            // this unique work ENQUEUED for hours and swallow every KEEP request (triggers,
            // "Back up now"). A fresh delayed request under its own name continues instead.
            graph.scheduler.syncLater(graph.settings.current, java.time.Duration.ofMinutes(1))
        }
        // When the system stopped the worker (time limit, cancel) WorkManager reschedules it.
        Result.success()
    }

    private fun tryForeground(n: Notification): Boolean = try {
        setForegroundAsync(Notifications.foregroundInfo(applicationContext, n)).get()
        true
    } catch (e: ExecutionException) {
        // ForegroundServiceStartNotAllowedException (API 31+ background start) and friends:
        // continue as an ordinary job (stopped after ~10 min, then resumed by WorkManager).
        Log.w(TAG, "foreground service not allowed: ${e.cause}")
        false
    } catch (e: IllegalStateException) {
        Log.w(TAG, "foreground service not allowed", e)
        false
    }

    companion object {
        private const val TAG = "SyncWorker"
        const val KEY_FULL = "full"
        private const val PREFS = "sync_flags"
        private const val K_RESCAN = "rescan"
        private const val K_FULL = "full"

        fun markRescanRequested(context: Context, full: Boolean) {
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit {
                putBoolean(K_RESCAN, true)
                if (full) putBoolean(K_FULL, true)
            }
        }

        fun rescanPending(context: Context): Boolean =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(K_RESCAN, false)

        private const val K_NOT_BEFORE = "not_before"

        /** A server-wide back-off (429 Retry-After, 507, 503): no server contact before [atMillis]. */
        fun setNotBefore(context: Context, atMillis: Long) =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit { putLong(K_NOT_BEFORE, atMillis) }

        fun notBefore(context: Context): Long =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getLong(K_NOT_BEFORE, 0)

        /** Forgets rescan flags and any server back-off (unpair: they belong to the old server). */
        fun clearFlags(context: Context) =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit { clear() }

        /** Clears the flag; returns whether a full rescan was requested. */
        fun consumeRescan(context: Context): Boolean {
            val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            val full = prefs.getBoolean(K_FULL, false)
            prefs.edit {
                putBoolean(K_RESCAN, false)
                putBoolean(K_FULL, false)
            }
            return full
        }
    }
}

/** Fired by MediaStore content changes; hands over to [SyncWorker] and re-arms itself. */
class MediaTriggerWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val graph = applicationContext.graph
        if (graph.pairing.value == null) return Result.success()
        graph.scheduler.requestSync(graph.settings.current, full = false)
        // Content-URI jobs are one-shot: queue the next one behind this one.
        graph.scheduler.armMediaTrigger(ExistingWorkPolicy.APPEND_OR_REPLACE)
        return Result.success()
    }
}

/** Periodic safety net: full rescan (also catches deletions and missed triggers). */
class SweepWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val graph = applicationContext.graph
        if (graph.pairing.value == null) return Result.success()
        graph.scheduler.armMediaTrigger(ExistingWorkPolicy.KEEP)
        graph.scheduler.requestSync(graph.settings.current, full = true)
        return Result.success()
    }
}

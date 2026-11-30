package org.gallery.android.work

import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.provider.MediaStore
import android.util.Log
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.workDataOf
import org.gallery.android.settings.NetworkPolicy
import org.gallery.android.settings.UploadSettings
import java.time.Duration

/**
 * All background scheduling:
 *
 * - `media-trigger`: a content-URI-triggered job on the Images/Video collections
 *   (JobScheduler `TriggerContentUri` under WorkManager) for near-instant pickup; it is
 *   one-shot by platform design and re-armed every time it fires.
 * - `sync`: the scan + upload + delta worker, unique (KEEP), with the user's network /
 *   charging / battery constraints.
 * - `sync-later`: a delayed sync after a server-wide back-off (rate limit, storage full).
 * - `sweep`: periodic safety net (full rescan every 6 h, also catches missed triggers).
 * - a PendingIntent network callback that wakes the app when a Wi-Fi / unmetered network
 *   appears (needed for the SSID rule, which WorkManager cannot express).
 *
 * Everything is idempotent and re-armed on app start, boot and package update.
 */
class Scheduler(private val context: Context) {
    private val wm get() = WorkManager.getInstance(context)

    fun armAll(settings: UploadSettings) {
        armMediaTrigger(ExistingWorkPolicy.KEEP)
        armSweep(settings, ExistingPeriodicWorkPolicy.KEEP)
        registerNetworkCallback(settings)
    }

    /** After a settings change: new constraints for queued work. */
    fun onSettingsChanged(settings: UploadSettings) {
        armSweep(settings, ExistingPeriodicWorkPolicy.UPDATE)
        registerNetworkCallback(settings)
        requestSync(settings, full = false, replace = true)
    }

    fun armMediaTrigger(policy: ExistingWorkPolicy) {
        val constraints = Constraints.Builder()
            .addContentUriTrigger(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, true)
            .addContentUriTrigger(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, true)
            .setTriggerContentUpdateDelay(Duration.ofSeconds(5))
            .setTriggerContentMaxDelay(Duration.ofSeconds(60))
            .build()
        val req = OneTimeWorkRequestBuilder<MediaTriggerWorker>().setConstraints(constraints).build()
        wm.enqueueUniqueWork(WORK_TRIGGER, policy, req)
    }

    fun requestSync(settings: UploadSettings, full: Boolean, replace: Boolean = false) {
        SyncWorker.markRescanRequested(context, full)
        val req = OneTimeWorkRequestBuilder<SyncWorker>()
            .setConstraints(constraints(settings))
            .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, Duration.ofMinutes(1))
            .setInputData(workDataOf(SyncWorker.KEY_FULL to full))
            .build()
        // KEEP: a queued or running sync re-checks the rescan flag before it ends.
        wm.enqueueUniqueWork(WORK_SYNC, if (replace) ExistingWorkPolicy.REPLACE else ExistingWorkPolicy.KEEP, req)
    }

    fun syncLater(settings: UploadSettings, delay: Duration) {
        val req = OneTimeWorkRequestBuilder<SyncWorker>()
            .setConstraints(constraints(settings))
            .setInitialDelay(delay)
            .build()
        wm.enqueueUniqueWork(WORK_SYNC_LATER, ExistingWorkPolicy.REPLACE, req)
    }

    private fun armSweep(settings: UploadSettings, policy: ExistingPeriodicWorkPolicy) {
        val req = PeriodicWorkRequestBuilder<SweepWorker>(Duration.ofHours(6), Duration.ofHours(1))
            .setConstraints(Constraints.Builder().setRequiresBatteryNotLow(settings.minBatteryPercent > 0).build())
            .build()
        wm.enqueueUniquePeriodicWork(WORK_SWEEP, policy, req)
    }

    fun cancelAll() {
        wm.cancelUniqueWork(WORK_TRIGGER)
        wm.cancelUniqueWork(WORK_SYNC)
        wm.cancelUniqueWork(WORK_SYNC_LATER)
        wm.cancelUniqueWork(WORK_SWEEP)
        try {
            context.getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(networkIntent())
        } catch (_: IllegalArgumentException) {
        }
    }

    private fun constraints(s: UploadSettings): Constraints = Constraints.Builder()
        .setRequiredNetworkType(
            when (s.network) {
                NetworkPolicy.UNMETERED -> NetworkType.UNMETERED
                NetworkPolicy.WIFI_ANY, NetworkPolicy.ANY -> NetworkType.CONNECTED
            },
        )
        .setRequiresCharging(s.requireCharging)
        .setRequiresBatteryNotLow(s.minBatteryPercent > 0 && !s.requireCharging)
        .build()

    private fun networkIntent(): PendingIntent = PendingIntent.getBroadcast(
        context, 0, Intent(context, NetworkReceiver::class.java),
        // Mutable: the platform adds the Network as an extra.
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE,
    )

    private fun registerNetworkCallback(s: UploadSettings) {
        val builder = NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
        when (s.network) {
            NetworkPolicy.UNMETERED -> builder.addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
            NetworkPolicy.WIFI_ANY -> builder.addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            NetworkPolicy.ANY -> Unit
        }
        if (s.allowedSsids.isNotEmpty()) builder.addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
        try {
            // Re-registering the same PendingIntent replaces the earlier request.
            context.getSystemService(ConnectivityManager::class.java).registerNetworkCallback(builder.build(), networkIntent())
        } catch (e: RuntimeException) {
            Log.w(TAG, "cannot register network callback", e)
        }
    }

    companion object {
        private const val TAG = "Scheduler"
        const val WORK_TRIGGER = "media-trigger"
        const val WORK_SYNC = "sync"
        const val WORK_SYNC_LATER = "sync-later"
        const val WORK_SWEEP = "sweep"
    }
}

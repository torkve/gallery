package org.gallery.android.work

import android.content.ContentResolver
import android.content.Context
import android.database.ContentObserver
import android.net.Uri
import android.os.Handler
import android.os.HandlerThread
import android.provider.MediaStore
import org.gallery.android.graph

/**
 * Extra behaviour of the persistent privileged install (DESIGN.md §11.2 mode 2).
 *
 * The process is started by the system at boot (`android:persistent="true"`, after the
 * user unlocks) and is never killed, so a plain [ContentObserver] can watch MediaStore
 * for the life of the device: a new photo is picked up a few seconds after it is saved,
 * without waiting for JobScheduler's content-trigger batching. Uploads still run through
 * the same [SyncWorker] (WorkManager keeps constraints and persistence), but the worker
 * may always enter the foreground (privileged + persistent apps are exempt from the
 * background foreground-service start restrictions) and no battery exemption is needed.
 */
object SystemModeController {
    private const val DEBOUNCE_MILLIS = 3_000L

    private class Running(val thread: HandlerThread, val resolver: ContentResolver, val observer: ContentObserver)

    private var running: Running? = null

    @Synchronized
    fun start(context: Context) {
        if (running != null) return
        val app = context.applicationContext
        val thread = HandlerThread("media-observer").also { it.start() }
        val handler = Handler(thread.looper)
        val kick = Runnable {
            val graph = app.graph
            if (graph.pairing.value != null) graph.scheduler.requestSync(graph.settings.current, full = false)
        }
        val observer = object : ContentObserver(handler) {
            override fun onChange(selfChange: Boolean, uri: Uri?) {
                handler.removeCallbacks(kick)
                handler.postDelayed(kick, DEBOUNCE_MILLIS)
            }
        }
        val resolver = app.contentResolver
        resolver.registerContentObserver(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, true, observer)
        resolver.registerContentObserver(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, true, observer)
        running = Running(thread, resolver, observer)
        // Boot: catch up with whatever arrived while the phone was off.
        handler.post(kick)
    }

    @Synchronized
    fun stop() {
        val r = running ?: return
        r.resolver.unregisterContentObserver(r.observer)
        r.thread.quitSafely()
        running = null
    }
}

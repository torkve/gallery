package org.gallery.android.work

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import org.gallery.android.graph

/**
 * `BOOT_COMPLETED` / `MY_PACKAGE_REPLACED`: re-arms the content trigger, the periodic
 * sweep and the network callback (content-URI jobs do not survive a reboot) and asks
 * for one sync. Starting the process already ran [org.gallery.android.AppGraph.onProcessStart].
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        when (intent.action) {
            Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED -> {
                val graph = context.graph
                if (graph.pairing.value == null) return
                graph.scheduler.armAll(graph.settings.current)
                graph.scheduler.requestSync(graph.settings.current, full = false)
            }
        }
    }
}

/** A matching network appeared (PendingIntent network callback): try a sync. */
class NetworkReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val graph = context.graph
        if (graph.pairing.value == null) return
        graph.scheduler.requestSync(graph.settings.current, full = false)
    }
}

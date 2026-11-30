package org.gallery.android.settings

import android.content.Context
import android.content.SharedPreferences
import androidx.core.content.edit
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.serialization.SerializationException
import org.gallery.android.core.api.SyncRules
import org.gallery.android.core.api.WireJson

/** Which networks uploads may use (the metered-network rule). */
enum class NetworkPolicy {
    /** Only networks the system reports as not metered (normal Wi-Fi, Ethernet). */
    UNMETERED,

    /** Any Wi-Fi, including metered hotspots. */
    WIFI_ANY,

    /** Any network including mobile data. */
    ANY,
}

data class UploadSettings(
    val network: NetworkPolicy = NetworkPolicy.UNMETERED,
    /** When non-empty, upload only while connected to one of these Wi-Fi SSIDs. */
    val allowedSsids: List<String> = emptyList(),
    val requireCharging: Boolean = false,
    /** Minimum battery level in percent while not charging; 0 disables the check. */
    val minBatteryPercent: Int = 15,
    /** Folders seen for the first time are included. */
    val includeNewFolders: Boolean = true,
    val backupVideos: Boolean = true,
    /** Mirror phone deletions to the server trash, if the server allows it at all. */
    val propagateDeletions: Boolean = false,
    val paused: Boolean = false,
)

/** User settings (plain SharedPreferences: nothing secret lives here). */
class AppSettings(context: Context) {
    private val prefs: SharedPreferences = context.getSharedPreferences("settings", Context.MODE_PRIVATE)
    private val state = MutableStateFlow(read())

    val flow: StateFlow<UploadSettings> = state.asStateFlow()
    val current: UploadSettings get() = state.value

    fun update(change: (UploadSettings) -> UploadSettings) {
        synchronized(this) {
            val next = change(state.value)
            write(next)
            state.value = next
        }
    }

    /** The `/sync/assets` cursor the server reported as stored (PROTOCOL.md §7.2). */
    var serverCursor: String?
        get() = prefs.getString(K_SERVER_CURSOR, null)
        set(value) = prefs.edit { if (value == null) remove(K_SERVER_CURSOR) else putString(K_SERVER_CURSOR, value) }

    /** The last `/sync/state` rules (used before the first successful fetch of a run). */
    var cachedRules: SyncRules?
        get() = prefs.getString(K_RULES, null)?.let {
            try {
                WireJson.decodeFromString(SyncRules.serializer(), it)
            } catch (_: SerializationException) {
                null
            } catch (_: IllegalArgumentException) {
                null
            }
        }
        set(value) = prefs.edit {
            if (value == null) remove(K_RULES) else putString(K_RULES, WireJson.encodeToString(SyncRules.serializer(), value))
        }

    fun clear() {
        prefs.edit { clear() }
        state.value = UploadSettings()
    }

    private fun read() = UploadSettings(
        network = prefs.getString(K_NETWORK, null)?.let { v -> NetworkPolicy.entries.firstOrNull { it.name == v } }
            ?: NetworkPolicy.UNMETERED,
        allowedSsids = prefs.getString(K_SSIDS, "").orEmpty().split('\n').map { it.trim() }.filter { it.isNotEmpty() },
        requireCharging = prefs.getBoolean(K_CHARGING, false),
        minBatteryPercent = prefs.getInt(K_BATTERY, 15),
        includeNewFolders = prefs.getBoolean(K_NEW_FOLDERS, true),
        backupVideos = prefs.getBoolean(K_VIDEOS, true),
        propagateDeletions = prefs.getBoolean(K_DELETIONS, false),
        paused = prefs.getBoolean(K_PAUSED, false),
    )

    private fun write(s: UploadSettings) = prefs.edit {
        putString(K_NETWORK, s.network.name)
        putString(K_SSIDS, s.allowedSsids.joinToString("\n"))
        putBoolean(K_CHARGING, s.requireCharging)
        putInt(K_BATTERY, s.minBatteryPercent.coerceIn(0, 100))
        putBoolean(K_NEW_FOLDERS, s.includeNewFolders)
        putBoolean(K_VIDEOS, s.backupVideos)
        putBoolean(K_DELETIONS, s.propagateDeletions)
        putBoolean(K_PAUSED, s.paused)
    }

    private companion object {
        const val K_NETWORK = "network"
        const val K_SSIDS = "ssids"
        const val K_CHARGING = "charging"
        const val K_BATTERY = "min_battery"
        const val K_NEW_FOLDERS = "include_new_folders"
        const val K_VIDEOS = "videos"
        const val K_DELETIONS = "propagate_deletions"
        const val K_PAUSED = "paused"
        const val K_RULES = "sync_rules"
        const val K_SERVER_CURSOR = "server_cursor"
    }
}

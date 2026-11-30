package org.gallery.android

import android.app.Application
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.io.IOException
import org.gallery.android.core.api.ApiException
import org.gallery.android.core.api.DeviceRevokedException
import org.gallery.android.core.api.ErrorCodes
import org.gallery.android.core.api.GalleryClient
import org.gallery.android.core.pairing.PairingFormatException
import org.gallery.android.core.pairing.ServerOrigin
import org.gallery.android.data.GalleryDatabase
import org.gallery.android.media.MediaScanner
import org.gallery.android.security.KeystoreDeviceKey
import org.gallery.android.security.PairingState
import org.gallery.android.security.SecureStore
import org.gallery.android.settings.AppSettings
import org.gallery.android.work.Notifications
import org.gallery.android.work.Scheduler
import org.gallery.android.work.SyncWorker
import org.gallery.android.work.SystemModeController

/** How the app is installed (DESIGN.md §11.2 "Always-on modes"). */
enum class InstallMode {
    /** Normal user app: jobs + foreground service, battery-optimisation exemption recommended. */
    STANDARD,

    /** `system` build running as a persistent privileged app. */
    SYSTEM_PRIVILEGED,

    /** `system` build installed like a normal app (not in /system/priv-app): persistence is ignored. */
    SYSTEM_BUILD_NOT_PRIVILEGED,
}

/** How an unpair went on the server side (PROTOCOL.md §4.1); local state is wiped in every case. */
sealed interface UnpairResult {
    /** `DELETE /devices/self` answered 204. */
    data object Revoked : UnpairResult

    /** The server no longer knew the device (`device_revoked` / `invalid_token`). */
    data object AlreadyRevoked : UnpairResult

    /** The server could not be told; the user must remove the device in the web UI. */
    data class NotRevoked(val why: String) : UnpairResult

    /** No key to sign the revocation with (lost); same advice as [NotRevoked]. */
    data object NoKey : UnpairResult
}

/** Live progress for the UI. */
data class LiveStatus(
    val running: Boolean = false,
    val phase: String = "",
    val currentItem: String? = null,
    val bytesSent: Long = 0,
    val bytesTotal: Long = 0,
    val waitReason: String? = null,
)

class GalleryApp : Application() {
    lateinit var graph: AppGraph
        private set

    override fun onCreate() {
        super.onCreate()
        graph = AppGraph(this)
        Notifications.createChannels(this)
        graph.onProcessStart()
    }
}

val Context.graph: AppGraph get() = (applicationContext as GalleryApp).graph

/** Process-wide singletons (manual DI). */
class AppGraph(val app: Application) {
    val settings = AppSettings(app)
    val db: GalleryDatabase by lazy { GalleryDatabase.open(app) }
    val secureStore = SecureStore(app)
    val scheduler = Scheduler(app)
    val scanner: MediaScanner by lazy { MediaScanner(app, db) }
    val http = GalleryClient.defaultHttpClient()
    val appScope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    /** Serialises sync runs (several workers may start in the same process). */
    val syncMutex = Mutex()
    val live = MutableStateFlow(LiveStatus())

    private val pairingState = MutableStateFlow(secureStore.load())
    val pairing: StateFlow<PairingState?> = pairingState.asStateFlow()

    @Volatile private var client: GalleryClient? = null

    val installMode: InstallMode by lazy {
        if (!BuildConfig.SYSTEM_INSTALL) return@lazy InstallMode.STANDARD
        val flags = app.applicationInfo.flags
        val system = flags and ApplicationInfo.FLAG_SYSTEM != 0
        val persistent = flags and ApplicationInfo.FLAG_PERSISTENT != 0
        val privileged = app.checkSelfPermission(PRIVILEGED_PROBE) == PackageManager.PERMISSION_GRANTED
        if (system && persistent && privileged) InstallMode.SYSTEM_PRIVILEGED else InstallMode.SYSTEM_BUILD_NOT_PRIVILEGED
    }

    /** The HTTP client for the paired server, or null when not paired (or the key was lost). */
    fun client(): GalleryClient? {
        val p = pairingState.value ?: return null
        client?.let { if (it.origin.value == p.origin) return it }
        val key = KeystoreDeviceKey.load(p.keyAlias) ?: run {
            Log.w(TAG, "device key is gone; the device must be paired again")
            return null
        }
        val origin = try {
            ServerOrigin.parse(p.origin)
        } catch (e: PairingFormatException) {
            Log.w(TAG, "stored origin is invalid", e)
            return null
        }
        return GalleryClient(origin, key, http).also { client = it }
    }

    /** Called by pairing once the server accepted the key. */
    fun onPaired(state: PairingState, pairedClient: GalleryClient) {
        secureStore.save(state)
        client = pairedClient
        pairingState.value = state
        scheduler.armAll(settings.current)
        scheduler.requestSync(settings.current, full = true)
        if (installMode == InstallMode.SYSTEM_PRIVILEGED) SystemModeController.start(app)
    }

    /**
     * Unpairs: revokes the device on the server (`DELETE /devices/self`, best effort), then
     * forgets the pairing — key, encrypted state, local database and scheduled work.
     * Cancels work first, then waits for a running sync to stop. Blocking network call:
     * run it off the main thread.
     */
    suspend fun unpair(): UnpairResult {
        scheduler.cancelAll()
        return syncMutex.withLock {
            val result = revokeOnServer()
            unpairLocked()
            result
        }
    }

    private fun revokeOnServer(): UnpairResult {
        val c = client() ?: return UnpairResult.NoKey
        return try {
            c.revokeSelf()
            UnpairResult.Revoked
        } catch (e: DeviceRevokedException) {
            UnpairResult.AlreadyRevoked
        } catch (e: ApiException) {
            if (e.code == ErrorCodes.INVALID_TOKEN) UnpairResult.AlreadyRevoked else UnpairResult.NotRevoked("${e.code}, HTTP ${e.status}")
        } catch (e: IOException) {
            UnpairResult.NotRevoked(e.message ?: e.javaClass.simpleName)
        } catch (e: RuntimeException) {
            // Keystore failures surface as runtime exceptions on some devices; unpair anyway.
            Log.w(TAG, "revocation failed", e)
            UnpairResult.NotRevoked(e.message ?: e.javaClass.simpleName)
        }
    }

    /** [unpair] for a caller that already holds [syncMutex]. */
    fun unpairLocked() {
        scheduler.cancelAll()
        SystemModeController.stop()
        client = null
        pairingState.value?.let { KeystoreDeviceKey.delete(it.keyAlias) }
        secureStore.clear()
        pairingState.value = null
        db.wipe()
        scanner.clear()
        SyncWorker.clearFlags(app)
        settings.cachedRules = null
        settings.serverCursor = null
        live.value = LiveStatus()
    }

    fun onProcessStart() {
        if (pairingState.value == null) return
        scheduler.armAll(settings.current)
        if (installMode == InstallMode.SYSTEM_PRIVILEGED) {
            // Persistent process: started at boot by the system without user interaction.
            SystemModeController.start(app)
        }
    }

    companion object {
        private const val TAG = "AppGraph"

        /** Granted only to a whitelisted privileged app (privapp-permissions XML). */
        const val PRIVILEGED_PROBE = "android.permission.START_FOREGROUND_SERVICES_FROM_BACKGROUND"
    }
}

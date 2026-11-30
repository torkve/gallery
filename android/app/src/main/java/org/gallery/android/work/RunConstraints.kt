package org.gallery.android.work

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiInfo
import android.net.wifi.WifiManager
import android.os.BatteryManager
import android.os.Build
import androidx.core.content.ContextCompat
import org.gallery.android.R
import org.gallery.android.settings.NetworkPolicy
import org.gallery.android.settings.UploadSettings
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * The user's upload conditions, checked before and during a run. WorkManager constraints
 * (network type, charging, battery-not-low) keep the job from starting needlessly; this
 * check is the authoritative one and also covers what WorkManager cannot express (Wi-Fi
 * transport, SSID allow-list, an exact battery level).
 */
class RunConstraints(private val context: Context, private val settings: () -> UploadSettings) {
    private var cachedSsid: Pair<Long, String?>? = null

    /** Null when uploads may run now, otherwise a user-facing reason. */
    fun violation(): String? {
        val s = settings()
        if (s.paused) return context.getString(R.string.wait_paused)
        val cm = context.getSystemService(ConnectivityManager::class.java)
        val network = cm.activeNetwork ?: return context.getString(R.string.wait_no_network)
        val caps = cm.getNetworkCapabilities(network) ?: return context.getString(R.string.wait_no_network)
        if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) return context.getString(R.string.wait_no_network)
        val wifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
        val ethernet = caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
        when (s.network) {
            NetworkPolicy.UNMETERED -> if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)) {
                return context.getString(R.string.wait_metered)
            }
            NetworkPolicy.WIFI_ANY -> if (!wifi && !ethernet) return context.getString(R.string.wait_wifi)
            NetworkPolicy.ANY -> Unit
        }
        if (s.allowedSsids.isNotEmpty()) {
            if (!wifi) return context.getString(R.string.wait_wifi)
            if (!hasLocationPermission()) return context.getString(R.string.wait_ssid_permission)
            val ssid = currentSsid(cm, network) ?: return context.getString(R.string.wait_ssid_unknown)
            if (s.allowedSsids.none { it == ssid }) return context.getString(R.string.wait_ssid, ssid)
        }
        val battery = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        val status = battery?.getIntExtra(BatteryManager.EXTRA_STATUS, -1) ?: -1
        val charging = status == BatteryManager.BATTERY_STATUS_CHARGING || status == BatteryManager.BATTERY_STATUS_FULL
        if (s.requireCharging && !charging) return context.getString(R.string.wait_charging)
        if (!charging && s.minBatteryPercent > 0) {
            val level = battery?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
            val scale = battery?.getIntExtra(BatteryManager.EXTRA_SCALE, -1) ?: -1
            if (level >= 0 && scale > 0 && level * 100 / scale < s.minBatteryPercent) {
                return context.getString(R.string.wait_battery, s.minBatteryPercent)
            }
        }
        return null
    }

    private fun hasLocationPermission(): Boolean {
        fun granted(p: String) = ContextCompat.checkSelfPermission(context, p) == PackageManager.PERMISSION_GRANTED
        if (!granted(Manifest.permission.ACCESS_FINE_LOCATION)) return false
        return Build.VERSION.SDK_INT < Build.VERSION_CODES.Q || granted(Manifest.permission.ACCESS_BACKGROUND_LOCATION)
    }

    /** SSID without quotes, or null if the platform will not tell (location off, no permission). */
    private fun currentSsid(cm: ConnectivityManager, network: Network): String? {
        val now = System.currentTimeMillis()
        cachedSsid?.let { (at, v) -> if (now - at < SSID_CACHE_MILLIS) return v }
        val ssid = (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) ssidFromCallback(cm, network) else null)
            ?: legacySsid()
        cachedSsid = now to ssid
        return ssid
    }

    /** API 31+: location info is only included for callbacks with FLAG_INCLUDE_LOCATION_INFO. */
    private fun ssidFromCallback(cm: ConnectivityManager, network: Network): String? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return null
        var result: String? = null
        val latch = CountDownLatch(1)
        val cb = object : ConnectivityManager.NetworkCallback(FLAG_INCLUDE_LOCATION_INFO) {
            override fun onCapabilitiesChanged(n: Network, caps: NetworkCapabilities) {
                if (n == network) {
                    result = (caps.transportInfo as? WifiInfo)?.ssid?.let(::cleanSsid)
                    latch.countDown()
                }
            }
        }
        val request = NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI).build()
        try {
            cm.registerNetworkCallback(request, cb)
            latch.await(2, TimeUnit.SECONDS)
        } catch (_: RuntimeException) {
            return null
        } finally {
            try {
                cm.unregisterNetworkCallback(cb)
            } catch (_: IllegalArgumentException) {
            }
        }
        return result
    }

    @Suppress("DEPRECATION")
    private fun legacySsid(): String? {
        val wm = context.applicationContext.getSystemService(WifiManager::class.java) ?: return null
        return wm.connectionInfo?.ssid?.let(::cleanSsid)
    }

    private fun cleanSsid(raw: String): String? {
        if (raw == WifiManager.UNKNOWN_SSID || raw.isBlank()) return null
        return raw.removeSurrounding("\"")
    }

    private companion object {
        const val SSID_CACHE_MILLIS = 60_000L
    }
}

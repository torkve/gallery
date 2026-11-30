package org.gallery.android.security

import android.content.Context
import android.os.Build
import android.provider.Settings
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.gallery.android.R
import org.gallery.android.core.api.ApiException
import org.gallery.android.core.api.ErrorCodes
import org.gallery.android.core.api.GalleryClient
import org.gallery.android.core.pairing.PairingPayload
import org.gallery.android.graph
import java.io.IOException
import java.security.GeneralSecurityException

sealed interface PairingOutcome {
    data class Paired(val state: PairingState) : PairingOutcome
    data class Failed(val message: String) : PairingOutcome
}

/** PROTOCOL.md §3.2: create the key, `POST /devices/pair` with DPoP, store the result. */
class PairingController(private val context: Context) {
    suspend fun pair(payload: PairingPayload, deviceName: String): PairingOutcome = withContext(Dispatchers.IO) {
        val graph = context.graph
        val key = try {
            KeystoreDeviceKey.create(context)
        } catch (e: GeneralSecurityException) {
            return@withContext PairingOutcome.Failed(context.getString(R.string.pair_err_key, e.message ?: ""))
        } catch (e: RuntimeException) {
            return@withContext PairingOutcome.Failed(context.getString(R.string.pair_err_key, e.message ?: ""))
        }
        val client = GalleryClient(payload.server, key, graph.http)
        try {
            val resp = client.pair(payload.code, deviceName)
            val state = PairingState(
                origin = payload.server.value,
                deviceId = resp.deviceId,
                keyAlias = KeystoreDeviceKey.DEFAULT_ALIAS,
                username = resp.user.username,
                displayName = resp.user.displayName,
                scopes = resp.token.scopes,
                pairedAt = System.currentTimeMillis(),
            )
            graph.onPaired(state, client)
            PairingOutcome.Paired(state)
        } catch (e: ApiException) {
            KeystoreDeviceKey.delete()
            PairingOutcome.Failed(
                when (e.code) {
                    ErrorCodes.PAIRING_CODE_INVALID -> context.getString(R.string.pair_err_code)
                    // The key is registered already: the next attempt generates a new key
                    // and needs a new code (§3.2).
                    ErrorCodes.ALREADY_EXISTS -> context.getString(R.string.pair_err_exists)
                    ErrorCodes.INVALID_DPOP_PROOF -> context.getString(R.string.pair_err_proof)
                    ErrorCodes.RATE_LIMITED -> (e.retryAfterSeconds ?: 60L).toInt().let { context.resources.getQuantityString(R.plurals.pair_err_rate, it, it) }
                    // The creating user's role cannot grant a requested scope (§3.1), or the
                    // account lost the role meanwhile.
                    ErrorCodes.FORBIDDEN, ErrorCodes.SCOPE_MISSING -> context.getString(R.string.pair_err_forbidden, e.code)
                    else -> context.getString(R.string.pair_err_server, e.code, e.status)
                },
            )
        } catch (e: IOException) {
            KeystoreDeviceKey.delete()
            PairingOutcome.Failed(context.getString(R.string.pair_err_network, e.message ?: e.javaClass.simpleName))
        } catch (e: GeneralSecurityException) {
            KeystoreDeviceKey.delete()
            PairingOutcome.Failed(context.getString(R.string.pair_err_key, e.message ?: ""))
        }
    }

    companion object {
        fun defaultDeviceName(context: Context): String {
            val name = Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
            if (!name.isNullOrBlank()) return name
            val model = Build.MODEL.orEmpty()
            val maker = Build.MANUFACTURER.orEmpty()
            return if (model.startsWith(maker, ignoreCase = true)) model else "$maker $model".trim()
        }
    }
}

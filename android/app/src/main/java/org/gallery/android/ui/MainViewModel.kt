package org.gallery.android.ui

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.gallery.android.R
import org.gallery.android.UnpairResult
import org.gallery.android.core.api.SyncRules
import org.gallery.android.core.pairing.PairingFormatException
import org.gallery.android.core.pairing.PairingPayload
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import org.gallery.android.data.BucketEntity
import org.gallery.android.data.RunLogEntity
import org.gallery.android.graph
import org.gallery.android.security.KeyProtection
import org.gallery.android.security.KeystoreDeviceKey
import org.gallery.android.security.PairingController
import org.gallery.android.security.PairingOutcome
import org.gallery.android.settings.UploadSettings
import org.gallery.android.work.SyncWorker

class MainViewModel(app: Application) : AndroidViewModel(app) {
    private val graph = app.graph
    private val started = SharingStarted.WhileSubscribed(5_000)

    val pairing = graph.pairing
    val settings: StateFlow<UploadSettings> = graph.settings.flow
    val live = graph.live
    val installMode = graph.installMode

    val counts: StateFlow<Map<AssetState, Int>> = graph.db.assets().stateCounts()
        .map { rows -> rows.associate { it.state to it.count } }
        .stateIn(viewModelScope, started, emptyMap())
    val recent: StateFlow<List<AssetEntity>> = graph.db.assets().recent(300).stateIn(viewModelScope, started, emptyList())
    val problems: StateFlow<List<AssetEntity>> = graph.db.assets().problems(300).stateIn(viewModelScope, started, emptyList())
    val buckets: StateFlow<List<BucketEntity>> = graph.db.buckets().observeAll().stateIn(viewModelScope, started, emptyList())
    val runLog: StateFlow<List<RunLogEntity>> = graph.db.runLog().recent(20).stateIn(viewModelScope, started, emptyList())

    private val rulesState = MutableStateFlow(graph.settings.cachedRules)
    val rules: StateFlow<SyncRules?> = rulesState.asStateFlow()

    private val keyProtectionState = MutableStateFlow(KeyProtection.UNKNOWN)
    val keyProtection: StateFlow<KeyProtection> = keyProtectionState.asStateFlow()

    // ---- pairing ---------------------------------------------------------------------

    private val pendingPayloadState = MutableStateFlow<PairingPayload?>(null)
    val pendingPayload: StateFlow<PairingPayload?> = pendingPayloadState.asStateFlow()
    private val pairingBusyState = MutableStateFlow(false)
    val pairingBusy: StateFlow<Boolean> = pairingBusyState.asStateFlow()
    private val pairingErrorState = MutableStateFlow<String?>(null)
    val pairingError: StateFlow<String?> = pairingErrorState.asStateFlow()

    val defaultDeviceName: String = PairingController.defaultDeviceName(app)

    /** A scanned or pasted payload; shown to the user for confirmation (§3.1). */
    fun onPairingText(text: String) {
        try {
            pendingPayloadState.value = PairingPayload.parse(text)
            pairingErrorState.value = null
        } catch (e: PairingFormatException) {
            pairingErrorState.value = getApplication<Application>().getString(R.string.pair_err_format, e.message ?: "")
        }
    }

    fun cancelPairing() {
        pendingPayloadState.value = null
    }

    fun confirmPairing(deviceName: String) {
        val payload = pendingPayloadState.value ?: return
        pairingBusyState.value = true
        viewModelScope.launch {
            val outcome = PairingController(getApplication()).pair(payload, deviceName.trim().ifEmpty { defaultDeviceName })
            pairingBusyState.value = false
            pendingPayloadState.value = null
            pairingErrorState.value = (outcome as? PairingOutcome.Failed)?.message
            // The status screen shows the new key's protection level (read in refresh()).
            if (outcome is PairingOutcome.Paired) refresh()
        }
    }

    // ---- actions ---------------------------------------------------------------------

    /** On every resume of the UI (and after pairing). */
    fun refresh() {
        rulesState.value = graph.settings.cachedRules
        viewModelScope.launch(Dispatchers.IO) {
            val alias = graph.pairing.value?.keyAlias ?: return@launch
            // Opening the app is a sync trigger (cheap: KEEP, generation-based scan); a running
            // process otherwise waits for the next MediaStore change or the 6-hourly sweep.
            graph.scheduler.requestSync(graph.settings.current, full = false)
            keyProtectionState.value = KeystoreDeviceKey.load(alias)?.protection() ?: KeyProtection.UNKNOWN
        }
    }

    /** User-initiated: also lifts a server back-off once (e.g. after freeing server space). */
    fun syncNow() {
        viewModelScope.launch(Dispatchers.IO) {
            SyncWorker.setNotBefore(getApplication(), 0)
            graph.db.assets().clearBackoff()
            graph.scheduler.requestSync(graph.settings.current, full = true)
        }
    }

    fun retryFailed() {
        viewModelScope.launch(Dispatchers.IO) {
            graph.db.assets().retryFailed()
            graph.scheduler.requestSync(graph.settings.current, full = false)
        }
    }

    fun setBucketIncluded(bucket: BucketEntity, included: Boolean) {
        viewModelScope.launch(Dispatchers.IO) {
            graph.db.buckets().upsert(bucket.copy(included = included, userSet = true))
            graph.scanner.reevaluateExclusions(graph.settings.current, graph.settings.cachedRules?.screenshots == "exclude")
            graph.scheduler.requestSync(graph.settings.current, full = false)
        }
    }

    fun updateSettings(change: (UploadSettings) -> UploadSettings) {
        val before = graph.settings.current
        graph.settings.update(change)
        val after = graph.settings.current
        if (after == before) return
        viewModelScope.launch(Dispatchers.IO) {
            if (after.backupVideos != before.backupVideos || after.includeNewFolders != before.includeNewFolders) {
                graph.scanner.reevaluateExclusions(after, graph.settings.cachedRules?.screenshots == "exclude")
            }
            graph.scheduler.onSettingsChanged(after)
        }
    }

    private val unpairBusyState = MutableStateFlow(false)
    val unpairBusy: StateFlow<Boolean> = unpairBusyState.asStateFlow()
    private val unpairNoticeState = MutableStateFlow<UnpairNotice?>(null)

    /** What the last unpair did on the server, shown on the pairing screen. */
    val unpairNotice: StateFlow<UnpairNotice?> = unpairNoticeState.asStateFlow()

    fun dismissUnpairNotice() {
        unpairNoticeState.value = null
    }

    fun unpair(done: () -> Unit) {
        if (unpairBusyState.value) return
        unpairBusyState.value = true
        // App scope + NonCancellable: leaving the screen must not abandon a half-done unpair
        // (it may wait for a running upload to reach its next stop check).
        graph.appScope.launch(Dispatchers.IO + NonCancellable) {
            val result = graph.unpair()
            val app = getApplication<Application>()
            unpairNoticeState.value = when (result) {
                UnpairResult.Revoked -> UnpairNotice(app.getString(R.string.unpair_done), warning = false)
                UnpairResult.AlreadyRevoked -> UnpairNotice(app.getString(R.string.unpair_already_revoked), warning = false)
                is UnpairResult.NotRevoked -> UnpairNotice(app.getString(R.string.unpair_unreachable, result.why), warning = true)
                UnpairResult.NoKey -> UnpairNotice(app.getString(R.string.unpair_no_key), warning = true)
            }
            unpairBusyState.value = false
            withContext(Dispatchers.Main) { done() }
        }
    }
}

/** The outcome of an unpair for the user; [warning]: the server may still list the device. */
data class UnpairNotice(val message: String, val warning: Boolean)

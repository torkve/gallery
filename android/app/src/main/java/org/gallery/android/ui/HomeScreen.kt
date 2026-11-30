package org.gallery.android.ui

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import android.text.format.DateUtils
import android.text.format.Formatter
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.core.net.toUri
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.gallery.android.InstallMode
import org.gallery.android.R
import org.gallery.android.data.AssetState
import org.gallery.android.media.MediaAccess
import org.gallery.android.media.MediaPermissions
import org.gallery.android.security.KeyProtection

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HomeScreen(vm: MainViewModel) {
    var tab by rememberSaveable { mutableIntStateOf(0) }
    val titles = listOf(R.string.tab_status, R.string.tab_history, R.string.tab_folders, R.string.tab_settings)
    Scaffold(
        topBar = { TopAppBar(title = { Text(stringResource(R.string.app_name)) }) },
    ) { padding ->
        Column(Modifier.padding(padding).fillMaxSize()) {
            PrimaryTabRow(selectedTabIndex = tab) {
                titles.forEachIndexed { i, t ->
                    Tab(selected = tab == i, onClick = { tab = i }, text = { Text(stringResource(t), maxLines = 1) })
                }
            }
            when (tab) {
                0 -> StatusTab(vm)
                1 -> HistoryTab(vm)
                2 -> FoldersTab(vm)
                else -> SettingsTab(vm)
            }
        }
    }
}

/** Re-reads permission state every time the app comes to the foreground. */
@Composable
fun rememberMediaPermissions(): MediaPermissions {
    val context = LocalContext.current
    var perms by remember { mutableStateOf(MediaPermissions.of(context)) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { perms = MediaPermissions.of(context) }
    return perms
}

@Composable
private fun StatusTab(vm: MainViewModel) {
    val context = LocalContext.current
    val pairing by vm.pairing.collectAsStateWithLifecycle()
    val counts by vm.counts.collectAsStateWithLifecycle()
    val live by vm.live.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val runLog by vm.runLog.collectAsStateWithLifecycle()
    val protection by vm.keyProtection.collectAsStateWithLifecycle()
    val perms = rememberMediaPermissions()
    var resumeTick by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { resumeTick++ }

    val mediaLauncher = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        vm.syncNow()
    }
    val requestMedia = {
        val wanted = MediaPermissions.requestList().toMutableList()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) wanted += Manifest.permission.ACCESS_MEDIA_LOCATION
        mediaLauncher.launch(wanted.toTypedArray())
    }
    val notifLauncher = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { }

    Column(
        Modifier.verticalScroll(rememberScrollState()).padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        pairing?.let { p ->
            InfoCard {
                Text(stringResource(R.string.status_server), style = MaterialTheme.typography.labelMedium)
                Text(p.origin, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.status_account, p.displayName, p.deviceId))
                Text(
                    stringResource(
                        when (protection) {
                            KeyProtection.STRONGBOX -> R.string.status_key_strongbox
                            KeyProtection.TRUSTED_ENVIRONMENT -> R.string.status_key_tee
                            KeyProtection.SOFTWARE -> R.string.status_key_software
                            KeyProtection.UNKNOWN -> R.string.status_key_unknown
                        },
                    ),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }

        when (perms.access) {
            MediaAccess.NONE -> WarningCard(stringResource(R.string.perm_none_title), stringResource(R.string.perm_none_text)) {
                Button(onClick = requestMedia) { Text(stringResource(R.string.perm_grant)) }
            }
            MediaAccess.PARTIAL -> WarningCard(stringResource(R.string.perm_partial_title), stringResource(R.string.perm_partial_text)) {
                Button(onClick = requestMedia) { Text(stringResource(R.string.perm_allow_all)) }
            }
            MediaAccess.FULL -> if (!perms.location) {
                WarningCard(stringResource(R.string.perm_location_title), stringResource(R.string.perm_location_text)) {
                    Button(onClick = requestMedia) { Text(stringResource(R.string.perm_grant)) }
                }
            }
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            WarningCard(stringResource(R.string.perm_notifications_title), stringResource(R.string.perm_notifications_text)) {
                Button(onClick = { notifLauncher.launch(Manifest.permission.POST_NOTIFICATIONS) }) {
                    Text(stringResource(R.string.perm_grant))
                }
            }
        }
        ModeCard(vm.installMode, context, resumeTick)

        InfoCard {
            if (live.running) {
                Text(live.phase, style = MaterialTheme.typography.titleSmall)
                live.currentItem?.let { name ->
                    Text(
                        stringResource(
                            R.string.status_progress, name,
                            Formatter.formatShortFileSize(context, live.bytesSent),
                            Formatter.formatShortFileSize(context, live.bytesTotal),
                        ),
                        style = MaterialTheme.typography.bodySmall,
                    )
                    if (live.bytesTotal > 0) {
                        LinearProgressIndicator(
                            progress = { (live.bytesSent.toFloat() / live.bytesTotal).coerceIn(0f, 1f) },
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                }
            } else {
                Text(
                    live.waitReason?.let { stringResource(R.string.status_waiting, it) } ?: stringResource(R.string.status_idle),
                    style = MaterialTheme.typography.titleSmall,
                )
            }
            val pending = listOf(AssetState.DISCOVERED, AssetState.HASHED, AssetState.READY, AssetState.UPLOADING)
                .sumOf { counts[it] ?: 0 }
            CountRow(stringResource(R.string.status_uploaded), counts[AssetState.DONE] ?: 0)
            CountRow(stringResource(R.string.status_pending), pending)
            CountRow(stringResource(R.string.status_failed), counts[AssetState.FAILED] ?: 0)
            CountRow(stringResource(R.string.status_excluded), counts[AssetState.EXCLUDED] ?: 0)
            CountRow(stringResource(R.string.status_ignored), counts[AssetState.IGNORED] ?: 0)
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(onClick = vm::syncNow, enabled = !settings.paused) { Text(stringResource(R.string.status_sync_now)) }
            if ((counts[AssetState.FAILED] ?: 0) > 0) {
                OutlinedButton(onClick = vm::retryFailed) { Text(stringResource(R.string.status_retry_failed)) }
            }
        }
        OutlinedButton(onClick = { vm.updateSettings { it.copy(paused = !it.paused) } }) {
            Text(stringResource(if (settings.paused) R.string.status_resume else R.string.status_pause))
        }

        if (runLog.isNotEmpty()) {
            Text(stringResource(R.string.status_recent_runs), style = MaterialTheme.typography.titleSmall)
            runLog.forEach { e ->
                Text(
                    DateUtils.getRelativeTimeSpanString(e.at).toString() + " — " + e.summary,
                    style = MaterialTheme.typography.bodySmall,
                    color = if (e.error) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface,
                )
            }
        }
    }
}

@Composable
private fun ModeCard(mode: InstallMode, context: Context, resumeTick: Int) {
    when (mode) {
        InstallMode.STANDARD -> {
            val pm = context.getSystemService(PowerManager::class.java)
            // resumeTick forces re-evaluation after returning from the system dialog.
            val exempt = remember(resumeTick) { pm.isIgnoringBatteryOptimizations(context.packageName) }
            if (exempt) {
                InfoCard { Text(stringResource(R.string.mode_standard_ok), style = MaterialTheme.typography.bodySmall) }
            } else {
                WarningCard(stringResource(R.string.mode_standard_title), stringResource(R.string.mode_standard_text)) {
                    Button(onClick = { requestBatteryExemption(context) }) { Text(stringResource(R.string.mode_standard_exempt)) }
                }
            }
        }
        InstallMode.SYSTEM_PRIVILEGED ->
            InfoCard { Text(stringResource(R.string.mode_system_ok), style = MaterialTheme.typography.bodySmall) }
        InstallMode.SYSTEM_BUILD_NOT_PRIVILEGED ->
            WarningCard(stringResource(R.string.app_name), stringResource(R.string.mode_system_bad)) {}
    }
}

@SuppressLint("BatteryLife") // a backup app is an accepted use of the direct exemption prompt
private fun requestBatteryExemption(context: Context) {
    val direct = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, ("package:" + context.packageName).toUri())
    try {
        context.startActivity(direct)
    } catch (_: android.content.ActivityNotFoundException) {
        context.startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
    }
}

@Composable
private fun CountRow(label: String, value: Int) {
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
        Text(label)
        Text(value.toString(), style = MaterialTheme.typography.titleSmall)
    }
}

@Composable
fun InfoCard(content: @Composable () -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) { content() }
    }
}

@Composable
fun WarningCard(title: String, text: String, actions: @Composable () -> Unit) {
    Card(
        Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.errorContainer),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(title, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.onErrorContainer)
            Text(text, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onErrorContainer)
            actions()
        }
    }
}

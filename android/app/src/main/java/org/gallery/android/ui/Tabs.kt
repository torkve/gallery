package org.gallery.android.ui

import android.Manifest
import android.content.Intent
import android.os.Build
import android.provider.Settings
import android.text.format.DateUtils
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.core.net.toUri
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.gallery.android.R
import org.gallery.android.data.AssetEntity
import org.gallery.android.data.AssetState
import org.gallery.android.media.MediaAccess
import org.gallery.android.settings.NetworkPolicy

// ---- history -----------------------------------------------------------------------

@Composable
fun HistoryTab(vm: MainViewModel) {
    var problemsOnly by rememberSaveable { mutableStateOf(false) }
    val recent by vm.recent.collectAsStateWithLifecycle()
    val problems by vm.problems.collectAsStateWithLifecycle()
    val items = if (problemsOnly) problems else recent
    Column(Modifier.padding(horizontal = 16.dp)) {
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.padding(vertical = 8.dp)) {
            FilterChip(selected = !problemsOnly, onClick = { problemsOnly = false }, label = { Text(stringResource(R.string.history_all)) })
            FilterChip(selected = problemsOnly, onClick = { problemsOnly = true }, label = { Text(stringResource(R.string.history_problems)) })
        }
        if (items.isEmpty()) {
            Text(stringResource(R.string.history_empty), modifier = Modifier.padding(top = 16.dp))
        }
        LazyColumn(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            items(items, key = { it.localId }) { a -> HistoryRow(a) }
        }
    }
}

@Composable
private fun HistoryRow(a: AssetEntity) {
    Column(Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            Text(a.displayName, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f), maxLines = 1)
            Text(
                stringResource(if (a.deletedLocally) R.string.state_deleted else stateLabel(a.state)),
                style = MaterialTheme.typography.labelMedium,
                color = if (a.state == AssetState.FAILED) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.primary,
            )
        }
        Text(
            listOfNotNull(a.bucketName, DateUtils.getRelativeTimeSpanString(a.updatedAt).toString()).joinToString(" · "),
            style = MaterialTheme.typography.bodySmall,
        )
        a.lastError?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error) }
        HorizontalDivider(Modifier.padding(top = 6.dp))
    }
}

private fun stateLabel(s: AssetState): Int = when (s) {
    AssetState.DISCOVERED -> R.string.state_discovered
    AssetState.HASHED -> R.string.state_hashed
    AssetState.READY -> R.string.state_ready
    AssetState.UPLOADING -> R.string.state_uploading
    AssetState.DONE -> R.string.state_done
    AssetState.IGNORED -> R.string.state_ignored
    AssetState.FAILED -> R.string.state_failed
    AssetState.EXCLUDED -> R.string.state_excluded
}

// ---- folders -----------------------------------------------------------------------

@Composable
fun FoldersTab(vm: MainViewModel) {
    val buckets by vm.buckets.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val perms = rememberMediaPermissions()
    LazyColumn(Modifier.padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        item {
            Text(stringResource(R.string.folders_intro), modifier = Modifier.padding(vertical = 8.dp))
            if (perms.access == MediaAccess.PARTIAL) {
                Text(stringResource(R.string.folders_partial_note), color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodySmall)
            }
            SwitchRow(stringResource(R.string.folders_new_default), settings.includeNewFolders) { v ->
                vm.updateSettings { it.copy(includeNewFolders = v) }
            }
            HorizontalDivider()
            if (buckets.isEmpty()) Text(stringResource(R.string.folders_empty), modifier = Modifier.padding(top = 12.dp))
        }
        items(buckets, key = { it.bucketId }) { b ->
            Column {
                SwitchRow(b.name, b.included, subtitle = b.relativePath) { v -> vm.setBucketIncluded(b, v) }
            }
        }
    }
}

// ---- settings ------------------------------------------------------------------------

@Composable
fun SettingsTab(vm: MainViewModel) {
    val context = LocalContext.current
    val settings by vm.settings.collectAsStateWithLifecycle()
    val rules by vm.rules.collectAsStateWithLifecycle()
    var ssidText by rememberSaveable(settings.allowedSsids) { mutableStateOf(settings.allowedSsids.joinToString("\n")) }
    var confirmUnpair by rememberSaveable { mutableStateOf(false) }
    val unpairBusy by vm.unpairBusy.collectAsStateWithLifecycle()
    val fineLauncher = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { }

    Column(
        Modifier.verticalScroll(rememberScrollState()).padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text(stringResource(R.string.settings_network), style = MaterialTheme.typography.titleSmall)
        listOf(
            NetworkPolicy.UNMETERED to R.string.settings_network_unmetered,
            NetworkPolicy.WIFI_ANY to R.string.settings_network_wifi,
            NetworkPolicy.ANY to R.string.settings_network_any,
        ).forEach { (policy, label) ->
            Row(
                Modifier.fillMaxWidth().selectable(
                    selected = settings.network == policy,
                    onClick = { vm.updateSettings { it.copy(network = policy) } },
                    role = Role.RadioButton,
                ),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                RadioButton(selected = settings.network == policy, onClick = null)
                Text(stringResource(label), modifier = Modifier.padding(start = 8.dp))
            }
        }

        OutlinedTextField(
            value = ssidText,
            onValueChange = { ssidText = it },
            label = { Text(stringResource(R.string.settings_ssids)) },
            modifier = Modifier.fillMaxWidth(),
            minLines = 2,
        )
        Text(stringResource(R.string.settings_ssids_permission), style = MaterialTheme.typography.bodySmall)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(onClick = {
                val list = ssidText.split('\n', ',').map { it.trim() }.filter { it.isNotEmpty() }.distinct()
                vm.updateSettings { it.copy(allowedSsids = list) }
            }) { Text(stringResource(R.string.settings_save)) }
            OutlinedButton(onClick = {
                // Background location must be requested separately after foreground location (API 30+).
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                    context.checkSelfPermission(Manifest.permission.ACCESS_FINE_LOCATION) == android.content.pm.PackageManager.PERMISSION_GRANTED
                ) {
                    context.startActivity(
                        Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, ("package:" + context.packageName).toUri()),
                    )
                } else {
                    val perms = mutableListOf(Manifest.permission.ACCESS_FINE_LOCATION, Manifest.permission.ACCESS_COARSE_LOCATION)
                    if (Build.VERSION.SDK_INT == Build.VERSION_CODES.Q) perms += Manifest.permission.ACCESS_BACKGROUND_LOCATION
                    fineLauncher.launch(perms.toTypedArray())
                }
            }) { Text(stringResource(R.string.settings_ssids_grant)) }
        }
        HorizontalDivider()

        SwitchRow(stringResource(R.string.settings_charging), settings.requireCharging) { v ->
            vm.updateSettings { it.copy(requireCharging = v) }
        }
        Text(
            if (settings.minBatteryPercent > 0) {
                stringResource(R.string.settings_battery, settings.minBatteryPercent)
            } else {
                stringResource(R.string.settings_battery_off)
            },
        )
        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            BATTERY_PRESETS.forEach { pct ->
                FilterChip(
                    selected = settings.minBatteryPercent == pct,
                    onClick = { vm.updateSettings { it.copy(minBatteryPercent = pct) } },
                    label = { Text(if (pct == 0) "—" else "$pct%") },
                )
            }
        }
        SwitchRow(stringResource(R.string.settings_videos), settings.backupVideos) { v ->
            vm.updateSettings { it.copy(backupVideos = v) }
        }
        HorizontalDivider()

        SwitchRow(stringResource(R.string.settings_deletions), settings.propagateDeletions) { v ->
            vm.updateSettings { it.copy(propagateDeletions = v) }
        }
        Text(
            when (rules?.propagateDeletions) {
                true -> stringResource(R.string.settings_deletions_server_on)
                false -> stringResource(R.string.settings_deletions_server_off)
                null -> stringResource(R.string.settings_rules_unknown)
            },
            style = MaterialTheme.typography.bodySmall,
        )
        HorizontalDivider()

        Button(enabled = !unpairBusy, onClick = { confirmUnpair = true }) { Text(stringResource(R.string.settings_unpair)) }
        if (unpairBusy) Text(stringResource(R.string.settings_unpair_busy))
    }

    if (confirmUnpair) {
        AlertDialog(
            onDismissRequest = { confirmUnpair = false },
            title = { Text(stringResource(R.string.settings_unpair_title)) },
            text = { Text(stringResource(R.string.settings_unpair_text)) },
            confirmButton = {
                TextButton(onClick = {
                    confirmUnpair = false
                    vm.unpair { }
                }) { Text(stringResource(R.string.settings_unpair_confirm)) }
            },
            dismissButton = { TextButton(onClick = { confirmUnpair = false }) { Text(stringResource(R.string.pair_cancel)) } },
        )
    }
}

@Composable
private fun SwitchRow(label: String, checked: Boolean, subtitle: String? = null, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Column(Modifier.weight(1f)) {
            Text(label)
            subtitle?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        }
        Switch(checked = checked, onCheckedChange = onChange)
    }
}

private val BATTERY_PRESETS = listOf(0, 15, 30, 50)

package org.gallery.android.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Handler
import android.os.Looper
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import org.gallery.android.R
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

@Composable
fun PairingScreen(vm: MainViewModel) {
    val context = LocalContext.current
    val busy by vm.pairingBusy.collectAsStateWithLifecycle()
    val error by vm.pairingError.collectAsStateWithLifecycle()
    val pending by vm.pendingPayload.collectAsStateWithLifecycle()
    val unpairNotice by vm.unpairNotice.collectAsStateWithLifecycle()
    var scanning by rememberSaveable { mutableStateOf(false) }
    var pasted by rememberSaveable { mutableStateOf("") }
    var cameraDenied by rememberSaveable { mutableStateOf(false) }
    val cameraLauncher = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        scanning = granted
        cameraDenied = !granted
    }

    Surface(Modifier.fillMaxSize()) {
        Column(
            Modifier.safeDrawingPadding().padding(20.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            Text(stringResource(R.string.pair_title), style = MaterialTheme.typography.headlineSmall)
            unpairNotice?.let { n ->
                Text(n.message, color = if (n.warning) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface)
                TextButton(onClick = vm::dismissUnpairNotice) { Text(stringResource(R.string.notice_dismiss)) }
            }
            Text(stringResource(R.string.pair_intro))
            if (scanning && pending == null) {
                Text(stringResource(R.string.pair_scan_hint), style = MaterialTheme.typography.bodySmall)
                QrScanner(
                    onResult = { text ->
                        scanning = false
                        vm.onPairingText(text)
                    },
                    modifier = Modifier.fillMaxWidth().aspectRatio(1f),
                )
                OutlinedButton(onClick = { scanning = false }) { Text(stringResource(R.string.pair_cancel)) }
            } else {
                Button(
                    enabled = !busy,
                    onClick = {
                        if (ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                            scanning = true
                        } else {
                            cameraLauncher.launch(Manifest.permission.CAMERA)
                        }
                    },
                ) { Text(stringResource(R.string.pair_scan)) }
            }
            if (cameraDenied) Text(stringResource(R.string.pair_camera_denied), color = MaterialTheme.colorScheme.error)
            OutlinedTextField(
                value = pasted,
                onValueChange = { pasted = it },
                label = { Text(stringResource(R.string.pair_paste_label)) },
                placeholder = { Text(stringResource(R.string.pair_paste_hint)) },
                modifier = Modifier.fillMaxWidth(),
                enabled = !busy,
            )
            Button(enabled = !busy && pasted.isNotBlank(), onClick = { vm.onPairingText(pasted) }) {
                Text(stringResource(R.string.pair_continue))
            }
            if (busy) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    CircularProgressIndicator()
                    Text(stringResource(R.string.pair_busy))
                }
            }
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        }
    }

    pending?.let { payload ->
        if (!busy) {
            var name by rememberSaveable { mutableStateOf(vm.defaultDeviceName) }
            AlertDialog(
                onDismissRequest = vm::cancelPairing,
                title = { Text(stringResource(R.string.pair_confirm_title)) },
                text = {
                    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        // The server origin is shown before connecting (PROTOCOL.md §3.1).
                        Text(stringResource(R.string.pair_confirm_text, payload.server.value))
                        OutlinedTextField(value = name, onValueChange = { name = it },
                            label = { Text(stringResource(R.string.pair_device_name)) }, singleLine = true)
                    }
                },
                confirmButton = { TextButton(onClick = { vm.confirmPairing(name) }) { Text(stringResource(R.string.pair_connect)) } },
                dismissButton = { TextButton(onClick = vm::cancelPairing) { Text(stringResource(R.string.pair_cancel)) } },
            )
        }
    }
}

/** CameraX preview + ZXing QR decoding of the luminance plane (no Play Services). */
@Composable
fun QrScanner(onResult: (String) -> Unit, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val previewView = remember { PreviewView(context) }
    DisposableEffect(lifecycleOwner) {
        val executor = Executors.newSingleThreadExecutor()
        val future = ProcessCameraProvider.getInstance(context)
        val main = Handler(Looper.getMainLooper())
        val delivered = AtomicBoolean(false)
        var disposed = false // main thread only, like the listener
        var provider: ProcessCameraProvider? = null
        future.addListener({
            if (disposed) return@addListener // left composition before the camera was ready
            val p = try {
                future.get()
            } catch (_: Exception) {
                return@addListener
            }
            provider = p
            val preview = Preview.Builder().build().also { it.surfaceProvider = previewView.surfaceProvider }
            val analysis = ImageAnalysis.Builder()
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .build()
            analysis.setAnalyzer(executor, QrAnalyzer { text ->
                if (delivered.compareAndSet(false, true)) main.post { onResult(text) }
            })
            p.unbindAll()
            p.bindToLifecycle(lifecycleOwner, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
        }, ContextCompat.getMainExecutor(context))
        onDispose {
            disposed = true
            provider?.unbindAll()
            executor.shutdown()
        }
    }
    AndroidView(factory = { previewView }, modifier = modifier)
}

private class QrAnalyzer(private val onFound: (String) -> Unit) : ImageAnalysis.Analyzer {
    private val reader = QRCodeReader()
    private val hints = mapOf(DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE))

    override fun analyze(image: ImageProxy) {
        try {
            val plane = image.planes[0]
            val buffer = plane.buffer
            val rowStride = plane.rowStride
            val data = ByteArray(rowStride * image.height)
            buffer.get(data, 0, minOf(buffer.remaining(), data.size))
            val source = PlanarYUVLuminanceSource(data, rowStride, image.height, 0, 0, image.width, image.height, false)
            val result = reader.decode(BinaryBitmap(HybridBinarizer(source)), hints)
            onFound(result.text)
        } catch (_: ReaderException) {
            // no QR code in this frame
        } finally {
            reader.reset()
            image.close()
        }
    }
}

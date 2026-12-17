package org.openshare.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import org.openshare.android.permissions.rememberPermissionGate
import org.openshare.android.transfer.ReceiverController
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * Receive mode UI, wired to [ReceiverController]: device name, visibility
 * toggle (BLE advertise + GATT + L2CAP + Rust core), incoming-request
 * consent dialog with PIN, transfer progress, and received-file history.
 * Files land in Download/OpenShare.
 */
@Composable
fun ReceiveScreen() {
    val context = LocalContext.current
    val visible = ReceiverController.visible
    val incoming = ReceiverController.incoming

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState()),
        verticalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        Text("Receive files", style = MaterialTheme.typography.headlineSmall)
        Text(
            "Make this phone visible to nearby Quick Share senders. " +
                "Works without Google services (China ROM friendly)."
        )

        rememberPermissionGate {
            OutlinedTextField(
                value = ReceiverController.deviceName,
                onValueChange = { ReceiverController.deviceName = it },
                label = { Text("Device name") },
                enabled = !visible,
                singleLine = true,
                modifier = Modifier.fillMaxWidth()
            )

            Row(verticalAlignment = Alignment.CenterVertically) {
                Switch(
                    checked = visible,
                    onCheckedChange = { checked ->
                        if (checked) {
                            ReceiverController.start(context)
                        } else {
                            ReceiverController.stop()
                        }
                    }
                )
                Spacer(Modifier.width(8.dp))
                Text(if (visible) "Visible to nearby devices" else "Not visible")
            }

            Text(ReceiverController.statusText, style = MaterialTheme.typography.bodyMedium)

            ReceiverController.lastError?.let { error ->
                Text(error, color = MaterialTheme.colorScheme.error)
            }

            val total = ReceiverController.progressTotalBytes
            val ack = ReceiverController.progressAckBytes
            if (visible && total > 0 && (ReceiverController.transferring || ack > 0)) {
                val fraction = (ack.toFloat() / total.toFloat()).coerceIn(0f, 1f)
                LinearProgressIndicator(
                    progress = { fraction },
                    modifier = Modifier.fillMaxWidth()
                )
                Text(
                    "${formatBytes(ack)} of ${formatBytes(total)} " +
                        "(${(fraction * 100).toInt()}%)",
                    style = MaterialTheme.typography.bodySmall
                )
            }

            if (visible && ReceiverController.transferring) {
                Button(onClick = { ReceiverController.cancel() }) {
                    Text("Cancel transfer")
                }
            }

            val history = ReceiverController.history
            Text("Received", style = MaterialTheme.typography.titleMedium)
            if (history.isEmpty()) {
                Text(
                    "Nothing received yet. Files are saved to Download/OpenShare.",
                    style = MaterialTheme.typography.bodySmall
                )
            } else {
                val timeFormat = SimpleDateFormat("MMM d, h:mm a", Locale.getDefault())
                history.forEach { entry ->
                    Column {
                        Text(entry.name, style = MaterialTheme.typography.bodyMedium)
                        Text(
                            "${formatBytes(entry.sizeBytes)} • " +
                                "${timeFormat.format(Date(entry.timeMillis))} • " +
                                if (entry.success) "Saved to Download/OpenShare" else "Save failed",
                            style = MaterialTheme.typography.bodySmall
                        )
                    }
                }
            }
        }
    }

    if (incoming != null) {
        AlertDialog(
            onDismissRequest = { ReceiverController.reject() },
            title = { Text("Incoming files") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        "${incoming.deviceName ?: "A nearby device"} wants to send " +
                            "${incoming.files.size} file(s) " +
                            "(${formatBytes(incoming.totalBytes)})."
                    )
                    incoming.pin?.let { pin ->
                        Text("PIN", style = MaterialTheme.typography.labelMedium)
                        Text(pin, style = MaterialTheme.typography.headlineMedium)
                    }
                    incoming.files.forEach { name ->
                        Text("• $name", style = MaterialTheme.typography.bodySmall)
                    }
                }
            },
            confirmButton = {
                Button(
                    onClick = { ReceiverController.accept() },
                    enabled = !ReceiverController.consentPending
                ) { Text("Accept") }
            },
            dismissButton = {
                TextButton(
                    onClick = { ReceiverController.reject() },
                    enabled = !ReceiverController.consentPending
                ) { Text("Reject") }
            }
        )
    }
}

private fun formatBytes(bytes: Long): String {
    if (bytes < 1024) return "$bytes B"
    val units = arrayOf("KB", "MB", "GB", "TB")
    var value = bytes.toDouble()
    var unitIndex = -1
    while (value >= 1024 && unitIndex < units.size - 1) {
        value /= 1024
        unitIndex++
    }
    return String.format(Locale.US, "%.1f %s", value, units[unitIndex])
}

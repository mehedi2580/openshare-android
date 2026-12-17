package org.openshare.android.ui

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import org.openshare.android.permissions.rememberPermissionGate

/**
 * M0 placeholder. M2 wires this to BLE scan (Kotlin) + outbound
 * state machine (Rust core).
 */
@Composable
fun SendScreen() {
    var picked by remember { mutableStateOf<List<String>>(emptyList()) }
    val picker = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenMultipleDocuments()
    ) { uris -> picked = uris.map { it.lastPathSegment ?: it.toString() } }

    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text("Send files", style = MaterialTheme.typography.headlineSmall)
        rememberPermissionGate {
            Button(onClick = { picker.launch(arrayOf("*/*")) }) {
                Text("Pick files")
            }
            if (picked.isEmpty()) {
                Text("No files selected yet.", style = MaterialTheme.typography.bodySmall)
            } else {
                picked.forEach { Text("• $it") }
                Text(
                    "Nearby devices will appear here (M0 stub — BLE scan lands in M2).",
                    style = MaterialTheme.typography.bodySmall
                )
            }
        }
    }
}

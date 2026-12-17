package org.openshare.android.ui

import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import org.openshare.android.permissions.rememberPermissionGate

/**
 * M0 placeholder. M1 wires this to the Rust core via the bridge:
 * BLE advertise (Kotlin) -> inbound state machine (Rust) -> PIN/consent UI.
 */
@Composable
fun ReceiveScreen() {
    var visible by remember { mutableStateOf(false) }
    Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text("Receive files", style = MaterialTheme.typography.headlineSmall)
        Text(
            "Make this phone visible to nearby Quick Share senders. " +
            "Works without Google services (China ROM friendly)."
        )
        rememberPermissionGate {
            Row(verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                Switch(checked = visible, onCheckedChange = { visible = it })
                Spacer(Modifier.width(8.dp))
                Text(if (visible) "Visible to nearby devices" else "Not visible")
            }
            if (visible) {
                Text(
                    "Advertising… (M0 stub — BLE advertiser lands in M1)",
                    style = MaterialTheme.typography.bodySmall
                )
            }
        }
    }
}

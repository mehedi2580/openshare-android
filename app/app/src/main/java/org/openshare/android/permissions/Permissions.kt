package org.openshare.android.permissions

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.Button
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat

/**
 * Runtime permissions needed for BLE + Wi-Fi + notifications, per API level:
 * - API 33+: Bluetooth trio + NEARBY_WIFI_DEVICES + POST_NOTIFICATIONS
 * - API 31-32: Bluetooth trio + ACCESS_FINE_LOCATION (Wi-Fi Direct/hotspot)
 * - API 29-30: ACCESS_FINE_LOCATION (BLE scan/advertise + Wi-Fi)
 */
fun requiredPermissions(): Array<String> = when {
    Build.VERSION.SDK_INT >= 33 -> arrayOf(
        Manifest.permission.BLUETOOTH_SCAN,
        Manifest.permission.BLUETOOTH_CONNECT,
        Manifest.permission.BLUETOOTH_ADVERTISE,
        Manifest.permission.NEARBY_WIFI_DEVICES,
        Manifest.permission.POST_NOTIFICATIONS
    )
    Build.VERSION.SDK_INT >= 31 -> arrayOf(
        Manifest.permission.BLUETOOTH_SCAN,
        Manifest.permission.BLUETOOTH_CONNECT,
        Manifest.permission.BLUETOOTH_ADVERTISE,
        Manifest.permission.ACCESS_FINE_LOCATION
    )
    else -> arrayOf(
        Manifest.permission.ACCESS_FINE_LOCATION
    )
}

/** Shows [content] once permissions are granted; otherwise an explanation + request button. */
@Composable
fun rememberPermissionGate(content: @Composable () -> Unit) {
    val context = LocalContext.current
    val perms = remember { requiredPermissions() }
    var granted by remember {
        mutableStateOf(perms.all {
            ContextCompat.checkSelfPermission(context, it) == PackageManager.PERMISSION_GRANTED
        })
    }
    val launcher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { result -> granted = result.values.all { it } }

    if (granted) {
        content()
    } else {
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(
                "OpenShare needs Bluetooth and nearby-Wi-Fi permissions to " +
                    "find nearby devices and transfer files. No account, no cloud."
            )
            Button(onClick = { launcher.launch(perms) }) { Text("Grant permissions") }
        }
    }
}

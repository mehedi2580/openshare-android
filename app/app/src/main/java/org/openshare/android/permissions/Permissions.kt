package org.openshare.android.permissions

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat

/** Runtime permissions needed for BLE + Wi-Fi Direct + notifications, per API level. */
fun requiredPermissions(): Array<String> = buildList {
    if (Build.VERSION.SDK_INT >= 31) {
        add(Manifest.permission.BLUETOOTH_SCAN)
        add(Manifest.permission.BLUETOOTH_CONNECT)
        add(Manifest.permission.BLUETOOTH_ADVERTISE)
    } else {
        add(Manifest.permission.ACCESS_FINE_LOCATION)
    }
    if (Build.VERSION.SDK_INT >= 33) {
        add(Manifest.permission.NEARBY_WIFI_DEVICES)
        add(Manifest.permission.POST_NOTIFICATIONS)
    } else if (Build.VERSION.SDK_INT >= 31) {
        add(Manifest.permission.ACCESS_FINE_LOCATION)
    }
}.toTypedArray()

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

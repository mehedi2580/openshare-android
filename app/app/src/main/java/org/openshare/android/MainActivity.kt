package org.openshare.android

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import org.openshare.android.ui.ReceiveScreen
import org.openshare.android.ui.SendScreen

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent { OpenShareApp() }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun OpenShareApp() {
    MaterialTheme {
        var tab by remember { mutableIntStateOf(0) }
        Scaffold(
            topBar = { TopAppBar(title = { Text("OpenShare") }) },
            bottomBar = {
                NavigationBar {
                    NavigationBarItem(selected = tab == 0, onClick = { tab = 0 },
                        icon = {}, label = { Text("Receive") })
                    NavigationBarItem(selected = tab == 1, onClick = { tab = 1 },
                        icon = {}, label = { Text("Send") })
                }
            }
        ) { padding ->
            Box(Modifier.padding(padding).padding(16.dp)) {
                if (tab == 0) ReceiveScreen() else SendScreen()
            }
        }
    }
}

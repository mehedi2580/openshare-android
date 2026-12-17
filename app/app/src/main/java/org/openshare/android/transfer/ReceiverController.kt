package org.openshare.android.transfer

import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothManager
import android.content.ContentValues
import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.json.JSONArray
import org.openshare.android.ble.BleAdvertiser
import org.openshare.android.ble.GattServer
import org.openshare.android.ble.L2capServer
import org.openshare.android.bridge.NativeBridge
import org.openshare.android.bridge.NativeListener
import org.openshare.android.wifi.WifiPlatformImpl
import java.io.File

/** An incoming transfer waiting for the user's consent. */
data class IncomingRequest(
    val id: String,
    val deviceName: String?,
    val pin: String?,
    val files: List<String>,
    val totalBytes: Long
)

/** One completed (or failed-to-publish) received file. */
data class HistoryEntry(
    val name: String,
    val sizeBytes: Long,
    val timeMillis: Long,
    val success: Boolean
)

/**
 * Singleton owner of receive mode: Rust core lifecycle, BLE advertiser /
 * GATT server / L2CAP listener, Wi-Fi platform, multicast lock, foreground
 * service, and the Compose-observable UI state.
 *
 * Start order matters (ARCHITECTURE.md §8): the L2CAP listener opens first
 * so its PSM can go into the advert Rust builds in nativeStart; then the
 * GATT server and advertiser start with the returned payloads.
 *
 * All UI state is mutated on the main thread. Rust callbacks arrive on
 * Rust threads and are hopped over via [mainHandler], except the byte-pipe
 * callbacks (weave/L2CAP/Wi-Fi), which must act on the calling thread.
 */
object ReceiverController {

    // ---- UI state (Compose snapshot state; read from composition) ----

    var visible by mutableStateOf(false)
        private set
    var statusText by mutableStateOf("Not visible")
        private set
    var deviceName by mutableStateOf(Build.MODEL ?: "Android phone")
    var incoming by mutableStateOf<IncomingRequest?>(null)
        private set
    var consentPending by mutableStateOf(false)
        private set
    var transferring by mutableStateOf(false)
        private set
    var progressAckBytes by mutableStateOf(0L)
        private set
    var progressTotalBytes by mutableStateOf(0L)
        private set
    var history by mutableStateOf<List<HistoryEntry>>(emptyList())
        private set
    var lastError by mutableStateOf<String?>(null)
        private set

    // ---- Internals ----

    private val mainHandler = Handler(Looper.getMainLooper())

    @Volatile
    private var running = false

    /** Incremented on every start/stop so stale async work can bail out. */
    @Volatile
    private var generation = 0

    @Volatile
    private var appContext: Context? = null

    @Volatile
    private var advertiser: BleAdvertiser? = null

    @Volatile
    private var gattServer: GattServer? = null

    @Volatile
    private var l2capServer: L2capServer? = null

    @Volatile
    private var wifiPlatform: WifiPlatformImpl? = null

    @Volatile
    private var multicastLock: WifiManager.MulticastLock? = null

    @Volatile
    private var currentTransferId: String? = null

    fun start(context: Context) {
        val ctx = context.applicationContext
        val gen: Int
        synchronized(this) {
            if (running) return
            running = true
            gen = ++generation
            appContext = ctx
            if (wifiPlatform == null) wifiPlatform = WifiPlatformImpl(ctx)
        }
        // Snapshot state writes are thread-safe; set synchronously so the
        // visibility switch does not flicker back while startup runs.
        visible = true
        lastError = null
        statusText = "Starting…"
        // Start the foreground service synchronously while the app is in
        // the foreground (background FGS starts are restricted on API 31+).
        try {
            TransferService.start(ctx, "Visible as $deviceName")
        } catch (e: RuntimeException) {
            Log.w(TAG, "Foreground service start failed", e)
        }
        Thread({ doStart(ctx, gen) }, "openshare-receiver-start").apply {
            isDaemon = true
            start()
        }
    }

    fun stop() {
        val ctx: Context?
        synchronized(this) {
            if (!running) return
            running = false
            generation++
            ctx = appContext
        }
        visible = false
        incoming = null
        consentPending = false
        transferring = false
        progressAckBytes = 0L
        progressTotalBytes = 0L
        statusText = "Not visible"
        Thread({ doStop(ctx) }, "openshare-receiver-stop").apply {
            isDaemon = true
            start()
        }
    }

    fun accept() = consent(accept = true)

    fun reject() = consent(accept = false)

    private fun consent(accept: Boolean) {
        val id = incoming?.id ?: return
        consentPending = true
        Thread({
            try {
                NativeBridge.nativeConsent(id, accept)
            } catch (e: Throwable) {
                Log.w(TAG, "nativeConsent failed", e)
            }
        }, "openshare-consent").apply { isDaemon = true; start() }
    }

    fun cancel() {
        val id = currentTransferId ?: incoming?.id ?: return
        Thread({
            try {
                NativeBridge.nativeCancel(id)
            } catch (e: Throwable) {
                Log.w(TAG, "nativeCancel failed", e)
            }
        }, "openshare-cancel").apply { isDaemon = true; start() }
    }

    // ---- Lifecycle ----

    private fun doStart(ctx: Context, gen: Int) {
        if (gen != generation) return
        acquireMulticastLock(ctx, gen)

        val adapter = bluetoothAdapter(ctx)
        val l2cap = L2capServer(adapter)
        val psm = l2cap.start()
        synchronized(this) {
            if (gen == generation) l2capServer = l2cap
        }
        if (gen != generation) {
            l2cap.stop()
            return
        }

        val stagingDir = (ctx.getExternalFilesDir("Download")
            ?: File(ctx.filesDir, "Download")).apply { mkdirs() }

        val advert: Array<ByteArray>? = try {
            NativeBridge.nativeStart(deviceName, stagingDir.absolutePath, psm, listener)
        } catch (e: Throwable) {
            // Includes UnsatisfiedLinkError if the .so is missing/broken.
            Log.e(TAG, "nativeStart failed", e)
            null
        }

        if (gen != generation) {
            // stop() raced with startup; doStop handles the rest.
            l2cap.stop()
            try {
                NativeBridge.nativeStop()
            } catch (e: Throwable) {
                Log.w(TAG, "nativeStop after raced start failed", e)
            }
            return
        }

        if (advert == null || advert.size < 3) {
            failStart(ctx, "Native core failed to start")
            return
        }

        val gatt = GattServer(ctx, advert[0])
        val gattOk = gatt.start()
        val bleAdvertiser = BleAdvertiser(adapter) { mode, error ->
            mainHandler.post {
                if (running) {
                    statusText = when {
                        error != null && mode == "none" -> error
                        error != null -> "Visible as $deviceName ($error)"
                        else -> "Visible as $deviceName"
                    }
                    if (mode == "none" && error != null) lastError = error
                }
            }
        }
        synchronized(this) {
            gattServer = gatt
            advertiser = bleAdvertiser
        }
        // Post the initial status before starting the advertiser so an
        // advertiser error callback is not overwritten by it.
        val warnings = mutableListOf<String>()
        if (psm == 0) warnings.add("no L2CAP")
        if (!gattOk) warnings.add("no GATT server")
        mainHandler.post {
            if (running) {
                statusText = if (warnings.isEmpty()) {
                    "Visible as $deviceName"
                } else {
                    "Visible as $deviceName (${warnings.joinToString(", ")})"
                }
            }
        }
        bleAdvertiser.start(advert[0], advert[1], advert[2])
    }

    private fun failStart(ctx: Context, message: String) {
        synchronized(this) {
            running = false
            generation++
        }
        mainHandler.post {
            visible = false
            statusText = "Not visible"
            lastError = message
        }
        doStop(ctx)
    }

    private fun doStop(ctx: Context?) {
        val adv: BleAdvertiser?
        val gatt: GattServer?
        val l2cap: L2capServer?
        synchronized(this) {
            adv = advertiser
            gatt = gattServer
            l2cap = l2capServer
            advertiser = null
            gattServer = null
            l2capServer = null
            currentTransferId = null
        }
        adv?.stop()
        gatt?.stop()
        l2cap?.stop()
        try {
            NativeBridge.nativeStop()
        } catch (e: Throwable) {
            Log.w(TAG, "nativeStop failed", e)
        }
        wifiPlatform?.releaseWifi()
        releaseMulticastLock()
        if (ctx != null) {
            try {
                TransferService.stop(ctx)
            } catch (e: RuntimeException) {
                Log.w(TAG, "Foreground service stop failed", e)
            }
        }
    }

    private fun bluetoothAdapter(ctx: Context): BluetoothAdapter? {
        val manager = ctx.getSystemService(BluetoothManager::class.java) ?: return null
        return try {
            manager.adapter
        } catch (e: SecurityException) {
            Log.w(TAG, "Bluetooth adapter access denied", e)
            null
        }
    }

    private fun acquireMulticastLock(ctx: Context, gen: Int) {
        try {
            val wifi = ctx.getSystemService(WifiManager::class.java) ?: return
            val lock = wifi.createMulticastLock("openshare-mdns").apply {
                setReferenceCounted(false)
            }
            synchronized(this) {
                // Bail out if stop() already ran (its release would be missed).
                if (gen != generation) return
                lock.acquire()
                multicastLock = lock
            }
        } catch (e: RuntimeException) {
            // mDNS may still work on some ROMs; not fatal.
            Log.w(TAG, "MulticastLock acquire failed", e)
        }
    }

    private fun releaseMulticastLock() {
        val lock: WifiManager.MulticastLock?
        synchronized(this) {
            lock = multicastLock
            multicastLock = null
        }
        try {
            if (lock != null && lock.isHeld) lock.release()
        } catch (e: RuntimeException) {
            Log.w(TAG, "MulticastLock release failed", e)
        }
    }

    // ---- Rust callbacks ----

    private val listener = object : NativeListener {

        override fun onEvent(
            id: String,
            kind: String,
            state: String,
            pin: String?,
            deviceName: String?,
            filesJson: String?,
            totalBytes: Long,
            ackBytes: Long,
            savedPathsJson: String?,
            destination: String?
        ) {
            if (kind != "Inbound") return // Send mode lands in M2.
            when (state) {
                "WaitingForUserConsent" -> {
                    currentTransferId = id
                    val request = IncomingRequest(
                        id = id,
                        deviceName = deviceName,
                        pin = pin,
                        files = parseJsonStringArray(filesJson),
                        totalBytes = totalBytes
                    )
                    mainHandler.post {
                        incoming = request
                        consentPending = false
                        progressAckBytes = 0L
                        progressTotalBytes = totalBytes
                        statusText =
                            "Incoming request from ${deviceName ?: "a nearby device"}"
                    }
                    updateNotification("Incoming file request — open OpenShare to respond")
                }
                "ReceivingFiles" -> {
                    currentTransferId = id
                    mainHandler.post {
                        if (incoming?.id == id) incoming = null
                        consentPending = false
                        transferring = true
                        progressAckBytes = ackBytes
                        if (totalBytes > 0) progressTotalBytes = totalBytes
                        statusText = "Receiving from ${deviceName ?: "a nearby device"}…"
                    }
                }
                "Finished" -> {
                    val savedPaths = parseJsonStringArray(savedPathsJson)
                    mainHandler.post {
                        if (incoming?.id == id) incoming = null
                        consentPending = false
                        transferring = false
                        if (progressTotalBytes > 0) {
                            progressAckBytes = progressTotalBytes
                        }
                        statusText = "Transfer finished"
                    }
                    updateNotification("Visible as ${this@ReceiverController.deviceName}")
                    // Publish off the Rust callback thread (file copying).
                    Thread(
                        { publishSavedFiles(savedPaths) },
                        "openshare-publish"
                    ).apply { isDaemon = true; start() }
                    if (currentTransferId == id) currentTransferId = null
                }
                "Rejected", "Cancelled", "Disconnected" -> {
                    mainHandler.post {
                        if (incoming?.id == id) incoming = null
                        consentPending = false
                        transferring = false
                        statusText = when (state) {
                            "Rejected" -> "Transfer rejected"
                            "Cancelled" -> "Transfer cancelled"
                            else -> "Sender disconnected"
                        }
                    }
                    updateNotification("Visible as ${this@ReceiverController.deviceName}")
                    if (currentTransferId == id) currentTransferId = null
                }
                else -> {
                    // Intermediate states (connecting, pairing, …): surface
                    // progress if present, keep the status text informative.
                    if (totalBytes > 0) {
                        mainHandler.post {
                            progressAckBytes = ackBytes
                            progressTotalBytes = totalBytes
                        }
                    }
                }
            }
        }

        override fun onWeaveNotify(sessionId: String, packet: ByteArray) {
            gattServer?.notify(sessionId, packet)
        }

        override fun onPipeBytes(sessionId: String, bytes: ByteArray) {
            l2capServer?.write(sessionId, bytes)
        }

        override fun onPipeClosed(sessionId: String) {
            l2capServer?.close(sessionId)
        }

        override fun joinNetwork(ssid: String, password: String): Boolean =
            wifiPlatform?.joinNetwork(ssid, password) ?: false

        override fun hostNetwork(): Array<String>? = wifiPlatform?.hostNetwork()

        override fun releaseWifi() {
            wifiPlatform?.releaseWifi()
        }
    }

    private fun updateNotification(text: String) {
        val ctx = appContext ?: return
        if (!running) return
        try {
            TransferService.updateText(ctx, text)
        } catch (e: RuntimeException) {
            Log.w(TAG, "Notification update failed", e)
        }
    }

    // ---- Publishing received files ----

    private fun publishSavedFiles(savedPaths: List<String>) {
        val ctx = appContext ?: return
        val entries = mutableListOf<HistoryEntry>()
        for (path in savedPaths) {
            val file = File(path)
            if (!file.isFile) {
                Log.w(TAG, "Saved file missing: $path")
                continue
            }
            val size = file.length()
            val published = publishToDownloads(ctx, file)
            if (published) {
                // Staging copy is no longer needed once in Downloads.
                try {
                    file.delete()
                } catch (e: SecurityException) {
                    Log.w(TAG, "Deleting staging file failed", e)
                }
            }
            entries.add(
                HistoryEntry(
                    name = file.name,
                    sizeBytes = size,
                    timeMillis = System.currentTimeMillis(),
                    success = published
                )
            )
        }
        if (entries.isNotEmpty()) {
            mainHandler.post {
                history = (entries + history).take(MAX_HISTORY)
                if (entries.any { !it.success }) {
                    lastError = "Some files could not be saved to Downloads"
                }
            }
        }
    }

    /** Copies [file] into Download/OpenShare via MediaStore (API 29+). */
    private fun publishToDownloads(ctx: Context, file: File): Boolean {
        val resolver = ctx.contentResolver
        val mime = MimeTypeMap.getSingleton()
            .getMimeTypeFromExtension(file.extension.lowercase())
            ?: "application/octet-stream"
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, file.name)
            put(MediaStore.Downloads.MIME_TYPE, mime)
            put(
                MediaStore.Downloads.RELATIVE_PATH,
                Environment.DIRECTORY_DOWNLOADS + "/OpenShare"
            )
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = try {
            resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
        } catch (e: RuntimeException) {
            Log.w(TAG, "MediaStore insert failed", e)
            null
        } ?: return false
        return try {
            val output = resolver.openOutputStream(uri)
            if (output == null) {
                resolver.delete(uri, null, null)
                return false
            }
            output.use { out ->
                file.inputStream().use { input -> input.copyTo(out) }
            }
            values.clear()
            values.put(MediaStore.Downloads.IS_PENDING, 0)
            resolver.update(uri, values, null, null)
            true
        } catch (e: Exception) {
            Log.w(TAG, "Publishing ${file.name} failed", e)
            try {
                resolver.delete(uri, null, null)
            } catch (deleteError: RuntimeException) {
                Log.w(TAG, "MediaStore cleanup delete failed", deleteError)
            }
            false
        }
    }

    private fun parseJsonStringArray(json: String?): List<String> {
        if (json.isNullOrBlank()) return emptyList()
        return try {
            val array = JSONArray(json)
            List(array.length()) { index -> array.optString(index) }
                .filter { it.isNotEmpty() }
        } catch (e: Exception) {
            Log.w(TAG, "Parsing JSON string array failed", e)
            emptyList()
        }
    }

    private const val TAG = "OpenShareReceiver"
    private const val MAX_HISTORY = 50
}

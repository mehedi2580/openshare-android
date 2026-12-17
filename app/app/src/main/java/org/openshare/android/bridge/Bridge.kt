package org.openshare.android.bridge

/**
 * Bridge contract between Kotlin (radios) and the Rust protocol core.
 * See ARCHITECTURE.md for the full design.
 *
 * M0: interfaces only. M1 implements them with Android BLE
 * (advertise/scan/GATT/L2CAP) and Wi-Fi Direct, and loads the Rust
 * core via UniFFI/JNI.
 */
interface BlePlatform {
    /** Start/stop BLE advertising of the Quick Share receiver advert. */
    fun setAdvertising(enabled: Boolean, advertPayload: ByteArray)
    /** Start/stop BLE scan for nearby Quick Share receivers. */
    fun setScanning(enabled: Boolean)
}

interface WifiPlatform {
    /** Join a Wi-Fi Direct group / hotspot offered by the peer. Returns success. */
    suspend fun joinNetwork(ssid: String, passphrase: String): Boolean
    /** Host a Wi-Fi Direct group; returns (ssid, passphrase) or null. */
    suspend fun hostNetwork(): Pair<String, String>?
}

interface TransferListener {
    fun onIncomingRequest(deviceName: String, pin: String, fileCount: Int, totalBytes: Long)
    fun onProgress(percent: Int, bytesPerSecond: Long)
    fun onFinished(success: Boolean, message: String?)
}

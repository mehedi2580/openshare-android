package org.openshare.android.wifi

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.SoftApConfiguration
import android.net.wifi.WifiManager
import android.net.wifi.WifiNetworkSpecifier
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import java.net.Inet4Address
import java.net.NetworkInterface
import java.net.SocketException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Wi-Fi bandwidth-upgrade operations for the Rust core
 * (see NativeListener.joinNetwork / hostNetwork / releaseWifi).
 *
 * - Join: [WifiNetworkSpecifier] request. Android shows a system
 *   confirmation dialog; that is expected during a user-initiated transfer.
 *   On success the process is bound to the joined network so Rust's TCP
 *   sockets route over it.
 * - Host: [WifiManager.startLocalOnlyHotspot]. Returns the generated
 *   SSID/passphrase plus our gateway address on the hotspot interface.
 *
 * Both operations block the calling (Rust) thread with a latch and a
 * timeout. [releaseWifi] is idempotent and thread-safe.
 */
class WifiPlatformImpl(context: Context) {

    private val appContext = context.applicationContext
    private val lock = Object()

    private var joinCallback: ConnectivityManager.NetworkCallback? = null
    private var joinedNetwork: Network? = null
    private var hotspotReservation: WifiManager.LocalOnlyHotspotReservation? = null

    @Volatile
    private var callbackThread: HandlerThread? = null

    @Volatile
    private var callbackHandler: Handler? = null

    private fun handler(): Handler {
        callbackHandler?.let { return it }
        synchronized(lock) {
            callbackHandler?.let { return it }
            val thread = HandlerThread("openshare-wifi").apply { start() }
            callbackThread = thread
            val handler = Handler(thread.looper)
            callbackHandler = handler
            return handler
        }
    }

    private fun connectivityManager(): ConnectivityManager? =
        appContext.getSystemService(ConnectivityManager::class.java)

    private fun wifiManager(): WifiManager? =
        appContext.getSystemService(WifiManager::class.java)

    fun joinNetwork(ssid: String, password: String): Boolean {
        val cm = connectivityManager() ?: return false
        releaseJoin()

        val specifier = WifiNetworkSpecifier.Builder()
            .setSsid(ssid)
            .setWpa2Passphrase(password)
            .build()
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .setNetworkSpecifier(specifier)
            .build()

        val latch = CountDownLatch(1)
        val success = AtomicBoolean(false)
        val cancelled = AtomicBoolean(false)

        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                if (cancelled.get()) {
                    // Timed out already; do not bind behind the caller's back.
                    return
                }
                synchronized(lock) { joinedNetwork = network }
                try {
                    cm.bindProcessToNetwork(network)
                } catch (e: SecurityException) {
                    Log.w(TAG, "bindProcessToNetwork denied", e)
                }
                success.set(true)
                latch.countDown()
            }

            override fun onUnavailable() {
                latch.countDown()
            }

            override fun onLost(network: Network) {
                val wasJoined = synchronized(lock) {
                    if (joinedNetwork == network) {
                        joinedNetwork = null
                        true
                    } else {
                        false
                    }
                }
                if (wasJoined) {
                    try {
                        cm.bindProcessToNetwork(null)
                    } catch (e: SecurityException) {
                        Log.w(TAG, "bindProcessToNetwork(null) denied", e)
                    }
                }
            }
        }

        synchronized(lock) { joinCallback = callback }
        try {
            cm.requestNetwork(request, callback, handler())
        } catch (e: SecurityException) {
            Log.w(TAG, "requestNetwork denied", e)
            synchronized(lock) { if (joinCallback === callback) joinCallback = null }
            return false
        } catch (e: RuntimeException) {
            Log.w(TAG, "requestNetwork failed", e)
            synchronized(lock) { if (joinCallback === callback) joinCallback = null }
            return false
        }

        val completed = try {
            latch.await(JOIN_TIMEOUT_SECONDS, TimeUnit.SECONDS)
        } catch (e: InterruptedException) {
            Thread.currentThread().interrupt()
            false
        }
        if (!completed || !success.get()) {
            cancelled.set(true)
            if (!success.get()) {
                releaseJoin()
            }
            return false
        }
        return true
    }

    /** Returns [ssid, passphrase, gatewayIp, frequencyMhz] or null. */
    fun hostNetwork(): Array<String>? {
        val wifi = wifiManager() ?: return null
        releaseHotspot()

        val latch = CountDownLatch(1)
        val result = AtomicReference<Array<String>?>(null)
        val cancelled = AtomicBoolean(false)

        val callback = object : WifiManager.LocalOnlyHotspotCallback() {
            override fun onStarted(reservation: WifiManager.LocalOnlyHotspotReservation) {
                if (cancelled.get()) {
                    // Caller already timed out; do not leak the hotspot.
                    try {
                        reservation.close()
                    } catch (e: RuntimeException) {
                        Log.w(TAG, "Closing late hotspot reservation failed", e)
                    }
                    return
                }
                synchronized(lock) { hotspotReservation = reservation }
                result.set(
                    try {
                        describeHotspot(reservation)
                    } catch (e: RuntimeException) {
                        Log.w(TAG, "Reading hotspot configuration failed", e)
                        null
                    }
                )
                latch.countDown()
            }

            override fun onStopped() {
                synchronized(lock) { hotspotReservation = null }
            }

            override fun onFailed(reason: Int) {
                Log.w(TAG, "LocalOnlyHotspot failed: reason=$reason")
                latch.countDown()
            }
        }

        try {
            wifi.startLocalOnlyHotspot(callback, handler())
        } catch (e: SecurityException) {
            Log.w(TAG, "startLocalOnlyHotspot denied", e)
            return null
        } catch (e: RuntimeException) {
            Log.w(TAG, "startLocalOnlyHotspot failed", e)
            return null
        }

        val completed = try {
            latch.await(HOST_TIMEOUT_SECONDS, TimeUnit.SECONDS)
        } catch (e: InterruptedException) {
            Thread.currentThread().interrupt()
            false
        }
        val hosted = result.get()
        if (!completed || hosted == null) {
            cancelled.set(true)
            releaseHotspot()
            return null
        }
        return hosted
    }

    fun releaseWifi() {
        releaseJoin()
        releaseHotspot()
    }

    private fun releaseJoin() {
        val callback: ConnectivityManager.NetworkCallback?
        synchronized(lock) {
            callback = joinCallback
            joinCallback = null
            joinedNetwork = null
        }
        val cm = connectivityManager()
        if (cm != null) {
            if (callback != null) {
                try {
                    cm.unregisterNetworkCallback(callback)
                } catch (e: IllegalArgumentException) {
                    // Not registered (already unregistered / never accepted).
                } catch (e: SecurityException) {
                    Log.w(TAG, "unregisterNetworkCallback denied", e)
                }
            }
            try {
                cm.bindProcessToNetwork(null)
            } catch (e: SecurityException) {
                Log.w(TAG, "bindProcessToNetwork(null) denied", e)
            }
        }
    }

    private fun releaseHotspot() {
        val reservation: WifiManager.LocalOnlyHotspotReservation?
        synchronized(lock) {
            reservation = hotspotReservation
            hotspotReservation = null
        }
        if (reservation != null) {
            try {
                reservation.close()
            } catch (e: RuntimeException) {
                Log.w(TAG, "Closing hotspot reservation failed", e)
            }
        }
    }

    @Suppress("DEPRECATION") // SoftApConfiguration.getSsid/getPassphrase pre-API 33 forms; wifiConfiguration on API 29
    private fun describeHotspot(
        reservation: WifiManager.LocalOnlyHotspotReservation
    ): Array<String>? {
        val ssid: String?
        val passphrase: String?
        val frequencyMhz: Int
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            // API 30+: SoftApConfiguration.
            val config = reservation.softApConfiguration
            ssid = config.ssid
            passphrase = config.passphrase
            val band = config.band
            frequencyMhz = when {
                band and SoftApConfiguration.BAND_5GHZ != 0 -> 5180
                band and SoftApConfiguration.BAND_2GHZ != 0 -> 2412
                else -> 2412
            }
        } else {
            // API 29: deprecated WifiConfiguration.
            val config = reservation.wifiConfiguration
            ssid = config?.SSID?.trim('"')
            passphrase = config?.preSharedKey?.trim('"')
            frequencyMhz = 2412
        }
        if (ssid.isNullOrEmpty() || passphrase.isNullOrEmpty()) {
            Log.w(TAG, "Hotspot started without SSID/passphrase")
            return null
        }
        return arrayOf(ssid, passphrase, findGatewayIp(), frequencyMhz.toString())
    }

    /**
     * Our IPv4 address on the hotspot interface, which is the gateway the
     * peer should connect to. Prefers ap*/swlan* interfaces over wlan*
     * (which may be the Wi-Fi client interface instead).
     */
    private fun findGatewayIp(): String {
        var best: String? = null
        var bestPriority = Int.MAX_VALUE
        val interfaces = try {
            NetworkInterface.getNetworkInterfaces()
        } catch (e: SocketException) {
            null
        } ?: return FALLBACK_GATEWAY
        for (iface in interfaces) {
            val name = iface.name?.lowercase() ?: continue
            val priority = when {
                name.startsWith("ap") -> 0
                name.startsWith("swlan") -> 1
                name.startsWith("wlan") -> 2
                else -> continue
            }
            val isUp = try {
                iface.isUp
            } catch (e: SocketException) {
                false
            }
            if (!isUp || priority >= bestPriority) continue
            for (address in iface.inetAddresses) {
                if (address is Inet4Address && !address.isLoopbackAddress &&
                    !address.isLinkLocalAddress
                ) {
                    best = address.hostAddress
                    bestPriority = priority
                    break
                }
            }
        }
        return best ?: FALLBACK_GATEWAY
    }

    companion object {
        private const val TAG = "OpenShareWifi"
        private const val JOIN_TIMEOUT_SECONDS = 60L
        private const val HOST_TIMEOUT_SECONDS = 30L
        private const val FALLBACK_GATEWAY = "192.168.43.1"
    }
}

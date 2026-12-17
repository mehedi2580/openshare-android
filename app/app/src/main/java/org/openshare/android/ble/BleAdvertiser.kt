package org.openshare.android.ble

import android.bluetooth.BluetoothAdapter
import android.bluetooth.le.AdvertiseCallback
import android.bluetooth.le.AdvertiseData
import android.bluetooth.le.AdvertiseSettings
import android.bluetooth.le.AdvertisingSet
import android.bluetooth.le.AdvertisingSetCallback
import android.bluetooth.le.AdvertisingSetParameters
import android.bluetooth.le.BluetoothLeAdvertiser
import android.os.ParcelUuid
import android.util.Log

/**
 * Dual BLE advertising of the Quick Share receiver advert (service 0xFEF3),
 * mirroring the upstream "dual" mode (ARCHITECTURE.md §4.2):
 *
 * 1. Extended advertising set carrying the full advert payload, for senders
 *    that support BLE 5 extended advertising.
 * 2. A legacy advertisement carrying only the small header, so older
 *    senders still see us (they fetch the full advert via GATT slot 0).
 *
 * Fallbacks: if extended advertising is unsupported or fails to start,
 * only the legacy header is advertised. If the legacy instance fails while
 * the extended set is running, the extended set is kept on its own.
 *
 * [onStatus] is called from binder threads with a mode string
 * ("extended+legacy", "extended", "legacy" or "none") and an optional
 * error description.
 */
class BleAdvertiser(
    private val adapter: BluetoothAdapter?,
    private val onStatus: (mode: String, error: String?) -> Unit
) {
    private var advertiser: BluetoothLeAdvertiser? = null
    private var extendedCallback: AdvertisingSetCallback? = null
    private var legacyCallback: AdvertiseCallback? = null

    @Volatile
    private var stopped = true
    private var extendedRunning = false
    private var legacyRunning = false

    // Payloads kept for fallback decisions in callbacks.
    private var headerExtended: ByteArray? = null
    private var headerLegacy: ByteArray? = null

    @Synchronized
    fun start(fullAdvert: ByteArray, headerExtended: ByteArray, headerLegacy: ByteArray) {
        stopLocked()
        stopped = false
        this.headerExtended = headerExtended
        this.headerLegacy = headerLegacy

        val adv = try {
            adapter?.bluetoothLeAdvertiser
        } catch (e: SecurityException) {
            null
        }
        if (adv == null) {
            onStatus("none", "Bluetooth LE advertiser unavailable (Bluetooth off?)")
            return
        }
        advertiser = adv

        val extendedSupported = try {
            adapter?.isLeExtendedAdvertisingSupported == true
        } catch (e: SecurityException) {
            false
        }
        if (extendedSupported) {
            startExtended(adv, fullAdvert)
        } else {
            startLegacy(adv, headerLegacy, legacyOnly = true)
        }
    }

    @Synchronized
    fun stop() {
        stopped = true
        stopLocked()
    }

    /** Caller must hold the monitor. */
    private fun stopLocked() {
        val adv = advertiser
        if (adv != null) {
            extendedCallback?.let { cb ->
                try {
                    adv.stopAdvertisingSet(cb)
                } catch (e: SecurityException) {
                    Log.w(TAG, "stopAdvertisingSet denied", e)
                }
            }
            legacyCallback?.let { cb ->
                try {
                    adv.stopAdvertising(cb)
                } catch (e: SecurityException) {
                    Log.w(TAG, "stopAdvertising denied", e)
                }
            }
        }
        extendedCallback = null
        legacyCallback = null
        extendedRunning = false
        legacyRunning = false
    }

    private fun startExtended(adv: BluetoothLeAdvertiser, fullAdvert: ByteArray) {
        val params = AdvertisingSetParameters.Builder()
            .setLegacyMode(false)
            .setConnectable(true)
            .setInterval(AdvertisingSetParameters.INTERVAL_MEDIUM)
            .setTxPowerLevel(AdvertisingSetParameters.ADVERTISE_TX_POWER_MEDIUM)
            .build()
        val data = AdvertiseData.Builder()
            .setIncludeDeviceName(false)
            .setIncludeTxPowerLevel(false)
            .addServiceData(SERVICE_UUID, fullAdvert)
            .build()

        val callback = object : AdvertisingSetCallback() {
            override fun onAdvertisingSetStarted(
                advertisingSet: AdvertisingSet?,
                txPower: Int,
                status: Int
            ) {
                synchronized(this@BleAdvertiser) {
                    if (stopped || extendedCallback !== this) {
                        // stop()/restart raced with startup; shut this set down again.
                        try {
                            advertiser?.stopAdvertisingSet(this)
                        } catch (e: SecurityException) {
                            Log.w(TAG, "stopAdvertisingSet denied", e)
                        }
                        return
                    }
                    if (status == AdvertiseCallback.ADVERTISE_SUCCESS) {
                        extendedRunning = true
                        onStatus("extended", null)
                        // Legacy header alongside, for pre-BLE5 senders.
                        headerExtended?.let { startLegacy(adv, it, legacyOnly = false) }
                    } else {
                        Log.w(TAG, "Extended advertising failed: status=$status")
                        extendedCallback = null
                        headerLegacy?.let { startLegacy(adv, it, legacyOnly = true) }
                            ?: onStatus("none", "Extended advertising failed (status $status)")
                    }
                }
            }

            override fun onAdvertisingSetStopped(advertisingSet: AdvertisingSet?) {
                synchronized(this@BleAdvertiser) {
                    extendedRunning = false
                }
            }
        }
        extendedCallback = callback
        try {
            adv.startAdvertisingSet(params, data, null, null, null, callback)
        } catch (e: SecurityException) {
            Log.w(TAG, "startAdvertisingSet denied", e)
            extendedCallback = null
            startLegacy(adv, headerLegacy ?: ByteArray(0), legacyOnly = true)
        } catch (e: IllegalArgumentException) {
            // E.g. payload too large for this controller.
            Log.w(TAG, "startAdvertisingSet rejected", e)
            extendedCallback = null
            startLegacy(adv, headerLegacy ?: ByteArray(0), legacyOnly = true)
        }
    }

    /** Caller must hold the monitor (or be start()). */
    private fun startLegacy(adv: BluetoothLeAdvertiser, header: ByteArray, legacyOnly: Boolean) {
        if (header.isEmpty()) {
            onStatus(
                if (extendedRunning) "extended" else "none",
                "No legacy advert header available"
            )
            return
        }
        val settings = AdvertiseSettings.Builder()
            .setAdvertiseMode(AdvertiseSettings.ADVERTISE_MODE_LOW_LATENCY)
            .setConnectable(true)
            .setTimeout(0)
            .setTxPowerLevel(AdvertiseSettings.ADVERTISE_TX_POWER_MEDIUM)
            .build()
        val data = AdvertiseData.Builder()
            .setIncludeDeviceName(false)
            .setIncludeTxPowerLevel(false)
            .addServiceData(SERVICE_UUID, header)
            .build()

        val callback = object : AdvertiseCallback() {
            override fun onStartSuccess(settingsInEffect: AdvertiseSettings?) {
                synchronized(this@BleAdvertiser) {
                    if (stopped || legacyCallback !== this) {
                        try {
                            advertiser?.stopAdvertising(this)
                        } catch (e: SecurityException) {
                            Log.w(TAG, "stopAdvertising denied", e)
                        }
                        return
                    }
                    legacyRunning = true
                    onStatus(if (legacyOnly) "legacy" else "extended+legacy", null)
                }
            }

            override fun onStartFailure(errorCode: Int) {
                synchronized(this@BleAdvertiser) {
                    if (legacyCallback !== this) return
                    legacyRunning = false
                    legacyCallback = null
                    if (stopped) return
                    if (legacyOnly) {
                        onStatus("none", "BLE advertising failed (error $errorCode)")
                    } else {
                        // Extended set still running; keep it on its own.
                        onStatus(
                            "extended",
                            "Legacy advert failed (error $errorCode); extended only"
                        )
                    }
                }
            }
        }
        legacyCallback = callback
        try {
            adv.startAdvertising(settings, data, callback)
        } catch (e: SecurityException) {
            Log.w(TAG, "startAdvertising denied", e)
            legacyCallback = null
            onStatus(
                if (extendedRunning) "extended" else "none",
                "BLE advertising permission denied"
            )
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "startAdvertising rejected", e)
            legacyCallback = null
            onStatus(
                if (extendedRunning) "extended" else "none",
                "BLE advertising rejected: ${e.message}"
            )
        }
    }

    companion object {
        private const val TAG = "OpenShareBle"
        val SERVICE_UUID: ParcelUuid =
            ParcelUuid.fromString("0000fef3-0000-1000-8000-00805f9b34fb")
    }
}

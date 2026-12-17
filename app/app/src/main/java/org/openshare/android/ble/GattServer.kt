package org.openshare.android.ble

import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothGatt
import android.bluetooth.BluetoothGattCharacteristic
import android.bluetooth.BluetoothGattDescriptor
import android.bluetooth.BluetoothGattServer
import android.bluetooth.BluetoothGattServerCallback
import android.bluetooth.BluetoothGattService
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import android.content.Context
import android.util.Log
import org.openshare.android.bridge.NativeBridge
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap

/**
 * GATT server for the Quick Share receiver service (0xFEF3):
 *
 * - Slot 0 (read): the full advert payload, for senders that only saw the
 *   legacy header advertisement.
 * - Weave write characteristic: sender -> us, forwarded to Rust.
 * - Weave notify characteristic: us -> sender, driven by Rust via [notify].
 *   Enabling notifications (CCCD write) starts the Rust weave session with
 *   the negotiated MTU; disabling or disconnecting ends it.
 *
 * Session ids are "gatt-" + device address. All callbacks run on binder
 * threads and never block: they only forward bytes into Rust.
 */
class GattServer(context: Context, private val fullAdvert: ByteArray) {

    private val appContext = context.applicationContext

    @Volatile
    private var server: BluetoothGattServer? = null

    @Volatile
    private var notifyCharacteristic: BluetoothGattCharacteristic? = null

    /** sessionId -> connected device. */
    private val devices = ConcurrentHashMap<String, BluetoothDevice>()

    /** device address -> negotiated ATT MTU (default 23 until exchanged). */
    private val mtuByAddress = ConcurrentHashMap<String, Int>()

    /** sessionIds for which nativeWeaveStart has been called. */
    private val weaveActive: MutableSet<String> = ConcurrentHashMap.newKeySet()

    private val notifyLock = Object()

    /** Opens the GATT server and publishes the service. Returns success. */
    fun start(): Boolean {
        val manager = appContext.getSystemService(BluetoothManager::class.java)
        if (manager == null) {
            Log.w(TAG, "BluetoothManager unavailable")
            return false
        }
        val gattServer = try {
            manager.openGattServer(appContext, callback)
        } catch (e: SecurityException) {
            Log.w(TAG, "openGattServer denied", e)
            null
        }
        if (gattServer == null) {
            Log.w(TAG, "openGattServer returned null (Bluetooth off?)")
            return false
        }
        server = gattServer

        val service = BluetoothGattService(SERVICE_UUID, BluetoothGattService.SERVICE_TYPE_PRIMARY)

        val slot0 = BluetoothGattCharacteristic(
            SLOT0_UUID,
            BluetoothGattCharacteristic.PROPERTY_READ,
            BluetoothGattCharacteristic.PERMISSION_READ
        )
        service.addCharacteristic(slot0)

        val weaveWrite = BluetoothGattCharacteristic(
            WEAVE_WRITE_UUID,
            BluetoothGattCharacteristic.PROPERTY_WRITE,
            BluetoothGattCharacteristic.PERMISSION_WRITE
        )
        service.addCharacteristic(weaveWrite)

        val weaveNotify = BluetoothGattCharacteristic(
            WEAVE_NOTIFY_UUID,
            BluetoothGattCharacteristic.PROPERTY_NOTIFY or
                BluetoothGattCharacteristic.PROPERTY_INDICATE,
            BluetoothGattCharacteristic.PERMISSION_READ
        )
        val cccd = BluetoothGattDescriptor(
            CCCD_UUID,
            BluetoothGattDescriptor.PERMISSION_READ or BluetoothGattDescriptor.PERMISSION_WRITE
        )
        weaveNotify.addDescriptor(cccd)
        service.addCharacteristic(weaveNotify)
        notifyCharacteristic = weaveNotify

        return try {
            gattServer.addService(service)
        } catch (e: SecurityException) {
            Log.w(TAG, "addService denied", e)
            false
        }
    }

    fun stop() {
        val sessions = weaveActive.toList()
        weaveActive.clear()
        devices.clear()
        mtuByAddress.clear()
        try {
            server?.close()
        } catch (e: SecurityException) {
            Log.w(TAG, "GATT server close denied", e)
        }
        server = null
        notifyCharacteristic = null
        for (sessionId in sessions) {
            try {
                NativeBridge.nativeWeaveEnd(sessionId)
            } catch (e: Throwable) {
                Log.w(TAG, "nativeWeaveEnd failed", e)
            }
        }
    }

    /**
     * Sends one weave packet as a notification. Rust fragments packets to
     * the MTU it was given in nativeWeaveStart, so no chunking happens here.
     */
    @Suppress("DEPRECATION") // notifyCharacteristicChanged(device, char, confirm) pre-API 33 form
    fun notify(sessionId: String, packet: ByteArray) {
        val device = devices[sessionId] ?: return
        val characteristic = notifyCharacteristic ?: return
        val gattServer = server ?: return
        synchronized(notifyLock) {
            try {
                characteristic.value = packet
                gattServer.notifyCharacteristicChanged(device, characteristic, false)
            } catch (e: SecurityException) {
                Log.w(TAG, "notifyCharacteristicChanged denied", e)
            }
        }
    }

    private fun sessionId(device: BluetoothDevice): String {
        val address = try {
            device.address
        } catch (e: SecurityException) {
            null
        }
        return "gatt-" + (address ?: "unknown")
    }

    private fun mtuFor(device: BluetoothDevice): Int {
        val address = try {
            device.address
        } catch (e: SecurityException) {
            null
        }
        return (address?.let { mtuByAddress[it] }) ?: DEFAULT_MTU
    }

    private fun startWeave(device: BluetoothDevice) {
        val sessionId = sessionId(device)
        devices[sessionId] = device
        if (weaveActive.add(sessionId)) {
            try {
                NativeBridge.nativeWeaveStart(sessionId, mtuFor(device))
            } catch (e: Throwable) {
                Log.w(TAG, "nativeWeaveStart failed", e)
                weaveActive.remove(sessionId)
            }
        }
    }

    private fun endWeave(device: BluetoothDevice) {
        val sessionId = sessionId(device)
        if (weaveActive.remove(sessionId)) {
            try {
                NativeBridge.nativeWeaveEnd(sessionId)
            } catch (e: Throwable) {
                Log.w(TAG, "nativeWeaveEnd failed", e)
            }
        }
    }

    private fun respond(
        device: BluetoothDevice,
        requestId: Int,
        status: Int,
        offset: Int,
        value: ByteArray?
    ) {
        try {
            server?.sendResponse(device, requestId, status, offset, value)
        } catch (e: SecurityException) {
            Log.w(TAG, "sendResponse denied", e)
        }
    }

    private val callback = object : BluetoothGattServerCallback() {

        override fun onConnectionStateChange(
            device: BluetoothDevice?,
            status: Int,
            newState: Int
        ) {
            if (device == null) return
            when (newState) {
                BluetoothProfile.STATE_CONNECTED -> devices[sessionId(device)] = device
                BluetoothProfile.STATE_DISCONNECTED -> {
                    endWeave(device)
                    devices.remove(sessionId(device))
                    try {
                        device.address?.let { mtuByAddress.remove(it) }
                    } catch (e: SecurityException) {
                        // Address unavailable; nothing to clean up by address.
                    }
                }
            }
        }

        override fun onMtuChanged(device: BluetoothDevice?, mtu: Int) {
            if (device == null) return
            try {
                device.address?.let { mtuByAddress[it] = mtu }
            } catch (e: SecurityException) {
                Log.w(TAG, "MTU change without address access", e)
            }
        }

        override fun onCharacteristicReadRequest(
            device: BluetoothDevice?,
            requestId: Int,
            offset: Int,
            characteristic: BluetoothGattCharacteristic?
        ) {
            if (device == null) return
            if (characteristic?.uuid == SLOT0_UUID) {
                if (offset < 0 || offset > fullAdvert.size) {
                    respond(device, requestId, BluetoothGatt.GATT_INVALID_OFFSET, offset, null)
                } else {
                    val slice = fullAdvert.copyOfRange(offset, fullAdvert.size)
                    respond(device, requestId, BluetoothGatt.GATT_SUCCESS, offset, slice)
                }
            } else {
                respond(device, requestId, BluetoothGatt.GATT_FAILURE, offset, null)
            }
        }

        override fun onCharacteristicWriteRequest(
            device: BluetoothDevice?,
            requestId: Int,
            characteristic: BluetoothGattCharacteristic?,
            preparedWrite: Boolean,
            responseNeeded: Boolean,
            offset: Int,
            value: ByteArray?
        ) {
            if (device == null) return
            if (characteristic?.uuid == WEAVE_WRITE_UUID) {
                // Defensive: start the session even if the sender writes
                // before enabling notifications.
                startWeave(device)
                try {
                    NativeBridge.nativeWeavePacket(
                        sessionId(device),
                        value?.copyOf() ?: ByteArray(0)
                    )
                } catch (e: Throwable) {
                    Log.w(TAG, "nativeWeavePacket failed", e)
                }
                if (responseNeeded) {
                    respond(device, requestId, BluetoothGatt.GATT_SUCCESS, offset, null)
                }
            } else if (responseNeeded) {
                respond(device, requestId, BluetoothGatt.GATT_FAILURE, offset, null)
            }
        }

        override fun onDescriptorReadRequest(
            device: BluetoothDevice?,
            requestId: Int,
            offset: Int,
            descriptor: BluetoothGattDescriptor?
        ) {
            if (device == null) return
            if (descriptor?.uuid == CCCD_UUID) {
                val value = if (weaveActive.contains(sessionId(device))) {
                    BluetoothGattDescriptor.ENABLE_NOTIFICATION_VALUE
                } else {
                    BluetoothGattDescriptor.DISABLE_NOTIFICATION_VALUE
                }
                respond(device, requestId, BluetoothGatt.GATT_SUCCESS, offset, value.copyOf())
            } else {
                respond(device, requestId, BluetoothGatt.GATT_FAILURE, offset, null)
            }
        }

        override fun onDescriptorWriteRequest(
            device: BluetoothDevice?,
            requestId: Int,
            descriptor: BluetoothGattDescriptor?,
            preparedWrite: Boolean,
            responseNeeded: Boolean,
            offset: Int,
            value: ByteArray?
        ) {
            if (device == null) return
            val isWeaveCccd = descriptor?.uuid == CCCD_UUID &&
                descriptor.characteristic?.uuid == WEAVE_NOTIFY_UUID
            if (isWeaveCccd && value != null) {
                when {
                    value.contentEquals(BluetoothGattDescriptor.ENABLE_NOTIFICATION_VALUE) ||
                        value.contentEquals(BluetoothGattDescriptor.ENABLE_INDICATION_VALUE) ->
                        startWeave(device)
                    value.contentEquals(BluetoothGattDescriptor.DISABLE_NOTIFICATION_VALUE) ->
                        endWeave(device)
                }
            }
            if (responseNeeded) {
                respond(
                    device,
                    requestId,
                    if (isWeaveCccd) BluetoothGatt.GATT_SUCCESS else BluetoothGatt.GATT_FAILURE,
                    offset,
                    null
                )
            }
        }
    }

    companion object {
        private const val TAG = "OpenShareGatt"
        private const val DEFAULT_MTU = 23

        val SERVICE_UUID: UUID = UUID.fromString("0000fef3-0000-1000-8000-00805f9b34fb")
        val SLOT0_UUID: UUID = UUID.fromString("00000000-0000-3000-8000-000000000000")
        val WEAVE_WRITE_UUID: UUID = UUID.fromString("00000100-0004-1000-8000-001a11000101")
        val WEAVE_NOTIFY_UUID: UUID = UUID.fromString("00000100-0004-1000-8000-001a11000102")
        val CCCD_UUID: UUID = UUID.fromString("00002902-0000-1000-8000-00805f9b34fb")
    }
}

package org.openshare.android.ble

import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothServerSocket
import android.bluetooth.BluetoothSocket
import android.util.Log
import org.openshare.android.bridge.NativeBridge
import java.io.IOException
import java.io.OutputStream
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * BLE L2CAP CoC listener (insecure, dynamic PSM). The PSM must be known
 * before the advert is built, so [start] is called before nativeStart and
 * the returned PSM is handed to Rust.
 *
 * Each accepted socket becomes a byte pipe into Rust: a reader thread pumps
 * socket -> nativePipeBytes, and Rust writes back via [write]. Session ids
 * are "l2cap-<address>-<counter>".
 */
class L2capServer(private val adapter: BluetoothAdapter?) {

    private class Client(
        val sessionId: String,
        val socket: BluetoothSocket,
        val output: OutputStream?
    ) {
        val writeLock = Object()

        /** True once the session has been ended towards Rust (or by Rust). */
        val ended = AtomicBoolean(false)
    }

    @Volatile
    private var serverSocket: BluetoothServerSocket? = null

    @Volatile
    private var running = false

    private val clients = ConcurrentHashMap<String, Client>()
    private val counter = AtomicInteger(0)

    /** Opens the listener. Returns the PSM, or 0 if unavailable. */
    fun start(): Int {
        val btAdapter = adapter ?: return 0
        val socket = try {
            btAdapter.listenUsingInsecureL2capChannel()
        } catch (e: IOException) {
            Log.w(TAG, "listenUsingInsecureL2capChannel failed", e)
            return 0
        } catch (e: SecurityException) {
            Log.w(TAG, "listenUsingInsecureL2capChannel denied", e)
            return 0
        }
        serverSocket = socket
        running = true
        Thread({ acceptLoop(socket) }, "openshare-l2cap-accept").apply {
            isDaemon = true
            start()
        }
        return try {
            socket.psm
        } catch (e: SecurityException) {
            Log.w(TAG, "Reading L2CAP PSM denied", e)
            0
        }
    }

    fun stop() {
        running = false
        try {
            serverSocket?.close()
        } catch (e: IOException) {
            Log.w(TAG, "Closing L2CAP server socket failed", e)
        }
        serverSocket = null
        // Suppress nativePipeEnd: the whole core is stopping anyway.
        for (client in clients.values.toList()) {
            closeClient(client, notifyNative = false)
        }
        clients.clear()
    }

    /**
     * Writes bytes from Rust to the socket. Called on a Rust thread; a
     * blocking write here is the backpressure signal towards Rust.
     */
    fun write(sessionId: String, bytes: ByteArray) {
        val client = clients[sessionId] ?: return
        val output = client.output ?: return
        synchronized(client.writeLock) {
            try {
                output.write(bytes)
                output.flush()
            } catch (e: IOException) {
                Log.w(TAG, "L2CAP write failed for $sessionId", e)
                closeClient(client, notifyNative = true)
            }
        }
    }

    /** Rust closed this pipe; close the socket without echoing nativePipeEnd. */
    fun close(sessionId: String) {
        val client = clients[sessionId] ?: return
        closeClient(client, notifyNative = false)
    }

    private fun acceptLoop(socket: BluetoothServerSocket) {
        while (running) {
            val clientSocket = try {
                socket.accept()
            } catch (e: IOException) {
                if (running) Log.w(TAG, "L2CAP accept failed", e)
                break
            } catch (e: SecurityException) {
                Log.w(TAG, "L2CAP accept denied", e)
                break
            }
            handleClient(clientSocket)
        }
    }

    private fun handleClient(socket: BluetoothSocket) {
        val address = try {
            socket.remoteDevice?.address
        } catch (e: SecurityException) {
            null
        }
        val sessionId = "l2cap-" + (address ?: "unknown") + "-" + counter.incrementAndGet()
        val output = try {
            socket.outputStream
        } catch (e: IOException) {
            Log.w(TAG, "L2CAP output stream failed", e)
            null
        }
        val client = Client(sessionId, socket, output)
        clients[sessionId] = client
        try {
            NativeBridge.nativePipeStart(sessionId)
        } catch (e: Throwable) {
            Log.w(TAG, "nativePipeStart failed", e)
            closeClient(client, notifyNative = false)
            return
        }
        Thread({ readLoop(client) }, "openshare-l2cap-$sessionId").apply {
            isDaemon = true
            start()
        }
    }

    private fun readLoop(client: Client) {
        val input = try {
            client.socket.inputStream
        } catch (e: IOException) {
            Log.w(TAG, "L2CAP input stream failed", e)
            closeClient(client, notifyNative = true)
            return
        }
        val buffer = ByteArray(BUFFER_SIZE)
        try {
            while (true) {
                val read = input.read(buffer)
                if (read < 0) break
                if (read > 0) {
                    NativeBridge.nativePipeBytes(client.sessionId, buffer.copyOf(read))
                }
            }
        } catch (e: IOException) {
            // Socket closed locally or by the peer; handled below.
            Log.d(TAG, "L2CAP read ended for ${client.sessionId}: ${e.message}")
        } catch (e: Throwable) {
            Log.w(TAG, "nativePipeBytes failed", e)
        }
        closeClient(client, notifyNative = true)
    }

    private fun closeClient(client: Client, notifyNative: Boolean) {
        clients.remove(client.sessionId)
        if (!notifyNative) {
            // Rust initiated the close (or everything is stopping): make
            // sure the reader thread does not report nativePipeEnd.
            client.ended.set(true)
        }
        try {
            client.socket.close()
        } catch (e: IOException) {
            Log.d(TAG, "L2CAP socket close failed: ${e.message}")
        }
        if (notifyNative && client.ended.compareAndSet(false, true)) {
            try {
                NativeBridge.nativePipeEnd(client.sessionId)
            } catch (e: Throwable) {
                Log.w(TAG, "nativePipeEnd failed", e)
            }
        }
    }

    companion object {
        private const val TAG = "OpenShareL2cap"
        private const val BUFFER_SIZE = 16 * 1024
    }
}

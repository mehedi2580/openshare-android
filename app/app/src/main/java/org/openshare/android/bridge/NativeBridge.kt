package org.openshare.android.bridge

/**
 * JNI contract between Kotlin (radios/UI) and the Rust protocol core
 * (`librqs_lib.so`, see ARCHITECTURE.md §4).
 *
 * The Rust side implements the `external fun`s below and calls back into
 * [NativeListener] from its own threads. Listener implementations must
 * therefore be thread-safe and must not block for long, except
 * [NativeListener.joinNetwork] / [NativeListener.hostNetwork], which are
 * expected to block until the Wi-Fi operation completes or times out.
 */
interface NativeListener {
    /**
     * Transfer state event.
     *
     * @param kind "Inbound" or "Outbound".
     * @param state e.g. "WaitingForUserConsent", "ReceivingFiles",
     *   "Finished", "Rejected", "Cancelled", "Disconnected".
     * @param filesJson JSON array of file-name strings, or null.
     * @param savedPathsJson on "Finished", JSON array of absolute paths of
     *   the received files in the staging directory, or null.
     * @param destination final destination description, or null.
     */
    fun onEvent(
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
    )

    /** A weave packet Rust wants sent as a GATT notification to [sessionId]. */
    fun onWeaveNotify(sessionId: String, packet: ByteArray)

    /** Bytes Rust wants written to the L2CAP pipe [sessionId]. */
    fun onPipeBytes(sessionId: String, bytes: ByteArray)

    /** Rust closed the L2CAP pipe [sessionId]; Kotlin should close the socket. */
    fun onPipeClosed(sessionId: String)

    /**
     * Join the peer's Wi-Fi network (bandwidth upgrade). Blocks until the
     * network is up (system confirmation dialog may be shown) or fails.
     */
    fun joinNetwork(ssid: String, password: String): Boolean

    /**
     * Host a local-only hotspot for the peer to join. Blocks until started
     * or failed. Returns [ssid, passphrase, gatewayIp, frequencyMhz] or null.
     */
    fun hostNetwork(): Array<String>?

    /** Leave any joined network and stop any hosted hotspot. Idempotent. */
    fun releaseWifi()
}

object NativeBridge {
    init {
        System.loadLibrary("rqs_lib")
    }

    /**
     * Start the Rust core (TCP/mDNS receive + BLE session handling).
     *
     * @param l2capPsm PSM of the Kotlin L2CAP listener, or 0 if unavailable.
     * @return [fullAdvert, headerExtended, headerLegacy] — 0xFEF3 service-data
     *   payloads built by Rust — or null on failure.
     */
    external fun nativeStart(
        deviceName: String,
        downloadDir: String,
        l2capPsm: Int,
        listener: NativeListener
    ): Array<ByteArray>?

    external fun nativeStop()

    external fun nativeConsent(id: String, accept: Boolean)

    external fun nativeCancel(id: String)

    /** A GATT weave session started; [mtu] is the negotiated ATT MTU. */
    external fun nativeWeaveStart(sessionId: String, mtu: Int)

    external fun nativeWeavePacket(sessionId: String, packet: ByteArray)

    external fun nativeWeaveEnd(sessionId: String)

    /** An L2CAP pipe connected. */
    external fun nativePipeStart(sessionId: String)

    external fun nativePipeBytes(sessionId: String, bytes: ByteArray)

    external fun nativePipeEnd(sessionId: String)
}

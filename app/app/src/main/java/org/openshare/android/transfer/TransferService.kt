package org.openshare.android.transfer

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import org.openshare.android.MainActivity

/**
 * Foreground service that keeps the process (Rust core + BLE/Wi-Fi
 * transports) alive while receive mode is on, so transfers survive the
 * activity going to background (critical on MIUI/HyperOS/ColorOS).
 *
 * The receiver itself is owned by [ReceiverController]; this service only
 * provides process lifetime and the ongoing notification. Starting it
 * again with a new text extra updates the notification.
 */
class TransferService : Service() {

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val text = intent?.getStringExtra(EXTRA_TEXT) ?: DEFAULT_TEXT
        startForeground(NOTIF_ID, buildNotification(text))
        return START_STICKY
    }

    private fun buildNotification(text: String): Notification {
        val nm = getSystemService(NotificationManager::class.java)
        nm?.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "File transfers", NotificationManager.IMPORTANCE_LOW)
        )
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pendingIntent = PendingIntent.getActivity(
            this,
            0,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("OpenShare")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentIntent(pendingIntent)
            .setOngoing(true)
            .build()
    }

    companion object {
        const val NOTIF_ID = 1
        private const val CHANNEL_ID = "transfers"
        private const val EXTRA_TEXT = "org.openshare.android.extra.TEXT"
        private const val DEFAULT_TEXT = "Ready to receive files"

        /** Starts the foreground service, or updates its notification text. */
        fun start(context: Context, text: String) {
            val intent = Intent(context, TransferService::class.java)
                .putExtra(EXTRA_TEXT, text)
            ContextCompat.startForegroundService(context, intent)
        }

        fun updateText(context: Context, text: String) = start(context, text)

        fun stop(context: Context) {
            context.stopService(Intent(context, TransferService::class.java))
        }
    }
}

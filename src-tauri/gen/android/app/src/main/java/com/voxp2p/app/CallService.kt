package com.voxp2p.app

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.content.res.Configuration
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import java.util.Locale

class CallService : Service() {
    companion object {
        private const val TAG = "VoxP2P"
        const val ACTION_START = "com.voxp2p.app.action.START_CALL"
        const val ACTION_STOP = "com.voxp2p.app.action.STOP_CALL"
        const val CHANNEL_ID = "voxp2p_active_call_channel"
        const val NOTIFICATION_ID = 4040

        @JvmStatic
        fun startService(context: Context, title: String?, text: String?, language: String?): Boolean {
            try {
                if (ContextCompat.checkSelfPermission(context, Manifest.permission.RECORD_AUDIO)
                    != PackageManager.PERMISSION_GRANTED
                ) {
                    Log.w(TAG, "Cannot start the call service without microphone permission")
                    return false
                }
                val intent = Intent(context, CallService::class.java).apply {
                    action = ACTION_START
                    putExtra("title", title)
                    putExtra("text", text)
                    putExtra("language", language)
                }
                context.startForegroundService(intent)
                return true
            } catch (e: Exception) {
                Log.e(TAG, "Could not start the call service", e)
                return false
            }
        }

        @JvmStatic
        fun stopService(context: Context) {
            val intent = Intent(context, CallService::class.java).apply { action = ACTION_STOP }
            try {
                context.startService(intent)
            } catch (e: IllegalStateException) {
                // Android can block delivering a start command from the background.
                // Stopping the service directly still runs its onDestroy cleanup.
                try {
                    context.stopService(intent)
                } catch (error: SecurityException) {
                    Log.e(TAG, "Could not stop the call service", error)
                }
            } catch (e: SecurityException) {
                Log.e(TAG, "Could not send the stop command to the call service", e)
            }
        }
    }

    private var wakeLock: PowerManager.WakeLock? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action != ACTION_START) {
            if (stopSelfResult(startId)) {
                stopForeground(STOP_FOREGROUND_REMOVE)
                releaseWakeLock()
            }
            return START_NOT_STICKY
        }

        try {
            val language = intent.getStringExtra("language")
            val localeContext = if (language == null) this else {
                val config = Configuration(resources.configuration)
                config.setLocale(Locale.forLanguageTag(language))
                createConfigurationContext(config)
            }
            createNotificationChannel(localeContext)
            val notification = buildNotification(
                intent.getStringExtra("title") ?: localeContext.getString(R.string.call_notification_title),
                intent.getStringExtra("text") ?: localeContext.getString(R.string.call_notification_text)
            )
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
            acquireWakeLock()
        } catch (e: Exception) {
            Log.e(TAG, "Could not promote the call service to the foreground", e)
            if (stopSelfResult(startId)) {
                stopForeground(STOP_FOREGROUND_REMOVE)
                releaseWakeLock()
            }
        }

        return START_NOT_STICKY
    }

    private fun acquireWakeLock() {
        if (wakeLock == null) {
            try {
                val powerManager = getSystemService(Context.POWER_SERVICE) as PowerManager
                wakeLock = powerManager.newWakeLock(
                    PowerManager.PARTIAL_WAKE_LOCK,
                    "VoxP2P::CallWakeLock"
                ).apply {
                    setReferenceCounted(false)
                    acquire(4 * 60 * 60 * 1000L) // 4 hours maximum timeout
                }
            } catch (e: Exception) {
                Log.w(TAG, "Could not acquire the call wake lock", e)
            }
        }
    }

    private fun releaseWakeLock() {
        try {
            wakeLock?.let {
                if (it.isHeld) {
                    it.release()
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "Could not release the call wake lock", e)
        }
        wakeLock = null
    }

    private fun createNotificationChannel(localeContext: Context) {
        val manager = getSystemService(NotificationManager::class.java)
        val channel = NotificationChannel(
            CHANNEL_ID,
            localeContext.getString(R.string.call_notification_channel),
            NotificationManager.IMPORTANCE_LOW
        ).apply {
            description = localeContext.getString(R.string.call_notification_channel_description)
            setShowBadge(false)
        }
        manager?.createNotificationChannel(channel)
    }

    private fun buildNotification(title: String, text: String): Notification {
        val launchIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val pendingIntent = PendingIntent.getActivity(
            this,
            0,
            launchIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )

        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle(title)
            .setContentText(text)
            .setSmallIcon(android.R.drawable.stat_sys_phone_call)
            .setOngoing(true)
            .setContentIntent(pendingIntent)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setCategory(NotificationCompat.CATEGORY_CALL)
            .build()
    }

    override fun onDestroy() {
        stopForeground(STOP_FOREGROUND_REMOVE)
        releaseWakeLock()
        super.onDestroy()
    }
}

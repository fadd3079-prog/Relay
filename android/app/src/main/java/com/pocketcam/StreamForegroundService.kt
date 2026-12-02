package com.pocketcam

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.BatteryManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

class StreamForegroundService : Service(), NativeBridge.Listener {

    data class StatusSnapshot(
        val running: Boolean,
        val connected: Boolean,
        val isUsb: Boolean,
        val streamMode: Int,
        val activeLens: Int,
        val width: Int,
        val height: Int,
        val fps: Int,
        val batteryPct: Int,
        val tempCelsius: Int
    )

    companion object {
        private const val CHANNEL_ID = "pocketcam_stream"
        private const val NOTIFICATION_ID = 101
        private const val TCP_PORT = 19877
        private const val TELEMETRY_POLL_MS = 5000L

        @Volatile
        var isRunning: Boolean = false
            private set

        @Volatile
        var currentStatus: StatusSnapshot = StatusSnapshot(
            running = false,
            connected = false,
            isUsb = false,
            streamMode = NativeBridge.MODE_IDLE,
            activeLens = 0,
            width = 1920,
            height = 1080,
            fps = 30,
            batteryPct = 100,
            tempCelsius = 30
        )
            private set

        @Volatile
        var statusObserver: ((StatusSnapshot) -> Unit)? = null
    }

    private var controlThread: HandlerThread? = null
    private var controlHandler: Handler? = null
    private var cameraController: CameraController? = null
    private var audioController: AudioController? = null

    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null

    private var minEv = -12
    private var maxEv = 12
    private var maxZoomX100 = 400
    private var activeLens = 0
    private var streamMode = NativeBridge.MODE_IDLE
    private var connected = false
    private var isUsb = false
    private var videoW = 1920
    private var videoH = 1080
    private var videoFps = 30

    private val telemetryRunnable = object : Runnable {
        override fun run() {
            publishTelemetry()
            controlHandler?.postDelayed(this, TELEMETRY_POLL_MS)
        }
    }

    override fun onCreate() {
        super.onCreate()
        isRunning = true

        createNotificationChannel()
        startForegroundCompat()
        acquireLocks()

        controlThread = HandlerThread("PocketCamControl").apply { start() }
        controlHandler = Handler(controlThread!!.looper)

        cameraController = CameraController(this) { caps ->
            minEv = caps.minEv
            maxEv = caps.maxEv
            maxZoomX100 = caps.maxZoomX100
            activeLens = caps.activeLens
            publishTelemetry()
        }
        audioController = AudioController(this)

        NativeBridge.listener = this
        val deviceName = "${Build.MANUFACTURER} ${Build.MODEL}".trim().ifEmpty { "Relay" }
        try {
            NativeBridge.nativeInit(NativeBridge, deviceName, TCP_PORT)
        } catch (err: Throwable) {
            android.util.Log.e("PocketCamService", "nativeInit failed", err)
        }

        publishTelemetry()
        controlHandler?.postDelayed(telemetryRunnable, TELEMETRY_POLL_MS)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        return START_STICKY
    }

    override fun onDestroy() {
        isRunning = false
        controlHandler?.removeCallbacksAndMessages(null)
        NativeBridge.listener = null
        NativeBridge.nativeShutdown()

        cameraController?.stop()
        cameraController = null
        audioController?.stop()
        audioController = null

        controlThread?.quitSafely()
        controlThread = null
        controlHandler = null

        releaseLocks()
        updateSnapshot(0, 0)
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onConnectionChanged(connected: Boolean, isUsb: Boolean) {
        controlHandler?.post {
            this.connected = connected
            this.isUsb = isUsb
            if (connected) {
                publishTelemetry()
            } else {
                applyStreamMode(NativeBridge.MODE_IDLE)
                publishTelemetry()
            }
            updateNotification()
        }
    }

    override fun onCommand(cmdId: Int, a1: Int, a2: Int, a3: Int, a4: Int) {
        controlHandler?.post {
            when (cmdId) {
                NativeBridge.CMD_SET_STREAM_MODE -> applyStreamMode(a1)
                NativeBridge.CMD_SWITCH_CAMERA -> cameraController?.switchCamera(a1)
                NativeBridge.CMD_SET_VIDEO_CONFIG -> {
                    videoW = a1
                    videoH = a2
                    videoFps = a3
                    cameraController?.setVideoConfig(a1, a2, a3, a4)
                }
                NativeBridge.CMD_SET_EXPOSURE_MODE -> cameraController?.setExposureMode(a1 != 0, a2)
                NativeBridge.CMD_SET_FOCUS -> cameraController?.setFocus(a1, a2, a3)
                NativeBridge.CMD_SET_WHITE_BALANCE -> cameraController?.setWhiteBalance(a1 != 0, a2)
                NativeBridge.CMD_SET_ZOOM -> cameraController?.setZoom(a1)
                NativeBridge.CMD_SET_MIC_SOURCE -> audioController?.setMicSource(a1)
            }
            publishTelemetry()
        }
    }

    private fun applyStreamMode(mode: Int) {
        streamMode = mode.coerceIn(0, 3)
        val useCamera = streamMode == NativeBridge.MODE_WEBCAM_ONLY ||
            streamMode == NativeBridge.MODE_HYBRID
        val useMic = streamMode == NativeBridge.MODE_MIC_ONLY ||
            streamMode == NativeBridge.MODE_HYBRID

        if (useCamera) {
            cameraController?.start()
        } else {
            cameraController?.stop()
        }

        if (useMic) {
            audioController?.start()
        } else {
            audioController?.stop()
        }
        updateNotification()
    }

    private fun publishTelemetry() {
        val batteryIntent = registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        val level = batteryIntent?.getIntExtra(BatteryManager.EXTRA_LEVEL, 100) ?: 100
        val scale = batteryIntent?.getIntExtra(BatteryManager.EXTRA_SCALE, 100) ?: 100
        val pct = ((level * 100f) / scale.coerceAtLeast(1)).toInt().coerceIn(0, 100)
        val tempTenths = batteryIntent?.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, 300) ?: 300
        val tempC = (tempTenths / 10).coerceIn(0, 255)

        NativeBridge.nativeUpdateTelemetry(minEv, maxEv, maxZoomX100, activeLens, pct, tempC)
        updateSnapshot(pct, tempC)
    }

    private fun updateSnapshot(batteryPct: Int, tempCelsius: Int) {
        val snap = StatusSnapshot(
            running = isRunning,
            connected = connected,
            isUsb = isUsb,
            streamMode = streamMode,
            activeLens = activeLens,
            width = videoW,
            height = videoH,
            fps = videoFps,
            batteryPct = batteryPct,
            tempCelsius = tempCelsius
        )
        currentStatus = snap
        statusObserver?.invoke(snap)
    }

    private fun createNotificationChannel() {
        val mgr = getSystemService(NotificationManager::class.java)
        val ch = NotificationChannel(
            CHANNEL_ID,
            "Relay Streaming Service",
            NotificationManager.IMPORTANCE_LOW
        )
        ch.setSound(null, null)
        mgr.createNotificationChannel(ch)
    }

    private fun buildNotification(): Notification {
        val launchIntent = Intent(this, MainActivity::class.java)
        val pi = PendingIntent.getActivity(
            this,
            0,
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
        val statusText = when {
            !connected -> "Listening on ADB & Wi-Fi :19877"
            isUsb -> "Streaming via USB ADB"
            else -> "Streaming via Wi-Fi"
        }
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(statusText)
            .setSmallIcon(android.R.drawable.presence_video_online)
            .setOngoing(true)
            .setContentIntent(pi)
            .build()
    }

    private fun updateNotification() {
        val mgr = getSystemService(NotificationManager::class.java)
        mgr.notify(NOTIFICATION_ID, buildNotification())
    }

    private fun startForegroundCompat() {
        var fgsType = 0
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            fgsType = fgsType or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
        }
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            fgsType = fgsType or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        }
        if (fgsType == 0) {
            fgsType = ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA or
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        }
        ServiceCompat.startForeground(this, NOTIFICATION_ID, buildNotification(), fgsType)
    }

    private fun acquireLocks() {
        val pm = getSystemService(PowerManager::class.java)
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "Relay:StreamWakeLock").apply {
            setReferenceCounted(false)
            acquire()
        }

        val wm = applicationContext.getSystemService(WifiManager::class.java)
        val lockMode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            WifiManager.WIFI_MODE_FULL_LOW_LATENCY
        } else {
            @Suppress("DEPRECATION")
            WifiManager.WIFI_MODE_FULL_HIGH_PERF
        }
        wifiLock = wm.createWifiLock(lockMode, "Relay:StreamWifiLock").apply {
            setReferenceCounted(false)
            acquire()
        }
    }

    private fun releaseLocks() {
        try {
            if (wakeLock?.isHeld == true) wakeLock?.release()
        } catch (_: Exception) {
        }
        wakeLock = null

        try {
            if (wifiLock?.isHeld == true) wifiLock?.release()
        } catch (_: Exception) {
        }
        wifiLock = null
    }
}

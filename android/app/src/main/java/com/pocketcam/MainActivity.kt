package com.pocketcam

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.TextView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import java.net.Inet4Address

class MainActivity : Activity() {

    companion object {
        private const val REQ_PERMISSIONS = 100
    }

    private lateinit var txtConnectionStatus: TextView
    private lateinit var txtModeStatus: TextView
    private lateinit var txtTelemetry: TextView
    private lateinit var txtEndpointIp: TextView
    private lateinit var txtGuidanceNote: TextView
    private lateinit var btnToggleService: Button
    private lateinit var btnBlackout: Button
    private lateinit var btnBatteryGuidance: Button
    private lateinit var blackoutOverlay: FrameLayout

    private var blackoutActive = false
    private lateinit var doubleTapDetector: GestureDetector

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        txtConnectionStatus = findViewById(R.id.txtConnectionStatus)
        txtModeStatus = findViewById(R.id.txtModeStatus)
        txtTelemetry = findViewById(R.id.txtTelemetry)
        txtEndpointIp = findViewById(R.id.txtEndpointIp)
        txtGuidanceNote = findViewById(R.id.txtGuidanceNote)
        btnToggleService = findViewById(R.id.btnToggleService)
        btnBlackout = findViewById(R.id.btnBlackout)
        btnBatteryGuidance = findViewById(R.id.btnBatteryGuidance)
        blackoutOverlay = findViewById(R.id.blackoutOverlay)

        doubleTapDetector = GestureDetector(
            this,
            object : GestureDetector.SimpleOnGestureListener() {
                override fun onDoubleTap(e: MotionEvent): Boolean {
                    setBlackoutMode(false)
                    return true
                }
            }
        )
        blackoutOverlay.setOnTouchListener { _, event ->
            doubleTapDetector.onTouchEvent(event)
            true
        }

        btnToggleService.setOnClickListener {
            if (StreamForegroundService.isRunning) {
                stopService(Intent(this, StreamForegroundService::class.java))
                renderStatus(StreamForegroundService.currentStatus.copy(running = false, connected = false))
            } else {
                ensurePermissionsAndStart()
            }
        }

        btnBlackout.setOnClickListener { setBlackoutMode(true) }
        btnBatteryGuidance.setOnClickListener { openBatteryOptimizationSettings() }

        updateGuidanceNote()
        ensurePermissionsAndStart()
    }

    override fun onResume() {
        super.onResume()
        StreamForegroundService.statusObserver = { snap ->
            runOnUiThread { renderStatus(snap) }
        }
        renderStatus(StreamForegroundService.currentStatus)
        txtEndpointIp.text = "LAN IP: ${resolveLanIpv4() ?: "Not on Wi-Fi (USB ADB ready)"}"
        updateGuidanceNote()
    }

    override fun onPause() {
        StreamForegroundService.statusObserver = null
        super.onPause()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQ_PERMISSIONS && hasRequiredMediaPermissions()) {
            startRelayService()
        }
    }

    private fun ensurePermissionsAndStart() {
        val needed = mutableListOf<String>()
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            needed += Manifest.permission.CAMERA
        }
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            needed += Manifest.permission.RECORD_AUDIO
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            needed += Manifest.permission.POST_NOTIFICATIONS
        }

        if (needed.isNotEmpty()) {
            ActivityCompat.requestPermissions(this, needed.toTypedArray(), REQ_PERMISSIONS)
            return
        }
        startRelayService()
    }

    private fun hasRequiredMediaPermissions(): Boolean {
        val cam = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
        val mic = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        return cam || mic
    }

    private fun startRelayService() {
        val intent = Intent(this, StreamForegroundService::class.java)
        ContextCompat.startForegroundService(this, intent)
        renderStatus(StreamForegroundService.currentStatus.copy(running = true))
    }

    private fun renderStatus(s: StreamForegroundService.StatusSnapshot) {
        if (!s.running) {
            txtConnectionStatus.text = "Service Stopped"
            txtConnectionStatus.setTextColor(0xFFFF6B6B.toInt())
            btnToggleService.setText(R.string.btn_start_service)
        } else if (s.connected) {
            txtConnectionStatus.text = if (s.isUsb) "Connected: USB ADB" else "Connected: Wi-Fi"
            txtConnectionStatus.setTextColor(0xFF4CAF50.toInt())
            btnToggleService.setText(R.string.btn_stop_service)
        } else {
            txtConnectionStatus.text = "Ready  •  Waiting for Desktop"
            txtConnectionStatus.setTextColor(0xFFFFC107.toInt())
            btnToggleService.setText(R.string.btn_stop_service)
        }

        val modeLabel = when (s.streamMode) {
            NativeBridge.MODE_WEBCAM_ONLY -> "Webcam"
            NativeBridge.MODE_MIC_ONLY -> "Mic"
            NativeBridge.MODE_HYBRID -> "Hybrid"
            else -> "Idle"
        }
        val camOn = if (s.streamMode == 1 || s.streamMode == 3) "On" else "Off"
        val micOn = if (s.streamMode == 2 || s.streamMode == 3) "On" else "Off"
        val lensLabel = if (s.activeLens == 1) "Front" else "Back"
        txtModeStatus.text = "Mode: $modeLabel  |  Cam ($lensLabel): $camOn  |  Mic: $micOn"
        txtTelemetry.text =
            "Video: ${s.width}x${s.height} @ ${s.fps}fps  |  Battery: ${s.batteryPct}%  ${s.tempCelsius}°C"
    }

    private fun setBlackoutMode(enable: Boolean) {
        blackoutActive = enable
        blackoutOverlay.visibility = if (enable) View.VISIBLE else View.GONE
        val lp = window.attributes
        lp.screenBrightness = if (enable) 0.01f else WindowManager.LayoutParams.BRIGHTNESS_OVERRIDE_NONE
        window.attributes = lp
    }

    private fun openBatteryOptimizationSettings() {
        val pm = getSystemService(PowerManager::class.java)
        if (!pm.isIgnoringBatteryOptimizations(packageName)) {
            val req = Intent(
                Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                Uri.parse("package:$packageName")
            )
            if (tryStartActivity(req)) return
        }
        if (tryStartActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))) return
        tryStartActivity(
            Intent(
                Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                Uri.parse("package:$packageName")
            )
        )
    }

    private fun tryStartActivity(intent: Intent): Boolean {
        return try {
            startActivity(intent)
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun updateGuidanceNote() {
        val pm = getSystemService(PowerManager::class.java)
        val unrestricted = pm.isIgnoringBatteryOptimizations(packageName)
        val oemHint = if (Build.MANUFACTURER.equals("Xiaomi", ignoreCase = true) ||
            Build.MANUFACTURER.equals("Redmi", ignoreCase = true) ||
            Build.MANUFACTURER.equals("POCO", ignoreCase = true)
        ) {
            " On Xiaomi/HyperOS, enable 'No restrictions' under Battery saver & Autostart."
        } else {
            ""
        }
        txtGuidanceNote.text = if (unrestricted) {
            "Battery optimization: Unrestricted (background & screen-off ready).$oemHint"
        } else {
            "Tip: Tap 'Battery & Background Settings' and set Unrestricted so screen-off streaming never pauses.$oemHint"
        }
    }

    private fun resolveLanIpv4(): String? {
        val cm = getSystemService(ConnectivityManager::class.java)
        val net = cm.activeNetwork ?: return null
        val lp: LinkProperties = cm.getLinkProperties(net) ?: return null
        return lp.linkAddresses
            .map { it.address }
            .filterIsInstance<Inet4Address>()
            .firstOrNull { !it.isLoopbackAddress }
            ?.hostAddress
    }
}

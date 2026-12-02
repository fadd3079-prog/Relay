package com.pocketcam

import java.nio.ByteBuffer

object NativeBridge {
    const val CMD_SET_STREAM_MODE = 1
    const val CMD_SWITCH_CAMERA = 2
    const val CMD_SET_VIDEO_CONFIG = 3
    const val CMD_SET_EXPOSURE_MODE = 4
    const val CMD_SET_FOCUS = 5
    const val CMD_SET_WHITE_BALANCE = 6
    const val CMD_SET_ZOOM = 7
    const val CMD_SET_MIC_SOURCE = 8

    const val MODE_IDLE = 0
    const val MODE_WEBCAM_ONLY = 1
    const val MODE_MIC_ONLY = 2
    const val MODE_HYBRID = 3

    const val VIDEO_KIND_PFRAME = 0
    const val VIDEO_KIND_KEYFRAME = 1
    const val VIDEO_KIND_CONFIG = 2

    interface Listener {
        fun onConnectionChanged(connected: Boolean, isUsb: Boolean)
        fun onCommand(cmdId: Int, a1: Int, a2: Int, a3: Int, a4: Int)
    }

    init {
        System.loadLibrary("pocketcam_android_core")
    }

    @Volatile
    var listener: Listener? = null

    fun onConnectionChanged(connected: Boolean, isUsb: Boolean) {
        listener?.onConnectionChanged(connected, isUsb)
    }

    fun onCommand(cmdId: Int, a1: Int, a2: Int, a3: Int, a4: Int) {
        listener?.onCommand(cmdId, a1, a2, a3, a4)
    }

    external fun nativeInit(callback: Any, deviceName: String, tcpPort: Int): Boolean
    external fun nativeShutdown()
    external fun nativePushVideoNal(
        buf: ByteBuffer,
        offset: Int,
        len: Int,
        kind: Int,
        timestampUs: Long
    )
    external fun nativePushAudioPcm(buf: ByteBuffer, byteLen: Int, timestampUs: Long)
    external fun nativeUpdateTelemetry(
        minEv: Int,
        maxEv: Int,
        maxZoomX100: Int,
        activeLens: Int,
        batteryPct: Int,
        tempCelsius: Int
    )
    external fun nativeResetAudioEncoder()
}

package com.pocketcam

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Rect
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.CaptureResult
import android.hardware.camera2.TotalCaptureResult
import android.hardware.camera2.params.MeteringRectangle
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.RggbChannelVector
import android.hardware.camera2.params.SessionConfiguration
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.Executor
import kotlin.math.abs
import kotlin.math.ln
import kotlin.math.pow
import kotlin.math.roundToInt

class CameraController(
    private val context: Context,
    private val onCapabilities: (Capabilities) -> Unit
) {
    data class Capabilities(
        val minEv: Int,
        val maxEv: Int,
        val maxZoomX100: Int,
        val activeLens: Int
    )

    companion object {
        private const val TAG = "PocketCamCamera"
        private const val FOCUS_LOCK_TIMEOUT_MS = 650L
    }

    private val cameraManager =
        context.getSystemService(Context.CAMERA_SERVICE) as CameraManager

    private var codecThread: HandlerThread? = null
    private var codecHandler: Handler? = null
    private var cameraThread: HandlerThread? = null
    private var cameraHandler: Handler? = null

    private var mediaCodec: MediaCodec? = null
    private var inputSurface: Surface? = null
    private var cameraDevice: CameraDevice? = null
    private var captureSession: CameraCaptureSession? = null
    private var requestBuilder: CaptureRequest.Builder? = null

    private var activeArraySize: Rect = Rect(0, 0, 1920, 1080)
    private var aeRange: Range<Int> = Range(-12, 12)
    private var availableFpsRanges: Array<Range<Int>> = arrayOf(Range(15, 30), Range(30, 30))
    private var availableAfModes: IntArray = intArrayOf(CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_VIDEO)
    private var maxAfRegions: Int = 1
    private var maxAeRegions: Int = 1
    private var maxZoomX100: Int = 400

    private var active = false
    private var currentLens = 0 // 0=BackMain, 1=Front
    private var reqWidth = 1920
    private var reqHeight = 1080
    private var reqFps = 30
    private var reqBitrateKbps = 6000

    private var evStep = 0
    private var focusMode = 0 // 0=ContinuousAuto, 1=TouchTrigger, 2=LockCurrent
    private var focusNormX = 5000
    private var focusNormY = 5000
    private var pendingFocusLock = false
    private var aeLocked = false
    private var manualWb = false
    private var wbKelvin = 5500
    private var zoomX100 = 100

    // Reused only if a device MediaCodec returns a non-direct ByteBuffer.
    private var fallbackDirectBuf: ByteBuffer? = null

    private val focusLockTimeoutRunnable = Runnable {
        if (pendingFocusLock) {
            pendingFocusLock = false
            lockFocusNow()
        }
    }

    @SuppressLint("MissingPermission")
    fun start() {
        if (active) return
        active = true
        ensureThreads()
        openPipeline()
    }

    fun stop() {
        active = false
        pendingFocusLock = false
        cameraHandler?.removeCallbacks(focusLockTimeoutRunnable)
        closePipeline()
        quitThreads()
    }

    fun switchCamera(lens: Int) {
        val normalized = if (lens == 1) 1 else 0
        if (currentLens == normalized && active) return
        currentLens = normalized
        zoomX100 = 100
        evStep = 0
        pendingFocusLock = false
        aeLocked = false
        if (active) {
            closePipeline()
            openPipeline()
        }
    }

    fun setVideoConfig(width: Int, height: Int, fps: Int, bitrateKbps: Int) {
        reqWidth = width.coerceIn(320, 3840)
        reqHeight = height.coerceIn(240, 2160)
        reqFps = fps.coerceIn(10, 120)
        reqBitrateKbps = bitrateKbps.coerceIn(500, 40_000)
        if (active) {
            closePipeline()
            openPipeline()
        }
    }

    fun setExposureMode(isManual: Boolean, step: Int) {
        evStep = if (isManual) step else 0
        if (!isManual) {
            aeLocked = false
        }
        applyRepeatingRequest()
    }

    fun setFocus(mode: Int, normX: Int, normY: Int) {
        focusMode = mode.coerceIn(0, 2)
        focusNormX = normX.coerceIn(0, 10_000)
        focusNormY = normY.coerceIn(0, 10_000)
        cameraHandler?.removeCallbacks(focusLockTimeoutRunnable)

        val session = captureSession ?: return
        val builder = requestBuilder ?: return
        val handler = cameraHandler ?: return

        val supportsAutoAf = availableAfModes.contains(CameraMetadata.CONTROL_AF_MODE_AUTO)
        if (!supportsAutoAf) {
            pendingFocusLock = false
            applyRepeatingRequest()
            return
        }

        when (focusMode) {
            0 -> {
                pendingFocusLock = false
                aeLocked = false
                applyRepeatingRequest()
            }
            1, 2 -> {
                val lockAfterAf = (focusMode == 2)
                pendingFocusLock = lockAfterAf
                aeLocked = false

                val region = buildMeteringRect(focusNormX, focusNormY)
                builder.set(CaptureRequest.CONTROL_AF_MODE, CameraMetadata.CONTROL_AF_MODE_AUTO)
                if (maxAfRegions > 0) {
                    builder.set(CaptureRequest.CONTROL_AF_REGIONS, arrayOf(region))
                }
                if (maxAeRegions > 0) {
                    builder.set(CaptureRequest.CONTROL_AE_REGIONS, arrayOf(region))
                }
                builder.set(CaptureRequest.CONTROL_AE_LOCK, false)

                try {
                    builder.set(
                        CaptureRequest.CONTROL_AF_TRIGGER,
                        CameraMetadata.CONTROL_AF_TRIGGER_START
                    )
                    session.capture(builder.build(), captureCallback, handler)

                    builder.set(
                        CaptureRequest.CONTROL_AF_TRIGGER,
                        CameraMetadata.CONTROL_AF_TRIGGER_IDLE
                    )
                    session.setRepeatingRequest(builder.build(), captureCallback, handler)

                    if (lockAfterAf) {
                        handler.postDelayed(focusLockTimeoutRunnable, FOCUS_LOCK_TIMEOUT_MS)
                    }
                } catch (err: Exception) {
                    Log.w(TAG, "setFocus failed: ${err.message}")
                }
            }
        }
    }

    fun setWhiteBalance(isManual: Boolean, kelvin: Int) {
        manualWb = isManual
        wbKelvin = kelvin.coerceIn(2800, 7500)
        applyRepeatingRequest()
    }

    fun setZoom(ratioX100: Int) {
        zoomX100 = ratioX100.coerceIn(100, maxZoomX100)
        applyRepeatingRequest()
    }

    private fun ensureThreads() {
        if (codecThread == null) {
            codecThread = HandlerThread("PocketCamCodec").apply { start() }
            codecHandler = Handler(codecThread!!.looper)
        }
        if (cameraThread == null) {
            cameraThread = HandlerThread("PocketCamCamera").apply { start() }
            cameraHandler = Handler(cameraThread!!.looper)
        }
    }

    private fun quitThreads() {
        cameraThread?.quitSafely()
        cameraThread = null
        cameraHandler = null
        codecThread?.quitSafely()
        codecThread = null
        codecHandler = null
    }

    @SuppressLint("MissingPermission")
    private fun openPipeline() {
        val camId = findCameraId(currentLens) ?: run {
            Log.e(TAG, "No matching camera found")
            return
        }

        val chars = cameraManager.getCameraCharacteristics(camId)
        activeArraySize = chars.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE)
            ?: Rect(0, 0, 1920, 1080)
        aeRange = chars.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE)
            ?: Range(-12, 12)
        availableFpsRanges = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?: arrayOf(Range(15, 30), Range(30, 30))
        availableAfModes = chars.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES)
            ?: intArrayOf(CameraMetadata.CONTROL_AF_MODE_OFF)
        maxAfRegions = chars.get(CameraCharacteristics.CONTROL_MAX_REGIONS_AF) ?: 0
        maxAeRegions = chars.get(CameraCharacteristics.CONTROL_MAX_REGIONS_AE) ?: 0

        val maxZoom = chars.get(CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM) ?: 4.0f
        maxZoomX100 = (maxZoom * 100f).roundToInt().coerceIn(100, 1000)

        onCapabilities(
            Capabilities(
                minEv = aeRange.lower.coerceIn(-127, 127),
                maxEv = aeRange.upper.coerceIn(-127, 127),
                maxZoomX100 = maxZoomX100,
                activeLens = currentLens
            )
        )

        val encSize = chooseEncoderSize(chars, reqWidth, reqHeight)
        if (!setupMediaCodec(encSize.width, encSize.height, reqFps, reqBitrateKbps)) {
            return
        }

        val handler = cameraHandler ?: return
        try {
            cameraManager.openCamera(
                camId,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(camera: CameraDevice) {
                        if (!active) {
                            camera.close()
                            return
                        }
                        cameraDevice = camera
                        createCaptureSession(camera)
                    }

                    override fun onDisconnected(camera: CameraDevice) {
                        camera.close()
                        if (cameraDevice === camera) {
                            cameraDevice = null
                        }
                    }

                    override fun onError(camera: CameraDevice, error: Int) {
                        Log.e(TAG, "CameraDevice error=$error")
                        camera.close()
                        if (cameraDevice === camera) {
                            cameraDevice = null
                        }
                    }
                },
                handler
            )
        } catch (err: Exception) {
            Log.e(TAG, "openCamera failed: ${err.message}")
            closePipeline()
        }
    }

    private fun buildMediaFormat(
        width: Int,
        height: Int,
        fps: Int,
        bitrateKbps: Int,
        tier: Int
    ): MediaFormat {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
        format.setInteger(
            MediaFormat.KEY_COLOR_FORMAT,
            MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
        )
        format.setInteger(MediaFormat.KEY_BIT_RATE, bitrateKbps * 1000)
        format.setInteger(MediaFormat.KEY_FRAME_RATE, fps)
        format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)

        if (tier <= 1) {
            format.setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
            )
            format.setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
        }
        if (tier == 0) {
            format.setInteger(MediaFormat.KEY_LATENCY, 1)
            format.setInteger(MediaFormat.KEY_PRIORITY, 0)
            format.setInteger(MediaFormat.KEY_PREPEND_HEADER_TO_SYNC_FRAMES, 1)
        }
        return format
    }

    private fun setupMediaCodec(width: Int, height: Int, fps: Int, bitrateKbps: Int): Boolean {
        for (tier in 0..2) {
            var codec: MediaCodec? = null
            try {
                codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
                codec.setCallback(
                    object : MediaCodec.Callback() {
                        override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {}

                        override fun onOutputBufferAvailable(
                            codec: MediaCodec,
                            index: Int,
                            info: MediaCodec.BufferInfo
                        ) {
                            try {
                                if (info.size > 0 && active) {
                                    val buf = codec.getOutputBuffer(index)
                                    if (buf != null) {
                                        val kind = when {
                                            (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0 ->
                                                NativeBridge.VIDEO_KIND_CONFIG
                                            (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0 ->
                                                NativeBridge.VIDEO_KIND_KEYFRAME
                                            else -> NativeBridge.VIDEO_KIND_PFRAME
                                        }
                                        pushOutputBuffer(buf, info.offset, info.size, kind, info.presentationTimeUs)
                                    }
                                }
                            } finally {
                                try {
                                    codec.releaseOutputBuffer(index, false)
                                } catch (_: IllegalStateException) {
                                }
                            }
                        }

                        override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
                            Log.e(TAG, "MediaCodec error: ${e.message}")
                        }

                        override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {}
                    },
                    codecHandler
                )

                val format = buildMediaFormat(width, height, fps, bitrateKbps, tier)
                codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                val surface = codec.createInputSurface()
                codec.start()
                mediaCodec = codec
                inputSurface = surface
                Log.i(TAG, "MediaCodec configured ${width}x${height}@${fps}fps (tier=$tier)")
                return true
            } catch (err: Exception) {
                Log.w(TAG, "MediaCodec configure tier=$tier failed: ${err.message}")
                try {
                    codec?.release()
                } catch (_: Exception) {
                }
            }
        }
        Log.e(TAG, "All MediaCodec configure tiers failed")
        closePipeline()
        return false
    }

    private fun pushOutputBuffer(
        buf: ByteBuffer,
        offset: Int,
        size: Int,
        kind: Int,
        ptsUs: Long
    ) {
        if (buf.isDirect) {
            NativeBridge.nativePushVideoNal(buf, offset, size, kind, ptsUs)
            return
        }

        var tmp = fallbackDirectBuf
        if (tmp == null || tmp.capacity() < size) {
            tmp = ByteBuffer.allocateDirect(maxOf(size, 256 * 1024))
            fallbackDirectBuf = tmp
        }
        tmp.clear()
        val dup = buf.duplicate()
        dup.limit(offset + size)
        dup.position(offset)
        tmp.put(dup)
        tmp.flip()
        NativeBridge.nativePushVideoNal(tmp, 0, size, kind, ptsUs)
    }

    private fun createCaptureSession(camera: CameraDevice) {
        val surface = inputSurface ?: return
        val handler = cameraHandler ?: return
        val executor = Executor { cmd -> handler.post(cmd) }

        try {
            val builder = camera.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                addTarget(surface)
            }
            requestBuilder = builder

            val sessionCfg = SessionConfiguration(
                SessionConfiguration.SESSION_REGULAR,
                listOf(OutputConfiguration(surface)),
                executor,
                object : CameraCaptureSession.StateCallback() {
                    override fun onConfigured(session: CameraCaptureSession) {
                        if (!active) {
                            session.close()
                            return
                        }
                        captureSession = session
                        applyRepeatingRequest()
                    }

                    override fun onConfigureFailed(session: CameraCaptureSession) {
                        Log.e(TAG, "CameraCaptureSession configure failed")
                    }
                }
            )
            camera.createCaptureSession(sessionCfg)
        } catch (err: Exception) {
            Log.e(TAG, "createCaptureSession failed: ${err.message}")
        }
    }

    private fun applyRepeatingRequest() {
        val session = captureSession ?: return
        val builder = requestBuilder ?: return
        val handler = cameraHandler ?: return

        try {
            builder.set(CaptureRequest.CONTROL_MODE, CameraMetadata.CONTROL_MODE_AUTO)
            builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, selectFpsRange(reqFps))
            builder.set(
                CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION,
                evStep.coerceIn(aeRange.lower, aeRange.upper)
            )
            builder.set(CaptureRequest.CONTROL_AE_LOCK, aeLocked)

            val resolvedAfMode = when {
                focusMode == 2 && availableAfModes.contains(CameraMetadata.CONTROL_AF_MODE_OFF) ->
                    CameraMetadata.CONTROL_AF_MODE_OFF
                focusMode == 1 && availableAfModes.contains(CameraMetadata.CONTROL_AF_MODE_AUTO) ->
                    CameraMetadata.CONTROL_AF_MODE_AUTO
                availableAfModes.contains(CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_VIDEO) ->
                    CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_VIDEO
                availableAfModes.contains(CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE) ->
                    CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE
                else -> CameraMetadata.CONTROL_AF_MODE_OFF
            }
            builder.set(CaptureRequest.CONTROL_AF_MODE, resolvedAfMode)
            if (focusMode == 1 && maxAfRegions > 0) {
                val region = buildMeteringRect(focusNormX, focusNormY)
                builder.set(CaptureRequest.CONTROL_AF_REGIONS, arrayOf(region))
            }
            builder.set(CaptureRequest.CONTROL_AF_TRIGGER, CameraMetadata.CONTROL_AF_TRIGGER_IDLE)

            if (manualWb) {
                builder.set(CaptureRequest.CONTROL_AWB_MODE, CameraMetadata.CONTROL_AWB_MODE_OFF)
                builder.set(
                    CaptureRequest.COLOR_CORRECTION_MODE,
                    CameraMetadata.COLOR_CORRECTION_MODE_TRANSFORM_MATRIX
                )
                builder.set(CaptureRequest.COLOR_CORRECTION_GAINS, kelvinToRggb(wbKelvin))
            } else {
                builder.set(CaptureRequest.CONTROL_AWB_MODE, CameraMetadata.CONTROL_AWB_MODE_AUTO)
                builder.set(
                    CaptureRequest.COLOR_CORRECTION_MODE,
                    CameraMetadata.COLOR_CORRECTION_MODE_FAST
                )
            }

            builder.set(CaptureRequest.SCALER_CROP_REGION, computeZoomCropRect(zoomX100))
            session.setRepeatingRequest(builder.build(), captureCallback, handler)
        } catch (err: Exception) {
            Log.w(TAG, "applyRepeatingRequest failed: ${err.message}")
        }
    }

    private fun selectFpsRange(targetFps: Int): Range<Int> {
        val exact = availableFpsRanges.firstOrNull { it.lower == targetFps && it.upper == targetFps }
        if (exact != null) return exact

        val matchingUpper = availableFpsRanges
            .filter { it.upper == targetFps }
            .maxByOrNull { it.lower }
        if (matchingUpper != null) return matchingUpper

        val underTarget = availableFpsRanges
            .filter { it.upper <= targetFps }
            .maxWithOrNull(compareBy<Range<Int>> { it.upper }.thenBy { it.lower })
        return underTarget ?: availableFpsRanges.firstOrNull() ?: Range(15, 30)
    }

    private fun lockFocusNow() {
        aeLocked = true
        focusMode = 2
        applyRepeatingRequest()
    }

    private val captureCallback = object : CameraCaptureSession.CaptureCallback() {
        override fun onCaptureCompleted(
            session: CameraCaptureSession,
            request: CaptureRequest,
            result: TotalCaptureResult
        ) {
            if (!pendingFocusLock) return
            val afState = result.get(CaptureResult.CONTROL_AF_STATE) ?: return
            if (afState == CaptureResult.CONTROL_AF_STATE_FOCUSED_LOCKED ||
                afState == CaptureResult.CONTROL_AF_STATE_NOT_FOCUSED_LOCKED
            ) {
                pendingFocusLock = false
                cameraHandler?.removeCallbacks(focusLockTimeoutRunnable)
                lockFocusNow()
            }
        }
    }

    private fun buildMeteringRect(normX: Int, normY: Int): MeteringRectangle {
        val w = activeArraySize.width().coerceAtLeast(1)
        val h = activeArraySize.height().coerceAtLeast(1)
        val cx = activeArraySize.left + (w * normX / 10_000)
        val cy = activeArraySize.top + (h * normY / 10_000)
        val halfW = (w / 10).coerceAtLeast(32)
        val halfH = (h / 10).coerceAtLeast(32)

        val left = (cx - halfW).coerceIn(activeArraySize.left, activeArraySize.right - 2)
        val top = (cy - halfH).coerceIn(activeArraySize.top, activeArraySize.bottom - 2)
        val right = (cx + halfW).coerceIn(left + 1, activeArraySize.right)
        val bottom = (cy + halfH).coerceIn(top + 1, activeArraySize.bottom)
        return MeteringRectangle(
            Rect(left, top, right, bottom),
            MeteringRectangle.METERING_WEIGHT_MAX
        )
    }

    private fun computeZoomCropRect(ratioX100: Int): Rect {
        val scale = (ratioX100 / 100f).coerceAtLeast(1.0f)
        val fullW = activeArraySize.width()
        val fullH = activeArraySize.height()
        val cropW = (fullW / scale).roundToInt().coerceIn(2, fullW)
        val cropH = (fullH / scale).roundToInt().coerceIn(2, fullH)
        val left = activeArraySize.left + (fullW - cropW) / 2
        val top = activeArraySize.top + (fullH - cropH) / 2
        return Rect(left, top, left + cropW, top + cropH)
    }

    private fun kelvinToRggb(kelvin: Int): RggbChannelVector {
        val temp = (kelvin.coerceIn(2800, 7500)) / 100.0
        val r = if (temp <= 66.0) {
            1.0
        } else {
            (329.698727446 * (temp - 60.0).pow(-0.1332047592) / 255.0).coerceIn(0.4, 2.5)
        }
        val g = if (temp <= 66.0) {
            ((99.4708025861 * ln(temp) - 161.1195681661) / 255.0).coerceIn(0.4, 2.0)
        } else {
            (288.1221695283 * (temp - 60.0).pow(-0.0755148492) / 255.0).coerceIn(0.4, 2.0)
        }
        val b = if (temp >= 66.0) {
            1.0
        } else if (temp <= 19.0) {
            0.3
        } else {
            ((138.5177312231 * ln(temp - 10.0) - 305.0447927307) / 255.0).coerceIn(0.3, 2.5)
        }
        val invG = 1.0f / g.toFloat().coerceAtLeast(0.1f)
        val rGain = (r.toFloat() * invG * 1.6f).coerceIn(0.6f, 4.0f)
        val bGain = (b.toFloat() * invG * 1.6f).coerceIn(0.6f, 4.0f)
        return RggbChannelVector(rGain, 1.0f, 1.0f, bGain)
    }

    private fun findCameraId(lens: Int): String? {
        val targetFacing = if (lens == 1) {
            CameraCharacteristics.LENS_FACING_FRONT
        } else {
            CameraCharacteristics.LENS_FACING_BACK
        }
        var fallback: String? = null
        for (id in cameraManager.cameraIdList) {
            if (fallback == null) fallback = id
            val facing = cameraManager.getCameraCharacteristics(id)
                .get(CameraCharacteristics.LENS_FACING)
            if (facing == targetFacing) return id
        }
        return fallback
    }

    private fun chooseEncoderSize(chars: CameraCharacteristics, targetW: Int, targetH: Int): Size {
        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        val sizes = map?.getOutputSizes(MediaCodec::class.java) ?: return Size(1280, 720)
        return sizes
            .filter { it.width >= it.height }
            .minByOrNull { abs(it.width - targetW) + abs(it.height - targetH) }
            ?: sizes.firstOrNull()
            ?: Size(1280, 720)
    }

    private fun closePipeline() {
        try {
            captureSession?.close()
        } catch (_: Exception) {
        }
        captureSession = null
        requestBuilder = null

        try {
            cameraDevice?.close()
        } catch (_: Exception) {
        }
        cameraDevice = null

        try {
            mediaCodec?.stop()
        } catch (_: Exception) {
        }
        try {
            mediaCodec?.release()
        } catch (_: Exception) {
        }
        mediaCodec = null

        try {
            inputSurface?.release()
        } catch (_: Exception) {
        }
        inputSurface = null
    }
}

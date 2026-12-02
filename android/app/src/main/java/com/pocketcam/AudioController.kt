package com.pocketcam

import android.annotation.SuppressLint
import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioRecord
import android.media.MediaRecorder
import android.os.Process
import android.util.Log
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean

class AudioController(private val context: Context) {

    companion object {
        private const val TAG = "PocketCamAudio"
        private const val SAMPLE_RATE = 48_000
        private const val FRAME_BYTES_10MS = 480 * 2 // 480 samples * 16-bit mono
    }

    private val audioManager = context.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    private val running = AtomicBoolean(false)

    private var audioRecord: AudioRecord? = null
    private var captureThread: Thread? = null
    private var micSource = 0 // 0=Auto, 1=BottomMainMic, 2=TopSecondaryMic

    // Single pre-allocated direct ByteBuffer reused for every 10 ms PCM capture read.
    private val directPcmBuf: ByteBuffer = ByteBuffer.allocateDirect(FRAME_BYTES_10MS)

    @SuppressLint("MissingPermission")
    fun start() {
        if (!running.compareAndSet(false, true)) return

        val minBytes = AudioRecord.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT
        ).coerceAtLeast(FRAME_BYTES_10MS)

        val bufBytes = maxOf(minBytes, FRAME_BYTES_10MS * 4)
        val source = selectAudioSource()

        val record = try {
            AudioRecord.Builder()
                .setAudioSource(source)
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                        .build()
                )
                .setBufferSizeInBytes(bufBytes)
                .build()
        } catch (err: Exception) {
            Log.e(TAG, "AudioRecord build failed: ${err.message}")
            running.set(false)
            return
        }

        if (record.state != AudioRecord.STATE_INITIALIZED) {
            Log.e(TAG, "AudioRecord uninitialized")
            record.release()
            running.set(false)
            return
        }

        applyPreferredDevice(record, micSource)
        audioRecord = record
        NativeBridge.nativeResetAudioEncoder()

        val thread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            try {
                record.startRecording()
            } catch (err: Exception) {
                Log.e(TAG, "startRecording failed: ${err.message}")
                running.set(false)
                return@Thread
            }

            while (running.get()) {
                directPcmBuf.clear()
                val read = record.read(directPcmBuf, FRAME_BYTES_10MS, AudioRecord.READ_BLOCKING)
                if (read > 0) {
                    val tsUs = System.nanoTime() / 1000L
                    NativeBridge.nativePushAudioPcm(directPcmBuf, read, tsUs)
                } else if (read < 0) {
                    Log.w(TAG, "AudioRecord.read error=$read")
                    break
                }
            }

            try {
                if (record.recordingState == AudioRecord.RECORDSTATE_RECORDING) {
                    record.stop()
                }
            } catch (_: Exception) {
            }
        }, "PocketCamAudio")

        captureThread = thread
        thread.start()
    }

    fun stop() {
        if (!running.compareAndSet(true, false)) return
        try {
            captureThread?.join(500)
        } catch (_: InterruptedException) {
        }
        captureThread = null

        try {
            audioRecord?.release()
        } catch (_: Exception) {
        }
        audioRecord = null
    }

    fun setMicSource(source: Int) {
        micSource = source.coerceIn(0, 2)
        val record = audioRecord ?: return
        applyPreferredDevice(record, micSource)
    }

    private fun selectAudioSource(): Int {
        val supportsUnprocessed =
            audioManager.getProperty(AudioManager.PROPERTY_SUPPORT_AUDIO_SOURCE_UNPROCESSED) == "true"
        return if (supportsUnprocessed) {
            MediaRecorder.AudioSource.UNPROCESSED
        } else {
            MediaRecorder.AudioSource.CAMCORDER
        }
    }

    private fun applyPreferredDevice(record: AudioRecord, source: Int) {
        val mics = audioManager.getDevices(AudioManager.GET_DEVICES_INPUTS)
            .filter { it.type == AudioDeviceInfo.TYPE_BUILTIN_MIC }
        val chosen: AudioDeviceInfo? = when (source) {
            1 -> mics.firstOrNull { it.address.contains("bottom", ignoreCase = true) }
                ?: mics.firstOrNull()
            2 -> mics.firstOrNull {
                it.address.contains("top", ignoreCase = true) ||
                    it.address.contains("back", ignoreCase = true)
            } ?: mics.getOrNull(1) ?: mics.firstOrNull()
            else -> null
        }
        record.preferredDevice = chosen
    }
}

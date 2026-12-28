package com.rutger.fastify.playback

import android.content.Context
import android.os.Handler
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.Timeline
import androidx.media3.common.audio.AudioProcessor.AudioFormat
import androidx.media3.common.audio.BaseAudioProcessor
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.DefaultRenderersFactory
import androidx.media3.exoplayer.Renderer
import androidx.media3.exoplayer.audio.AudioRendererEventListener
import androidx.media3.exoplayer.audio.AudioSink
import androidx.media3.exoplayer.audio.DefaultAudioSink
import androidx.media3.exoplayer.audio.MediaCodecAudioRenderer
import androidx.media3.exoplayer.mediacodec.MediaCodecAdapter
import androidx.media3.exoplayer.mediacodec.MediaCodecSelector
import androidx.media3.exoplayer.source.MediaSource
import com.rutger.fastify.core.CoreException
import com.rutger.fastify.core.NormalisationData
import com.rutger.fastify.core.TrackStream
import com.rutger.fastify.core.isAlbumContext
import com.rutger.fastify.core.normalisationGain
import com.rutger.fastify.data.NormalisationSettings
import com.rutger.fastify.diag.AppLog
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.Locale
import kotlin.math.roundToInt

/**
 * Volume normalisation: gain data from each track's Spotify header (read when its stream opens,
 * cached files included) -> factor (core: track/album gain + level, clamped to the peak) ->
 * [GainProcessor] on the PCM. ExoPlayer's volume tops out at 1.0, so boosts need the processor.
 */
class Normalisation(val settings: NormalisationSettings) {
    private sealed interface Entry {
        data class Found(val data: NormalisationData) : Entry
        data class Missing(val reason: String) : Entry
    }

    private val entries = object : LinkedHashMap<String, Entry>(16, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<String, Entry>) = size > MAX_ENTRIES
    }

    /** Loader thread, right after [stream] opened (blocks until its first bytes are there). */
    fun record(trackId: String, stream: TrackStream) {
        val entry = try {
            stream.normalisation()?.let { Entry.Found(it) } ?: Entry.Missing("header values not finite")
        } catch (e: CoreException) {
            Entry.Missing("${e.javaClass.simpleName}: ${e.message}")
        }
        if (entry is Entry.Found) AppLog.d(TAG, "$trackId: header ${entry.data}")
        synchronized(entries) { entries[trackId] = entry }
    }

    /** Playback thread: [item]'s audio starts, or the setting/context changed while it plays. */
    fun factorFor(item: MediaItem?, contextUri: String?, value: NormalisationSettings.Value): Float {
        if (!value.enabled) {
            AppLog.d(TAG, "${item?.mediaId}: normalisation off, factor 1")
            return 1f
        }
        if (item == null) {
            AppLog.w(TAG, "audio stream without a media item in the timeline: factor 1", repeated = true)
            return 1f
        }
        val id = item.mediaId
        val entry = synchronized(entries) { entries[id] }
        val data = when (entry) {
            is Entry.Found -> entry.data
            is Entry.Missing -> {
                AppLog.w(TAG, "$id: no normalisation data (${entry.reason}): factor 1", repeated = true)
                return 1f
            }
            null -> {
                AppLog.w(TAG, "$id: no normalisation data (stream not opened through the pool): factor 1", repeated = true)
                return 1f
            }
        }
        // Autoplay and hand-queued items aren't part of the album being played.
        val album = !item.isAutoplay && !item.isQueued && isAlbumContext(contextUri, item.toTrack().albumId)
        val g = normalisationGain(data, album, value.level)
        AppLog.i(
            TAG,
            "$id: ${if (album) "album" else "track"} gain ${"%+.2f".format(Locale.ROOT, g.gainDb)} dB " +
                "(${value.level}), clamped ${if (g.clamped) "yes" else "no"}",
        )
        AppLog.d(TAG, "$id: factor ${g.factor}, context $contextUri, data $data")
        return g.factor
    }

    private companion object {
        const val TAG = "Normalise"
        const val MAX_ENTRIES = 64
    }
}

/** Multiplies PCM by [factor]. Always active for 16-bit/float PCM so a new factor needs no reconfigure. */
@UnstableApi
class GainProcessor : BaseAudioProcessor() {
    @Volatile var factor = 1f

    override fun onConfigure(inputAudioFormat: AudioFormat): AudioFormat {
        if (inputAudioFormat.encoding != C.ENCODING_PCM_16BIT && inputAudioFormat.encoding != C.ENCODING_PCM_FLOAT) {
            AppLog.w("Normalise", "unsupported PCM encoding ${inputAudioFormat.encoding} ($inputAudioFormat): normalisation inactive")
            return AudioFormat.NOT_SET
        }
        return inputAudioFormat
    }

    override fun queueInput(inputBuffer: ByteBuffer) {
        val size = inputBuffer.remaining()
        if (size == 0) return
        val out = replaceOutputBuffer(size)
        val g = factor
        if (g == 1f) {
            out.put(inputBuffer)
        } else {
            val src = inputBuffer.duplicate().order(ByteOrder.nativeOrder())
            if (inputAudioFormat.encoding == C.ENCODING_PCM_16BIT) {
                while (src.remaining() >= 2) {
                    out.putShort((src.getShort() * g).roundToInt().coerceIn(Short.MIN_VALUE.toInt(), Short.MAX_VALUE.toInt()).toShort())
                }
            } else {
                while (src.remaining() >= 4) out.putFloat(src.getFloat() * g)
            }
            inputBuffer.position(inputBuffer.limit())
        }
        out.flip()
    }
}

/**
 * [MediaCodecAudioRenderer] that sets [gain] per media item at the exact point its PCM starts:
 * streams are keyed by their renderer offset; [getOutputStreamOffsetUs] switches once the
 * previous item's last buffer went to the sink. Also re-applies on setting/context changes.
 */
@UnstableApi
private class NormalisingAudioRenderer(
    context: Context,
    codecAdapterFactory: MediaCodecAdapter.Factory,
    selector: MediaCodecSelector,
    decoderFallback: Boolean,
    handler: Handler?,
    listener: AudioRendererEventListener?,
    sink: AudioSink,
    private val gain: GainProcessor,
    private val normalisation: Normalisation,
    private val contextUri: () -> String?,
) : MediaCodecAudioRenderer(context, codecAdapterFactory, selector, decoderFallback, handler, listener, sink) {
    private val items = object : LinkedHashMap<Long, MediaItem?>() {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<Long, MediaItem?>) = size > 8
    }
    private var appliedOffset = C.TIME_UNSET
    private var appliedSettings: NormalisationSettings.Value? = null
    private var appliedContext: String? = null
    private val period = Timeline.Period()
    private val window = Timeline.Window()

    override fun onStreamChanged(formats: Array<out Format>, startPositionUs: Long, offsetUs: Long, mediaPeriodId: MediaSource.MediaPeriodId) {
        // Before super: it may switch the output stream right away (first stream).
        items[offsetUs] = itemOf(mediaPeriodId)
        super.onStreamChanged(formats, startPositionUs, offsetUs, mediaPeriodId)
    }

    override fun onProcessedStreamChange() {
        super.onProcessedStreamChange()
        applyIfChanged()
    }

    override fun onProcessedOutputBuffer(presentationTimeUs: Long) {
        super.onProcessedOutputBuffer(presentationTimeUs)
        applyIfChanged()
    }

    override fun onPositionReset(positionUs: Long, joining: Boolean, sampleStreamReplaced: Boolean) {
        super.onPositionReset(positionUs, joining, sampleStreamReplaced)
        applyIfChanged()
    }

    private fun applyIfChanged() {
        val offset = outputStreamOffsetUs
        if (offset == C.TIME_UNSET) return
        val settings = normalisation.settings.value.value
        val context = contextUri()
        if (offset == appliedOffset && settings == appliedSettings && context == appliedContext) return
        appliedOffset = offset
        appliedSettings = settings
        appliedContext = context
        gain.factor = normalisation.factorFor(items[offset], context, settings)
    }

    private fun itemOf(id: MediaSource.MediaPeriodId): MediaItem? {
        val timeline = timeline
        val index = timeline.getIndexOfPeriod(id.periodUid)
        if (index == C.INDEX_UNSET) return null
        return timeline.getWindow(timeline.getPeriod(index, period).windowIndex, window).mediaItem
    }
}

/** ExoPlayer renderers with [NormalisingAudioRenderer] + [GainProcessor] in the audio sink. */
@UnstableApi
class NormalisingRenderersFactory(
    context: Context,
    private val normalisation: Normalisation,
    private val contextUri: () -> String?,
) : DefaultRenderersFactory(context) {
    private val gain = GainProcessor()

    override fun buildAudioSink(context: Context, enableFloatOutput: Boolean, enableAudioOutputPlaybackParams: Boolean): AudioSink? =
        DefaultAudioSink.Builder(context)
            .setEnableFloatOutput(enableFloatOutput)
            .setEnableAudioOutputPlaybackParameters(enableAudioOutputPlaybackParams)
            .setAudioProcessors(arrayOf(gain))
            .build()

    override fun buildAudioRenderers(
        context: Context,
        extensionRendererMode: Int,
        mediaCodecSelector: MediaCodecSelector,
        enableDecoderFallback: Boolean,
        audioSink: AudioSink,
        eventHandler: Handler,
        eventListener: AudioRendererEventListener,
        out: ArrayList<Renderer>,
    ) {
        // No extension decoders in this app: the MediaCodec renderer is the only audio renderer.
        out.add(
            NormalisingAudioRenderer(
                context, codecAdapterFactory, mediaCodecSelector, enableDecoderFallback,
                eventHandler, eventListener, audioSink, gain, normalisation, contextUri,
            ),
        )
    }
}

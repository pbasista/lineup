package org.lineup.tv;

import android.content.Context;
import android.media.MediaCrypto;
import android.media.MediaFormat;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Log;
import androidx.media3.common.C;
import androidx.media3.common.ColorInfo;
import androidx.media3.common.Format;
import androidx.media3.common.MimeTypes;
import androidx.media3.common.Timeline;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.exoplayer.DecoderReuseEvaluation;
import androidx.media3.exoplayer.DefaultRenderersFactory;
import androidx.media3.exoplayer.ExoPlaybackException;
import androidx.media3.exoplayer.FormatHolder;
import androidx.media3.exoplayer.Renderer;
import androidx.media3.exoplayer.audio.AudioRendererEventListener;
import androidx.media3.exoplayer.audio.AudioSink;
import androidx.media3.exoplayer.audio.MediaCodecAudioRenderer;
import androidx.media3.exoplayer.mediacodec.MediaCodecAdapter;
import androidx.media3.exoplayer.mediacodec.MediaCodecInfo;
import androidx.media3.exoplayer.mediacodec.MediaCodecSelector;
import androidx.media3.exoplayer.source.MediaSource.MediaPeriodId;
import androidx.media3.exoplayer.text.TextOutput;
import androidx.media3.exoplayer.text.TextRenderer;
import androidx.media3.exoplayer.video.MediaCodecVideoRenderer;
import androidx.media3.exoplayer.video.VideoRendererEventListener;
import java.nio.ByteBuffer;
import java.util.ArrayList;

@UnstableApi
final class PlaybackRenderers extends DefaultRenderersFactory {
    private static final String TAG = "LineUpPlayback";
    private final PlaybackAudio audio;
    private final boolean legacyTv;
    private final Handler main;
    private final Runnable onTunnelRestart;
    private final TunnelFrameListener onTunnelFrame;
    // Playback looper, set by PlayerMessage.
    private boolean correctWhitePoint;
    private long frameEpoch;
    private volatile TunnelRestart tunnelRestart;

    PlaybackRenderers(Context context, PlaybackAudio audio, boolean legacyTv,
                      Handler main, Runnable onTunnelRestart, TunnelFrameListener onTunnelFrame) {
        super(context);
        this.audio = audio;
        this.legacyTv = legacyTv;
        this.main = main;
        this.onTunnelRestart = onTunnelRestart;
        this.onTunnelFrame = onTunnelFrame;
        setEnableDecoderFallback(true);
    }

    void setCorrectWhitePoint(boolean enabled) { correctWhitePoint = enabled; }

    void expectTunnelFrame(long epoch) { frameEpoch = epoch; }

    TunnelRestart tunnelRestart() { return tunnelRestart; }

    interface TunnelFrameListener {
        void onFrame(long epoch, String slot, long renderTimeMs, long positionMs);
    }

    static final class TunnelRestart {
        final String slot;

        TunnelRestart(String slot) { this.slot = slot; }
    }

    @Override protected AudioSink buildAudioSink(Context context, boolean floatOutput,
                                                boolean audioTrackPlaybackParams) {
        return audio.build(context, floatOutput, audioTrackPlaybackParams, legacyTv);
    }

    @Override protected void buildAudioRenderers(Context context, int extensionRendererMode,
                                                MediaCodecSelector selector, boolean decoderFallback,
                                                AudioSink sink, Handler handler,
                                                AudioRendererEventListener listener, ArrayList<Renderer> out) {
        out.add(new MediaCodecAudioRenderer(context, getCodecAdapterFactory(), selector, decoderFallback,
                handler, listener, sink) {
            private long seamStartUs = Long.MIN_VALUE;

            @Override protected void onProcessedStreamChange() {
                super.onProcessedStreamChange();
                long startUs = getOutputStreamStartPositionUs();
                // A seamless nonzero join can feed audio preroll before the video sync point.
                // Media3's decode-only cutoff still belongs to the preceding stream.
                seamStartUs = legacyTv && getConfiguration().tunneling && startUs > getOutputStreamOffsetUs()
                        ? startUs : Long.MIN_VALUE;
            }

            @Override protected void onPositionReset(long positionUs, boolean joining) throws ExoPlaybackException {
                super.onPositionReset(positionUs, joining);
                // Media3 retains the original stream start on a same-period seek. Use only its
                // new reset cutoff; the old seam must not discard PCM after a rewind.
                seamStartUs = Long.MIN_VALUE;
            }

            @Override protected DecoderReuseEvaluation canReuseCodec(MediaCodecInfo codec, Format old, Format next) {
                if (legacyTv && getConfiguration().tunneling) {
                    audio.markSeam(getLastBufferInStreamPresentationTimeUs(), getPositionUs());
                }
                return super.canReuseCodec(codec, old, next);
            }

            @Override protected boolean processOutputBuffer(long positionUs, long elapsedUs, MediaCodecAdapter codec,
                    ByteBuffer buffer, int index, int flags, int samples, long presentationUs,
                    boolean decodeOnly, boolean last, Format format) throws ExoPlaybackException {
                return super.processOutputBuffer(positionUs, elapsedUs, codec, buffer, index, flags, samples,
                        presentationUs, decodeOnly || presentationUs < seamStartUs, last, format);
            }

            @Override protected void resetCodecStateForFlush() {
                if (getCodec() != null) Log.i(TAG, "audio-codec-flush name=" + getCodecInfo().name);
                super.resetCodecStateForFlush();
            }
        });
    }

    @Override protected void buildTextRenderers(Context context, TextOutput output, Looper looper,
                                               int extensionRendererMode, ArrayList<Renderer> out) {
        // Missing optional external WebVTT is scoped to the caption track, not A/V.
        TextRenderer text = new TextRenderer(output, looper);
        text.experimentalSetLegacyDecodingEnabled(true);
        out.add(text);
    }

    @Override protected void buildVideoRenderers(Context context, int extensionRendererMode,
                                                MediaCodecSelector selector, boolean decoderFallback,
                                                Handler handler, VideoRendererEventListener listener,
                                                long joiningTimeMs, ArrayList<Renderer> out) {
        MediaCodecAdapter.Factory stock = getCodecAdapterFactory();
        MediaCodecAdapter.Factory factory = legacyTv ? config -> {
            boolean tunnel = config.mediaFormat.containsKey(MediaFormat.KEY_AUDIO_SESSION_ID);
            boolean staged = tunnel && MimeTypes.VIDEO_VP9.equals(config.format.sampleMimeType)
                    && config.crypto == null && config.format.drmInitData == null;
            MediaCodecAdapter codec = stock.createAdapter(config);
            return staged ? new VideoInputAhead(codec) : codec;
        } : stock;
        out.add(new Video(new MediaCodecVideoRenderer.Builder(context)
                .setCodecAdapterFactory(factory)
                .setMediaCodecSelector(selector)
                .setAllowedJoiningTimeMs(joiningTimeMs)
                .setEnableDecoderFallback(decoderFallback)
                .setEventHandler(handler)
                .setEventListener(listener)
                .setMaxDroppedFramesToNotify(MAX_DROPPED_VIDEO_FRAME_COUNT_TO_NOTIFY)));
    }

    private static String sourceColor(ColorInfo color) {
        if (color == null) return "unset";
        // ColorInfo has no independent matrix field. Report the actual colorSpace, not a guess.
        return "{space=" + color.colorSpace + " range=" + color.colorRange
                + " transfer=" + color.colorTransfer + " bits=" + color.lumaBitdepth + "/" + color.chromaBitdepth
                + " hdrStatic=" + staticHdr(color.hdrStaticInfo == null ? null : ByteBuffer.wrap(color.hdrStaticInfo))
                + "}";
    }

    private static String codecColor(MediaFormat format) {
        if (format == null) return "unavailable";
        // Android exposes one color-standard key for primaries and matrix, not separate values.
        return "{standard=" + colorKey(format, MediaFormat.KEY_COLOR_STANDARD)
                + " range=" + colorKey(format, MediaFormat.KEY_COLOR_RANGE)
                + " transfer=" + colorKey(format, MediaFormat.KEY_COLOR_TRANSFER)
                + " hdrStatic=" + staticHdr(format.getByteBuffer(MediaFormat.KEY_HDR_STATIC_INFO)) + "}";
    }

    private static String colorKey(MediaFormat format, String key) {
        return format.containsKey(key) ? Integer.toString(format.getInteger(key)) : "unset";
    }

    private static String staticHdr(ByteBuffer data) {
        if (data == null) return "unset";
        int pos = data.position();
        // CTA-861.3 static metadata descriptor type 1, including its type byte (0).
        if (data.remaining() != 25 || data.get(pos) != 0) return "unknown(" + data.remaining() + " bytes)";
        return "{whiteX50000=" + unsignedShortLe(data, pos + 13)
                + " whiteY50000=" + unsignedShortLe(data, pos + 15)
                + " maxMasterNits=" + unsignedShortLe(data, pos + 17)
                + " minMasterNitsX10000=" + unsignedShortLe(data, pos + 19)
                + " maxCLL=" + unsignedShortLe(data, pos + 21)
                + " maxFALL=" + unsignedShortLe(data, pos + 23) + "}";
    }

    private static int unsignedShortLe(ByteBuffer data, int index) {
        return (data.get(index) & 0xFF) | ((data.get(index + 1) & 0xFF) << 8);
    }

    static boolean hasDuplicatedWhitePoint(Format format) {
        ColorInfo color = format == null ? null : format.colorInfo;
        byte[] hdr = color == null ? null : color.hdrStaticInfo;
        // CTA-861.3 descriptor type 1, D65 x (.3127) copied into both 16-bit fields.
        return hdr != null && hdr.length == 25 && hdr[0] == 0
                && hdr[13] == 0x13 && hdr[14] == 0x3D && hdr[15] == 0x13 && hdr[16] == 0x3D;
    }

    private static Format effectiveColor(Format format, boolean correct) {
        ColorInfo color = format.colorInfo;
        if (color == null || color.hdrStaticInfo == null) return format;
        // Some 8-bit SDR renditions inherit only the HDR master's light levels.
        // Alternating these with ordinary SDR would tear down the entire TV tunnel.
        if (color.colorSpace == C.COLOR_SPACE_BT709 && color.colorTransfer == C.COLOR_TRANSFER_SDR
                && color.lumaBitdepth == 8 && color.chromaBitdepth == 8
                && lightLevelsOnly(color.hdrStaticInfo)) {
            return format.buildUpon().setColorInfo(color.buildUpon().setHdrStaticInfo(null).build()).build();
        }
        if (!correct || !hasDuplicatedWhitePoint(format)) return format;
        byte[] hdr = format.colorInfo.hdrStaticInfo.clone();
        hdr[15] = 0x42; // y = .3290 × 50000 = 16450, little endian.
        hdr[16] = 0x40;
        return format.buildUpon().setColorInfo(format.colorInfo.buildUpon().setHdrStaticInfo(hdr).build()).build();
    }

    private static boolean lightLevelsOnly(byte[] descriptor) {
        // CTA-861.3 type 1, no mastering display coordinates or luminance.
        if (descriptor.length != 25) return false;
        for (int i = 0; i < 21; i++) if (descriptor[i] != 0) return false;
        return true;
    }

    private final class Video extends MediaCodecVideoRenderer {
        private static final long MAX_PREROLL_MS = 120;
        private static final long TAIL_US = 1_200_000;
        private final Timeline.Period period = new Timeline.Period();
        private final Timeline.Window window = new Timeline.Window();
        private boolean preroll, evaluatingTunnelFormat, waitingForTunnelRestart, codecCorrectWhitePoint;
        private long readySinceMs, streamOffsetUs, streamEndUs = C.TIME_UNSET, codecFrameEpoch;
        private long codecFrameOffsetUs;
        private MediaPeriodId streamPeriod;
        private String streamSlot = "-", codecFrameSlot;

        Video(Builder builder) { super(builder); }

        @Override protected DecoderReuseEvaluation onInputFormatChanged(FormatHolder holder)
                throws ExoPlaybackException {
            // Media3 may replace the codec synchronously or after draining its old output. Gate
            // both paths; changing the decoder while the old AudioTrack owns HW AV sync can
            // permanently stall video on legacy TVs, even though the audio clock keeps moving.
            evaluatingTunnelFormat = legacyTv && getConfiguration().tunneling && getCodec() != null;
            DecoderReuseEvaluation reuse;
            try {
                reuse = super.onInputFormatChanged(holder);
                if (evaluatingTunnelFormat && reuse != null
                        && reuse.result == DecoderReuseEvaluation.REUSE_RESULT_NO) requestTunnelRestart();
            } finally {
                evaluatingTunnelFormat = false;
            }
            Format format = holder.format;
            Log.i(TAG, "video-color-input slot=" + streamSlot + " id=" + format.id + " mime=" + format.sampleMimeType
                    + " tunnel=" + getConfiguration().tunneling + " source=" + sourceColor(format.colorInfo)
                    + " reuse=" + (reuse == null ? "-" : reuse.result)
                    + " discardReasons=" + (reuse == null ? 0 : reuse.discardReasons));
            return reuse;
        }

        private void requestTunnelRestart() {
            if (waitingForTunnelRestart) return;
            waitingForTunnelRestart = true;
            tunnelRestart = new TunnelRestart(streamSlot);
            main.post(onTunnelRestart);
        }

        @Override protected boolean shouldInitCodec(MediaCodecInfo codec) {
            // Called from within onInputFormatChanged only if the previous codec was discarded
            // immediately. For deferred replacement the actual reuse result has already gated us.
            if (evaluatingTunnelFormat) requestTunnelRestart();
            return !waitingForTunnelRestart
                    && (!legacyTv || !getConfiguration().tunneling || !audio.tunnelTrackReleasing())
                    && super.shouldInitCodec(codec);
        }

        @Override protected MediaCodecAdapter.Configuration getMediaCodecConfiguration(
                MediaCodecInfo codec, Format format, MediaCrypto crypto, float operatingRate) {
            codecCorrectWhitePoint = correctWhitePoint;
            Format effective = effectiveColor(format, codecCorrectWhitePoint);
            MediaCodecAdapter.Configuration config =
                    super.getMediaCodecConfiguration(codec, effective, crypto, operatingRate);
            codecFrameEpoch = getConfiguration().tunneling ? frameEpoch : 0;
            codecFrameSlot = streamSlot;
            codecFrameOffsetUs = streamOffsetUs;
            Log.i(TAG, "video-color-configure slot=" + streamSlot + " id=" + format.id + " codec=" + codec.name
                    + " tunnel=" + getConfiguration().tunneling + " source=" + sourceColor(format.colorInfo)
                    + " mediaFormat=" + codecColor(config.mediaFormat));
            return config;
        }

        @Override protected DecoderReuseEvaluation canReuseCodec(MediaCodecInfo codec, Format old, Format next) {
            Format effectiveOld = effectiveColor(old, codecCorrectWhitePoint);
            Format effectiveNext = effectiveColor(next, correctWhitePoint);
            DecoderReuseEvaluation reuse = super.canReuseCodec(codec, effectiveOld, effectiveNext);
            ColorInfo before = old.colorInfo, after = next.colorInfo;
            if (!getConfiguration().tunneling && reuse.result != DecoderReuseEvaluation.REUSE_RESULT_NO
                    && before != null && after != null
                    && before.colorSpace != Format.NO_VALUE && after.colorSpace != Format.NO_VALUE
                    && before.colorSpace != after.colorSpace) {
                // Media3 treats both BT.601 and BT.709 as default SDR for reuse. An adaptive switch
                // doesn't resend KEY_COLOR_STANDARD; configure again for a known change.
                return new DecoderReuseEvaluation(codec.name, old, next, DecoderReuseEvaluation.REUSE_RESULT_NO,
                        DecoderReuseEvaluation.DISCARD_REASON_VIDEO_COLOR_INFO_CHANGED);
            }
            // Codec reuse compares the metadata we actually configure, not the untouched source.
            // Report the original formats to AnalyticsListener and keep TrackGroup data immutable.
            return effectiveOld == old && effectiveNext == next ? reuse
                    : new DecoderReuseEvaluation(codec.name, old, next, reuse.result, reuse.discardReasons);
        }

        @Override protected void onProcessedTunneledBuffer(long presentationTimeUs) throws ExoPlaybackException {
            super.onProcessedTunneledBuffer(presentationTimeUs);
            // Recovery may still be awaiting a frame when a seek changes the target.
            if (codecFrameEpoch == 0 || codecFrameEpoch != frameEpoch
                    || presentationTimeUs < getLastResetPositionUs()) return;
            long epoch = codecFrameEpoch, now = SystemClock.elapsedRealtime();
            long positionMs = (presentationTimeUs - codecFrameOffsetUs) / 1_000;
            String slot = codecFrameSlot;
            codecFrameEpoch = frameEpoch = 0;
            main.post(() -> onTunnelFrame.onFrame(epoch, slot, now, positionMs));
        }

        @Override protected void onOutputFormatChanged(Format format, MediaFormat mediaFormat) {
            super.onOutputFormatChanged(format, mediaFormat);
            // With tunneling Media3 may have only the format associated with the rendered sample.
            Log.i(TAG, "video-color-output offsetUs=" + getOutputStreamOffsetUs() + " id=" + format.id
                    + " tunnel=" + getConfiguration().tunneling + " mediaFormat=" + codecColor(mediaFormat));
        }

        @Override protected void onEnabled(boolean joining, boolean mayRenderStartOfStream)
                throws ExoPlaybackException {
            super.onEnabled(joining, mayRenderStartOfStream);
            preroll = getConfiguration().tunneling;
            readySinceMs = C.TIME_UNSET;
        }

        @Override protected void onStreamChanged(Format[] formats, long startUs, long offsetUs, MediaPeriodId id)
                throws ExoPlaybackException {
            MediaCodecAdapter codec = getCodec();
            if (codec instanceof VideoInputAhead) ((VideoInputAhead) codec).logHandoff(streamSlot);
            super.onStreamChanged(formats, startUs, offsetUs, id);
            streamPeriod = id;
            streamOffsetUs = offsetUs;
            updateStreamEnd(getTimeline());
        }

        @Override protected void onTimelineChanged(Timeline timeline) {
            super.onTimelineChanged(timeline);
            updateStreamEnd(timeline);
        }

        private void updateStreamEnd(Timeline timeline) {
            streamEndUs = C.TIME_UNSET;
            if (streamPeriod == null) return;
            int index = timeline.getIndexOfPeriod(streamPeriod.periodUid);
            if (index < 0) return;
            timeline.getPeriod(index, period);
            timeline.getWindow(period.windowIndex, window);
            streamSlot = window.mediaItem.mediaId;
            if (!window.isDynamic && !window.isPlaceholder && !window.isLive() && period.durationUs >= 0) {
                streamEndUs = streamOffsetUs + period.durationUs;
            }
        }

        @Override public void render(long positionUs, long elapsedRealtimeUs) throws ExoPlaybackException {
            MediaCodecAdapter codec = getCodec();
            // Let the old codec drain; once it is gone, leave the successor's samples untouched.
            if (waitingForTunnelRestart && codec == null) return;
            if (codec instanceof VideoInputAhead) {
                boolean tail = getState() == STATE_STARTED && streamEndUs != C.TIME_UNSET
                        && positionUs >= streamEndUs - TAIL_US;
                ((VideoInputAhead) codec).setTail(tail);
            }
            super.render(positionUs, elapsedRealtimeUs);
        }

        @Override protected void onDisabled() {
            waitingForTunnelRestart = false;
            tunnelRestart = null;
            streamPeriod = null;
            streamEndUs = C.TIME_UNSET;
            streamSlot = "-";
            super.onDisabled();
        }

        @Override public boolean isReady() {
            // Allow the existing clock to reach the item boundary, not a rebuffer deadlock
            // while the application still sees the predecessor as the playing item.
            if (waitingForTunnelRestart) return true;
            if (!super.isReady()) return false;
            if (preroll && decoderCounters.queuedInputBufferCount == 0) {
                // Media3 can report ready while the codec is still acquiring its first input
                // buffer. Let it submit video before starting the audio clock, but never wait
                // for a rendered frame: some tunnel implementations need that clock to output.
                long now = SystemClock.elapsedRealtime();
                if (readySinceMs == C.TIME_UNSET) readySinceMs = now;
                if (now - readySinceMs < MAX_PREROLL_MS) return false;
                Log.i(TAG, "video-preroll-timeout ms=" + (now - readySinceMs));
            }
            preroll = false;
            return true;
        }

        @Override protected void resetCodecStateForFlush() {
            // In Media3 1.6.1 release also resets flush state, after clearing the adapter.
            if (getCodec() != null) Log.i(TAG, "video-codec-flush name=" + getCodecInfo().name);
            super.resetCodecStateForFlush();
        }
    }
}

package org.lineup.tv;

import android.content.Context;
import android.content.pm.PackageManager;
import android.media.AudioTrack;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Log;
import androidx.media3.common.AudioAttributes;
import androidx.media3.common.C;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.common.util.Util;
import androidx.media3.exoplayer.audio.AudioSink;
import androidx.media3.exoplayer.audio.DefaultAudioSink;
import androidx.media3.exoplayer.audio.DefaultAudioTrackBufferSizeProvider;
import androidx.media3.exoplayer.audio.ForwardingAudioSink;
import java.nio.ByteBuffer;

/** Keeps the Media3 sink and platform track, with a larger tunnel reserve on legacy TVs. */
@UnstableApi
final class PlaybackAudio implements DefaultAudioSink.AudioTrackProvider {
    private static final String TAG = "LineUpPlayback";
    private static final long SAMPLE_MS = 250;
    private static final int TUNNELED_PCM_BUFFER_US = 750_000;

    // Owned by ExoPlayer's playback looper. Only diagnostic snapshots cross to the app looper.
    private final Runnable monitor = this::monitorTrack;
    private Handler playback;
    private AudioTrack track;
    private boolean playing, tunneling, trackTunneled;
    private int serial, trackUnderruns, openTunnelTracks;
    private long seamMs = C.TIME_UNSET, lastAudioInputUs;
    private volatile long nativeUnderruns;
    private volatile int trackId;

    static boolean legacyTv(Context context) {
        return Build.VERSION.SDK_INT <= 28
                && context.getPackageManager().hasSystemFeature(PackageManager.FEATURE_LEANBACK);
    }

    AudioSink build(Context context, boolean floatOutput, boolean audioTrackPlaybackParams, boolean legacyTv) {
        DefaultAudioSink.Builder builder = new DefaultAudioSink.Builder(context)
                .setEnableFloatOutput(floatOutput)
                .setEnableAudioTrackPlaybackParams(audioTrackPlaybackParams)
                .setAudioTrackProvider(this);
        if (legacyTv) {
            DefaultAudioTrackBufferSizeProvider stock = new DefaultAudioTrackBufferSizeProvider.Builder().build();
            // Legacy direct output may consume PCM into the HAL before the media clock reaches
            // the seam. Budget ~144 kB at 48 kHz stereo/16-bit so earlier stream replacement can
            // queue the successor in time. Keep the stock ring outside tunneling.
            DefaultAudioTrackBufferSizeProvider tunnel = new DefaultAudioTrackBufferSizeProvider.Builder()
                    .setMinPcmBufferDurationUs(TUNNELED_PCM_BUFFER_US)
                    .setMaxPcmBufferDurationUs(TUNNELED_PCM_BUFFER_US).build();
            builder.setAudioTrackBufferSizeProvider((minimum, encoding, mode, frameSize, rate, bitrate, speed) ->
                    (tunneling ? tunnel : stock).getBufferSizeInBytes(
                            minimum, encoding, mode, frameSize, rate, bitrate, speed));
        }
        return new ForwardingAudioSink(builder.build()) {
            @Override public void setListener(Listener listener) {
                super.setListener(legacyTv ? new TunnelTrackListener(listener) : listener);
            }

            @Override public boolean handleBuffer(ByteBuffer buffer, long presentationUs, int sampleCount)
                    throws InitializationException, WriteException {
                if (legacyTv && tunneling && tunnelTrackReleasing()) return false;
                if (!seamPending() || presentationUs <= lastAudioInputUs) {
                    return super.handleBuffer(buffer, presentationUs, sampleCount);
                }
                int position = buffer.position();
                boolean consumed = super.handleBuffer(buffer, presentationUs, sampleCount);
                // Tunnel processors emit immediately; only count consumed PCM, not dequeue attempts.
                if (seamPending() && buffer.position() != position) {
                    Log.i(TAG, "audio-seam-feed track=" + trackId + " elapsedMs="
                            + (SystemClock.elapsedRealtime() - seamMs)
                            + " packetDeltaUs=" + (presentationUs - lastAudioInputUs));
                    seamMs = C.TIME_UNSET;
                }
                return consumed;
            }

            @Override public void play() {
                super.play();
                playing = true;
                if (track != null) scheduleMonitor();
            }

            @Override public void pause() {
                super.pause();
                playing = false;
                if (track != null) {
                    playback.removeCallbacks(monitor);
                    sampleTrack();
                }
            }

            @Override public void flush() {
                retire("flush");
                super.flush();
            }

            @Override public void reset() {
                retire("reset");
                playing = false;
                super.reset();
            }

            @Override public void release() {
                retire("release");
                super.release();
            }

            @Override public void enableTunnelingV21() {
                if (!tunneling) retire("enable-tunnel");
                super.enableTunnelingV21();
                tunneling = true;
            }

            @Override public void disableTunneling() {
                if (tunneling) retire("disable-tunnel");
                super.disableTunneling();
                tunneling = false;
            }
        };
    }

    // DefaultAudioSink releases flushed tracks asynchronously and acknowledges on our looper.
    // Wait for that acknowledgement rather than reading AudioTrack state across native threads.
    private final class TunnelTrackListener implements AudioSink.Listener {
        private final AudioSink.Listener downstream;

        TunnelTrackListener(AudioSink.Listener downstream) { this.downstream = downstream; }

        @Override public void onAudioTrackInitialized(AudioSink.AudioTrackConfig config) {
            if (config.tunneling) openTunnelTracks++;
            downstream.onAudioTrackInitialized(config);
        }

        @Override public void onAudioTrackReleased(AudioSink.AudioTrackConfig config) {
            if (config.tunneling) openTunnelTracks--;
            downstream.onAudioTrackReleased(config);
        }

        @Override public void onPositionDiscontinuity() { downstream.onPositionDiscontinuity(); }
        @Override public void onPositionAdvancing(long time) { downstream.onPositionAdvancing(time); }
        @Override public void onUnderrun(int bytes, long duration, long elapsed) {
            downstream.onUnderrun(bytes, duration, elapsed);
        }
        @Override public void onSkipSilenceEnabledChanged(boolean enabled) {
            downstream.onSkipSilenceEnabledChanged(enabled);
        }
        @Override public void onOffloadBufferEmptying() { downstream.onOffloadBufferEmptying(); }
        @Override public void onOffloadBufferFull() { downstream.onOffloadBufferFull(); }
        @Override public void onAudioSinkError(Exception error) { downstream.onAudioSinkError(error); }
        @Override public void onAudioCapabilitiesChanged() { downstream.onAudioCapabilitiesChanged(); }
        @Override public void onSilenceSkipped() { downstream.onSilenceSkipped(); }
    }

    @Override public AudioTrack getAudioTrack(AudioSink.AudioTrackConfig config, AudioAttributes attrs, int session) {
        retire("replace");
        AudioTrack opened = DefaultAudioSink.AudioTrackProvider.DEFAULT.getAudioTrack(config, attrs, session);
        if (opened.getState() == AudioTrack.STATE_INITIALIZED) {
            if (playback == null) playback = new Handler(Looper.myLooper());
            track = opened;
            trackTunneled = config.tunneling;
            trackId = ++serial;
            trackUnderruns = 0;
            int frames = opened.getBufferSizeInFrames();
            long durationMs = Util.isEncodingLinearPcm(config.encoding) ? 1_000L * frames / config.sampleRate : -1;
            Log.i(TAG, "audio-track-open track=" + trackId + " session=" + opened.getAudioSessionId()
                    + " tunnel=" + config.tunneling + " bufferFrames=" + frames
                    + " bufferMs=" + durationMs + " bufferBytes=" + config.bufferSize);
            if (playing) scheduleMonitor();
        }
        return opened;
    }

    private boolean seamPending() { return seamMs != C.TIME_UNSET; }

    void markSeam(long lastInputUs, long positionUs) {
        if (track == null || !tunneling || lastInputUs == C.TIME_UNSET) return;
        lastAudioInputUs = lastInputUs;
        seamMs = SystemClock.elapsedRealtime();
        Log.i(TAG, "audio-seam-start track=" + trackId + " tailLeadUs=" + (lastInputUs - positionUs));
    }

    boolean tunnelTrackReleasing() {
        return openTunnelTracks > (track != null && trackTunneled ? 1 : 0);
    }

    long underruns() { return nativeUnderruns; }
    int trackId() { return trackId; }

    private void scheduleMonitor() {
        playback.removeCallbacks(monitor);
        playback.postDelayed(monitor, SAMPLE_MS);
    }

    private void monitorTrack() {
        if (track.getState() != AudioTrack.STATE_INITIALIZED) {
            // The sink can retire a track internally after an incompatible format or a stall.
            retire("sink-release");
            return;
        }
        sampleTrack();
        playback.postDelayed(monitor, SAMPLE_MS);
    }

    private void sampleTrack() {
        int count = track.getUnderrunCount();
        if (count > trackUnderruns) {
            nativeUnderruns += count - trackUnderruns;
            trackUnderruns = count;
            Log.w(TAG, "audio-track-underrun track=" + trackId + " trackUnderruns=" + count
                    + " nativeUnderruns=" + nativeUnderruns);
        }
    }

    private void retire(String reason) {
        seamMs = C.TIME_UNSET;
        if (track == null) return;
        playback.removeCallbacks(monitor);
        if (track.getState() == AudioTrack.STATE_INITIALIZED) sampleTrack();
        Log.i(TAG, "audio-track-retire track=" + trackId + " reason=" + reason
                + " trackUnderruns=" + trackUnderruns + " nativeUnderruns=" + nativeUnderruns);
        track = null;
        trackId = 0;
    }
}

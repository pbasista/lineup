package org.lineup.tv;

import android.content.Context;
import android.graphics.Rect;
import android.media.audiofx.LoudnessEnhancer;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;
import android.view.Gravity;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.widget.FrameLayout;

import androidx.media3.common.AudioAttributes;
import androidx.media3.common.C;
import androidx.media3.common.MediaItem;
import androidx.media3.common.PlaybackException;
import androidx.media3.common.Player;
import androidx.media3.common.VideoSize;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.exoplayer.ExoPlayer;
import androidx.media3.exoplayer.trackselection.DefaultTrackSelector;

/** A short-lived video plane. The queue's player remains reserved for the soundtrack. */
@UnstableApi
final class PhotoClip implements Player.Listener, SurfaceHolder.Callback {
    interface Listener { void clipEvent(PhotoClip clip, String event); }

    private final FrameLayout root;
    private final VideoPlane surface;
    private final ExoPlayer player;
    private final Listener listener;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final Runnable reportPosition = this::reportPosition;
    private final Runnable prepare = this::prepare;
    private boolean ready, started, prepared, released;
    private boolean boost;
    private LoudnessEnhancer enhancer;

    PhotoClip(Context context, FrameLayout root, PhotoView still, boolean muted, boolean correctWhitePoint, Listener listener) {
        this.root = root;
        this.listener = listener;
        surface = new VideoPlane(context);
        DefaultTrackSelector tracks = new DefaultTrackSelector(context);
        tracks.setParameters(tracks.buildUponParameters().clearViewportSizeConstraints()
                .setTrackTypeDisabled(C.TRACK_TYPE_AUDIO, muted)
                .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, true)
                .setTunnelingEnabled(!muted));
        boolean legacy = PlaybackAudio.legacyTv(context);
        PlaybackRenderers renderers = new PlaybackRenderers(context, new PlaybackAudio(), legacy, ui,
                this::restartTunnel, (epoch, slot, time, position) -> onRenderedFirstFrame());
        renderers.setCorrectWhitePoint(correctWhitePoint);
        renderers.expectTunnelFrame(1);
        player = new ExoPlayer.Builder(context, renderers)
                .setTrackSelector(tracks).setLoadControl(new PlaybackLoadControl(context))
                .setAudioAttributes(new AudioAttributes.Builder().setUsage(C.USAGE_MEDIA)
                        .setContentType(C.AUDIO_CONTENT_TYPE_MOVIE).build(), !muted)
                .setHandleAudioBecomingNoisy(!muted).build();
        player.setVideoSurfaceView(surface);
        player.addListener(this);
        surface.getHolder().addCallback(this);
        root.addView(surface, root.indexOfChild(still), new FrameLayout.LayoutParams(-1, -1, Gravity.CENTER));
    }

    void start(Uri uri, long position, boolean play, boolean fill, int volume) {
        configure(play, fill, volume);
        player.setMediaItem(new MediaItem.Builder().setMediaId("immich-clip").setUri(uri).build(), position);
        started = true;
        prepare();
    }

    private void restartTunnel() {
        if (released || !prepared) return;
        player.stop();
        player.prepare();
    }

    private void prepare() {
        SurfaceHolder holder = surface.getHolder();
        if (!released && started && !prepared && holder.getSurface().isValid() && !holder.getSurfaceFrame().isEmpty()) {
            prepared = true;
            player.prepare();
        }
    }

    @Override public void surfaceCreated(SurfaceHolder holder) {}

    @Override public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        if (!prepared && !released) ui.post(prepare);
    }

    @Override public void surfaceDestroyed(SurfaceHolder holder) {
        if (ready && !released) {
            ready = false;
            listener.clipEvent(this, "surface_lost");
        }
    }

    void configure(boolean play, boolean fill, int volume) {
        surface.setFill(fill);
        player.setVolume(volume / 100f);
        player.setPlayWhenReady(play);
    }

    boolean showing() { return ready && !released; }
    long position() { return player.getCurrentPosition(); }
    boolean playing() { return player.isPlaying(); }

    SurfaceView previewSurface() {
        if (!showing() || player.isTunnelingEnabled() || !surface.getHolder().getSurface().isValid()) return null;
        Rect frame = surface.getHolder().getSurfaceFrame();
        return small(surface.codedWidth, surface.codedHeight) && small(frame.width(), frame.height()) ? surface : null;
    }

    private static boolean small(int width, int height) {
        return width > 0 && height > 0 && Math.max(width, height) <= 1920 && Math.min(width, height) <= 1080;
    }

    void setBoost(boolean enabled) {
        if (boost == enabled) return;
        boost = enabled;
        onAudioSessionIdChanged(player.getAudioSessionId());
    }

    @Override public void onAudioSessionIdChanged(int session) {
        releaseBoost();
        if (released || !boost || session <= 0) return;
        try {
            // The effect is scoped to this clip, never to the concurrent music player.
            enhancer = new LoudnessEnhancer(session);
            enhancer.setTargetGain(600);
            enhancer.setEnabled(true);
        } catch (UnsupportedOperationException | IllegalStateException | IllegalArgumentException unavailable) {
            releaseBoost();
            android.util.Log.w("LineUpPlayback", "Audio output does not support loudness enhancement");
        }
    }

    private void releaseBoost() {
        if (enhancer != null) {
            enhancer.release();
            enhancer = null;
        }
    }

    @Override public void onVideoSizeChanged(VideoSize size) { surface.size(size); }

    @Override public void onRenderedFirstFrame() {
        if (!ready && !released && surface.getHolder().getSurface().isValid()) {
            ready = true;
            listener.clipEvent(this, "ready");
        }
    }

    @Override public void onIsPlayingChanged(boolean playing) {
        ui.removeCallbacks(reportPosition);
        if (released) return;
        if (playing) ui.postDelayed(reportPosition, 1000);
        else if (ready) listener.clipEvent(this, "position");
    }

    @Override public void onPlaybackStateChanged(int state) {
        if (!released && state == Player.STATE_ENDED) listener.clipEvent(this, "ended");
    }

    @Override public void onPlayerError(PlaybackException error) {
        // Never send the source exception upstream: it can contain the stream capability URL.
        if (!released) listener.clipEvent(this, "failed");
    }

    private void reportPosition() {
        if (released || !player.isPlaying()) return;
        listener.clipEvent(this, "position");
        if (!released) ui.postDelayed(reportPosition, 1000);
    }

    void release() {
        if (released) return;
        released = true;
        releaseBoost();
        ui.removeCallbacks(reportPosition);
        ui.removeCallbacks(prepare);
        surface.getHolder().removeCallback(this);
        player.removeListener(this);
        player.clearVideoSurfaceView(surface);
        player.release();
        root.removeView(surface);
    }

    private static final class VideoPlane extends SurfaceView {
        int codedWidth, codedHeight;
        private double aspect;
        private boolean fill;

        VideoPlane(Context context) {
            super(context);
            setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        }

        void setFill(boolean fill) {
            if (this.fill != fill) {
                this.fill = fill;
                requestLayout();
            }
        }

        void size(VideoSize size) {
            if (size.width <= 0 || size.height <= 0) return;
            if (codedWidth != size.width || codedHeight != size.height) {
                codedWidth = size.width;
                codedHeight = size.height;
                // The video plane can be 4K while the HWUI layer is 1080p on Android TV.
                getHolder().setFixedSize(codedWidth, codedHeight);
            }
            double ratio = size.width * (double) size.pixelWidthHeightRatio / size.height;
            if (ratio > 0 && Double.isFinite(ratio) && Math.abs(ratio - aspect) > 0.0001) {
                aspect = ratio;
                requestLayout();
            }
        }

        @Override protected void onMeasure(int widthSpec, int heightSpec) {
            int width = MeasureSpec.getSize(widthSpec), height = MeasureSpec.getSize(heightSpec);
            if (aspect > 0 && width > 0 && height > 0) {
                if ((width > height * aspect) != fill) width = Math.max(1, (int) Math.round(height * aspect));
                else height = Math.max(1, (int) Math.round(width / aspect));
            }
            setMeasuredDimension(width, height);
        }
    }
}

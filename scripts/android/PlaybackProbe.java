package org.lineup.probe;

import android.content.Context;
import android.content.ContextWrapper;
import android.content.Intent;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.net.Uri;
import android.os.Debug;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.os.SystemClock;
import android.text.SpannableStringBuilder;
import android.view.Display;
import android.view.Gravity;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.LinearLayout;
import android.widget.TextView;
import androidx.media3.common.C;
import androidx.media3.common.Format;
import androidx.media3.common.MediaItem;
import androidx.media3.common.MimeTypes;
import androidx.media3.common.PlaybackException;
import androidx.media3.common.Player;
import androidx.media3.common.Tracks;
import androidx.media3.common.VideoSize;
import androidx.media3.common.text.Cue;
import androidx.media3.common.text.CueGroup;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.datasource.FileDataSource;
import androidx.media3.exoplayer.DecoderCounters;
import androidx.media3.exoplayer.DecoderReuseEvaluation;
import androidx.media3.exoplayer.DefaultLoadControl;
import androidx.media3.exoplayer.DefaultRenderersFactory;
import androidx.media3.exoplayer.ExoPlayer;
import androidx.media3.exoplayer.Renderer;
import androidx.media3.exoplayer.analytics.AnalyticsListener;
import androidx.media3.exoplayer.mediacodec.MediaCodecSelector;
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory;
import androidx.media3.exoplayer.source.FilteringMediaSource;
import androidx.media3.exoplayer.source.LoadEventInfo;
import androidx.media3.exoplayer.source.MediaLoadData;
import androidx.media3.exoplayer.source.MediaSource;
import androidx.media3.exoplayer.source.MergingMediaSource;
import androidx.media3.exoplayer.trackselection.DefaultTrackSelector;
import androidx.media3.exoplayer.video.VideoRendererEventListener;
import com.google.common.collect.ImmutableSet;
import java.io.File;
import java.io.IOException;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Locale;

/**
 * Runs app-private progressive fixtures. Call start and release on the Activity's main thread.
 * The files extra is a comma-separated list of media[|audio[|vtt]] basenames.
 * In gapless mode one fixture repeats in the same player; decoder statistics cover all passes.
 */
@UnstableApi
public final class PlaybackProbe {
    private static final long UNSET = C.TIME_UNSET;
    private static final long STALL_MS = 15_000;
    private static final long WATCHDOG_POLL_MS = 500;
    private static final long SEEK_POLL_MS = 100;
    private static final int MATCH = FrameLayout.LayoutParams.MATCH_PARENT;
    private static final int WRAP = FrameLayout.LayoutParams.WRAP_CONTENT;

    private final ProbeActivity activity;
    private final FrameLayout root;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private final Runnable tick = this::tick;
    private FrameLayout panel;
    private SurfaceView surface;
    private TextView subtitles;
    private Progress progress;
    private Button pauseButton;
    private File directory;
    private DefaultMediaSourceFactory sources;
    private String[] files;
    private int loops, pass, index, redrawMs, bufferMiB;
    private boolean osd, seek, audioOnly, fixed, gapless, tunnel, unsnapped, started, closed;
    private int fixedWidth, fixedHeight;
    private VideoSize videoSize = VideoSize.UNKNOWN;
    private long runMs, runCpuMs, initialPss;
    private int completed, skipped, errors;
    private End previous;
    private Clip active;

    public PlaybackProbe(ProbeActivity activity, FrameLayout root) {
        this.activity = activity;
        this.root = root;
    }

    public void start() {
        if (started || closed) return;
        started = true;
        Intent intent = activity.getIntent();
        String list = intent.getStringExtra("files");
        files = list == null || list.trim().isEmpty() ? new String[0] : list.split(",", -1);
        loops = intent.getIntExtra("loops", 1);
        osd = intent.getBooleanExtra("osd", false);
        seek = intent.getBooleanExtra("seek", false);
        audioOnly = intent.getBooleanExtra("audio", false);
        fixed = intent.getBooleanExtra("fixed", false);
        gapless = intent.getBooleanExtra("gapless", false);
        tunnel = intent.getBooleanExtra("tunnel", false);
        unsnapped = intent.getBooleanExtra("unsnapped", false);
        redrawMs = intent.getIntExtra("redrawMs", 0);
        bufferMiB = intent.getIntExtra("bufferMiB", 0);
        initialPss = Debug.getPss();
        runMs = SystemClock.elapsedRealtime();
        runCpuMs = Process.getElapsedCpuTime();
        Display.Mode display = activity.getWindowManager().getDefaultDisplay().getMode();
        log("PLAYBACK_CONFIG cases=" + files.length + " loops=" + loops + " osd=" + osd
                + " seek=" + seek + " audio=" + audioOnly + " fixed=" + fixed
                + " mode=" + (gapless ? "repeat" : "serial") + " tunnelRequested=" + tunnel
                + " unsnapped=" + unsnapped + " redrawMs=" + redrawMs + " bufferMiB=" + bufferMiB
                + " displayMode=" + display.getPhysicalWidth() + "x" + display.getPhysicalHeight()
                + "@" + display.getRefreshRate() + " pacing=scheduled_surface_release"
                + " pssKiB=" + initialPss);
        if (files.length == 0 || loops < 1 || (gapless && files.length != 1)) {
            errors++;
            log("PLAYBACK_ERROR config: require files, loops >= 1, and one fixture in gapless mode");
            done();
            return;
        }
        try {
            directory = activity.getFilesDir().getCanonicalFile();
        } catch (IOException e) {
            errors++;
            log("PLAYBACK_ERROR " + problem(e));
            done();
            return;
        }
        sources = new DefaultMediaSourceFactory(new FileDataSource.Factory());
        installViews();
        handler.post(this::next);
    }

    public void release() {
        if (closed) return;
        closed = true;
        handler.removeCallbacksAndMessages(null);
        if (active != null && active.player != null) active.player.release();
        active = null;
        if (panel != null) root.removeView(panel);
        panel = null;
        surface = null;
        subtitles = null;
        progress = null;
        pauseButton = null;
        sources = null;
    }

    private void done() {
        release();
        log("PLAYBACK_TOTAL ok=" + completed + " errors=" + errors + " skipped=" + skipped
                + " wallMs=" + (SystemClock.elapsedRealtime() - runMs)
                + " cpuMs=" + (Process.getElapsedCpuTime() - runCpuMs)
                + " pssStartKiB=" + initialPss + " pssEndKiB=" + Debug.getPss());
        log("PLAYBACK_DONE");
        activity.finish();
    }

    private void installViews() {
        panel = new FrameLayout(activity);
        panel.setBackgroundColor(Color.BLACK);
        panel.setKeepScreenOn(true);
        if (!audioOnly) {
            surface = new SurfaceView(activity);
            panel.addView(surface, new FrameLayout.LayoutParams(MATCH, MATCH, Gravity.CENTER));
            panel.addOnLayoutChangeListener((view, left, top, right, bottom,
                    oldLeft, oldTop, oldRight, oldBottom) -> fitSurface());
            surface.getHolder().addCallback(new SurfaceHolder.Callback() {
                @Override public void surfaceCreated(SurfaceHolder holder) {}
                @Override public void surfaceDestroyed(SurfaceHolder holder) {}
                @Override public void surfaceChanged(SurfaceHolder holder, int format, int w, int h) {
                    if (closed) return;
                    log("PLAYBACK_SURFACE " + caseId() + " holder=" + w + "x" + h
                            + " view=" + surface.getWidth() + "x" + surface.getHeight()
                            + " ui=" + panel.getWidth() + "x" + panel.getHeight());
                }
            });
        }

        subtitles = new TextView(activity);
        subtitles.setTextColor(Color.WHITE);
        subtitles.setBackgroundColor(0xB0000000);
        subtitles.setTextSize(24);
        subtitles.setGravity(Gravity.CENTER);
        subtitles.setPadding(dp(8), dp(3), dp(8), dp(3));
        subtitles.setVisibility(View.GONE);
        FrameLayout.LayoutParams captions = new FrameLayout.LayoutParams(
                WRAP, WRAP, Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL);
        captions.bottomMargin = dp(osd ? 86 : 24);
        panel.addView(subtitles, captions);

        if (osd) {
            LinearLayout controls = new LinearLayout(activity);
            controls.setOrientation(LinearLayout.VERTICAL);
            controls.setPadding(dp(18), dp(4), dp(18), dp(4));
            controls.setBackgroundColor(0xC8000000);
            progress = new Progress();
            controls.addView(progress, new LinearLayout.LayoutParams(MATCH, dp(18)));
            LinearLayout buttons = new LinearLayout(activity);
            buttons.setGravity(Gravity.CENTER);
            addButton(buttons, "−5 s", () -> manualSeek(-5_000));
            pauseButton = addButton(buttons, "Pause", this::togglePause);
            addButton(buttons, "+5 s", () -> manualSeek(5_000));
            controls.addView(buttons, new LinearLayout.LayoutParams(MATCH, WRAP));
            panel.addView(controls, new FrameLayout.LayoutParams(MATCH, WRAP, Gravity.BOTTOM));
        }
        root.addView(panel, new FrameLayout.LayoutParams(MATCH, MATCH));
        if (osd) pauseButton.requestFocus();
    }

    private Button addButton(LinearLayout buttons, String title, Runnable action) {
        Button button = new Button(activity);
        button.setText(title);
        button.setOnClickListener(v -> action.run());
        buttons.addView(button);
        return button;
    }

    private int dp(int size) {
        return Math.round(size * activity.getResources().getDisplayMetrics().density);
    }

    private void fitSurface() {
        int width = panel.getWidth(), height = panel.getHeight();
        if (videoSize.width == 0 || videoSize.height == 0 || width == 0 || height == 0) return;
        float aspect = videoSize.width * videoSize.pixelWidthHeightRatio / videoSize.height;
        int w = Math.max(1, Math.min(width, Math.round(height * aspect)));
        int h = Math.max(1, Math.min(height, Math.round(width / aspect)));
        FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) surface.getLayoutParams();
        if (lp.width != w || lp.height != h) {
            lp.width = w;
            lp.height = h;
            surface.setLayoutParams(lp);
        }
    }

    // A/B test for TVs whose UI reports a different refresh rate than the video plane.
    // Let Media3 schedule by media timestamps without snapping to the UI's DisplayManager.
    private static final class TimestampRenderers extends DefaultRenderersFactory {
        TimestampRenderers(Context context) { super(context); }

        @Override protected void buildVideoRenderers(Context context, int mode,
                MediaCodecSelector selector, boolean fallback, Handler handler,
                VideoRendererEventListener listener, long joiningMs, ArrayList<Renderer> output) {
            Context video = new ContextWrapper(context.getApplicationContext()) {
                @Override public Context getApplicationContext() { return this; }
                @Override public Object getSystemService(String name) {
                    return DISPLAY_SERVICE.equals(name) ? null : super.getSystemService(name);
                }
            };
            super.buildVideoRenderers(video, mode, selector, fallback, handler, listener, joiningMs, output);
        }
    }

    private void next() {
        if (closed) return;
        if (pass == (gapless ? 1 : loops)) {
            done();
            return;
        }
        String entry = files[index].trim();
        String id = (pass + 1) + ":" + (index + 1);
        if (++index == files.length) {
            index = 0;
            pass++;
        }
        try {
            Clip clip = new Clip(id);
            MediaSource source = fixture(entry, clip);
            active = clip;
            log("PLAYBACK_BEGIN id=" + id + " files=" + entry);
            DefaultTrackSelector.Parameters.Builder parameters =
                    DefaultTrackSelector.Parameters.DEFAULT.buildUpon();
            parameters.setTunnelingEnabled(tunnel);
            parameters.setTrackTypeDisabled(C.TRACK_TYPE_VIDEO, audioOnly);
            if (fixed) parameters.clearViewportSizeConstraints();
            DefaultTrackSelector tracks = new DefaultTrackSelector(activity, parameters.build());
            ExoPlayer.Builder builder = new ExoPlayer.Builder(activity).setTrackSelector(tracks);
            if (unsnapped) builder.setRenderersFactory(new TimestampRenderers(activity));
            if (bufferMiB > 0) {
                // A seek can retain old allocations. Never block refilling just because
                // their size exceeds the byte target while the new timeline is empty.
                builder.setLoadControl(new DefaultLoadControl.Builder()
                        .setBufferDurationsMs(2_000, 8_000, 1_000, 2_000)
                        .setPrioritizeTimeOverSizeThresholds(true)
                        .setTargetBufferBytes(Math.multiplyExact(bufferMiB, 1024 * 1024)).build());
            }
            clip.player = builder.build();
            clip.player.addListener(clip);
            clip.player.addAnalyticsListener(clip);
            clip.player.setVolume(0f);
            if (surface != null) {
                clip.player.setVideoSurfaceView(surface);
                clip.player.setVideoFrameMetadataListener((ptsUs, releaseNs, format, mediaFormat) ->
                        clip.frames.frame(ptsUs, releaseNs));
            }
            clip.player.setMediaSource(source);
            if (gapless && loops > 1) clip.player.setRepeatMode(Player.REPEAT_MODE_ONE);
            clip.prepareMs = SystemClock.elapsedRealtime();
            clip.progressMs = clip.prepareMs;
            clip.player.prepare();
            clip.player.play();
            if (osd) {
                pauseButton.setText("Pause");
                progress.invalidate();
            }
            scheduleTick(clip);
        } catch (IOException | RuntimeException e) {
            log("PLAYBACK_ERROR id=" + id + " files=" + entry + " " + problem(e));
            if (active != null) {
                finish(active, "setup-error");
            } else {
                errors++;
                handler.post(this::next);
            }
        }
    }

    private File localFile(String name) throws IOException {
        if (name.isEmpty() || name.indexOf('/') >= 0 || name.indexOf('\\') >= 0) {
            throw new IOException("expected local basename: " + name);
        }
        File file = new File(directory, name).getCanonicalFile();
        if (!directory.equals(file.getParentFile()) || !file.isFile()) {
            throw new IOException("missing app-private fixture: " + name);
        }
        return file;
    }

    private MediaSource fixture(String entry, Clip clip) throws IOException {
        String[] parts = entry.split("\\|", -1);
        if (parts.length > 3) throw new IOException("expected media[|audio[|vtt]]");
        File media = localFile(parts[0].trim());
        File audio = parts.length > 1 && !parts[1].trim().isEmpty()
                ? localFile(parts[1].trim()) : null;
        File vtt = parts.length > 2 ? localFile(parts[2].trim()) : null;
        MediaItem.Builder primary = new MediaItem.Builder().setUri(Uri.fromFile(
                audioOnly && audio != null ? audio : media));
        if (vtt != null) {
            primary.setSubtitleConfigurations(Collections.singletonList(
                    new MediaItem.SubtitleConfiguration.Builder(Uri.fromFile(vtt))
                            .setMimeType(MimeTypes.TEXT_VTT)
                            .setSelectionFlags(C.SELECTION_FLAG_DEFAULT).build()));
        }
        MediaSource first = sources.createMediaSource(primary.build());
        if (audio == null || audioOnly) return first;
        clip.splitAudio = true;
        MediaSource second = sources.createMediaSource(MediaItem.fromUri(Uri.fromFile(audio)));
        return new MergingMediaSource(true, true,
                new FilteringMediaSource(first, ImmutableSet.of(C.TRACK_TYPE_VIDEO, C.TRACK_TYPE_TEXT)),
                new FilteringMediaSource(second, C.TRACK_TYPE_AUDIO));
    }

    private void scheduleTick(Clip clip) {
        if (!clip.finishing) {
            handler.postDelayed(tick,
                    seek && clip.seekAtMs == UNSET ? SEEK_POLL_MS : WATCHDOG_POLL_MS);
        }
    }

    private void tick() {
        Clip clip = active;
        if (clip == null || clip.finishing) return;
        ExoPlayer player = clip.player;
        long now = SystemClock.elapsedRealtime();
        long pos = player.getCurrentPosition(), duration = player.getDuration();
        // Some audio clocks keep advancing past the last frame while waiting for EOS.
        long progress = duration == UNSET ? pos : Math.min(pos, duration);
        if (progress != clip.positionMs || !player.getPlayWhenReady()) clip.progressMs = now;
        clip.positionMs = progress;
        if (now - clip.progressMs >= STALL_MS) {
            finish(clip, "stalled");
            return;
        }
        if (seek && clip.seekAtMs == UNSET && duration >= 1_000 && pos >= duration / 4
                && pos < duration / 2 && player.isPlaying() && player.isCurrentMediaItemSeekable()) {
            long target = duration / 2;
            clip.seekAtMs = now;
            clip.seekFromMs = pos;
            clip.seekToMs = target;
            clip.frames.seek(System.nanoTime(), target * 1_000);
            clip.requestSeek(target);
            log("PLAYBACK_SEEK id=" + clip.id + " fromMs=" + pos + " targetMs=" + target);
        }
        scheduleTick(clip);
    }

    private void manualSeek(long delta) {
        Clip clip = active;
        if (clip == null || clip.finishing || !clip.player.isCurrentMediaItemSeekable()) return;
        long duration = clip.player.getDuration();
        if (duration <= 0) return;
        clip.manual++;
        clip.frames.breakPacing();
        long target = clip.player.getCurrentPosition() + delta;
        // Seeking to duration - 1 can leave no frame to render and no EOS on tunneled TVs.
        if (target >= duration) {
            if (!gapless || clip.repeats >= loops) {
                finish(clip, "manual-skip");
                return;
            }
            clip.nextPass();
            target = 0;
        }
        clip.requestSeek(Math.max(0, target));
    }

    private void togglePause() {
        Clip clip = active;
        if (clip == null || clip.finishing) return;
        clip.manual++;
        clip.frames.breakPacing();
        boolean play = !clip.player.getPlayWhenReady();
        clip.player.setPlayWhenReady(play);
        pauseButton.setText(play ? "Pause" : "Play");
        progress.invalidate();
    }

    private final class Progress extends View {
        private final Paint paint = new Paint();

        Progress() { super(activity); }

        @Override protected void onDraw(Canvas canvas) {
            Clip clip = active;
            if (clip == null || clip.finishing) return;
            ExoPlayer player = clip.player;
            long duration = player.getDuration();
            float w = getWidth(), h = getHeight(), y = h * 0.4f, bottom = h * 0.65f;
            paint.setColor(Color.DKGRAY);
            canvas.drawRect(0, y, w, bottom, paint);
            float played = duration > 0 ? Math.min(w, w * player.getCurrentPosition() / duration) : 0;
            paint.setColor(0xFF42A5F5);
            canvas.drawRect(0, y, played, bottom, paint);
            paint.setColor(Color.WHITE);
            canvas.drawCircle(played, (y + bottom) / 2, h / 4, paint);
            if (player.isPlaying()) {
                if (redrawMs > 0) postInvalidateDelayed(redrawMs);
                else postInvalidateOnAnimation();
            }
        }
    }

    private void finish(Clip clip, String status) {
        if (closed || active != clip || clip.finishing) return;
        clip.finishing = true;
        long endNs = System.nanoTime();
        long endMs = SystemClock.elapsedRealtime();
        long cpuMs = Process.getElapsedCpuTime() - clip.startCpuMs;
        handler.removeCallbacks(tick);
        handler.post(() -> closeClip(clip, status, endMs, endNs, cpuMs));
    }

    private void closeClip(Clip clip, String status, long endMs, long endNs, long cpuMs) {
        ExoPlayer player = clip.player;
        long position = player == null ? UNSET : player.getCurrentPosition();
        long duration = player == null ? UNSET : player.getDuration();
        boolean textSelected = player != null && player.getCurrentTracks().isTypeSelected(C.TRACK_TYPE_TEXT);
        long pss = Debug.getPss();
        long javaBytes = Runtime.getRuntime().totalMemory() - Runtime.getRuntime().freeMemory();
        long nativeBytes = Debug.getNativeHeapAllocatedSize();
        long teardownStart = SystemClock.elapsedRealtime();
        if (player != null) {
            clip.remember(player.getVideoDecoderCounters());
            player.release();
            clip.player = null;
        }
        long teardownMs = SystemClock.elapsedRealtime() - teardownStart;
        // Renderer events queued by release belong to this clip, not to the next player.
        handler.post(() -> {
            clip.endBuffering(endMs);
            String result = status;
            if (result.equals("ended")) {
                if (gapless && clip.repeats != loops) result = "wrong-repeat-count";
                else if ((!audioOnly && clip.firstVideoMs == UNSET)
                        || ((audioOnly || clip.splitAudio) && clip.firstAudioMs == UNSET)) {
                    result = "no-output-observed";
                }
            }
            boolean ok = result.equals("ended");
            if (ok) completed++;
            else if (result.equals("manual-skip")) skipped++;
            else errors++;
            log("PLAYBACK_RESULT id=" + clip.id + " status=" + result + " passes=" + clip.repeats
                    + " buildMs=" + delta(clip.prepareMs, clip.startMs)
                    + " readyMs=" + delta(clip.readyMs, clip.prepareMs)
                    + " firstVideoMs=" + delta(clip.firstVideoMs, clip.prepareMs)
                    + " audioAdvanceEventMs=" + delta(clip.firstAudioMs, clip.prepareMs)
                    + " wallMs=" + (endMs - clip.startMs) + " posMs=" + value(position)
                    + " durationMs=" + value(duration) + " teardownMs=" + teardownMs
                    + " tunnelActive=" + clip.tunnelActive + " manual=" + clip.manual);
            log("PLAYBACK_HEALTH id=" + clip.id + " cpuMs=" + cpuMs + " pssKiB=" + pss
                    + " javaKiB=" + javaBytes / 1024 + " nativeHeapKiB=" + nativeBytes / 1024
                    + " rebuffer=" + clip.rebuffers + " rebufferMs=" + clip.rebufferMs
                    + " seekBufferMs=" + clip.seekBufferMs
                    + " underruns=" + clip.underruns + " maxAudioFeedGapMs=" + clip.maxAudioFeedGapMs
                    + " errors=" + clip.analyticsErrors + " textSelected=" + textSelected
                    + " nonemptyCues=" + clip.nonemptyCues
                    + " firstCueMs=" + delta(clip.firstCueMs, clip.prepareMs));
            if (!audioOnly) log("PLAYBACK_VIDEO id=" + clip.id + " " + clip.videoCounts()
                    + " " + clip.frames.report(endNs, duration));
            if (seek) {
                log("PLAYBACK_SEEK_RESULT id=" + clip.id + " fromMs=" + value(clip.seekFromMs)
                        + " targetMs=" + value(clip.seekToMs) + " " + clip.frames.seekReport()
                        + " videoFirstFrameEventMs=" + delta(clip.seekVideoMs, clip.seekAtMs)
                        + " audioAdvanceEventMs=" + delta(clip.seekAudioMs, clip.seekAtMs));
            }
            long firstOutput = audioOnly ? clip.firstAudioMs : clip.firstVideoMs;
            if (previous != null && firstOutput != UNSET) {
                log("PLAYBACK_TRANSITION from=" + previous.id + " to=" + clip.id
                        + " endToPrepareMs=" + delta(clip.prepareMs, previous.endMs)
                        + " endToFirstOutputMs=" + (firstOutput - previous.endMs)
                        + " scheduledVideoGapMs=" + nsDelta(clip.frames.firstRelease(), previous.lastRelease));
            }
            previous = ok ? new End(clip.id, endMs, clip.frames.lastRelease()) : null;
            active = null;
            subtitles.setText("");
            subtitles.setVisibility(View.GONE);
            next();
        });
    }

    private static final class End {
        final String id;
        final long endMs, lastRelease;

        End(String id, long endMs, long lastRelease) {
            this.id = id;
            this.endMs = endMs;
            this.lastRelease = lastRelease;
        }
    }

    private final class Clip implements Player.Listener, AnalyticsListener {
        final String id;
        final long startMs = SystemClock.elapsedRealtime();
        final long startCpuMs = Process.getElapsedCpuTime();
        final FramePacing frames = new FramePacing();
        final ArrayList<DecoderCounters> counters = new ArrayList<>();
        ExoPlayer player;
        long prepareMs = UNSET, readyMs = UNSET, firstVideoMs = UNSET, firstAudioMs = UNSET;
        long firstCueMs = UNSET, seekAtMs = UNSET, seekFromMs = UNSET, seekToMs = UNSET;
        long seekAudioMs = UNSET, seekVideoMs = UNSET;
        long bufferingStartMs = UNSET, rebufferMs, seekBufferMs, positionMs, progressMs;
        long maxAudioFeedGapMs;
        int repeats = 1, rebuffers, underruns, analyticsErrors, nonemptyCues, manual;
        boolean finishing, tunnelActive, requestingSeek, seekBuffering, splitAudio;

        Clip(String id) { this.id = id; }

        void requestSeek(long target) {
            requestingSeek = true;
            player.seekTo(target);
            requestingSeek = false;
        }

        void endBuffering(long now) {
            if (bufferingStartMs == UNSET) return;
            if (seekBuffering) seekBufferMs += now - bufferingStartMs;
            else rebufferMs += now - bufferingStartMs;
            bufferingStartMs = UNSET;
        }

        @Override public void onTracksChanged(Tracks tracks) {
            if (!finishing && !tracks.isEmpty()) tunnelActive = player.isTunnelingEnabled();
        }

        @Override public void onPlaybackStateChanged(int state) {
            if (finishing) return;
            long now = SystemClock.elapsedRealtime();
            if (state == Player.STATE_READY) {
                if (readyMs == UNSET) {
                    readyMs = now;
                    tunnelActive = player.isTunnelingEnabled();
                    Tracks selected = player.getCurrentTracks();
                    if ((audioOnly || splitAudio) && !selected.isTypeSelected(C.TRACK_TYPE_AUDIO)) {
                        finish(this, "no-audio-track");
                    } else if (!audioOnly && !selected.isTypeSelected(C.TRACK_TYPE_VIDEO)) {
                        finish(this, "no-video-track");
                    }
                }
                endBuffering(now);
            } else if (state == Player.STATE_BUFFERING && readyMs != UNSET) {
                if (bufferingStartMs == UNSET) {
                    seekBuffering = requestingSeek;
                    if (!seekBuffering) rebuffers++;
                    bufferingStartMs = now;
                }
            } else if (state == Player.STATE_ENDED) {
                finish(this, "ended");
            }
        }

        @Override public void onIsPlayingChanged(boolean playing) {
            if (osd && !finishing) progress.invalidate();
        }

        @Override public void onMediaItemTransition(MediaItem item, int reason) {
            if (gapless && !finishing && reason == Player.MEDIA_ITEM_TRANSITION_REASON_REPEAT) {
                nextPass();
            }
        }

        void nextPass() {
            repeats++;
            if (repeats >= loops) player.setRepeatMode(Player.REPEAT_MODE_OFF);
        }

        @Override public void onPlayerError(PlaybackException error) {
            log("PLAYBACK_ERROR id=" + id + " code=" + error.getErrorCodeName() + " " + problem(error));
            finish(this, "player-error");
        }

        @Override public void onVideoSizeChanged(VideoSize size) {
            if (finishing || surface == null || size.width == 0 || size.height == 0) return;
            videoSize = size;
            fitSurface();
            requestFixedSize(size.width, size.height);
            log("PLAYBACK_SIZE id=" + id + " source=" + size.width + "x" + size.height
                    + " pixelAspect=" + size.pixelWidthHeightRatio
                    + " fixedRequested=" + (fixed ? fixedWidth + "x" + fixedHeight : "none"));
        }

        @Override public void onSurfaceSizeChanged(int width, int height) {
            if (!finishing) log("PLAYBACK_SURFACE id=" + id + " player=" + width + "x" + height);
        }

        @Override public void onCues(CueGroup group) {
            if (finishing) return;
            if (group.cues.isEmpty()) {
                subtitles.setVisibility(View.GONE);
                return;
            }
            SpannableStringBuilder text = new SpannableStringBuilder();
            for (Cue cue : group.cues) {
                if (cue.text == null || cue.text.length() == 0) continue;
                if (text.length() != 0) text.append('\n');
                text.append(cue.text);
            }
            subtitles.setVisibility(text.length() == 0 ? View.GONE : View.VISIBLE);
            if (text.length() != 0) {
                nonemptyCues++;
                if (firstCueMs == UNSET) firstCueMs = SystemClock.elapsedRealtime();
                subtitles.setText(text);
            }
        }

        @Override public void onVideoDecoderInitialized(EventTime t, String name, long atMs, long tookMs) {
            log("PLAYBACK_CODEC id=" + id + " video=" + name + " initMs=" + tookMs);
        }

        @Override public void onAudioDecoderInitialized(EventTime t, String name, long atMs, long tookMs) {
            log("PLAYBACK_CODEC id=" + id + " audio=" + name + " initMs=" + tookMs);
        }

        @Override public void onVideoInputFormatChanged(EventTime t, Format f, DecoderReuseEvaluation reuse) {
            log("PLAYBACK_FORMAT id=" + id + " video=" + f.sampleMimeType + " codecs=" + f.codecs
                    + " coded=" + f.width + "x" + f.height + " fps=" + f.frameRate);
            if (!finishing) {
                boolean rotated = f.rotationDegrees == 90 || f.rotationDegrees == 270;
                requestFixedSize(rotated ? f.height : f.width, rotated ? f.width : f.height);
            }
        }

        @Override public void onAudioInputFormatChanged(EventTime t, Format f, DecoderReuseEvaluation reuse) {
            log("PLAYBACK_FORMAT id=" + id + " audio=" + f.sampleMimeType + " codecs=" + f.codecs
                    + " rate=" + f.sampleRate + " channels=" + f.channelCount);
        }

        @Override public void onRenderedFirstFrame(EventTime t, Object output, long renderTimeMs) {
            if (firstVideoMs == UNSET) firstVideoMs = renderTimeMs;
            else if (seekAtMs != UNSET && seekVideoMs == UNSET && renderTimeMs >= seekAtMs) {
                seekVideoMs = renderTimeMs;
            }
        }

        @Override public void onAudioPositionAdvancing(EventTime t, long playoutStartSystemTimeMs) {
            if (firstAudioMs == UNSET) firstAudioMs = t.realtimeMs;
            else if (seekAtMs != UNSET && seekAudioMs == UNSET && t.realtimeMs >= seekAtMs) {
                seekAudioMs = t.realtimeMs;
            }
        }

        @Override public void onAudioUnderrun(EventTime t, int bytes, long bufferMs, long feedGapMs) {
            underruns++;
            maxAudioFeedGapMs = Math.max(maxAudioFeedGapMs, feedGapMs);
            log("PLAYBACK_UNDERRUN id=" + id + " bufferMs=" + value(bufferMs) + " feedGapMs=" + feedGapMs);
        }

        @Override public void onLoadError(EventTime t, LoadEventInfo info, MediaLoadData data,
                IOException error, boolean canceled) { warning("load", error); }
        @Override public void onAudioSinkError(EventTime t, Exception e) { warning("audio-sink", e); }
        @Override public void onAudioCodecError(EventTime t, Exception e) { warning("audio-codec", e); }
        @Override public void onVideoCodecError(EventTime t, Exception e) { warning("video-codec", e); }

        private void warning(String type, Exception error) {
            analyticsErrors++;
            log("PLAYBACK_WARN id=" + id + " " + type + " " + problem(error));
        }

        @Override public void onVideoEnabled(EventTime t, DecoderCounters stats) { remember(stats); }
        @Override public void onVideoDisabled(EventTime t, DecoderCounters stats) { remember(stats); }

        void remember(DecoderCounters stats) {
            if (stats != null && !counters.contains(stats)) counters.add(stats);
        }

        String videoCounts() {
            if (counters.isEmpty()) return "counters=none";
            DecoderCounters total = new DecoderCounters();
            for (DecoderCounters stats : counters) {
                stats.ensureUpdated();
                total.merge(stats);
            }
            return "rendered=" + total.renderedOutputBufferCount + " dropped=" + total.droppedBufferCount
                    + " droppedInput=" + total.droppedInputBufferCount
                    + " skippedIn=" + total.skippedInputBufferCount + " skippedOut=" + total.skippedOutputBufferCount
                    + " maxDropRun=" + total.maxConsecutiveDroppedBufferCount
                    + " dropToKeyframe=" + total.droppedToKeyframeCount + " decoderInits=" + total.decoderInitCount
                    + " avgFrameProcessingUs=" + (total.videoFrameProcessingOffsetCount == 0 ? "na"
                    : Long.toString(total.totalVideoFrameProcessingOffsetUs / total.videoFrameProcessingOffsetCount));
        }
    }

    /** Scheduled surface-release timestamps, not display presentation or photon measurements. */
    private static final class FramePacing {
        private static final long MS_NS = 1_000_000;
        private final long[] gapHistogram = new long[251];
        private long firstNs = UNSET, lastNs = UNSET, lastPtsUs = UNSET, prevNs = UNSET;
        private long seekNs = UNSET, seekTargetUs, seekFrameNs = UNSET, seekPtsUs = UNSET;
        private long count, gaps, nonIncreasing, over50, over100, maxGapNs, wraps, maxWrapNs;

        synchronized void seek(long requestNs, long targetUs) {
            seekNs = requestNs;
            seekTargetUs = targetUs;
        }

        synchronized void breakPacing() {
            if (seekFrameNs == UNSET) seekNs = UNSET;
            prevNs = UNSET;
        }

        synchronized void frame(long ptsUs, long releaseNs) {
            count++;
            if (firstNs == UNSET) firstNs = releaseNs;
            lastNs = releaseNs;
            if (seekNs != UNSET && seekFrameNs == UNSET && ptsUs >= seekTargetUs) {
                seekFrameNs = System.nanoTime();
                seekPtsUs = ptsUs;
                prevNs = UNSET;
            }
            if (prevNs != UNSET) {
                long gap = releaseNs - prevNs;
                if (gap > 0) {
                    gaps++;
                    gapHistogram[(int) Math.min(gapHistogram.length - 1, gap / MS_NS)]++;
                    if (gap >= 50 * MS_NS) over50++;
                    if (gap >= 100 * MS_NS) over100++;
                    maxGapNs = Math.max(maxGapNs, gap);
                    if (ptsUs < lastPtsUs) {
                        wraps++;
                        maxWrapNs = Math.max(maxWrapNs, gap);
                    }
                } else {
                    nonIncreasing++;
                }
            }
            prevNs = releaseNs;
            lastPtsUs = ptsUs;
        }

        synchronized long firstRelease() { return firstNs; }
        synchronized long lastRelease() { return lastNs; }

        synchronized String report(long endNs, long durationMs) {
            long ptsMs = lastPtsUs == UNSET ? UNSET : lastPtsUs / 1_000;
            return "releaseCallbacks=" + count + " gapSamples=" + gaps
                    + " releaseGapP50P95P99Ms=" + bucket(50) + "/" + bucket(95) + "/" + bucket(99)
                    + " maxReleaseGapMs=" + (gaps == 0 ? "na" : nsDelta(maxGapNs, 0))
                    + " gapsGe50ms=" + over50 + " gapsGe100ms=" + over100
                    + " nonIncreasingRelease=" + nonIncreasing + " ptsWraps=" + wraps
                    + " maxWrapGapMs=" + (wraps == 0 ? "na" : nsDelta(maxWrapNs, 0))
                    + " endAfterLastReleaseMs=" + nsDelta(endNs, lastNs)
                    + " lastPtsMs=" + value(ptsMs) + " contentTailMs=" + delta(durationMs, ptsMs);
        }

        synchronized String seekReport() {
            return "videoFrameCallbackMs=" + nsDelta(seekFrameNs, seekNs)
                    + " videoPtsMs=" + (seekPtsUs == UNSET ? "na" : Long.toString(seekPtsUs / 1_000));
        }

        private String bucket(int percentile) {
            if (gaps == 0) return "na";
            long remaining = (gaps * percentile + 99) / 100;
            for (int i = 0; i < gapHistogram.length - 1; i++) {
                remaining -= gapHistogram[i];
                if (remaining <= 0) return Integer.toString(i);
            }
            return "250+";
        }
    }

    private void requestFixedSize(int width, int height) {
        if (!fixed || surface == null || width <= 0 || height <= 0
                || (width == fixedWidth && height == fixedHeight)) return;
        fixedWidth = width;
        fixedHeight = height;
        surface.getHolder().setFixedSize(width, height);
    }

    private String caseId() { return "id=" + (active == null ? "none" : active.id); }
    private void log(String message) { activity.log(message); }

    private static String value(long n) { return n == UNSET ? "na" : Long.toString(n); }
    private static String delta(long a, long b) { return a == UNSET || b == UNSET ? "na" : value(a - b); }
    private static String nsDelta(long a, long b) {
        return a == UNSET || b == UNSET ? "na" : String.format(Locale.ROOT, "%.2f", (a - b) / 1e6);
    }

    private static String problem(Throwable error) {
        Throwable cause = error.getCause() == null ? error : error.getCause();
        String message = cause.getMessage();
        return cause.getClass().getSimpleName() + (message == null ? "" : ": "
                + message.replace('\n', ' ').replace('\r', ' '));
    }
}

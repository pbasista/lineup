package org.lineup.tv;

import android.content.Context;
import android.graphics.Color;
import android.graphics.Rect;
import android.hardware.display.DisplayManager;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.text.SpannableStringBuilder;
import android.util.Log;
import android.view.Display;
import android.view.Gravity;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.widget.FrameLayout;
import android.widget.TextView;
import androidx.media3.common.AudioAttributes;
import androidx.media3.common.C;
import androidx.media3.common.ColorInfo;
import androidx.media3.common.Format;
import androidx.media3.common.MediaItem;
import androidx.media3.common.MimeTypes;
import androidx.media3.common.PlaybackException;
import androidx.media3.common.Player;
import androidx.media3.common.Timeline;
import androidx.media3.common.TrackSelectionOverride;
import androidx.media3.common.Tracks;
import androidx.media3.common.VideoSize;
import androidx.media3.common.text.Cue;
import androidx.media3.common.text.CueGroup;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.datasource.HttpDataSource.HttpDataSourceException;
import androidx.media3.datasource.HttpDataSource.InvalidResponseCodeException;
import androidx.media3.exoplayer.DecoderCounters;
import androidx.media3.exoplayer.DecoderReuseEvaluation;
import androidx.media3.exoplayer.ExoPlaybackException;
import androidx.media3.exoplayer.ExoPlayer;
import androidx.media3.exoplayer.SeekParameters;
import androidx.media3.exoplayer.analytics.AnalyticsListener;
import androidx.media3.exoplayer.audio.AudioSink;
import androidx.media3.exoplayer.source.LoadEventInfo;
import androidx.media3.exoplayer.source.MediaLoadData;
import androidx.media3.exoplayer.source.MediaSource;
import androidx.media3.exoplayer.trackselection.DefaultTrackSelector;
import androidx.media3.exoplayer.video.VideoFrameMetadataListener;
import java.io.IOException;
import java.util.ArrayList;
import java.util.function.Consumer;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** One player and one video surface for the lifetime of the playback service. Main thread only. */
@UnstableApi
final class Engine implements Player.Listener, AnalyticsListener, DisplayManager.DisplayListener,
        View.OnAttachStateChangeListener, SurfaceHolder.Callback {
    interface Host {
        void event(JSONObject event);
        void tracksChanged();
        void videoOutputChanged();
        boolean deferVideoFocusLoss();
        Runnable resolve(JSONObject item, String mode, Resolver.VideoRange range, boolean next, Consumer<JSONObject> onResult);
        Runnable sponsor(String id, double duration, Consumer<JSONArray> done);
        Runnable tracks(String id, Consumer<JSONObject> done);
        void reject(String id, Uri uri, int status);
    }

    private static final String TAG = "LineUpPlayback";
    private static final long CACHE_CHECK_MS = 4_000;
    private static final long SURFACE_BLIP_MS = 500;
    private static final long SURFACE_FRAME_TIMEOUT_MS = 2_000;
    private static final long VP9_SEEK_PREROLL_MS = 5_000;
    private static final long RTSP_MAX_BUFFER_MS = 10_000;
    private static final int RTSP_MAX_BUFFER_BYTES = 24 * 1024 * 1024;
    private static final JSONArray NO_TRACKS = new JSONArray();
    private static final ExoPlayer.PreloadConfiguration PRELOAD_NEXT = new ExoPlayer.PreloadConfiguration(750_000);
    private static final int REPLACE = 1, PROMOTE = 2, PRESERVE_POSITION = 4;
    private static final int CURRENT_SDR = 8, PROBE_HDR = 16, REPEAT_ONE = 32;
    private static final int KEEP_NEXT = 64, REPLACE_NEXT = 128, NEXT_SDR = 256;
    private static final int LOCAL = 1, LIVE = 2, YOUTUBE = 4;
    private static final int UNEXPECTED_HDR = 1, REFRESH = 2, REJECTED = 3, DISABLE_TUNNEL = 4, DROP_PREPARED = 5;

    private static native int nativePlan(String plan, String current, String currentMode,
                                         boolean currentSdr, boolean currentFailed, String next,
                                         String nextMode, boolean nextSdr, boolean nextFailed);
    private static native int nativeEntryFlags(String item);
    private static native String nativeTrackRows(String tracks);
    private static native int nativeFallback(boolean unexpectedHdr, boolean rejected, boolean refreshed,
                                             boolean tunneled, boolean renderer, boolean source,
                                             boolean videoRenderer, boolean http, boolean prepared);

    private final Host host;
    private final FrameLayout root;
    private final DisplayManager displays;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final VideoSurface surface;
    private final TextView captions;
    private final DefaultTrackSelector selector;
    private final PlaybackRenderers renderers;
    private final ExoPlayer player;
    private final PlaybackLoadControl loadControl;
    private final PlaybackCache cache;
    private final PlaybackAudio audioOutput = new PlaybackAudio();
    private final boolean legacyTv;
    private final Runnable sponsorBoundary = this::checkSponsor;
    private final Runnable surfaceRestore = this::restoreSurface;
    private final Runnable surfaceLossTimeout = this::releaseLostSurface;
    private final Runnable surfaceFrameTimeout = this::checkSurfaceFrame;
    private final SponsorRanges.Policy sponsorPolicy = new SponsorRanges.Policy();
    private final Timeline.Period period = new Timeline.Period();
    private final Timeline.Window window = new Timeline.Window();

    private Entry current, next, surfaceRecovery;
    private TrackLookup trackLookup;
    private CaptionReload captionReload;
    private PlaybackRenderers.TunnelRestart handledTunnelRestart;
    private boolean wanted, audioOnly, tunnelAllowed, released, preloadEnabled, correctWhitePoint, repeatOne;
    private boolean surfaceReady, surfaceReset, surfaceRetried, surfaceFrameWatch, preparePending;
    private boolean standbyPaused;
    private long surfaceGeneration, surfaceCreatedMs, surfaceLostMs, acceptFrameFromMs;
    private long restartPositionMs = C.TIME_UNSET, nextFrameEpoch, expectedFrameEpoch;
    private String subtitleLanguage = "", subtitleTrackId = "", embeddedAudioId = "";
    private int volume = 100;
    private int osdWidth, osdHeight;
    private float osdRefresh;
    private long serial;
    private DecoderCounters videoCounters;
    private VideoFrameMetadataListener liveFrames;
    private long queued, rendered, dropped, skipped, underruns, stalls, transitions;

    Engine(Context context, FrameLayout root, Host host, boolean tunnelAllowed) {
        // Media3's internal source-error logging can include a signed URI or file path.
        // Expose only the sanitized diagnostics emitted below.
        androidx.media3.common.util.Log.setLogLevel(androidx.media3.common.util.Log.LOG_LEVEL_OFF);
        this.host = host;
        this.root = root;
        this.tunnelAllowed = tunnelAllowed;
        surface = new VideoSurface(context);
        surface.setVisibility(View.INVISIBLE);
        root.addView(surface, new FrameLayout.LayoutParams(-1, -1, Gravity.CENTER));
        captions = new TextView(context);
        captions.setVisibility(View.GONE);
        captions.setTextColor(Color.WHITE);
        captions.setBackgroundColor(0xD0000000);
        captions.setTextSize(21);
        captions.setGravity(Gravity.CENTER);
        int pad = Math.round(8 * context.getResources().getDisplayMetrics().density);
        captions.setPadding(pad, pad / 2, pad, pad / 2);
        FrameLayout.LayoutParams captionLayout = new FrameLayout.LayoutParams(-2, -2,
                Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL);
        captionLayout.setMargins(pad * 3, 0, pad * 3, pad * 5);
        root.addView(captions, captionLayout);

        selector = new DefaultTrackSelector(context);
        configureTracks(Tracks.EMPTY);
        legacyTv = PlaybackAudio.legacyTv(context);
        renderers = new PlaybackRenderers(context, audioOutput, legacyTv, main,
                () -> maybeRestartTunnel(false), this::onTunnelFrame);
        loadControl = new PlaybackLoadControl(context);
        player = new ExoPlayer.Builder(context, renderers)
                .setTrackSelector(selector)
                .setAudioAttributes(new AudioAttributes.Builder().setUsage(C.USAGE_MEDIA)
                        .setContentType(C.AUDIO_CONTENT_TYPE_MOVIE).build(), true)
                .setHandleAudioBecomingNoisy(true).setSeekParameters(SeekParameters.EXACT)
                .setLoadControl(loadControl).build();
        surface.getHolder().addCallback(this);
        player.addAnalyticsListener(this);
        player.addListener(this);
        cache = new PlaybackCache(context, main);
        displays = context.getSystemService(DisplayManager.class);
        displays.registerDisplayListener(this, main);
        root.addOnAttachStateChangeListener(this);
    }

    PlaybackCache playbackCache() { return cache; }

    private Display activeDisplay() {
        Display display = root.getDisplay();
        return display != null && display.isValid() ? display : displays.getDisplay(Display.DEFAULT_DISPLAY);
    }

    int displayState() {
        Display display = activeDisplay();
        return display == null ? Display.STATE_UNKNOWN : display.getState();
    }

    boolean videoSurfaceReady() {
        return surfaceReady && surface.getHolder().getSurface().isValid();
    }

    void reportDisplay() {
        if (released) return;
        Display display = activeDisplay();
        Display.Mode mode = display == null ? null : display.getMode();
        osdWidth = mode == null ? 0 : mode.getPhysicalWidth();
        osdHeight = mode == null ? 0 : mode.getPhysicalHeight();
        float refresh = display == null ? 0 : display.getRefreshRate();
        osdRefresh = Float.isFinite(refresh) && refresh > 0 ? refresh : 0;
        host.event(json("op", "tick", "osd_width", osdWidth, "osd_height", osdHeight, "osd_refresh_hz", osdRefresh));
    }

    @Override public void onDisplayAdded(int id) { onDisplayChanged(id); }
    @Override public void onDisplayRemoved(int id) { onDisplayChanged(id); }
    @Override public void onDisplayChanged(int id) {
        Display attached = root.getDisplay();
        if (id == (attached == null ? Display.DEFAULT_DISPLAY : attached.getDisplayId())) {
            host.videoOutputChanged();
            reportDisplay();
        }
    }

    @Override public void onViewAttachedToWindow(View view) { reportDisplay(); }
    @Override public void onViewDetachedFromWindow(View view) { main.post(this::reportDisplay); }

    @Override public void surfaceCreated(SurfaceHolder holder) {
        surfaceGeneration++;
        surfaceCreatedMs = acceptFrameFromMs = SystemClock.elapsedRealtime();
    }

    @Override public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {
        if (surfaceReady || width <= 0 || height <= 0 || !holder.getSurface().isValid()) return;
        // Visibility can create the holder inline while plan() is still replacing the item.
        // Wait for that transaction to finish, and bind only after the holder has a buffer size.
        main.removeCallbacks(surfaceLossTimeout);
        main.removeCallbacks(surfaceRestore);
        main.post(surfaceRestore);
    }

    @Override public void surfaceDestroyed(SurfaceHolder holder) {
        surfaceReady = false;
        main.removeCallbacks(surfaceRestore);
        if (!preparePending || !recoveringLostTunnel()) clearSurfaceRecovery();
        Entry entry = current;
        int state = player.getPlaybackState();
        if (legacyTv && allowTunnel() && isInstalled(entry) && !entry.live() && !entry.finished
                && (tunneled() || entry.wasTunneled || state == Player.STATE_BUFFERING)
                && state != Player.STATE_IDLE && state != Player.STATE_ENDED) {
            surfaceRecovery = entry;
            surfaceLostMs = SystemClock.elapsedRealtime();
            Log.i(TAG, "surface-lost slot=" + entry.sourceId + " surface=" + surfaceGeneration
                    + " positionMs=" + position() + " wanted=" + wanted + " track=" + audioOutput.trackId());
            main.postDelayed(surfaceLossTimeout, SURFACE_BLIP_MS);
        }
        if (waitingForVideoSurface()) applyPlayWhenReady();
        player.clearVideoSurfaceView(surface);
    }

    private void releaseLostSurface() {
        if (surfaceRecovery == null || surfaceReady || surfaceReset) return;
        // A paused direct AudioTrack can still own the TV's tunnel. Release it while the app
        // has no output, not on the next foreground attach, so other apps can use the tunnel.
        stopForSurfaceReset("background");
    }

    private void restoreSurface() {
        if (released || !surface.getHolder().getSurface().isValid()) return;
        if (surfaceRecovery != null) {
            long absentMs = surfaceCreatedMs - surfaceLostMs;
            Log.i(TAG, "surface-return slot=" + surfaceRecovery.sourceId + " surface=" + surfaceGeneration
                    + " absentMs=" + absentMs + " wanted=" + wanted);
            // Don't initialize a new video codec against the old tunneled AudioTrack after a real
            // loss. A short interruption gets a chance to render without disturbing that track.
            if (!surfaceReset && absentMs >= SURFACE_BLIP_MS) stopForSurfaceReset("lost");
        }
        player.setVideoSurfaceView(surface);
        surfaceReady = true;
        if (legacyTv) {
            Rect frame = surface.getHolder().getSurfaceFrame();
            Log.i(TAG, "surface-bound surface=" + surfaceGeneration + " buffer="
                    + frame.width() + "x" + frame.height());
        }
        // Send the valid output to the playback thread before preparing either tunnel endpoint.
        if (preparePending && isInstalled(current) && !current.pausedAtEnd) preparePlayer();
        applyPlayWhenReady();
        watchSurfaceFrame();
        host.videoOutputChanged();
    }

    private void stopForSurfaceReset(String reason) {
        surfaceReset = true;
        acceptFrameFromMs = SystemClock.elapsedRealtime();
        Log.i(TAG, "surface-reset slot=" + current.sourceId + " surface=" + surfaceGeneration
                + " reason=" + reason + " positionMs=" + position()
                + " wanted=" + wanted + " oldTrack=" + audioOutput.trackId());
        player.setPlayWhenReady(false);
        if (legacyTv && allowTunnel()) {
            long epoch = expectedFrameEpoch = ++nextFrameEpoch;
            player.createMessage((type, payload) -> renderers.expectTunnelFrame(epoch)).send();
        }
        // Stop releases both tunnel endpoints while retaining the playlist and the exact current
        // period position. Do not reinstall the source or rerun start/skip alignment.
        player.stop();
        preparePending = true;
    }

    private void restartEndpoints(String reason, int index, long targetMs) {
        handledTunnelRestart = renderers.tunnelRestart();
        clearSurfaceRecovery();
        current.frameSurface = 0;
        restartPositionMs = targetMs == C.TIME_END_OF_SOURCE ? position() : targetMs;
        if (legacyTv && allowTunnel()) surfaceRecovery = current;
        clearCaptions();
        stopForSurfaceReset(reason);
        if (targetMs != C.TIME_END_OF_SOURCE) player.seekTo(index, targetMs);
        preparePlayer();
        applyPlayWhenReady();
    }

    private void maybeRestartTunnel(boolean automaticTransition) {
        PlaybackRenderers.TunnelRestart restart = renderers.tunnelRestart();
        if (restart == null || restart == handledTunnelRestart || released || !isInstalled(current)
                || current.finished || current.failed || !allowTunnel()
                || player.getPlaybackState() == Player.STATE_IDLE) return;
        if (current.live()) {
            if (restart.slot.equals(current.sourceId)) fallbackFromTunnel(current, "incompatible-tunnel-format");
            return;
        }
        // The renderer reads ahead. Finish playing the old item, then start the successor
        // using a new A/V pair. If the successor was removed, recover the still-current item.
        if (next != null && restart.slot.equals(next.sourceId) && !restart.slot.equals(current.sourceId)) return;
        int index = player.getCurrentMediaItemIndex();
        long target = C.TIME_END_OF_SOURCE;
        if (automaticTransition && restart.slot.equals(current.sourceId)) {
            target = player.getCurrentTimeline().getWindow(index, window).getDefaultPositionMs();
        }
        restartEndpoints("incompatible-tunnel-format", index, target);
    }

    private boolean waitingForTunnelFrame() {
        return surfaceRecovery != null && surfaceRecovery == current && surfaceReady
                && wanted && player.isPlaying() && tunneled();
    }

    private boolean surfaceUsesVp9() {
        Format video = selectedVideo(player.getCurrentTracks(), current.videoInput);
        return video != null && MimeTypes.VIDEO_VP9.equals(video.sampleMimeType);
    }

    private void watchSurfaceFrame() {
        boolean watch = waitingForTunnelFrame();
        if (watch == surfaceFrameWatch) return;
        surfaceFrameWatch = watch;
        if (watch) {
            // An exact VP9 seek can fill the tunnel with a GOP of preroll before its first
            // presentable frame. The old MediaCodec API has no tunneled decode-only flag.
            long prerollMs = 0;
            if (!current.live() && surfaceUsesVp9()) {
                long cursor = restartPositionMs == C.TIME_UNSET ? position() : restartPositionMs;
                prerollMs = Math.min(cursor, VP9_SEEK_PREROLL_MS);
            }
            main.postDelayed(surfaceFrameTimeout, SURFACE_FRAME_TIMEOUT_MS + prerollMs);
        } else {
            main.removeCallbacks(surfaceFrameTimeout);
        }
    }

    private void checkSurfaceFrame() {
        surfaceFrameWatch = false;
        if (!waitingForTunnelFrame()) return;
        if (current.live()) {
            fallbackFromTunnel(current, "no-frame");
            return;
        }
        long cursor = restartPositionMs == C.TIME_UNSET ? position() : restartPositionMs;
        if (videoCounters != null) videoCounters.ensureUpdated();
        Log.w(TAG, "surface-no-frame slot=" + surfaceRecovery.sourceId + " surface=" + surfaceGeneration
                + " reset=" + surfaceReset + " retry=" + surfaceRetried
                + " positionMs=" + cursor + " track=" + audioOutput.trackId()
                + " videoQueued=" + queued() + " rendered=" + rendered());
        if (surfaceRetried) {
            if (!retryWithoutPrepared(current)) {
                fail(current, "video_not_rendering", "Video did not start. Press Play to try again.");
            }
            return;
        }
        surfaceRetried = true;
        if (cursor >= 0 && player.isCurrentMediaItemSeekable()
                && (restartPositionMs != C.TIME_UNSET || cursor > 0 && surfaceUsesVp9())) {
            // Exact recovery was tried first. Resolve the real preceding sync point while the
            // period's seek map is still prepared; stop then retains that adjusted position.
            Log.i(TAG, "surface-sync-retry slot=" + current.sourceId + " requestedMs=" + cursor);
            player.setPlayWhenReady(false);
            SeekParameters seekParameters = player.getSeekParameters();
            if (cursor > 0 && surfaceUsesVp9()) player.setSeekParameters(SeekParameters.PREVIOUS_SYNC);
            player.seekTo(cursor);
            player.setSeekParameters(seekParameters);
        }
        stopForSurfaceReset("no-frame");
        preparePlayer();
        applyPlayWhenReady();
        watchSurfaceFrame();
    }

    private void clearSurfaceRecovery() {
        main.removeCallbacks(surfaceLossTimeout);
        surfaceRecovery = null;
        surfaceReset = surfaceRetried = false;
        surfaceLostMs = 0;
        restartPositionMs = C.TIME_UNSET;
        expectedFrameEpoch = 0;
        if (surfaceFrameWatch) {
            surfaceFrameWatch = false;
            main.removeCallbacks(surfaceFrameTimeout);
        }
    }

    /** Only return a surface safe to ask PixelCopy to read, including during format switches. */
    SurfaceView surface() {
        if (!isInstalled(current) || !surfaceReady || current.frameSurface != surfaceGeneration
                || audioOnly || tunneled()) return null;
        Format video = selected(player.getCurrentTracks(), C.TRACK_TYPE_VIDEO);
        if (video == null || !previewSize(video.width, video.height)
                || !previewSize(surface.codedWidth, surface.codedHeight)) return null;
        Rect frame = surface.getHolder().getSurfaceFrame();
        return previewSize(frame.width(), frame.height()) ? surface : null;
    }

    private static boolean previewSize(int width, int height) {
        return width > 0 && height > 0 && Math.max(width, height) <= 1920 && Math.min(width, height) <= 1080;
    }

    boolean tunneled() {
        return !released && isInstalled(current) && !audioOnly && player.isTunnelingEnabled();
    }

    void plan(JSONObject plan) {
        if (released) return;
        setVolume(plan.optInt("volume", volume));
        boolean corrected = plan.optBoolean("correct_white_point");
        boolean correctionChanged = correctWhitePoint != corrected;
        if (correctionChanged) {
            correctWhitePoint = corrected;
            player.createMessage((type, payload) -> renderers.setCorrectWhitePoint(corrected)).send();
        }
        boolean sponsorChanged = sponsorPolicy.set(plan.optJSONArray("categories"));
        JSONObject item = plan.optJSONObject("current");
        if (item == null) {
            stop();
            return;
        }
        String mode = plan.optString("mode", "video");
        boolean restart = plan.optBoolean("restart");
        wanted = plan.optBoolean("play");
        Entry previous = current, previousNext = next;
        int decision = nativePlan(plan.toString(),
                previous == null ? null : previous.planItem, previous == null ? null : previous.mode,
                previous != null && previous.range.isSdr(), previous != null && previous.failed,
                previousNext == null ? null : previousNext.planItem, previousNext == null ? null : previousNext.mode,
                previousNext != null && previousNext.range.isSdr(), previousNext != null && previousNext.failed);
        boolean replace = (decision & REPLACE) != 0;
        if (replace) {
            boolean preservePosition = (decision & PRESERVE_POSITION) != 0;
            long resume = preservePosition && !previous.live()
                    ? (isInstalled(previous) ? Math.max(0, player.getCurrentPosition()) : previous.startMs)
                    : ms(item.optDouble("resume", 0));
            // An unconsumed seek is not an ordinary resume: in particular, a seek to zero
            // must still bypass opening sponsor skips after another source replacement.
            long pendingSeek = preservePosition && !previous.live() ? previous.pendingSeek : -1;
            Entry candidate = (decision & PROMOTE) != 0 ? next : new Entry(item, mode,
                    (decision & PROBE_HDR) != 0 ? Resolver.VideoRange.PROBE_HDR
                    : (decision & CURRENT_SDR) != 0 ? Resolver.VideoRange.SDR : Resolver.VideoRange.AUTO);
            cancelCaptionReload();
            if (lookupFor(candidate) == null) clearTrackLookup();
            if (previous == null || !previous.key.equals(candidate.key)) {
                subtitleTrackId = subtitleLanguage = "";
            }
            if (previous != null && previous.key.equals(candidate.key) && previous.youtubeLive()
                    && candidate.resolvedYoutubeLive == null) {
                candidate.youtubeLive = true;
            }
            current = candidate;
            current.startMs = current.live() ? 0 : resume;
            current.pendingSeek = current.live() ? -1 : pendingSeek;
            if (preservePosition) current.videoOptions = previous.videoOptions;
            if (next == candidate) next = null;
            clearCaptions();
            embeddedAudioId = "";
        }
        boolean selectedAudioOnly = "audio".equals(mode);
        if (audioOnly != selectedAudioOnly) {
            audioOnly = selectedAudioOnly;
            if (!replace) configureTracks();
        }
        surface.setVisibility(audioOnly ? View.INVISIBLE : View.VISIBLE);
        repeatOne = (decision & REPEAT_ONE) != 0;
        updateRepeat();
        if ((decision & REPLACE_NEXT) != 0) {
            next = new Entry(plan.optJSONObject("next"), mode,
                    (decision & NEXT_SDR) != 0 ? Resolver.VideoRange.SDR : Resolver.VideoRange.AUTO);
        } else if ((decision & KEEP_NEXT) == 0) next = null;
        if (!active(previous)) cancelResolve(previous);
        if (!active(previousNext)) cancelResolve(previousNext);
        if (current.youtubeLive()) cancelResolve(next);

        boolean restartForColor = correctionChanged && !audioOnly && isInstalled(current)
                && !current.finished && !current.live();
        if (restartForColor) {
            Format video = selectedVideo(player.getCurrentTracks(), current.videoInput);
            restartForColor = video == null || PlaybackRenderers.hasDuplicatedWhitePoint(video);
        }
        if (replace) {
            setResumeAlignment(current, false);
            int preparedIndex = indexOf(current);
            if (preparedIndex >= 0) {
                // A manual next can promote the same queued MediaSource too. Seeking
                // is required here, but the source and ExoPlayer stay prepared.
                configureTracks();
                markStart(current);
                seekPlayer(current, preparedIndex, startPosition(current));
                updateTail();
            } else if (current.media != null) {
                install(current);
            } else {
                clearPlaylist();
                configureTracks(Tracks.EMPTY);
                resolve(current);
            }
        } else {
            if (restart) seek(ms(item.optDouble("resume", 0)));
            if (restartForColor && !current.finished && !current.pausedAtEnd
                    && player.getPlaybackState() != Player.STATE_IDLE) {
                restartEndpoints("hdr-white-point", player.getCurrentMediaItemIndex(), C.TIME_END_OF_SOURCE);
            }
            updateTail();
        }
        if (sponsorChanged) {
            refreshSponsorDefault(current);
            refreshSponsorDefault(next);
            setSponsorTimer();
        }
        maybeRestartTunnel(false);
        applyPlayWhenReady();
    }

    void transport(JSONObject command) {
        if (released) return;
        switch (command.optString("op")) {
            case "pause": setWanted(false); break;
            case "resume": setWanted(true); break;
            case "toggle": setWanted(!wanted); break;
            case "stop": stop(); break;
            case "seek":
                double seconds = command.optDouble("position");
                if (Double.isFinite(seconds)) seek(ms(seconds));
                break;
            case "volume": setVolume(command.optInt("volume", volume)); break;
            case "tracks":
                if (current != null && !current.failed && current.key.equals(command.optString("key"))) {
                    discoverTracks(current);
                }
                break;
            case "subtitles":
                if (!command.has("key") || current != null && current.key.equals(command.optString("key"))) {
                    chooseSubtitle(command.optString("id"), command.optString("language"));
                }
                break;
            case "audio_track":
                String audioId = command.optString("id");
                if (!embeddedAudioId.equals(audioId)) {
                    embeddedAudioId = audioId;
                    configureTracks();
                }
                break;
            case "undo_skip":
                if (isInstalled(current) && current.key.equals(command.optString("key"))) {
                    long target = current.sponsorPlay.undo();
                    if (target >= 0) {
                        seek(target, false);
                        setSponsorTimer();
                    }
                }
                break;
            default: break;
        }
    }

    private void discoverTracks(Entry entry) {
        if (!entry.youtube() || entry.youtubeLive()) {
            publishTrackCatalog(entry, false, "");
            return;
        }
        TrackLookup previous = lookupFor(entry);
        if (previous != null && previous.loading) return;
        TrackLookup lookup = new TrackLookup(entry.key, entry.item.optString("id"));
        if (previous != null) {
            lookup.audio = previous.audio;
            lookup.subtitles = previous.subtitles;
        }
        lookup.loading = true;
        trackLookup = lookup;
        publishTrackCatalog(entry, true, "");
        Runnable cancel = host.tracks(lookup.id, result -> {
            if (released || lookupFor(current) != lookup) return;
            lookup.loading = false;
            lookup.cancel = null;
            boolean found = result != null && !result.has("error");
            if (found) {
                lookup.audio = publicTrackRows(result.optJSONArray("audio_tracks"));
                lookup.subtitles = publicTrackRows(result.optJSONArray("subtitles"));
            }
            publishTrackCatalog(current, false, found ? "" : "Unable to find audio and subtitle tracks");
        });
        if (lookup.loading && trackLookup == lookup) lookup.cancel = cancel;
    }

    private TrackLookup lookupFor(Entry entry) {
        return entry != null && trackLookup != null && trackLookup.key.equals(entry.key)
                && trackLookup.id.equals(entry.item.optString("id")) ? trackLookup : null;
    }

    private void clearTrackLookup() {
        TrackLookup lookup = trackLookup;
        trackLookup = null;
        if (lookup != null && lookup.cancel != null) lookup.cancel.run();
    }

    private static JSONArray publicTrackRows(JSONArray source) {
        if (source == null || source.length() == 0) return NO_TRACKS;
        try {
            return new JSONArray(nativeTrackRows(source.toString()));
        } catch (JSONException invalidNativeJson) {
            throw new IllegalStateException(invalidNativeJson);
        }
    }

    private void publishTrackCatalog(Entry entry, boolean loading, String error) {
        Tracks tracks = isInstalled(entry) ? player.getCurrentTracks() : Tracks.EMPTY;
        host.event(json("op", "track_catalog", "key", entry.key,
                "audio", audioOptions(entry, tracks), "subtitles", subtitleOptions(entry, tracks),
                "audio_id", selectedAudioId(entry, tracks),
                "subtitle_id", selectedTrackId(entry.media, tracks, C.TRACK_TYPE_TEXT),
                "default_audio_id", entry.media == null ? "" : entry.media.defaultAudioId,
                "loading", loading, "error", error));
    }

    private void chooseSubtitle(String id, String language) {
        if (captionReload != null && captionReload.id.equals(id)) return;
        cancelCaptionReload();
        if (!maybeReloadCaption(current, id)) selectSubtitle(id, language);
    }

    private boolean maybeReloadCaption(Entry entry, String id) {
        if (id.isEmpty() || audioOnly || captionReload != null || !isInstalled(entry) || entry.youtubeLive()) {
            return false;
        }
        TrackLookup lookup = lookupFor(entry);
        if (lookup == null || !hasTrackId(lookup.subtitles, id) || hasTrackId(entry.media.subtitles, id)
                || trackOverride(entry.media, player.getCurrentTracks(), C.TRACK_TYPE_TEXT, id) != null) {
            return false;
        }
        reloadCaption(entry, id);
        return true;
    }

    private void selectSubtitle(String id, String language) {
        if (subtitleTrackId.equals(id) && subtitleLanguage.equals(language)) return;
        subtitleTrackId = id;
        subtitleLanguage = language;
        clearCaptions();
        configureTracks();
    }

    private void reloadCaption(Entry entry, String id) {
        // Discovery caches the complete private caption sources in Resolver. Do not fetch them
        // through a public catalog, replace the current media, or reset the cursor until ready.
        CaptionReload load = new CaptionReload(id);
        captionReload = load;
        Runnable cancel = host.resolve(entry.item, entry.mode, entry.range, false, resolved -> {
            if (captionReload != load || current != entry) return;
            if (resolved == null || resolved.has("error") || resolved.optBoolean("live")) {
                captionReload = null;
                publishTrackCatalog(entry, false, "Subtitle track is unavailable");
                return;
            }
            prepareSource(entry, false, resolved, result -> {
                if (captionReload != load || current != entry) return;
                captionReload = null;
                if (result.source == null || !hasTrackId(result.subtitles, id) || !isInstalled(entry)) {
                    publishTrackCatalog(entry, false, "Subtitle track is unavailable");
                    return;
                }
                long cursor = position();
                clearSurfaceRecovery();
                clearCaptions();
                entry.frameSurface = 0;
                entry.ready = false;
                entry.videoInput = null;
                if (legacyTv && allowTunnel()) surfaceRecovery = entry;
                restartPositionMs = cursor;
                stopForSurfaceReset("subtitle-track");
                entry.media = result;
                if (entry.lateSegments != null) result.sponsor.replace(entry.lateSegments);
                entry.cached = result.cached;
                subtitleTrackId = id;
                subtitleLanguage = "";
                installSources(entry, cursor);
            });
        });
        if (captionReload == load) load.cancel = cancel;
    }

    private void cancelCaptionReload() {
        CaptionReload reload = captionReload;
        captionReload = null;
        if (reload != null && reload.cancel != null) reload.cancel.run();
    }

    private boolean allowTunnel() {
        // RTSP does not start reliably on legacy tunnels. HLS can use HW AV sync.
        return tunnelAllowed && !audioOnly && (current == null || !current.liveRtsp && !current.tunnelRejected);
    }

    private void configureTracks() {
        configureTracks(isInstalled(current) ? player.getCurrentTracks() : Tracks.EMPTY);
    }

    private void configureTracks(Tracks tracks) {
        TrackSelectionOverride text = trackOverride(current == null ? null : current.media,
                tracks, C.TRACK_TYPE_TEXT, subtitleTrackId);
        TrackSelectionOverride audio = trackOverride(null, tracks, C.TRACK_TYPE_AUDIO, embeddedAudioId);
        DefaultTrackSelector.Parameters.Builder parameters = selector.buildUponParameters()
                .clearViewportSizeConstraints()
                .setTrackTypeDisabled(C.TRACK_TYPE_VIDEO, audioOnly)
                .setTunnelingEnabled(allowTunnel())
                .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, audioOnly || text == null && subtitleLanguage.isEmpty())
                .setIgnoredTextSelectionFlags(C.SELECTION_FLAG_FORCED | C.SELECTION_FLAG_DEFAULT)
                .setPreferredTextLanguage(subtitleLanguage.isEmpty() ? null : subtitleLanguage)
                .clearOverridesOfType(C.TRACK_TYPE_TEXT)
                .clearOverridesOfType(C.TRACK_TYPE_AUDIO);
        if (text != null) parameters.setOverrideForType(text);
        if (audio != null) parameters.setOverrideForType(audio);
        selector.setParameters(parameters);
    }

    private static TrackSelectionOverride trackOverride(PlaybackCache.Result media, Tracks tracks, int type,
                                                        String id) {
        if (id.isEmpty()) return null;
        for (Tracks.Group group : tracks.getGroups()) {
            if (group.getType() != type) continue;
            for (int i = 0; i < group.length; i++) {
                if (group.isTrackSupported(i) && id.equals(trackId(media, group, i))) {
                    return new TrackSelectionOverride(group.getMediaTrackGroup(), i);
                }
            }
        }
        return null;
    }

    private static String trackId(PlaybackCache.Result media, Tracks.Group group, int index) {
        String external = group.getType() == C.TRACK_TYPE_TEXT
                ? externalSubtitleId(media, group.getTrackFormat(index).id) : null;
        return external != null ? external : embeddedTrackId(group, index);
    }

    private static String externalSubtitleId(PlaybackCache.Result media, String formatId) {
        if (media == null) return null;
        JSONArray catalog = media.subtitles;
        int index = SubtitleTrackIds.catalogIndex(formatId, media.splitAudio(), catalog.length());
        if (index < 0) return null;
        String id = catalog.optJSONObject(index).optString("id");
        return SubtitleTrackIds.hasCatalogId(formatId, id) ? id : null;
    }

    private static String embeddedTrackId(Tracks.Group group, int index) {
        String id = group.getTrackFormat(index).id;
        return group.getType() == C.TRACK_TYPE_TEXT && id != null && !id.isEmpty() ? id
                : "media3:" + group.getMediaTrackGroup().id + ":" + index;
    }

    private void setVolume(int requested) {
        int newVolume = Math.max(0, Math.min(100, requested));
        if (volume != newVolume) {
            volume = newVolume;
            player.setVolume(volume / 100f);
        }
    }

    private void setWanted(boolean play) {
        wanted = play;
        applyPlayWhenReady();
        if (play && isInstalled(current) && player.getPlaybackState() == Player.STATE_ENDED) finish(false);
    }

    boolean videoPlayRequested() {
        return wanted && !audioOnly && current != null && !current.finished && !current.failed;
    }

    /** The service pauses video on Activity exit, not on transient view/surface changes. */
    boolean pauseForBackground() {
        if (!videoPlayRequested()) return false;
        setWanted(false);
        return true;
    }

    void setStandbyPaused(boolean paused) {
        if (standbyPaused == paused) return;
        standbyPaused = paused;
        setWanted(wanted);
    }

    private boolean playbackAllowed() {
        return wanted && (!standbyPaused || audioOnly);
    }

    private boolean waitingForVideoSurface() {
        return legacyTv && !audioOnly && !surfaceReady;
    }

    private boolean recoveringLostTunnel() {
        return surfaceReset && surfaceLostMs != 0 && surfaceRecovery != null
                && surfaceRecovery == current && surfaceRecovery.wasTunneled;
    }

    private boolean liveNeedsSurface(Entry entry) {
        // RTSP keeps filling queues when paused; a tunnel must release its audio endpoint
        // before binding a replacement video surface. Resume at the live edge in both cases.
        return waitingForVideoSurface() && (entry.liveRtsp || allowTunnel());
    }

    private void preparePlayer() {
        if (isInstalled(current) && current.live() && (!playbackAllowed() || liveNeedsSurface(current))) {
            current.liveSuspended = true;
            preparePending = false;
            return;
        }
        // A paused tunnel would open a direct AudioTrack at the old cursor. Seeking on
        // Restart would flush that unstarted pair; seek while idle, then prepare it once.
        preparePending = waitingForVideoSurface() || recoveringLostTunnel() && !playbackAllowed();
        if (preparePending) return;
        if (legacyTv && allowTunnel() && surfaceRecovery == null && isInstalled(current)
                && current.frameSurface != surfaceGeneration && player.getPlaybackState() == Player.STATE_IDLE) {
            // A cold codec start also needs a fresh frame. Never arm this on seamless queue
            // transitions, which can keep displaying frames without a new first-frame callback.
            surfaceRecovery = current;
        }
        player.prepare();
    }

    private void applyPlayWhenReady() {
        boolean allowed = playbackAllowed();
        boolean play = allowed && !waitingForVideoSurface();
        Entry entry = current;
        if (isInstalled(entry) && entry.live()) {
            if (!allowed || liveNeedsSurface(entry)) {
                player.setPlayWhenReady(false);
                entry.liveSuspended = true;
                preparePending = false;
                clearSurfaceRecovery();
                if (player.getPlaybackState() != Player.STATE_IDLE) {
                    entry.liveReloadOnPlay = entry.youtubeLive();
                    player.stop();
                }
                return;
            }
            if (play && entry.liveSuspended) {
                entry.liveSuspended = false;
                if (entry.liveReloadOnPlay) {
                    // A long pause can outlive the signature as well as the old HLS window.
                    entry.liveReloadOnPlay = entry.liveRefreshed = false;
                    discardSource(entry);
                    clearPlaylist();
                    resolve(entry);
                    return;
                }
                entry.frameSurface = 0;
                acceptFrameFromMs = SystemClock.elapsedRealtime();
                if (!entry.youtubeLive()) player.seekToDefaultPosition();
                preparePlayer();
            }
        }
        if (play && isInstalled(entry)) {
            if (entry.pausedAtEnd) {
                resumeBoundary();
                return;
            }
            if (preparePending) preparePlayer();
        }
        player.setPlayWhenReady(play);
    }

    private void stop() {
        logMetrics("stop", current);
        wanted = false;
        clearTrackLookup();
        cancelCaptionReload();
        cancelResolve(current);
        cancelResolve(next);
        current = next = null;
        subtitleTrackId = subtitleLanguage = "";
        player.setPlayWhenReady(false);
        clearPlaylist();
        configureTracks(Tracks.EMPTY);
        surface.setVisibility(View.INVISIBLE);
        clearCaptions();
    }

    private void clearLiveFrames() {
        if (liveFrames == null) return;
        player.clearVideoFrameMetadataListener(liveFrames);
        liveFrames = null;
    }

    private void clearPlaylist() {
        clearSurfaceRecovery();
        clearLiveFrames();
        preparePending = false;
        main.removeCallbacks(sponsorBoundary);
        if (player.getMediaItemCount() > 0) {
            player.stop();
            player.clearMediaItems();
        }
        player.setPauseAtEndOfMediaItems(false);
    }

    private void resolve(Entry entry) {
        if (entry.resolving) return;
        entry.resolving = true;
        int attempt = ++entry.resolveGeneration;
        JSONObject request = entry.rejectedUri == null ? entry.item
                : json("id", entry.item.optString("id"), "key", entry.key, "refresh", true,
                        "provider", entry.item.opt("provider"), "max_height", entry.item.opt("max_height"),
                        "prefer_fps", entry.item.opt("prefer_fps"), "audio_track", entry.item.opt("audio_track"),
                        "audio_preferences", entry.item.opt("audio_preferences"),
                        "rejected", new JSONArray().put(entry.rejectedUri.toString()));
        boolean waitingNext = entry != current;
        Runnable cancel = host.resolve(request, entry.mode, entry.range, waitingNext, resolved -> {
            if (entry.resolveGeneration != attempt || !active(entry)) return;
            entry.cancelResolve = null;
            if (resolved == null) {
                fail(entry, "resolve_failed", "Unable to resolve a playable media source");
                return;
            }
            if (resolved.has("error")) {
                fail(entry, Resolver.failureCode(resolved), resolved.optString("error"));
                return;
            }
            boolean live = resolved.optBoolean("live");
            if (entry.youtube()) {
                JSONObject fallback = resolved.optJSONObject("_fallbackError");
                if (entry.youtubeLive() && fallback != null) {
                    fail(entry, Resolver.failureCode(fallback), fallback.optString("error"));
                    return;
                }
                entry.resolvedYoutubeLive = live;
                entry.youtubeLive = live;
                if (live) {
                    entry.startMs = 0;
                    entry.pendingSeek = -1;
                    if (entry != current) {
                        // Remember what this is, but drop the speculative signed URL. Resolve
                        // again if the user later selects this entry.
                        entry.resolving = false;
                        updateTail();
                        return;
                    }
                    clearTrackLookup();
                    cancelResolve(next);
                }
                if (entry == current) updateRepeat();
            }
            if (!live && resolved.optBoolean("segmentsPending")) {
                resolveSponsor(entry, attempt, resolved.optDouble("duration", 0));
            }
            entry.learnVideoOptions(resolved.optJSONArray("video_options"));
            entry.liveRtsp = live && !entry.youtube() && "rtsp".equals(resolved.optString("live_kind"));
            prepareSource(entry, entry != current, resolved, result -> {
                if (entry.resolveGeneration != attempt || !active(entry)) return;
                entry.resolving = false;
                entry.cancelResolve = null;
                if (result.source == null) {
                    fail(entry, result.code, result.error);
                    return;
                }
                entry.media = result;
                if (entry.lateSegments != null) result.sponsor.replace(entry.lateSegments);
                entry.alignmentRequested = false;
                entry.cached = result.cached;
                if (entry == current) install(entry);
                else updateTail();
            });
        });
        if (entry.resolveGeneration == attempt && entry.resolving) entry.cancelResolve = cancel;
    }

    private void prepareSource(Entry entry, boolean waitingNext, JSONObject resolved,
                               Consumer<PlaybackCache.Result> callback) {
        if (resolved.optBoolean("live")) {
            callback.accept(PlaybackCache.live(entry.sourceId, resolved, entry.youtube(), sponsorPolicy));
            return;
        }
        long queuedStart = waitingNext && !entry.live() ? ms(entry.item.optDouble("resume", 0)) : 0;
        boolean video = "video".equals(entry.mode);
        Display preparedDisplay = video && !entry.range.isSdr() && !entry.preparedRejected
                && !entry.local() && !entry.live() ? activeDisplay() : null;
        cache.prepare(entry.sourceId, entry.item.optString("id"), "audio".equals(entry.mode),
                entry.range.isSdr(), queuedStart, waitingNext && legacyTv && video,
                preparedDisplay, tunnelAllowed, entry.item.optBoolean("prefer_fps"), entry.item.optInt("max_height"),
                sponsorPolicy, resolved, callback);
    }

    private void resolveSponsor(Entry entry, int attempt, double duration) {
        entry.sponsorPending = true;
        Runnable cancel = host.sponsor(entry.item.optString("id"), duration, segments -> {
            if (entry.resolveGeneration != attempt || !active(entry)) return;
            entry.sponsorPending = false;
            entry.cancelSponsor = null;
            if (segments == null) return;
            entry.lateSegments = segments;
            if (!entry.resolving && entry.media != null) {
                entry.media.sponsor.replace(segments);
                refreshSponsorDefault(entry);
                if (entry == current) setSponsorTimer();
            }
        });
        if (entry.sponsorPending && entry.resolveGeneration == attempt) entry.cancelSponsor = cancel;
    }

    private void refreshSponsorDefault(Entry entry) {
        if (entry != null && entry.media != null) {
            PlaybackCache.Result media = entry.media;
            player.createMessage((type, payload) -> media.refreshSponsorDefault()).send();
        }
    }

    private static void cancelResolve(Entry entry) {
        if (entry == null || !entry.resolving && !entry.sponsorPending) return;
        entry.resolving = entry.sponsorPending = false;
        entry.resolveGeneration++;
        entry.lateSegments = null;
        if (entry.cancelResolve != null) {
            entry.cancelResolve.run();
            entry.cancelResolve = null;
        }
        if (entry.cancelSponsor != null) {
            entry.cancelSponsor.run();
            entry.cancelSponsor = null;
        }
    }

    private boolean active(Entry entry) {
        return !released && entry != null && (entry == current || entry == next);
    }

    private void install(Entry entry) {
        main.removeCallbacks(sponsorBoundary);
        entry.finished = false;
        markStart(entry);
        installSources(entry, startPosition(entry));
    }

    private void installSources(Entry entry, long positionMs) {
        // Set the incoming policy before preparing the new source, but never reselect
        // the outgoing item with that policy. RTSP is not part of the seamless queue.
        if (!isInstalled(entry) && selector.getParameters().tunnelingEnabled != allowTunnel()) clearPlaylist();
        clearLiveFrames();
        if (entry.liveRtsp && !audioOnly) {
            // Many cameras omit the frame rate in SDP. Sample video PTS, not
            // packet arrival times or the display refresh rate.
            liveFrames = (pts, release, format, mediaFormat) -> {
                if (format.frameRate <= 0) entry.sampleLiveFrame(pts);
            };
            player.setVideoFrameMetadataListener(liveFrames);
        }
        configureTracks(Tracks.EMPTY);
        updateBoundaryPause();
        // Supply both sources before preparing when older prefetch work is reusable.
        if (!entry.live() && next != null && !next.live() && next.media != null && !next.failed) {
            ArrayList<MediaSource> sources = new ArrayList<>(2);
            sources.add(entry.media.source);
            sources.add(next.media.source);
            player.setMediaSources(sources, 0, positionMs);
        } else {
            player.setMediaSource(entry.media.source, positionMs);
        }
        applyPlayWhenReady();
        preparePlayer();
        updateTail();
        // Catalog discovery can finish before the first source for this clip is installed.
        maybeReloadCaption(entry, subtitleTrackId);
    }

    private long startPosition(Entry entry) {
        if (entry.live()) return C.TIME_UNSET;
        long duration = entry.duration();
        long manual = entry.pendingSeek;
        // Zero cannot be an end seek, even before the duration is known.
        if (manual == 0 || manual > 0 && duration > 0 && !nearEnd(manual, duration, entry)) {
            entry.pendingSeek = -1;
            entry.sponsorPlay.manualSeek(manual);
            return manual;
        }
        return entry.sponsorPlay.start(entry.media.sponsor, entry.startMs, duration, entry.media.fps);
    }

    private void recordSponsorStart(Entry entry, long actualMs) {
        if (actualMs >= 0 && !entry.live()) {
            entry.sponsorPlay.recordStart(entry.media.sponsor, ms(entry.item.optDouble("resume", 0)),
                    actualMs, duration(), entry.media.fps);
        }
    }

    private void updateRepeat() {
        player.setRepeatMode(repeatOne && !current.youtubeLive() ? Player.REPEAT_MODE_ONE : Player.REPEAT_MODE_OFF);
    }

    private void updateTail() {
        int index = indexOf(current);
        if (index < 0 || !isInstalled(current)) return;
        updateBoundaryPause();
        // Removing the predecessor preserves the current period and the decoder.
        if (index > 0) player.removeMediaItems(0, index);
        if (player.getMediaItemCount() > 1) {
            if (!current.live() && next != null && !next.live() && !next.failed
                    && next.sourceId.equals(player.getMediaItemAt(1).mediaId)) return;
            player.removeMediaItems(1, player.getMediaItemCount());
        }
        if (!current.live() && next != null && !next.live() && !next.failed && !current.finished) {
            if (next.media != null) player.addMediaSource(next.media.source);
            // Do not cold-start the network extractor while a local fixture is allocating its
            // first decoder/surface. Already resolved media and local successors still queue now.
            else if (current.ready || !current.local() || next.local()) resolve(next);
        }
    }

    private void setResumeAlignment(Entry entry, boolean enabled) {
        PlaybackCache.Result media = entry.media;
        if (media == null || !media.canAlignDefault() || entry.alignmentRequested == enabled) return;
        entry.alignmentRequested = enabled;
        player.createMessage((type, payload) -> media.allowAlignment(enabled)).send();
    }

    private void updateBoundaryPause() {
        if (current == null || current.live()) {
            player.setPauseAtEndOfMediaItems(false);
            return;
        }
        if (next != null && next.media != null && next.media.canAlignDefault()) {
            Format video = tunneled() && current.ready ? selected(player.getCurrentTracks(), C.TRACK_TYPE_VIDEO) : null;
            // Do not withdraw a published automatic default during transient track masking.
            // Switching/promotion explicitly disables alignment before a manual seek.
            if (video != null && MimeTypes.VIDEO_VP9.equals(video.sampleMimeType)) setResumeAlignment(next, true);
        }
        boolean pause = false;
        if (legacyTv && allowTunnel() && !current.finished) {
            Entry target = player.getRepeatMode() == Player.REPEAT_MODE_ONE ? current : next;
            if (current.pausedAtEnd) {
                pause = true;
            } else if ((!current.ready || tunneled()) && target != null && !target.failed
                    && target.media != null && target.media.nonzeroDefaultPossible) {
                int index = indexOf(target);
                Timeline timeline = player.getCurrentTimeline();
                // Arm before publishing the successor. Replace the conservative decision when the
                // real timeline tells us whether resume/opening skip resolves to zero.
                pause = index < 0 || index >= timeline.getWindowCount()
                        || timeline.getWindow(index, window).isPlaceholder
                        || window.durationUs == C.TIME_UNSET
                        || (window.defaultPositionUs > 0 && !target.media.alignedDefault(window));
            }
        }
        player.setPauseAtEndOfMediaItems(pause);
    }

    private void resumeBoundary() {
        Entry previous = current;
        boolean repeat = player.getRepeatMode() == Player.REPEAT_MODE_ONE;
        Entry successor = repeat ? previous : next;
        int index = indexOf(successor);
        if (index < 0) {
            finish(false);
            updateBoundaryPause();
            return;
        }
        long positionMs = exactQueuedStart(successor, index);
        Log.i(TAG, "resume-boundary slot=" + previous.sourceId + " next=" + successor.sourceId
                + " positionMs=" + positionMs);
        setResumeAlignment(successor, false);
        if (repeat) {
            logMetrics("repeat", previous);
            clearCaptions();
            markStart(previous);
        } else {
            advance(successor, true);
        }
        // An explicit seek resets Media3's decode-only cutoff and the native clock before the
        // new period can submit its preroll. A gapless replaceStream does neither on old TVs.
        seekPlayer(successor, index, positionMs);
        recordSponsorStart(successor, positionMs);
        updateBoundaryPause();
        applyPlayWhenReady();
        if (!repeat) host.event(json("op", "transition", "key", successor.key));
    }

    private long exactQueuedStart(Entry entry, int index) {
        return entry.live() ? C.TIME_UNSET
                : entry.media.exactDefaultMs(player.getCurrentTimeline().getWindow(index, window));
    }

    private void seek(long target) {
        seek(target, true);
    }

    private void seek(long target, boolean manual) {
        Entry entry = current;
        if (entry == null || entry.failed || entry.live()) return;
        if (manual) entry.sponsorPlay.manualSeek(target);
        if (!isInstalled(entry)) {
            entry.pendingSeek = target;
            return;
        }
        long duration = duration();
        if (duration > 0 && nearEnd(target, duration, entry)) {
            entry.pendingSeek = -1;
            finish(true);
        } else if (player.isCurrentMediaItemSeekable()) {
            entry.pendingSeek = -1;
            entry.finished = false;
            entry.pausedAtEnd = false;
            clearCaptions();
            seekPlayer(entry, player.getCurrentMediaItemIndex(), target);
            updateBoundaryPause();
        } else if (entry.ready && player.getPlaybackState() == Player.STATE_READY) {
            entry.pendingSeek = -1;
            host.event(json("op", "failure", "error", "This media does not support seeking"));
        } else {
            entry.pendingSeek = target;
        }
    }

    private void seekPlayer(Entry entry, int index, long target) {
        if (entry.seeking && entry.seekTarget == target) return;
        entry.seekTarget = target;
        entry.stallStarted = 0;
        entry.seeking = true;
        PlaybackRenderers.TunnelRestart restart = renderers.tunnelRestart();
        if (restart != null && restart != handledTunnelRestart && allowTunnel()) {
            // A seek can abandon a successor whose incompatible format has already scheduled
            // the decoder's release. Do not leave that gate in place on the new seek target.
            restartEndpoints("incompatible-tunnel-format", index, target);
        } else {
            if (surfaceRecovery == entry) {
                restartPositionMs = target;
                if (surfaceFrameWatch) {
                    surfaceFrameWatch = false;
                    main.removeCallbacks(surfaceFrameTimeout);
                }
            }
            player.seekTo(index, target);
            if (player.getPlaybackState() == Player.STATE_IDLE) preparePlayer();
            watchSurfaceFrame();
        }
        if (player.getPlaybackState() == Player.STATE_READY) entry.seeking = false;
    }

    private static boolean nearEnd(long position, long duration, Entry entry) {
        return SponsorRanges.nearEnd(position, duration, entry.media.fps);
    }

    private void finish(boolean deliberate) {
        Entry entry = current;
        if (!isInstalled(entry) || entry.finished || (!deliberate && !playbackAllowed())) return;
        if (deliberate && player.getRepeatMode() == Player.REPEAT_MODE_ONE) {
            entry.pausedAtEnd = false;
            clearCaptions();
            seekPlayer(entry, player.getCurrentMediaItemIndex(), 0);
            updateBoundaryPause();
            return;
        }
        int index = indexOf(next);
        if (deliberate && index >= 0) {
            Entry successor = next;
            long positionMs = exactQueuedStart(successor, index);
            setResumeAlignment(successor, false);
            advance(successor, false);
            seekPlayer(successor, index, positionMs);
            recordSponsorStart(successor, positionMs);
            updateBoundaryPause();
            host.event(json("op", "transition", "key", successor.key));
            return;
        }
        entry.finished = true;
        clearSurfaceRecovery();
        if (deliberate) player.setPlayWhenReady(false);
        logMetrics("end", entry);
        host.event(json("op", "ended", "key", entry.key));
    }

    private void advance(Entry successor, boolean automatic) {
        if (automatic) transitions++;
        logMetrics(automatic ? "auto-transition" : "seek-transition", current);
        clearTrackLookup();
        cancelCaptionReload();
        current = successor;
        next = null;
        embeddedAudioId = "";
        subtitleTrackId = subtitleLanguage = "";
        clearCaptions();
        markStart(successor);
        configureTracks();
    }

    private void markStart(Entry entry) {
        // An automatic transition can already be in flight when the holder disappears.
        if (surfaceRecovery != null && !surfaceReady && !audioOnly) surfaceRecovery = entry;
        else clearSurfaceRecovery();
        entry.started = SystemClock.elapsedRealtime();
        entry.stallStarted = 0;
        entry.frameSurface = 0;
        entry.ready = false;
        entry.seeking = false;
        entry.pausedAtEnd = false;
        entry.sponsorPlay.reset();
        entry.loggedMetrics = entry.started;
        Log.i(TAG, "start slot=" + entry.sourceId + " mode=" + entry.mode);
    }

    private void setSponsorTimer() {
        main.removeCallbacks(sponsorBoundary);
        if (isInstalled(current) && !current.finished && current.media != null
                && !current.media.sponsor.empty() && player.isPlaying() && !released) {
            main.post(sponsorBoundary);
        }
    }

    private void checkSponsor() {
        Entry entry = current;
        if (released || !isInstalled(entry) || entry.finished || !player.isPlaying()
                || !player.isCurrentMediaItemSeekable()) return;
        long position = player.getCurrentPosition(), duration = duration();
        if (duration <= 0) return;
        SponsorRanges ranges = entry.media.sponsor;
        long target = entry.sponsorPlay.advance(ranges, position, duration);
        if (target > position) {
            seek(target, false);
        } else {
            long nextStart = ranges.nextStart(position, duration);
            if (nextStart >= 0) main.postDelayed(sponsorBoundary, nextStart - position);
        }
    }

    @Override public void onMediaItemTransition(MediaItem item, int reason) {
        if (released || item == null) return;
        if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_AUTO && next != null
                && next.sourceId.equals(item.mediaId)) {
            Entry successor = next;
            Timeline timeline = player.getCurrentTimeline();
            int index = player.getCurrentMediaItemIndex();
            timeline.getWindow(index, window);
            long startMs = window.getDefaultPositionMs();
            if (successor.alignmentRequested && successor.media.alignedDefault(window)) {
                Log.i(TAG, "resume-sync slot=" + successor.sourceId + " positionMs=" + startMs
                        + " requestedMs=" + successor.media.exactDefaultMs(window));
            }
            advance(successor, true);
            recordSponsorStart(successor, startMs);
            maybeRestartTunnel(true);
            host.event(json("op", "transition", "key", successor.key));
        } else if (reason == Player.MEDIA_ITEM_TRANSITION_REASON_REPEAT && isInstalled(current)) {
            logMetrics("repeat", current);
            markStart(current);
            recordSponsorStart(current, position());
        }
    }

    @Override public void onEvents(Player ignored, Player.Events events) {
        if (released || !isInstalled(current) || current.failed) return;
        if (events.contains(Player.EVENT_TRACKS_CHANGED)) {
            Tracks tracks = player.getCurrentTracks();
            if (!subtitleTrackId.isEmpty() || !embeddedAudioId.isEmpty()) configureTracks(tracks);
            if (!tracks.isEmpty()) host.tracksChanged();
        }
        if (events.containsAny(Player.EVENT_TIMELINE_CHANGED, Player.EVENT_TRACKS_CHANGED)) updateBoundaryPause();
        if (events.containsAny(Player.EVENT_TRACKS_CHANGED, Player.EVENT_PLAYBACK_STATE_CHANGED,
                Player.EVENT_MEDIA_ITEM_TRANSITION)) {
            if (tunneled()) current.wasTunneled = true;
            int state = player.getPlaybackState();
            Tracks tracks = player.getCurrentTracks();
            // The application can see READY with masked empty tracks during a seek/window change.
            // Only evaluate track availability once the renderer's real selection is visible.
            if (state == Player.STATE_READY && !tracks.isEmpty()) {
                boolean firstReady = !current.ready;
                if (firstReady) {
                    Log.i(TAG, "ready slot=" + current.sourceId + " elapsedMs="
                            + (SystemClock.elapsedRealtime() - current.started)
                            + " positionMs=" + player.getCurrentPosition()
                            + " bufferedMs=" + player.getTotalBufferedDuration() + " tunnel=" + tunneled());
                } else if (current.stallStarted != 0) {
                    Log.i(TAG, "rebuffered slot=" + current.sourceId + " elapsedMs="
                            + (SystemClock.elapsedRealtime() - current.stallStarted)
                            + " bufferedMs=" + player.getTotalBufferedDuration());
                    current.stallStarted = 0;
                }
                current.ready = true;
                current.seeking = false;
                if (!audioOnly && !tracks.isTypeSelected(C.TRACK_TYPE_VIDEO)) {
                    if (!retryWithoutPrepared(current)) {
                        fail(current, "track_unavailable", "No playable video track was found");
                    }
                    return;
                }
                if ((audioOnly || current.media.splitAudio()) && !tracks.isTypeSelected(C.TRACK_TYPE_AUDIO)) {
                    fail(current, "track_unavailable", "No playable audio track was found");
                    return;
                }
                if (!preloadEnabled) {
                    preloadEnabled = true;
                    // Defer optional reads until the first item is ready. This preloads compressed
                    // samples, not a second codec/surface, and normal queueing still covers EOS.
                    player.setPreloadConfiguration(PRELOAD_NEXT);
                }
                if (firstReady) {
                    if (next != null && next.media == null) updateTail();
                    else updateBoundaryPause();
                }
            } else if (state == Player.STATE_BUFFERING && events.contains(Player.EVENT_PLAYBACK_STATE_CHANGED)) {
                if (current.ready && !current.seeking && wanted && !surfaceReset) {
                    stalls++;
                    current.stallStarted = SystemClock.elapsedRealtime();
                    Log.w(TAG, "stall slot=" + current.sourceId + " positionMs=" + player.getCurrentPosition()
                            + " bufferedMs=" + player.getTotalBufferedDuration() + " loading=" + player.isLoading());
                }
            } else if (state == Player.STATE_ENDED) {
                clearSurfaceRecovery();
                finish(false);
                return;
            }
        }
        if (current.pendingSeek >= 0 && (player.isCurrentMediaItemSeekable()
                || (current.ready && player.getPlaybackState() == Player.STATE_READY))) seek(current.pendingSeek);
        if (events.containsAny(Player.EVENT_IS_PLAYING_CHANGED, Player.EVENT_TRACKS_CHANGED)) watchSurfaceFrame();
        if (events.containsAny(Player.EVENT_MEDIA_ITEM_TRANSITION, Player.EVENT_POSITION_DISCONTINUITY,
                Player.EVENT_IS_PLAYING_CHANGED, Player.EVENT_TIMELINE_CHANGED)) setSponsorTimer();
    }

    @Override public void onPlayWhenReadyChanged(boolean play, int reason) {
        if (released || play) return;
        if (reason == Player.PLAY_WHEN_READY_CHANGE_REASON_END_OF_MEDIA_ITEM && isInstalled(current)) {
            if (surfaceReady) clearSurfaceRecovery();
            current.pausedAtEnd = true;
            if (wanted) applyPlayWhenReady();
        } else if (wanted && (reason == Player.PLAY_WHEN_READY_CHANGE_REASON_AUDIO_FOCUS_LOSS
                || reason == Player.PLAY_WHEN_READY_CHANGE_REASON_AUDIO_BECOMING_NOISY)) {
            if (reason == Player.PLAY_WHEN_READY_CHANGE_REASON_AUDIO_FOCUS_LOSS
                    && host.deferVideoFocusLoss()) return;
            setWanted(false);
            host.event(json("op", "pause"));
        }
    }

    @Override public void onLoadError(EventTime time, LoadEventInfo info, MediaLoadData media, IOException error,
                                      boolean wasCanceled) {
        HttpDataSourceException request = PlaybackCache.httpFailure(error);
        if (released || request == null) return;
        String slot = eventSlot(time);
        Entry entry = current != null && slot.equals(current.sourceId) ? current
                : next != null && slot.equals(next.sourceId) ? next : null;
        String track = entry == null || entry.media == null ? "-" : entry.media.httpTrack(request.dataSpec.uri,
                "audio".equals(entry.mode));
        String phase = request.type == HttpDataSourceException.TYPE_OPEN ? "open"
                : request.type == HttpDataSourceException.TYPE_READ ? "read" : "close";
        Log.w(TAG, "http-load slot=" + (entry == null ? "-" : entry.sourceId) + " track=" + track + " phase=" + phase
                + " status=" + PlaybackCache.httpStatus(request) + " code=" + request.reason
                + " range_start=" + request.dataSpec.position + " range_length=" + request.dataSpec.length
                + " stopped=" + wasCanceled);
    }

    @Override public void onPlayerError(PlaybackException error) {
        if (released || !isInstalled(current) || current.failed) return;
        Entry failed = failedEntry(error);
        HttpDataSourceException request = PlaybackCache.httpFailure(error);
        int status = PlaybackCache.httpStatus(request);
        if (failed.youtubeLive() && !failed.liveRefreshed && (error.errorCode == PlaybackException.ERROR_CODE_BEHIND_LIVE_WINDOW
                || request instanceof InvalidResponseCodeException
                && MediaHttpPolicy.renewLive(status, ((InvalidResponseCodeException) request).headerFields.keySet()))) {
            // Recover at the edge once, by ID. Never pass a signed HLS/chunk URL to VOD rejection handling.
            failed.liveRefreshed = true;
            discardSource(failed);
            clearPlaylist();
            resolve(failed);
            return;
        }
        ExoPlaybackException exo = error instanceof ExoPlaybackException ? (ExoPlaybackException) error : null;
        boolean renderer = exo != null && exo.type == ExoPlaybackException.TYPE_RENDERER;
        int fallbackAction = nativeFallback(error.getCause() instanceof PreparedMediaPeriod.UnexpectedHdr,
                !failed.live() && PlaybackCache.httpAction(request) == MediaHttpPolicy.Action.RENEW,
                failed.rejectedUri != null,
                failed == current && allowTunnel()
                        && (failed.wasTunneled || tunneled() || failed.live() && !failed.ready),
                renderer, exo != null && exo.type == ExoPlaybackException.TYPE_SOURCE,
                renderer && exo.rendererFormat != null && MimeTypes.isVideo(exo.rendererFormat.sampleMimeType),
                request != null, failed.media != null && failed.media.prepared);
        if (fallbackAction == UNEXPECTED_HDR) {
            fail(failed, "source_unavailable", "This stream is HDR rather than SDR. Try Auto.");
            return;
        }
        if (fallbackAction == REFRESH || fallbackAction == REJECTED) {
            host.reject(failed.item.optString("id"), request.dataSpec.uri, status);
            if (fallbackAction == REFRESH) {
                Log.w(TAG, "http-refresh slot=" + failed.sourceId + " status=" + status);
                failed.rejectedUri = request.dataSpec.uri;
                discardSource(failed);
                if (failed == current) {
                    failed.startMs = player.getCurrentPosition();
                    // A distinct queue entry can use the same video and signed URL.
                    if (next != null && next.item.optString("id").equals(failed.item.optString("id"))) {
                        cancelResolve(next);
                        if (next.media != null && next.media.usesUpstream(failed.rejectedUri)) discardSource(next);
                    }
                    clearPlaylist();
                    resolve(failed);
                } else {
                    updateTail();
                    preparePlayer();
                    resolve(failed);
                }
            } else {
                fail(failed, "stream_access", "YouTube rejected the renewed media stream (HTTP " + status + ").");
            }
            return;
        }
        if (fallbackAction == DISABLE_TUNNEL) {
            fallbackFromTunnel(failed, error.getErrorCodeName());
            return;
        }
        if (fallbackAction == DROP_PREPARED && retryWithoutPrepared(failed)) return;
        JSONObject fallback = failed.media == null ? null : failed.media.fallbackError;
        if (fallback != null) {
            String code = Resolver.failureCode(fallback);
            if ("offline".equals(code)) fail(failed, "offline_cache_miss", "Cached media could not be read offline");
            else fail(failed, code, fallback.optString("error"));
        } else if (status != 0) {
            fail(failed, "stream_http", "The media server returned HTTP " + status + ".");
        } else {
            fail(failed, "playback_failed", "Playback failed (" + error.getErrorCodeName() + ")");
        }
    }

    private void fallbackFromTunnel(Entry entry, String reason) {
        Log.i(TAG, "tunnel fallback slot=" + entry.sourceId + " reason=" + reason);
        if (entry.live()) {
            // Reopen the HLS source at its current default position, not at a stale
            // DVR timestamp. A live codec failure need not disable tunneling for VOD.
            entry.tunnelRejected = true;
            acceptFrameFromMs = SystemClock.elapsedRealtime();
            clearPlaylist();
            install(entry);
            return;
        }
        clearSurfaceRecovery();
        tunnelAllowed = false;
        configureTracks();
        updateBoundaryPause();
        preparePlayer();
    }

    private boolean retryWithoutPrepared(Entry entry) {
        if (entry.media == null || !entry.media.prepared) return false;
        Log.w(TAG, "prepared-video fallback slot=" + entry.sourceId);
        entry.preparedRejected = true;
        discardSource(entry);
        if (entry == current) {
            entry.startMs = player.getCurrentPosition();
            clearPlaylist();
        } else {
            // Remove the failed queued source before asking the player to resume the current one.
            updateTail();
            preparePlayer();
        }
        resolve(entry);
        return true;
    }

    private void discardSource(Entry entry) {
        if (entry == current) cancelCaptionReload();
        cancelResolve(entry);
        entry.media = null;
        entry.cached = false;
        entry.videoInput = null;
        entry.sourceId = Long.toString(++serial);
    }

    private Entry failedEntry(PlaybackException error) {
        if (next != null && error instanceof ExoPlaybackException) {
            ExoPlaybackException failure = (ExoPlaybackException) error;
            if (failure.mediaPeriodId != null) {
                Timeline timeline = player.getCurrentTimeline();
                int index = timeline.getIndexOfPeriod(failure.mediaPeriodId.periodUid);
                if (index >= 0) {
                    int windowIndex = timeline.getPeriod(index, period).windowIndex;
                    if (next.sourceId.equals(timeline.getWindow(windowIndex, window).mediaItem.mediaId)) return next;
                }
            }
        }
        return current;
    }

    private void fail(Entry entry, String code, String message) {
        entry.failed = true;
        cancelResolve(entry);
        Log.w(TAG, "failure slot=" + entry.sourceId + " code=" + code);
        if (entry == next) {
            updateTail();
            if (isInstalled(current) && player.getPlaybackState() == Player.STATE_IDLE) preparePlayer();
            return;
        }
        entry.startMs = position();
        wanted = false;
        clearTrackLookup();
        cancelCaptionReload();
        cancelResolve(next);
        next = null;
        player.setPlayWhenReady(false);
        clearPlaylist();
        surface.setVisibility(View.INVISIBLE);
        clearCaptions();
        host.event(json("op", "failure", "key", entry.key, "code", code, "error", message));
    }

    @Override public void onVideoSizeChanged(VideoSize size) {
        if (!released && size.width > 0 && size.height > 0) surface.size(size);
    }

    @Override public void onCues(CueGroup group) {
        if (released || audioOnly || subtitleLanguage.isEmpty() && subtitleTrackId.isEmpty()
                || !isInstalled(current)) return;
        SpannableStringBuilder text = new SpannableStringBuilder();
        for (Cue cue : group.cues) {
            if (cue.text == null || cue.text.length() == 0) continue;
            if (text.length() > 0) text.append('\n');
            text.append(cue.text);
        }
        if (text.length() == 0) clearCaptions();
        else {
            captions.setText(text);
            captions.setVisibility(View.VISIBLE);
        }
    }

    private void clearCaptions() {
        if (captions.getVisibility() == View.VISIBLE) {
            captions.setVisibility(View.GONE);
            captions.setText(null);
        }
    }

    @Override public void onRenderedFirstFrame(EventTime time, Object output, long renderTimeMs) {
        Entry entry = current;
        // A SurfaceView can reuse the Java Surface object for a different native target. Reject
        // callbacks queued before this generation (or before resetting both tunnel endpoints).
        if (released || !surfaceReady || renderTimeMs < acceptFrameFromMs
                || expectedFrameEpoch != 0 && tunneled()
                || output != surface.getHolder().getSurface() || !isInstalled(entry)
                || entry.frameSurface == surfaceGeneration || !entry.sourceId.equals(eventSlot(time))) return;
        confirmFrame(entry, renderTimeMs, time.eventPlaybackPositionMs);
    }

    private void onTunnelFrame(long epoch, String slot, long renderTimeMs, long positionMs) {
        Entry entry = current;
        if (released || !surfaceReady || renderTimeMs < acceptFrameFromMs || epoch != expectedFrameEpoch
                || !isInstalled(entry) || !entry.sourceId.equals(slot)) return;
        confirmFrame(entry, renderTimeMs, positionMs);
    }

    private void confirmFrame(Entry entry, long renderTimeMs, long positionMs) {
        entry.frameSurface = surfaceGeneration;
        String recovery = surfaceRetried ? "retry" : surfaceReset ? "reset" : surfaceLostMs != 0 ? "rebind" : "-";
        clearSurfaceRecovery();
        Format video = selected(player.getCurrentTracks(), C.TRACK_TYPE_VIDEO);
        if (videoCounters != null) videoCounters.ensureUpdated();
        Log.i(TAG, "first-frame slot=" + entry.sourceId + " elapsedMs="
                + Math.max(0, renderTimeMs - entry.started) + " positionMs=" + positionMs
                + " surface=" + surfaceGeneration + " surfaceMs=" + (renderTimeMs - surfaceCreatedMs)
                + " recovery=" + recovery + " track=" + audioOutput.trackId()
                + " tunnel=" + tunneled() + " coded=" + surface.codedWidth + "x" + surface.codedHeight
                + " hdr=" + (video != null && ColorInfo.isTransferHdr(video.colorInfo))
                + " videoQueued=" + queued() + " rendered=" + rendered());
    }

    private String eventSlot(EventTime time) {
        return time.windowIndex < 0 || time.windowIndex >= time.timeline.getWindowCount() ? "-"
                : time.timeline.getWindow(time.windowIndex, window).mediaItem.mediaId;
    }

    private void decoderEvent(EventTime time, String type, String change, String name, long duration) {
        Log.i(TAG, type + "-codec-" + change + " slot=" + eventSlot(time)
                + " name=" + name + " durationMs=" + duration);
    }

    @Override public void onAudioDecoderInitialized(EventTime time, String name, long endMs, long durationMs) {
        decoderEvent(time, "audio", "init", name, durationMs);
    }

    @Override public void onVideoDecoderInitialized(EventTime time, String name, long endMs, long durationMs) {
        decoderEvent(time, "video", "init", name, durationMs);
    }

    @Override public void onAudioDecoderReleased(EventTime time, String name) {
        decoderEvent(time, "audio", "release", name, 0);
    }

    @Override public void onVideoDecoderReleased(EventTime time, String name) {
        decoderEvent(time, "video", "release", name, 0);
    }

    @Override public void onAudioInputFormatChanged(EventTime time, Format format, DecoderReuseEvaluation evaluation) {
        Log.i(TAG, "audio-format slot=" + eventSlot(time) + " mime=" + format.sampleMimeType
                + " reuse=" + (evaluation == null ? "-" : evaluation.result)
                + " discardReasons=" + (evaluation == null ? 0 : evaluation.discardReasons));
    }

    @Override public void onVideoInputFormatChanged(EventTime time, Format format, DecoderReuseEvaluation evaluation) {
        String slot = eventSlot(time);
        Log.i(TAG, "video-format slot=" + slot + " mime=" + format.sampleMimeType
                + " coded=" + format.width + "x" + format.height
                + " surface=" + (surfaceReady ? surfaceGeneration : 0)
                + " reuse=" + (evaluation == null ? "-" : evaluation.result)
                + " discardReasons=" + (evaluation == null ? 0 : evaluation.discardReasons));
        // A renderer may start reading the successor before the queue advances.
        Entry entry = current != null && current.sourceId.equals(slot) ? current : next;
        if (entry != null && entry.sourceId.equals(slot)) entry.videoInput = format;
    }

    @Override public void onAudioPositionAdvancing(EventTime time, long playoutStartSystemTimeMs) {
        String slot = eventSlot(time);
        Log.i(TAG, "audio-advancing slot=" + slot + " positionMs=" + time.eventPlaybackPositionMs
                + " playoutStartWallMs=" + playoutStartSystemTimeMs + " track=" + audioOutput.trackId()
                + " surface=" + (surfaceReady ? surfaceGeneration : 0) + " framePresented=" + (surfaceReady
                && current != null && current.sourceId.equals(slot) && current.frameSurface == surfaceGeneration));
    }

    @Override public void onAudioUnderrun(EventTime time, int bytes, long duration, long elapsed) {
        underruns++;
        Log.w(TAG, "audio-sink-underrun slot=" + eventSlot(time) + " positionMs=" + time.eventPlaybackPositionMs
                + " bufferMs=" + duration + " feedAgeMs=" + elapsed + " underruns=" + underruns);
    }

    @Override public void onAudioSinkError(EventTime time, Exception error) {
        String detail = "";
        if (error instanceof AudioSink.UnexpectedDiscontinuityException) {
            AudioSink.UnexpectedDiscontinuityException discontinuity = (AudioSink.UnexpectedDiscontinuityException) error;
            detail = " deltaUs=" + (discontinuity.actualPresentationTimeUs - discontinuity.expectedPresentationTimeUs);
        }
        Log.w(TAG, "audio-sink-error slot=" + eventSlot(time) + " positionMs=" + time.eventPlaybackPositionMs
                + " type=" + error.getClass().getSimpleName() + detail);
    }

    @Override public void onVideoEnabled(EventTime time, DecoderCounters counters) {
        videoCounters = counters;
    }

    @Override public void onVideoDisabled(EventTime time, DecoderCounters counters) {
        counters.ensureUpdated();
        queued += counters.queuedInputBufferCount;
        rendered += counters.renderedOutputBufferCount;
        dropped += counters.droppedBufferCount;
        skipped += counters.skippedOutputBufferCount;
        if (videoCounters == counters) videoCounters = null;
    }

    private void logMetrics(String event, Entry entry) {
        if (entry == null) return;
        if (videoCounters != null) videoCounters.ensureUpdated();
        Log.i(TAG, event + " slot=" + entry.sourceId + " rendered=" + rendered()
                + " dropped=" + dropped() + " skipped=" + skipped() + " underruns=" + underruns
                + " stalls=" + stalls + " transitions=" + transitions + " videoQueued=" + queued()
                + " track=" + audioOutput.trackId() + " nativeUnderruns=" + audioOutput.underruns());
    }

    private long queued() { return queued + (videoCounters == null ? 0 : videoCounters.queuedInputBufferCount); }

    private long rendered() { return rendered + (videoCounters == null ? 0 : videoCounters.renderedOutputBufferCount); }

    private long dropped() { return dropped + (videoCounters == null ? 0 : videoCounters.droppedBufferCount); }
    private long skipped() { return skipped + (videoCounters == null ? 0 : videoCounters.skippedOutputBufferCount); }

    JSONObject status() {
        Entry entry = current;
        if (entry != null && entry.liveRtsp && !entry.liveSuspended && !entry.finished && !entry.failed
                && isInstalled(entry)) {
            long bufferedMs = player.getTotalBufferedDuration();
            int allocatedBytes = loadControl.getAllocator().getTotalBytesAllocated();
            if (bufferedMs > RTSP_MAX_BUFFER_MS || allocatedBytes >= RTSP_MAX_BUFFER_BYTES) {
                // Media3's RTSP period keeps feeding samples independently of LoadControl.
                Log.w(TAG, "rtsp-buffer-overflow slot=" + entry.sourceId + " positionMs=" + position()
                        + " bufferedMs=" + bufferedMs + " allocatedBytes=" + allocatedBytes
                        + " state=" + player.getPlaybackState() + " track=" + audioOutput.trackId()
                        + " framePresented=" + (entry.frameSurface == surfaceGeneration && surfaceReady));
                fail(entry, "live_buffer_overflow", "The live stream exceeded the device playback buffer.");
            }
        }
        long now = SystemClock.elapsedRealtime();
        if (entry != null && !entry.failed && entry.media != null && entry.media.cacheable()
                && now >= entry.nextCacheCheck) {
            PlaybackCache.Result media = entry.media;
            entry.nextCacheCheck = now + CACHE_CHECK_MS;
            cache.check(media, complete -> {
                if (active(entry) && media == entry.media) entry.cached = complete;
            });
        }
        boolean installed = isInstalled(entry);
        boolean standby = standbyPaused && !audioOnly;
        boolean waitingForFrame = waitingForTunnelFrame();
        if (installed && now - entry.loggedMetrics >= 10_000 && player.isPlaying()) {
            entry.loggedMetrics = now;
            logMetrics("frames", entry);
        }
        Tracks tracks = installed ? player.getCurrentTracks() : Tracks.EMPTY;
        Format video = installed && !entry.failed && !audioOnly ? selectedVideo(tracks, entry.videoInput) : null;
        Format audio = selected(tracks, C.TRACK_TYPE_AUDIO);
        Format text = selected(tracks, C.TRACK_TYPE_TEXT);
        PlaybackCache.Result media = entry == null ? null : entry.media;
        JSONArray audioOptions = audioOptions(entry, tracks);
        String selectedAudio = selectedAudioId(entry, tracks);
        double fps = 0;
        String quality = "";
        String qualityNotice = installed && !audioOnly && !entry.live() && entry.youtube()
                && !entry.failed && !entry.finished ? media.qualityNotice : "";
        if (video != null) {
            fps = positiveRate(video.frameRate);
            if (fps == 0) fps = positiveRate(entry.media.fps);
            if (fps == 0 && entry.liveRtsp) fps = entry.liveFps;
            if (video.height > 0) {
                quality = video.height + "p" + (fps > 0 ? Long.toString(Math.round(fps)) : "");
            }
        } else if (audio != null && audioOnly) quality = "Audio";
        if (videoCounters != null) videoCounters.ensureUpdated();
        long duration = duration(), position = position();
        if (duration > 0) position = Math.min(position, duration);
        JSONArray languages = subtitleOptions(entry, tracks);
        return json("key", entry == null ? "" : entry.key,
                "youtube_live", entry == null ? null : entry.resolvedYoutubeLive,
                "position", position / 1_000d, "duration", duration / 1_000d,
                "playing", !standby && installed && player.isPlaying() && !waitingForFrame,
                "standby", standby,
                "loading", !standby && entry != null && !entry.failed && !entry.finished && (entry.resolving
                        || installed && (player.getPlaybackState() == Player.STATE_BUFFERING
                        || wanted && waitingForVideoSurface() || waitingForFrame)),
                "quality", quality, "quality_notice", qualityNotice, "video", codec(video), "audio", codec(audio),
                "video_width", video == null ? 0 : Math.max(0, video.width),
                "video_height", video == null ? 0 : Math.max(0, video.height), "video_fps", fps,
                "osd_width", osdWidth, "osd_height", osdHeight, "osd_refresh_hz", osdRefresh,
                "hdr", video != null && ColorInfo.isTransferHdr(video.colorInfo), "tunnel", tunneled(),
                "rendered", rendered(), "dropped", dropped(), "skipped", skipped(), "underruns", underruns,
                "nativeUnderruns", audioOutput.underruns(), "stalls", stalls, "transitions", transitions,
                "cached", entry != null && !entry.failed && entry.cached,
                "audio_tracks", audioOptions, "audio_track", selectedAudio,
                "default_audio_id", media == null ? "" : media.defaultAudioId,
                "audio_label", media == null ? "" : media.audioLabel,
                "audio_language", media == null ? "" : media.audioLanguage,
                "subtitles", languages, "subtitle", selectedLanguage(text, languages),
                "subtitle_id", selectedTrackId(media, tracks, C.TRACK_TYPE_TEXT),
                "segments", media == null ? NO_TRACKS : media.sponsor.markers(duration),
                "undo_skip", entry != null && !entry.finished && !entry.failed && entry.sponsorPlay.canUndo());
    }

    boolean qualityNoticePending(String code) {
        return !code.isEmpty() && current != null && !code.equals(current.announcedQualityNotice);
    }

    void qualityNoticeShown(String code) { current.announcedQualityNotice = code; }

    // OSD-only inventory. Do not serialize it on every controller tick.
    JSONArray videoOptions() {
        return current == null ? NO_TRACKS : current.videoOptions;
    }

    private JSONArray audioOptions(Entry entry, Tracks tracks) {
        TrackLookup lookup = lookupFor(entry);
        if (lookup != null && lookup.audio.length() > 0) return lookup.audio;
        if (entry != null && entry.youtube()) return entry.media == null ? NO_TRACKS : entry.media.audioTracks;
        return embeddedAudioOptions(tracks);
    }

    private static String selectedAudioId(Entry entry, Tracks tracks) {
        return entry != null && entry.media != null && entry.youtube()
                ? entry.media.audioTrack : selectedTrackId(null, tracks, C.TRACK_TYPE_AUDIO);
    }

    private static JSONArray embeddedAudioOptions(Tracks tracks) {
        JSONArray result = null;
        for (Tracks.Group group : tracks.getGroups()) {
            if (group.getType() != C.TRACK_TYPE_AUDIO) continue;
            for (int i = 0; i < group.length; i++) {
                if (!group.isTrackSupported(i)) continue;
                if (result == null) result = new JSONArray();
                Format audio = group.getTrackFormat(i);
                String language = audio.language == null ? "" : audio.language;
                result.put(json("id", embeddedTrackId(group, i), "language", language, "label",
                        audio.label != null ? audio.label : !language.isEmpty() ? language : codec(audio)));
            }
        }
        return result == null ? NO_TRACKS : result;
    }

    private JSONArray subtitleOptions(Entry entry, Tracks tracks) {
        TrackLookup lookup = lookupFor(entry);
        PlaybackCache.Result media = entry == null ? null : entry.media;
        JSONArray installed = media == null ? NO_TRACKS : media.subtitles;
        JSONArray known = lookup != null && lookup.subtitles.length() > 0 ? lookup.subtitles : installed;
        JSONArray result = known;
        for (Tracks.Group group : tracks.getGroups()) {
            if (group.getType() != C.TRACK_TYPE_TEXT) continue;
            for (int i = 0; i < group.length; i++) {
                if (!group.isTrackSupported(i)) continue;
                Format text = group.getTrackFormat(i);
                String external = externalSubtitleId(media, text.id);
                if (external != null && known == installed) continue;
                String id = external != null ? external : embeddedTrackId(group, i);
                if (hasTrackId(result, id)) continue;
                if (result == known) {
                    result = new JSONArray();
                    for (int n = 0; n < known.length(); n++) result.put(known.optJSONObject(n));
                }
                String language = text.language == null ? "" : text.language;
                result.put(json("id", id, "language", language, "label", text.label == null ? language : text.label));
            }
        }
        return result;
    }

    private static boolean hasTrackId(JSONArray tracks, String id) {
        for (int i = 0; i < tracks.length(); i++) {
            if (id.equals(tracks.optJSONObject(i).optString("id"))) return true;
        }
        return false;
    }

    private static String selectedTrackId(PlaybackCache.Result media, Tracks tracks, int type) {
        for (Tracks.Group group : tracks.getGroups()) {
            if (group.getType() != type || !group.isSelected()) continue;
            for (int i = 0; i < group.length; i++) {
                if (group.isTrackSelected(i)) return trackId(media, group, i);
            }
        }
        return "";
    }

    private static String selectedLanguage(Format selected, JSONArray languages) {
        if (selected == null || selected.language == null) return "";
        return languageIn(languages, selected.language);
    }

    private static String languageIn(JSONArray languages, String language) {
        for (int i = 0; i < languages.length(); i++) {
            String listed = languages.optJSONObject(i).optString("language");
            if (listed.equalsIgnoreCase(language)) return listed;
        }
        return "";
    }

    private static double positiveRate(double rate) {
        return Double.isFinite(rate) && rate > 0 ? rate : 0;
    }

    private static Format selectedVideo(Tracks tracks, Format input) {
        Format selected = null;
        boolean multiple = false;
        for (Tracks.Group group : tracks.getGroups()) {
            if (group.getType() != C.TRACK_TYPE_VIDEO || !group.isSelected()) continue;
            for (int i = 0; i < group.length; i++) {
                if (!group.isTrackSelected(i)) continue;
                Format format = group.getTrackFormat(i);
                if (format.equals(input)) return input;
                if (selected == null) selected = format;
                else multiple = true;
            }
        }
        // One selected track is unambiguous. For adaptive selections, don't take
        // geometry from the first offered variant when the renderer hasn't picked it.
        return multiple ? null : selected;
    }

    private static Format selected(Tracks tracks, int type) {
        for (Tracks.Group group : tracks.getGroups()) {
            if (group.getType() != type || !group.isSelected()) continue;
            for (int i = 0; i < group.length; i++) {
                if (group.isTrackSelected(i)) return group.getTrackFormat(i);
            }
        }
        return null;
    }

    private static String codec(Format format) {
        if (format == null) return "";
        if (format.codecs != null) return format.codecs;
        return format.sampleMimeType == null ? "" : format.sampleMimeType;
    }

    JSONObject stepCheckpoint() {
        if (current == null || current.youtubeLive()) return null;
        long ms = current.pendingSeek >= 0 ? current.pendingSeek : position();
        return json("key", current.key, "position", ms / 1000.0);
    }

    private long position() {
        if (current == null || current.youtubeLive()) return 0;
        if (isInstalled(current)) return Math.max(0, player.getCurrentPosition());
        return current.pendingSeek >= 0 ? current.pendingSeek : current.startMs;
    }

    private long duration() {
        if (current == null || current.youtubeLive()) return 0;
        long duration = isInstalled(current) ? player.getDuration() : C.TIME_UNSET;
        return duration >= 0 ? duration : current.duration();
    }

    private boolean isInstalled(Entry entry) {
        if (entry == null) return false;
        MediaItem installed = player.getCurrentMediaItem();
        return installed != null && entry.sourceId.equals(installed.mediaId);
    }

    private int indexOf(Entry entry) {
        if (entry != null) {
            for (int i = 0; i < player.getMediaItemCount(); i++) {
                if (entry.sourceId.equals(player.getMediaItemAt(i).mediaId)) return i;
            }
        }
        return -1;
    }

    void release() {
        if (released) return;
        logMetrics("release", current);
        released = true;
        clearTrackLookup();
        cancelCaptionReload();
        cancelResolve(current);
        cancelResolve(next);
        current = next = null;
        clearSurfaceRecovery();
        main.removeCallbacks(surfaceRestore);
        main.removeCallbacks(sponsorBoundary);
        root.removeOnAttachStateChangeListener(this);
        displays.unregisterDisplayListener(this);
        player.removeListener(this);
        player.removeAnalyticsListener(this);
        surface.getHolder().removeCallback(this);
        player.clearVideoSurfaceView(surface);
        player.release();
        root.removeView(captions);
        root.removeView(surface);
        cache.release();
    }

    static long ms(double seconds) {
        return Double.isFinite(seconds) ? Math.max(0, Math.round(seconds * 1_000)) : 0;
    }

    static JSONObject json(Object... fields) {
        JSONObject json = new JSONObject();
        try {
            for (int i = 0; i < fields.length; i += 2) json.put((String) fields[i], fields[i + 1]);
            return json;
        } catch (JSONException impossible) {
            throw new IllegalArgumentException(impossible);
        }
    }

    private static final class TrackLookup {
        final String key, id;
        JSONArray audio = NO_TRACKS, subtitles = NO_TRACKS;
        boolean loading;
        Runnable cancel;

        TrackLookup(String key, String id) {
            this.key = key;
            this.id = id;
        }
    }

    private static final class CaptionReload {
        final String id;
        Runnable cancel;

        CaptionReload(String id) { this.id = id; }
    }

    private final class Entry {
        final JSONObject item;
        final String key, mode, planItem;
        final int flags;
        final Resolver.VideoRange range;
        final SponsorRanges.Play sponsorPlay = new SponsorRanges.Play();
        String sourceId = Long.toString(++serial);
        String announcedQualityNotice = "";
        PlaybackCache.Result media;
        Format videoInput;
        private long liveStartUs, lastLiveUs;
        private int liveFramesSeen;
        private volatile double liveFps;
        long startMs, pendingSeek = -1, seekTarget, nextCacheCheck, started, stallStarted, loggedMetrics, frameSurface;
        Uri rejectedUri;
        Runnable cancelResolve, cancelSponsor;
        JSONArray lateSegments;
        JSONArray videoOptions = NO_TRACKS;
        int resolveGeneration;
        boolean resolving, cached, finished, failed, wasTunneled, ready, seeking, pausedAtEnd, liveSuspended;
        boolean alignmentRequested, preparedRejected, sponsorPending, liveRtsp, youtubeLive;
        boolean liveReloadOnPlay, liveRefreshed, tunnelRejected;
        Boolean resolvedYoutubeLive;

        Entry(JSONObject item, String mode, Resolver.VideoRange range) {
            this.item = item;
            this.key = item.optString("key");
            this.mode = mode;
            this.range = range;
            planItem = item.toString();
            flags = nativeEntryFlags(planItem);
            youtubeLive = youtube() && item.optBoolean("youtube_live");
        }

        // A capped or SDR-only reload can use a smaller extractor response.
        // Retain earlier choices for this clip without another network request.
        void learnVideoOptions(JSONArray offers) {
            if (offers == null || offers.length() == 0) return;
            for (int i = 0; i < videoOptions.length(); i++) {
                JSONObject previous = videoOptions.optJSONObject(i);
                boolean found = false;
                for (int j = 0; j < offers.length(); j++) {
                    JSONObject option = offers.optJSONObject(j);
                    if (option.optInt("height") == previous.optInt("height")
                            && option.optDouble("fps") == previous.optDouble("fps")
                            && option.optBoolean("hdr") == previous.optBoolean("hdr")) {
                        found = true;
                        break;
                    }
                }
                if (!found) offers.put(previous);
            }
            videoOptions = offers;
        }

        // Called on the playback looper. Only publish a complete sample to the UI.
        void sampleLiveFrame(long pts) {
            if (liveFramesSeen == 0 || pts <= lastLiveUs || pts - lastLiveUs > 1_000_000) {
                liveStartUs = pts;
                liveFramesSeen = 0;
            } else if (pts - liveStartUs >= 2_000_000) {
                liveFps = Math.round(liveFramesSeen * 10_000_000d / (pts - liveStartUs)) / 10d;
                liveStartUs = pts;
                liveFramesSeen = 0;
            }
            lastLiveUs = pts;
            liveFramesSeen++;
        }

        boolean local() { return (flags & LOCAL) != 0; }
        boolean live() { return youtubeLive || (flags & LIVE) != 0; }
        boolean youtubeLive() { return youtubeLive; }
        boolean youtube() { return (flags & YOUTUBE) != 0; }

        long duration() {
            return media != null && media.durationMs > 0 ? media.durationMs : ms(item.optDouble("duration", 0));
        }
    }

    private static final class VideoSurface extends SurfaceView {
        private int codedWidth, codedHeight;
        private double aspect;

        VideoSurface(Context context) { super(context); }

        void size(VideoSize size) {
            // SurfaceFlinger reports the UI mode on some TVs even though their video
            // plane accepts 4K. Keep both the coded buffer size and display aspect.
            if (codedWidth != size.width || codedHeight != size.height) {
                codedWidth = size.width;
                codedHeight = size.height;
                getHolder().setFixedSize(codedWidth, codedHeight);
            }
            double ratio = size.width * (double) size.pixelWidthHeightRatio / size.height;
            if (ratio > 0 && Math.abs(ratio - aspect) > 0.0001) {
                aspect = ratio;
                requestLayout();
            }
        }

        @Override protected void onMeasure(int widthSpec, int heightSpec) {
            int width = View.MeasureSpec.getSize(widthSpec), height = View.MeasureSpec.getSize(heightSpec);
            if (aspect > 0 && width > 0 && height > 0) {
                if (width > height * aspect) width = (int) Math.round(height * aspect);
                else height = (int) Math.round(width / aspect);
            }
            setMeasuredDimension(width, height);
        }
    }
}

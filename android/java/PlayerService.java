package org.lineup.tv;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ApplicationInfo;
import android.graphics.Bitmap;
import android.media.MediaMetadata;
import android.media.session.MediaSession;
import android.media.session.PlaybackState;
import android.net.Uri;
import android.os.Binder;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.os.SystemClock;
import android.util.Log;
import android.view.Display;
import android.view.SurfaceView;
import android.widget.FrameLayout;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.File;
import java.util.Arrays;
import java.util.Objects;
import java.util.function.Consumer;
import java.util.regex.Pattern;

import static org.lineup.tv.Bridge.object;

/** Keeps the player, playlist and resolver alive across Activity recreation. */
public final class PlayerService extends Service implements Engine.Host {
    private static final String CHANNEL = "playback";
    private static final String PLAYBACK_LOG = "LineUpPlayback";
    private static final String WARM_YOUTUBE = "warm_youtube";
    private static final long ACTIVE_TICK_MS = 1_000;
    private static final long PAUSED_TICK_MS = 4_000;
    private static final long RESOLVER_IDLE_MS = 3_000;
    private static final long SESSION_DRIFT_MS = 1_000;
    private static final long SCREEN_OFF_GRACE_MS = 1_000;
    private static final long SESSION_ACTIONS = PlaybackState.ACTION_PLAY | PlaybackState.ACTION_PAUSE
            | PlaybackState.ACTION_PLAY_PAUSE | PlaybackState.ACTION_STOP | PlaybackState.ACTION_SKIP_TO_NEXT
            | PlaybackState.ACTION_SKIP_TO_PREVIOUS;
    private static final byte[] NO_IMAGE = new byte[0];
    private static final Pattern FIXTURE_NAME = Pattern.compile("[A-Za-z0-9_-]+\\.(webm|mp4)");
    private static final Pattern YOUTUBE_ID = Pattern.compile("[A-Za-z0-9_-]{11}");
    private final Handler ui = new Handler(Looper.getMainLooper());
    final class Local extends Binder { PlayerService get() { return PlayerService.this; } }
    private final Local local = new Local();
    private final Runnable clock = this::tick;
    private final Runnable prewarm = this::prewarm;
    private final Runnable standbyTimeout = this::finishStandbyCheck;
    private enum Standby { NONE, WAITING_FOR_SCREEN_OFF, SUSPENDED }
    // A renderer hold is not a queue pause: releasing it must not issue a Play command.
    private Standby standby = Standby.NONE;
    private final BroadcastReceiver screen = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            screenOff = Intent.ACTION_SCREEN_OFF.equals(intent.getAction());
            reportScreenPower();
            videoOutputChanged();
        }
    };
    private PowerManager power;
    private boolean television, screenOff;
    private MediaSession media;
    private Engine engine;
    private Resolver resolver;
    private Preview preview;
    private Bridge bridge;
    private PlayerRequests requests;
    private PhotoPresentation photos;
    private LiveStill still;
    private final SceneFrames scenes = new SceneFrames();
    private JSONObject model;
    private Runnable cancelImport;
    private int cachePercent = -1;
    private long cacheGiB;
    private Boolean cacheAudio;
    private File fixtureDir;
    private File screenshotsDir;
    FrameLayout root;
    private PlayerActivity activity;
    private Overlay overlay;
    private Bitmap qr;
    private String url, notice;
    private JSONObject plan = new JSONObject();
    private JSONObject device;
    private int clientCount;
    private int generation;
    private boolean running;
    private boolean playRequested;
    private boolean importing;
    private boolean warmScheduled;
    private boolean warmRequested;
    private boolean initialized;
    private long nextTick;
    private long createdAt, firstPlanAt;
    private boolean firstResolve = true;
    private int sessionState = -1;
    private String sessionKey = "", sessionTitle;
    private long sessionDuration, sessionPosition, sessionUpdatedAt;
    private boolean sessionPlaying, sessionActive, sessionLive, keepScreenOn;

    @Override public void onCreate() {
        super.onCreate();
        createdAt = SystemClock.elapsedRealtime();
        getSystemService(NotificationManager.class).createNotificationChannel(
                new NotificationChannel(CHANNEL, "Playback", NotificationManager.IMPORTANCE_LOW));
        media = new MediaSession(this, "LineUp");
        media.setCallback(new MediaSession.Callback() {
            @Override public void onPlay() { action("resume"); }
            @Override public void onPause() { action("pause"); }
            @Override public void onStop() { action("stop"); }
            @Override public void onSkipToNext() { action("next"); }
            @Override public void onSkipToPrevious() { action("previous"); }
            @Override public void onSeekTo(long ms) {
                if (!sessionLive) event(object("op", "seek", "position", ms / 1000.0));
            }
        });
        PendingIntent open = PendingIntent.getActivity(this, 0, new Intent(this, PlayerActivity.class), PendingIntent.FLAG_IMMUTABLE);
        PendingIntent exit = PendingIntent.getService(this, 1, new Intent(this, PlayerService.class).setAction("exit"), PendingIntent.FLAG_IMMUTABLE);
        startForeground(1, new Notification.Builder(this, CHANNEL).setSmallIcon(R.drawable.lineup)
                .setContentTitle("LineUp").setContentIntent(open).setOngoing(true)
                .setStyle(new Notification.MediaStyle().setMediaSession(media.getSessionToken()))
                .addAction(new Notification.Action.Builder(null, "Quit", exit).build()).build());
        media.setSessionActivity(open);
        root = new FrameLayout(this);
        fixtureDir = new File(getFilesDir(), "fixtures");
        boolean screenshotBuild = "org.lineup.screenshots".equals(getPackageName());
        if (screenshotBuild && (getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0) {
            // Latch the mode for this service: losing a local file must never allow an upstream load.
            File dir = new File(getFilesDir(), "screenshots");
            if (dir.isDirectory()) screenshotsDir = dir;
        }
        running = true;
        bridge = new Bridge(this);
        // Tunneled playback can bypass the compositor used by adb screencap.
        engine = new Engine(this, root, this, !screenshotBuild);
        requests = new PlayerRequests(bridge);
        still = new LiveStill(root, () -> {
            if (running && overlay != null) overlay.stillChanged();
        });
        photos = new PhotoPresentation(this, root, screenshotsDir == null, this::event);
        television = PlayerActivity.isTelevision(this);
        if (television) {
            power = getSystemService(PowerManager.class);
            IntentFilter filter = new IntentFilter(Intent.ACTION_SCREEN_OFF);
            filter.addAction(Intent.ACTION_SCREEN_ON);
            registerReceiver(screen, filter);
        }
        bridge.start();
        Log.i(PLAYBACK_LOG, "service-ready elapsedMs=" + (SystemClock.elapsedRealtime() - createdAt));
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && "exit".equals(intent.getAction())) {
            action("stop");
            stopSelf();
        }
        return START_NOT_STICKY;
    }
    @Override public IBinder onBind(Intent intent) { return local; }

    void attach(Overlay view, PlayerActivity activity) {
        this.activity = activity;
        overlay = view;
        view.liveStill(still);
        if (url != null) view.address(url, qr, device);
        view.clientCount(clientCount);
        if (model != null) view.model(model);
        photos.setForeground(activity.playbackVisible());
        videoOutputChanged();
        updateOverlay(view, engine.status());
        if (notice != null) view.message(notice);
    }

    void detach(Overlay view) {
        if (overlay != view) return;
        boolean leaving = activity.leavingPlayback();
        videoOutputChanged();
        activity = null;
        overlay = null;
        if (!running) return;
        foregroundPhotos(false);
        if (current() == null) return;
        if (leaving || !television || !engine.videoPlayRequested()) {
            pauseForBackground();
        } else if (standby == Standby.NONE) {
            // Philips can stop the Activity before either power callback arrives. Freeze the
            // cursor now, but pause the queue only if this turns out to be an ordinary exit.
            holdForStandby(Standby.WAITING_FOR_SCREEN_OFF);
        }
    }

    File[] scanFixtures() {
        // Device tests push files through run-as; there is no remote file API.
        if ((getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) == 0) return null;
        File[] files = fixtureDir.listFiles(file -> file.isFile() && FIXTURE_NAME.matcher(file.getName()).matches());
        if (files != null) Arrays.sort(files);
        return files;
    }

    void address(String url, Bitmap qr, JSONObject device, File[] fixtures) {
        if (this.url == null) Log.i(PLAYBACK_LOG, "controller-ready elapsedMs=" + (SystemClock.elapsedRealtime() - createdAt));
        this.url = url;
        this.qr = qr;
        this.device = device;
        if (overlay != null) overlay.address(url, qr, device);
        if (television) {
            screenOff = !power.isInteractive();
            reportScreenPower();
        }
        engine.reportDisplay();
        Log.i("LineUp", "Controller " + url);
        if (fixtures != null) {
            for (File file : fixtures) {
                String name = file.getName();
                event(object("op", "fixture", "id", "local:" + name, "title", name));
            }
        }
    }
    void message(String text) {
        notice = text;
        if (overlay != null) overlay.message(text);
    }
    void foreground(PlayerActivity source) {
        if (activity != source) return;
        foregroundPhotos(source.playbackVisible());
        if (!source.playbackVisible() && source.leavingPlayback() && standby != Standby.NONE) {
            pauseForBackground();
        } else videoOutputChanged();
    }

    private void foregroundPhotos(boolean visible) {
        photos.setForeground(visible);
        if (!visible && photos.active() && !photos.status().optBoolean("paused")) {
            event(object("op", "photo", "action", "pause"));
        }
    }

    private void reportScreenPower() {
        // A paused or idle player can still be on an awake TV.
        bridge.submit(object("op", "tick", "screen_off", screenOff));
    }

    @Override public void videoOutputChanged() {
        if (!running || !television) return;
        int display = engine.displayState();
        boolean interactive = power.isInteractive();
        if (screenOff || !interactive || display == Display.STATE_OFF
                || display == Display.STATE_DOZE || display == Display.STATE_DOZE_SUSPEND) {
            if (standby != Standby.SUSPENDED && engine.videoPlayRequested()
                    && (standby == Standby.WAITING_FOR_SCREEN_OFF
                        || activity != null && !activity.leavingPlayback())) {
                holdForStandby(Standby.SUSPENDED);
            }
        } else if (standby == Standby.SUSPENDED && display == Display.STATE_ON && activity != null
                && activity.playbackVisible() && !activity.leavingPlayback() && activity.hasWindowFocus()
                && engine.videoSurfaceReady()) {
            Log.i(PLAYBACK_LOG, "standby-output-ready");
            clearStandby();
            publishPlayback();
        }
    }

    @Override public boolean deferVideoFocusLoss() {
        if (!television || !engine.videoPlayRequested()) return false;
        if (standby != Standby.NONE) return true;
        if (activity == null || activity.leavingPlayback()) return false;
        // An OEM can revoke audio focus before dispatching screen-off or pausing the Activity.
        videoOutputChanged();
        if (standby == Standby.NONE) holdForStandby(Standby.WAITING_FOR_SCREEN_OFF);
        return true;
    }

    private void holdForStandby(Standby state) {
        standby = state;
        engine.setStandbyPaused(true);
        publishPlayback();
        if (state == Standby.WAITING_FOR_SCREEN_OFF) ui.postDelayed(standbyTimeout, SCREEN_OFF_GRACE_MS);
        else {
            ui.removeCallbacks(standbyTimeout);
            Log.i(PLAYBACK_LOG, "standby-suspended");
            bridge.submit(object("op", "checkpoint"));
        }
    }

    private void finishStandbyCheck() {
        videoOutputChanged();
        if (standby == Standby.WAITING_FOR_SCREEN_OFF) pauseForBackground();
    }

    private void clearStandby() {
        if (standby == Standby.NONE) return;
        standby = Standby.NONE;
        ui.removeCallbacks(standbyTimeout);
        engine.setStandbyPaused(false);
    }

    private void pauseForBackground() {
        // Set the pause intent before lifting any temporary hold, so the renderer stays frozen.
        boolean paused = engine.pauseForBackground();
        clearStandby();
        if (paused) playRequested = false;
        publishPlayback();
        bridge.submit(object("op", paused ? "pause" : "checkpoint"));
    }

    private void publishPlayback() {
        JSONObject status = engine.status();
        report(status);
        refresh(status, true, false);
    }

    private void action(String op) {
        if (photos != null && photos.active() && photos.control(op)) return;
        event(object("op", op));
    }
    @Override public void event(JSONObject command) {
        if (!running) return;
        String op = command.optString("op");
        if ("failure".equals(op)) {
            JSONObject item = current();
            if (item != null && item.optString("key").equals(command.optString("key"))) {
                playRequested = false;
                clearStandby();
                report(engine.status());
            }
            message(command.optString("error", "Playback failed"));
        }
        switch (op) {
            case "next": case "previous":
                checkpointStep(command);
                break;
            case "pause": case "stop": case "mode": case "ended":
                if (current() != null) report(engine.status());
                break;
        }
        bridge.submit(command);
    }

    void checkpointStep(JSONObject command) {
        String op = command.optString("op");
        if (!"next".equals(op) && !"previous".equals(op)) return;
        // Keep the sample with its command instead of relying on a separate tick.
        try { command.put("_step_checkpoint", engine.stepCheckpoint()); }
        catch (JSONException impossible) { throw new AssertionError(impossible); }
    }

    @Override public void tracksChanged() {
        // Media3 applies track overrides asynchronously. Report its actual choice after
        // the callback, not the old selection at command time or the next paused tick.
        if (running) scheduleTick(SystemClock.uptimeMillis());
    }

    private void scheduleTick(long at) {
        if (nextTick != 0 && nextTick <= at) return;
        if (nextTick != 0) ui.removeCallbacks(clock);
        nextTick = at;
        ui.postAtTime(clock, at);
    }

    private void tick() {
        nextTick = 0;
        if (!running) return;
        JSONObject status = engine.status();
        report(status);
        refresh(status, false, false);
    }

    private void refresh(JSONObject status, boolean prompt, boolean discontinuity) {
        boolean playing = status.optBoolean("playing");
        boolean loading = status.optBoolean("loading");
        String key = status.optString("key");
        JSONObject item = current();
        boolean youtubeLive = status.optBoolean("youtube_live",
                item != null && key.equals(item.optString("key")) && item.optBoolean("youtube_live"));
        if (photos.active()) {
            JSONObject photo = photos.status();
            updateSession(photo, "slide:" + photo.optLong("token"), photo.optBoolean("playing"),
                    photo.optBoolean("loading"), discontinuity, false);
        } else {
            updateSession(status, key, playing, loading, discontinuity, youtubeLive);
            if (youtubeLive && sessionDuration != 0) updateMetadata(item, true);
        }
        if (overlay != null) updateOverlay(overlay, status);
        JSONObject settings = plan.optJSONObject("settings");
        boolean showScenes = !photos.active() && !youtubeLive && item != null && "audio".equals(plan.optString("mode"))
                && settings != null && !"artwork".equals(settings.optString("scenes"));
        scenes.update(overlay, showScenes ? item.optString("id") : null, status.optDouble("position", 0));

        if (key.isEmpty() && !photos.active()) {
            if (nextTick != 0) ui.removeCallbacks(clock);
            nextTick = 0;
        } else {
            long at = SystemClock.uptimeMillis()
                    + (prompt || standby == Standby.NONE && playRequested || playing || loading
                    || photos.active() && sessionPlaying ? ACTIVE_TICK_MS : PAUSED_TICK_MS);
            scheduleTick(at);
        }
        if (key.isEmpty()) scheduleWarm();
    }

    private void updateOverlay(Overlay view, JSONObject status) {
        String code = status.optString("quality_notice");
        boolean pending = activity.playbackVisible() && engine.qualityNoticePending(code);
        if (view.update(status, plan, playRequested, engine.videoOptions(), pending)) {
            engine.qualityNoticeShown(code);
        }
    }

    private void updateSession(JSONObject status, String key, boolean playing, boolean loading, boolean discontinuity,
                               boolean youtubeLive) {
        int state = loading ? PlaybackState.STATE_BUFFERING : playing ? PlaybackState.STATE_PLAYING
                : key.isEmpty() ? PlaybackState.STATE_STOPPED : PlaybackState.STATE_PAUSED;
        long position = youtubeLive ? PlaybackState.PLAYBACK_POSITION_UNKNOWN
                : (long) (status.optDouble("position", 0) * 1000);
        long now = SystemClock.elapsedRealtime();
        // Controllers extrapolate from the timestamp and speed. Only reset their clock
        // on a discontinuity or state change, not on every web telemetry tick.
        long expected = sessionPosition + (sessionPlaying ? now - sessionUpdatedAt : 0);
        if (state != sessionState || !key.equals(sessionKey) || discontinuity || youtubeLive != sessionLive
                || !youtubeLive && Math.abs(position - expected) > (playing ? SESSION_DRIFT_MS : 0)) {
            sessionState = state;
            sessionKey = key;
            sessionPlaying = playing;
            sessionLive = youtubeLive;
            sessionPosition = position;
            sessionUpdatedAt = now;
            media.setPlaybackState(new PlaybackState.Builder().setState(state, position, playing ? 1f : 0f, now)
                    .setActions(SESSION_ACTIONS | (youtubeLive ? 0 : PlaybackState.ACTION_SEEK_TO)).build());
        }
        boolean active = state != PlaybackState.STATE_STOPPED;
        if (sessionActive != active) {
            sessionActive = active;
            media.setActive(active);
        }
        boolean keep = photos.active() && !photos.status().optBoolean("paused")
                || playRequested && "video".equals(plan.optString("mode")) && (playing || loading);
        if (keepScreenOn != keep) {
            keepScreenOn = keep;
            root.setKeepScreenOn(keep);
        }
    }

    private void updateMetadata(JSONObject item, boolean youtubeLive) {
        String title = item == null ? null : item.optString("title");
        long duration = item == null || youtubeLive ? 0 : (long) (1000 * item.optDouble("duration", 0));
        if (Objects.equals(sessionTitle, title) && sessionDuration == duration) return;
        sessionTitle = title;
        sessionDuration = duration;
        media.setMetadata(title == null ? null : new MediaMetadata.Builder()
                .putString(MediaMetadata.METADATA_KEY_TITLE, title)
                .putLong(MediaMetadata.METADATA_KEY_DURATION, duration).build());
    }

    private void report(JSONObject status) {
        if (!status.optString("key").isEmpty()) {
            try { status.put("op", "tick"); } catch (JSONException impossible) { throw new AssertionError(impossible); }
            bridge.submit(status);
        }
    }

    private JSONObject current() { return plan.optJSONObject("current"); }

    private static boolean presenting(JSONObject state) {
        return state != null && state.optBoolean("active");
    }

    private void updateResolverWarm(JSONObject incoming, JSONObject photo, JSONObject presentation, boolean startingImport) {
        if (presenting(photo) || presenting(presentation)
                || incoming != null && presenting(incoming.optJSONObject("presentation"))) {
            leaveResolverIdle(true);
            return;
        }
        if (incoming == null) return;
        JSONObject item = incoming.optJSONObject("current");
        if (item != null) {
            // A YouTube request can use an extractor whose speculative startup already began.
            leaveResolverIdle(item.optString("id").startsWith("local:")
                    || !item.isNull("provider") && !"youtube".equals(item.optString("provider")));
        } else if (!incoming.optBoolean(WARM_YOUTUBE, true)) {
            leaveResolverIdle(true);
        } else if (!initialized && incoming.optBoolean(WARM_YOUTUBE) && !importing && !startingImport && !photos.active()) {
            // The restored selection is not armed. Start only the extractor alongside UI
            // setup; resolving the item is still deferred until Play.
            requestWarm();
            Log.i(PLAYBACK_LOG, "resolver-warm reason=startup elapsedMs=" + (SystemClock.elapsedRealtime() - createdAt));
        }
    }

    void effect(JSONObject effects) {
        if (effects.has("rpc")) {
            requests.handle(effects.optJSONObject("rpc"), this, engine, overlay, plan);
            return;
        }
        if (effects.has("source")) {
            requests.resolved(effects.optJSONObject("source"));
            return;
        }
        if (effects.has("clientCount")) {
            clientCount = effects.optInt("clientCount");
            if (overlay != null) overlay.clientCount(clientCount);
            return;
        }
        if (effects.has("still")) {
            JSONObject image = effects.optJSONObject("still");
            if (current() != null && current().optString("key").equals(image.optString("key"))
                    && image.has("path") && !photos.active()) {
                generation++;
                still.show(image);
            }
            return;
        }
        JSONObject incoming = effects.optJSONObject("plan");
        JSONObject photo = effects.optJSONObject("photo");
        JSONObject presentation = effects.optJSONObject("presentation");
        JSONObject importRequest = effects.optJSONObject("import");
        updateResolverWarm(incoming, photo, presentation, importRequest != null);
        if (effects.has("model")) {
            model = effects.optJSONObject("model");
            if (overlay != null) overlay.model(model);
        }
        if (effects.has("cancelImport") && cancelImport != null) {
            cancelImport.run();
            cancelImport = null;
            importing = false;
        }
        if (effects.has("error")) message(effects.optString("error"));
        if (importRequest != null) importList(importRequest);
        if (effects.has("capture")) capture();
        JSONObject transport = effects.optJSONObject("transport");
        boolean playbackActivity = effects.optBoolean("playbackActivity");
        // Test actual playback before applying the command: video can be waiting for its surface
        // while backgrounded even when playback is still wanted.
        boolean activatePlayback = playbackActivity && "video".equals((incoming == null ? plan : incoming).optString("mode"))
                && PlayerActivity.canActivateFromBackground(this, activity) && !engine.status().optBoolean("playing");
        String op = transport == null ? "" : transport.optString("op");
        boolean interaction = transport != null && !transport.optBoolean("automatic");
        boolean refresh = (interaction && !"subtitles".equals(op)) || effects.has("photo") || effects.has("presentation");
        boolean restart = false;
        boolean modeChanged = false;
        JSONObject video = photo == null ? null : photo.optJSONObject("video");
        boolean releaseClip = photo != null && (video == null || video.optBoolean("muted"));
        if (releaseClip) photos.apply(photo);
        if (incoming != null) {
            boolean initial = !initialized;
            initialized = true;
            JSONObject previous = current();
            String previousMode = plan.optString("mode");
            boolean rangeChanged = plan.optBoolean("prefer_sdr") != incoming.optBoolean("prefer_sdr");
            plan = incoming;
            configureCache();
            still.settings(plan.optJSONObject("settings"));
            JSONObject settings = plan.optJSONObject("settings");
            photos.setBoost(settings != null && settings.optBoolean("slideshow_audio_boost"));
            photos.setVolume(plan.optInt("volume", 100));
            modeChanged = !initial && !previousMode.equals(plan.optString("mode"));
            JSONObject item = current();
            playRequested = plan.optBoolean("play");
            restart = plan.optBoolean("restart");
            String was = previous == null ? "" : previous.optString("key");
            String key = item == null ? "" : item.optString("key");
            boolean local = item != null && item.optString("id").startsWith("local:");
            boolean fpsChanged = previous != null && item != null
                    && previous.optBoolean("prefer_fps") != item.optBoolean("prefer_fps");
            if (!was.equals(key) || restart || fpsChanged
                    || rangeChanged && item != null && !local && "video".equals(plan.optString("mode"))) {
                generation++;
                notice = null;
                still.clear();
            }
            if (item != null && firstPlanAt == 0) {
                firstPlanAt = SystemClock.elapsedRealtime();
                Log.i(PLAYBACK_LOG, "cold-plan elapsedMs=" + (firstPlanAt - createdAt)
                        + " source=" + (local ? "local" : item.optString("provider", "youtube"))
                        + " audio=" + "audio".equals(plan.optString("mode")));
            }
            if (initial || previous != null || item != null) {
                updateMetadata(item, item != null && item.optBoolean("youtube_live"));
                engine.plan(plan);
                refresh = true;
            } else refresh = true;
        }
        if (transport != null) {
            switch (op) {
                case "stop":
                    generation++;
                    notice = null;
                    still.clear();
                    plan.remove("current");
                    plan.remove("next");
                    try { plan.put("play", false); } catch (JSONException impossible) { throw new AssertionError(impossible); }
                    updateMetadata(null, false);
                    playRequested = false;
                    break;
                case "pause": playRequested = false; break;
                case "resume": playRequested = current() != null; break;
                case "toggle": playRequested = current() != null && !playRequested; break;
            }
            if (op.equals("volume")) {
                photos.setVolume(transport.optInt("volume"));
                try { plan.put("volume", transport.optInt("volume")); }
                catch (JSONException impossible) { throw new AssertionError(impossible); }
            }
            engine.transport(transport);
        }
        if (standby != Standby.NONE && (!engine.videoPlayRequested()
                || standby == Standby.WAITING_FOR_SCREEN_OFF && playbackActivity)) {
            clearStandby();
        }
        if (presentation != null) {
            try { plan.put("presentation", presentation); }
            catch (JSONException impossible) { throw new AssertionError(impossible); }
        }
        // PhotoPresentation checks its own slide token. A prefetch for the next
        // slide also emits a photo effect and must not cancel the current preview.
        if (photo != null && !releaseClip) photos.apply(photo);
        if (refresh) refresh(engine.status(), true, restart || ("seek".equals(op) && current() != null));
        if (overlay != null && (playbackActivity || interaction || modeChanged)) overlay.interact();
        if (playbackActivity && (photos.active() || playRequested && "video".equals(plan.optString("mode")))) {
            PlayerActivity.onExplicitVideoPlayback(this, activity, activatePlayback
                    || photos.active() && PlayerActivity.canActivateFromBackground(this, activity));
        }
    }

    private void configureCache() {
        JSONObject settings = plan.optJSONObject("settings");
        if (settings == null) return;
        int percent = settings.optInt("cache_percent", 20);
        long gib = settings.optLong("cache_gib");
        if (cachePercent != percent || cacheGiB != gib) {
            cachePercent = percent;
            cacheGiB = gib;
            engine.playbackCache().configure(percent, gib);
        }
        boolean audio = "audio".equals(plan.optString("mode"));
        if (cacheAudio == null || cacheAudio != audio) {
            cacheAudio = audio;
            engine.playbackCache().setReporter(audio, this::event);
        }
    }

    private void capture() {
        Overlay view = overlay;
        if (view == null || !root.isAttachedToWindow()) { Bridge.image(NO_IMAGE); return; }
        int request = generation;
        boolean protecting = view.isProtecting();
        boolean presenting = photos.active();
        SurfaceView surface = null;
        JSONObject item = null;
        if (!protecting) {
            JSONObject status = engine.status();
            JSONObject candidate = current();
            if (candidate != null && candidate.optString("key").equals(status.optString("key"))) {
                item = candidate;
                if (!status.optBoolean("loading") && "video".equals(plan.optString("mode"))) surface = engine.surface();
            }
        }
        if (preview == null) preview = new Preview(this);
        Consumer<byte[]> done = bytes -> {
            if (running) Bridge.image(overlay == view && view.isProtecting() == protecting
                    && presenting == photos.active() && (presenting || generation == request) ? bytes : NO_IMAGE);
        };
        preview.unavailableLabel(view.unavailableLabel());
        if (!protecting && presenting) photos.capture(preview, done);
        else if (!protecting && still.active()) preview.capture(null, root, false, null, done);
        else preview.capture(surface, root, surface != null && engine.tunneled(), item, done);
    }

    @Override public Runnable tracks(String id, Consumer<JSONObject> done) {
        return resolver().tracks(id, done);
    }

    @Override public Runnable sponsor(String id, double duration, Consumer<JSONArray> done) {
        return resolver().sponsor(id, duration, done);
    }

    @Override public Runnable resolve(JSONObject item, String mode, Resolver.VideoRange range, boolean next,
                                      Consumer<JSONObject> done) {
        String id = item.optString("id");
        String provider = item.optString("provider");
        File screenshotFile;
        if (screenshotsDir != null) {
            String extension = "audio".equals(mode) ? ".m4a" : "video".equals(mode) ? ".mp4" : null;
            screenshotFile = extension != null && (provider.isEmpty() || "youtube".equals(provider))
                    && YOUTUBE_ID.matcher(id).matches() ? new File(screenshotsDir, id + extension) : null;
            if (screenshotFile == null || !screenshotFile.isFile()) {
                done.accept(object("errorKind", "unavailable",
                        "error", "Screenshot playback requires the matching private .m4a in Audio mode or .mp4 in Video mode."));
                return () -> {};
            }
        } else {
            screenshotFile = null;
            if ("immich".equals(provider) || "live".equals(provider)) return requests.external(item, done);
        }
        boolean cold = !next && firstResolve;
        if (cold) firstResolve = false;
        long start = cold ? SystemClock.elapsedRealtime() : 0;
        if (id.startsWith("local:")) {
            String name = id.substring(6);
            File file = new File(fixtureDir, name);
            JSONObject result;
            if (!file.getName().equals(name) || !file.isFile()) {
                result = object("error", "Test file unavailable");
            } else {
                String uri = Uri.fromFile(file).toString();
                result = object("id", id, "title", item.optString("title"), "video", uri, "audio", "audio".equals(mode) ? uri : "");
            }
            if (cold) logResolve(start, true, result);
            done.accept(result);
            return () -> {};
        }
        return resolver().resolve(item, mode, range, next, result -> {
            if (!running) return;
            // Keep the real metadata and storyboard, but give Media3 no upstream URI
            // or cache fallback in private-file mode (even when metadata lookup fails).
            JSONObject source = screenshotFile == null ? result : object(
                    mode, Uri.fromFile(screenshotFile).toString(),
                    "duration", result.opt("duration"),
                    "segments", result.opt("segments"),
                    "segmentsPending", result.opt("segmentsPending"));
            if (cold) logResolve(start, screenshotFile != null, source);
            JSONObject selected = current();
            if (!next && selected != null && selected.optString("key").equals(item.optString("key"))) {
                // A cache hit needs no extractor and can lead straight into decoder startup.
                leaveResolverIdle(true);
            }
            boolean live = source.optBoolean("live");
            if (!result.optBoolean("live")) scenes.remember(id, result.optJSONObject("storyboard"));
            done.accept(source);
            if (!source.has("error") && selected != null && selected.optString("key").equals(item.optString("key"))
                    && (live || selected.optBoolean("youtube_live"))) scheduleTick(SystemClock.uptimeMillis());
            if (!result.has("error")) event(object("op", "metadata", "id", id,
                    "title", result.optString("title"), "duration", result.optDouble("duration", 0),
                    "channel", result.opt("channel"), "thumbnail", result.opt("thumbnail"),
                    "upload_date", result.opt("upload_date"), "view_count", result.opt("view_count"),
                    "like_count", result.opt("like_count"), "dislike_count", result.opt("dislike_count")));
        });
    }

    @Override public void reject(String id, Uri uri, int status) {
        if (resolver != null) resolver.reject(id, uri, status);
    }

    private void logResolve(long start, boolean local, JSONObject result) {
        long now = SystemClock.elapsedRealtime();
        Log.i(PLAYBACK_LOG, "cold-source source=" + (local ? "local" : "youtube")
                + " resolveMs=" + (now - start) + " planMs=" + (now - firstPlanAt)
                + " elapsedMs=" + (now - createdAt) + " success=" + !result.has("error"));
    }

    void prime() {
        if (!warmRequested && canWarm()) {
            leaveResolverIdle(false);
            requestWarm();
        }
    }

    Resolver resolver() {
        if (resolver == null) resolver = new Resolver(this);
        return resolver;
    }

    void preload(JSONObject item, String mode, Resolver.VideoRange range) {
        if (screenshotsDir == null && item != null && !item.optBoolean("youtube_live")) {
            resolver().preload(item, mode, range);
        }
    }

    private boolean canWarm() {
        // A paused *loaded* source can retain its decoder, unlike an unarmed saved selection.
        return screenshotsDir == null && running && initialized && current() == null && !importing && !photos.active()
                && !presenting(plan.optJSONObject("presentation")) && plan.optBoolean(WARM_YOUTUBE, true);
    }

    private void scheduleWarm() {
        if (!warmScheduled && !warmRequested && canWarm()) {
            warmScheduled = true;
            ui.postDelayed(prewarm, RESOLVER_IDLE_MS);
        }
    }

    private void prewarm() {
        warmScheduled = false;
        if (!warmRequested && canWarm()) requestWarm();
    }

    private void requestWarm() {
        warmRequested = true;
        resolver().warm();
    }

    private void leaveResolverIdle(boolean cancelSpeculation) {
        if (warmScheduled) {
            ui.removeCallbacks(prewarm);
            warmScheduled = false;
        }
        if (cancelSpeculation && warmRequested) {
            resolver.suspendWarm();
            warmRequested = false;
        }
    }

    private void importList(JSONObject request) {
        importing = true;
        leaveResolverIdle(false);
        cancelImport = resolver().playlist(request.optString("id"), result -> {
            if (!running) return;
            cancelImport = null;
            importing = false;
            event(object("op", "imported", "playlist", request.opt("playlist"), "key", request.opt("key"),
                    "error", result.opt("error"), "owner", result.opt("owner"),
                    "title", result.optString("title"), "items", result.optJSONArray("items")));
            scheduleWarm();
        });
    }

    @Override public void onDestroy() {
        if (current() != null) report(engine.status());
        running = false;
        ui.removeCallbacks(clock);
        ui.removeCallbacks(prewarm);
        ui.removeCallbacks(standbyTimeout);
        if (television) unregisterReceiver(screen);
        bridge.close();
        photos.release();
        still.release();
        scenes.release();
        engine.release();
        if (resolver != null) resolver.close();
        if (preview != null) preview.release();
        media.release();
        super.onDestroy();
    }
}

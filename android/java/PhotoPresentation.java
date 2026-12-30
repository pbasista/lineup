package org.lineup.tv;

import android.content.Context;
import android.net.Uri;
import android.os.SystemClock;
import android.widget.FrameLayout;

import androidx.media3.common.util.UnstableApi;

import org.json.JSONArray;
import org.json.JSONObject;

import java.util.Arrays;
import java.util.Objects;
import java.util.function.Consumer;

import static org.lineup.tv.Bridge.object;

/** Main-thread presentation endpoint. The Rust actor owns slide order and the soundtrack queue. */
@UnstableApi
final class PhotoPresentation {
    private static final String[] NO_PATHS = new String[0];
    private static final byte[] NO_IMAGE = new byte[0];

    private final Context context;
    private final FrameLayout root;
    private final boolean allowVideo;
    private final int planeIndex;
    private final PhotoView still;
    private final Consumer<JSONObject> event;

    private long token, position, stillOffset, stillSince;
    private boolean active, foreground, paused, loading, reportedStill, stillReady, reportedClip, hadClip, clipFinished, released;
    private boolean muted, correctWhitePoint, boost;
    private int volume = 100;
    private String layout = "pan", caption = "";
    private Uri source;
    private PhotoClip clip;

    PhotoPresentation(Context context, FrameLayout root, boolean allowVideo, Consumer<JSONObject> event) {
        this.context = context;
        this.root = root;
        this.allowVideo = allowVideo;
        this.event = event;
        planeIndex = root.getChildCount();
        still = new PhotoView(context, this::photoDrawn);
    }

    void apply(JSONObject plan) {
        if (released) return;
        if (plan == null || !plan.optBoolean("active")) {
            if (!active) return;
            active = false;
            closeClip();
            source = null;
            caption = "";
            position = stillOffset = stillSince = 0;
            still.stop();
            root.removeView(still);
            return;
        }
        long incomingToken = plan.optLong("token");
        correctWhitePoint = plan.optBoolean("correct_white_point");
        boolean changed = !active || token != incomingToken;
        if (!active) root.addView(still, planeIndex, new FrameLayout.LayoutParams(-1, -1));
        token = incomingToken;
        active = true;
        layout = plan.optString("layout", "pan");
        caption = plan.optString("caption");
        paused = plan.optBoolean("paused");
        JSONObject video = plan.optJSONObject("video");
        String[] paths = paths(plan);
        loading = plan.optBoolean("loading");
        Uri uri = video == null || !allowVideo ? null : localVideo(video.optString("url"));
        boolean silent = video != null && video.optBoolean("muted");
        if (changed) {
            reportedStill = stillReady = hadClip = false;
            stillOffset = stillSince = 0;
        }
        if (changed || !Objects.equals(uri, source) || muted != silent) {
            closeClip();
            source = uri;
            muted = silent;
            reportedClip = clipFinished = false;
            position = video == null ? 0 : millis(video.optDouble("position", 0));
        }
        hadClip |= video != null && !loading;
        String baseLayout = plan.optString("base_layout", layout);
        still.slide(token, paths, paths(plan.optJSONObject("next")), baseLayout, baseLayout.equals(layout) ? "" : layout,
                Math.max(0, Math.min(600, plan.optInt("interval"))), loading, paused,
                plan.optBoolean("reduced_motion"), "fade".equals(plan.optString("transition")),
                plan.optBoolean("light"));
        syncClip();
        syncStillClock();
        if (video != null && uri == null && !loading && !clipFinished) {
            clipFinished = true;
            notifyActor("failed");
        } else if (video == null && !loading && paths.length == 0) photoDrawn(token, false);
    }

    boolean active() { return active; }

    JSONObject status() {
        boolean showing = clip != null && clip.showing();
        boolean waiting = loading || (source != null ? !showing && !clipFinished : !reportedStill && !hadClip);
        long current = clip != null ? clip.position() : source != null ? position
                : stillOffset + (stillSince == 0 ? 0 : SystemClock.elapsedRealtime() - stillSince);
        return object("active", active, "token", token, "layout", layout, "caption", caption,
                "paused", active && paused, "loading", active && waiting, "video", showing,
                "playing", active && (clip == null ? stillSince != 0 : clip.playing()), "position", current / 1000.0);
    }

    boolean control(String action) {
        if (!active) return false;
        if ("fit".equals(action) || "fill".equals(action))
            event.accept(object("op", "photo", "action", "layout", "layout", action));
        else event.accept(object("op", "photo", "action", action));
        return true;
    }

    void setForeground(boolean foreground) {
        if (released || this.foreground == foreground) return;
        this.foreground = foreground;
        if (!foreground) {
            stillReady = false;
            if (clip != null) {
                position = clip.position();
                notifyActor("position");
                closeClip();
            }
        }
        still.setForeground(foreground);
        syncClip();
        syncStillClock();
    }

    void setBoost(boolean enabled) {
        boost = enabled;
        if (clip != null) clip.setBoost(enabled && !muted);
    }

    void setVolume(int volume) {
        this.volume = Math.max(0, Math.min(100, volume));
        if (clip != null) clip.configure(foreground && !paused, "fill".equals(layout), this.volume);
    }

    void capture(Preview preview, Consumer<byte[]> done) {
        long serial = token;
        preview.capturePhoto(root, still, clip == null ? null : clip.previewSurface(),
                clip == null || !clip.showing(), bytes -> done.accept(active && token == serial ? bytes : NO_IMAGE));
    }

    void release() {
        released = true;
        active = false;
        closeClip();
        still.release();
        root.removeView(still);
    }

    private void syncClip() {
        if (!active || !foreground || loading || source == null || clipFinished) return;
        if (clip == null) {
            clip = new PhotoClip(context, root, still, muted, correctWhitePoint, this::clipEvent);
            clip.setBoost(boost && !muted);
            clip.start(source, position, !paused, "fill".equals(layout), volume);
        } else clip.configure(!paused, "fill".equals(layout), volume);
    }

    private void closeClip() {
        if (clip != null) {
            PhotoClip closing = clip;
            clip = null;
            still.clipVisible(false);
            closing.release();
        }
    }

    private void photoDrawn(long serial, boolean usable) {
        if (!active || serial != token || loading) return;
        if (usable && !stillReady) {
            stillReady = true;
            syncStillClock();
        }
        if (!hadClip && !reportedStill) {
            reportedStill = true;
            notifyActor(usable ? "displayed" : "failed");
        }
    }

    private void syncStillClock() {
        boolean advancing = active && foreground && !paused && !loading && source == null && stillReady;
        if (advancing && stillSince == 0) stillSince = SystemClock.elapsedRealtime();
        else if (!advancing && stillSince != 0) {
            stillOffset += SystemClock.elapsedRealtime() - stillSince;
            stillSince = 0;
        }
    }

    private void clipEvent(PhotoClip sender, String type) {
        if (clip != sender) return;
        if ("surface_lost".equals(type)) {
            still.clipVisible(false);
            return;
        }
        position = sender.position();
        if ("ready".equals(type)) {
            still.clipVisible(true);
            if (reportedClip) return;
            reportedClip = true;
        } else if ("ended".equals(type) || "failed".equals(type)) {
            clipFinished = true;
            closeClip();
        }
        notifyActor(type);
    }

    private void notifyActor(String type) {
        event.accept(object("op", "photo_event", "token", token, "event", type, "position", position / 1000.0));
    }

    private static long millis(double seconds) {
        return Double.isFinite(seconds) ? Math.max(0, (long) (seconds * 1000)) : 0;
    }

    private static Uri localVideo(String text) {
        Uri uri = Uri.parse(text);
        String path = uri.getPath();
        return "http".equals(uri.getScheme()) && "127.0.0.1".equals(uri.getHost()) && uri.getPort() > 0
                && uri.getUserInfo() == null && path != null && path.startsWith("/video/") ? uri : null;
    }

    private static String[] paths(JSONObject plan) {
        JSONArray json = plan == null ? null : plan.optJSONArray("paths");
        if (json == null || json.length() == 0) return NO_PATHS;
        String[] result = new String[Math.min(PhotoDecode.MAX_IMAGES, json.length())];
        int count = 0;
        for (int i = 0; i < result.length; ++i) {
            String path = json.optString(i, "");
            if (path.startsWith("/")) result[count++] = path;
        }
        return count == result.length ? result : Arrays.copyOf(result, count);
    }
}

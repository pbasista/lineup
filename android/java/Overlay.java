package org.lineup.tv;

import static org.lineup.tv.OverlayState.*;
import static org.lineup.tv.TvPaint.*;

import android.app.Activity;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.os.SystemClock;
import android.text.format.DateFormat;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.View;
import android.view.ViewGroup;
import android.widget.FrameLayout;
import java.text.SimpleDateFormat;
import java.util.Date;
import java.util.Locale;
import java.util.function.Consumer;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Non-animated controls above the independent video plane. Main thread only. */
final class Overlay {
    private static final int PLAYLISTS = 0, PREVIOUS = 1, BACK_TEN = 2, PLAY = 3, FORWARD_TEN = 4,
            NEXT = 5, MODE = 6, AUDIO_TRACK = 7, CAPTIONS = 8, CONNECT = 9, SETTINGS = 10,
            STOP = 11, UNDO = 12, STOP_MUSIC = 13, PHOTO_LAYOUT = 14, SEEK = 15;
    private static final int NONE = -1, SCENE_CELL = 20;
    private static final float MARGIN = 30;
    private static final long MESSAGE_TIMEOUT = 8000, NOTICE_TIMEOUT = 3200;
    private static final int PLAYBACK_CHANGED = 1, AUDIO_CHANGED = 2, NOTICE_CHANGED = 4,
            ADDRESS_CHANGED = 8, LIST_CHANGED = 16, BUTTON_LABELS_CHANGED = 32, MARK_MOVED = 64,
            APPEARANCE_CHANGED = 128, PHOTO_CHANGED = 256, SEGMENTS_CHANGED = 512, SCENES_CHANGED = 1024;

    private enum Scene {
        HIDDEN(0), IDLE(ADDRESS_CHANGED | BUTTON_LABELS_CHANGED), CONNECT(ADDRESS_CHANGED),
        MENU(LIST_CHANGED), AUDIO(PLAYBACK_CHANGED | AUDIO_CHANGED | SCENES_CHANGED),
        AUDIO_CONTROLS(PLAYBACK_CHANGED | AUDIO_CHANGED | SCENES_CHANGED), CONTROLS(PLAYBACK_CHANGED),
        PHOTOS(PHOTO_CHANGED | PLAYBACK_CHANGED), PHOTO_INFO(PHOTO_CHANGED | PLAYBACK_CHANGED),
        NOTICE(NOTICE_CHANGED), PROTECTED(MARK_MOVED);

        final int contentMask;

        Scene(int contentMask) { this.contentMask = contentMask; }

        boolean hasControls() { return this == CONTROLS || this == AUDIO_CONTROLS || this == PHOTOS; }
        boolean hasProgress() { return this == CONTROLS || this == AUDIO_CONTROLS; }
    }

    private static final Scene[] SCENES = Scene.values();
    private final Display view;
    private final TvStrings strings;
    private final Consumer<JSONObject> send;
    private final boolean tv;
    private final OverlayState nav;
    private final Runnable wakeNavigation = this::wakeNavigation;
    private long navigationWakeAt;
    private final Runnable clearNotice = this::clearNotice;
    private final Runnable clearMessage = () -> setMessage("");
    private final Runnable photoClock = this::tickPhotoClock;
    private String itemKey = "", title = "", channel = "", nextTitle = "", announcedKey = "";
    private String url = "", deviceName = "", recommendation = "";
    private String clientCount = "0";
    private String notice = "", message = "", error = "";
    private String quality = "", video = "", audio = "", audioLabel = "", subtitle = "", subtitleId = "", audioId = "";
    private String photoTitle = "", photoName = "", photoError = "", photoLayout = "", photoDate = "";
    private String ambientTime = "", ambientDate = "";
    private SimpleDateFormat ambientTimeFormat, ambientDateFormat;
    private final Date clockDate = new Date();
    private boolean photoClockScheduled;
    private String playlistKey = "", playlistName = "", selectedKey = "", lastPhysical = "";
    private JSONArray captions, audioTracks, playlists, queue, segments;
    private JSONObject appliedSettings, remoteMap;
    private int volume = 55;
    private TvPaint.Palette palette = TvPaint.DARK;
    private boolean photoActive, photoPaused, photoLoading, photoMusic, live, undoSkip, reducedMotion;
    private boolean photoFill;
    private int photoIndex, photoCount, dimSeconds = 85;
    private Bitmap qr, artwork;
    private Bitmap[] sceneFrames;
    private String[] sceneTimes;
    private Artwork.Request artworkRequest;
    private String artworkId = "";
    private boolean artworkLoading;
    private boolean idle = true, audioOnly, playing, loading, hdr, playRequested;
    private double position, duration;
    private boolean resumed;

    Overlay(Activity activity, FrameLayout root, Consumer<JSONObject> send) {
        this.send = send;
        strings = new TvStrings();
        tv = activity.getPackageManager().hasSystemFeature(PackageManager.FEATURE_LEANBACK)
                || (activity.getResources().getConfiguration().uiMode & Configuration.UI_MODE_TYPE_MASK)
                    == Configuration.UI_MODE_TYPE_TELEVISION;
        nav = new OverlayState(tv);
        view = new Display(activity);
        root.addView(view, new FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT));
        nav.rows(Menu.SETTINGS, 3, 0);
        updateSettingsMenus();
        syncNavigation(0, NONE, false);
        view.refresh(0);
    }

    /** Called with structural updates, not player clock ticks. Lists stay owned by the snapshot. */
    void model(JSONObject snapshot) {
        if (snapshot == null) return;
        JSONArray nextQueue = snapshot.optJSONArray("queue"), nextLists = snapshot.optJSONArray("playlists");
        String nextPlaylist = value(snapshot, "active_playlist"), nextKey = value(snapshot, "current");
        int changed = 0;
        if (nextQueue != queue || nextLists != playlists || !playlistKey.equals(nextPlaylist)
                || !selectedKey.equals(nextKey)) {
            Menu menu = nav.menu();
            String highlighted = menu == Menu.PLAYLISTS ? rowKey(playlists, nav.listFocus())
                    : menu == Menu.QUEUE ? rowKey(queue, nav.listFocus()) : "";
            queue = nextQueue;
            playlists = nextLists;
            playlistKey = nextPlaylist;
            int playlistRow = rowOf(playlists, playlistKey);
            playlistName = value(rowAt(playlists, playlistRow), "name");
            selectedKey = nextKey;
            nav.rows(Menu.PLAYLISTS, size(playlists), playlistRow);
            nav.rows(Menu.QUEUE, size(queue), rowOf(queue, selectedKey));
            int highlight = menu == Menu.PLAYLISTS ? rowOf(playlists, highlighted)
                    : menu == Menu.QUEUE ? rowOf(queue, highlighted) : NONE;
            syncNavigation(0, highlight, false);
            changed |= LIST_CHANGED | BUTTON_LABELS_CHANGED;
        }
        view.refresh(changed);
    }

    private int applySettings(JSONObject settings) {
        if (settings == null || appliedSettings == settings) return 0;
        appliedSettings = settings;
        volume = settings.optInt("volume", 55);
        remoteMap = settings.optJSONObject("remote_map");
        boolean translated = strings.select(value(settings, "tv_language"));
        TvPaint.Palette nextPalette = "light".equals(value(settings, "tv_theme")) ? TvPaint.LIGHT : TvPaint.DARK;
        int nextDim = Math.max(0, Math.min(100_000, settings.optInt("dim_seconds", 85)));
        boolean nextReduced = settings.optBoolean("reduced_motion");
        boolean visual = translated || palette != nextPalette;
        boolean dimChanged = nextDim != dimSeconds || nextReduced != reducedMotion;
        palette = nextPalette;
        dimSeconds = nextDim;
        reducedMotion = nextReduced;
        if (visual || dimChanged) updateSettingsMenus();
        if (translated) {
            updateDescription();
            ambientTimeFormat = null;
            if (photoClockScheduled) updatePhotoClock();
        }
        return (visual ? APPEARANCE_CHANGED : 0) | (dimChanged ? LIST_CHANGED : 0);
    }

    void update(JSONObject status, JSONObject plan, boolean playRequested) {
        if (status == null) return;
        this.playRequested = playRequested;
        int changed = plan == null ? 0 : applySettings(plan.optJSONObject("settings"));
        if (plan != null) volume = plan.optInt("volume", volume);
        JSONObject presentation = plan == null ? null : plan.optJSONObject("presentation");
        changed |= updatePhotos(presentation);
        JSONObject item = plan == null ? null : plan.optJSONObject("current");
        JSONObject next = plan == null ? null : plan.optJSONObject("next");
        String key = value(item, "key");
        boolean matched = !key.isEmpty() && key.equals(status.optString("key"));
        boolean newIdle = !matched && (key.isEmpty() || !playRequested);
        boolean newAudioOnly = "audio".equals(value(plan, "mode"));
        boolean newPlaying = matched && status.optBoolean("playing");
        boolean newLoading = !newIdle && (!matched || status.optBoolean("loading"));
        boolean changedItem = !key.equals(itemKey);
        boolean changedScreen = newIdle != idle || newAudioOnly != audioOnly;
        boolean changedPlay = newPlaying != playing;
        String newTitle = value(item, "title");
        String newNextTitle = value(next, "title");
        String newError = matched || newIdle ? status.optString("error", "") : "";
        String newQuality = matched ? status.optString("quality", "") : "";
        String newVideo = matched ? status.optString("video", "") : "";
        String newAudio = matched ? value(status, "audio") : "";
        String newAudioLabel = matched ? value(status, "audio_label") : "";
        String newSubtitle = matched ? status.optString("subtitle", "") : "";
        boolean newHdr = matched && status.optBoolean("hdr");
        boolean newLive = "live".equals(value(item, "provider")) || item != null && item.optBoolean("live");
        String newChannel = value(item, "channel");
        double newPosition = matched ? Math.max(0, status.optDouble("position", 0))
                : Math.max(0, item == null ? 0 : item.optDouble("resume", 0));
        double newDuration = matched ? status.optDouble("duration", 0) : 0;
        if (newDuration <= 0 && item != null) newDuration = item.optDouble("duration", 0);
        JSONArray newCaptions = matched ? status.optJSONArray("subtitles") : null;
        JSONArray newAudioTracks = matched ? status.optJSONArray("audio_tracks") : null;
        String newSubtitleId = matched ? value(status, "subtitle_id") : "";
        String newAudioId = matched ? value(status, "audio_track") : "";
        JSONArray newSegments = matched ? status.optJSONArray("segments") : null;
        boolean newUndo = matched && status.optBoolean("undo_skip");
        if (newUndo != undoSkip || newLive != live || size(captions) != size(newCaptions)
                || size(audioTracks) != size(newAudioTracks)) changed |= BUTTON_LABELS_CHANGED;
        if (!sameSegments(segments, newSegments)) changed |= SEGMENTS_CHANGED;
        Menu menu = nav.menu();
        if (menu == Menu.SUBTITLES && (!subtitle.equals(newSubtitle) || !subtitleId.equals(newSubtitleId)
                || !sameTracks(captions, newCaptions))
                || menu == Menu.AUDIO && (!audioId.equals(newAudioId) || !sameTracks(audioTracks, newAudioTracks)))
            changed |= LIST_CHANGED;
        boolean changedLoading = newLoading != loading, changedTitle = !title.equals(newTitle);
        if (changedScreen || (newPlaying || newLoading) != (playing || loading)) changed |= BUTTON_LABELS_CHANGED;
        if (changedItem || changedScreen || changedPlay || changedLoading || newHdr != hdr || changedTitle
                || !channel.equals(newChannel) || !quality.equals(newQuality)
                || !video.equals(newVideo) || !audio.equals(newAudio) || !audioLabel.equals(newAudioLabel))
            changed |= PLAYBACK_CHANGED;
        if (changedLoading || newLoading && changedTitle) changed |= NOTICE_CHANGED;
        if (!nextTitle.equals(newNextTitle)) changed |= AUDIO_CHANGED;

        idle = newIdle;
        audioOnly = newAudioOnly;
        playing = newPlaying;
        loading = newLoading;
        itemKey = key;
        title = newTitle;
        channel = newChannel;
        nextTitle = newNextTitle;
        error = newError;
        quality = newQuality;
        video = newVideo;
        audio = newAudio;
        audioLabel = newAudioLabel;
        hdr = newHdr;
        position = newPosition;
        duration = Math.max(0, newDuration);
        subtitle = newSubtitle;
        subtitleId = newSubtitleId;
        audioId = newAudioId;
        captions = newCaptions;
        audioTracks = newAudioTracks;
        segments = newSegments;
        undoSkip = newUndo;
        live = newLive;

        if (changedItem || changedScreen) {
            if (changedItem) clearScenes();
            if (idle) {
                announcedKey = "";
                if (setNotice("")) changed |= NOTICE_CHANGED;
            } else if (changedItem && !audioOnly) {
                if (setNotice(title)) changed |= NOTICE_CHANGED;
            }
        }
        if (playing && !audioOnly && !key.equals(announcedKey)) {
            announcedKey = key;
            if (setNotice(title)) changed |= NOTICE_CHANGED;
        }
        nav.rows(Menu.AUDIO, 1 + size(audioTracks), nav.selected(Menu.AUDIO));
        nav.rows(Menu.SUBTITLES, 1 + size(captions), nav.selected(Menu.SUBTITLES));
        syncNavigation((changedItem ? ITEM_RESET : 0) | ((changed & PHOTO_CHANGED) != 0 ? PHOTO_RESET : 0),
                NONE, true);
        if (setArtwork(!photoActive && !idle && audioOnly ? value(item, "id") : "")) changed |= AUDIO_CHANGED;
        if ((changed & PHOTO_CHANGED) != 0) schedulePhotoClock();
        view.refresh(changed);
    }

    /** Images are retained only for the current item; the producer owns their lifetime. */
    void scenes(Bitmap[] images, double[] seconds) {
        if (images.length == 0) {
            if (sceneFrames == null) return;
            clearScenes();
        } else {
            sceneFrames = images;
            sceneTimes = new String[seconds.length];
            for (int i = 0; i < seconds.length; i++) sceneTimes[i] = clock((long) seconds[i]);
        }
        nav.scenes(sceneFrames == null ? null : seconds);
        view.refresh(SCENES_CHANGED);
    }

    private void clearScenes() {
        sceneFrames = null;
        sceneTimes = null;
    }

    private boolean showScenes() { return nav.hasScenes(); }

    private boolean validSceneCell(int id) {
        return showScenes() && id >= SCENE_CELL && id - SCENE_CELL < sceneFrames.length;
    }

    private int updatePhotos(JSONObject presentation) {
        boolean active = presentation != null && presentation.optBoolean("active");
        if (!active && !photoActive) return 0;
        boolean paused = active && (presentation.optBoolean("paused") || presentation.optBoolean("standby"));
        boolean busy = active && presentation.optBoolean("loading");
        boolean music = active && presentation.optBoolean("music_active");
        int index = active ? presentation.optInt("index") : 0;
        int count = active ? presentation.optInt("count") : 0;
        String heading = value(presentation, "title"), name = value(presentation, "name");
        String error = value(presentation, "error"), layout = value(presentation, "layout");
        String baseLayout = value(presentation, "base_layout"), date = value(presentation, "date");
        boolean isFill = "fill".equals(layout);
        if (!baseLayout.isEmpty()) layout = baseLayout;
        int changed = 0;
        if (photoActive != active || photoPaused != paused || photoMusic != music || photoFill != isFill)
            changed |= PHOTO_CHANGED | BUTTON_LABELS_CHANGED;
        if (photoLoading != busy || photoIndex != index || photoCount != count
                || !photoTitle.equals(heading) || !photoName.equals(name) || !photoError.equals(error)
                || !photoLayout.equals(layout) || !photoDate.equals(date))
            changed |= PHOTO_CHANGED;
        photoActive = active;
        photoPaused = paused;
        photoLoading = busy;
        photoMusic = music;
        photoFill = isFill;
        photoIndex = index;
        photoCount = count;
        photoTitle = heading;
        photoName = name;
        photoError = error;
        photoLayout = layout;
        photoDate = date;
        return changed;
    }

    private boolean hasPhotoInfo() {
        return photoLoading || "ambient".equals(photoLayout) || "frame".equals(photoLayout)
                || "memories".equals(photoLayout) || "music".equals(photoLayout);
    }

    private void updatePhotoClock() {
        Locale locale = strings.locale();
        if (ambientTimeFormat == null) {
            String hours = DateFormat.is24HourFormat(view.getContext()) ? "Hm" : "hm";
            ambientTimeFormat = new SimpleDateFormat(DateFormat.getBestDateTimePattern(locale, hours), locale);
            ambientDateFormat = new SimpleDateFormat(DateFormat.getBestDateTimePattern(locale, "EEEEMMMMd"), locale);
        }
        clockDate.setTime(System.currentTimeMillis());
        ambientTime = ambientTimeFormat.format(clockDate);
        ambientDate = ambientDateFormat.format(clockDate);
    }

    private void tickPhotoClock() {
        photoClockScheduled = false;
        schedulePhotoClock();
        view.refresh(PHOTO_CHANGED);
    }

    private void schedulePhotoClock() {
        boolean needed = resumed && photoActive && "ambient".equals(photoLayout);
        if (needed == photoClockScheduled) return;
        photoClockScheduled = needed;
        if (needed) {
            updatePhotoClock();
            view.postDelayed(photoClock, 60_000 - clockDate.getTime() % 60_000);
        } else {
            view.removeCallbacks(photoClock);
        }
    }

    void setResumed(boolean resumed) {
        if (this.resumed == resumed) return;
        this.resumed = resumed;
        nav.event(RESUME, resumed ? 1 : 0, 0, 0, 0, position, null);
        scheduleNavigation();
        schedulePhotoClock();
        view.refresh(resumed && photoClockScheduled ? PHOTO_CHANGED : 0);
    }

    boolean isProtecting() { return SCENES[nav.scene()] == Scene.PROTECTED; }

    /** Reset app idle time; report whether this input uncovered hidden controls. */
    boolean interact() {
        if (!tv || !resumed || dimSeconds == 0) return false;
        nav.event(INTERACT, 0, 0, 0, 0, position, null);
        scheduleNavigation();
        boolean revealed = nav.revealed();
        if (revealed) view.refresh(0);
        return revealed;
    }

    private void syncNavigation(int resets, int highlight, boolean confirmSeek) {
        int flags = (idle ? IDLE : 0) | (audioOnly ? AUDIO_ONLY : 0) | (playing ? PLAYING : 0)
                | (loading ? LOADING : 0) | (photoActive ? PHOTO : 0) | (photoPaused ? PHOTO_PAUSED : 0)
                | (photoLoading ? PHOTO_LOADING : 0) | (photoMusic ? PHOTO_MUSIC : 0)
                | (photoFill ? PHOTO_FILL : 0) | (live ? LIVE : 0) | (undoSkip ? UNDO_SKIP : 0)
                | (playRequested ? PLAY_REQUESTED : 0) | (hasPhotoInfo() ? PHOTO_INFO : 0)
                | (qr != null ? QR_READY : 0) | (reducedMotion ? REDUCED_MOTION : 0);
        nav.inputs(flags, volume, dimSeconds);
        if (nav.sync(resets, highlight, position, duration, confirmSeek)) scheduleNavigation();
    }

    private void updateSettingsMenus() {
        int dim = currentDim();
        nav.rows(Menu.DIM, DIM_SECONDS.length + (dim == DIM_SECONDS.length ? 1 : 0), dim);
        nav.rows(Menu.LANGUAGE, TvStrings.count(), strings.selected());
        nav.rows(Menu.THEME, 2, palette.light ? 1 : 0);
    }

    private void syncTrackMenus() {
        int caption = 0, track = 0;
        for (int i = 1; i <= size(captions); i++) {
            if (selectedCaption(i)) { caption = i; break; }
        }
        for (int i = 1; i <= size(audioTracks); i++) {
            if (selectedAudio(i)) { track = i; break; }
        }
        nav.rows(Menu.AUDIO, 1 + size(audioTracks), track);
        nav.rows(Menu.SUBTITLES, 1 + size(captions), caption);
        if (nav.sync(0, NONE, position, duration, false)) scheduleNavigation();
    }

    private void scheduleNavigation() {
        long deadline = nav.wakeAt();
        if (deadline == 0) {
            if (navigationWakeAt != 0) view.removeCallbacks(wakeNavigation);
            navigationWakeAt = 0;
        } else if (navigationWakeAt == 0 || deadline < navigationWakeAt) {
            if (navigationWakeAt != 0) view.removeCallbacks(wakeNavigation);
            navigationWakeAt = deadline;
            view.postDelayed(wakeNavigation, Math.max(0, deadline - SystemClock.uptimeMillis()));
        }
    }

    private void wakeNavigation() {
        navigationWakeAt = 0;
        nav.event(TICK, 0, 0, 0, 0, position, null);
        scheduleNavigation();
        view.refresh(nav.markMoved() ? MARK_MOVED : 0);
    }

    void clientCount(int count) {
        clientCount = Integer.toString(count);
        view.refresh(ADDRESS_CHANGED);
    }

    void address(String url, Bitmap qr, JSONObject device) {
        String newUrl = url == null ? "" : url;
        String newName = value(device, "model");
        String newRecommendation = value(device, "recommendation");
        boolean changedUrl = !newUrl.equals(this.url);
        if (!changedUrl && qr == this.qr && newName.equals(deviceName)
                && newRecommendation.equals(recommendation)) return;
        if (idle && changedUrl && this.url.isEmpty()) interact();
        this.url = newUrl;
        this.qr = qr;
        deviceName = newName;
        recommendation = newRecommendation;
        if (changedUrl) updateDescription();
        syncNavigation(0, NONE, false);
        view.refresh(ADDRESS_CHANGED);
    }

    private void updateDescription() {
        view.setContentDescription(url.isEmpty() ? "LineUp" : tr("Open the controller") + ": " + url);
    }

    void message(String text) {
        setMessage(text == null ? "" : text);
        view.removeCallbacks(clearMessage);
        if (!message.isEmpty()) view.postDelayed(clearMessage, MESSAGE_TIMEOUT);
    }

    void release() {
        setResumed(false);
        view.removeCallbacks(wakeNavigation);
        nav.release();
        view.removeCallbacks(clearNotice);
        view.removeCallbacks(clearMessage);
        if (artworkRequest != null) artworkRequest.cancel();
        if (view.getParent() instanceof FrameLayout) ((FrameLayout) view.getParent()).removeView(view);
    }

    boolean key(KeyEvent event) {
        int key = event.getKeyCode();
        if (event.getAction() == KeyEvent.ACTION_UP) {
            nav.event(KEY_UP, key, 0, 0, 0, position, null);
            return nav.consumed();
        }
        if (event.getAction() != KeyEvent.ACTION_DOWN) return false;
        String action = physicalAction(key);
        boolean repeat = event.getRepeatCount() != 0;
        if (!repeat) reportPhysical(action);
        if (!action.isEmpty() && remoteMap != null) action = remoteMap.optString(action, action);
        syncTrackMenus();
        boolean wasProtected = isProtecting();
        String command = nav.event(KEY_DOWN, key, (repeat ? 1 : 0) | (navigationKey(key) ? 2 : 0),
                0, 0, position, action);
        boolean consumed = nav.consumed();
        finishNavigation(command, consumed || wasProtected != isProtecting());
        return consumed;
    }

    private void reportPhysical(String key) {
        if (!tv || key.isEmpty() || key.equals(lastPhysical)) return;
        lastPhysical = key;
        send.accept(Bridge.object("op", "last_key", "key", key));
    }

    /** Handle physical and system Back alike. Only the uncovered idle root can exit. */
    boolean back() {
        reportPhysical("back");
        String action = remoteMap == null ? "back" : remoteMap.optString("back", "back");
        String command = navigate(action);
        boolean consumed = nav.consumed();
        finishNavigation(command, true);
        return consumed;
    }

    private static boolean navigationKey(int key) {
        switch (key) {
            case KeyEvent.KEYCODE_DPAD_CENTER:
            case KeyEvent.KEYCODE_ENTER:
            case KeyEvent.KEYCODE_NUMPAD_ENTER:
            case KeyEvent.KEYCODE_DPAD_UP:
            case KeyEvent.KEYCODE_DPAD_DOWN:
            case KeyEvent.KEYCODE_DPAD_LEFT:
            case KeyEvent.KEYCODE_DPAD_RIGHT:
                return true;
            default:
                return false;
        }
    }

    private String physicalAction(int key) {
        switch (key) {
            case KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE: case KeyEvent.KEYCODE_HEADSETHOOK: return "toggle";
            case KeyEvent.KEYCODE_MEDIA_PLAY: return "play";
            case KeyEvent.KEYCODE_MEDIA_PAUSE: return "pause";
            case KeyEvent.KEYCODE_MEDIA_STOP: return "stop";
            case KeyEvent.KEYCODE_MEDIA_PREVIOUS: return "previous";
            case KeyEvent.KEYCODE_MEDIA_NEXT: return "next";
            case KeyEvent.KEYCODE_MEDIA_REWIND: return "rewind";
            case KeyEvent.KEYCODE_MEDIA_FAST_FORWARD: return "fast_forward";
            case KeyEvent.KEYCODE_CAPTIONS: return "subtitle_track";
            case KeyEvent.KEYCODE_MENU: return "menu";
            case KeyEvent.KEYCODE_INFO: return "info";
            case KeyEvent.KEYCODE_DPAD_CENTER: case KeyEvent.KEYCODE_ENTER: case KeyEvent.KEYCODE_NUMPAD_ENTER: return "ok";
            case KeyEvent.KEYCODE_DPAD_UP: return "up";
            case KeyEvent.KEYCODE_DPAD_DOWN: return "down";
            case KeyEvent.KEYCODE_DPAD_LEFT: return "left";
            case KeyEvent.KEYCODE_DPAD_RIGHT: return "right";
            case KeyEvent.KEYCODE_CHANNEL_UP: return "channel_up";
            case KeyEvent.KEYCODE_CHANNEL_DOWN: return "channel_down";
            case KeyEvent.KEYCODE_VOLUME_UP: return tv ? "volume_up" : "";
            case KeyEvent.KEYCODE_VOLUME_DOWN: return tv ? "volume_down" : "";
            case KeyEvent.KEYCODE_VOLUME_MUTE: return tv ? "mute" : "";
            case KeyEvent.KEYCODE_PROG_RED: return "red";
            case KeyEvent.KEYCODE_PROG_GREEN: return "green";
            case KeyEvent.KEYCODE_PROG_YELLOW: return "yellow";
            case KeyEvent.KEYCODE_PROG_BLUE: return "blue";
            default: return "";
        }
    }

    String unavailableLabel() { return tr("Not live"); }

    /** Resolve context locally, but execute the command as the original web client. */
    JSONObject remote(String action) {
        String resolved = navigate(action);
        view.refresh(0);
        scheduleNavigation();
        volume = nav.volume();
        if (!nav.consumed()) return Bridge.object("error", "Unknown remote key");
        JSONObject command = bindAction(resolved);
        return command == null ? new JSONObject() : Bridge.object("resolved_action", command);
    }

    private String navigate(String action) {
        syncTrackMenus();
        return nav.event(NAVIGATE, 0, 0, 0, 0, position, action);
    }

    private void finishNavigation(String resolved, boolean redraw) {
        scheduleNavigation();
        volume = nav.volume();
        JSONObject command = bindAction(resolved);
        if (command != null) send.accept(command);
        if (redraw) view.refresh(0);
    }

    // Rust resolves the command and menu transition. Attach only the opaque
    // IDs and language codes held with the Java-side rendering content.
    private JSONObject bindAction(String resolved) {
        if (resolved == null) return null;
        try {
            JSONObject command = new JSONObject(resolved);
            String op = command.optString("op");
            if ("undo_skip".equals(op)) command.put("key", itemKey);
            if (!command.has("_row")) return command;
            int row = command.getInt("_row");
            command.remove("_row");
            switch (op) {
                case "playlist_play":
                    String playlist = rowKey(playlists, row);
                    return playlist.isEmpty() ? null : command.put("playlist", playlist);
                case "play":
                    String key = rowKey(queue, row);
                    return key.isEmpty() ? null : command.put("key", key);
                case "audio_track":
                    return command.put("key", itemKey).put("id", value(rowAt(audioTracks, row - 1), "id"));
                case "subtitle_track":
                    String id = value(rowAt(captions, row - 1), "id");
                    return command.put("key", itemKey)
                            .put("id", id.isEmpty() ? trackLanguage(captions, row - 1) : id);
                case "settings":
                    return command.put("patch", Bridge.object("tv_language", TvStrings.code(row)));
                default: throw new AssertionError(op);
            }
        } catch (JSONException e) {
            throw new IllegalArgumentException(e);
        }
    }

    private double shownPosition() {
        double target = nav.seekTarget();
        return target >= 0 ? target : position;
    }

    private static int size(JSONArray rows) { return rows == null ? 0 : rows.length(); }

    private static JSONObject rowAt(JSONArray rows, int index) { return rows == null ? null : rows.optJSONObject(index); }

    private static String rowKey(JSONArray rows, int index) { return value(rowAt(rows, index), "key"); }

    private static int rowOf(JSONArray rows, String key) {
        if (key.isEmpty()) return -1;
        for (int i = 0; i < size(rows); i++) if (key.equals(rowKey(rows, i))) return i;
        return -1;
    }

    private static boolean sameTracks(JSONArray old, JSONArray next) {
        if (old == next) return true;
        if (size(old) != size(next)) return false;
        for (int i = 0; i < size(old); i++) {
            JSONObject a = old.optJSONObject(i), b = next.optJSONObject(i);
            if (!trackLanguage(old, i).equals(trackLanguage(next, i))
                    || !value(a, "label").equals(value(b, "label"))
                    || !value(a, "id").equals(value(b, "id"))) return false;
        }
        return true;
    }

    private static boolean sameSegments(JSONArray old, JSONArray next) {
        if (old == next) return true;
        if (size(old) != size(next)) return false;
        for (int i = 0; i < size(old); i++) {
            JSONObject a = old.optJSONObject(i), b = next.optJSONObject(i);
            if (a == b) continue;
            if (a == null || b == null || Double.compare(a.optDouble("start"), b.optDouble("start")) != 0
                    || Double.compare(a.optDouble("end"), b.optDouble("end")) != 0
                    || a.optBoolean("skip") != b.optBoolean("skip")
                    || !value(a, "category").equals(value(b, "category"))) return false;
        }
        return true;
    }

    private static String trackLanguage(JSONArray tracks, int index) {
        if (tracks == null || index < 0) return "";
        JSONObject track = tracks.optJSONObject(index);
        return track == null ? tracks.optString(index, "") : value(track, "language");
    }

    private boolean selectedCaption(int row) {
        if (row == 0) return subtitle.isEmpty() && subtitleId.isEmpty();
        String id = value(rowAt(captions, row - 1), "id");
        if (!id.isEmpty() && !subtitleId.isEmpty()) return subtitleId.equals(id);
        return !subtitle.isEmpty() && subtitle.equals(trackLanguage(captions, row - 1));
    }

    private boolean selectedAudio(int row) {
        return row == 0 ? audioId.isEmpty() : audioId.equals(value(rowAt(audioTracks, row - 1), "id"));
    }

    private String trackLabel(JSONArray rows, int index) {
        String label = value(rowAt(rows, index), "label");
        if (!label.isEmpty()) return label;
        String tag = trackLanguage(rows, index);
        if (tag.isEmpty()) return value(rowAt(rows, index), "id");
        String name = Locale.forLanguageTag(tag).getDisplayName(strings.locale());
        return name.isEmpty() ? tag : name;
    }

    private int currentDim() {
        for (int i = 0; i < DIM_SECONDS.length; i++) if (dimSeconds == DIM_SECONDS[i]) return i;
        return DIM_SECONDS.length;
    }

    private boolean setArtwork(String id) {
        if (id.equals(artworkId)) return false;
        artworkId = id;
        if (artworkRequest != null) artworkRequest.cancel();
        artworkRequest = null;
        artwork = null;
        artworkLoading = !id.isEmpty();
        if (!id.isEmpty()) artworkRequest = Artwork.load(id, image -> {
            artwork = image;
            artworkLoading = false;
            // A cache hit completes inline; update() will refresh that result with the rest of the state.
            if (artworkRequest != null) {
                artworkRequest = null;
                view.refresh(AUDIO_CHANGED);
            }
        });
        return true;
    }

    private Scene scene() {
        Scene scene = SCENES[nav.scene()];
        return scene == Scene.HIDDEN && !photoActive && !notice.isEmpty() ? Scene.NOTICE : scene;
    }

    private void clearNotice() {
        if (setNotice("")) view.refresh(NOTICE_CHANGED);
    }

    private boolean setNotice(String text) {
        view.removeCallbacks(clearNotice);
        boolean changed = !notice.equals(text);
        notice = text;
        if (!notice.isEmpty()) view.postDelayed(clearNotice, NOTICE_TIMEOUT);
        return changed;
    }

    private void setMessage(String text) {
        if (message.equals(text)) return;
        message = text;
        view.refresh(0);
    }

    private static String value(JSONObject obj, String key) {
        return obj == null || obj.isNull(key) ? "" : obj.optString(key, "");
    }

    private String tr(String key) { return strings.tr(key); }
    private String fmt(String key, String field, String value) { return strings.fmt(key, field, value); }

    private boolean showPause() { return photoActive ? !photoPaused : !idle && (playing || loading); }

    private String label(int control) {
        switch (control) {
            case PLAYLISTS: return tr("Playlists");
            case PREVIOUS: return photoActive ? tr("Previous slide") : tr("Previous item");
            case BACK_TEN: return tr("Back 10 seconds");
            case PLAY:
                if (photoActive) return photoPaused ? tr("Resume slideshow") : tr("Pause slideshow");
                return showPause() ? tr("Pause") : live ? tr("Play live") : tr("Play");
            case FORWARD_TEN: return tr("Forward 10 seconds");
            case NEXT: return photoActive ? tr("Next slide") : tr("Next item");
            case STOP: return photoActive ? tr("Stop slideshow") : tr("Stop");
            case STOP_MUSIC: return tr("Stop music");
            case PHOTO_LAYOUT: return photoFill ? tr("Full photo") : tr("Fill screen");
            case MODE: return audioOnly ? tr("Switch to video") : tr("Switch to audio only");
            case AUDIO_TRACK: return tr("Audio track");
            case CAPTIONS: return tr("Subtitles");
            case CONNECT: return tr("Open the controller");
            case SETTINGS: return tr("Settings");
            case UNDO: return tr("Undo skip");
            default: return "";
        }
    }

    private Icon icon(int control) {
        switch (control) {
            case PREVIOUS: return Icon.PREVIOUS;
            case BACK_TEN: return Icon.BACK;
            case PLAY: return showPause() ? Icon.PAUSE : Icon.PLAY;
            case FORWARD_TEN: return Icon.FORWARD;
            case NEXT: return Icon.NEXT;
            case STOP: return Icon.STOP;
            case MODE: return audioOnly ? Icon.VIDEO : Icon.AUDIO;
            case AUDIO_TRACK: return Icon.AUDIO;
            case CAPTIONS: return Icon.SUBTITLE;
            case CONNECT: return Icon.QR;
            case SETTINGS: return Icon.SETTINGS;
            case STOP_MUSIC: return Icon.MUSIC_OFF;
            case PHOTO_LAYOUT: return Icon.VIDEO;
            case UNDO: return Icon.UNDO;
            default: return Icon.LIST;
        }
    }

    private static String clock(long n) {
        long minutes = n / 60, remainder = n % 60;
        return (minutes >= 60 ? minutes / 60 + (minutes % 60 < 10 ? ":0" : ":") + minutes % 60 : minutes)
                + (remainder < 10 ? ":0" : ":") + remainder;
    }

    final class Display extends ViewGroup {
        private final TvPaint p = new TvPaint();
        private final Region content, buttonBases, focusRing, buttonIcons, actionLabel, clock, progress, warning;
        private final int[] buttons = new int[SEEK];
        private float width = 960, height = 540, scale = 1, origin, density;
        private boolean stacked;
        private int buttonMask, buttonCount, measuredRows, trackWidthPx = 1;
        private int viewportWidth = -1, viewportHeight = -1;
        private float row = 54;

        private Scene drawnScene = Scene.HIDDEN;
        private Menu drawnMenu = Menu.NONE;
        private int background, drawnFocus = NONE, drawnListFocus, drawnListStart, drawnSceneCell = NONE;
        private int progressPx, markerCount;
        private float[] markerBounds = new float[0];
        private int[] markerColors = new int[0];
        private double markerDuration;
        private boolean seekFocused, drawnLive;
        private long elapsedSecond = -1, totalSecond = -1;
        private String clockLabel = "", totalLabel = "";
        private String warningText = "", warningLabel = "";
        private float warningY;

        Display(Activity activity) {
            super(activity);
            setFocusable(true);
            setClickable(true);
            setContentDescription("LineUp");
            content = new Region(activity, this::drawContent);
            clock = new Region(activity, this::drawClock);
            progress = new Region(activity, this::drawProgress);
            buttonBases = new Region(activity, this::drawButtonBases);
            focusRing = new Region(activity, this::drawPlaybackFocus);
            focusRing.setAlpha(0);
            buttonIcons = new Region(activity, this::drawButtonIcons);
            actionLabel = new Region(activity, this::drawActionLabel);
            warning = new Region(activity, this::drawWarning);
        }

        void refresh(int changed) {
            Scene scene = scene();
            Menu menu = nav.menu();
            int focus = nav.focus(), listFocus = nav.listFocus(), listStart = nav.listStart();
            boolean sceneChanged = scene != drawnScene;
            boolean controlsChanged = sceneChanged && (scene.hasControls() || drawnScene.hasControls());
            boolean appearance = (changed & APPEARANCE_CHANGED) != 0;
            boolean progressChanged = scene.hasProgress() != drawnScene.hasProgress();
            int fill = scene == Scene.PROTECTED ? Color.BLACK : !photoActive && (idle || audioOnly) ? palette.page
                    : menu != Menu.NONE ? alpha(palette.page, 156) : 0;
            int buttonFocus = scene == Scene.IDLE ? nav.idleFocus() : NONE;
            boolean listMoved = scene == Scene.MENU && (menu != drawnMenu || listFocus != drawnListFocus
                    || listStart != drawnListStart);
            boolean buttonsChanged = updateButtons();
            if (scene.hasControls() && focus != SEEK && !validSceneCell(focus)) buttonFocus = focus;
            boolean focusChanged = buttonFocus != drawnFocus;
            int sceneCell = validSceneCell(focus) && scene.hasControls() ? focus : NONE;
            int previousSceneCell = drawnSceneCell;
            boolean redrawContent = sceneChanged || fill != background || appearance || sceneCell != drawnSceneCell
                    || scene == Scene.IDLE && focusChanged || listMoved || buttonsChanged
                    || (scene.contentMask & changed) != 0;
            drawnScene = scene;
            drawnMenu = menu;
            background = fill;
            drawnFocus = buttonFocus;
            drawnSceneCell = sceneCell;
            drawnListFocus = listFocus;
            drawnListStart = listStart;
            if (redrawContent) content.invalidate();
            if (controlsChanged || appearance || buttonsChanged) {
                buttonBases.invalidate();
                focusRing.invalidate();
            }
            if (controlsChanged || appearance || buttonsChanged
                    || scene.hasControls() && (changed & BUTTON_LABELS_CHANGED) != 0) buttonIcons.invalidate();
            if (controlsChanged || appearance || focusChanged || buttonsChanged || sceneCell != previousSceneCell
                    || scene.hasControls() && (changed & BUTTON_LABELS_CHANGED) != 0) actionLabel.invalidate();
            if (controlsChanged || buttonsChanged || scene.hasControls() && focusChanged) placePlaybackFocus();

            if (scene.hasProgress()) {
                double scrub = nav.scrub();
                double time = scrub >= 0 ? scrub : shownPosition();
                long elapsed = Math.max(0, (long) time);
                long total = duration > 0 && !live ? (long) duration : -1;
                boolean liveChanged = live != drawnLive;
                drawnLive = live;
                boolean clockChanged = elapsed != elapsedSecond || total != totalSecond || appearance || liveChanged;
                if (clockChanged || progressChanged) {
                    if (total != totalSecond) totalLabel = total >= 0 ? " / " + clock(total) : "";
                    elapsedSecond = elapsed;
                    totalSecond = total;
                    clockLabel = live ? tr("LIVE") : clock(elapsed) + totalLabel;
                    clock.invalidate();
                }

                int pixels = duration > 0 && !live ? (int) Math.round(trackWidthPx * Math.min(1, time / duration)) : 0;
                boolean seek = focus == SEEK;
                boolean spans = appearance || liveChanged || (changed & SEGMENTS_CHANGED) != 0 || markerDuration != duration;
                if (spans || progressChanged) updateMarkers();
                if (pixels != progressPx || seek != seekFocused || progressChanged || spans) {
                    progressPx = pixels;
                    seekFocused = seek;
                    progress.invalidate();
                }
            } else if (progressChanged) {
                clock.invalidate();
                progress.invalidate();
            }

            String text = scene == Scene.PROTECTED ? "" : !message.isEmpty() ? message
                    : photoActive ? photoError : error;
            float y = idle || audioOnly || menu != Menu.NONE ? 3 : 12;
            boolean textChanged = !warningText.equals(text);
            if (textChanged || appearance) {
                warningText = text;
                warningLabel = tr(text).replace('\n', ' ');
            }
            if (textChanged || !text.isEmpty() && (y != warningY || appearance)) warning.invalidate();
            warningY = y;
        }

        private boolean updateButtons() {
            int mask = nav.buttons();
            if (mask == buttonMask) return false;
            buttonMask = mask;
            buttonCount = 0;
            for (int remaining = mask; remaining != 0; remaining &= remaining - 1) {
                buttons[buttonCount++] = Integer.numberOfTrailingZeros(remaining);
            }
            if (measuredRows != buttonRows()) requestLayout();
            return true;
        }

        int indexOf(int control) {
            for (int i = 0; i < buttonCount; i++) if (buttons[i] == control) return i;
            return NONE;
        }

        private int buttonRows() { return nav.buttonRows(); }

        @Override protected void onMeasure(int widthSpec, int heightSpec) {
            int w = MeasureSpec.getSize(widthSpec), h = MeasureSpec.getSize(heightSpec);
            setMeasuredDimension(w, h);
            float newDensity = getResources().getDisplayMetrics().density;
            boolean viewportChanged = w != viewportWidth || h != viewportHeight || newDensity != density;
            if (!viewportChanged && measuredRows == buttonRows()) return;
            viewportWidth = w;
            viewportHeight = h;
            density = newDensity;
            content.measureAt(0, 0, w, h);
            if (w == 0 || h == 0) {
                clock.measureAt(0, 0, 0, 0);
                progress.measureAt(0, 0, 0, 0);
                buttonBases.measureAt(0, 0, 0, 0);
                focusRing.measureAt(0, 0, 0, 0);
                buttonIcons.measureAt(0, 0, 0, 0);
                actionLabel.measureAt(0, 0, 0, 0);
                warning.measureAt(0, 0, 0, 0);
                return;
            }
            if (viewportChanged) nav.event(RESIZE, w, h, density, 0, position, null);
            stacked = nav.stacked();
            measuredRows = buttonRows();
            width = nav.width();
            scale = nav.scale();
            p.setUiScale(scale);
            origin = nav.origin();
            height = nav.height();
            row = nav.row();
            trackWidthPx = nav.trackWidthPx();
            float right = width - MARGIN - 12, y = panelY();
            clock.measureRegion(right - 142, y + 39, right + 4, y + 70);
            progress.measureRegion(MARGIN + 5, y + 69, right + 7, y + 89);
            float firstX = controlLeft(), firstY = rowTop(), lastY = firstY + measuredRows * row;
            buttonBases.measureRegion(firstX - 2, firstY - 2, right + 2, lastY + 2);
            buttonIcons.measureRegion(firstX - 2, firstY - 2, right + 2, lastY + 2);
            focusRing.measureRegion(firstX - 2, firstY - 2, firstX + controlWidth() + 2, firstY + row + 2);
            actionLabel.measureRegion(firstX, lastY, right, lastY + 27);
            float warningLeft = (width - warningWidth()) / 2;
            warning.measureRegion(warningLeft - 1, 2, width - warningLeft + 1, 65);
            // Geometry changes can affect a display list even if a rounded region keeps the same size.
            content.invalidate();
            clock.invalidate();
            progress.invalidate();
            buttonBases.invalidate();
            focusRing.invalidate();
            buttonIcons.invalidate();
            actionLabel.invalidate();
            warning.invalidate();
            placePlaybackFocus();
            refresh(0);
        }

        @Override protected void onLayout(boolean changed, int left, int top, int right, int bottom) {
            content.place();
            clock.place();
            progress.place();
            buttonBases.place();
            focusRing.place();
            buttonIcons.place();
            actionLabel.place();
            warning.place();
        }

        @Override public boolean onInterceptTouchEvent(MotionEvent event) { return true; }

        // Separate hardware display lists: a seek or clock tick doesn't re-record the panel,
        // its labels or the artwork. Use bounded children, not dirty-rect View.invalidate(),
        // which HWUI ignores on Android 8.
        private final class Region extends View {
            private final Consumer<Canvas> draw;
            private int left, top;

            Region(Activity activity, Consumer<Canvas> draw) {
                super(activity);
                this.draw = draw;
                setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_NO);
                Display.this.addView(this);
            }

            void measureAt(int left, int top, int right, int bottom) {
                this.left = left;
                this.top = top;
                measure(MeasureSpec.makeMeasureSpec(right - left, MeasureSpec.EXACTLY),
                        MeasureSpec.makeMeasureSpec(bottom - top, MeasureSpec.EXACTLY));
            }

            void measureRegion(float left, float top, float right, float bottom) {
                int w = Display.this.getMeasuredWidth(), h = Display.this.getMeasuredHeight();
                measureAt(clamp((int) Math.floor(origin + left * scale), w), clamp((int) Math.floor(top * scale), h),
                        clamp((int) Math.ceil(origin + right * scale), w), clamp((int) Math.ceil(bottom * scale), h));
            }

            private int clamp(int pixel, int bound) { return Math.max(0, Math.min(pixel, bound)); }

            void place() { layout(left, top, left + getMeasuredWidth(), top + getMeasuredHeight()); }

            @Override protected void onDraw(Canvas c) {
                c.save();
                c.translate(origin - left, -top);
                c.scale(scale, scale);
                draw.accept(c);
                c.restore();
            }
        }

        boolean coversVideo() { return background >>> 24 == 255; }

        boolean hasUi() { return drawnScene != Scene.HIDDEN || !warningLabel.isEmpty(); }

        float warningBottom() { return warningLabel.isEmpty() ? 0 : (warningY + 52) * scale; }

        void drawPreview(Canvas c) {
            c.save();
            c.clipRect(0, 0, getWidth(), getHeight());
            c.translate(origin, 0);
            c.scale(scale, scale);
            drawContent(c);
            drawClock(c);
            drawProgress(c);
            drawButtonBases(c);
            int index = indexOf(drawnFocus);
            if (drawnScene.hasControls() && index >= 0) controlRing(c, buttonX(index), buttonY(index));
            drawButtonIcons(c);
            drawActionLabel(c);
            drawWarning(c);
            c.restore();
        }

        private void drawContent(Canvas c) {
            if (background != 0) c.drawColor(background);
            switch (drawnScene) {
                case IDLE:
                case CONNECT: drawConnection(c); break;
                case MENU: drawList(c); break;
                case AUDIO: drawAudio(c); break;
                case AUDIO_CONTROLS: drawAudio(c); drawControls(c); break;
                case CONTROLS: drawControls(c); break;
                case PHOTOS: drawPhotoInfo(c); drawControls(c); break;
                case PHOTO_INFO: drawPhotoInfo(c); break;
                case NOTICE: drawNowPlaying(c); break;
                case PROTECTED:
                    if (!reducedMotion) p.screensaverLogo(c, nav.markX() - 18, nav.markY() - 18, 36);
                    break;
                default: break;
            }
        }

        private void brand(Canvas c, float x, float y, String detail) {
            p.logo(c, x, y, 35);
            p.text(c, "LineUp", x + 44, y + 26, 26, palette.text, true, 110);
            boolean connection = nav.menu() == Menu.CONNECT || idle;
            float right = width - MARGIN;
            p.text(c, detail, x + 151, y + 24, 16, palette.accent, true,
                    Math.max(0, right - x - 151 - (connection ? 68 : 0)));
            if (connection) {
                int color = "0".equals(clientCount) ? palette.muted : palette.accent;
                p.icon(c, Icon.CLIENTS, right - 42, y + 18, 22, color);
                p.text(c, clientCount, right - 24, y + 25, 19, color, true, 28);
            }
        }

        private void drawConnection(Canvas c) {
            float w = width - MARGIN * 2, y = nav.connectionY(), h = nav.connectionHeight();
            brand(c, MARGIN, y - 47, tr("MEDIA PLAYER"));
            p.box(c, MARGIN, y, w, h, 17, palette.panel);
            float x = MARGIN + 24, textW = stacked || qr == null ? w - 48 : w - 270;
            p.text(c, tr("Connect your phone"), x, y + 48, 34, palette.text, true, textW);
            if (url.isEmpty()) {
                p.wrap(c, tr("Waiting for a network address."), x, y + 102, 22, palette.accent, textW, 2);
            } else {
                p.wrap(c, url, x, y + 102, 27, palette.accent, textW, 2);
                String hint = qr == null ? tr("Open this address on a phone on the same network.")
                        : tr("On the same network, scan the code or open this address.");
                p.wrap(c, hint, x, y + 168, 19, palette.text, textW, 2);
            }
            if (qr != null) {
                float size = stacked ? 142 : 196;
                float qx = stacked ? MARGIN + (w - size) / 2 : width - MARGIN - 24 - size;
                float qy = stacked ? y + 203 : y + 39;
                p.box(c, qx - 5, qy - 5, size + 10, size + 10, 4, Color.WHITE);
                p.image(c, qr, qx, qy, size, size, false);
            }
            if (stacked && qr != null) {
                p.text(c, deviceName, x, y + 372, 15, palette.muted, true, textW);
            } else {
                p.text(c, deviceName, x, y + 221, 16, palette.muted, true, textW);
                p.wrap(c, tr(recommendation), x, y + 245, 16, palette.muted, textW, 2);
            }

            float yButtons = nav.idleRowY();
            if (nav.menu() == Menu.CONNECT) {
                button(c, tr("Back"), MARGIN, yButtons, w, row, true, false);
            } else {
                float bw = nav.idleButtonWidth(), xButton = MARGIN;
                for (int id : IDLE_BUTTONS) {
                    button(c, idleLabel(id), xButton, yButtons, bw, row, nav.idleFocus() == id, id == PLAY);
                    xButton += bw + 6;
                }
            }
        }

        private String idleLabel(int id) {
            return id == MODE ? audioOnly ? tr("Video") : tr("Audio only") : label(id);
        }

        private void drawAudio(Canvas c) {
            float y = 22;
            brand(c, MARGIN, y, tr("NOW LISTENING"));
            float x = MARGIN, aw = width - 2 * MARGIN;
            float ah = Math.max(52, panelY() - (showScenes() ? 285 : 150));
            if (!stacked) {
                ah = Math.max(80, panelY() - 81);
                aw = Math.min(360, ah * 16 / 9);
            }
            p.box(c, x, y + 49, aw, ah, 12, palette.panel);
            if (artwork == null) {
                p.center(c, artworkLoading ? tr("Loading…") : tr("No artwork available"), x + aw / 2,
                        y + 49 + ah / 2, 19, palette.muted, false, aw - 14);
            } else {
                p.fittedImage(c, artwork, x + 5, y + 54, aw - 10, ah - 10);
            }
            float tx = stacked ? x : x + aw + 26;
            float ty = stacked ? y + ah + 82 : y + 93;
            float tw = width - tx - MARGIN;
            p.text(c, tr("Audio only"), tx, ty, 16, palette.accent, true, tw);
            p.wrap(c, heading(), tx, ty + 34, 26, palette.text, tw, 2);
            if (!stacked && !nextTitle.isEmpty()) {
                p.wrap(c, fmt("Up next: {title}", "title", nextTitle), tx, ty + 100,
                        19, palette.muted, tw, showScenes() ? 1 : 2);
            }
            if (showScenes()) drawSceneStrip(c);
        }

        private void drawSceneStrip(Canvas c) {
            float x = nav.sceneX(), y = nav.sceneY(), w = nav.sceneWidth(), imageHeight = nav.sceneImageHeight();
            for (int i = 0; i < sceneFrames.length; i++, x += w + 8) {
                boolean selected = drawnSceneCell == SCENE_CELL + i;
                buttonBase(c, x, y, w, imageHeight + 23, selected, false);
                p.fittedImage(c, sceneFrames[i], x + 4, y + 4, w - 8, imageHeight - 4);
                p.center(c, sceneTimes[i], x + w / 2, y + imageHeight + 10, 14, palette.text, true, w - 10);
            }
        }

        private void drawPhotoInfo(Canvas c) {
            String name = photoTitle.isEmpty() ? photoName : photoTitle;
            if ("ambient".equals(photoLayout)) {
                float left = width * .65f, x = left + 18, y = height * .38f, w = width - x - 16;
                p.box(c, left, 0, width - left + origin / scale, height, 0, palette.page);
                p.text(c, tr("LINEUP  /  AMBIENT"), x, y, 16, palette.accent, true, w);
                p.text(c, ambientTime, x - 3, y + 76, stacked ? 47 : 67, palette.text, true, w + 3);
                p.wrap(c, ambientDate, x, y + 107, 18, palette.muted, w, 2);
                p.box(c, x, y + 145, 30, 2, 1, palette.outline);
                p.text(c, photoName, x, y + 174, 19, palette.text, false, w);
            } else if ("frame".equals(photoLayout) || "memories".equals(photoLayout) || "music".equals(photoLayout)) {
                float y = height * .86f, x = MARGIN, w = width - 2 * MARGIN;
                p.box(c, -origin / scale, y, width + 2 * origin / scale, height - y, 0, palette.page);
                if ("music".equals(photoLayout)) {
                    p.icon(c, Icon.AUDIO, x + 13, y + 34, 24, palette.accent);
                    x += 38;
                    p.text(c, tr("NOW LISTENING"), x, y + 23, 16, palette.accent, true, w - 38);
                    p.text(c, photoMusic && !title.isEmpty() ? title : tr("No music playing"),
                            x, y + 53, 24, palette.text, true, w - 38);
                } else {
                    p.text(c, "memories".equals(photoLayout) ? tr("LINEUP  /  MEMORIES") : tr("LINEUP  /  GALLERY"),
                            x, y + 23, 16, palette.accent, true, w);
                    String date = photoDate.length() >= 10 && photoDate.charAt(4) == '-' && photoDate.charAt(7) == '-'
                            ? photoDate.substring(0, 10) : photoDate;
                    float dateWidth = date.isEmpty() ? 0 : 110;
                    p.text(c, name, x, y + 53, 24, palette.text, true, w - dateWidth);
                    if (dateWidth > 0) p.center(c, date, width - MARGIN - dateWidth / 2, y + 46,
                            16, palette.muted, false, dateWidth);
                }
            }
            if (photoLoading && !drawnScene.hasControls()) {
                float w = Math.min(width - 2 * MARGIN, 530), x = (width - w) / 2;
                p.box(c, x, 20, w, 49, 12, alpha(palette.panel, 238));
                p.center(c, tr("Preparing photo presentation…"), width / 2, 44, 20, palette.text, true, w - 20);
            }
        }

        private float panelY() { return nav.panelY(); }
        private float controlLeft() { return nav.controlLeft(); }
        private float controlTrackWidth() { return nav.trackWidth(); }
        private float controlWidth() { return nav.buttonWidth(); }
        private float rowTop() { return nav.rowTop(); }

        private void drawControls(Canvas c) {
            float y = panelY(), w = width - MARGIN * 2, x = controlLeft(), textW = controlTrackWidth();
            p.box(c, MARGIN, y, w, height - y - 23, 16, alpha(palette.panel, 245));
            if (photoActive) {
                String heading = photoTitle.isEmpty() ? photoName : photoTitle;
                p.text(c, tr("Photos"), x, y + 28, 17, palette.accent, true, textW);
                p.text(c, heading, x, y + 63, 26, palette.text, true, textW - 142);
                String details = photoLoading ? tr("Loading…") : photoPaused ? tr("Paused") : "";
                p.text(c, details, x, y + 86, 16, palette.muted, false, textW - 142);
                if (photoCount > 0) p.center(c, (photoIndex + 1) + " / " + photoCount,
                        width - MARGIN - 78, y + 58, 18, palette.muted, false, 128);
                return;
            }
            p.text(c, audioOnly ? channel : heading(), x, y + 29, 24, palette.text, true, textW);
            p.text(c, playbackInfo(), x, y + 59, 17, palette.muted, false, textW - 142);
        }

        private float buttonX(int index) { return nav.buttonX(index); }
        private float buttonY(int index) { return nav.buttonY(index); }
        private float controlRadius() { return Math.min(row, controlWidth()) / 2 - 5; }

        private void drawButtonBases(Canvas c) {
            if (!drawnScene.hasControls()) return;
            float bw = controlWidth();
            for (int i = 0; i < buttonCount; i++) {
                p.dot(c, buttonX(i) + bw / 2, buttonY(i) + row / 2, controlRadius(),
                        buttons[i] == PLAY ? palette.accent : palette.raised);
            }
        }

        private void drawButtonIcons(Canvas c) {
            if (!drawnScene.hasControls()) return;
            float bw = controlWidth();
            for (int i = 0; i < buttonCount; i++) {
                int id = buttons[i];
                p.icon(c, icon(id), buttonX(i) + bw / 2, buttonY(i) + row / 2,
                        Math.min(25, controlRadius() * 1.2f), id == PLAY ? palette.ink : palette.text);
            }
        }

        private void drawActionLabel(Canvas c) {
            if (!drawnScene.hasControls()) return;
            String action = drawnSceneCell != NONE ? tr("Audio scene preview")
                    : drawnFocus == NONE ? tr("Playback controls") : label(drawnFocus);
            p.center(c, action,
                    width / 2, rowTop() + buttonRows() * row + 12, 17, palette.text, true, controlTrackWidth());
        }

        private void controlRing(Canvas c, float x, float y) {
            p.ring(c, x + controlWidth() / 2, y + row / 2, controlRadius() + 2, 2.5f, palette.text);
        }

        private void drawPlaybackFocus(Canvas c) { controlRing(c, controlLeft(), rowTop()); }

        private void placePlaybackFocus() {
            int index = indexOf(drawnFocus);
            if (!drawnScene.hasControls() || index < 0) {
                focusRing.setAlpha(0);
                return;
            }
            // One bounded ring moves independently of the button bases, icons and progress.
            focusRing.setTranslationX((buttonX(index) - controlLeft()) * scale);
            focusRing.setTranslationY((buttonY(index) - rowTop()) * scale);
            focusRing.setAlpha(1);
        }

        private void drawClock(Canvas c) {
            if (!drawnScene.hasProgress()) return;
            p.center(c, clockLabel, width - controlLeft() - 69, panelY() + 55, 17, palette.text, false, 138);
        }

        private void updateMarkers() {
            markerCount = 0;
            markerDuration = duration;
            if (duration <= 0 || live) return;
            int capacity = size(segments) * 2;
            if (markerBounds.length < capacity) {
                markerBounds = new float[capacity];
                markerColors = new int[capacity];
            }
            for (int i = 0; i < size(segments); i++) {
                JSONObject span = segments.optJSONObject(i);
                if (span == null) continue;
                double from = span.optDouble("start"), to = span.optDouble("end");
                if (!Double.isFinite(from) || !Double.isFinite(to) || to < from || from >= duration || to < 0) continue;
                int index = 2 * markerCount++;
                markerBounds[index] = (float) Math.max(0, from / duration);
                markerBounds[index + 1] = (float) Math.min(1, to / duration);
                int color = palette.marker(value(span, "category"), span.optBoolean("skip"));
                markerColors[index] = color;
                markerColors[index + 1] = blend(color, 0xff505050);
            }
        }

        private void drawProgress(Canvas c) {
            if (!drawnScene.hasProgress() || live) return;
            float y = panelY() + 75, x = controlLeft(), w = controlTrackWidth();
            float fill = w * progressPx / trackWidthPx;
            if (seekFocused) p.box(c, x - 3, y - 5, w + 6, 18, 8, palette.accent);
            p.box(c, x, y, w, 8, 4, palette.rail);
            if (progressPx > 0) p.box(c, x, y, fill, 8, 4, palette.accent);
            for (int i = 0; i < 2 * markerCount; i += 2) {
                float left = w * markerBounds[i], right = Math.min(w, Math.max(left + 1, w * markerBounds[i + 1]));
                float split = Math.max(left, Math.min(right, fill));
                if (split > left) p.box(c, x + left, y, split - left, 8, 0, markerColors[i]);
                if (split < right) p.box(c, x + split, y, right - split, 8, 0, markerColors[i + 1]);
            }
            if (seekFocused) p.dot(c, x + fill, y + 4, 6, palette.text);
        }

        private String heading() { return title.isEmpty() ? tr("Now playing") : title; }

        private String playbackInfo() {
            String state = loading ? tr("Loading…") : playing ? tr("Playing") : tr("Paused");
            StringBuilder details = new StringBuilder(state);
            if (!audioOnly) {
                append(details, channel);
                append(details, quality);
                if (hdr) append(details, "HDR");
                append(details, video);
            }
            append(details, audio);
            append(details, audioLabel);
            return details.toString();
        }

        private void append(StringBuilder details, String value) {
            if (!value.isEmpty()) details.append("  ·  ").append(value);
        }

        private void drawNowPlaying(Canvas c) {
            float w = Math.min(width - 2 * MARGIN, 670), y = height - 122;
            p.box(c, MARGIN, y, w, 90, 12, alpha(palette.panel, 229));
            p.text(c, loading ? tr("Loading…") : tr("Now playing"), MARGIN + 18, y + 30,
                    17, palette.accent, true, w - 36);
            p.text(c, loading ? heading() : notice, MARGIN + 18, y + 67, 27, palette.text, true, w - 36);
        }

        private String listTitle() {
            switch (nav.menu()) {
                case PLAYLISTS: return tr("Playlists");
                case QUEUE: return playlistName.isEmpty() ? tr("Play order") : playlistName;
                case AUDIO: return tr("Audio track");
                case SUBTITLES: return tr("Subtitles");
                case SETTINGS: return tr("Settings");
                case LANGUAGE: return tr("TV language");
                case THEME: return tr("TV theme");
                case DIM: return tr("Dim idle screen (seconds)");
                default: return "";
            }
        }

        private String dimLabel(int seconds) { return seconds == 0 ? tr("Off") : Integer.toString(seconds); }

        private void drawList(Canvas c) {
            float w = nav.listWidth(), x = (width - w) / 2, y = nav.listY(), top = nav.listTop();
            int count = nav.listCount(), visible = nav.listVisibleRows(), listStart = nav.listStart();
            p.box(c, x, y, w, nav.listHeight(), 17, palette.panel);
            p.text(c, listTitle(), x + 16, y + 40, 27, palette.text, true, w - (visible < count ? 145 : 32));
            if (visible < count) {
                String range = (listStart + 1) + "–" + (listStart + visible) + " / " + count;
                p.center(c, range, x + w - 74, y + 34, 16, palette.muted, false, 108);
            }
            if (visible == 0) p.center(c, nav.menu() == Menu.QUEUE ? tr("No clips yet") : tr("Empty"),
                    width / 2, top + row / 2, 20, palette.muted, false, w - 24);
            for (int i = 0; i < visible; i++) drawListRow(c, listStart + i,
                    x + 12, top + i * (row + 4), w - 24);
            button(c, tr("Back"), x + 12, top + Math.max(1, visible) * (row + 4),
                    w - 24, row, nav.listFocus() == count, false);
        }

        private void drawListRow(Canvas c, int index, float x, float y, float w) {
            String name = "", detail = "";
            boolean selected = false;
            switch (nav.menu()) {
                case PLAYLISTS:
                    JSONObject list = rowAt(playlists, index);
                    name = value(list, "name");
                    if (list != null && list.has("count")) detail = Integer.toString(list.optInt("count"));
                    selected = playlistKey.equals(value(list, "key"));
                    break;
                case QUEUE:
                    JSONObject item = rowAt(queue, index);
                    name = value(item, "title");
                    if (name.isEmpty()) name = tr("Untitled");
                    detail = value(item, "channel");
                    selected = selectedKey.equals(value(item, "key"));
                    break;
                case AUDIO:
                    name = index == 0 ? tr("Auto") : trackLabel(audioTracks, index - 1);
                    selected = selectedAudio(index);
                    break;
                case SUBTITLES:
                    name = index == 0 ? tr("Off") : trackLabel(captions, index - 1);
                    selected = selectedCaption(index);
                    break;
                case SETTINGS:
                    if (index == 0) {
                        name = tr("TV language");
                        detail = TvStrings.name(strings.selected());
                    } else if (index == 1) {
                        name = tr("TV theme");
                        detail = palette.light ? tr("Light") : tr("Dark");
                    } else {
                        name = tr("Dim idle screen (seconds)");
                        detail = dimLabel(dimSeconds);
                    }
                    break;
                case LANGUAGE: name = TvStrings.name(index); selected = index == strings.selected(); break;
                case THEME: name = index == 0 ? tr("Dark") : tr("Light"); selected = palette.light == (index == 1); break;
                case DIM:
                    name = dimLabel(index < DIM_SECONDS.length ? DIM_SECONDS[index] : dimSeconds);
                    selected = currentDim() == index;
                    break;
                default: break;
            }
            buttonBase(c, x, y, w, row, index == nav.listFocus(), false);
            if (selected) p.dot(c, x + 15, y + row / 2, 4, palette.accent);
            float secondaryWidth = detail.isEmpty() ? 0 : w * .27f;
            p.text(c, name, x + 29, y + row / 2 + 7, 19, palette.text, true, w - secondaryWidth - 44);
            if (!detail.isEmpty())
                p.center(c, detail, x + w - secondaryWidth / 2 - 9, y + row / 2,
                        17, palette.muted, false, secondaryWidth);
        }

        private float warningWidth() { return Math.min(width - MARGIN * 2, 740); }

        private void drawWarning(Canvas c) {
            if (warningLabel.isEmpty()) return;
            float w = warningWidth(), x = (width - w) / 2;
            p.box(c, x, warningY, w, 52, 10, alpha(palette.well, 245));
            p.wrap(c, warningLabel, x + 15, warningY + 21, 17, palette.text, w - 30, 2);
        }

        private void button(Canvas c, String label, float x, float y, float w, float h,
                            boolean selected, boolean primary) {
            buttonBase(c, x, y, w, h, selected, primary);
            p.center(c, label, x + w / 2, y + h / 2, 18, primary ? palette.ink : palette.text, true, w - 10);
        }

        private void buttonBase(Canvas c, float x, float y, float w, float h, boolean selected, boolean primary) {
            if (selected) {
                p.box(c, x - 2, y - 2, w + 4, h + 4, 10, palette.text);
                p.box(c, x + 1, y + 1, w - 2, h - 2, 7, primary ? palette.accent : palette.well);
            } else {
                p.box(c, x, y, w, h, 8, primary ? palette.accent : palette.raised);
            }
        }

        @Override public boolean onTouchEvent(MotionEvent event) {
            int action = event.getActionMasked();
            if (action == MotionEvent.ACTION_UP) syncTrackMenus();
            boolean wasProtected = isProtecting();
            String command = nav.event(TOUCH, action, 0, event.getX(), event.getY(), position, null);
            boolean consumed = nav.consumed(), tapped = nav.tapped();
            boolean redraw = wasProtected != isProtecting() || action != MotionEvent.ACTION_DOWN || nav.scrub() >= 0;
            finishNavigation(command, false);
            if (tapped) performClick();
            if (redraw) refresh(0);
            return consumed;
        }
    }
}

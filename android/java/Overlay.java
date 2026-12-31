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
import android.util.SparseArray;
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
            STOP = 11, UNDO = 12, STOP_MUSIC = 13, PHOTO_LAYOUT = 14, VIDEO_QUALITY = 15, SEEK = 16;
    private static final int NONE = -1, SCENE_CELL = 20, AUTO_RESOLUTION_ROWS = 2;
    private static final float MARGIN = 30;
    private static final long MESSAGE_TIMEOUT = 8000, NOTICE_TIMEOUT = 3200;
    private static final int PLAYBACK_CHANGED = 1, AUDIO_CHANGED = 2, ADDRESS_CHANGED = 4,
            LIST_CHANGED = 8, BUTTON_LABELS_CHANGED = 16, MARK_MOVED = 32, APPEARANCE_CHANGED = 64,
            PHOTO_CHANGED = 128, SEGMENTS_CHANGED = 256, SCENES_CHANGED = 512;

    private enum Scene {
        HIDDEN(0), IDLE(ADDRESS_CHANGED | BUTTON_LABELS_CHANGED), CONNECT(ADDRESS_CHANGED),
        MENU(LIST_CHANGED), AUDIO(PLAYBACK_CHANGED | AUDIO_CHANGED | SCENES_CHANGED),
        AUDIO_CONTROLS(PLAYBACK_CHANGED | AUDIO_CHANGED | SCENES_CHANGED), CONTROLS(PLAYBACK_CHANGED),
        PHOTOS(PHOTO_CHANGED | PLAYBACK_CHANGED), PHOTO_INFO(PHOTO_CHANGED | PLAYBACK_CHANGED),
        NOTICE(PLAYBACK_CHANGED), PROTECTED(MARK_MOVED);

        final int contentMask;

        Scene(int contentMask) { this.contentMask = contentMask; }

        boolean hasControls() { return this == CONTROLS || this == AUDIO_CONTROLS || this == PHOTOS; }
        boolean hasProgress() { return this == CONTROLS || this == AUDIO_CONTROLS; }
        boolean hasVideoTitle() { return this == CONTROLS || this == NOTICE; }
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
    private final Runnable clearQualityNotice = this::clearQualityNotice;
    private final Runnable photoClock = this::tickPhotoClock;
    private String itemKey = "", title = "", channel = "", nextTitle = "";
    private boolean titleAnnounced, titleNotice;
    private String url = "", deviceName = "";
    private int recommendedHeight = -1, recommendedFps;
    private String clientCount = "0";
    private String message = "", error = "", qualityNotice = "";
    private String video = "", audio = "", audioLabel = "", audioLanguage = "";
    private int videoWidth, videoHeight;
    private double videoFps;
    private String subtitle = "", subtitleId = "", audioId = "";
    private int audioIndex = NONE, captionIndex = NONE;
    private String photoTitle = "", photoName = "", photoError = "", photoLayout = "", photoDate = "";
    private String ambientTime = "", ambientDate = "";
    private SimpleDateFormat ambientTimeFormat, ambientDateFormat;
    private final Date clockDate = new Date();
    private boolean photoClockScheduled;
    private String playlistKey = "", playlistName = "", selectedKey = "", lastPhysical = "";
    private JSONArray captions, audioTracks, playlists, queue, segments, videoOptions;
    private SparseArray<Double> videoTiers = new SparseArray<>(0);
    private boolean youtubeVideo, preferSdr, preferFps;
    private int maxHeight;
    private JSONObject appliedSettings, remoteMap;
    private int volume = 55;
    private TvPaint.Palette palette = TvPaint.DARK;
    private boolean photoActive, photoPaused, photoLoading, photoMusic, live, undoSkip, reducedMotion;
    private boolean photoFill;
    private int photoIndex, photoCount, dimSeconds = 85;
    private Bitmap qr, artwork;
    private LiveStill liveStill;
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
        nav.rows(Menu.RESOLUTION, AUTO_RESOLUTION_ROWS, 0);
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
            String name = value(rowAt(playlists, playlistRow), "name");
            if (!playlistName.equals(name)) changed |= AUDIO_CHANGED;
            playlistName = name;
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

    boolean update(JSONObject status, JSONObject plan, boolean playRequested, JSONArray videoOptions,
                   boolean qualityNoticePending) {
        if (status == null) return false;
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
        String newVideo = matched ? value(status, "video") : "";
        int newWidth = matched ? status.optInt("video_width") : 0;
        int newHeight = matched ? status.optInt("video_height") : 0;
        double newFps = matched ? status.optDouble("video_fps", 0) : 0;
        String newAudio = matched ? value(status, "audio") : "";
        String newAudioLabel = matched ? value(status, "audio_label") : "";
        String newAudioLanguage = matched ? value(status, "audio_language") : "";
        String newSubtitle = matched ? status.optString("subtitle", "") : "";
        boolean newHdr = matched && status.optBoolean("hdr");
        boolean youtubeLive = matched && status.has("youtube_live") ? status.optBoolean("youtube_live")
                : item != null && item.optBoolean("youtube_live");
        boolean newLive = youtubeLive || "live".equals(value(item, "provider"))
                || item != null && item.optBoolean("live") || matched && status.optBoolean("live");
        String newChannel = value(item, "channel");
        double newPosition = matched ? Math.max(0, status.optDouble("position", 0))
                : Math.max(0, item == null ? 0 : item.optDouble("resume", 0));
        double newDuration = matched ? status.optDouble("duration", 0) : 0;
        if (youtubeLive) newDuration = 0;
        else if (newDuration <= 0 && item != null) newDuration = item.optDouble("duration", 0);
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
        int oldQualityFocus = menu == Menu.RESOLUTION ? nav.listFocus() : NONE;
        int focusedHeight = resolutionHeight(oldQualityFocus);
        youtubeVideo = item != null && !item.optBoolean("local") && !item.optString("id").startsWith("local:")
                && (item.isNull("provider") || "youtube".equals(item.optString("provider")));
        boolean showTiers = youtubeVideo && matched && !newAudioOnly && !newLive && !photoActive;
        int qualityChanges = updateVideoSettings(showTiers ? videoOptions : null, plan);
        int qualityHighlight = NONE;
        if ((qualityChanges & QUALITY_ROWS_CHANGED) != 0 && oldQualityFocus >= AUTO_RESOLUTION_ROWS) {
            // Keep the focused tier, not its index. If it disappeared, land on Back.
            int row = resolutionRow(focusedHeight);
            qualityHighlight = row >= 0 ? row : AUTO_RESOLUTION_ROWS + videoTiers.size();
        }
        if (qualityChanges != 0) changed |= LIST_CHANGED;
        boolean captionChanged = !subtitle.equals(newSubtitle) || !subtitleId.equals(newSubtitleId);
        boolean audioChanged = !audioId.equals(newAudioId);
        if (menu == Menu.SUBTITLES && (captionChanged || !sameTracks(captions, newCaptions))
                || menu == Menu.AUDIO && (audioChanged || !sameTracks(audioTracks, newAudioTracks)))
            changed |= LIST_CHANGED;
        int newAudioIndex = audioChanged || audioTracks != newAudioTracks
                ? trackIndex(newAudioTracks, audioIndex, newAudioId, "") : audioIndex;
        int newCaptionIndex = captionChanged || captions != newCaptions
                ? trackIndex(newCaptions, captionIndex, newSubtitleId, newSubtitle) : captionIndex;
        boolean changedLoading = newLoading != loading, changedTitle = !title.equals(newTitle);
        if (changedScreen || (newPlaying || newLoading) != (playing || loading)) changed |= BUTTON_LABELS_CHANGED;
        if (changedItem || changedScreen || changedPlay || changedLoading || newHdr != hdr || changedTitle
                || !channel.equals(newChannel) || videoWidth != newWidth || videoHeight != newHeight
                || Double.compare(videoFps, newFps) != 0
                || !video.equals(newVideo) || !audio.equals(newAudio) || !audioLabel.equals(newAudioLabel)
                || !audioLanguage.equals(newAudioLanguage) || audioChanged || captionChanged
                || !sameTrack(audioTracks, audioIndex, newAudioTracks, newAudioIndex)
                || !sameTrack(captions, captionIndex, newCaptions, newCaptionIndex))
            changed |= PLAYBACK_CHANGED;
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
        video = newVideo;
        videoWidth = newWidth;
        videoHeight = newHeight;
        videoFps = newFps;
        audio = newAudio;
        audioLabel = newAudioLabel;
        audioLanguage = newAudioLanguage;
        audioIndex = newAudioIndex;
        captionIndex = newCaptionIndex;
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

        if (changedItem) clearScenes();
        if (changedItem || idle) titleAnnounced = false;
        if (changedItem || idle || audioOnly || photoActive) dismissNotice();
        nav.rows(Menu.AUDIO, 1 + size(audioTracks), nav.selected(Menu.AUDIO));
        nav.rows(Menu.SUBTITLES, 1 + size(captions), nav.selected(Menu.SUBTITLES));
        syncNavigation((changedItem ? ITEM_RESET : 0) | ((changed & PHOTO_CHANGED) != 0 ? PHOTO_RESET : 0)
                | (qualityChanges & QUALITY_ROWS_CHANGED), qualityHighlight, true);
        if (playing && !audioOnly && !photoActive && !titleAnnounced) {
            titleAnnounced = true;
            if (SCENES[nav.scene()] == Scene.HIDDEN) {
                titleNotice = true;
                view.postDelayed(clearNotice, NOTICE_TIMEOUT);
            }
        }
        String code = playing && !audioOnly && !photoActive && !live ? value(status, "quality_notice") : "";
        if (changedItem || !qualityNotice.equals(code)) dismissQualityNotice();
        boolean announced = qualityNoticePending && !code.isEmpty();
        if (announced) {
            dismissQualityNotice();
            qualityNotice = code;
            view.postDelayed(clearQualityNotice, NOTICE_TIMEOUT);
        }
        if (setArtwork(!photoActive && !idle && audioOnly ? value(item, "id") : "")) changed |= AUDIO_CHANGED;
        if ((changed & PHOTO_CHANGED) != 0) schedulePhotoClock();
        view.refresh(changed);
        return announced;
    }

    void liveStill(LiveStill still) {
        liveStill = still;
        stillChanged();
    }

    void stillChanged() { view.refresh(PLAYBACK_CHANGED); }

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
        if (!resumed) dismissQualityNotice();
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
                | (qr != null ? QR_READY : 0) | (reducedMotion ? REDUCED_MOTION : 0)
                | (youtubeVideo ? YOUTUBE_VIDEO : 0);
        nav.inputs(flags, volume, dimSeconds);
        if (nav.sync(resets, highlight, position, duration, confirmSeek)) scheduleNavigation();
    }

    private int updateVideoSettings(JSONArray options, JSONObject plan) {
        boolean sdr = plan != null && plan.optBoolean("prefer_sdr");
        boolean fps = appliedSettings != null && appliedSettings.optBoolean("prefer_fps");
        int height = appliedSettings == null ? 0 : appliedSettings.optInt("max_height");
        if (videoOptions == options && sdr == preferSdr && fps == preferFps && height == maxHeight) return 0;
        int changes = LIST_CHANGED;
        if (videoOptions != options || options != null && sdr != preferSdr) {
            videoOptions = options;
            SparseArray<Double> tiers = new SparseArray<>(size(options));
            for (int i = 0; i < size(options); i++) {
                JSONObject option = rowAt(options, i);
                if (option == null || sdr && option.optBoolean("hdr")) continue;
                int h = option.optInt("height");
                if (h <= 0) continue;
                double rate = option.optDouble("fps", 0);
                if (!Double.isFinite(rate) || rate < 0) rate = 0;
                Double oldRate = tiers.get(h);
                if (oldRate == null || rate > oldRate) tiers.put(h, rate);
            }
            if (!sameResolutionHeights(videoTiers, tiers)) changes |= QUALITY_ROWS_CHANGED;
            videoTiers = tiers;
        }
        preferSdr = sdr;
        preferFps = fps;
        maxHeight = height;
        nav.rows(Menu.DYNAMIC_RANGE, 2, preferSdr ? 1 : 0);
        nav.rows(Menu.RESOLUTION, AUTO_RESOLUTION_ROWS + videoTiers.size(), selectedResolution());
        return changes;
    }

    private static boolean sameResolutionHeights(SparseArray<Double> a, SparseArray<Double> b) {
        if (a.size() != b.size()) return false;
        for (int i = 0; i < a.size(); i++) if (a.keyAt(i) != b.keyAt(i)) return false;
        return true;
    }

    private int resolutionHeight(int row) {
        int index = videoTiers.size() - 1 - (row - AUTO_RESOLUTION_ROWS);
        return row >= AUTO_RESOLUTION_ROWS && index >= 0 ? videoTiers.keyAt(index) : 0;
    }

    private int resolutionRow(int height) {
        int index = videoTiers.indexOfKey(height);
        return index < 0 ? NONE : AUTO_RESOLUTION_ROWS + videoTiers.size() - 1 - index;
    }

    private int selectedResolution() {
        if (maxHeight <= 0) return preferFps ? 1 : 0;
        return preferFps ? NONE : resolutionRow(maxHeight);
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
        int height = device == null ? -1 : device.optInt("max_height", -1);
        int fps = device == null ? 0 : device.optInt("fps");
        boolean changedUrl = !newUrl.equals(this.url);
        if (!changedUrl && qr == this.qr && newName.equals(deviceName)
                && height == recommendedHeight && fps == recommendedFps) return;
        if (idle && changedUrl && this.url.isEmpty()) interact();
        this.url = newUrl;
        this.qr = qr;
        deviceName = newName;
        recommendedHeight = height;
        recommendedFps = fps;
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
        dismissQualityNotice();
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
            if (command.has("_height_row")) {
                int height = resolutionHeight(command.getInt("_height_row"));
                if (height <= 0) return null;
                command.remove("_height_row");
                command.getJSONObject("patch").put("max_height", height);
            }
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
        int count = size(old);
        if (count != size(next)) return false;
        for (int i = 0; i < count; i++) if (!sameTrack(old, i, next, i)) return false;
        return true;
    }

    private static boolean sameTrack(JSONArray old, int i, JSONArray next, int j) {
        if (i == j && (i == NONE || old == next)) return true;
        JSONObject a = rowAt(old, i), b = rowAt(next, j);
        return trackLanguage(old, i).equals(trackLanguage(next, j))
                && value(a, "label").equals(value(b, "label")) && value(a, "id").equals(value(b, "id"));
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

    private static int trackIndex(JSONArray rows, int previous, String id, String language) {
        if (id.isEmpty() && language.isEmpty()) return NONE;
        int count = size(rows);
        if (previous >= 0 && previous < count && matchesTrack(rows, previous, id, language)) return previous;
        for (int i = 0; i < count; i++) if (matchesTrack(rows, i, id, language)) return i;
        return NONE;
    }

    private static boolean matchesTrack(JSONArray rows, int index, String id, String language) {
        return id.isEmpty() ? language.equals(trackLanguage(rows, index)) : id.equals(value(rowAt(rows, index), "id"));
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
        return tag.isEmpty() ? value(rowAt(rows, index), "id") : languageLabel(tag);
    }

    private String languageLabel(String tag) {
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

    private void clearNotice() {
        titleNotice = false;
        view.refresh(0);
    }

    private void dismissNotice() {
        if (!titleNotice) return;
        titleNotice = false;
        view.removeCallbacks(clearNotice);
    }

    private void clearQualityNotice() {
        dismissQualityNotice();
        view.refresh(0);
    }

    private void dismissQualityNotice() {
        if (qualityNotice.isEmpty()) return;
        qualityNotice = "";
        view.removeCallbacks(clearQualityNotice);
    }

    private String qualityNoticeLabel(String code) {
        String reason;
        switch (code) {
            case "timeout": reason = tr("Higher quality check timed out."); break;
            case "unavailable": reason = tr("Could not check higher qualities."); break;
            case "limited": reason = tr("YouTube offered only lower quality this time."); break;
            case "rejected": reason = tr("The higher-quality stream was unavailable."); break;
            default: return "";
        }
        String format = videoFormat();
        return format.isEmpty() ? reason : format + "  ·  " + reason;
    }

    private String videoFormat() {
        return OverlayVideoDetails.format(videoWidth, videoHeight, strings.frameRate(videoFps), hdr, video);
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
            case VIDEO_QUALITY: return tr("Video quality");
            case UNDO: return tr("Undo skip");
            case SEEK: return tr("Seek");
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
            case PHOTO_LAYOUT: case VIDEO_QUALITY: return Icon.VIDEO;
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
        private static final float TITLE_BASELINE = 32, INFO_BASELINE = 59, INFO_SIZE = 17;
        private static final float VIDEO_INFO_SIZE = 16, LABEL_GAP = 12;
        private static final float VIDEO_GAP = 7, VIDEO_TRACK_ICON = 18, VIDEO_MIN_SIZE = 12;
        private static final float SCRUB_RADIUS = 5.5f;
        private static final float TOP_STACK_GAP = 6, WARNING_HEIGHT = 52, LOADING_HEIGHT = 30;

        private final TvPaint p = new TvPaint();
        private final Region content, buttonBases, focusRing, buttonIcons, actionLabel, clock, progress, warning;
        private final int[] buttons = new int[SEEK];
        private float width = 960, height = 540, scale = 1, origin, density;
        private boolean stacked, measuredCompactVideo;
        private int buttonMask, buttonCount, measuredRows;
        private int viewportWidth = -1, viewportHeight = -1;
        private float row = 54;

        private Scene drawnScene = Scene.HIDDEN;
        private Menu drawnMenu = Menu.NONE;
        private int background, drawnFocus = NONE, drawnListFocus, drawnListStart, drawnSceneCell = NONE;
        private int progressPx, markerCount;
        private float[] markerBounds = new float[0];
        private int[] markerColors = new int[0];
        private double markerDuration;
        private boolean seekFocused, drawnLive, drawnRail;
        private long elapsedSecond = -1, totalSecond = -1;
        private String clockLabel = "", totalLabel = "";
        private String warningText = "", warningLabel = "";
        private boolean warningIsQualityNotice;
        private float warningY;

        Display(Activity activity) {
            super(activity);
            setFocusable(true);
            setClickable(true);
            setContentDescription("LineUp");
            content = new Region(activity, this::drawContent);
            clock = new Region(activity, this::drawClock);
            progress = new Region(activity, this::drawProgress, true);
            buttonBases = new Region(activity, this::drawButtonBases);
            focusRing = new Region(activity, this::drawPlaybackFocus);
            focusRing.setAlpha(0);
            buttonIcons = new Region(activity, this::drawButtonIcons);
            actionLabel = new Region(activity, this::drawActionLabel);
            warning = new Region(activity, this::drawWarning);
        }

        void refresh(int changed) {
            Scene scene = SCENES[nav.scene()];
            if (titleNotice) {
                if (scene == Scene.HIDDEN) scene = Scene.NOTICE;
                else dismissNotice();
            }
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
            if (transportGeometryChanged()) requestLayout();
            if (scene.hasControls() && !validSceneCell(focus)) buttonFocus = focus;
            boolean focusChanged = buttonFocus != drawnFocus;
            int sceneCell = validSceneCell(focus) && scene.hasControls() ? focus : NONE;
            int previousSceneCell = drawnSceneCell;
            String text = scene == Scene.PROTECTED ? "" : !message.isEmpty() ? message
                    : photoActive ? photoError : error;
            boolean qualityWarning = text.isEmpty() && !qualityNotice.isEmpty()
                    && (scene == Scene.HIDDEN || scene.hasVideoTitle());
            if (qualityWarning) text = qualityNotice;
            boolean warningVisibilityChanged = text.isEmpty() != warningText.isEmpty();
            boolean redrawContent = sceneChanged || fill != background || appearance || sceneCell != drawnSceneCell
                    || scene == Scene.IDLE && focusChanged || listMoved || buttonsChanged
                    || scene.hasVideoTitle() && warningVisibilityChanged || (scene.contentMask & changed) != 0;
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

            boolean rail = scene.hasProgress() && !live && Double.isFinite(duration) && duration > 0;
            boolean railChanged = rail != drawnRail;
            drawnRail = rail;
            if (scene.hasProgress()) {
                double scrub = nav.scrub();
                double time = scrub >= 0 ? scrub : shownPosition();
                long elapsed = live ? 0 : Math.max(0, (long) time);
                long total = rail ? (long) duration : -1;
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

                if (rail) {
                    int pixels = (int) Math.round(Math.max(0, viewportWidth) * Math.max(0, Math.min(1, time / duration)));
                    boolean seek = focus == SEEK || scrub >= 0;
                    boolean spans = railChanged || appearance || (changed & SEGMENTS_CHANGED) != 0
                            || markerDuration != duration;
                    if (spans) updateMarkers();
                    if (seek != seekFocused) actionLabel.invalidate();
                    if (pixels != progressPx || seek != seekFocused || spans) {
                        progressPx = pixels;
                        seekFocused = seek;
                        progress.invalidate();
                    }
                }
            } else if (progressChanged) {
                clock.invalidate();
            }
            if (!rail && railChanged) {
                if (seekFocused) actionLabel.invalidate();
                seekFocused = false;
                progress.invalidate();
            }

            float y = scene.hasVideoTitle() ? videoTitleBottom() + TOP_STACK_GAP
                    : !rail && (idle || audioOnly || menu != Menu.NONE) ? 3 : 12;
            boolean textChanged = warningIsQualityNotice != qualityWarning || !warningText.equals(text);
            if (textChanged || appearance || qualityWarning && (changed & PLAYBACK_CHANGED) != 0) {
                warningText = text;
                warningIsQualityNotice = qualityWarning;
                String label = (qualityWarning ? qualityNoticeLabel(text) : strings.message(text)).replace('\n', ' ');
                if (!label.equals(warningLabel) || appearance) warning.invalidate();
                warningLabel = label;
            }
            if (!text.isEmpty() && y != warningY) warning.invalidate();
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
            return true;
        }

        int indexOf(int control) {
            for (int i = 0; i < buttonCount; i++) if (buttons[i] == control) return i;
            return NONE;
        }

        private boolean compactVideo() { return nav.videoBaseline() > 0; }

        private boolean transportGeometryChanged() {
            return measuredRows != nav.buttonRows() || measuredCompactVideo != compactVideo();
        }

        @Override protected void onMeasure(int widthSpec, int heightSpec) {
            int w = MeasureSpec.getSize(widthSpec), h = MeasureSpec.getSize(heightSpec);
            setMeasuredDimension(w, h);
            float newDensity = getResources().getDisplayMetrics().density;
            boolean viewportChanged = w != viewportWidth || h != viewportHeight || newDensity != density;
            if (!viewportChanged && !transportGeometryChanged()) return;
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
            measuredRows = nav.buttonRows();
            measuredCompactVideo = compactVideo();
            width = nav.width();
            scale = nav.scale();
            p.setUiScale(scale);
            origin = nav.origin();
            height = nav.height();
            row = nav.row();
            float right = controlRight(), y = panelY();
            float clockY = y + clockBaseline();
            clock.measureRegion(right - nav.clockWidth() - 2, clockY - 19, right + 2, clockY + 11);
            int railBottom = (int) Math.ceil(nav.railHeightPx() / 2 + SCRUB_RADIUS * scale);
            progress.measureAt(0, 0, w, Math.min(h, railBottom));
            float firstX = controlLeft(), firstY = rowTop(), lastY = firstY + measuredRows * row;
            buttonBases.measureRegion(firstX - 2, firstY - 2, right + 2, lastY + 2);
            buttonIcons.measureRegion(firstX - 2, firstY - 2, right + 2, lastY + 2);
            focusRing.measureRegion(firstX - 2, firstY - 2, firstX + controlWidth() + 2, firstY + row + 2);
            float actionX = actionRight(), actionY = y + actionBaseline();
            actionLabel.measureRegion(actionX - nav.actionWidth() - 2, actionY - 20, actionX + 2, actionY + 11);
            float warningLeft = (width - warningWidth()) / 2;
            warning.measureRegion(warningLeft - 1, 2, width - warningLeft + 1,
                    videoTitleBottom() + TOP_STACK_GAP + WARNING_HEIGHT + 1);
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
            private final boolean physical;
            private int left, top;

            Region(Activity activity, Consumer<Canvas> draw) { this(activity, draw, false); }

            Region(Activity activity, Consumer<Canvas> draw, boolean physical) {
                super(activity);
                this.draw = draw;
                this.physical = physical;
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
                if (physical) {
                    draw.accept(c);
                    return;
                }
                c.save();
                c.translate(origin - left, -top);
                c.scale(scale, scale);
                draw.accept(c);
                c.restore();
            }
        }

        boolean coversVideo() { return background >>> 24 == 255; }

        boolean hasUi() { return drawnScene != Scene.HIDDEN || !warningLabel.isEmpty(); }

        float topOverlayBottom() {
            float bottom = liveStill == null ? 0 : liveStill.badgeBottom();
            if (!warningLabel.isEmpty()) return Math.max(bottom, (warningY + WARNING_HEIGHT) * scale);
            if (drawnScene.hasVideoTitle()) {
                float titleBottom = videoTitleBottom() + (showLoadingBadge() ? TOP_STACK_GAP + LOADING_HEIGHT : 0);
                return Math.max(bottom, titleBottom * scale);
            }
            if (!drawnRail) return bottom;
            float rail = nav.railHeightPx();
            return Math.max(bottom, seekFocused ? Math.max(rail, rail / 2 + SCRUB_RADIUS * scale) : rail);
        }

        void drawPreview(Canvas c) {
            c.save();
            c.clipRect(0, 0, getWidth(), getHeight());
            c.save();
            c.translate(origin, 0);
            c.scale(scale, scale);
            drawContent(c);
            drawClock(c);
            drawButtonBases(c);
            int index = indexOf(drawnFocus);
            if (drawnScene.hasControls() && index >= 0) controlRing(c, buttonX(index), buttonY(index));
            drawButtonIcons(c);
            drawActionLabel(c);
            drawWarning(c);
            c.restore();
            drawProgress(c);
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
                case CONTROLS: drawVideoTitle(c); drawControls(c); break;
                case PHOTOS: drawPhotoInfo(c); drawControls(c); break;
                case PHOTO_INFO: drawPhotoInfo(c); break;
                case NOTICE: drawVideoTitle(c); break;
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
                p.wrap(c, strings.recommendation(recommendedHeight, recommendedFps),
                        x, y + 245, 16, palette.muted, textW, 2);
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
            String detail = tr("NOW LISTENING");
            brand(c, MARGIN, y, detail);
            float x = MARGIN, aw = width - 2 * MARGIN;
            if (!playlistName.isEmpty()) {
                float available = aw - 151 - LABEL_GAP - p.textWidth(detail, 16, true);
                if (available >= 50) p.right(c, playlistName, width - MARGIN, y + 24, 16,
                        palette.muted, false, Math.min(355, available));
            }
            boolean scenes = showScenes();
            float ah = Math.max(52, panelY() - (scenes ? 285 : 190));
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
            float lower = (scenes ? nav.sceneY() : panelY()) - 10;
            p.wrap(c, heading(), tx, ty + 34, 26, palette.text, tw, ty + 68 < lower ? 2 : 1);
            if (!stacked && !nextTitle.isEmpty() && ty + 100 < lower) {
                p.wrap(c, fmt("Up next: {title}", "title", nextTitle), tx, ty + 100,
                        19, palette.muted, tw, ty + 125 < lower ? 2 : 1);
            }
            if (scenes) drawSceneStrip(c);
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
                if (drawnScene.hasControls()) y = Math.min(y, panelY() - 185);
                p.box(c, left, 0, width - left + origin / scale, height, 0, palette.page);
                p.text(c, tr("LINEUP  /  AMBIENT"), x, y, 16, palette.accent, true, w);
                p.text(c, ambientTime, x - 3, y + 76, stacked ? 47 : 67, palette.text, true, w + 3);
                p.wrap(c, ambientDate, x, y + 107, 18, palette.muted, w, 2);
                p.box(c, x, y + 145, 30, 2, 1, palette.outline);
                p.text(c, photoName, x, y + 174, 19, palette.text, false, w);
            } else if (!drawnScene.hasControls()
                    && ("frame".equals(photoLayout) || "memories".equals(photoLayout) || "music".equals(photoLayout))) {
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
                    String date = photoDay();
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

        private String photoDay() {
            return photoDate.length() >= 10 && photoDate.charAt(4) == '-' && photoDate.charAt(7) == '-'
                    ? photoDate.substring(0, 10) : photoDate;
        }

        private float panelY() { return nav.panelY(); }
        private float controlLeft() { return nav.controlLeft(); }
        private float controlRight() { return controlLeft() + nav.contentWidth(); }
        private float controlWidth() { return nav.buttonWidth(); }
        private float rowTop() { return nav.rowTop(); }
        private float actionRight() { return controlRight() - (compactVideo() ? nav.clockWidth() + LABEL_GAP : 0); }
        private float actionBaseline() { return compactVideo() ? nav.videoBaseline() : TITLE_BASELINE; }
        private float clockBaseline() { return compactVideo() ? nav.videoBaseline() : INFO_BASELINE; }

        private void drawControls(Canvas c) {
            float inset = nav.panelInset(), y = panelY(), x = controlLeft(), textW = nav.contentWidth();
            p.box(c, inset, y, width - inset * 2, nav.panelHeight(), nav.panelRadius(),
                    alpha(palette.panel, nav.panelOpacity()));
            if (drawnScene == Scene.CONTROLS) {
                if (!showingStill()) {
                    drawVideoHeader(c, x, y + nav.videoBaseline(), actionRight() - nav.actionWidth() - LABEL_GAP - x);
                }
                return;
            }
            float titleWidth = textW - nav.actionWidth() - LABEL_GAP;
            float infoWidth = textW - nav.clockWidth() - LABEL_GAP;
            if (photoActive) {
                String heading = photoTitle.isEmpty() ? photoName : photoTitle;
                p.text(c, heading.isEmpty() ? tr("Photos") : heading, x, y + TITLE_BASELINE,
                        24, palette.text, true, titleWidth);
                StringBuilder details = new StringBuilder(heading.isEmpty() ? tr("Slideshow") : tr("Photos"));
                if (photoLoading || photoPaused) append(details, photoLoading ? tr("Loading…") : tr("Paused"));
                if ("music".equals(photoLayout)) {
                    append(details, photoMusic && !title.isEmpty() ? title : tr("No music playing"));
                } else if ("frame".equals(photoLayout) || "memories".equals(photoLayout)) {
                    append(details, photoDay());
                }
                p.text(c, details.toString(), x, y + INFO_BASELINE, INFO_SIZE, palette.muted, false, infoWidth);
                if (photoCount > 0) p.right(c, (photoIndex + 1) + " / " + photoCount,
                        controlRight(), y + INFO_BASELINE, INFO_SIZE, palette.text, false, nav.clockWidth());
                return;
            }
            p.text(c, audioOnly && !channel.isEmpty() ? channel : heading(), x, y + TITLE_BASELINE,
                    24, palette.text, true, titleWidth);
            drawAudioInfo(c, x, y + INFO_BASELINE, infoWidth);
        }

        private void drawVideoHeader(Canvas c, float x, float y, float w) {
            String format = videoFormat();
            String videoCodec = OverlayVideoDetails.videoCodec(video);
            String audioCodec = OverlayVideoDetails.audioCodec(audio);
            String track = videoTrackLabel(audioTracks, audioIndex, "");
            if (track.isEmpty()) track = videoTrackLabel(audioLabel, audioLanguage);
            if (track.isEmpty()) track = audioCodec.isEmpty() ? tr("Unknown") : audioCodec;
            String labelCodec = OverlayVideoDetails.audioCodec(track);
            if (!labelCodec.isEmpty()) track = labelCodec;
            String caption = selectedCaption(0) ? tr("Off") : videoTrackLabel(captions, captionIndex, subtitle);
            if (caption.isEmpty()) caption = tr("On");

            float size = VIDEO_INFO_SIZE, right = x + w;
            float formatWidth = p.textWidth(format, size, false);
            float audioWidth = p.textWidth(track, size, false);
            float captionWidth = p.textWidth(caption, size, false);
            float fixed = 2 * VIDEO_TRACK_ICON + VIDEO_GAP * (format.isEmpty() ? 1 : 2);
            // Keep the entire format group and useful portions of both track labels on narrow screens.
            float minimum = formatWidth + Math.min(audioWidth, 52) + Math.min(captionWidth, 52);
            if (minimum > w - fixed) {
                size = Math.max(VIDEO_MIN_SIZE, size * (w - fixed) / minimum);
                formatWidth = p.textWidth(format, size, false);
                audioWidth = p.textWidth(track, size, false);
                captionWidth = p.textWidth(caption, size, false);
            }
            float trackSpace = Math.max(0, w - fixed - formatWidth);
            float audioFit = OverlayVideoDetails.audioWidth(trackSpace, audioWidth, captionWidth);
            float captionFit = Math.min(captionWidth, trackSpace - audioFit);
            if (!format.isEmpty()) {
                p.text(c, format, x, y, size, palette.text, false, formatWidth);
                x += formatWidth + VIDEO_GAP;
            }
            drawVideoTrack(c, Icon.AUDIO, track, x, y, size, audioFit);
            x += VIDEO_TRACK_ICON + audioFit + VIDEO_GAP;
            drawVideoTrack(c, Icon.SUBTITLE, caption, x, y, size, captionFit);
            x += VIDEO_TRACK_ICON + captionFit;
            if (loading && warningText.isEmpty()) {
                drawVideoExtra(c, tr("Loading…"), x, y, size, right, palette.accent);
            } else {
                x += drawVideoExtra(c, videoCodec, x, y, size, right, palette.muted);
                if (!track.equals(audioCodec)) drawVideoExtra(c, audioCodec, x, y, size, right, palette.muted);
            }
        }

        private String videoTrackLabel(JSONArray tracks, int index, String fallbackLanguage) {
            String language = trackLanguage(tracks, index);
            return videoTrackLabel(value(rowAt(tracks, index), "label"), language.isEmpty() ? fallbackLanguage : language);
        }

        private String videoTrackLabel(String label, String language) {
            label = label.trim();
            if (!label.isEmpty() && !label.equalsIgnoreCase(language)) return OverlayVideoDetails.singleLine(label);
            return language.isEmpty() || "und".equalsIgnoreCase(language) ? "" : languageLabel(language);
        }

        private void drawVideoTrack(Canvas c, Icon icon, String label, float x, float y, float size, float w) {
            p.icon(c, icon, x + 7, y - 6, 15, palette.muted);
            if (w > 0) p.text(c, label, x + VIDEO_TRACK_ICON, y, size, palette.muted, false, w);
        }

        private float drawVideoExtra(Canvas c, String text, float x, float y, float size, float right, int color) {
            if (text.isEmpty()) return 0;
            float w = p.textWidth(text, size, false);
            if (x + VIDEO_GAP + w > right) return 0;
            p.text(c, text, x + VIDEO_GAP, y, size, color, false, w);
            return VIDEO_GAP + w;
        }

        private float buttonX(int index) { return nav.buttonX(index); }
        private float buttonY(int index) { return nav.buttonY(index); }
        private float controlRadius() { return nav.controlRadius(); }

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
            String action = seekFocused ? label(SEEK) : drawnSceneCell != NONE ? tr("Audio scene preview")
                    : drawnFocus == NONE ? tr("Playback controls") : label(drawnFocus);
            float maxWidth = nav.actionWidth();
            p.right(c, action, actionRight(), panelY() + actionBaseline(),
                    compactVideo() ? videoValueSize(action, maxWidth, true) : INFO_SIZE,
                    palette.accent, true, maxWidth);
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
            float maxWidth = nav.clockWidth();
            p.right(c, clockLabel, controlRight(), panelY() + clockBaseline(),
                    compactVideo() ? videoValueSize(clockLabel, maxWidth, false) : INFO_SIZE,
                    palette.text, false, maxWidth);
        }

        private float videoValueSize(String text, float maxWidth, boolean bold) {
            float natural = p.textWidth(text, VIDEO_INFO_SIZE, bold);
            return natural > maxWidth ? Math.max(12, VIDEO_INFO_SIZE * (maxWidth - 1) / natural) : VIDEO_INFO_SIZE;
        }

        private void updateMarkers() {
            markerCount = 0;
            markerDuration = duration;
            int count = size(segments), capacity = count * 2;
            if (markerBounds.length < capacity) {
                markerBounds = new float[capacity];
                markerColors = new int[capacity];
            }
            for (int i = 0; i < count; i++) {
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
            if (!drawnRail || viewportWidth <= 0) return;
            float w = viewportWidth, h = nav.railHeightPx();
            float fill = progressPx;
            if (fill < w) p.box(c, fill, 0, w - fill, h, 0, Color.BLACK);
            if (fill > 0) p.box(c, 0, 0, fill, h, 0, palette.accent);
            for (int i = 0; i < 2 * markerCount; i += 2) {
                float left = Math.min(w - 1, w * markerBounds[i]);
                float right = Math.min(w, Math.max(left + 1, w * markerBounds[i + 1]));
                float split = Math.max(left, Math.min(right, fill));
                if (split > left) p.box(c, left, 0, split - left, h, 0, markerColors[i]);
                if (split < right) p.box(c, split, 0, right - split, h, 0, markerColors[i + 1]);
            }
            if (seekFocused) p.dot(c, fill, h / 2, SCRUB_RADIUS * scale, palette.text);
        }

        private String heading() { return title.isEmpty() ? tr("Now playing") : title; }

        private String sourceAudioLabel() {
            return !audioLabel.isEmpty() ? audioLabel : audioLanguage.isEmpty() ? "" : languageLabel(audioLanguage);
        }

        private void drawAudioInfo(Canvas c, float x, float y, float w) {
            String state = loading ? tr("Loading…") : playing ? tr("Playing") : tr("Paused");
            String track = audioLabel.isEmpty() && audioIndex != NONE ? trackLabel(audioTracks, audioIndex)
                    : sourceAudioLabel();
            float right = x + w, stateWidth = Math.min(p.textWidth(state, INFO_SIZE, false), w / 3);
            p.text(c, state, x, y, INFO_SIZE, palette.muted, false, stateWidth + 1);
            x += stateWidth + LABEL_GAP;
            if (!track.isEmpty() && right - x > 20 + LABEL_GAP) {
                p.icon(c, Icon.AUDIO, x + 8, y - 6, 16, palette.muted);
                float labelWidth = Math.min(right - x - 20 - LABEL_GAP, p.textWidth(track, INFO_SIZE, false) + 1);
                p.text(c, track, x + 20, y, INFO_SIZE, palette.muted, false, labelWidth);
                x += 20 + labelWidth + LABEL_GAP;
            }
            if (x < right) p.text(c, audio, x, y, INFO_SIZE, palette.muted, false, right - x);
        }

        private void append(StringBuilder details, String value) {
            if (value.isEmpty()) return;
            if (details.length() > 0) details.append("  ·  ");
            details.append(value);
        }

        private float videoTitleBottom() { return nav.videoTitleTop() + nav.videoTitleHeight(); }

        private boolean showingStill() { return live && liveStill != null && liveStill.active(); }

        private boolean showLoadingBadge() {
            return drawnScene == Scene.NOTICE && loading && warningText.isEmpty() && !showingStill();
        }

        private void drawVideoTitle(Canvas c) {
            float x = nav.panelInset(), w = width - 2 * x, y = nav.videoTitleTop();
            float padding = controlLeft() - x;
            int fill = alpha(palette.panel, nav.panelOpacity());
            float titleWidth = w;
            if (showingStill()) {
                float badgeLeft = liveStill.badgeLeft(y * scale, videoTitleBottom() * scale);
                titleWidth = Math.min(w, (badgeLeft - origin) / scale - x - TOP_STACK_GAP);
            }
            if (titleWidth > 2 * padding) {
                p.labelBox(c, OverlayVideoDetails.singleLine(heading()), x, y, titleWidth,
                        nav.videoTitleHeight(), padding, nav.videoTitleBaseline(), nav.videoTitleRadius(),
                        nav.videoTitleSize(), palette.text, fill);
            }
            if (showLoadingBadge()) {
                p.labelBox(c, tr("Loading…"), x, videoTitleBottom() + TOP_STACK_GAP, w, LOADING_HEIGHT,
                        padding, 20, nav.videoTitleRadius(), VIDEO_INFO_SIZE, palette.accent, fill);
            }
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
                case VIDEO_QUALITY: return label(VIDEO_QUALITY);
                case RESOLUTION: return tr("Maximum video resolution");
                case DYNAMIC_RANGE: return tr("Dynamic range");
                default: return "";
            }
        }

        private String dimLabel(int seconds) { return seconds == 0 ? tr("Off") : Integer.toString(seconds); }

        private String rangeLabel(boolean sdr) {
            return sdr ? tr("SDR only") : tr("Auto") + " (" + tr("HDR") + ")";
        }

        private String resolutionLabel(boolean fps) {
            return tr("Auto") + " · " + (fps ? tr("Frame rate") : tr("Resolution"));
        }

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
                case VIDEO_QUALITY:
                    if (index == 0) {
                        name = tr("Resolution");
                        detail = maxHeight <= 0 ? resolutionLabel(preferFps)
                                : maxHeight + "p" + (preferFps ? " · " + tr("Frame rate") : "");
                    } else {
                        name = tr("Dynamic range");
                        detail = rangeLabel(preferSdr);
                    }
                    break;
                case RESOLUTION:
                    if (index < AUTO_RESOLUTION_ROWS) {
                        name = resolutionLabel(index == 1);
                    } else {
                        int height = resolutionHeight(index);
                        name = height + "p";
                        detail = strings.frameRate(videoTiers.get(height));
                    }
                    selected = index == selectedResolution();
                    break;
                case DYNAMIC_RANGE:
                    name = rangeLabel(index == 1);
                    selected = preferSdr == (index == 1);
                    break;
                default: break;
            }
            buttonBase(c, x, y, w, row, index == nav.listFocus(), false);
            if (selected) p.dot(c, x + 15, y + row / 2, 4, palette.accent);
            float secondaryWidth = detail.isEmpty() ? 0 : w * (nav.menu() == Menu.VIDEO_QUALITY ? .48f : .27f);
            p.text(c, name, x + 29, y + row / 2 + 7, 19, palette.text, true, w - secondaryWidth - 44);
            if (!detail.isEmpty())
                p.center(c, detail, x + w - secondaryWidth / 2 - 9, y + row / 2,
                        17, palette.muted, false, secondaryWidth);
        }

        private float warningWidth() { return Math.min(width - MARGIN * 2, 740); }

        private void drawWarning(Canvas c) {
            if (warningLabel.isEmpty()) return;
            float w = warningWidth(), x = (width - w) / 2;
            p.box(c, x, warningY, w, WARNING_HEIGHT, 10, alpha(palette.well, 245));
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
            if (action == MotionEvent.ACTION_UP && nav.scrub() < 0) syncTrackMenus();
            if (action == MotionEvent.ACTION_POINTER_DOWN && nav.scrub() >= 0) action = MotionEvent.ACTION_CANCEL;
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

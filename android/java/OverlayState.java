package org.lineup.tv;

import android.os.SystemClock;

/** Main-thread owner of the Rust OSD. Canvas reads the local projection only. */
final class OverlayState {
    enum Menu { NONE, CONNECT, PLAYLISTS, QUEUE, AUDIO, SUBTITLES, SETTINGS, LANGUAGE, THEME, DIM }
    private static final Menu[] MENUS = Menu.values();
    static final int[] DIM_SECONDS = nativeDimPresets(), IDLE_BUTTONS = nativeIdleButtons();

    static final int SYNC = 0, RESIZE = 1, RESUME = 2, INTERACT = 3, TICK = 4, NAVIGATE = 5,
            KEY_DOWN = 6, KEY_UP = 7, TOUCH = 8;
    static final int ITEM_RESET = 1, PHOTO_RESET = 2;
    private static final int PLAYBACK_SAMPLE = 4;
    static final int IDLE = 1, AUDIO_ONLY = 2, PLAYING = 4, LOADING = 8, PHOTO = 16, PHOTO_PAUSED = 32,
            PHOTO_LOADING = 64, PHOTO_MUSIC = 128, PHOTO_FILL = 256, LIVE = 512, UNDO_SKIP = 1024,
            PLAY_REQUESTED = 2048, PHOTO_INFO = 4096, QR_READY = 8192, REDUCED_MOTION = 16384;

    // Fixed-size arrays are reused, including at the JNI boundary. Rust only
    // publishes new geometry when the inputs to layout actually change.
    private final int[] model = new int[3 + MENUS.length * 2];
    private final double[] frame = new double[16];
    private final float[] geometry = new float[26 + 2 * 15];
    private long handle;
    private double configuredDuration;
    private boolean dirty = true;

    OverlayState(boolean tv) { handle = nativeCreate(tv); }

    void release() {
        long owned = handle;
        handle = 0;
        nativeDrop(owned);
    }

    private void field(int index, int value) {
        if (model[index] == value) return;
        model[index] = value;
        dirty = true;
    }

    void inputs(int flags, int volume, int dim) {
        field(0, flags);
        field(1, volume);
        field(2, dim);
    }

    void rows(Menu menu, int count, int selected) {
        int offset = 3 + menu.ordinal() * 2;
        field(offset, count);
        field(offset + 1, selected);
    }

    int selected(Menu menu) { return model[4 + menu.ordinal() * 2]; }

    boolean sync(int resets, int highlight, double position, double duration, boolean confirmSeek) {
        if (!dirty && resets == 0 && highlight < 0 && Double.compare(configuredDuration, duration) == 0
                && !(confirmSeek && seekTarget() >= 0)) return false;
        configuredDuration = duration;
        event(SYNC, resets | (confirmSeek ? PLAYBACK_SAMPLE : 0), highlight, 0, 0, position, null);
        dirty = false;
        return true;
    }

    String event(int event, int a, int b, float x, float y, double position, String key) {
        String action = nativeEvent(handle, event, a, b, x, y, position, configuredDuration,
                SystemClock.uptimeMillis(), SystemClock.elapsedRealtime(), key, model, frame, geometry);
        model[1] = volume();
        return action;
    }

    void scenes(double[] seconds) { nativeScenes(handle, seconds, frame, geometry); }

    Menu menu() { return MENUS[(int) frame[0]]; }
    int scene() { return (int) frame[1]; }
    int focus() { return (int) frame[2]; }
    int idleFocus() { return (int) frame[3]; }
    int listFocus() { return (int) frame[4]; }
    int listStart() { return (int) frame[5]; }
    int listCount() { return (int) frame[6]; }
    int buttons() { return (int) frame[7]; }
    double scrub() { return frame[8]; }
    double seekTarget() { return frame[9]; }
    int volume() { return (int) frame[10]; }
    long wakeAt() { return (long) frame[11]; }
    boolean consumed() { return ((int) frame[12] & 1) != 0; }
    boolean tapped() { return ((int) frame[12] & 2) != 0; }
    boolean revealed() { return ((int) frame[12] & 4) != 0; }
    boolean markMoved() { return ((int) frame[12] & 8) != 0; }
    float markX() { return (float) frame[13]; }
    float markY() { return (float) frame[14]; }
    boolean hasScenes() { return frame[15] > 0; }

    float width() { return geometry[0]; }
    float height() { return geometry[1]; }
    float scale() { return geometry[2]; }
    float origin() { return geometry[3]; }
    float row() { return geometry[4]; }
    boolean stacked() { return geometry[5] != 0; }
    float panelY() { return geometry[6]; }
    float controlLeft() { return geometry[7]; }
    float trackWidth() { return geometry[8]; }
    float buttonWidth() { return geometry[9]; }
    float rowTop() { return geometry[10]; }
    int buttonRows() { return (int) geometry[11]; }
    float connectionY() { return geometry[12]; }
    float connectionHeight() { return geometry[13]; }
    float idleRowY() { return geometry[14]; }
    float idleButtonWidth() { return geometry[15]; }
    float listWidth() { return geometry[16]; }
    float listHeight() { return geometry[17]; }
    float listY() { return geometry[18]; }
    float listTop() { return geometry[19]; }
    int listVisibleRows() { return (int) geometry[20]; }
    float sceneX() { return geometry[21]; }
    float sceneY() { return geometry[22]; }
    float sceneWidth() { return geometry[23]; }
    float sceneImageHeight() { return geometry[24]; }
    int trackWidthPx() { return (int) geometry[25]; }
    float buttonX(int index) { return geometry[26 + index]; }
    float buttonY(int index) { return geometry[26 + 15 + index]; }

    private static native long nativeCreate(boolean tv);
    private static native void nativeDrop(long handle);
    private static native int[] nativeDimPresets();
    private static native int[] nativeIdleButtons();
    private static native String nativeEvent(long handle, int event, int a, int b, float x, float y,
            double position, double duration, long uptime, long realtime, String key,
            int[] model, double[] frame, float[] geometry);
    private static native void nativeScenes(long handle, double[] seconds, double[] frame, float[] geometry);
}

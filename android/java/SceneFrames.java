package org.lineup.tv;

import android.graphics.Bitmap;
import android.graphics.BitmapRegionDecoder;
import android.graphics.Rect;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.util.LruCache;
import java.io.IOException;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.util.ArrayList;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import org.json.JSONArray;
import org.json.JSONObject;

/** A bounded strip of storyboard tiles. Never acquire a second video decoder for scene previews. */
final class SceneFrames {
    // Match the Linux scene window: avoid the often-black opening frame.
    private static final int FIRST_SAMPLE = 8;
    private static final int SAMPLE_INTERVAL = 60;
    private static final Bitmap[] EMPTY = new Bitmap[0];
    private static final double[] NO_TIMES = new double[0];
    private final LruCache<String, JSONObject> boards = new LruCache<>(4);
    private final Handler main = new Handler(Looper.getMainLooper());
    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private Overlay view;
    private JSONObject active;
    private int minute = -1;
    private volatile long generation;
    // Worker only. Keep at most one compressed sprite, not a decoded grid of hundreds of frames.
    private byte[] buffer;
    private String sprite;
    private int length;

    void remember(String id, JSONObject board) {
        if (board != null && board.optJSONArray("fragments") != null) boards.put(id, board);
    }

    void update(Overlay overlay, String id, double position) {
        JSONObject board = overlay == null || id == null ? null : boards.get(id);
        int bucket = board == null || position < FIRST_SAMPLE
                ? -1 : (int)((position - FIRST_SAMPLE) / SAMPLE_INTERVAL);
        if (view == overlay && active == board && minute == bucket) return;
        long request = ++generation;
        if (overlay != null && (active != board || view != overlay || bucket < 0)) overlay.scenes(EMPTY, NO_TIMES);
        view = overlay;
        active = board;
        minute = bucket;
        if (bucket < 0) return;
        worker.execute(() -> {
            ArrayList<Bitmap> images = new ArrayList<>(3);
            ArrayList<Double> times = new ArrayList<>(3);
            for (int i = Math.max(0, bucket - 2); i <= bucket && generation == request; i++) {
                tile(board, FIRST_SAMPLE + SAMPLE_INTERVAL * i, images, times);
            }
            main.post(() -> {
                if (generation != request || images.isEmpty()) return;
                double[] seconds = new double[times.size()];
                for (int i = 0; i < seconds.length; i++) seconds[i] = times.get(i);
                overlay.scenes(images.toArray(new Bitmap[0]), seconds);
            });
        });
    }

    void release() {
        generation++;
        view = null;
        worker.shutdownNow();
    }

    private void tile(JSONObject board, double seconds, ArrayList<Bitmap> images, ArrayList<Double> times) {
        JSONArray fragments = board.optJSONArray("fragments");
        int w = board.optInt("width"), h = board.optInt("height");
        int cols = board.optInt("cols"), rows = board.optInt("rows");
        if (w <= 0 || h <= 0 || cols <= 0 || rows <= 0 || w > 320 || h > 320 || cols > 64 || rows > 64) return;
        double t = 0;
        for (int i = 0; i < fragments.length(); i++) {
            JSONObject fragment = fragments.optJSONObject(i);
            if (fragment == null) return;
            double duration = fragment.optDouble("duration", 0);
            if (seconds >= t + duration) { t += duration; continue; }
            int index = (int)((seconds - t) * (cols * rows) / duration);
            int x = index % cols * w, y = index / cols * h;
            try {
                if (!load(fragment.optString("url"))) return;
                BitmapRegionDecoder decoder = BitmapRegionDecoder.newInstance(buffer, 0, length, false);
                if (decoder == null) return;
                try {
                    if (x + w > decoder.getWidth() || y + h > decoder.getHeight()) return;
                    Bitmap image = decoder.decodeRegion(new Rect(x, y, x + w, y + h), null);
                    if (image != null) {
                        images.add(image);
                        times.add(t + index * duration / (cols * rows));
                    }
                } finally { decoder.recycle(); }
            } catch (IOException | IllegalArgumentException | SecurityException ignored) {
                // Storyboards expire. Keep the artwork and don't affect playback.
            }
            return;
        }
    }

    private boolean load(String url) throws IOException {
        if (url.equals(sprite)) return true;
        URL source = new URL(url);
        if (!"https".equals(source.getProtocol()) || !source.getHost().endsWith(".ytimg.com")
                || source.getUserInfo() != null || source.getPort() != -1) return false;
        HttpURLConnection conn = (HttpURLConnection) source.openConnection();
        try {
            conn.setInstanceFollowRedirects(false);
            conn.setConnectTimeout(2500);
            conn.setReadTimeout(2500);
            if (conn.getResponseCode() != 200) return false;
            sprite = null;
            length = 0;
            if (buffer == null) buffer = new byte[1024 * 1024];
            long deadline = SystemClock.elapsedRealtime() + 3000;
            try (InputStream input = conn.getInputStream()) {
                while (length < buffer.length && SystemClock.elapsedRealtime() < deadline) {
                    int n = input.read(buffer, length, buffer.length - length);
                    if (n < 0) { sprite = url; return true; }
                    length += n;
                }
            }
            return false;
        } finally { conn.disconnect(); }
    }
}

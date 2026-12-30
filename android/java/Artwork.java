package org.lineup.tv;

import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.os.SystemClock;
import android.util.LruCache;
import java.io.IOException;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.concurrent.Executor;
import java.util.concurrent.Executors;
import java.util.function.Consumer;

/** A single low-priority lane for the on-screen and preview artwork. Call only on the main thread. */
final class Artwork {
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final Executor IO = Executors.newSingleThreadExecutor(work -> new Thread(() -> {
        Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND);
        work.run();
    }, "LineUp artwork"));
    private static final LruCache<String, Result> CACHE = new LruCache<>(4);
    private static final LinkedHashMap<String, ArrayList<Request>> WAITING = new LinkedHashMap<>();
    private static byte[] input; // Artwork thread only; no allocation until the first request.
    private static String activeId;
    private static ArrayList<Request> active;

    private static final class Result {
        final Bitmap image;
        final long retryAfter;

        Result(Bitmap image) {
            this.image = image;
            retryAfter = image == null ? SystemClock.elapsedRealtime() + 15_000 : Long.MAX_VALUE;
        }
    }

    static final class Request {
        private final String id;
        private Consumer<Bitmap> consumer;

        Request(String id, Consumer<Bitmap> consumer) {
            this.id = id;
            this.consumer = consumer;
        }

        void cancel() {
            if (consumer == null) return;
            consumer = null;
            if (id.equals(activeId)) {
                active.remove(this);
                return;
            }
            ArrayList<Request> waiting = WAITING.get(id);
            if (waiting != null && waiting.remove(this) && waiting.isEmpty()) WAITING.remove(id);
        }

        void complete(Bitmap image) {
            Consumer<Bitmap> callback = consumer;
            consumer = null;
            if (callback != null) callback.accept(image);
        }
    }

    static Request load(String id, Consumer<Bitmap> callback) {
        if (!youtubeId(id)) {
            callback.accept(null);
            return null;
        }
        Result result = CACHE.get(id);
        if (result != null && SystemClock.elapsedRealtime() < result.retryAfter) {
            callback.accept(result.image);
            return null;
        }
        Request request = new Request(id, callback);
        if (id.equals(activeId)) active.add(request);
        else {
            WAITING.computeIfAbsent(id, key -> new ArrayList<>()).add(request);
            pump();
        }
        return request;
    }

    private static void pump() {
        if (activeId != null || WAITING.isEmpty()) return;
        String id = WAITING.keySet().iterator().next();
        activeId = id;
        active = WAITING.remove(id);
        IO.execute(() -> {
            Bitmap image = fetch(id);
            MAIN.post(() -> {
                CACHE.put(id, new Result(image));
                ArrayList<Request> completed = active;
                active = null;
                activeId = null;
                for (Request request : completed) request.complete(image);
                pump();
            });
        });
    }

    private static boolean youtubeId(String id) {
        if (id == null || id.length() != 11) return false;
        for (int i = 0; i < id.length(); i++) {
            char c = id.charAt(i);
            if (!(c >= 'A' && c <= 'Z' || c >= 'a' && c <= 'z' || c >= '0' && c <= '9'
                    || c == '_' || c == '-')) return false;
        }
        return true;
    }

    private static Bitmap fetch(String id) {
        HttpURLConnection connection = null;
        try {
            connection = (HttpURLConnection) new URL("https://i.ytimg.com/vi/" + id + "/mqdefault.jpg").openConnection();
            connection.setInstanceFollowRedirects(false);
            connection.setConnectTimeout(1800);
            connection.setReadTimeout(1800);
            if (connection.getResponseCode() != HttpURLConnection.HTTP_OK) return null;
            if (input == null) input = new byte[128 * 1024];
            int length = 0;
            long deadline = SystemClock.elapsedRealtime() + 1800;
            try (InputStream stream = connection.getInputStream()) {
                while (length < input.length) {
                    if (SystemClock.elapsedRealtime() > deadline) return null;
                    int count = stream.read(input, length, input.length - length);
                    if (count < 0) break;
                    length += count;
                }
            }
            if (length == input.length) return null;
            BitmapFactory.Options options = new BitmapFactory.Options();
            options.inJustDecodeBounds = true;
            BitmapFactory.decodeByteArray(input, 0, length, options);
            if (options.outWidth <= 0 || options.outHeight <= 0 || options.outWidth > 4096 || options.outHeight > 4096)
                return null;
            options.inJustDecodeBounds = false;
            options.inSampleSize = 1;
            while (options.outWidth > 480 * options.inSampleSize || options.outHeight > 270 * options.inSampleSize)
                options.inSampleSize *= 2;
            options.inPreferredConfig = Bitmap.Config.RGB_565;
            return BitmapFactory.decodeByteArray(input, 0, length, options);
        } catch (IOException | SecurityException ignored) {
            return null;
        } finally {
            if (connection != null) connection.disconnect();
        }
    }
}

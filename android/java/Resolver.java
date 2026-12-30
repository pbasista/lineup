package org.lineup.tv;

import android.content.Context;
import android.net.ConnectivityManager;
import android.net.Uri;
import android.os.Handler;
import android.os.Looper;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.Closeable;
import java.io.File;
import java.io.IOException;
import java.util.HashMap;
import java.util.Map;
import java.util.function.Consumer;

import static org.lineup.tv.Bridge.object;

/** Android platform and UI-thread adapter for the native YouTube resolver. */
final class Resolver implements Closeable {
    enum VideoRange {
        AUTO, SDR, PROBE_HDR;

        boolean isSdr() { return this == SDR; }
    }

    private final Context context;
    private final ConnectivityManager network;
    private final Handler ui = new Handler(Looper.getMainLooper());
    // Resolver requests, cancellation and close are owned by the service's UI thread.
    private final Map<Long, Consumer<JSONObject>> callbacks = new HashMap<>();
    private long handle;
    private long sequence;

    Resolver(Context context) {
        this.context = context.getApplicationContext();
        network = this.context.getSystemService(ConnectivityManager.class);
        handle = nativeOpen(new File(this.context.getNoBackupFilesDir(), "resolver-metadata-v1").getPath());
        if (handle == 0) throw new IllegalStateException("Could not start the YouTube resolver");
    }

    private native long nativeOpen(String directory);
    private static native void nativeSubmit(long handle, long request, String command);
    private static native void nativeCancel(long handle, long request);
    private static native void nativeClose(long handle);
    private static native String nativeFailureCode(String kind);

    void warm() { submit(object("op", "warm"), null); }

    void suspendWarm() { submit(object("op", "suspend"), null); }

    Runnable resolve(JSONObject item, String mode, VideoRange range, boolean next, Consumer<JSONObject> done) {
        return submit(object("op", "resolve", "item", item, "mode", mode,
                "sdr", range.isSdr(), "probeHdr", range == VideoRange.PROBE_HDR, "next", next), done);
    }

    void preload(JSONObject item, String mode, VideoRange range) {
        submit(object("op", "preload", "item", item, "mode", mode,
                "sdr", range.isSdr(), "probeHdr", range == VideoRange.PROBE_HDR), null);
    }

    void reject(String id, Uri uri, int status) {
        submit(object("op", "reject", "id", id, "url", uri.toString(), "status", status), null);
    }

    static String failureCode(JSONObject failure) { return nativeFailureCode(failure.optString("errorKind")); }

    Runnable playlist(String id, Consumer<JSONObject> done) {
        return submit(object("op", "playlist", "id", id), done);
    }

    Runnable tracks(String id, Consumer<JSONObject> done) {
        return submit(object("op", "tracks", "id", id), done);
    }

    void preview(String id, boolean playlist, Consumer<JSONObject> done) {
        submit(object("op", "preview", "id", id, "playlist", playlist), done);
    }

    Runnable sponsor(String id, double duration, Consumer<JSONArray> done) {
        return submit(object("op", "sponsor", "id", id, "duration", duration),
                result -> done.accept(result.optJSONArray("segments")));
    }

    private Runnable submit(JSONObject command, Consumer<JSONObject> done) {
        if (handle == 0) return () -> {};
        long request = done == null ? 0 : ++sequence;
        if (done != null) callbacks.put(request, done);
        nativeSubmit(handle, request, command.toString());
        return done == null ? null : () -> cancel(request);
    }

    private void cancel(long request) {
        if (callbacks.remove(request) != null && handle != 0) nativeCancel(handle, request);
    }

    @Override public void close() {
        if (handle == 0) return;
        nativeClose(handle);
        handle = 0;
        callbacks.clear();
    }

    // Called by native resolver threads. Keep Android service/asset access here and never call
    // an Engine or Media3 callback until the result has made it onto the UI thread.
    private void background() {
        android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_BACKGROUND);
    }

    private boolean offline() { return network != null && network.getActiveNetwork() == null; }

    private String capabilities() { return ResolverCaps.read(context).toString(); }

    private String[] runtime() throws IOException { return ResolverRuntime.prepare(context); }

    private void completed(long request, String result) {
        // Large results (notably playlists) arrive and are parsed on the worker thread.
        JSONObject value;
        try {
            value = new JSONObject(result);
        } catch (JSONException error) {
            value = object("error", "Invalid YouTube resolver response.");
        }
        JSONObject parsed = value;
        ui.post(() -> {
            Consumer<JSONObject> done = callbacks.remove(request);
            if (done != null) done.accept(parsed);
        });
    }
}

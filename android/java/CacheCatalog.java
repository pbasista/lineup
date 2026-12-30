package org.lineup.tv;

import android.media.MediaDataSource;
import android.media.MediaExtractor;
import android.media.MediaFormat;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.datasource.cache.Cache;
import androidx.media3.datasource.cache.CacheSpan;
import androidx.media3.datasource.cache.ContentMetadata;
import androidx.media3.datasource.cache.ContentMetadataMutations;
import androidx.media3.datasource.cache.SimpleCache;
import java.io.EOFException;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.util.ArrayList;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Media3 metadata and Android track inspection for the native catalogue. */
@UnstableApi
final class CacheCatalog {
    private static final String HEIGHT = "lineup_height", FPS = "lineup_fps", MUXED = "lineup_muxed";
    private static final long ABSENT = Long.MIN_VALUE;
    private final SimpleCache store;
    private final CacheBudget budget;
    private JSONObject audioCoverage = new JSONObject(), videoCoverage = new JSONObject(), downloads = new JSONObject();

    CacheCatalog(SimpleCache store, CacheBudget budget) {
        this.store = store;
        this.budget = budget;
    }

    private static native long nativeRemember(long handle, String key, int height, double fps, boolean muxed,
                                               long oldHeight, long oldFps, long oldMuxed);
    private static native void nativeChanged(long handle);
    private static native String nativePlan(long handle);
    private static native String nativeRebuild(long handle, long revision, String rows);
    private static native long[] nativeStats(long handle);
    private static native String nativeRecipe(long handle, String id, boolean audio);
    private static native long nativePin(long handle, String primary, String secondary);
    private static native void nativeUnpin(long handle, long generation, String primary, String secondary);

    void remember(String key, int height, double fps, boolean muxed) {
        synchronized (store) {
            ContentMetadata current = store.getContentMetadata(key);
            long milliFps = nativeRemember(budget.handle, key, height, fps, muxed,
                    current.get(HEIGHT, ABSENT), current.get(FPS, ABSENT), current.get(MUXED, ABSENT));
            if (milliFps >= 0 && rememberCached(key, height, milliFps, muxed ? 1 : 0)) {
                nativeChanged(budget.handle);
            }
        }
    }

    private boolean rememberCached(String key, long height, long milliFps, long muxed) {
        try {
            store.applyContentMetadataMutations(key, new ContentMetadataMutations()
                    .set(HEIGHT, height).set(FPS, milliFps).set(MUXED, muxed));
            return true;
        } catch (Cache.CacheException unavailable) {
            // Complete media can still be inspected when the optional metadata write fails.
            return false;
        }
    }

    JSONObject report(boolean audioOnly, long hits, long misses) {
        refresh();
        JSONObject stats;
        synchronized (store) {
            long[] budgetStats = nativeStats(budget.handle);
            stats = Engine.json("used", store.getCacheSpace(), "limit", budgetStats[0], "free", budgetStats[1],
                    "entries", budgetStats[2], "hits", hits, "misses", misses);
        }
        return Engine.json("op", "cache_report", "cache", stats,
                "cache_coverage", audioOnly ? audioCoverage : videoCoverage, "cache_downloads", downloads);
    }

    private void refresh() {
        JSONArray rows;
        ArrayList<Probe> probes;
        long revision;
        synchronized (store) {
            budget.refresh(store, false);
            String batch = nativePlan(budget.handle);
            if (batch == null) return;
            JSONObject plan = decode(batch);
            revision = plan.optLong("revision");
            JSONArray keys = plan.optJSONArray("rows");
            rows = new JSONArray();
            probes = new ArrayList<>();
            for (int i = 0; i < keys.length(); i++) {
                JSONObject wanted = keys.optJSONObject(i);
                String key = wanted.optString("key");
                JSONObject pending = wanted.optJSONObject("pending");
                if (pending != null) {
                    rememberCached(key, pending.optLong("height"), pending.optLong("fps"), pending.optLong("muxed"));
                }
                ContentMetadata metadata = store.getContentMetadata(key);
                long length = ContentMetadata.getContentLength(metadata);
                boolean full = length > 0 && store.isCached(key, 0, length);
                JSONObject row = Engine.json("key", key, "bytes", full ? length : 0, "muxed", metadata.get(MUXED, 0) > 0);
                long height = metadata.get(HEIGHT, ABSENT), fps = metadata.get(FPS, ABSENT);
                if (height != ABSENT) put(row, "height", (int) height);
                if (fps != ABSENT) put(row, "fps", fps);
                rows.put(row);
                if (full && wanted.optLong("examined") != length) probes.add(new Probe(row, snapshot(key, length)));
            }
        }
        for (Probe probe : probes) {
            Format format = inspect(probe.source);
            if (format != null) put(probe.row, "format", Engine.json("bytes", format.bytes,
                    "container", format.container, "video", format.video, "audio", format.audio,
                    "height", format.height, "fps", format.fps));
        }
        JSONObject summary = decode(nativeRebuild(budget.handle, revision, rows.toString()));
        audioCoverage = summary.optJSONObject("audio");
        videoCoverage = summary.optJSONObject("video");
        downloads = summary.optJSONObject("downloads");
    }

    Lease lease(String id, boolean audio) {
        refresh();
        synchronized (store) {
            String selected = nativeRecipe(budget.handle, id, audio);
            if (selected == null) return null;
            JSONObject recipe = decode(selected);
            JSONObject first = recipe.optJSONObject("primary"), second = recipe.optJSONObject("secondary");
            Format format = new Format(first.optJSONObject("format"));
            Source primary = source(first.optString("key"), format.bytes);
            Source secondary = second == null ? null
                    : source(second.optString("key"), second.optJSONObject("format").optLong("bytes"));
            if (primary == null || second != null && secondary == null) return null;
            long generation = nativePin(budget.handle, primary.key, secondary == null ? null : secondary.key);
            return new Lease(store, budget, generation, new Recipe(recipe.optBoolean("video"), format), primary, secondary);
        }
    }

    private Source source(String key, long length) {
        return length == ContentMetadata.getContentLength(store.getContentMetadata(key))
                && store.isCached(key, 0, length) ? snapshot(key, length) : null;
    }

    private Source snapshot(String key, long length) {
        return new Source(key, length, store.getCachedSpans(key).toArray(new CacheSpan[0]));
    }

    private static JSONObject decode(String text) {
        try { return new JSONObject(text); }
        catch (JSONException invalid) { throw new IllegalStateException(invalid); }
    }

    private static void put(JSONObject target, String key, Object value) {
        try { target.put(key, value); }
        catch (JSONException invalid) { throw new IllegalStateException(invalid); }
    }

    private static final class Probe {
        final JSONObject row;
        final Source source;

        Probe(JSONObject row, Source source) {
            this.row = row;
            this.source = source;
        }
    }

    static final class Recipe {
        final boolean video;
        final Format format;

        Recipe(boolean video, Format format) {
            this.video = video;
            this.format = format;
        }
    }

    static final class Lease implements AutoCloseable {
        private final SimpleCache store;
        private final CacheBudget budget;
        private final long generation;
        private boolean closed;
        final Recipe recipe;
        final Source primary, secondary;

        Lease(SimpleCache store, CacheBudget budget, long generation, Recipe recipe, Source primary, Source secondary) {
            this.store = store;
            this.budget = budget;
            this.generation = generation;
            this.recipe = recipe;
            this.primary = primary;
            this.secondary = secondary;
        }

        boolean valid() {
            synchronized (store) { return !closed && generation == budget.generation(); }
        }

        @Override public void close() {
            synchronized (store) {
                if (closed) return;
                closed = true;
                nativeUnpin(budget.handle, generation, primary.key, secondary == null ? null : secondary.key);
            }
        }
    }

    static final class Format {
        final long bytes;
        final String container, video, audio;
        final int height;
        final double fps;

        Format(JSONObject json) {
            this(json.optLong("bytes"), json.optString("container"), json.optString("video"),
                    json.optString("audio"), json.optInt("height"), json.optDouble("fps"));
        }

        Format(long bytes, String container, String video, String audio, int height, double fps) {
            this.bytes = bytes;
            this.container = container;
            this.video = video;
            this.audio = audio;
            this.height = height;
            this.fps = fps;
        }
    }

    private static Format inspect(Source source) {
        MediaExtractor extractor = new MediaExtractor();
        try (Source input = source) {
            byte[] header = new byte[8];
            if (input.readAt(0, header, 0, header.length) != header.length) return null;
            String container;
            if (header[4] == 'f' && header[5] == 't' && header[6] == 'y' && header[7] == 'p') container = "mp4";
            else if ((header[0] & 255) == 0x1a && (header[1] & 255) == 0x45
                    && (header[2] & 255) == 0xdf && (header[3] & 255) == 0xa3) container = "webm";
            else return null;
            extractor.setDataSource(input);
            String video = "", audio = "";
            int height = 0;
            double fps = 0;
            for (int i = 0; i < extractor.getTrackCount(); i++) {
                MediaFormat track = extractor.getTrackFormat(i);
                String mime = track.getString(MediaFormat.KEY_MIME);
                if (mime == null) continue;
                if (mime.startsWith("video/") && video.isEmpty()) {
                    video = mime;
                    if (track.containsKey(MediaFormat.KEY_HEIGHT)) height = track.getInteger(MediaFormat.KEY_HEIGHT);
                    fps = frameRate(track);
                } else if (mime.startsWith("audio/") && audio.isEmpty()) audio = mime;
            }
            return new Format(source.length, container, video, audio, height, Double.isFinite(fps) ? fps : 0);
        } catch (IOException | RuntimeException unreadable) {
            return null;
        } finally {
            extractor.release();
        }
    }

    private static double frameRate(MediaFormat format) {
        if (!format.containsKey(MediaFormat.KEY_FRAME_RATE)) return 0;
        try {
            return format.getInteger(MediaFormat.KEY_FRAME_RATE);
        } catch (ClassCastException floatingPoint) {
            return format.getFloat(MediaFormat.KEY_FRAME_RATE);
        }
    }

    /** Read-only random access across a complete cached representation; no upstream factory. */
    static final class Source extends MediaDataSource {
        final String key;
        final long length;
        private final CacheSpan[] spans;
        private int current = -1;
        private RandomAccessFile file;

        Source(String key, long length, CacheSpan[] spans) {
            this.key = key;
            this.length = length;
            this.spans = spans;
        }

        @Override public synchronized int readAt(long position, byte[] bytes, int offset, int size) throws IOException {
            if (position >= length) return -1;
            int count = (int) Math.min(size, length - position);
            int remaining = count;
            while (remaining > 0) {
                int index = find(position);
                CacheSpan span = spans[index];
                if (index != current) {
                    close();
                    file = new RandomAccessFile(span.file, "r");
                    current = index;
                }
                long relative = position - span.position;
                int n = (int) Math.min(remaining, span.length - relative);
                file.seek(relative);
                file.readFully(bytes, offset, n);
                offset += n;
                position += n;
                remaining -= n;
            }
            return count;
        }

        private int find(long position) throws EOFException {
            int lo = 0, hi = spans.length - 1;
            while (lo <= hi) {
                int mid = (lo + hi) >>> 1;
                CacheSpan span = spans[mid];
                if (position < span.position) hi = mid - 1;
                else if (position >= span.position + span.length) lo = mid + 1;
                else return mid;
            }
            throw new EOFException("Cached media has a missing byte range");
        }

        @Override public long getSize() { return length; }

        @Override public synchronized void close() throws IOException {
            current = -1;
            if (file != null) {
                RandomAccessFile open = file;
                file = null;
                open.close();
            }
        }
    }
}

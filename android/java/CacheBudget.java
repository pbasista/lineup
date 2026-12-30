package org.lineup.tv;

import android.os.SystemClock;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.datasource.DataSink;
import androidx.media3.datasource.DataSpec;
import androidx.media3.datasource.cache.Cache;
import androidx.media3.datasource.cache.CacheDataSink;
import androidx.media3.datasource.cache.CacheEvictor;
import androidx.media3.datasource.cache.CacheSpan;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;

/** Media3 callbacks and fragment I/O. Decisions are made under the SimpleCache monitor. */
@UnstableApi
final class CacheBudget implements CacheEvictor {
    private static final long FRAGMENT = CacheDataSink.DEFAULT_FRAGMENT_SIZE;

    final long handle;

    CacheBudget(File disk) { handle = nativeOpen(disk.getAbsolutePath()); }

    private static native long nativeOpen(String disk);
    private static native void nativeClose(long handle);
    private static native CacheSpan[] nativeConfigure(long handle, long now, long used, int percent, long gib);
    private static native CacheSpan[] nativeTrim(long handle, long now, long used, long reserve, long epoch, boolean force);
    private static native void nativeInvalidate(long handle);
    private static native long nativeGeneration(long handle);
    private static native boolean nativeEnabled(long handle);
    private static native boolean nativeAdmit(long handle, long epoch, long used, long bytes, boolean writing);
    private static native void nativeAdded(long handle, String key, long position, long bytes, long touch, CacheSpan span);
    private static native void nativeRemoved(long handle, String key, long position, long touch);
    private static native void nativeTouched(long handle, String key, long position, long oldTouch, long touch, CacheSpan span);

    void close() { nativeClose(handle); }

    long generation() { return nativeGeneration(handle); }

    boolean enabled() { return nativeEnabled(handle); }

    void configure(Cache cache, int percent, long gib) {
        remove(cache, nativeConfigure(handle, SystemClock.elapsedRealtime(), cache.getCacheSpace(), percent, gib));
    }

    void refresh(Cache cache, boolean force) {
        remove(cache, nativeTrim(handle, SystemClock.elapsedRealtime(), cache.getCacheSpace(), 0, -1, force));
    }

    void clear(Cache cache) {
        nativeInvalidate(handle);
        for (String key : cache.getKeys()) cache.removeResource(key);
        refresh(cache, true);
    }

    private boolean reserve(Cache cache, long bytes, boolean writing, long epoch) {
        remove(cache, nativeTrim(handle, SystemClock.elapsedRealtime(), cache.getCacheSpace(), bytes, epoch, false));
        return nativeAdmit(handle, epoch, cache.getCacheSpace(), bytes, writing);
    }

    private static void remove(Cache cache, CacheSpan[] victims) {
        if (victims != null) {
            for (CacheSpan span : victims) cache.removeSpan(span);
        }
    }

    @Override public boolean requiresCacheSpanTouches() { return true; }
    @Override public void onCacheInitialized() {}
    @Override public void onStartFile(Cache cache, String key, long position, long length) {}
    @Override public void onSpanAdded(Cache cache, CacheSpan span) {
        nativeAdded(handle, span.key, span.position, span.length, span.lastTouchTimestamp, span);
    }
    @Override public void onSpanRemoved(Cache cache, CacheSpan span) {
        nativeRemoved(handle, span.key, span.position, span.lastTouchTimestamp);
    }
    @Override public void onSpanTouched(Cache cache, CacheSpan oldSpan, CacheSpan newSpan) {
        nativeTouched(handle, oldSpan.key, oldSpan.position, oldSpan.lastTouchTimestamp, newSpan.lastTouchTimestamp, newSpan);
    }

    DataSink sink(Cache cache) { return new Sink(cache); }

    /** Aborts unfinished fragments after clear and never suspends playback on cache I/O failure. */
    private final class Sink implements DataSink {
        private final Cache cache;
        private long epoch, position, remaining, reserved, buffered;
        private String key;
        private File file;
        private FileOutputStream out;

        Sink(Cache cache) { this.cache = cache; }

        @Override public void open(DataSpec spec) {
            synchronized (cache) { epoch = generation(); }
            key = spec.key;
            position = spec.position;
            remaining = spec.length;
        }

        @Override public void write(byte[] buffer, int offset, int length) {
            try {
                while (key != null && length > 0 && remaining != 0) {
                    if (out == null && !openFragment()) { key = null; return; }
                    int count = (int) Math.min(length, reserved - buffered);
                    out.write(buffer, offset, count);
                    offset += count;
                    length -= count;
                    buffered += count;
                    if (remaining > 0) remaining -= count;
                    if (buffered == reserved) finish();
                }
            } catch (IOException storageUnavailable) {
                discard();
                key = null;
            }
        }

        private boolean openFragment() throws IOException {
            reserved = remaining < 0 ? FRAGMENT : Math.min(FRAGMENT, remaining);
            synchronized (cache) {
                if (!reserve(cache, reserved, true, epoch)) return false;
                file = cache.startFile(key, position, reserved);
                out = new FileOutputStream(file);
            }
            buffered = 0;
            return true;
        }

        private void finish() throws IOException {
            out.close();
            out = null;
            synchronized (cache) {
                if (reserve(cache, buffered, false, epoch)) {
                    cache.commitFile(file, buffered);
                } else {
                    file.delete();
                    key = null;
                }
            }
            file = null;
            position += buffered;
        }

        private void discard() {
            if (out != null) {
                try { out.close(); } catch (IOException alreadyFailed) {}
                out = null;
            }
            if (file != null) {
                file.delete();
                file = null;
            }
        }

        @Override public void close() {
            if (out != null) {
                try { finish(); } catch (IOException storageUnavailable) { discard(); }
            }
            key = null;
        }
    }
}

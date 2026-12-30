package org.lineup.tv;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import org.json.JSONArray;
import org.json.JSONException;

/** Transfers immutable SponsorBlock snapshots between the cache, timeline, and application. */
final class SponsorRanges {
    private static final JSONArray NO_MARKERS = new JSONArray();

    private static native int nativeCategories(String categories);
    private static native ByteBuffer nativeData(String segments);
    private static native String nativeMarkers(ByteBuffer data, long duration, int enabled);
    private static native boolean nativeNearEnd(long position, long duration, double fps);
    private static native long nativeStart(ByteBuffer data, long position, long duration, double fps,
                                           int enabled, long[] state, long recorded);
    private static native long nativeSkip(ByteBuffer data, long position, long duration, int enabled);
    private static native long nativeNextStart(ByteBuffer data, long position, long duration, int enabled);
    private static native long nativeAdvance(ByteBuffer data, long position, long duration, int enabled,
                                            long undo, long suppressed, long[] state);

    static final class Policy {
        // Engine writes on the application thread; a MediaSource reads on the playback thread.
        private volatile int enabled = nativeCategories(null);

        boolean set(JSONArray categories) {
            int mask = nativeCategories(categories == null ? null : categories.toString());
            if (mask == enabled) return false;
            enabled = mask;
            return true;
        }
    }

    private final Policy policy;
    private volatile Data data;

    // Status readers are on the application thread. Reuse the same view until it changes.
    private JSONArray markers;
    private int markerMask;
    private long markerDuration;

    SponsorRanges(JSONArray segments, Policy policy) {
        this.policy = policy;
        replace(segments);
    }

    void replace(JSONArray segments) {
        ByteBuffer bytes = segments == null || segments.length() == 0 ? null : nativeData(segments.toString());
        data = bytes == null ? Data.EMPTY : new Data(bytes.order(ByteOrder.nativeOrder()));
        markers = null;
    }

    Data data() { return data; }
    int enabled() { return policy.enabled; }
    boolean empty() { return (data.categories & enabled()) == 0; }
    boolean hasMarkers() { return data.bytes != null; }
    boolean hasOpeningRange() { return data.opening; }

    JSONArray markers(long duration) {
        Data snapshot = data;
        if (snapshot.bytes == null || duration <= 0) return NO_MARKERS;
        int enabled = enabled() & snapshot.categories;
        if (markers != null && markerDuration == duration && markerMask == enabled) return markers;
        try {
            markers = new JSONArray(nativeMarkers(snapshot.bytes, duration, enabled));
        } catch (JSONException invalidNativeJson) {
            throw new IllegalStateException(invalidNativeJson);
        }
        markerDuration = duration;
        markerMask = enabled;
        return markers;
    }

    long nextStart(long position, long duration) {
        return data.nextStart(position, duration, enabled());
    }

    static boolean nearEnd(long position, long duration, double fps) {
        return nativeNearEnd(position, duration, fps);
    }

    /** Each published Media3 timeline must keep its own snapshot. */
    static final class Data {
        static final Data EMPTY = new Data(null);
        private final ByteBuffer bytes;
        private final int categories;
        private final boolean opening;

        private Data(ByteBuffer bytes) {
            this.bytes = bytes;
            categories = bytes == null ? 0 : (int) bytes.getLong(0);
            opening = bytes != null && bytes.getLong(Long.BYTES) == 0;
        }

        long playbackStart(long position, long duration, double fps, int enabled) {
            return duration <= 0 ? position : nativeStart(bytes, position, duration, fps, enabled, null, -1);
        }

        long skip(long position, long duration, int enabled) {
            return (categories & enabled) == 0 ? position : nativeSkip(bytes, position, duration, enabled);
        }

        long nextStart(long position, long duration, int enabled) {
            return (categories & enabled) == 0 ? -1 : nativeNextStart(bytes, position, duration, enabled);
        }
    }

    /** Per-play state, confined to the Engine's application thread. */
    static final class Play {
        private static final int UNDO = 0, SUPPRESSED = 1;
        private final long[] state = {-1, -1};

        void reset() { state[UNDO] = state[SUPPRESSED] = -1; }
        boolean canUndo() { return state[UNDO] >= 0; }

        void manualSeek(long position) {
            state[UNDO] = -1;
            state[SUPPRESSED] = position;
        }

        long undo() {
            long target = state[UNDO];
            if (target >= 0) manualSeek(target);
            return target;
        }

        long start(SponsorRanges ranges, long requested, long duration, double fps) {
            return nativeStart(ranges.data.bytes, requested, duration, fps, ranges.enabled(), state, -1);
        }

        void recordStart(SponsorRanges ranges, long requested, long actual, long duration, double fps) {
            nativeStart(ranges.data.bytes, requested, duration, fps, ranges.enabled(), state, actual);
        }

        long advance(SponsorRanges ranges, long position, long duration) {
            return nativeAdvance(ranges.data.bytes, position, duration, ranges.enabled(), state[UNDO], state[SUPPRESSED], state);
        }
    }
}

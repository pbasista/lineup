package org.lineup.tv;

import android.app.ActivityManager;
import android.content.Context;
import androidx.media3.common.C;
import androidx.media3.common.Timeline;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.exoplayer.DefaultLoadControl;
import androidx.media3.exoplayer.source.MediaSource.MediaPeriodId;
import androidx.media3.exoplayer.upstream.DefaultAllocator;

/** Keeps compressed lookahead small, especially when current and next both hold samples. */
@UnstableApi
final class PlaybackLoadControl extends DefaultLoadControl {
    private static final int MIB = 1024 * 1024;
    private final int budgetBytes;

    PlaybackLoadControl(Context context) {
        this(budget(context.getSystemService(ActivityManager.class)));
    }

    private PlaybackLoadControl(int budgetBytes) {
        // A high-bitrate 4K stream/seek can still fill the minimum time cushion if it needs
        // more bytes than the target. Optional successor lookahead is not allowed that override.
        super(new DefaultAllocator(true, C.DEFAULT_BUFFER_SEGMENT_SIZE),
                2_000, 8_000, 1_500, 2_000, budgetBytes, true, 0, false);
        this.budgetBytes = budgetBytes;
    }

    private static int budget(ActivityManager memory) {
        if (memory.isLowRamDevice()) return 8 * MIB;
        return Math.max(8, Math.min(16, memory.getMemoryClass() / 12)) * MIB;
    }

    @Override public boolean shouldContinuePreloading(Timeline timeline, MediaPeriodId id, long bufferedUs) {
        return getAllocator().getTotalBytesAllocated() < budgetBytes
                && super.shouldContinuePreloading(timeline, id, bufferedUs);
    }
}

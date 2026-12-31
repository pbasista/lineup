package androidx.media3.exoplayer.rtsp.reader;

import androidx.media3.common.C;
import androidx.media3.common.util.Util;

/** Maps a track's unsigned RTP clock to Media3's timeline, including long-running streams. */
final class RtpSampleClock {
    private final int clockRate;
    private long timestamp = C.TIME_UNSET;
    private long elapsedTicks;
    private long offsetUs;

    RtpSampleClock(int clockRate) {
        this.clockRate = clockRate;
    }

    void reset(long timestamp, long offsetUs) {
        this.timestamp = timestamp;
        this.offsetUs = offsetUs;
        elapsedTicks = 0;
    }

    long timeUs(long packetTimestamp) {
        if (timestamp != C.TIME_UNSET) {
            // Subtract modulo 2^32; small negative steps (e.g. reordered frames) remain negative.
            elapsedTicks += (int) (packetTimestamp - timestamp);
        }
        timestamp = packetTimestamp;
        return offsetUs + Util.scaleLargeTimestamp(elapsedTicks, C.MICROS_PER_SECOND, clockRate);
    }
}

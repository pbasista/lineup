package androidx.media3.exoplayer.rtsp.reader;

import androidx.media3.common.C;
import androidx.media3.common.util.ParsableByteArray;
import androidx.media3.container.NalUnitUtil;
import androidx.media3.exoplayer.rtsp.RtpPacket;
import androidx.media3.exoplayer.rtsp.RtpPayloadFormat;
import androidx.media3.extractor.ExtractorOutput;
import androidx.media3.extractor.TrackOutput;

/** RFC 7798 single NAL, aggregation and fragmentation without decoding-order interleaving. */
final class RtpH265Reader implements RtpPayloadReader {
    private static final int AGGREGATION = 48;
    private static final int FRAGMENTATION = 49;
    private static final int MAX_ACCESS_UNIT = 16 * 1024 * 1024;
    private static final byte[] START_CODE = NalUnitUtil.NAL_START_CODE;

    private final RtpPayloadFormat format;
    private final RtpSampleClock clock;
    private final ParsableByteArray sample = new ParsableByteArray();
    private TrackOutput output;
    private long accessUnitTimestamp = C.TIME_UNSET;
    private int previousSequence = C.INDEX_UNSET;
    private int fragmentHeader = C.INDEX_UNSET;
    private int size;
    private boolean hasPicture;
    private boolean keyFrame;
    private boolean damaged;
    private boolean waitingForKeyFrame = true;

    RtpH265Reader(RtpPayloadFormat format) {
        this.format = format;
        clock = new RtpSampleClock(format.clockRate);
    }

    @Override public void createTracks(ExtractorOutput extractor, int trackId) {
        output = extractor.track(trackId, C.TRACK_TYPE_VIDEO);
        output.format(format.format);
    }

    @Override public void onReceivingFirstPacket(long timestamp, int sequenceNumber) {
        clock.reset(timestamp, 0);
    }

    @Override public void consume(ParsableByteArray data, long timestamp, int sequence, boolean marker) {
        long timeUs = clock.timeUs(timestamp);
        boolean gap = previousSequence != C.INDEX_UNSET
                && RtpPacket.getNextSequenceNumber(previousSequence) != sequence;
        previousSequence = sequence;
        if (accessUnitTimestamp != timestamp) {
            waitingForKeyFrame |= accessUnitTimestamp != C.TIME_UNSET || gap;
            resetAccessUnit(timestamp);
        } else if (gap) {
            damaged = true;
        }
        if (!damaged && !appendPacket(data.getData(), data.getPosition(), data.limit())) {
            damaged = true;
        }
        if (marker) {
            if (damaged || fragmentHeader != C.INDEX_UNSET) {
                waitingForKeyFrame = true;
            } else if (hasPicture && (keyFrame || !waitingForKeyFrame)) {
                sample.setLimit(size);
                sample.setPosition(0);
                output.sampleData(sample, size);
                output.sampleMetadata(timeUs, keyFrame ? C.BUFFER_FLAG_KEY_FRAME : 0, size, 0, null);
                waitingForKeyFrame = false;
            }
            resetAccessUnit(C.TIME_UNSET);
        }
    }

    @Override public void seek(long timestamp, long timeUs) {
        clock.reset(timestamp, timeUs);
        previousSequence = C.INDEX_UNSET;
        waitingForKeyFrame = true;
        resetAccessUnit(C.TIME_UNSET);
    }

    private void resetAccessUnit(long timestamp) {
        accessUnitTimestamp = timestamp;
        size = 0;
        fragmentHeader = C.INDEX_UNSET;
        hasPicture = false;
        keyFrame = false;
        damaged = false;
    }

    private boolean appendPacket(byte[] data, int start, int end) {
        if (end - start < 2 || !validHeader(data, start)) return false;
        int type = nalType(data[start]);
        if (type == FRAGMENTATION) return appendFragment(data, start, end);
        if (fragmentHeader != C.INDEX_UNSET) return false;
        if (type < AGGREGATION) return appendNal(data, start, end - start);
        if (type != AGGREGATION || end - start < 6) return false;
        // sprop-max-don-diff is zero (enforced when parsing SDP), so there are no DON fields.
        for (int position = start + 2; position < end;) {
            if (end - position < 2) return false;
            int length = ((data[position] & 0xFF) << 8) | (data[position + 1] & 0xFF);
            position += 2;
            if (length > end - position || !appendNal(data, position, length)) return false;
            position += length;
        }
        return true;
    }

    private boolean appendNal(byte[] data, int start, int length) {
        if (length < 2 || !validHeader(data, start)) return false;
        int type = nalType(data[start]);
        if (type >= AGGREGATION || (type < 32 && length < 3)
                || !startNal(type, length > 2 ? data[start + 2] : 0, length)) return false;
        append(data, start, length);
        return true;
    }

    private boolean appendFragment(byte[] data, int start, int end) {
        if (end - start < 4) return false;
        int fu = data[start + 2] & 0xFF;
        int type = fu & 0x3F;
        boolean first = (fu & 0x80) != 0;
        boolean last = (fu & 0x40) != 0;
        if (type >= AGGREGATION || (first && last)) return false;
        int header = ((data[start] & 0x81) << 8) | (type << 9) | (data[start + 1] & 0xFF);
        int payload = start + 3;
        int length = end - payload;
        if (first) {
            if (fragmentHeader != C.INDEX_UNSET || !startNal(type, data[payload], length + 2)) return false;
            fragmentHeader = header;
            sample.getData()[size++] = (byte) (header >> 8);
            sample.getData()[size++] = (byte) header;
        } else if (fragmentHeader != header || !reserve(length)) {
            return false;
        }
        append(data, payload, length);
        if (last) fragmentHeader = C.INDEX_UNSET;
        return true;
    }

    private boolean startNal(int type, int firstPayloadByte, int length) {
        if (type < 32 && !hasPicture) {
            // A standalone VCL packet can itself be a later slice of a picture we never received.
            if ((firstPayloadByte & 0x80) == 0) return false;
            hasPicture = true;
            keyFrame = type >= 16 && type <= 21;
        }
        if (!reserve(START_CODE.length + length)) return false;
        append(START_CODE, 0, START_CODE.length);
        return true;
    }

    private boolean reserve(int additionalBytes) {
        int required = size + additionalBytes;
        if (required > MAX_ACCESS_UNIT) return false;
        if (required > sample.capacity()) {
            sample.ensureCapacity(Math.max(required, Math.min(MAX_ACCESS_UNIT, sample.capacity() * 2)));
        }
        return true;
    }

    private void append(byte[] data, int position, int length) {
        System.arraycopy(data, position, sample.getData(), size, length);
        size += length;
    }

    private static boolean validHeader(byte[] data, int position) {
        return (data[position] & 0x80) == 0 && (data[position + 1] & 7) != 0;
    }

    private static int nalType(byte firstHeaderByte) {
        return (firstHeaderByte >> 1) & 0x3F;
    }
}

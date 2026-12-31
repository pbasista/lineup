package androidx.media3.exoplayer.rtsp.reader;

import androidx.media3.common.C;
import androidx.media3.common.Format;
import androidx.media3.common.util.ParsableByteArray;
import androidx.media3.exoplayer.rtsp.RtpPacket;
import androidx.media3.exoplayer.rtsp.RtpPayloadFormat;
import androidx.media3.extractor.ExtractorOutput;
import androidx.media3.extractor.MpegAudioUtil;
import androidx.media3.extractor.TrackOutput;

/** RFC 2250 MPEG audio: complete frames, aggregated frames, and offset-based fragments. */
final class RtpMpegAudioReader implements RtpPayloadReader {
    private static final int RTP_AUDIO_HEADER_SIZE = 4;
    private static final int MPEG_HEADER_SIZE = 4;
    private final RtpSampleClock clock;
    private final MpegAudioUtil.Header header = new MpegAudioUtil.Header();
    private final ParsableByteArray fragment = new ParsableByteArray();
    private Format format;
    private TrackOutput output;
    private int fragmentSize;
    private long fragmentTimestamp;
    private int previousSequence = C.INDEX_UNSET;

    RtpMpegAudioReader(RtpPayloadFormat format) {
        this.format = format.format;
        clock = new RtpSampleClock(format.clockRate);
    }

    @Override public void createTracks(ExtractorOutput extractor, int trackId) {
        output = extractor.track(trackId, C.TRACK_TYPE_AUDIO);
        output.format(format);
    }

    @Override public void onReceivingFirstPacket(long timestamp, int sequenceNumber) {
        clock.reset(timestamp, 0);
    }

    @Override public void consume(ParsableByteArray data, long timestamp, int sequence, boolean marker) {
        long timeUs = clock.timeUs(timestamp);
        boolean consecutive = RtpPacket.getNextSequenceNumber(previousSequence) == sequence;
        previousSequence = sequence;
        if (data.bytesLeft() <= RTP_AUDIO_HEADER_SIZE) {
            fragmentSize = 0;
            return;
        }
        data.skipBytes(2); // MBZ.
        int offset = data.readUnsignedShort();
        if (offset > 0) {
            if (!consecutive || fragmentSize != offset || fragmentTimestamp != timestamp) {
                fragmentSize = 0;
                return;
            }
            appendFragment(data, timestamp, timeUs);
            return;
        }

        fragmentSize = 0;
        boolean firstFrame = true;
        while (data.bytesLeft() >= MPEG_HEADER_SIZE) {
            if (!readHeader(data.getData(), data.getPosition())) return;
            if (data.bytesLeft() < header.frameSize) break;
            emit(data, timeUs);
            timeUs += (header.samplesPerFrame * C.MICROS_PER_SECOND) / header.sampleRate;
            firstFrame = false;
        }
        // RFC 2250 packets carry either complete frames or a fragment of a single frame.
        if (firstFrame) appendFragment(data, timestamp, timeUs);
    }

    @Override public void seek(long timestamp, long timeUs) {
        clock.reset(timestamp, timeUs);
        fragmentSize = 0;
        previousSequence = C.INDEX_UNSET;
    }

    private void appendFragment(ParsableByteArray data, long timestamp, long timeUs) {
        int length = data.bytesLeft();
        if (length > MpegAudioUtil.MAX_FRAME_SIZE_BYTES - fragmentSize) {
            fragmentSize = 0;
            return;
        }
        // Only fragmented streams allocate a reassembly buffer; complete packets go straight to output.
        fragment.ensureCapacity(MpegAudioUtil.MAX_FRAME_SIZE_BYTES);
        data.readBytes(fragment.getData(), fragmentSize, length);
        fragmentTimestamp = timestamp;
        fragmentSize += length;
        if (fragmentSize < MPEG_HEADER_SIZE) return;
        if (!readHeader(fragment.getData(), 0) || fragmentSize > header.frameSize) {
            fragmentSize = 0;
        } else if (fragmentSize == header.frameSize) {
            fragment.setLimit(fragmentSize);
            fragment.setPosition(0);
            emit(fragment, timeUs);
            fragmentSize = 0;
        }
    }

    private boolean readHeader(byte[] data, int position) {
        int bits = ((data[position] & 0xFF) << 24) | ((data[position + 1] & 0xFF) << 16)
                | ((data[position + 2] & 0xFF) << 8) | (data[position + 3] & 0xFF);
        return header.setForHeaderData(bits);
    }

    private void emit(ParsableByteArray data, long timeUs) {
        if (format.sampleRate != header.sampleRate || format.channelCount != header.channels
                || !format.sampleMimeType.equals(header.mimeType)) {
            format = format.buildUpon().setSampleMimeType(header.mimeType)
                    .setSampleRate(header.sampleRate).setChannelCount(header.channels).build();
            output.format(format);
        }
        output.sampleData(data, header.frameSize);
        output.sampleMetadata(timeUs, C.BUFFER_FLAG_KEY_FRAME, header.frameSize, 0, null);
    }
}

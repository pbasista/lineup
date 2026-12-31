package androidx.media3.exoplayer.rtsp;

import androidx.media3.common.C;
import androidx.media3.common.DataReader;
import androidx.media3.common.Format;
import androidx.media3.common.MimeTypes;
import androidx.media3.common.util.ParsableByteArray;
import androidx.media3.exoplayer.rtsp.reader.DefaultRtpPayloadReaderFactory;
import androidx.media3.exoplayer.rtsp.reader.RtpPayloadReader;
import androidx.media3.extractor.ExtractorOutput;
import androidx.media3.extractor.SeekMap;
import androidx.media3.extractor.TrackOutput;
import java.io.ByteArrayOutputStream;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;

/** Synthetic SDP and network packets; run this main class with the app overlay and Android runtime. */
public final class RtspCameraTest {
    private static final long NEAR_WRAP = 0xFFFF_F800L;
    private static final int KEY = C.BUFFER_FLAG_KEY_FRAME;

    public static void main(String[] args) throws Exception {
        hevcSlicesAndPadding();
        hevcPacketLossAndAggregation();
        mpegAudioFramesAndFragments();
        aacAudioSpecificConfig();
    }

    private static void hevcSlicesAndPadding() throws Exception {
        RecordingOutput output = new RecordingOutput();
        RtpPayloadReader reader = hevc(output);
        reader.onReceivingFirstPacket(NEAR_WRAP, 65534);
        RtpPacketReorderingQueue order = new RtpPacketReorderingQueue();
        // Each fragment has distinct data; RTP padding must not become part of the NAL unit.
        queue(order, 65534, NEAR_WRAP, false, 4, bytes(98, 1, 0x93, 0x80, 31));
        queue(order, 0, NEAR_WRAP, false, 2, bytes(98, 1, 0x53, 33));
        queue(order, 65535, NEAR_WRAP, false, 3, bytes(98, 1, 19, 32));
        queue(order, 1, NEAR_WRAP, true, 0, bytes(38, 1, 0, 34));
        RtpPacket packet;
        while ((packet = order.poll(0)) != null) {
            reader.consume(new ParsableByteArray(packet.payloadData), packet.timestamp, packet.sequenceNumber, packet.marker);
        }
        output.expect(0, 0, KEY, bytes(0, 0, 0, 1, 38, 1, 0x80, 31, 32, 33, 0, 0, 0, 1, 38, 1, 0, 34));
        consume(reader, 2, (NEAR_WRAP + 4500) & 0xFFFF_FFFFL, true, bytes(2, 1, 0x80, 40));
        output.expect(1, 50_000, 0, bytes(0, 0, 0, 1, 2, 1, 0x80, 40));
        // Invalid padding is a dropped packet, not a bad buffer read or slice bytes.
        byte[] invalid = rtp(3, 0, true, 2, bytes(2, 1, 0x80));
        invalid[invalid.length - 1] = (byte) 200;
        check(RtpPacket.parse(invalid, invalid.length) == null, "accepted invalid RTP padding");
    }

    private static void hevcPacketLossAndAggregation() throws Exception {
        RecordingOutput output = new RecordingOutput();
        RtpPayloadReader reader = hevc(output);
        reader.onReceivingFirstPacket(100, 1);
        // A missing middle fragment must never leave a partial IDR in the decoder queue.
        consume(reader, 1, 100, false, bytes(98, 1, 0x93, 0x80, 31));
        consume(reader, 3, 100, true, bytes(98, 1, 0x53, 33));
        consume(reader, 4, 4600, true, bytes(2, 1, 0x80, 40));
        // One valid aggregate followed by a truncated inner NAL must be discarded atomically.
        consume(reader, 5, 9100, true, bytes(96, 1, 0, 3, 38, 1, 0x80, 0, 8, 41));
        check(output.samples.isEmpty() && output.data.size() == 0, "corrupt HEVC picture reached decoder");
        // CRA + trailing SEI in one aggregation packet: SEI must not clear the keyframe flag.
        consume(reader, 6, 13600, true, bytes(96, 1, 0, 4, 42, 1, 0x80, 43, 0, 3, 80, 1, 44));
        output.expect(0, 150_000, KEY, bytes(0, 0, 0, 1, 42, 1, 0x80, 43, 0, 0, 0, 1, 80, 1, 44));
    }

    private static void mpegAudioFramesAndFragments() throws Exception {
        MediaDescription media = new MediaDescription.Builder("audio", 0, "RTP/AVP", 14).build();
        check(RtpPayloadFormat.isFormatSupported(media), "static MPA track omitted");
        RtpPayloadFormat format = RtspMediaTrack.generatePayloadFormat(media);
        RecordingOutput output = new RecordingOutput();
        RtpPayloadReader reader = new DefaultRtpPayloadReaderFactory().createPayloadReader(format);
        reader.createTracks(output, 0);
        reader.onReceivingFirstPacket(NEAR_WRAP, 65534);
        byte[] mp3 = Arrays.copyOf(bytes(0xFF, 0xFB, 0x94, 0xC0, 12, 13), 384);
        consume(reader, 65534, NEAR_WRAP, false, mpa(0, mp3, mp3));
        output.expect(0, 0, KEY, mp3);
        output.expect(1, 24_000, KEY, mp3);
        long next = (NEAR_WRAP + 4320) & 0xFFFF_FFFFL;
        consume(reader, 65535, next, false, mpa(0, Arrays.copyOf(mp3, 3)));
        consume(reader, 0, next, false, mpa(3, Arrays.copyOfRange(mp3, 3, mp3.length)));
        output.expect(2, 48_000, KEY, mp3);
        next += 2160;
        consume(reader, 1, next, false, mpa(0, Arrays.copyOf(mp3, 100)));
        consume(reader, 3, next, true, mpa(100, Arrays.copyOfRange(mp3, 100, mp3.length)));
        check(output.samples.size() == 3, "accepted a fragment after losing its predecessor");
        check(MimeTypes.AUDIO_MPEG.equals(output.format.sampleMimeType)
                && output.format.channelCount == 1 && output.format.sampleRate == 48_000, "wrong MP3 playback format");
        // A different encoder's sample rate and stereo mode come from its MPEG frame, not 90 kHz SDP.
        byte[] stereo = Arrays.copyOf(bytes(0xFF, 0xFB, 0x90, 0), 417);
        consume(reader, 4, next + 2160, true, mpa(0, stereo));
        output.expect(3, 96_000, KEY, stereo);
        check(output.format.sampleRate == 44_100 && output.format.channelCount == 2, "ignored the MP3 frame header");
    }

    private static void aacAudioSpecificConfig() throws Exception {
        MediaDescription media = new MediaDescription.Builder("audio", 0, "RTP/AVP", 97)
                .addAttribute("rtpmap", "97 MPEG4-GENERIC/32000")
                .addAttribute("fmtp", "97 profile-level-id=1;mode=AAC-hbr;sizelength=13;"
                        + "indexlength=3;indexdeltalength=3;config=1290").build();
        Format format = RtspMediaTrack.generatePayloadFormat(media).format;
        check(format.channelCount == 2 && format.sampleRate == 32_000
                && "mp4a.40.2".equals(format.codecs)
                && Arrays.equals(bytes(0x12, 0x90), format.initializationData.get(0)),
                "ignored stereo AAC AudioSpecificConfig when RTPMAP omits channel count");

        RecordingOutput output = new RecordingOutput();
        RtpPayloadReader reader = new DefaultRtpPayloadReaderFactory()
                .createPayloadReader(RtspMediaTrack.generatePayloadFormat(media));
        reader.createTracks(output, 0);
        byte[] au = bytes(0, 16, 0, 16, 0x21, 0x1C);
        reader.onReceivingFirstPacket(NEAR_WRAP, 65535);
        consume(reader, 65535, NEAR_WRAP, true, au);
        long next = (NEAR_WRAP + 186240) & 0xFFFF_FFFFL;
        consume(reader, 0, next, true, au);
        consume(reader, 1, next + 1024, true, au);
        output.expect(0, 0, KEY, bytes(0x21, 0x1C));
        output.expect(1, 32_000, KEY, bytes(0x21, 0x1C));
        output.expect(2, 64_000, KEY, bytes(0x21, 0x1C));
        consume(reader, 2, next + 33_024, true, au);
        output.expect(3, 1_064_000, KEY, bytes(0x21, 0x1C));

        reader.onReceivingFirstPacket(0, 10);
        consume(reader, 10, 0, true, au);
        consume(reader, 12, 32_000, true, au);
        output.expect(5, 1_000_000, KEY, bytes(0x21, 0x1C));
        reader.seek(0, 2_500_000);
        consume(reader, 13, 0, true, au);
        consume(reader, 14, 32_000, true, au);
        output.expect(7, 3_500_000, KEY, bytes(0x21, 0x1C));
    }

    private static RtpPayloadReader hevc(RecordingOutput output) {
        RtpPayloadFormat format = new RtpPayloadFormat(new Format.Builder().setSampleMimeType(MimeTypes.VIDEO_H265)
                .build(), 96, 90_000, Collections.emptyMap(), "H265");
        RtpPayloadReader reader = new DefaultRtpPayloadReaderFactory().createPayloadReader(format);
        reader.createTracks(output, 0);
        return reader;
    }

    private static void consume(RtpPayloadReader reader, int seq, long time, boolean marker, byte[] payload)
            throws Exception {
        reader.consume(new ParsableByteArray(payload), time, seq, marker);
    }

    private static void queue(RtpPacketReorderingQueue order, int seq, long time, boolean marker, int padding, byte[] data) {
        byte[] wire = rtp(seq, time, marker, padding, data);
        order.offer(RtpPacket.parse(wire, wire.length), 1);
    }

    private static byte[] rtp(int seq, long time, boolean marker, int padding, byte[] payload) {
        byte[] wire = new byte[12 + payload.length + padding];
        wire[0] = (byte) (0x80 | (padding == 0 ? 0 : 0x20));
        wire[1] = (byte) (96 | (marker ? 0x80 : 0));
        wire[2] = (byte) (seq >> 8);
        wire[3] = (byte) seq;
        for (int i = 0; i < 4; i++) wire[4 + i] = (byte) (time >> (24 - 8 * i));
        System.arraycopy(payload, 0, wire, 12, payload.length);
        if (padding != 0) wire[wire.length - 1] = (byte) padding;
        return wire;
    }

    private static byte[] mpa(int offset, byte[]... frames) {
        ByteArrayOutputStream packet = new ByteArrayOutputStream();
        packet.write(0);
        packet.write(0);
        packet.write(offset >> 8);
        packet.write(offset);
        for (byte[] frame : frames) packet.write(frame, 0, frame.length);
        return packet.toByteArray();
    }

    private static byte[] bytes(int... values) {
        byte[] out = new byte[values.length];
        for (int i = 0; i < values.length; i++) out[i] = (byte) values[i];
        return out;
    }

    private static void check(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    private static final class RecordingOutput implements ExtractorOutput, TrackOutput {
        final ByteArrayOutputStream data = new ByteArrayOutputStream();
        final List<byte[]> samples = new ArrayList<>();
        final List<Long> timestamps = new ArrayList<>();
        final List<Integer> flags = new ArrayList<>();
        Format format;

        @Override public TrackOutput track(int id, int type) { return this; }
        @Override public void endTracks() {}
        @Override public void seekMap(SeekMap map) {}
        @Override public void format(Format format) { this.format = format; }
        @Override public int sampleData(DataReader input, int length, boolean eof, int part) {
            throw new AssertionError("unexpected streamed sample");
        }
        @Override public void sampleData(ParsableByteArray input, int length, int part) {
            data.write(input.getData(), input.getPosition(), length);
            input.skipBytes(length);
        }
        @Override public void sampleMetadata(long timestamp, int flags, int size, int offset, CryptoData crypto) {
            byte[] written = data.toByteArray();
            int end = written.length - offset;
            check(end >= size && end >= 0, "sample metadata exceeds available bytes");
            samples.add(Arrays.copyOfRange(written, end - size, end));
            timestamps.add(timestamp);
            this.flags.add(flags);
            data.reset();
            data.write(written, end, offset);
        }

        void expect(int index, long timestamp, int flags, byte[] payload) {
            check(index < samples.size(), "missing decoded sample " + index);
            check(Arrays.equals(payload, samples.get(index)), "wrong sample bytes for sample " + index);
            check(timestamp == timestamps.get(index), "wrong RTP time for sample " + index);
            check(flags == this.flags.get(index), "wrong flags for sample " + index);
        }
    }
}

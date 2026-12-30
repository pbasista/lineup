package org.lineup.tv;

import android.media.MediaCodec;
import android.media.MediaFormat;
import android.os.Bundle;
import android.os.Handler;
import android.os.PersistableBundle;
import android.util.Log;
import android.view.Surface;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.decoder.CryptoInfo;
import androidx.media3.exoplayer.mediacodec.MediaCodecAdapter;
import java.nio.ByteBuffer;

/** A short compressed-video FIFO ahead of a synchronous, clear, tunneled codec.
 * Slot reservation and draining stay with MediaCodec; no JNI on buffer polling. */
@UnstableApi
final class VideoInputAhead implements MediaCodecAdapter {
    private static final int MIB = 1024 * 1024;
    private static final int MAX_BYTES = 10 * MIB;
    private static final int PAYLOAD_BYTES = 3 * MIB;
    private static final int MAX_SAMPLES = 30;
    private static final long MAX_MEDIA_US = 400_000;
    private static final int SOFTWARE_INDEX = Integer.MAX_VALUE;

    private final MediaCodecAdapter codec;
    private final int[] offsets = new int[MAX_SAMPLES], sizes = new int[MAX_SAMPLES], flags = new int[MAX_SAMPLES];
    private final long[] timesUs = new long[MAX_SAMPLES];
    private byte[] data;
    private int first, count, end, reserved = -1, inputCapacity;
    private boolean tail;

    VideoInputAhead(MediaCodecAdapter codec) { this.codec = codec; }

    void setTail(boolean tail) { this.tail = tail; }

    void logHandoff(String slot) {
        int bytes = count == 0 ? 0 : end - offsets[first];
        Log.i("LineUpPlayback", "video-tail-handoff slot=" + slot + " samples=" + count + " bytes=" + bytes
                + " spanUs=" + spanUs() + " inputCapacity=" + inputCapacity);
    }

    @Override public int dequeueInputBufferIndex() {
        drain();
        if (count == 0) {
            int index = codec.dequeueInputBufferIndex();
            if (index >= 0) return index;
        }
        if (!tail || count == MAX_SAMPLES || inputCapacity <= 0
                || (count > 0 && spanUs() >= MAX_MEDIA_US)) return MediaCodec.INFO_TRY_AGAIN_LATER;
        if (inputCapacity >= MAX_BYTES) return MediaCodec.INFO_TRY_AGAIN_LATER;
        if (data == null) {
            int budget = inputCapacity + Math.min(PAYLOAD_BYTES, MAX_BYTES - inputCapacity);
            data = new byte[budget];
            Log.i("LineUpPlayback", "video-tail-buffer inputCapacity=" + inputCapacity + " budgetBytes=" + budget);
        }
        if (inputCapacity > data.length) return MediaCodec.INFO_TRY_AGAIN_LATER;
        // Keep a full-size contiguous slot so a large sample can never force a codec flush.
        // Slide only when the consumed prefix is needed to make that slot available.
        if (count == 0) end = 0;
        if (inputCapacity > data.length - end && !compact()) return MediaCodec.INFO_TRY_AGAIN_LATER;
        reserved = end;
        return SOFTWARE_INDEX;
    }

    private boolean compact() {
        int head = offsets[first];
        int unread = end - head;
        if (inputCapacity > data.length - unread) return false;
        System.arraycopy(data, head, data, 0, unread);
        for (int i = 0; i < count; i++) offsets[(first + i) % MAX_SAMPLES] -= head;
        end = unread;
        return true;
    }

    @Override public ByteBuffer getInputBuffer(int index) {
        if (index == SOFTWARE_INDEX) return ByteBuffer.wrap(data, reserved, inputCapacity).slice();
        ByteBuffer buffer = codec.getInputBuffer(index);
        if (buffer != null) inputCapacity = buffer.capacity();
        return buffer;
    }

    @Override public void queueInputBuffer(int index, int offset, int size, long presentationUs, int options) {
        if (index != SOFTWARE_INDEX) {
            codec.queueInputBuffer(index, offset, size, presentationUs, options);
            return;
        }
        int slot = (first + count) % MAX_SAMPLES;
        offsets[slot] = reserved + offset;
        sizes[slot] = size;
        flags[slot] = options;
        timesUs[slot] = presentationUs;
        end = offsets[slot] + size;
        reserved = -1;
        count++;
    }

    private long spanUs() {
        long min = Long.MAX_VALUE, max = Long.MIN_VALUE;
        for (int i = 0; i < count; i++) {
            int slot = (first + i) % MAX_SAMPLES;
            if (sizes[slot] == 0) continue;
            min = Math.min(min, timesUs[slot]);
            max = Math.max(max, timesUs[slot]);
        }
        return max == Long.MIN_VALUE ? 0 : max - min;
    }

    private void drain() {
        while (count > 0) {
            int index = codec.dequeueInputBufferIndex();
            if (index < 0) return;
            int size = sizes[first];
            if (size > 0) {
                ByteBuffer input = codec.getInputBuffer(index);
                input.clear();
                input.put(data, offsets[first], size);
            }
            codec.queueInputBuffer(index, 0, size, timesUs[first], flags[first]);
            first = (first + 1) % MAX_SAMPLES;
            count--;
        }
    }

    private void clear() {
        first = count = end = 0;
        reserved = -1;
        tail = false;
    }

    @Override public void flush() {
        clear();
        codec.flush();
    }

    @Override public void release() {
        clear();
        data = null;
        codec.release();
    }

    @Override public void queueSecureInputBuffer(int index, int offset, CryptoInfo info, long presentationUs, int options) {
        if (index == SOFTWARE_INDEX) throw new IllegalStateException("Encrypted input in clear tunnel lookahead");
        codec.queueSecureInputBuffer(index, offset, info, presentationUs, options);
    }

    @Override public int dequeueOutputBufferIndex(MediaCodec.BufferInfo info) {
        // Media3 still polls outputs after it reads source EOS, until the native codec
        // outputs its EOS. Keep feeding the FIFO while its input polling is paused.
        drain();
        return codec.dequeueOutputBufferIndex(info);
    }
    @Override public MediaFormat getOutputFormat() { return codec.getOutputFormat(); }
    @Override public ByteBuffer getOutputBuffer(int index) { return codec.getOutputBuffer(index); }
    @Override public void releaseOutputBuffer(int index, boolean render) { codec.releaseOutputBuffer(index, render); }
    @Override public void releaseOutputBuffer(int index, long timeNs) { codec.releaseOutputBuffer(index, timeNs); }
    @Override public void setOnFrameRenderedListener(OnFrameRenderedListener listener, Handler handler) {
        codec.setOnFrameRenderedListener(listener, handler);
    }
    @Override public boolean registerOnBufferAvailableListener(OnBufferAvailableListener listener) {
        return codec.registerOnBufferAvailableListener(listener);
    }
    @Override public void setOutputSurface(Surface surface) { codec.setOutputSurface(surface); }
    @Override public void detachOutputSurface() { codec.detachOutputSurface(); }
    @Override public void setParameters(Bundle params) { codec.setParameters(params); }
    @Override public void setVideoScalingMode(int mode) { codec.setVideoScalingMode(mode); }
    @Override public boolean needsReconfiguration() { return codec.needsReconfiguration(); }
    @Override public PersistableBundle getMetrics() { return codec.getMetrics(); }
}

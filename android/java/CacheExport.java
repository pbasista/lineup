package org.lineup.tv;

import android.media.MediaCodec;
import android.media.MediaExtractor;
import android.media.MediaFormat;
import android.media.MediaMuxer;
import android.os.Build;
import androidx.media3.common.util.UnstableApi;
import java.io.EOFException;
import java.io.File;
import java.io.IOException;
import java.nio.ByteBuffer;
import org.json.JSONException;
import org.json.JSONObject;

/** Media3 sources and Android's extractor/muxer for the Rust export worker. */
@UnstableApi
final class CacheExport implements AutoCloseable {
    private static native void nativeSweep(String cache);
    private native String nativePrepare(String cache, CacheCatalog.Lease lease,
            CacheCatalog.Source primary, CacheCatalog.Source secondary,
            boolean video, boolean primaryHasVideo, boolean webm);

    static void sweep(File cache) { nativeSweep(cache.getAbsolutePath()); }

    static JSONObject prepare(File cache, CacheCatalog.Lease lease) {
        JSONObject result = null;
        try (CacheCatalog.Source primary = lease.primary; CacheCatalog.Source secondary = lease.secondary;
             CacheExport platform = new CacheExport()) {
            CacheCatalog.Recipe recipe = lease.recipe;
            String response = platform.nativePrepare(cache.getAbsolutePath(), lease, primary, secondary,
                    recipe.video, !recipe.format.video.isEmpty(), "webm".equals(recipe.format.container));
            if (response != null) result = new JSONObject(response);
            if (result != null) return result;
        } catch (IOException | JSONException | RuntimeException unavailable) {
            if (result != null && result.has("path")) new File(result.optString("path")).delete();
        }
        return Engine.json("status", 503, "error", "Could not prepare cached media");
    }

    private Track picture, sound;
    private MediaMuxer muxer;
    private int pictureIndex, soundIndex;
    private MediaCodec.BufferInfo info;

    private Track openTrack(CacheCatalog.Source source, boolean video) throws IOException {
        Track track = new Track(source, video);
        if (video) picture = track;
        else sound = track;
        return track;
    }

    private void startMux(String path, boolean webm) throws IOException {
        muxer = new MediaMuxer(path, webm ? MediaMuxer.OutputFormat.MUXER_OUTPUT_WEBM
                : MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4);
        if (picture != null) pictureIndex = muxer.addTrack(picture.format);
        soundIndex = muxer.addTrack(sound.format);
        info = new MediaCodec.BufferInfo();
        muxer.start();
    }

    private void writeSample(ByteBuffer sample, int length, long time, boolean video, boolean sync) {
        info.set(0, length, time, sync ? MediaCodec.BUFFER_FLAG_KEY_FRAME : 0);
        muxer.writeSampleData(video ? pictureIndex : soundIndex, sample, info);
    }

    private void finishMux() {
        MediaMuxer output = muxer;
        muxer = null;
        try {
            output.stop();
        } finally {
            output.release();
        }
    }

    @Override public void close() {
        try (Track video = picture; Track audio = sound) {
            if (muxer != null) muxer.release();
        }
    }

    private static final class Track implements AutoCloseable {
        private final MediaExtractor extractor = new MediaExtractor();
        private final MediaFormat format;
        private final String mime;
        private final boolean video;

        Track(CacheCatalog.Source source, boolean video) throws IOException {
            this.video = video;
            String kind = video ? "video/" : "audio/";
            try {
                extractor.setDataSource(source);
                for (int i = 0; i < extractor.getTrackCount(); i++) {
                    MediaFormat candidate = extractor.getTrackFormat(i);
                    String type = candidate.getString(MediaFormat.KEY_MIME);
                    if (type != null && type.startsWith(kind)) {
                        extractor.selectTrack(i);
                        format = candidate;
                        mime = type;
                        return;
                    }
                }
                throw new IOException("Cached track not found");
            } catch (IOException | RuntimeException e) {
                extractor.release();
                throw e;
            }
        }

        private long time() { return extractor.getSampleTime(); }

        private long advance() {
            extractor.advance();
            return time();
        }

        private long sampleCapacity() {
            if (Build.VERSION.SDK_INT >= 28) return extractor.getSampleSize();
            // Older extractors don't expose the exact size until reading the sample.
            if (format.containsKey(MediaFormat.KEY_MAX_INPUT_SIZE)) return format.getInteger(MediaFormat.KEY_MAX_INPUT_SIZE);
            return video ? 8 * 1024 * 1024 : 128 * 1024;
        }

        private long extract(ByteBuffer buffer) throws IOException {
            int flags = extractor.getSampleFlags();
            if ((flags & (MediaExtractor.SAMPLE_FLAG_ENCRYPTED | MediaExtractor.SAMPLE_FLAG_PARTIAL_FRAME)) != 0) {
                throw new IOException("Not an unencrypted complete sample");
            }
            buffer.clear();
            int length = extractor.readSampleData(buffer, 0);
            if (length <= 0 || length > buffer.capacity()) throw new EOFException("Cached sample truncated");
            buffer.position(0);
            buffer.limit(length);
            return ((long) length << 1) | ((flags & MediaExtractor.SAMPLE_FLAG_SYNC) != 0 ? 1 : 0);
        }

        private long[] parameters() {
            long duration = format.containsKey(MediaFormat.KEY_DURATION) ? format.getLong(MediaFormat.KEY_DURATION) : 0;
            return video ? new long[] {duration, format.getInteger(MediaFormat.KEY_WIDTH),
                    format.getInteger(MediaFormat.KEY_HEIGHT), optional(MediaFormat.KEY_COLOR_STANDARD),
                    optional(MediaFormat.KEY_COLOR_RANGE), optional(MediaFormat.KEY_COLOR_TRANSFER)}
                    : new long[] {duration, format.getInteger(MediaFormat.KEY_SAMPLE_RATE),
                            format.getInteger(MediaFormat.KEY_CHANNEL_COUNT), 0, 0, 0};
        }

        private int optional(String key) { return format.containsKey(key) ? format.getInteger(key) : 0; }

        private byte[] codecData(int index, int limit) throws IOException {
            ByteBuffer data = format.getByteBuffer("csd-" + index);
            if (data == null) return null;
            if (!data.hasRemaining() || data.remaining() > limit) throw new IOException("Invalid codec configuration");
            byte[] copy = new byte[data.remaining()];
            data.duplicate().get(copy);
            return copy;
        }

        @Override public void close() { extractor.release(); }
    }
}

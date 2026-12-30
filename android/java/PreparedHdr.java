package org.lineup.tv;

import android.content.Context;
import android.media.MediaCodecInfo.CodecProfileLevel;
import android.media.MediaExtractor;
import android.media.MediaFormat;
import android.net.Uri;
import android.view.Display;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.exoplayer.mediacodec.MediaCodecInfo;
import androidx.media3.exoplayer.mediacodec.MediaCodecUtil;
import java.io.File;
import java.io.IOException;
import java.io.RandomAccessFile;

import static android.media.MediaFormat.*;

/** Optional, video-only HEVC input. Run the probe on the cache worker. */
@UnstableApi
final class PreparedHdr {
    private static native String nativeFile(String directory, String id, long durationMs);
    private static native boolean nativeUsable(boolean main10, boolean hdrColor, boolean supportedTransfer,
                                               long durationUs, long expectedMs, int width, int height,
                                               int level, float fps);
    private static native boolean nativeMatchesPolicy(int width, int height, float fps, int maxHeight,
                                                       double minimumFps);
    final Uri uri;
    final float fps;
    private final int width, height;

    private PreparedHdr(File file, float fps, int width, int height) {
        uri = Uri.fromFile(file);
        this.fps = fps;
        this.width = width;
        this.height = height;
    }

    boolean matchesPolicy(int maxHeight, double minimumFps) {
        return nativeMatchesPolicy(width, height, fps, maxHeight, minimumFps);
    }

    static PreparedHdr find(Context context, Display display, boolean tunnelAllowed, String id, long durationMs) {
        try {
            Display.HdrCapabilities hdr = display.isValid() ? display.getHdrCapabilities() : null;
            if (hdr == null) return null;
            int[] types = hdr.getSupportedHdrTypes();
            if (types.length == 0) return null;
            File external = context.getExternalFilesDir(null);
            if (external == null) return null;
            String path = nativeFile(external.getPath(), id, durationMs);
            if (path == null) return null;
            File expected = new File(path);
            MediaFormat format = inspect(expected);
            if (format == null) return null;
            int width = format.getInteger(KEY_WIDTH), height = format.getInteger(KEY_HEIGHT);
            int level = format.getInteger(KEY_LEVEL);
            float fps = frameRate(format);
            if (!nativeUsable(main10(format.getInteger(KEY_PROFILE)),
                    format.getInteger(KEY_COLOR_STANDARD) == COLOR_STANDARD_BT2020
                            && format.getInteger(KEY_COLOR_RANGE) == COLOR_RANGE_LIMITED,
                    supportsTransfer(types, format.getInteger(KEY_COLOR_TRANSFER)),
                    format.getLong(KEY_DURATION), durationMs, width, height, level, fps)) return null;
            return supportsDecoder(width, height, fps, level, false)
                    || tunnelAllowed && supportsDecoder(width, height, fps, level, true)
                    ? new PreparedHdr(expected, fps, width, height) : null;
        } catch (IOException | RuntimeException | MediaCodecUtil.DecoderQueryException ignored) {
            // The optional file or its media metadata can be missing or malformed.
            return null;
        }
    }

    private static MediaFormat inspect(File file) throws IOException {
        try (RandomAccessFile input = new RandomAccessFile(file, "r")) {
            MediaExtractor extractor = new MediaExtractor();
            try {
                extractor.setDataSource(input.getFD());
                if (extractor.getTrackCount() != 1) return null;
                MediaFormat format = extractor.getTrackFormat(0);
                if (!MIMETYPE_VIDEO_HEVC.equals(format.getString(KEY_MIME))) return null;
                extractor.selectTrack(0);
                int flags = extractor.getSampleFlags();
                // Legacy extractors may report pre-edit CTS for HEVC with reordered frames.
                return extractor.getSampleTime() >= 0 && (flags & MediaExtractor.SAMPLE_FLAG_SYNC) != 0
                        && (flags & MediaExtractor.SAMPLE_FLAG_ENCRYPTED) == 0 ? format : null;
            } finally {
                extractor.release();
            }
        }
    }

    private static float frameRate(MediaFormat format) {
        try {
            return format.getInteger(KEY_FRAME_RATE);
        } catch (ClassCastException floatRate) {
            return format.getFloat(KEY_FRAME_RATE);
        }
    }

    private static boolean supportsTransfer(int[] types, int transfer) {
        for (int type : types) {
            if (transfer == COLOR_TRANSFER_HLG && type == Display.HdrCapabilities.HDR_TYPE_HLG) return true;
            if (transfer == COLOR_TRANSFER_ST2084 && (type == Display.HdrCapabilities.HDR_TYPE_HDR10
                    || type == Display.HdrCapabilities.HDR_TYPE_HDR10_PLUS)) return true;
        }
        return false;
    }

    private static boolean supportsDecoder(int width, int height, float fps, int level, boolean tunnel)
            throws MediaCodecUtil.DecoderQueryException {
        for (MediaCodecInfo decoder : MediaCodecUtil.getDecoderInfos(MIMETYPE_VIDEO_HEVC, false, tunnel)) {
            for (CodecProfileLevel supported : decoder.getProfileLevels()) {
                // Older TVs can decode PQ on the same Main10 component that they use for HLG.
                if (main10(supported.profile) && supported.level >= level
                        && decoder.isVideoSizeAndRateSupportedV21(width, height, fps)) return true;
            }
        }
        return false;
    }

    private static boolean main10(int profile) {
        return profile == CodecProfileLevel.HEVCProfileMain10 || profile == CodecProfileLevel.HEVCProfileMain10HDR10
                || profile == CodecProfileLevel.HEVCProfileMain10HDR10Plus;
    }
}

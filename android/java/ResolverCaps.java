package org.lineup.tv;

import android.content.Context;
import android.hardware.display.DisplayManager;
import android.media.MediaCodecInfo;
import android.media.MediaCodecInfo.CodecCapabilities;
import android.media.MediaCodecInfo.CodecProfileLevel;
import android.media.MediaCodecInfo.VideoCapabilities;
import android.media.MediaCodecList;
import android.os.Build;
import android.util.Log;
import android.util.Range;
import android.view.Display;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.Locale;
import java.util.Map;
import java.util.Set;

final class ResolverCaps {
    private static final String TAG = "LineUpResolver";
    static final int[] HEIGHTS = {240, 360, 480, 720, 1080, 1440, 2160};
    private static final int[] WIDTHS = {426, 640, 854, 1280, 1920, 2560, 3840};
    private static JSONObject cached;

    private ResolverCaps() {}

    /** Read once off the UI thread; callers must not modify the returned table. */
    static synchronized JSONObject read(Context context) {
        if (cached != null) return cached;
        Map<String, double[]> rates = new LinkedHashMap<>();
        double[] softwareAvc = new double[HEIGHTS.length];
        Set<String> tunneled = new LinkedHashSet<>();
        Set<String> audio = new LinkedHashSet<>();
        // AAC-LC is part of Android's baseline decoder support.
        audio.add("aac");
        // The regular list can omit decoders that require tunneling, which Media3 can use.
        for (MediaCodecInfo decoder : new MediaCodecList(MediaCodecList.ALL_CODECS).getCodecInfos()) {
            if (decoder.isEncoder() || (Build.VERSION.SDK_INT >= 29 && decoder.isAlias())) continue;
            boolean hardware = hardware(decoder);
            for (String mime : decoder.getSupportedTypes()) {
                String audioCodec = audioCodec(mime);
                if (audioCodec != null) {
                    try {
                        CodecCapabilities caps = decoder.getCapabilitiesForType(mime);
                        if (!caps.isFeatureRequired(CodecCapabilities.FEATURE_SecurePlayback)
                                && !caps.isFeatureRequired(CodecCapabilities.FEATURE_TunneledPlayback)) audio.add(audioCodec);
                    } catch (IllegalArgumentException ignored) {
                        // This vendor decoder does not expose usable capabilities for the MIME.
                    }
                    continue;
                }
                String family = family(mime);
                if (family == null || (!hardware && !family.equals("avc"))) continue;
                try {
                    CodecCapabilities caps = decoder.getCapabilitiesForType(mime);
                    if (caps.isFeatureRequired(CodecCapabilities.FEATURE_SecurePlayback)) continue;
                    VideoCapabilities video = caps.getVideoCapabilities();
                    if (video == null) continue;
                    if (!hardware) {
                        if (!caps.isFeatureRequired(CodecCapabilities.FEATURE_TunneledPlayback)) {
                            mergeRates(video, softwareAvc, null, 720, 30);
                        }
                        continue;
                    }
                    double[] standard = rates.computeIfAbsent(family, key -> new double[HEIGHTS.length]);
                    double[] tenBit = supports10Bit(family, caps)
                            ? rates.computeIfAbsent(family + "-10", key -> new double[HEIGHTS.length]) : null;
                    mergeRates(video, standard, tenBit, 2160, 60);
                    if (caps.isFeatureSupported(CodecCapabilities.FEATURE_TunneledPlayback)) tunneled.add(family);
                } catch (IllegalArgumentException ignored) {
                    // A vendor codec can list a MIME type without a usable capability table.
                }
            }
        }
        if (softwareAvc[0] > 0) {
            double[] avc = rates.computeIfAbsent("avc", key -> new double[HEIGHTS.length]);
            for (int i = 0; i < avc.length; i++) avc[i] = Math.max(avc[i], softwareAvc[i]);
        }
        DisplayManager manager = context.getSystemService(DisplayManager.class);
        Display display = manager == null ? null : manager.getDisplay(Display.DEFAULT_DISPLAY);
        // The UI's active mode does not describe the tunneled video plane's size or rate.
        Display.HdrCapabilities displayHdr = display == null ? null : display.getHdrCapabilities();
        boolean hdr10 = false, hlg = false, dolby = false, hdr10Plus = false;
        if (displayHdr != null) {
            for (int type : displayHdr.getSupportedHdrTypes()) {
                if (type == Display.HdrCapabilities.HDR_TYPE_HDR10) hdr10 = true;
                else if (type == Display.HdrCapabilities.HDR_TYPE_HLG) hlg = true;
                else if (type == Display.HdrCapabilities.HDR_TYPE_DOLBY_VISION) dolby = true;
                else if (type == Display.HdrCapabilities.HDR_TYPE_HDR10_PLUS) hdr10Plus = true;
            }
        }
        JSONObject out = new JSONObject();
        try {
            out.put("hdr10", hdr10 || hdr10Plus);
            out.put("hlg", hlg);
            out.put("dolby", dolby);
            out.put("hdr10plus", hdr10Plus);
            out.put("tunneled", new JSONArray(tunneled));
            out.put("audio", new JSONArray(audio));
            for (Map.Entry<String, double[]> entry : rates.entrySet()) {
                JSONArray values = new JSONArray();
                for (double fps : entry.getValue()) values.put(fps);
                out.put(entry.getKey(), values);
            }
        } catch (JSONException impossible) {
            throw new IllegalStateException(impossible);
        }
        Log.i(TAG, "codec_fps_by_height_240_360_480_720_1080_1440_2160=" + out);
        cached = out;
        return out;
    }

    private static boolean hardware(MediaCodecInfo codec) {
        if (Build.VERSION.SDK_INT >= 29) return codec.isHardwareAccelerated();
        String name = codec.getName().toLowerCase(Locale.ROOT);
        return !name.startsWith("omx.google.") && !name.startsWith("c2.android.")
                && !name.startsWith("c2.google.") && !name.startsWith("omx.ffmpeg.")
                && !name.endsWith(".sw");
    }

    private static String audioCodec(String mime) {
        switch (mime.toLowerCase(Locale.ROOT)) {
            case "audio/opus": return "opus";
            case "audio/vorbis": return "vorbis";
            default: return null;
        }
    }

    private static String family(String mime) {
        switch (mime.toLowerCase(Locale.ROOT)) {
            case "video/avc": return "avc";
            case "video/x-vnd.on2.vp9": return "vp9";
            case "video/hevc": return "hevc";
            case "video/av01": return "av1";
            default: return null;
        }
    }

    private static boolean supports10Bit(String family, CodecCapabilities caps) {
        for (CodecProfileLevel level : caps.profileLevels) {
            int p = level.profile;
            switch (family) {
                case "vp9":
                    if (p == CodecProfileLevel.VP9Profile2 || p == CodecProfileLevel.VP9Profile2HDR
                            || p == CodecProfileLevel.VP9Profile2HDR10Plus) return true;
                    break;
                case "hevc":
                    if (p == CodecProfileLevel.HEVCProfileMain10 || p == CodecProfileLevel.HEVCProfileMain10HDR10
                            || p == CodecProfileLevel.HEVCProfileMain10HDR10Plus) return true;
                    break;
                case "av1":
                    if (p == CodecProfileLevel.AV1ProfileMain10 || p == CodecProfileLevel.AV1ProfileMain10HDR10
                            || p == CodecProfileLevel.AV1ProfileMain10HDR10Plus) return true;
                    break;
                default: return false;
            }
        }
        return false;
    }

    private static void mergeRates(VideoCapabilities video, double[] standard, double[] tenBit, int maxHeight, int maxFps) {
        for (int i = 0; i < HEIGHTS.length && HEIGHTS[i] <= maxHeight; i++) {
            int width = align(WIDTHS[i], video.getWidthAlignment());
            int height = align(HEIGHTS[i], video.getHeightAlignment());
            if (!video.isSizeSupported(width, height)) continue;
            try {
                Range<Double> supported = video.getSupportedFrameRatesFor(width, height);
                double fps = Math.min(maxFps, supported.getUpper());
                standard[i] = Math.max(standard[i], fps);
                if (tenBit != null) tenBit[i] = Math.max(tenBit[i], fps);
            } catch (IllegalArgumentException ignored) {
                // Unsupported width/height combination despite independent size ranges.
            }
        }
    }

    private static int align(int size, int alignment) {
        return (size + alignment - 1) & -alignment;
    }
}

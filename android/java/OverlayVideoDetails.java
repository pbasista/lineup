package org.lineup.tv;

import java.text.DecimalFormat;
import java.util.Locale;

final class OverlayVideoDetails {
    private OverlayVideoDetails() {}

    static String frameRate(double fps, DecimalFormat numbers, String template) {
        return Double.isFinite(fps) && fps > 0 ? template.replace("{fps}", numbers.format(fps)) : "";
    }

    static String format(int width, int height, String rate, boolean hdr, String videoCodec) {
        StringBuilder text = new StringBuilder();
        if (height > 0) {
            if (width > 0) text.append(width).append('×');
            text.append(height);
            if (width <= 0) text.append(" px");
        }
        if (!rate.isEmpty()) {
            separate(text);
            text.append(rate);
        }
        // Missing video metadata is not evidence that the video is SDR.
        if (hdr || width > 0 || height > 0 || !rate.isEmpty() || !videoCodec.isEmpty()) {
            separate(text);
            text.append(hdr ? "HDR" : "SDR");
        }
        return text.toString();
    }

    private static void separate(StringBuilder text) {
        if (text.length() > 0) text.append("  ");
    }

    static String singleLine(String text) {
        return text.replace('\n', ' ').replace('\r', ' ').replace('\u0085', ' ')
                .replace('\u2028', ' ').replace('\u2029', ' ');
    }

    // Reserve room for the shorter selected-track label before sharing the rest.
    static float audioWidth(float space, float audio, float subtitles) {
        return Math.min(audio, Math.max(space / 2, space - subtitles));
    }

    static String videoCodec(String codec) {
        String name = codec.toLowerCase(Locale.ROOT);
        if (name.startsWith("avc") || name.equals("video/avc") || name.equals("h264")) return "H.264";
        if (name.startsWith("hvc1") || name.startsWith("hev1") || name.endsWith("/hevc")
                || name.equals("hevc") || name.equals("h265")) return "HEVC";
        if (name.startsWith("vp09") || name.endsWith("vp9")) return "VP9";
        if (name.startsWith("vp08") || name.endsWith("vp8")) return "VP8";
        if (name.startsWith("av01") || name.equals("video/av01") || name.equals("av1")) return "AV1";
        if (name.startsWith("dvhe") || name.startsWith("dvh1") || name.startsWith("dvav")
                || name.startsWith("dva1") || name.equals("video/dolby-vision")) return "Dolby Vision";
        if (name.startsWith("mp4v") || name.equals("video/mp4v-es")) return "MPEG-4";
        if (name.equals("video/mpeg2")) return "MPEG-2";
        return "";
    }

    static String audioCodec(String codec) {
        String name = codec.toLowerCase(Locale.ROOT);
        if (name.startsWith("mp4a.40.")) return "AAC";
        switch (name) {
            case "aac": case "mp4a.40": case "audio/aac": case "audio/mp4a-latm": return "AAC";
            case "mp3": case "audio/mpeg": case "mp4a.69": case "mp4a.6b": return "MP3";
            case "ac-3": case "ac3": case "audio/ac3": return "AC-3";
            case "ec-3": case "e-ac-3": case "eac3": case "audio/eac3": case "audio/eac3-joc": return "E-AC-3";
            case "ac-4": case "ac4": case "audio/ac4": return "AC-4";
            case "dts": case "dtsc": case "dtsh": case "dtsl": case "dtse":
            case "audio/vnd.dts": case "audio/vnd.dts.hd": return "DTS";
            case "truehd": case "mlpa": case "audio/true-hd": return "TrueHD";
            case "opus": case "audio/opus": return "Opus";
            case "flac": case "audio/flac": return "FLAC";
            case "vorbis": case "audio/vorbis": return "Vorbis";
            case "alac": case "audio/alac": return "ALAC";
            case "pcm": case "audio/raw": return "PCM";
            default: return "";
        }
    }
}
package org.lineup.tv;

import java.text.DecimalFormat;
import java.text.DecimalFormatSymbols;
import java.util.Locale;

/** Host JVM regression tests; compile with ../java/OverlayVideoDetails.java. */
public final class OverlayVideoDetailsTest {
    public static void main(String[] args) {
        DecimalFormat en = new DecimalFormat("0.###", DecimalFormatSymbols.getInstance(Locale.ENGLISH));
        DecimalFormat fr = new DecimalFormat("0.###", DecimalFormatSymbols.getInstance(Locale.FRENCH));
        expect("3840×2160  23.976 fps  HDR", OverlayVideoDetails.format(3840, 2160,
                OverlayVideoDetails.frameRate(23.976024, en, "{fps} fps"), true, "hev1"));
        expect("1920×1080  60 fps  SDR", OverlayVideoDetails.format(1920, 1080,
                OverlayVideoDetails.frameRate(60, en, "{fps} fps"), false, "avc1.64002a"));
        expect("1920×1080  29,97 i/s  SDR", OverlayVideoDetails.format(1920, 1080,
                OverlayVideoDetails.frameRate(29.97, fr, "{fps} i/s"), false, "avc1"));
        for (double absent : new double[]{0, -1, Double.NaN, Double.POSITIVE_INFINITY}) {
            expect("", OverlayVideoDetails.frameRate(absent, en, "{fps} fps"));
        }
        expect("1080 px  SDR", OverlayVideoDetails.format(0, 1080, "", false, ""));
        expect("SDR", OverlayVideoDetails.format(0, 0, "", false, "video/avc"));
        expect("", OverlayVideoDetails.format(0, 0, "", false, ""));
        expect("HDR", OverlayVideoDetails.format(0, 0, "", true, ""));
        expect("A title that  wraps in a catalog", OverlayVideoDetails.singleLine("A title\nthat\r\nwraps\u2028in a catalog"));

        expect("VP9", OverlayVideoDetails.videoCodec("vp09.02.51.10.01.09.16.09.01"));
        expect("AV1", OverlayVideoDetails.videoCodec("video/av01"));
        expect("Dolby Vision", OverlayVideoDetails.videoCodec("dvh1.08.06"));
        expect("", OverlayVideoDetails.videoCodec("video/unrecognized-codec"));
        expect("AAC", OverlayVideoDetails.audioCodec("mp4a.40.2"));
        expect("E-AC-3", OverlayVideoDetails.audioCodec("audio/eac3-joc"));
        expect("", OverlayVideoDetails.audioCodec("Commentary for Magnum Opus"));

        // A long selected label must not force the other track (including Off) out of the row.
        trackFits(62, 300, 21, 41, 21);
        trackFits(62, 23, 300, 23, 39);
        trackFits(62, 300, 400, 31, 31);
        trackFits(62, 20, 21, 20, 21);
    }

    private static void trackFits(float available, float audio, float subtitles, float wantAudio, float wantSubtitles) {
        float audioFit = OverlayVideoDetails.audioWidth(available, audio, subtitles);
        float subtitlesFit = Math.min(subtitles, available - audioFit);
        if (audioFit != wantAudio || subtitlesFit != wantSubtitles) {
            throw new AssertionError("track labels got " + audioFit + " and " + subtitlesFit
                    + " instead of " + wantAudio + " and " + wantSubtitles);
        }
    }

    private static void expect(String expected, String actual) {
        if (!expected.equals(actual)) throw new AssertionError("expected '" + expected + "', got '" + actual + "'");
    }
}
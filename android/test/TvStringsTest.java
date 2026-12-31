package org.lineup.tv;

/** Android runtime test with the app's native library and embedded translation catalogs. */
public final class TvStringsTest {
    public static void main(String[] args) {
        System.loadLibrary("lineup_tv");
        TvStrings strings = new TvStrings();
        String english = strings.recommendation(2160, 60);
        expect("Video up to 2160p · 60 fps", english);
        for (int i = 1; i < TvStrings.count(); i++) {
            String language = TvStrings.code(i);
            strings.select(language);
            String limit = strings.recommendation(2160, 60);
            if (limit.equals(english) || !limit.contains("2160p") || !limit.contains("60") || limit.contains("{")) {
                throw new AssertionError(language + ": " + limit);
            }
            expect("", strings.recommendation(-1, 0));
            String audio = strings.recommendation(0, 0);
            if (audio.isEmpty() || audio.equals("Audio only") || audio.contains("0p")) {
                throw new AssertionError(language + ": " + audio);
            }
            String heightOnly = strings.recommendation(720, 0);
            if (!heightOnly.contains("720p") || heightOnly.contains("Video up to")) {
                throw new AssertionError(language + ": " + heightOnly);
            }
            String error = "The media server returned HTTP 503.";
            String localized = strings.message(error);
            if (error.equals(localized) || !localized.contains("503")) {
                throw new AssertionError(language + ": " + localized);
            }
            expect("Custom server: HTTP 404", strings.message("Custom server: HTTP 404"));
        }
        strings.select("sk");
        String fractional = strings.frameRate(23.976024);
        if (!fractional.contains("23,976")) throw new AssertionError(fractional);
        strings.select("en");
        expect("23.976 fps", strings.frameRate(23.976024));
        expect(english, strings.recommendation(2160, 60));
    }

    private static void expect(String expected, String actual) {
        if (!expected.equals(actual)) throw new AssertionError("Expected " + expected + ", got " + actual);
    }
}

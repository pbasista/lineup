package org.lineup.tv;

import android.util.JsonReader;
import android.util.JsonToken;
import android.util.Log;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.text.DecimalFormat;
import java.text.DecimalFormatSymbols;
import java.util.Collections;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** The same TV languages and string keys used by Linux. English keys are the fallback. */
final class TvStrings {
    private static native String languages();
    private static native byte[] catalog(int index);
    private static final String[] LANGUAGES = languages().split("\n");
    private Map<String, String> catalog = Collections.emptyMap();
    private int selected;
    private Locale locale = Locale.ENGLISH;
    private DecimalFormat frameRate;
    private static final Pattern HTTP = Pattern.compile("\\bHTTP ([0-9]{3})\\b");

    static int count() { return LANGUAGES.length / 2; }
    static String code(int index) { return LANGUAGES[2 * index]; }
    static String name(int index) { return LANGUAGES[2 * index + 1]; }
    int selected() { return selected; }
    Locale locale() { return locale; }

    boolean select(String code) {
        int index = 0;
        for (int i = 1; i < count(); i++) {
            if (code(i).equals(code)) { index = i; break; }
        }
        if (selected == index) return false;
        catalog = index == 0 ? Collections.emptyMap() : load(index);
        selected = index;
        locale = Locale.forLanguageTag(code(index));
        frameRate = null;
        return true;
    }

    private static Map<String, String> load(int index) {
        byte[] bytes = catalog(index);
        if (bytes == null) return Collections.emptyMap();
        Map<String, String> labels = new HashMap<>();
        try (JsonReader reader = new JsonReader(new InputStreamReader(
                new ByteArrayInputStream(bytes), StandardCharsets.UTF_8))) {
            reader.beginObject();
            while (reader.hasNext()) {
                String key = reader.nextName();
                if (reader.peek() == JsonToken.STRING) labels.put(key, reader.nextString());
                else reader.skipValue();
            }
            reader.endObject();
        } catch (IOException e) {
            Log.w("LineUpOverlay", "Could not load TV language " + code(index), e);
        }
        return labels;
    }

    String tr(String key) {
        String label = catalog.get(key);
        return label == null ? key : label;
    }

    String fmt(String key, String field, String value) {
        return tr(key).replace("{" + field + "}", value);
    }

    String recommendation(int height, int fps) {
        if (height < 0) return "";
        if (height == 0) return tr("Audio only");
        if (fps <= 0) return fmt("Video up to {tier}", "tier", height + "p");
        return fmt("Video up to {height}p · {fps} fps", "height", Integer.toString(height))
                .replace("{fps}", Integer.toString(fps));
    }

    String frameRate(double fps) {
        if (frameRate == null) frameRate = new DecimalFormat("0.###", DecimalFormatSymbols.getInstance(locale));
        return OverlayVideoDetails.frameRate(fps, frameRate, tr("{fps} fps"));
    }

    // Only interpret player diagnostics, never titles or other media metadata.
    String message(String text) {
        if (selected == 0 || text.isEmpty()) return text;
        String label = catalog.get(text);
        if (label != null) return label;
        if (text.startsWith("Controller: ")) {
            return fmt("Controller: {error}", "error", tr(text.substring("Controller: ".length())));
        }
        if (text.startsWith("Playback failed (") && text.endsWith(")")) {
            return fmt("Playback failed ({code})", "code", text.substring("Playback failed (".length(), text.length() - 1));
        }
        Matcher http = HTTP.matcher(text);
        if (http.find()) {
            String key = text.substring(0, http.start(1)) + "{status}" + text.substring(http.end(1));
            String template = catalog.get(key);
            if (template != null) return template.replace("{status}", http.group(1));
        }
        return text;
    }
}

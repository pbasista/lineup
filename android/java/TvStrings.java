package org.lineup.tv;

import android.util.JsonReader;
import android.util.JsonToken;
import android.util.Log;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;

/** The same TV languages and string keys used by Linux. English keys are the fallback. */
final class TvStrings {
    private static native String languages();
    private static native byte[] catalog(int index);
    private static final String[] LANGUAGES = languages().split("\n");
    private Map<String, String> catalog = Collections.emptyMap();
    private int selected;
    private Locale locale = Locale.ENGLISH;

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
}

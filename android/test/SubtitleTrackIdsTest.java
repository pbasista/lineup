package org.lineup.tv;

/** Host JVM regression tests; compile with ../java/SubtitleTrackIds.java. */
public final class SubtitleTrackIdsTest {
    public static void main(String[] args) {
        String[] tracks = {"sub_manual_de", "sub_manual_fr", "sub_auto_en", "sub_manual_es", "sub_manual_en"};
        check("6:sub_manual_en", true, tracks, "sub_manual_en");
        check("5:sub_manual_en", false, tracks, "sub_manual_en");
        check("4:sub_auto_en", true, tracks, "sub_auto_en");
        check("5:sub_manual_en", true, tracks, "5:sub_manual_en");
        check("6:sub_manual_en", false, tracks, "6:sub_manual_en");
        check("6:other:sub_manual_en", true, tracks, "6:other:sub_manual_en");
        check("6:sub_manual_en", true, new String[0], "6:sub_manual_en");
        check("6:", true, new String[]{"de", "fr", "en", "es", ""}, "6:");

        for (String embedded : new String[]{"webvtt:en", "0:sub_manual_en", "0:6:sub_manual_en",
                "1:sub_manual_en", "06:sub_manual_en", "99999999999999999:sub_manual_en"}) {
            check(embedded, true, tracks, embedded);
        }

        String[] fullCatalog = new String[160];
        for (int i = 0; i < fullCatalog.length; i++) fullCatalog[i] = "sub_auto_" + i;
        fullCatalog[159] = "vendor:manual:en";
        check("161:vendor:manual:en", true, fullCatalog, "vendor:manual:en");
        check("162:vendor:manual:en", true, fullCatalog, "162:vendor:manual:en");
    }

    private static void check(String formatId, boolean splitAudio, String[] catalog, String expected) {
        int index = SubtitleTrackIds.catalogIndex(formatId, splitAudio, catalog.length);
        String actual = index >= 0 && SubtitleTrackIds.hasCatalogId(formatId, catalog[index])
                ? catalog[index] : formatId;
        if (!expected.equals(actual)) throw new AssertionError(formatId + ": expected " + expected + ", got " + actual);
    }
}

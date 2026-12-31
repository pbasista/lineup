package org.lineup.tv;

final class SubtitleTrackIds {
    private SubtitleTrackIds() {}

    static int catalogIndex(String formatId, boolean splitAudio, int catalogSize) {
        if (formatId == null || catalogSize == 0) return -1;
        int separator = formatId.indexOf(':');
        if (separator <= 0 || formatId.charAt(0) == '0') return -1;

        // Media3 1.6.1 prefixes Format.id with the merge child index. PlaybackCache
        // adds sidecar children and their catalog rows together, after the A/V children.
        int first = splitAudio ? 2 : 1;
        long end = (long) first + catalogSize;
        long child = 0;
        for (int i = 0; i < separator; i++) {
            int digit = formatId.charAt(i) - '0';
            if (digit < 0 || digit > 9) return -1;
            child = child * 10 + digit;
            if (child >= end) return -1;
        }
        return child < first ? -1 : (int) (child - first);
    }

    static boolean hasCatalogId(String formatId, String catalogId) {
        int start = formatId.indexOf(':') + 1;
        return start > 0 && !catalogId.isEmpty() && formatId.length() - start == catalogId.length()
                && formatId.startsWith(catalogId, start);
    }
}

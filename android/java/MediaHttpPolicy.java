package org.lineup.tv;

import java.util.List;

/** Decisions shared by Media3's loader and the player's signed-URL renewal path. */
final class MediaHttpPolicy {
    private MediaHttpPolicy() {}

    enum Action { DEFAULT, RENEW, STOP }

    static Action onFailure(int status, Iterable<String> headers) {
        if (status == 401 || status == 429 || status == 451) return Action.STOP;
        for (String name : headers) {
            if ("Retry-After".equalsIgnoreCase(name) || "WWW-Authenticate".equalsIgnoreCase(name)) {
                return Action.STOP;
            }
        }
        return status == 403 || status == 404 || status == 410 ? Action.RENEW : Action.DEFAULT;
    }

    static String initialAudioHeader(String contentLength) {
        if (contentLength == null) return null;
        try {
            long length = Long.parseLong(contentLength);
            return length > 0 ? "bytes=0-" + (length - 1) : null;
        } catch (NumberFormatException ignored) {
            return null;
        }
    }

    static boolean retryUnbounded(int status, long resolvedLength, List<String> contentRange) {
        // 200 ignored the Range and is already the ordinary response. HTTP errors
        // are not retried here. A 206 is usable only if the range and the length
        // reported to the cache both cover the entire resource from byte zero.
        return status == 206 && (resolvedLength <= 0 || contentRange == null || contentRange.size() != 1
                || !("bytes 0-" + (resolvedLength - 1) + "/" + resolvedLength).equalsIgnoreCase(contentRange.get(0)));
    }
}

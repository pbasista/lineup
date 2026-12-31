package org.lineup.tv;

import java.net.URI;
import java.net.URISyntaxException;
import java.util.List;
import java.util.Locale;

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

    /** Check the initial URL, HLS child requests, and every redirect before opening them. */
    static URI youtubeLiveUri(URI base, String target) {
        if (target == null) return null;
        URI uri;
        try {
            if (base != null && target.startsWith("?")) {
                // URI.resolve replaces the last path component for query-only references.
                uri = new URI(base.getScheme() + "://" + base.getRawAuthority() + base.getRawPath() + target);
            } else {
                uri = new URI(target);
                if (base != null) uri = base.resolve(uri);
            }
        } catch (URISyntaxException invalid) {
            return null;
        }
        String host = uri.getHost(), authority = uri.getRawAuthority();
        if (!"https".equalsIgnoreCase(uri.getScheme()) || host == null || uri.getRawFragment() != null
                || !(host.equalsIgnoreCase(authority) || (host + ":443").equalsIgnoreCase(authority))) {
            return null;
        }
        String dns = host.toLowerCase(Locale.ROOT);
        return dns.equals("googlevideo.com") || dns.endsWith(".googlevideo.com") ? uri : null;
    }

    static boolean renewLive(int status, Iterable<String> headers) {
        // Forbidden may be an access restriction, not a stale live signing session.
        return (status == 404 || status == 410) && onFailure(status, headers) == Action.RENEW;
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

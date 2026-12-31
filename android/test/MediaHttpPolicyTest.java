package org.lineup.tv;

import java.net.URI;
import java.util.Arrays;
import java.util.Collections;

/** Host JVM regression tests; compile with ../java/MediaHttpPolicy.java. */
public final class MediaHttpPolicyTest {
    public static void main(String[] args) {
        liveRequestsStayOnGoogleVideo();
        liveRenewalRespectsDenials();
        for (int status : new int[]{401, 429, 451}) {
            require(MediaHttpPolicy.onFailure(status, Collections.emptyList()) == MediaHttpPolicy.Action.STOP,
                    "an explicit denial must not retry or renew");
        }
        for (int status : new int[]{403, 404, 410}) {
            require(MediaHttpPolicy.onFailure(status, Collections.emptyList()) == MediaHttpPolicy.Action.RENEW,
                    "a stale signed stream can be resolved again");
            for (String header : new String[]{"retry-after", "WWW-Authenticate"}) {
                require(MediaHttpPolicy.onFailure(status, Arrays.asList(null, header)) == MediaHttpPolicy.Action.STOP,
                        "an explicit denial overrides a stale URL status");
            }
        }
        require(MediaHttpPolicy.onFailure(503, Collections.emptyList()) == MediaHttpPolicy.Action.DEFAULT,
                "leave transient service errors to the loader");
        require("bytes=0-524287".equals(MediaHttpPolicy.initialAudioHeader("524288")), "range end is inclusive");
        require("bytes=0-0".equals(MediaHttpPolicy.initialAudioHeader("1")), "one-byte resource");
        for (String invalid : new String[]{null, "", "0", "-1", "12.0", "9223372036854775808"}) {
            require(MediaHttpPolicy.initialAudioHeader(invalid) == null, "invalid length must leave the GET unchanged");
        }
        require(!MediaHttpPolicy.retryUnbounded(200, 768, null), "ignored Range must keep the original response");
        require(!MediaHttpPolicy.retryUnbounded(403, -1, null), "must not retry a rejected stream as unbounded");
        require(!MediaHttpPolicy.retryUnbounded(206, 512, Collections.singletonList("bytes 0-511/512")),
                "complete 206 must not issue another GET");
        require(MediaHttpPolicy.retryUnbounded(206, 512, Collections.singletonList("bytes 0-511/768")),
                "never publish a short 206 as the complete cache length");
        require(MediaHttpPolicy.retryUnbounded(206, 512, Collections.singletonList("bytes 1-512/513")),
                "never cache nonzero bytes at position zero");
        require(MediaHttpPolicy.retryUnbounded(206, 1024, Collections.singletonList("bytes 0-511/512")),
                "do not trust a conflicting resolved length");
        require(MediaHttpPolicy.retryUnbounded(206, 512, null), "206 without a range cannot confirm completeness");
        require(MediaHttpPolicy.retryUnbounded(206, 512, Arrays.asList("bytes 0-511/512", "bytes 0-511/768")),
                "ambiguous 206 must not establish cache metadata");
    }

    private static void liveRequestsStayOnGoogleVideo() {
        URI playlist = MediaHttpPolicy.youtubeLiveUri(null,
                "https://manifest.googlevideo.com/api/manifest/hls_playlist/token%2Fvalue");
        require(playlist != null, "signed playlist is admissible without a file extension");
        require(playlist.equals(MediaHttpPolicy.youtubeLiveUri(playlist, playlist.toString())),
                "absolute playlist refresh preserves its signed path");
        require("/api/manifest/hls_playlist/token%2Fvalue".equals(
                MediaHttpPolicy.youtubeLiveUri(playlist, "?sq=100").getRawPath()),
                "query-only redirect keeps the signed playlist path");
        require("sq=100".equals(MediaHttpPolicy.youtubeLiveUri(playlist, "?sq=100").getRawQuery()),
                "query-only redirect updates the request query");
        require(MediaHttpPolicy.youtubeLiveUri(playlist, "https://r1---sn-example.googlevideo.com/videoplayback") != null,
                "HLS segments and redirects may use a different CDN host");
        require(MediaHttpPolicy.youtubeLiveUri(playlist, "../videoplayback") != null,
                "relative HLS child stays on the CDN");
        for (String invalid : new String[]{null, "http://manifest.googlevideo.com/live",
                "https://googlevideo.com.attacker.invalid/live", "https://notgooglevideo.com/live",
                "https://manifest.googlevideo.com@127.0.0.1/live",
                "https://user@manifest.googlevideo.com/live", "//127.0.0.1/live",
                "https://manifest.googlevideo.com:8443/live", "file:///etc/passwd",
                "https://manifest.googlevideo.com/live#fragment", "https://googlevideo.com%2einvalid/live"}) {
            require(MediaHttpPolicy.youtubeLiveUri(playlist, invalid) == null,
                    "an untrusted redirect target must not receive a media request");
        }
    }

    private static void liveRenewalRespectsDenials() {
        for (int stale : new int[]{404, 410}) {
            require(MediaHttpPolicy.renewLive(stale, Collections.emptyList()),
                    "an expired live stream can be resolved again by its public ID");
            require(!MediaHttpPolicy.renewLive(stale, Collections.singleton("Retry-After")),
                    "never re-resolve through throttling");
            require(!MediaHttpPolicy.renewLive(stale, Collections.singleton("WWW-Authenticate")),
                    "never re-resolve through an authentication challenge");
        }
        for (int denied : new int[]{401, 403, 429, 451}) {
            require(!MediaHttpPolicy.renewLive(denied, Collections.emptyList()),
                    "access denials must stop live playback");
        }
    }

    private static void require(boolean condition, String reason) {
        if (!condition) throw new AssertionError(reason);
    }
}

package org.lineup.tv;

import java.util.Arrays;
import java.util.Collections;

/** Host JVM regression tests; compile with ../java/MediaHttpPolicy.java. */
public final class MediaHttpPolicyTest {
    public static void main(String[] args) {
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

    private static void require(boolean condition, String reason) {
        if (!condition) throw new AssertionError(reason);
    }
}

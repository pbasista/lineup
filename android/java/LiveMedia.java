package org.lineup.tv;

import android.net.Uri;
import androidx.media3.common.C;
import androidx.media3.common.MediaItem;
import androidx.media3.common.MimeTypes;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.common.util.Util;
import androidx.media3.datasource.BaseDataSource;
import androidx.media3.datasource.DataSource;
import androidx.media3.datasource.DataSpec;
import androidx.media3.datasource.DefaultHttpDataSource;
import androidx.media3.datasource.HttpDataSource.HttpDataSourceException;
import androidx.media3.datasource.HttpDataSource.InvalidResponseCodeException;
import androidx.media3.datasource.HttpUtil;
import androidx.media3.exoplayer.hls.HlsMediaSource;
import androidx.media3.exoplayer.rtsp.RtspMediaSource;
import androidx.media3.exoplayer.source.MediaSource;
import androidx.media3.exoplayer.source.ProgressiveMediaSource;
import androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy;
import com.google.common.io.ByteStreams;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.Socket;
import java.net.URI;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.zip.GZIPInputStream;
import javax.net.SocketFactory;
import org.json.JSONObject;

/** Playback-only live sources: no disk cache, representation index or prepared HDR file. */
@UnstableApi
final class LiveMedia {
    private static final int CONNECT_MS = 5_000;
    private static final int READ_MS = 12_000;
    private static final int RTSP_PORT = 554;
    private static final DefaultLoadErrorHandlingPolicy CAMERA_ERRORS = new DefaultLoadErrorHandlingPolicy(2);
    private static final DefaultLoadErrorHandlingPolicy YOUTUBE_ERRORS = new DefaultLoadErrorHandlingPolicy(2) {
        @Override public long getRetryDelayMsFor(LoadErrorInfo error) {
            HttpDataSourceException request = PlaybackCache.httpFailure(error.exception);
            return error.exception instanceof UntrustedLiveUri
                    || PlaybackCache.httpAction(request) != MediaHttpPolicy.Action.DEFAULT
                    ? C.TIME_UNSET : super.getRetryDelayMsFor(error);
        }
    };

    private LiveMedia() {}

    static MediaSource source(String slot, JSONObject media, boolean youtube) {
        String address = media.optString("video"), kind = media.optString("live_kind");
        MediaItem.Builder item = new MediaItem.Builder().setMediaId(slot);
        if (youtube) {
            if (!"hls".equals(kind) || MediaHttpPolicy.youtubeLiveUri(null, address) == null) return null;
            Map<String, String> headers = PlaybackCache.requestHeaders(
                    media.optJSONObject("headers"), media.optJSONObject("videoHeaders"));
            return hls(() -> new YoutubeHttpSource(headers), YOUTUBE_ERRORS, item.setUri(Uri.parse(address)));
        }
        Uri uri = Uri.parse(address);
        if ("rtsp".equals(kind)) {
            String userInfo = uri.getEncodedUserInfo();
            // Media3 expects a colon to distinguish a login with an empty password.
            if (userInfo != null && !userInfo.contains(":")) {
                uri = uri.buildUpon().encodedAuthority(userInfo + ":"
                        + uri.getEncodedAuthority().substring(userInfo.length())).build();
            }
            return new RtspMediaSource.Factory()
                    .setSocketFactory(new PinnedRtspSocketFactory(uri))
                    .setForceUseRtpTcp(true)
                    .setUserAgent("LineUp")
                    .createMediaSource(item.setUri(uri).build());
        }
        DefaultHttpDataSource.Factory http = new DefaultHttpDataSource.Factory()
                .setUserAgent("LineUp").setConnectTimeoutMs(CONNECT_MS).setReadTimeoutMs(READ_MS);
        item.setUri(uri);
        if ("hls".equals(kind)) return hls(http, CAMERA_ERRORS, item);
        return new ProgressiveMediaSource.Factory(http)
                .setContinueLoadingCheckIntervalBytes(512 * 1024)
                .setLoadErrorHandlingPolicy(CAMERA_ERRORS).createMediaSource(item.build());
    }

    private static MediaSource hls(DataSource.Factory http, DefaultLoadErrorHandlingPolicy errors,
                                   MediaItem.Builder item) {
        return new HlsMediaSource.Factory(http).setLoadErrorHandlingPolicy(errors)
                .createMediaSource(item.setMimeType(MimeTypes.APPLICATION_M3U8).build());
    }

    private static final class UntrustedLiveUri extends IOException {
        UntrustedLiveUri() { super("Untrusted YouTube live media address"); }
    }

    /** DefaultHttpDataSource can follow same-scheme redirects without checking the destination. */
    private static final class YoutubeHttpSource extends BaseDataSource {
        private static final int MAX_REDIRECTS = 10;
        private static final byte[] EMPTY = new byte[0];

        private final Map<String, String> headers;
        private HttpURLConnection connection;
        private InputStream input;
        private DataSpec opened;
        private Uri address;
        private long remaining;

        YoutubeHttpSource(Map<String, String> headers) {
            super(true);
            this.headers = headers;
        }

        @Override public long open(DataSpec spec) throws IOException {
            transferInitializing(spec);
            URI target = MediaHttpPolicy.youtubeLiveUri(null, spec.uri.toString());
            String range = HttpUtil.buildRangeRequestHeader(spec.position, spec.length);
            boolean allowGzip = range == null && spec.isFlagSet(DataSpec.FLAG_ALLOW_GZIP);
            try {
                for (int hops = 0; target != null && hops <= MAX_REDIRECTS; hops++) {
                    connection = (HttpURLConnection) target.toURL().openConnection();
                    connection.setInstanceFollowRedirects(false);
                    connection.setUseCaches(false);
                    connection.setConnectTimeout(CONNECT_MS);
                    connection.setReadTimeout(READ_MS);
                    for (Map.Entry<String, String> header : headers.entrySet()) {
                        connection.setRequestProperty(header.getKey(), header.getValue());
                    }
                    connection.setRequestProperty("Accept-Encoding", allowGzip ? "gzip" : "identity");
                    if (range != null) connection.setRequestProperty("Range", range);
                    int status = connection.getResponseCode();
                    if ((status == 300 || status == 301 || status == 302 || status == 303
                            || status == 307 || status == 308)
                            && connection.getHeaderField("Retry-After") == null
                            && connection.getHeaderField("WWW-Authenticate") == null) {
                        target = MediaHttpPolicy.youtubeLiveUri(target, connection.getHeaderField("Location"));
                        disconnect();
                        continue;
                    }
                    if (status < 200 || status >= 300) {
                        throw new InvalidResponseCodeException(status, null, null,
                                connection.getHeaderFields(), spec, EMPTY);
                    }
                    address = Uri.parse(target.toString());
                    input = connection.getInputStream();
                    boolean gzip = "gzip".equalsIgnoreCase(connection.getContentEncoding());
                    if (gzip) input = new GZIPInputStream(input);
                    if (status == HttpURLConnection.HTTP_OK && spec.position > 0) {
                        ByteStreams.skipFully(input, spec.position);
                    }
                    remaining = spec.length;
                    if (remaining == C.LENGTH_UNSET && !gzip) {
                        long length = HttpUtil.getContentLength(connection.getHeaderField("Content-Length"),
                                connection.getHeaderField("Content-Range"));
                        if (length >= 0) remaining = status == HttpURLConnection.HTTP_OK
                                ? Math.max(0, length - spec.position) : length;
                    }
                    opened = spec;
                    transferStarted(spec);
                    return remaining;
                }
                throw new UntrustedLiveUri();
            } catch (UntrustedLiveUri | HttpDataSourceException failure) {
                throw failure;
            } catch (IOException failure) {
                throw HttpDataSourceException.createForIOException(failure, spec, HttpDataSourceException.TYPE_OPEN);
            } finally {
                if (opened == null) {
                    Util.closeQuietly(input);
                    input = null;
                    address = null;
                    disconnect();
                }
            }
        }

        @Override public int read(byte[] bytes, int offset, int count) throws IOException {
            if (count == 0) return 0;
            if (remaining == 0) return C.RESULT_END_OF_INPUT;
            try {
                int read = input.read(bytes, offset, remaining == C.LENGTH_UNSET ? count
                        : (int) Math.min(count, remaining));
                if (read < 0 && remaining != C.LENGTH_UNSET) throw new EOFException();
                if (read > 0) {
                    if (remaining != C.LENGTH_UNSET) remaining -= read;
                    bytesTransferred(read);
                }
                return read;
            } catch (IOException failure) {
                throw HttpDataSourceException.createForIOException(failure, opened, HttpDataSourceException.TYPE_READ);
            }
        }

        @Override public Uri getUri() { return address; }

        @Override public Map<String, List<String>> getResponseHeaders() {
            return connection == null ? Collections.emptyMap() : connection.getHeaderFields();
        }

        @Override public void close() throws IOException {
            try {
                if (input != null) input.close();
            } catch (IOException failure) {
                throw HttpDataSourceException.createForIOException(failure, opened, HttpDataSourceException.TYPE_CLOSE);
            } finally {
                input = null;
                address = null;
                disconnect();
                if (opened != null) {
                    opened = null;
                    transferEnded();
                }
            }
        }

        private void disconnect() {
            if (connection != null) {
                connection.disconnect();
                connection = null;
            }
        }
    }

    /** Keep Media3 redirects pinned to the checked RTSP endpoint. */
    private static final class PinnedRtspSocketFactory extends SocketFactory {
        private final String host;
        private final int port;

        PinnedRtspSocketFactory(Uri uri) {
            host = uri.getHost();
            port = uri.getPort() < 0 ? RTSP_PORT : uri.getPort();
        }

        private Socket connect(String requestedHost, int requestedPort, InetSocketAddress local) throws IOException {
            if (requestedPort != port || !host.equalsIgnoreCase(requestedHost)) {
                throw new IOException("RTSP camera changed its network address");
            }
            Socket socket = new Socket(Proxy.NO_PROXY);
            try {
                if (local != null) socket.bind(local);
                socket.connect(new InetSocketAddress(host, port), CONNECT_MS);
                socket.setSoTimeout(READ_MS);
                return socket;
            } catch (IOException failure) {
                try { socket.close(); } catch (IOException ignored) {}
                throw failure;
            }
        }

        @Override public Socket createSocket(String host, int port) throws IOException {
            return connect(host, port, null);
        }

        @Override public Socket createSocket(String host, int port, InetAddress local, int localPort) throws IOException {
            return connect(host, port, new InetSocketAddress(local, localPort));
        }

        @Override public Socket createSocket(InetAddress host, int port) throws IOException {
            return connect(host.getHostAddress(), port, null);
        }

        @Override public Socket createSocket(InetAddress host, int port, InetAddress local, int localPort) throws IOException {
            return connect(host.getHostAddress(), port, new InetSocketAddress(local, localPort));
        }
    }
}

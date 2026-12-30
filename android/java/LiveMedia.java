package org.lineup.tv;

import android.net.Uri;
import androidx.media3.common.MediaItem;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.datasource.DefaultHttpDataSource;
import androidx.media3.exoplayer.hls.HlsMediaSource;
import androidx.media3.exoplayer.rtsp.RtspMediaSource;
import androidx.media3.exoplayer.source.MediaSource;
import androidx.media3.exoplayer.source.ProgressiveMediaSource;
import androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.Socket;
import javax.net.SocketFactory;
import org.json.JSONObject;

/** Playback-only live sources: no disk cache, representation index or prepared HDR file. */
@UnstableApi
final class LiveMedia {
    private static final int CONNECT_MS = 5_000;
    private static final int READ_MS = 12_000;
    private static final int RTSP_PORT = 554;

    private LiveMedia() {}

    static MediaSource source(String slot, JSONObject media) {
        Uri uri = Uri.parse(media.optString("video"));
        MediaItem.Builder item = new MediaItem.Builder().setMediaId(slot);
        if ("rtsp".equals(media.optString("live_kind"))) {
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
        DefaultLoadErrorHandlingPolicy errors = new DefaultLoadErrorHandlingPolicy(2);
        MediaItem stream = item.setUri(uri).build();
        if ("hls".equals(media.optString("live_kind"))) {
            return new HlsMediaSource.Factory(http).setLoadErrorHandlingPolicy(errors).createMediaSource(stream);
        }
        return new ProgressiveMediaSource.Factory(http)
                .setContinueLoadingCheckIntervalBytes(512 * 1024)
                .setLoadErrorHandlingPolicy(errors).createMediaSource(stream);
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

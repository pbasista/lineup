package org.lineup.tv;

import android.graphics.Bitmap;
import android.net.ConnectivityManager;
import android.net.LinkAddress;
import android.net.LinkProperties;
import android.net.Network;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.os.SystemClock;
import android.util.Log;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.File;
import java.net.Inet4Address;
import java.net.InetAddress;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/** The Rust actor owns persistence and sockets. Only effects, never video frames, cross JNI. */
final class Bridge extends ConnectivityManager.NetworkCallback {
    // PlayerService constructs the bridge before any adapter can call native
    // policy code. Loading on the actor would race Engine and Overlay startup.
    static { System.loadLibrary("lineup_tv"); }

    private static final ExecutorService ACTOR = Executors.newSingleThreadExecutor(r -> new Thread(r, "LineUp-control"));
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final ConnectivityManager network;
    private final PlayerService service;
    private volatile boolean closed;
    private volatile boolean ready;
    // Main-thread network observations; the callback already carries the default link state.
    private Network defaultNetwork;
    private String observedAddress;
    private String address;
    private List<String> observedDns = new ArrayList<>();
    private List<String> submittedDns;
    // Actor-owned, handed off with the first controller address.
    private JSONObject device;
    private File[] fixtures;

    Bridge(PlayerService service) {
        this.service = service;
        network = service.getSystemService(ConnectivityManager.class);
    }

    private native void run(String directory, String device, String address);
    private static native boolean send(String data);
    static native void image(byte[] jpeg);

    static JSONObject object(Object... fields) {
        JSONObject out = new JSONObject();
        try {
            for (int i = 0; i < fields.length; i += 2) out.put((String) fields[i], fields[i + 1]);
        } catch (JSONException e) {
            throw new IllegalArgumentException(e);
        }
        return out;
    }

    void start() {
        network.registerDefaultNetworkCallback(this, ui);
        ACTOR.execute(() -> {
            if (closed) return;
            Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND);
            long started = SystemClock.elapsedRealtime();
            Network active = network.getActiveNetwork();
            String initial = localAddress(active == null ? null : network.getLinkProperties(active));
            long probing = SystemClock.elapsedRealtime();
            device = Capabilities.read(service);
            long probed = SystemClock.elapsedRealtime();
            fixtures = service.scanFixtures();
            Log.i("LineUpPlayback", "controller-setup elapsedMs=" + (SystemClock.elapsedRealtime() - started)
                    + " capabilitiesMs=" + (probed - probing));
            ui.post(() -> address = initial);
            try {
                if (!closed) run(service.getFilesDir().getAbsolutePath(), device.toString(), initial);
            } catch (IllegalStateException error) {
                Log.e("LineUp", "Controller stopped", error);
                ui.post(() -> {
                    if (!closed) service.message("Controller: " + error.getMessage());
                });
            } finally {
                ready = false;
            }
        });
    }

    private static String localAddress(LinkProperties properties) {
        if (properties != null) {
            for (LinkAddress link : properties.getLinkAddresses()) {
                InetAddress ip = link.getAddress();
                if (ip instanceof Inet4Address && ip.isSiteLocalAddress()) return ip.getHostAddress();
            }
        }
        return "127.0.0.1";
    }

    private void updateAddress() {
        if (address != null && observedAddress != null
                && (!observedAddress.equals(address) || !observedDns.equals(submittedDns))
                && submit(object("op", "bind", "ip", observedAddress, "dns", new JSONArray(observedDns)))) {
            address = observedAddress;
            submittedDns = observedDns;
        }
    }

    @Override public void onAvailable(Network n) {
        defaultNetwork = n;
        observedAddress = null;
    }

    @Override public void onLinkPropertiesChanged(Network n, LinkProperties p) {
        if (!n.equals(defaultNetwork)) return;
        observedAddress = localAddress(p);
        observedDns = new ArrayList<>();
        // Respect Android's Private DNS setting. Older builds may return an
        // empty answer from the first resolver even when another knows the LAN.
        if (android.os.Build.VERSION.SDK_INT < 28 || !p.isPrivateDnsActive()) {
            for (InetAddress server : p.getDnsServers()) {
                if (server instanceof Inet4Address && server.isSiteLocalAddress()) {
                    observedDns.add(server.getHostAddress());
                }
            }
        }
        updateAddress();
    }

    @Override public void onLost(Network n) {
        if (!n.equals(defaultNetwork)) return;
        defaultNetwork = null;
        observedAddress = localAddress(null);
        observedDns = new ArrayList<>();
        updateAddress();
    }

    boolean submit(JSONObject value) {
        if (closed || !ready) return false;
        boolean accepted = send(value.toString());
        if (!accepted && !"tick".equals(value.optString("op"))) {
            service.message("Controller busy. Try again.");
        }
        return accepted;
    }

    // Called on the actor thread. Decode large playlist metadata and the QR off the UI thread.
    private void deliver(String text) throws JSONException {
        if (closed) {
            send("{\"op\":\"quit\"}");
            return;
        }
        JSONObject effect = new JSONObject(text);
        if (effect.has("url")) {
            String url = effect.getString("url");
            String bits = effect.getString("qr");
            int size = effect.getInt("size");
            int[] pixels = new int[size * size];
            for (int i = 0; i < pixels.length; i++) pixels[i] = bits.charAt(i) == '1' ? 0xff000000 : 0xffffffff;
            Bitmap qr = Bitmap.createBitmap(pixels, size, size, Bitmap.Config.ARGB_8888);
            File[] pendingFixtures = fixtures;
            fixtures = null;
            ready = true;
            ui.post(() -> {
                if (!closed) {
                    service.address(url, qr, device, pendingFixtures);
                    updateAddress();
                }
            });
        } else {
            ui.post(() -> { if (!closed) service.effect(effect); });
        }
    }

    void close() {
        closed = true;
        network.unregisterNetworkCallback(this);
        if (ready) send("{\"op\":\"quit\"}");
    }
}

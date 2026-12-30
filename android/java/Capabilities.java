package org.lineup.tv;

import android.content.Context;
import android.hardware.display.DisplayManager;
import android.media.AudioDeviceInfo;
import android.media.AudioManager;
import android.os.Build;
import android.provider.Settings;
import android.view.Display;
import org.json.JSONArray;
import org.json.JSONObject;

/** User-facing summary of the same capabilities used to select YouTube formats. */
final class Capabilities {
    private Capabilities() {}

    static JSONObject read(Context context) {
        Display display = context.getSystemService(DisplayManager.class).getDisplay(Display.DEFAULT_DISPLAY);
        Display.Mode mode = display == null ? null : display.getMode();
        String resolution = mode == null ? null : mode.getPhysicalWidth() + "×" + mode.getPhysicalHeight();
        float refresh = display == null ? 0 : display.getRefreshRate();
        JSONObject caps = ResolverCaps.read(context);
        JSONArray hdr = new JSONArray();
        if (caps.optBoolean("hdr10")) hdr.put("HDR10");
        if (caps.optBoolean("hlg")) hdr.put("HLG");
        if (caps.optBoolean("dolby")) hdr.put("Dolby Vision");
        if (caps.optBoolean("hdr10plus")) hdr.put("HDR10+");
        JSONArray codecs = new JSONArray();
        JSONArray tunnel = caps.optJSONArray("tunneled");
        int height = 0, fps = 0;
        for (String id : new String[]{"avc", "vp9", "hevc", "av1"}) {
            JSONArray rates = caps.optJSONArray(id);
            if (rates == null) continue;
            String label = id.equals("avc") ? "H.264" : id.toUpperCase(java.util.Locale.ROOT);
            if (caps.has(id + "-10")) label += " · 10-bit";
            for (int i = 0; tunnel != null && i < tunnel.length(); i++) {
                if (id.equals(tunnel.optString(i))) label += " · tunnel";
            }
            for (int i = ResolverCaps.HEIGHTS.length - 1; i >= 0; i--) {
                int rate = rates.optInt(i);
                if (rate == 0) continue;
                int h = ResolverCaps.HEIGHTS[i];
                codecs.put(label + " · " + h + "p" + rate);
                if (h > height || (h == height && rate > fps)) {
                    height = h;
                    fps = rate;
                }
                break;
            }
        }
        JSONArray audio = new JSONArray();
        for (AudioDeviceInfo output : context.getSystemService(AudioManager.class)
                .getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
            audio.put(output.getProductName().toString());
        }
        return Bridge.object("model", Build.MANUFACTURER + " " + Build.MODEL, "android", Build.VERSION.RELEASE,
                "name", Settings.Global.getString(context.getContentResolver(), Settings.Global.DEVICE_NAME),
                "resolution", resolution, "refresh", Float.isFinite(refresh) && refresh > 0 ? refresh : null,
                "display", display != null, "mode", resolution, "audio", audio,
                "reduced_motion", !android.animation.ValueAnimator.areAnimatorsEnabled(),
                "hdr", hdr, "codecs", codecs, "tunneled", tunnel,
                "recommended", height == 0 ? "audio" : "video", "max_height", height, "fps", fps,
                "recommendation", height == 0 ? "Audio only" : "Video up to " + height + "p" + fps);
    }
}

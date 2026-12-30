package org.lineup.tv;

import android.os.Build;
import android.view.Display;
import android.view.Window;
import android.view.WindowManager;

/** A preference for this window's UI mode, not a setting for the video plane. */
final class DisplayMode {
    private DisplayMode() {}

    static void prefer60Hz(Window window) {
        Display display = window.getWindowManager().getDefaultDisplay();
        Display.Mode current = display.getMode();
        WindowManager.LayoutParams params = window.getAttributes();
        Display.Mode preferred = current.getRefreshRate() < 59.9f ? preferredMode(display, current) : null;
        // Don't keep an obsolete request if the display was reconfigured while the app was away.
        int id = preferred != null ? preferred.getModeId()
                : params.preferredDisplayModeId == current.getModeId() ? current.getModeId() : 0;
        if (params.preferredDisplayModeId != id) {
            params.preferredDisplayModeId = id;
            window.setAttributes(params);
        }
    }

    private static Display.Mode preferredMode(Display display, Display.Mode current) {
        // Older Android exposes HDR types for the whole display, not for individual modes.
        // Don't request a mode on an HDR display unless we can verify its HDR support.
        if (Build.VERSION.SDK_INT < 34) {
            Display.HdrCapabilities caps = display.getHdrCapabilities();
            if (caps != null && caps.getSupportedHdrTypes().length != 0) return null;
        }
        int[] currentHdr = Build.VERSION.SDK_INT >= 34 ? current.getSupportedHdrTypes() : null;
        Display.Mode preferred = null;
        for (Display.Mode candidate : display.getSupportedModes()) {
            float hz = candidate.getRefreshRate();
            if (!(hz >= 59.9f && hz <= 60.01f)
                    || candidate.getPhysicalWidth() != current.getPhysicalWidth()
                    || candidate.getPhysicalHeight() != current.getPhysicalHeight()) continue;
            if (preferred != null && hz <= preferred.getRefreshRate()) continue;
            if (Build.VERSION.SDK_INT >= 34 && !preservesHdr(currentHdr, candidate.getSupportedHdrTypes())) continue;
            preferred = candidate;
        }
        return preferred;
    }

    private static boolean preservesHdr(int[] current, int[] candidate) {
        for (int type : current) {
            boolean found = false;
            for (int supported : candidate) {
                if (supported == type) {
                    found = true;
                    break;
                }
            }
            if (!found) return false;
        }
        return true;
    }
}

package org.lineup.probe;

import android.app.Activity;
import android.app.ActivityManager;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.os.Bundle;
import android.util.Log;
import android.view.Display;
import android.view.WindowManager;
import android.widget.FrameLayout;

import androidx.media3.common.util.Util;

import java.util.Arrays;

/** ADB-only diagnostic activity. No launcher entry, persisted settings or background service. */
public final class ProbeActivity extends Activity {
    private PlaybackProbe playback;
    private PhotoProbe photos;

    public void log(String message) {
        Log.i("LineUpProbe", message);
    }

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        FrameLayout root = new FrameLayout(this);
        setContentView(root);
        if (getIntent().getBooleanExtra("photos", false)) {
            photos = new PhotoProbe(this, root);
            photos.start();
        } else if (getIntent().hasExtra("files")) {
            playback = new PlaybackProbe(this, root);
            playback.start();
        } else {
            inventory();
            finish();
        }
    }

    @Override protected void onStop() {
        if (playback != null) playback.release();
        if (photos != null) photos.release();
        super.onStop();
        finish();
    }

    private void inventory() {
        Display display = getWindowManager().getDefaultDisplay();
        Display.HdrCapabilities hdr = display.getHdrCapabilities();
        ActivityManager manager = getSystemService(ActivityManager.class);
        log("modes=" + Arrays.toString(display.getSupportedModes())
                + " mediaPixels=" + Util.getCurrentDisplayModeSize(this)
                + " wideColor=" + display.isWideColorGamut()
                + " hdrTypes=" + Arrays.toString(hdr.getSupportedHdrTypes())
                + " hdrPeak=" + hdr.getDesiredMaxLuminance()
                + " lowRam=" + manager.isLowRamDevice() + " heapMiB=" + manager.getMemoryClass());
        for (MediaCodecInfo codec : new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()) {
            if (codec.isEncoder()) continue;
            for (String type : codec.getSupportedTypes()) {
                if (!type.startsWith("video/") && !type.equals("audio/mp4a-latm")
                        && !type.equals("audio/opus")) continue;
                MediaCodecInfo.CodecCapabilities caps = codec.getCapabilitiesForType(type);
                StringBuilder details = new StringBuilder(codec.getName()).append(' ').append(type)
                        .append(" tunnel=").append(caps.isFeatureSupported("tunneled-playback"));
                MediaCodecInfo.VideoCapabilities video = caps.getVideoCapabilities();
                if (video != null) {
                    for (int height : new int[]{720, 1080, 2160}) {
                        int width = height * 16 / 9;
                        if (video.isSizeSupported(width, height)) {
                            details.append(' ').append(height).append("p<=")
                                    .append(video.getSupportedFrameRatesFor(width, height).getUpper());
                        }
                    }
                    details.append(" profile:level");
                    for (MediaCodecInfo.CodecProfileLevel profile : caps.profileLevels) {
                        details.append(' ').append(profile.profile).append(':').append(profile.level);
                    }
                }
                log(details.toString());
            }
        }
        log("INVENTORY_DONE");
    }
}

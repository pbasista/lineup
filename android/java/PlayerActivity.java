package org.lineup.tv;

import android.app.Activity;
import android.app.KeyguardManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.hardware.display.DisplayManager;
import android.os.Build;
import android.os.Bundle;
import android.os.IBinder;
import android.os.PowerManager;
import android.util.Log;
import android.view.Display;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.widget.FrameLayout;
import android.window.OnBackInvokedDispatcher;

public final class PlayerActivity extends Activity implements ServiceConnection {
    private FrameLayout content;
    private PlayerService service;
    private Overlay overlay;
    private boolean resumed, backDown, userLeaving;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        content = new FrameLayout(this);
        content.setBackgroundColor(0xff101015);
        setContentView(content);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) Api33.registerBack(this);
    }

    @Override protected void onStart() {
        super.onStart();
        DisplayMode.prefer60Hz(getWindow());
        Intent intent = new Intent(this, PlayerService.class);
        startForegroundService(intent);
        bindService(intent, this, BIND_AUTO_CREATE);
    }

    boolean playbackVisible() { return resumed; }
    boolean leavingPlayback() { return userLeaving || isFinishing(); }

    @Override protected void onResume() {
        super.onResume();
        resumed = true;
        userLeaving = false;
        if (overlay != null) overlay.setResumed(true);
        if (service != null) service.foreground(this);
    }

    @Override protected void onUserLeaveHint() {
        super.onUserLeaveHint();
        userLeaving = true;
    }

    @Override protected void onPause() {
        resumed = false;
        backDown = false;
        if (overlay != null) overlay.setResumed(false);
        if (service != null) service.foreground(this);
        super.onPause();
    }

    static boolean isTelevision(Context context) {
        return context.getPackageManager().hasSystemFeature(PackageManager.FEATURE_LEANBACK)
                || (context.getResources().getConfiguration().uiMode & Configuration.UI_MODE_TYPE_MASK)
                    == Configuration.UI_MODE_TYPE_TELEVISION;
    }

    static boolean canActivateFromBackground(Context context, PlayerActivity activity) {
        return Build.VERSION.SDK_INT <= Build.VERSION_CODES.P && (activity == null || !activity.resumed)
                && isTelevision(context);
    }

    static void onExplicitVideoPlayback(Context context, PlayerActivity activity, boolean activate) {
        // The OEM saver can take focus without pausing the Activity. Do not steal focus in that case.
        if (activity != null && activity.resumed) {
            activity.hintPlaybackActivity();
            return;
        }
        if (!activate || !context.getSystemService(PowerManager.class).isInteractive()) return;
        Display display = context.getSystemService(DisplayManager.class).getDisplay(Display.DEFAULT_DISPLAY);
        if (display == null || display.getState() != Display.STATE_ON) return;
        KeyguardManager keyguard = context.getSystemService(KeyguardManager.class);
        if (keyguard.isKeyguardLocked() || keyguard.isDeviceLocked()) return;
        try {
            context.startActivity(new Intent(context, PlayerActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            Log.d("LineUpPlayback", "Requested foreground for explicit video playback");
        } catch (SecurityException denied) {
            Log.w("LineUpPlayback", "Playback foreground request denied", denied);
        }
    }

    @SuppressWarnings("deprecation") // ON_AFTER_RELEASE only works with a screen wake lock.
    private void hintPlaybackActivity() {
        if (content.getWindowVisibility() != View.VISIBLE) return;
        Display display = content.getDisplay();
        PowerManager power = getSystemService(PowerManager.class);
        if (display == null || display.getState() != Display.STATE_ON || !power.isInteractive()) return;
        try {
            // Release immediately to nudge the idle timer, never request a standby wake.
            PowerManager.WakeLock hint = power.newWakeLock(
                    PowerManager.SCREEN_DIM_WAKE_LOCK | PowerManager.ON_AFTER_RELEASE, "LineUp:playback");
            hint.acquire(1_000);
            hint.release();
            Log.d("LineUpPlayback", "Sent playback user-activity hint");
        } catch (SecurityException denied) {
            Log.w("LineUpPlayback", "Playback user-activity hint denied", denied);
        }
    }

    @Override public void onWindowFocusChanged(boolean focused) {
        super.onWindowFocusChanged(focused);
        if (focused) content.setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY |
                View.SYSTEM_UI_FLAG_FULLSCREEN | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION |
                View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION |
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE);
        else backDown = false;
        if (focused && service != null) service.videoOutputChanged();
    }

    @Override public void onServiceConnected(ComponentName name, IBinder binder) {
        service = ((PlayerService.Local) binder).get();
        FrameLayout root = service.root;
        if (root.getParent() != null) ((ViewGroup) root.getParent()).removeView(root);
        content.addView(root);
        overlay = new Overlay(this, root, service::event);
        service.attach(overlay, this);
        overlay.setResumed(resumed);
    }

    @Override public boolean dispatchKeyEvent(KeyEvent key) {
        switch (key.getKeyCode()) {
            case KeyEvent.KEYCODE_BACK:
                // Own the entire legacy key sequence, including repeats and orphaned ups.
                // A press that began before binding or before losing focus must not escape.
                if (key.getAction() == KeyEvent.ACTION_DOWN && key.getRepeatCount() == 0) {
                    backDown = resumed && hasWindowFocus() && overlay != null;
                } else if (key.getAction() == KeyEvent.ACTION_UP) {
                    boolean commit = backDown && !key.isCanceled();
                    backDown = false;
                    if (commit) handleBack();
                }
                return true;
            case KeyEvent.KEYCODE_HOME:
                return super.dispatchKeyEvent(key);
            default:
                return (overlay != null && overlay.key(key)) || super.dispatchKeyEvent(key);
        }
    }

    @SuppressWarnings("deprecation") // Legacy non-key Back and platform navigation at the idle root.
    @Override public void onBackPressed() {
        handleBack();
    }

    @SuppressWarnings("deprecation")
    private void handleBack() {
        if (resumed && hasWindowFocus() && overlay != null && !overlay.back()) super.onBackPressed();
    }

    private static final class Api33 {
        static void registerBack(PlayerActivity activity) {
            activity.getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    OnBackInvokedDispatcher.PRIORITY_DEFAULT, activity::handleBack);
        }
    }

    private void detach() {
        if (service != null) {
            backDown = false;
            service.detach(overlay);
            overlay.release();
            content.removeView(service.root);
            service = null;
            overlay = null;
        }
    }

    @Override public void onServiceDisconnected(ComponentName name) { detach(); }
    @Override protected void onStop() {
        detach();
        unbindService(this);
        super.onStop();
    }
}

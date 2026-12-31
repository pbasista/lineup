package org.lineup.tv;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.BitmapDrawable;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.TransitionDrawable;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.Process;
import android.view.Gravity;
import android.view.View;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.TextView;
import org.json.JSONObject;

/** A software JPEG fallback layer, separate from the decoder and slideshow. */
final class LiveStill {
    private static final int FADE_MS = 240;

    private final FrameLayout root;
    private final FrameLayout layer;
    private final ImageView picture;
    private final TextView badge;
    private final TvStrings strings;
    private final Runnable badgeChanged;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final Runnable finishFade = this::finishFade;
    private HandlerThread thread;
    private Handler decoder;
    private BitmapDrawable current;
    private long generation;
    private boolean reducedMotion;
    private String language = "en";

    LiveStill(FrameLayout root, Runnable badgeChanged) {
        this.root = root;
        this.badgeChanged = badgeChanged;
        Context context = root.getContext();
        strings = new TvStrings();
        layer = new FrameLayout(context);
        layer.setBackgroundColor(Color.BLACK);
        layer.setVisibility(View.GONE);
        picture = new ImageView(context);
        picture.setScaleType(ImageView.ScaleType.FIT_CENTER);
        picture.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        layer.addView(picture, new FrameLayout.LayoutParams(-1, -1));

        badge = new TextView(context);
        badge.setTextSize(15);
        badge.setTextColor(0xffffd681);
        badge.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL));
        badge.setIncludeFontPadding(false);
        badge.setGravity(Gravity.CENTER);
        badge.setPadding(px(12), px(7), px(12), px(7));
        GradientDrawable pill = new GradientDrawable();
        pill.setColor(0xe82c210f);
        pill.setCornerRadius(px(18));
        pill.setStroke(px(1), 0xffc19654);
        badge.setBackground(pill);
        FrameLayout.LayoutParams corner = new FrameLayout.LayoutParams(-2, -2, Gravity.TOP | Gravity.END);
        corner.topMargin = px(24);
        corner.setMarginEnd(px(28));
        layer.addView(badge, corner);
        badge.addOnLayoutChangeListener((v, l, t, r, b, oldL, oldT, oldR, oldB) -> {
            if (active() && (l != oldL || t != oldT || r != oldR || b != oldB)) badgeChanged.run();
        });
        root.addView(layer, new FrameLayout.LayoutParams(-1, -1));
    }

    void settings(JSONObject settings) {
        if (settings == null) return;
        language = settings.optString("tv_language", "en");
        reducedMotion = settings.optBoolean("reduced_motion");
        if (active()) {
            updateBadge();
            if (reducedMotion) finishFade();
        }
    }

    boolean active() { return current != null; }

    float badgeLeft(float top, float bottom) {
        float y = layer.getY() + badge.getY();
        return active() && y < bottom && top < y + badge.getHeight()
                ? layer.getX() + badge.getX() : Float.POSITIVE_INFINITY;
    }

    float badgeBottom() { return active() ? layer.getY() + badge.getY() + badge.getHeight() : 0; }

    void show(JSONObject still) {
        String path = still.optString("path");
        if (path.isEmpty()) return;
        if (decoder == null) {
            thread = new HandlerThread("LineUp camera still", Process.THREAD_PRIORITY_BACKGROUND);
            thread.start();
            decoder = new Handler(thread.getLooper());
        }
        long request = ++generation;
        decoder.removeCallbacksAndMessages(null);
        decoder.post(() -> {
            BitmapFactory.Options options = new BitmapFactory.Options();
            options.inPreferredConfig = Bitmap.Config.ARGB_8888;
            Bitmap image = BitmapFactory.decodeFile(path, options);
            if (image != null) ui.post(() -> display(request, image));
        });
    }

    private void display(long request, Bitmap image) {
        if (request != generation) {
            image.recycle();
            return;
        }
        BitmapDrawable before = current;
        current = new BitmapDrawable(layer.getResources(), image);
        current.setFilterBitmap(true);
        ui.removeCallbacks(finishFade);
        if (before == null || reducedMotion) picture.setImageDrawable(current);
        else {
            TransitionDrawable fade = new TransitionDrawable(new Drawable[]{before, current});
            fade.setCrossFadeEnabled(true);
            picture.setImageDrawable(fade);
            fade.startTransition(FADE_MS);
            ui.postDelayed(finishFade, FADE_MS);
        }
        updateBadge();
        layer.setVisibility(View.VISIBLE);
        if (before == null) badgeChanged.run();
    }

    private void finishFade() {
        ui.removeCallbacks(finishFade);
        picture.setImageDrawable(current);
    }

    private void updateBadge() {
        if (strings.select(language) || badge.length() == 0) badge.setText(strings.tr("NOT LIVE"));
    }

    void clear() {
        ++generation;
        if (decoder != null) decoder.removeCallbacksAndMessages(null);
        boolean wasActive = active();
        current = null;
        finishFade();
        layer.setVisibility(View.GONE);
        if (wasActive) badgeChanged.run();
    }

    void release() {
        clear();
        if (thread != null) thread.quitSafely();
        root.removeView(layer);
    }

    private int px(float dp) {
        return Math.round(dp * layer.getResources().getDisplayMetrics().density);
    }
}

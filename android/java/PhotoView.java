package org.lineup.tv;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.RectF;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.Process;
import android.view.Choreographer;
import android.view.View;

import java.io.File;
import java.io.IOException;

/** A single HWUI display list; picture geometry changes, the decoded textures do not. */
final class PhotoView extends View {
    interface Listener { void photoDrawn(long token, boolean usable); }

    private static final long MANUAL_NS = 20_000_000_000L;
    private static final long FADE_HALF_NS = 150_000_000L;
    private static final String[] NO_PATHS = new String[0];
    private final Paint smooth = new Paint(Paint.FILTER_BITMAP_FLAG);
    private final RectF dest = new RectF();
    private final File directory;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final Choreographer choreographer = Choreographer.getInstance();
    private final Choreographer.FrameCallback animator = this::animate;
    private final Listener listener;

    private HandlerThread thread;
    private Handler worker;
    private PhotoDecode.Job decoding;
    private PhotoDecode.Spec failed, failedAhead;
    private PhotoDecode.Frame shown, outgoing, ahead, reported;
    private long token, shownToken, intervalNs, shownInterval, elapsed, lastFrame;
    private long fadeElapsed, outgoingElapsed, outgoingToken, outgoingInterval;
    private String[] paths = NO_PATHS, nextPaths = NO_PATHS;
    private String layout = "pan", scale = "";
    private boolean foreground, attached, active, loading, paused, reduced, fade, light;
    private boolean clipVisible, released, framePosted, hardware;
    private int maxWidth, maxHeight;

    PhotoView(Context context, Listener listener) {
        super(context);
        this.listener = listener;
        File data = context.getDataDir();
        try {
            data = data.getCanonicalFile();
        } catch (IOException unavailable) {
            // Use the app's own directory even if the mount cannot be canonicalized yet.
        }
        directory = data;
        setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_NO);
        setVisibility(INVISIBLE);
    }

    void slide(long token, String[] paths, String[] next, String layout, String scale, int interval,
               boolean loading, boolean paused, boolean reduced, boolean fade, boolean light) {
        boolean newSlide = !active || token != this.token;
        boolean staged = this.loading && !loading;
        this.token = token;
        this.paths = paths;
        nextPaths = next;
        this.layout = layout;
        this.scale = scale;
        intervalNs = interval * 1_000_000_000L;
        this.loading = loading;
        this.paused = paused;
        this.reduced = reduced;
        this.fade = fade;
        this.light = light;
        active = true;
        if (newSlide || staged) failed = null;
        if (shownToken == token) shownInterval = intervalNs;
        if (newSlide || paused || reduced) outgoing = null;
        if (!loading && paths.length == 0) {
            // A clip without a poster must not leave the preceding slide on screen.
            shown = reported = null;
        }
        setVisibility(VISIBLE);
        pump();
        armAnimation();
        invalidate();
    }

    void setForeground(boolean foreground) {
        this.foreground = foreground;
        availabilityChanged();
    }

    void clipVisible(boolean visible) {
        if (clipVisible == visible) return;
        clipVisible = visible;
        if (visible && outgoing != null) {
            outgoing = null;
            pump();
        }
        armAnimation();
        invalidate();
    }

    void stop() {
        active = false;
        clipVisible = false;
        paths = nextPaths = NO_PATHS;
        elapsed = 0;
        setVisibility(INVISIBLE);
        discardWorkingSet();
    }

    void release() {
        released = true;
        stop();
        if (thread != null) thread.quitSafely();
    }

    private boolean available() { return !released && active && foreground && attached; }

    private void availabilityChanged() {
        if (available()) {
            pump();
            armAnimation();
            invalidate();
        } else discardWorkingSet();
    }

    private void discardWorkingSet() {
        if (decoding != null) decoding.cancelled = true;
        if (ahead != null) ahead.discard();
        ahead = shown = outgoing = reported = null;
        failed = failedAhead = null;
        armAnimation();
    }

    @Override protected void onAttachedToWindow() {
        super.onAttachedToWindow();
        attached = true;
        availabilityChanged();
    }

    @Override protected void onDetachedFromWindow() {
        attached = false;
        availabilityChanged();
        super.onDetachedFromWindow();
    }

    @Override protected void onSizeChanged(int width, int height, int oldWidth, int oldHeight) {
        super.onSizeChanged(width, height, oldWidth, oldHeight);
        pump();
    }

    private PhotoDecode.Spec spec(String[] paths) {
        return paths.length == 0 ? null : new PhotoDecode.Spec(paths, layout, scale, getWidth(), getHeight(),
                maxWidth, maxHeight, hardware);
    }

    private void pump() {
        if (!available() || maxWidth <= 0 || maxHeight <= 0 || getWidth() <= 0 || getHeight() <= 0) return;
        PhotoDecode.Spec current = spec(paths), next = spec(nextPaths);
        boolean needCurrent = current != null && (shown == null || shownToken != token || !shown.spec.matches(current))
                && !current.matches(failed);
        if (needCurrent && shown != null && shown.spec.matches(current)) {
            show(shown);
            needCurrent = false;
        }
        if (needCurrent && ahead != null && ahead.spec.matches(current)) {
            PhotoDecode.Frame promoted = ahead;
            ahead = null;
            show(promoted);
            needCurrent = false;
        }
        if (ahead != null && (needCurrent || (!loading && !ahead.spec.matches(next)))) {
            // Reserve room for the incoming decode rather than holding an unused third frame.
            ahead.discard();
            ahead = null;
        }
        boolean needNext = !loading && outgoing == null && next != null && !next.matches(current)
                && !next.matches(failedAhead) && ahead == null;
        PhotoDecode.Spec desired = needCurrent ? current : needNext ? next : null;
        if (decoding != null) {
            // A prefetch in flight may be exactly what the newly selected slide needs.
            if (!(loading && current == null) && !decoding.spec.matches(desired)) decoding.cancelled = true;
            return;
        }
        if (desired == null) return;
        if (thread == null) {
            thread = new HandlerThread("LineUp photo decode", Process.THREAD_PRIORITY_BACKGROUND);
            thread.start();
            worker = new Handler(thread.getLooper());
        }
        PhotoDecode.Job job = new PhotoDecode.Job(desired);
        decoding = job;
        worker.post(() -> {
            PhotoDecode.Frame result = job.cancelled ? null : PhotoDecode.decode(directory, job);
            ui.post(() -> decoded(job, result));
        });
    }

    private void decoded(PhotoDecode.Job job, PhotoDecode.Frame result) {
        decoding = null;
        if (job.cancelled || !available()) {
            if (result != null) result.discard();
        } else if (job.spec.matches(spec(paths))) {
            if (result == null) {
                failed = job.spec;
                listener.photoDrawn(token, false);
            } else show(result);
        } else if (loading || job.spec.matches(spec(nextPaths))) {
            if (result == null) failedAhead = job.spec;
            else {
                if (ahead != null) ahead.discard();
                ahead = result;
            }
        } else if (result != null) result.discard();
        pump();
    }

    private void show(PhotoDecode.Frame frame) {
        if (shownToken != token) {
            if (fade && !paused && !reduced && !clipVisible && shown != null && shown != frame
                    && shown.spec.layout.equals(frame.spec.layout)) {
                outgoing = shown;
                outgoingElapsed = elapsed;
                outgoingToken = shownToken;
                outgoingInterval = shownInterval;
                fadeElapsed = 0;
            }
            elapsed = 0;
            lastFrame = 0;
        }
        shownToken = token;
        shownInterval = intervalNs;
        shown = frame;
        reported = null;
        armAnimation();
        invalidate();
    }

    private boolean panning() {
        return shown != null && shownToken == token && !loading && shown.spec.pan()
                && (intervalNs == 0 || elapsed < intervalNs);
    }

    private void armAnimation() {
        if (available() && !clipVisible && !paused && !reduced && (outgoing != null || panning())) {
            if (!framePosted) {
                framePosted = true;
                choreographer.postFrameCallback(animator);
            }
        } else {
            if (framePosted) choreographer.removeFrameCallback(animator);
            framePosted = false;
            lastFrame = 0;
        }
    }

    private void animate(long now) {
        framePosted = false;
        if (lastFrame != 0) {
            long step = Math.max(0, now - lastFrame);
            if (panning()) elapsed += step;
            if (outgoing != null) {
                fadeElapsed += step;
                if (fadeElapsed >= 2 * FADE_HALF_NS) {
                    outgoing = null;
                    pump();
                }
            }
        }
        lastFrame = now;
        invalidate();
        armAnimation();
    }

    @Override protected void onDraw(Canvas canvas) {
        int x = canvas.getMaximumBitmapWidth(), y = canvas.getMaximumBitmapHeight();
        boolean hw = canvas.isHardwareAccelerated();
        if (x != maxWidth || y != maxHeight || hw != hardware) {
            maxWidth = x;
            maxHeight = y;
            hardware = hw;
            // Don't schedule decoder work from inside the rendering pass.
            ui.post(this::pump);
        }
        if (clipVisible) return;
        PhotoDecode.Frame frame = render(canvas, false);
        if (frame != null && frame == shown && frame != reported && shownToken == token && !loading && available()) {
            reported = frame;
            long serial = token;
            ui.post(() -> {
                if (available() && token == serial && shown == frame && !clipVisible)
                    listener.photoDrawn(serial, true);
            });
        }
    }

    boolean hasPreview() {
        PhotoDecode.Frame frame = outgoing != null && fadeElapsed < FADE_HALF_NS ? outgoing : shown;
        return frame != null && frame.images[0].preview != null;
    }

    void drawPreview(Canvas canvas) { render(canvas, true); }

    private PhotoDecode.Frame render(Canvas canvas, boolean preview) {
        boolean useOutgoing = outgoing != null && fadeElapsed < FADE_HALF_NS;
        PhotoDecode.Frame frame = useOutgoing ? outgoing : shown;
        String style = frame == null ? layout : frame.spec.layout;
        // A covering pan paints every pixel; avoid an additional full-screen fill at every vsync.
        if (frame == null || !frame.spec.pan()) {
            canvas.drawColor(light && !"pan".equals(style) && !"fill".equals(style) ? 0xffece6db : Color.BLACK);
        }
        if (frame == null) return null;
        float w = getWidth(), h = getHeight();
        float gap = Math.min(w, h) / 38;
        boolean fill = frame.spec.fill();
        PhotoDecode.Image first = frame.images[0];
        if (frame.backdrop != null && (frame.images.length > 1 || Math.abs(w / h - first.width / (float) first.height) > .15f)) {
            image(canvas, first, frame.backdrop, 0, 0, w, h, true, 1, .5f);
            canvas.drawColor(light ? 0x99ece6db : 0x990e1015);
        }
        switch (style) {
            case "pan": {
                if (!frame.spec.pan()) {
                    draw(canvas, first, preview, 0, 0, w, h, fill, 1, .5f);
                    break;
                }
                long time = useOutgoing ? outgoingElapsed : elapsed;
                long interval = useOutgoing ? outgoingInterval : shownInterval;
                float linear = (float) (interval == 0 ? 1 - Math.abs(1 - (time % (2 * MANUAL_NS)) / (double) MANUAL_NS)
                        : Math.min(1, time / (double) interval));
                float phase = reduced ? .5f : linear * linear * (3 - 2 * linear);
                if (((useOutgoing ? outgoingToken : shownToken) & 1) == 0) phase = 1 - phase;
                draw(canvas, first, preview, 0, 0, w, h, true, 1.10f + .07f * phase, phase);
                break;
            }
            case "fill": draw(canvas, first, preview, 0, 0, w, h, fill, 1, .5f); break;
            case "frame": case "ambient": {
                if ("ambient".equals(style)) w *= .66f;
                else h *= .85f;
                gap = Math.min(w, h) / 22;
                rect(canvas, gap, gap, w - gap, h - gap, light ? 0xff6d5d49 : 0xff584f46);
                rect(canvas, gap + 1, gap + 1, w - gap - 1, h - gap - 1, light ? 0xfff9f6ef : 0xff292624);
                float inset = gap * 1.85f;
                draw(canvas, first, preview, inset, inset, w - 2 * inset, h - 2 * inset, fill, 1, .5f);
                break;
            }
            case "memories": case "music":
                draw(canvas, first, preview, 0, 0, w, h * .85f, fill, 1, .5f);
                break;
            case "mosaic": {
                int count = frame.images.length - 1;
                if (count == 0) draw(canvas, first, preview, 0, 0, w, h, fill, 1, .5f);
                else {
                    float lead = w * .6f, row = (h - (count + 1) * gap) / count;
                    draw(canvas, first, preview, gap, gap, lead - 2 * gap, h - 2 * gap, fill, 1, .5f);
                    for (int i = 0; i < count; ++i)
                        draw(canvas, frame.images[i + 1], preview, lead, gap + i * (row + gap), w - lead - gap, row, fill, 1, .5f);
                }
                break;
            }
            default: {
                PhotoDecode.Image second = frame.images.length > 1 ? frame.images[1] : null;
                if (second != null && ("pair".equals(style) || ("auto".equals(style)
                        && first.height > first.width && second.height > second.width))) {
                    float width = (w - 3 * gap) / 2, height = h - 2 * gap;
                    float a = fill ? width : Math.min(width, height * first.width / first.height);
                    float b = fill ? width : Math.min(width, height * second.width / second.height);
                    float x = (w - a - b - gap) / 2;
                    draw(canvas, first, preview, x, gap, a, height, fill, 1, .5f);
                    draw(canvas, second, preview, x + a + gap, gap, b, height, fill, 1, .5f);
                } else draw(canvas, first, preview, 0, 0, w, h, fill, 1, .5f);
                break;
            }
        }
        if (outgoing != null) {
            long distance = Math.abs(fadeElapsed - FADE_HALF_NS);
            int opacity = (int) (255 * (FADE_HALF_NS - distance) / FADE_HALF_NS);
            canvas.drawColor(Color.argb(opacity, 0, 0, 0));
        }
        return frame;
    }

    private void rect(Canvas canvas, float left, float top, float right, float bottom, int color) {
        smooth.setColor(color);
        canvas.drawRect(left, top, right, bottom, smooth);
        smooth.setColor(Color.WHITE);
    }

    private void draw(Canvas canvas, PhotoDecode.Image image, boolean preview, float x, float y,
                      float width, float height, boolean cover, float zoom, float anchor) {
        Bitmap bitmap = preview || (image.screen.getConfig() == Bitmap.Config.HARDWARE
                && !canvas.isHardwareAccelerated()) ? image.preview : image.screen;
        if (bitmap != null) image(canvas, image, bitmap, x, y, width, height, cover, zoom, anchor);
    }

    private void image(Canvas canvas, PhotoDecode.Image image, Bitmap bitmap, float x, float y,
                       float width, float height, boolean cover, float zoom, float anchor) {
        float sx = width / image.width, sy = height / image.height;
        float scale = (cover ? Math.max(sx, sy) : Math.min(sx, sy)) * zoom;
        float w = image.width * scale, h = image.height * scale;
        int restore = canvas.save();
        canvas.clipRect(x, y, x + width, y + height);
        canvas.translate(x + (width - w) * anchor + w / 2, y + (height - h) * anchor + h / 2);
        if (image.rotation != 0) canvas.rotate(image.rotation);
        if (image.mirror) canvas.scale(-1, 1);
        if (image.rotation % 180 != 0) {
            float swap = w;
            w = h;
            h = swap;
        }
        dest.set(-w / 2, -h / 2, w / 2, h / 2);
        canvas.drawBitmap(bitmap, null, dest, smooth);
        canvas.restoreToCount(restore);
    }
}

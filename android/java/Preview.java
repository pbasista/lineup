package org.lineup.tv;

import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Picture;
import android.graphics.Rect;
import android.os.Handler;
import android.os.Looper;
import android.os.Process;
import android.view.PixelCopy;
import android.view.Surface;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import java.io.ByteArrayOutputStream;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.function.Consumer;
import org.json.JSONObject;

/** On-demand, fixed-budget preview. Never request a readback from a tunneled surface. */
final class Preview {
    private static final byte[] EMPTY = new byte[0];
    private static final int WIDTH_LIMIT = 480, HEIGHT_LIMIT = 270;
    private static final long ARTWORK_WAIT_MS = 1700;

    private static final class Capture {
        final View root;
        final String id;
        final PhotoView photo;
        final boolean photoStill;
        final Consumer<byte[]> done;
        final int width, height, rootWidth, rootHeight;
        final float scaleX, scaleY;
        final Surface surface;
        final Rect destination;
        Artwork.Request artwork;
        Runnable artworkDeadline;
        float badgeInset;
        boolean photoFrame;
        String unavailableLabel;
        volatile boolean cancelled;

        Capture(View root, String id, SurfaceView view, PhotoView photo, boolean photoStill, Consumer<byte[]> done) {
            this.root = root;
            this.id = id;
            this.photo = photo;
            this.photoStill = photoStill;
            this.done = done;
            rootWidth = root.getWidth();
            rootHeight = root.getHeight();
            float scale = Math.min(1f, Math.min((float) WIDTH_LIMIT / rootWidth, (float) HEIGHT_LIMIT / rootHeight));
            width = Math.max(1, Math.round(rootWidth * scale));
            height = Math.max(1, Math.round(rootHeight * scale));
            scaleX = (float) width / rootWidth;
            scaleY = (float) height / rootHeight;
            if (view == null) {
                surface = null;
                destination = null;
            } else {
                surface = view.getHolder().getSurface();
                destination = new Rect(Math.round(view.getX() * scaleX), Math.round(view.getY() * scaleY),
                        Math.round((view.getX() + view.getWidth()) * scaleX),
                        Math.round((view.getY() + view.getHeight()) * scaleY));
            }
        }
    }

    private final Handler ui = new Handler(Looper.getMainLooper());
    private Capture active;
    private ExecutorService worker;
    private boolean released;
    // Worker-owned buffers, reused between captures.
    private Bitmap output, frame;
    private Canvas raster;
    private TvPaint paint;
    private ByteArrayOutputStream jpeg;

    private String unavailableLabel;

    Preview(Context context) {}

    void unavailableLabel(String label) { unavailableLabel = label; }

    void capture(SurfaceView surface, View root, boolean tunneled, JSONObject item, Consumer<byte[]> done) {
        capture(surface, root, tunneled, item, null, false, done);
    }

    void capturePhoto(View root, PhotoView photo, SurfaceView surface, boolean still, Consumer<byte[]> done) {
        capture(surface, root, false, null, photo, still, done);
    }

    private void capture(SurfaceView surface, View root, boolean tunneled, JSONObject item,
                         PhotoView photo, boolean photoStill, Consumer<byte[]> done) {
        if (released || active != null || !root.isAttachedToWindow()
                || root.getWidth() <= 0 || root.getHeight() <= 0) {
            done.accept(EMPTY);
            return;
        }
        if (tunneled || (item == null && photo == null) || surface == null
                || surface.getParent() != root || !surface.isShown() || opaqueOverlayIndex(root) >= 0) {
            surface = null;
        } else {
            // Even a small PixelCopy destination can make older compositors synchronize with
            // the decoder's full-size producer buffer. Don't do that to UHD playback.
            Rect source = surface.getHolder().getSurfaceFrame();
            int width = source.width(), height = source.height();
            if (width <= 0 || height <= 0 || Math.max(width, height) > 1920 || Math.min(width, height) > 1080)
                surface = null;
        }
        Capture request = new Capture(root, item == null ? "" : item.optString("id"), surface, photo, photoStill, done);
        request.unavailableLabel = unavailableLabel;
        active = request;
        if (worker == null) {
            worker = Executors.newSingleThreadExecutor(task -> new Thread(() -> {
                Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND);
                task.run();
            }, "LineUp preview"));
        }
        if (request.surface == null) ui.post(() -> fallback(request));
        else worker.execute(() -> copy(request));
    }

    void release() {
        released = true;
        if (active != null) finish(active, EMPTY);
        if (worker != null) worker.shutdown();
    }

    private void copy(Capture request) {
        if (request.cancelled) return;
        Rect dst = request.destination;
        if (!request.surface.isValid() || dst.isEmpty()) {
            ui.post(() -> fallback(request));
            return;
        }
        boolean fullSize = dst.left == 0 && dst.top == 0 && dst.right == request.width && dst.bottom == request.height;
        Bitmap target;
        if (fullSize) {
            output = sized(output, request.width, request.height);
            target = output;
        } else {
            frame = sized(frame, Math.min(request.width, dst.width()), Math.min(request.height, dst.height()));
            target = frame;
        }
        try {
            // Older Android implementations can wait for GPU work inside request() itself.
            PixelCopy.request(request.surface, target, result -> {
                if (request.cancelled) return;
                if (result == PixelCopy.SUCCESS) compose(request, null, true, fullSize ? null : target);
                else fallback(request);
            }, ui);
        } catch (IllegalArgumentException e) {
            // The producer can release or recreate its surface between isValid() and copy.
            ui.post(() -> fallback(request));
        }
    }

    private static Bitmap sized(Bitmap bitmap, int width, int height) {
        if (bitmap != null) {
            if (bitmap.getWidth() == width && bitmap.getHeight() == height) return bitmap;
            bitmap.recycle();
        }
        return Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
    }

    private void fallback(Capture request) {
        if (active != request) return;
        if (request.photo != null || opaqueOverlayIndex(request.root) >= 0) {
            compose(request, null, false, null);
            return;
        }
        request.artwork = Artwork.load(request.id, image -> {
            request.artwork = null;
            compose(request, image, false, null);
        });
        // Invalid IDs and cache hits complete inline; they don't need a timer.
        if (request.artwork != null) {
            request.artworkDeadline = () -> {
                cancelArtwork(request);
                compose(request, null, false, null);
            };
            ui.postDelayed(request.artworkDeadline, ARTWORK_WAIT_MS);
        }
    }

    private static void cancelArtwork(Capture request) {
        if (request.artwork != null) {
            request.artwork.cancel();
            request.artwork = null;
        }
    }

    private void compose(Capture request, Bitmap artwork, boolean live, Bitmap insetFrame) {
        if (active != request) return;
        if (request.artworkDeadline != null) {
            ui.removeCallbacks(request.artworkDeadline);
            request.artworkDeadline = null;
        }
        if (!request.root.isAttachedToWindow()
                || request.root.getWidth() != request.rootWidth
                || request.root.getHeight() != request.rootHeight) {
            finish(request, EMPTY);
            return;
        }
        int opaqueIndex = opaqueOverlayIndex(request.root);
        Picture snapshot = recordUi(request, Math.max(0, opaqueIndex), live);
        worker.execute(() -> render(request, artwork, live, insetFrame, snapshot, opaqueIndex >= 0));
    }

    private static int opaqueOverlayIndex(View root) {
        if (!(root instanceof ViewGroup)) return -1;
        ViewGroup group = (ViewGroup) root;
        for (int i = group.getChildCount() - 1; i >= 0; i--) {
            View child = group.getChildAt(i);
            if (child instanceof Overlay.Display && child.getVisibility() == View.VISIBLE
                    && ((Overlay.Display) child).coversVideo() && child.getX() == 0 && child.getY() == 0
                    && child.getWidth() == root.getWidth() && child.getHeight() == root.getHeight()) return i;
        }
        return -1;
    }

    private static Picture recordUi(Capture request, int firstChild, boolean live) {
        // Snapshot visible draw commands, not pixels, while Views are safe to read.
        // Never draw the SurfaceView itself: doing so can punch a hole through the preview.
        ViewGroup group = request.root instanceof ViewGroup ? (ViewGroup) request.root : null;
        int count = group == null ? 1 : group.getChildCount();
        Picture picture = null;
        Canvas c = null;
        for (int i = firstChild; i < count; i++) {
            View child = group == null ? request.root : group.getChildAt(i);
            if (child instanceof SurfaceView || child.getVisibility() != View.VISIBLE) continue;
            PhotoView photo = child instanceof PhotoView ? (PhotoView) child : null;
            if (photo != null && (photo != request.photo || live || !photo.hasPreview())) continue;
            Overlay.Display overlay = child instanceof Overlay.Display ? (Overlay.Display) child : null;
            if (overlay != null && !overlay.hasUi()) continue;
            if (picture == null) {
                picture = new Picture();
                c = picture.beginRecording(request.width, request.height);
                c.scale(request.scaleX, request.scaleY);
            }
            c.save();
            if (group != null) c.translate(child.getX(), child.getY());
            if (overlay != null) {
                overlay.drawPreview(c);
                request.badgeInset = (child.getY() + overlay.topOverlayBottom()) * request.scaleY;
            } else if (photo != null) {
                // HWUI bitmaps cannot be replayed into the preview's software raster.
                photo.drawPreview(c);
                request.photoFrame = request.photoStill;
            } else {
                child.draw(c);
            }
            c.restore();
        }
        if (picture != null) picture.endRecording();
        return picture;
    }

    private void render(Capture request, Bitmap artwork, boolean live, Bitmap insetFrame, Picture snapshot,
                        boolean opaquePage) {
        if (request.cancelled) return;
        output = sized(output, request.width, request.height);
        boolean liveVisible = live && !opaquePage;
        if (!liveVisible || insetFrame != null || snapshot != null) {
            if (raster == null) {
                raster = new Canvas();
                paint = new TvPaint();
            }
            raster.setBitmap(output);
            if (!opaquePage && (!live || insetFrame != null)) {
                if (insetFrame != null) {
                    raster.drawColor(TvPaint.PAGE);
                    Rect dst = request.destination;
                    paint.image(raster, insetFrame, dst.left, dst.top, dst.width(), dst.height(), true);
                } else if (artwork != null) {
                    if (artwork.hasAlpha() || artwork.getWidth() * request.height != artwork.getHeight() * request.width)
                        raster.drawColor(TvPaint.PAGE);
                    paint.fittedImage(raster, artwork, 0, 0, request.width, request.height);
                } else {
                    raster.drawColor(TvPaint.PAGE);
                }
            }
            if (snapshot != null) raster.drawPicture(snapshot);
            if (!liveVisible && !request.photoFrame) {
                float size = Math.min(14, Math.min(request.width, request.height) / 12f);
                float w = size * 7.6f, h = size * 1.8f;
                // The web controller overlays its own label at top left.
                float left = request.width - w - 4;
                float top = Math.min(request.badgeInset + 4, request.height - h - 4);
                paint.box(raster, left, top, w, h, 4, 0xee0b0e13);
                paint.center(raster, request.unavailableLabel, left + w / 2, top + h / 2, size,
                        TvPaint.TEXT, true, w - 5);
            }
            raster.setBitmap(null);
        }
        if (jpeg == null) jpeg = new ByteArrayOutputStream(24 * 1024);
        jpeg.reset();
        byte[] bytes = output.compress(Bitmap.CompressFormat.JPEG, 78, jpeg) ? jpeg.toByteArray() : EMPTY;
        ui.post(() -> finish(request, bytes));
    }

    private void finish(Capture request, byte[] result) {
        if (active != request) return;
        active = null;
        request.cancelled = true;
        cancelArtwork(request);
        if (request.artworkDeadline != null) ui.removeCallbacks(request.artworkDeadline);
        request.done.accept(result);
    }
}

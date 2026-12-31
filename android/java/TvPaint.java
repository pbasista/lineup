package org.lineup.tv;

import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Matrix;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.RectF;
import android.graphics.Typeface;
import android.text.TextPaint;
import android.text.TextUtils;

/** A few allocation-free drawing primitives, shared by the TV OSD and web preview. */
final class TvPaint {
    static final Palette DARK = new Palette(false), LIGHT = new Palette(true);
    static final int PAGE = DARK.page, TEXT = DARK.text;

    private static native int[] nativePalette(boolean light);

    static final class Palette {
        final boolean light;
        final int page, panel, raised, text, muted, accent, well, outline, markerMute, ink;
        private final int[] colors;

        Palette(boolean light) {
            this.light = light;
            colors = nativePalette(light);
            page = colors[0];
            panel = colors[1];
            raised = colors[2];
            text = colors[3];
            muted = colors[4];
            accent = colors[5];
            well = colors[6];
            outline = colors[7];
            markerMute = colors[8];
            ink = colors[9];
        }

        int marker(String category, boolean skip) {
            int index;
            switch (category) {
                case "sponsor": index = 10; break;
                case "intro": index = 11; break;
                case "outro": index = 12; break;
                case "selfpromo": index = 13; break;
                case "interaction": index = 14; break;
                case "filler": index = 15; break;
                case "preview": index = 16; break;
                case "music_offtopic": index = 17; break;
                case "hook": index = 18; break;
                default: index = 4; break;
            }
            int color = colors[index];
            return skip ? color : blend(color, markerMute);
        }
    }

    static int alpha(int color, int alpha) { return color & 0x00ffffff | alpha << 24; }

    static int blend(int color, int base) {
        return 0xff000000
                | mix(color >>> 16 & 255, base >>> 16 & 255) << 16
                | mix(color >>> 8 & 255, base >>> 8 & 255) << 8
                | mix(color & 255, base & 255);
    }

    private static int mix(int a, int b) { return (55 * a + 45 * b + 50) / 100; }

    enum Icon {
        PLAY, PAUSE, STOP, PREVIOUS, NEXT, BACK, FORWARD, LIST, AUDIO, VIDEO, SUBTITLE, QR, SETTINGS, UNDO, MUSIC_OFF,
        CLIENTS
    }

    private static final Typeface MEDIUM = Typeface.create("sans-serif-medium", Typeface.NORMAL);
    private static final Path LOGO_PLAY = new Path(), CLIENTS = new Path();
    private static final Path PLAY = triangle(7, 4, 20, 12, 7, 20);
    private static final Path NEXT = triangle(4, 4, 16, 12, 4, 20);

    private static Path triangle(float x, float y, float cx, float cy, float bx, float by) {
        Path path = new Path();
        path.moveTo(x, y);
        path.lineTo(cx, cy);
        path.lineTo(bx, by);
        path.close();
        return path;
    }
    static {
        LOGO_PLAY.moveTo(25.5f, 7);
        LOGO_PLAY.lineTo(45.5f, 22.75f);
        LOGO_PLAY.quadTo(47, 24, 45.5f, 25.25f);
        LOGO_PLAY.lineTo(25.5f, 41);
        LOGO_PLAY.close();

        CLIENTS.moveTo(16, 21);
        CLIENTS.lineTo(16, 19);
        CLIENTS.arcTo(8, 15, 16, 23, 0, -90, false);
        CLIENTS.lineTo(6, 15);
        CLIENTS.arcTo(2, 15, 10, 23, -90, -90, false);
        CLIENTS.lineTo(2, 21);
        CLIENTS.moveTo(22, 21);
        CLIENTS.lineTo(22, 19);
        CLIENTS.arcTo(14, 15, 22, 23, 0, -75.5f, false);
        CLIENTS.addCircle(9, 7, 4, Path.Direction.CW);
        CLIENTS.arcTo(12, 3, 20, 11, -75.5f, 151, true);
    }

    private final TextPaint paint = new TextPaint(Paint.ANTI_ALIAS_FLAG);
    private final RectF rect = new RectF();
    private final PixelPath play = new PixelPath(PLAY), next = new PixelPath(NEXT),
            logoPlay = new PixelPath(LOGO_PLAY), clients = new PixelPath(CLIENTS);
    private Matrix pathMatrix;
    private Typeface face;
    private float uiScale = 1, textSize, centerOffset = Float.NaN;

    void setUiScale(float scale) { uiScale = scale; }

    private final class PixelPath {
        private final Path source;
        private Path pixels;
        private float cachedScale;

        PixelPath(Path source) { this.source = source; }

        void draw(Canvas canvas, float iconScale) {
            float pixelScale = uiScale * iconScale;
            if (pixelScale == 1 || !canvas.isHardwareAccelerated()) {
                canvas.drawPath(source, paint);
                return;
            }
            // Legacy HWUI caches drawPath in local coordinates before applying the canvas matrix.
            // Bake in the UI scale so its antialiased coverage is generated at the final pixel size.
            if (cachedScale != pixelScale) {
                if (pixels == null) pixels = new Path();
                if (pathMatrix == null) pathMatrix = new Matrix();
                pathMatrix.setScale(pixelScale, pixelScale);
                source.transform(pathMatrix, pixels);
                cachedScale = pixelScale;
            }
            canvas.save();
            canvas.scale(1 / pixelScale, 1 / pixelScale);
            float strokeWidth = paint.getStrokeWidth();
            boolean stroked = paint.getStyle() != Paint.Style.FILL;
            if (stroked) paint.setStrokeWidth(strokeWidth * pixelScale);
            canvas.drawPath(pixels, paint);
            if (stroked) paint.setStrokeWidth(strokeWidth);
            canvas.restore();
        }
    }

    void box(Canvas canvas, float x, float y, float w, float h, float radius, int color) {
        paint.setColor(color);
        canvas.drawRoundRect(x, y, x + w, y + h, radius, radius, paint);
    }

    void dot(Canvas canvas, float x, float y, float radius, int color) {
        paint.setColor(color);
        canvas.drawCircle(x, y, radius, paint);
    }

    void ring(Canvas canvas, float x, float y, float radius, float width, int color) {
        stroke(color);
        paint.setStrokeWidth(width);
        canvas.drawCircle(x, y, radius, paint);
        fill();
    }

    void icon(Canvas canvas, Icon icon, float x, float y, float size, int color) {
        float iconScale = size / 24;
        canvas.save();
        canvas.translate(x - size / 2, y - size / 2);
        canvas.scale(iconScale, iconScale);
        paint.setColor(color);
        switch (icon) {
            case PLAY:
                play.draw(canvas, iconScale);
                break;
            case PAUSE:
                box(canvas, 6, 4, 4, 16, 1, color);
                box(canvas, 14, 4, 4, 16, 1, color);
                break;
            case STOP:
                box(canvas, 5, 5, 14, 14, 1.5f, color);
                break;
            case PREVIOUS: case NEXT:
                if (icon == Icon.PREVIOUS) { canvas.translate(24, 0); canvas.scale(-1, 1); }
                next.draw(canvas, iconScale);
                box(canvas, 17, 4, 2.5f, 16, 1, color);
                break;
            case BACK: case FORWARD: case UNDO:
                if (icon == Icon.BACK || icon == Icon.UNDO) { canvas.translate(24, 0); canvas.scale(-1, 1); }
                stroke(color);
                canvas.drawArc(4, 4, 20, 20, -40, 290, false, paint);
                canvas.drawLine(18, 3, 21, 8, paint);
                canvas.drawLine(21, 8, 15, 8, paint);
                fill();
                if (icon != Icon.UNDO) {
                    if (icon == Icon.BACK) { canvas.translate(24, 0); canvas.scale(-1, 1); }
                    center(canvas, "10", 12, 12.5f, 8, color, true, 12);
                }
                break;
            case LIST:
                for (int i = 5; i < 21; i += 6) {
                    dot(canvas, 4, i, 1.3f, color);
                    box(canvas, 8, i - 1, 13, 2, 1, color);
                }
                break;
            case AUDIO: case MUSIC_OFF:
                stroke(color);
                canvas.drawLine(10, 17, 10, 5, paint);
                canvas.drawLine(10, 5, 19, 3, paint);
                canvas.drawLine(19, 3, 19, 15, paint);
                canvas.drawLine(10, 8, 19, 6, paint);
                if (icon == Icon.MUSIC_OFF) canvas.drawLine(2, 3, 22, 21, paint);
                fill();
                dot(canvas, 7.5f, 17.5f, 3.2f, color);
                dot(canvas, 16.5f, 15.5f, 3.2f, color);
                break;
            case VIDEO: case SUBTITLE:
                stroke(color);
                canvas.drawRoundRect(2, 5, 22, 19, 2, 2, paint);
                if (icon == Icon.VIDEO) {
                    canvas.drawLine(9, 21, 15, 21, paint);
                } else {
                    canvas.drawLine(6, 12, 10, 12, paint);
                    canvas.drawLine(13, 12, 18, 12, paint);
                    canvas.drawLine(6, 15, 18, 15, paint);
                }
                fill();
                break;
            case QR:
                stroke(color);
                canvas.drawRect(3, 3, 9, 9, paint);
                canvas.drawRect(15, 3, 21, 9, paint);
                canvas.drawRect(3, 15, 9, 21, paint);
                fill();
                box(canvas, 14, 14, 3, 3, 0, color);
                box(canvas, 19, 14, 2, 7, 0, color);
                box(canvas, 14, 19, 5, 2, 0, color);
                break;
            case SETTINGS:
                for (int i = 0; i < 3; i++) {
                    int lineY = 5 + i * 7;
                    box(canvas, 3, lineY - 1, 18, 2, 1, color);
                    dot(canvas, i == 1 ? 15 : 8, lineY, 2.6f, color);
                }
                break;
            case CLIENTS:
                stroke(color);
                clients.draw(canvas, iconScale);
                fill();
                break;
        }
        canvas.restore();
    }

    private void stroke(int color) {
        paint.setColor(color);
        paint.setStyle(Paint.Style.STROKE);
        paint.setStrokeWidth(1.7f);
        paint.setStrokeCap(Paint.Cap.ROUND);
    }

    private void fill() { paint.setStyle(Paint.Style.FILL); }

    void logo(Canvas canvas, float x, float y, float size) { logo(canvas, x, y, size, 0xfff33649); }

    void screensaverLogo(Canvas canvas, float x, float y, float size) { logo(canvas, x, y, size, 0xffffffff); }

    private void logo(Canvas canvas, float x, float y, float size, int color) {
        float iconScale = size / 48;
        canvas.save();
        canvas.translate(x, y);
        canvas.scale(iconScale, iconScale);
        // Geometry from web/lineup.svg.
        box(canvas, 1.5f, 7, 19.5f, 7.5f, 3.75f, color);
        box(canvas, 5.5f, 20.25f, 15.5f, 7.5f, 3.75f, color);
        box(canvas, 9.5f, 33.5f, 11.5f, 7.5f, 3.75f, color);
        logoPlay.draw(canvas, iconScale);
        canvas.restore();
    }

    void image(Canvas canvas, Bitmap bitmap, float x, float y, float w, float h, boolean smooth) {
        rect.set(x, y, x + w, y + h);
        paint.setColor(0xffffffff);
        paint.setFilterBitmap(smooth);
        canvas.drawBitmap(bitmap, null, rect, paint);
    }

    void fittedImage(Canvas canvas, Bitmap bitmap, float x, float y, float w, float h) {
        float scale = Math.min(w / bitmap.getWidth(), h / bitmap.getHeight());
        float width = bitmap.getWidth() * scale, height = bitmap.getHeight() * scale;
        image(canvas, bitmap, x + (w - width) / 2, y + (h - height) / 2, width, height, true);
    }

    void labelBox(Canvas canvas, String text, float x, float y, float width, float height, float padding,
                  float baseline, float radius, float size, int color, int fill) {
        type(size, color, true);
        float available = width - 2 * padding;
        float natural = paint.measureText(text);
        box(canvas, x, y, Math.min(natural, available) + 2 * padding, height, radius, fill);
        paint.setColor(color);
        canvas.drawText(natural <= available ? text : ellipsize(text, available), x + padding, y + baseline, paint);
    }

    void text(Canvas canvas, String text, float x, float baseline, float size, int color,
              boolean bold, float maxWidth) {
        if (text.isEmpty()) return;
        type(size, color, bold);
        canvas.drawText(fit(text, maxWidth), x, baseline, paint);
    }

    void right(Canvas canvas, String text, float x, float baseline, float size, int color,
               boolean bold, float maxWidth) {
        if (text.isEmpty()) return;
        type(size, color, bold);
        paint.setTextAlign(Paint.Align.RIGHT);
        canvas.drawText(fit(text, maxWidth), x, baseline, paint);
        paint.setTextAlign(Paint.Align.LEFT);
    }

    float textWidth(String text, float size, boolean bold) {
        type(size, paint.getColor(), bold);
        return paint.measureText(text);
    }

    void center(Canvas canvas, String text, float x, float y, float size, int color,
                boolean bold, float maxWidth) {
        if (text.isEmpty()) return;
        type(size, color, bold);
        text = fit(text, maxWidth);
        paint.setTextAlign(Paint.Align.CENTER);
        if (Float.isNaN(centerOffset)) centerOffset = (paint.ascent() + paint.descent()) / 2;
        canvas.drawText(text, x, y - centerOffset, paint);
        paint.setTextAlign(Paint.Align.LEFT);
    }

    void wrap(Canvas canvas, String text, float x, float baseline, float size, int color,
              float width, int lines) {
        if (text.isEmpty()) return;
        type(size, color, false);
        int start = 0, length = text.length();
        for (int line = 0; line < lines && start < length; line++) {
            float y = baseline + size * 1.3f * line;
            if (line == lines - 1) {
                if (paint.measureText(text, start, length) <= width) {
                    canvas.drawText(text, start, length, x, y, paint);
                } else {
                    canvas.drawText(ellipsize(text.substring(start), width), x, y, paint);
                }
                return;
            }
            int end = start + paint.breakText(text, start, length, true, width, null);
            if (end < length) {
                int space = text.lastIndexOf(' ', end);
                if (space > start) end = space;
            }
            if (end == start) return;
            canvas.drawText(text, start, end, x, y, paint);
            start = end;
            while (start < length && text.charAt(start) == ' ') start++;
        }
    }

    private String fit(String text, float width) {
        return paint.measureText(text) <= width ? text : ellipsize(text, width);
    }

    private String ellipsize(String text, float width) {
        return TextUtils.ellipsize(text, paint, width, TextUtils.TruncateAt.END).toString();
    }

    private void type(float size, int color, boolean bold) {
        if (size != textSize) {
            paint.setTextSize(size);
            textSize = size;
            centerOffset = Float.NaN;
        }
        Typeface requested = bold ? MEDIUM : Typeface.DEFAULT;
        if (face != requested) {
            paint.setTypeface(requested);
            face = requested;
            centerOffset = Float.NaN;
        }
        paint.setColor(color);
    }
}

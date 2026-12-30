package org.lineup.tv;

import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.ColorSpace;

import androidx.exifinterface.media.ExifInterface;

import java.io.File;
import java.io.IOException;
import java.util.Arrays;

/** Decodes at most a viewport's worth of detail, with a hard budget even for extreme aspect ratios. */
final class PhotoDecode {
    static final int MAX_IMAGES = 4;
    private static final int MAX_SIDE = 4096;
    private static final long FRAME_PIXELS = 6L * 1024 * 1024;
    private static final long PREVIEW_PIXELS = 192L * 1024;
    private static final ColorSpace SRGB = ColorSpace.get(ColorSpace.Named.SRGB);

    static final class Spec {
        final String[] paths;
        final String layout, scale;
        final int width, height, maxWidth, maxHeight;
        final boolean hardware;

        Spec(String[] paths, String layout, String scale, int width, int height,
             int maxWidth, int maxHeight, boolean hardware) {
            this.paths = paths;
            this.layout = layout;
            this.scale = scale;
            this.width = width;
            this.height = height;
            this.maxWidth = maxWidth;
            this.maxHeight = maxHeight;
            this.hardware = hardware;
        }

        boolean matches(Spec other) {
            return other != null && width == other.width && height == other.height
                    && maxWidth == other.maxWidth && maxHeight == other.maxHeight && hardware == other.hardware
                    && layout.equals(other.layout) && scale.equals(other.scale) && Arrays.equals(paths, other.paths);
        }

        boolean pan() { return scale.isEmpty() && "pan".equals(layout); }

        boolean fill() { return "fill".equals(scale) || (scale.isEmpty() && "fill".equals(layout)); }
    }

    static final class Job {
        final Spec spec;
        volatile boolean cancelled;

        Job(Spec spec) { this.spec = spec; }
    }

    static final class Image {
        final Bitmap screen, preview;
        final int width, height, rotation;
        final boolean mirror;

        Image(Bitmap screen, Bitmap preview, int orientation) {
            this.screen = screen;
            this.preview = preview;
            switch (orientation) {
                case ExifInterface.ORIENTATION_TRANSVERSE:
                case ExifInterface.ORIENTATION_ROTATE_90: rotation = 90; break;
                case ExifInterface.ORIENTATION_ROTATE_180:
                case ExifInterface.ORIENTATION_FLIP_VERTICAL: rotation = 180; break;
                case ExifInterface.ORIENTATION_TRANSPOSE:
                case ExifInterface.ORIENTATION_ROTATE_270: rotation = 270; break;
                default: rotation = 0;
            }
            mirror = orientation == ExifInterface.ORIENTATION_FLIP_HORIZONTAL
                    || orientation == ExifInterface.ORIENTATION_FLIP_VERTICAL
                    || orientation == ExifInterface.ORIENTATION_TRANSPOSE
                    || orientation == ExifInterface.ORIENTATION_TRANSVERSE;
            boolean swap = rotation % 180 != 0;
            width = swap ? screen.getHeight() : screen.getWidth();
            height = swap ? screen.getWidth() : screen.getHeight();
        }
    }

    static final class Frame {
        final Spec spec;
        final Image[] images;
        final Bitmap backdrop;

        Frame(Spec spec, Image[] images, Bitmap backdrop) {
            this.spec = spec;
            this.images = images;
            this.backdrop = backdrop;
        }

        // Only for frames cancelled before reaching HWUI or a recorded preview.
        void discard() {
            if (backdrop != null && backdrop != images[0].preview) backdrop.recycle();
            for (Image image : images) {
                if (image.preview != null && image.preview != image.screen) image.preview.recycle();
                image.screen.recycle();
            }
        }
    }

    static Frame decode(File directory, Job job) {
        Spec spec = job.spec;
        Image[] images = new Image[spec.paths.length];
        int count = 0;
        for (int i = 0; i < images.length && !job.cancelled; i++) {
            Image image = decode(directory, job, i);
            if (image != null) images[count++] = image;
        }
        if (count == 0) return null;
        if (count < images.length) images = Arrays.copyOf(images, count);
        Bitmap backdrop = null;
        Bitmap preview = images[0].preview;
        if (!job.cancelled && preview != null && hasBackdrop(spec.layout)) {
            float scale = Math.min(1f, 24f / Math.max(preview.getWidth(), preview.getHeight()));
            backdrop = Bitmap.createScaledBitmap(preview, Math.max(1, Math.round(preview.getWidth() * scale)),
                    Math.max(1, Math.round(preview.getHeight() * scale)), true);
        }
        return new Frame(spec, images, backdrop);
    }

    static boolean hasBackdrop(String layout) {
        switch (layout) {
            case "auto": case "pair": case "memories": case "music": return true;
            default: return false;
        }
    }

    private static Image decode(File directory, Job job, int index) {
        Spec spec = job.spec;
        String path;
        try {
            File file = new File(spec.paths[index]).getCanonicalFile();
            if (!file.getPath().startsWith(directory.getPath() + File.separator) || !file.isFile()) return null;
            path = file.getPath();
        } catch (IOException unavailable) {
            return null;
        }
        BitmapFactory.Options options = new BitmapFactory.Options();
        options.inScaled = false;
        options.inJustDecodeBounds = true;
        BitmapFactory.decodeFile(path, options);
        int width = options.outWidth, height = options.outHeight;
        if (width <= 0 || height <= 0 || job.cancelled) return null;
        int orientation = orientation(path, options.outMimeType);
        boolean swap = orientation >= ExifInterface.ORIENTATION_TRANSPOSE
                && orientation <= ExifInterface.ORIENTATION_ROTATE_270;
        int viewportW = spec.width, viewportH = spec.height;
        boolean cover = spec.fill() || spec.pan();
        switch (spec.layout) {
            case "pair": if (spec.paths.length > 1) viewportW /= 2; break;
            case "auto": if (spec.paths.length > 1 && (swap ? width > height : height > width)) viewportW /= 2; break;
            case "mosaic":
                if (spec.paths.length > 1) {
                    viewportW = viewportW * (index == 0 ? 3 : 2) / 5;
                    if (index > 0) viewportH /= spec.paths.length - 1;
                }
                break;
            case "ambient": viewportW = viewportW * 2 / 3; break;
            case "frame": case "memories": case "music": viewportH = viewportH * 17 / 20; break;
            default: break;
        }
        float sx = Math.max(1, swap ? viewportH : viewportW) / (float) width;
        float sy = Math.max(1, swap ? viewportW : viewportH) / (float) height;
        float detail = cover ? Math.max(sx, sy) : Math.min(sx, sy);
        if (spec.pan()) detail *= 1.17f;
        long budget = FRAME_PIXELS / spec.paths.length;
        if ("mosaic".equals(spec.layout) && spec.paths.length > 1) {
            budget = index == 0 ? FRAME_PIXELS * 3 / 5 : FRAME_PIXELS * 2 / 5 / (spec.paths.length - 1);
        }
        options.inJustDecodeBounds = false;
        options.inPreferredColorSpace = SRGB;
        options.inSampleSize = sample(width, height, detail, spec.maxWidth, spec.maxHeight, budget);
        options.inPreferredConfig = spec.hardware ? Bitmap.Config.HARDWARE : Bitmap.Config.ARGB_8888;
        if (job.cancelled) return null;
        Bitmap screen = bitmap(path, options);
        if (screen == null && !job.cancelled) {
            // Some graphics allocators refuse a texture even under the bitmap size limit.
            options.inPreferredConfig = Bitmap.Config.ARGB_8888;
            options.inSampleSize = Math.min(1 << 29, options.inSampleSize) * 2;
            screen = bitmap(path, options);
        }
        if (screen == null) return null;
        if (job.cancelled) {
            screen.recycle();
            return null;
        }
        Bitmap preview = null;
        if (screen.getConfig() != Bitmap.Config.HARDWARE && screen.getWidth() <= 480 && screen.getHeight() <= 480) {
            preview = screen;
        } else {
            options.inPreferredConfig = Bitmap.Config.ARGB_8888;
            options.inSampleSize = sample(width, height, 480f / Math.max(width, height), 480, 480,
                    PREVIEW_PIXELS / spec.paths.length);
            preview = bitmap(path, options);
        }
        return new Image(screen, preview, orientation);
    }

    private static Bitmap bitmap(String path, BitmapFactory.Options options) {
        try {
            return BitmapFactory.decodeFile(path, options);
        } catch (OutOfMemoryError unavailable) {
            return null;
        }
    }

    private static int sample(int width, int height, float detail, int maxWidth, int maxHeight, long pixels) {
        int sample = 1;
        while (detail * sample <= 0.5f && sample < Math.max(width, height) && sample < (1 << 30)) sample *= 2;
        for (;;) {
            long w = (width + (long) sample - 1) / sample;
            long h = (height + (long) sample - 1) / sample;
            if (w <= Math.min(MAX_SIDE, maxWidth) && h <= Math.min(MAX_SIDE, maxHeight) && w * h <= pixels)
                return sample;
            sample *= 2;
        }
    }

    private static int orientation(String path, String mime) {
        // Immich normally serves oriented renditions; some imports still carry EXIF.
        if ("image/jpeg".equals(mime) || "image/webp".equals(mime)) {
            try {
                return new ExifInterface(path).getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL);
            } catch (IOException unreadable) {
                return ExifInterface.ORIENTATION_NORMAL;
            }
        }
        return ExifInterface.ORIENTATION_NORMAL;
    }
}

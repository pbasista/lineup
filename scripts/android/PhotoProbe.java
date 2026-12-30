package org.lineup.probe;

import android.content.pm.ActivityInfo;
import android.content.res.Configuration;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.ColorSpace;
import android.graphics.LinearGradient;
import android.graphics.Paint;
import android.graphics.Rect;
import android.graphics.RectF;
import android.graphics.Shader;
import android.opengl.EGL14;
import android.opengl.EGLDisplay;
import android.os.Debug;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.util.Half;
import android.view.Choreographer;
import android.view.Display;
import android.view.FrameMetrics;
import android.view.PixelCopy;
import android.view.View;
import android.view.Window;
import android.widget.FrameLayout;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.ShortBuffer;
import java.util.Arrays;
import java.util.Locale;

/** Single-use, main-thread-controlled probe. */
public final class PhotoProbe {
    private static final int[][] SIZES = {{3840, 2160}, {4096, 3072}};
    private static final long WARM_NS = 500_000_000L;
    private static final long STEADY_NS = 5_000_000_000L;
    private static final float[] LIGHT = {0.125f, 0.5f, 1f, 1.5f, 2f, 4f};
    private static final int[] COLOR_MODES = {
            ActivityInfo.COLOR_MODE_DEFAULT, ActivityInfo.COLOR_MODE_WIDE_COLOR_GAMUT,
            ActivityInfo.COLOR_MODE_HDR
    };
    private static final String[] MODE_NAMES = {"sdr", "wide", "hdr"};
    private static final String HDR_ASSET = "photo-hdr-pq.heic";

    private final ProbeActivity activity;
    private final FrameLayout root;
    private final Window window;
    private final Handler ui = new Handler(Looper.getMainLooper());

    private HandlerThread thread;
    private Handler worker;
    private PhotoView view;
    private Bitmap pending;
    private volatile FrameRun frames;
    private volatile boolean released;
    private boolean initialized;
    private boolean listening;
    private int originalMode;
    private int index;
    private long periodNs;

    private final Runnable noCanvas = () -> {
        if (!released && !initialized) {
            log("PHOTO_ERROR no drawable window");
            done();
        }
    };
    private final Choreographer.FrameCallback animator = this::animate;
    private final Window.OnFrameMetricsAvailableListener listener = (w, m, dropped) -> {
        FrameRun run = frames;
        if (run != null) run.windowFrame(m, dropped);
    };

    public PhotoProbe(ProbeActivity activity, FrameLayout root) {
        this.activity = activity;
        this.root = root;
        this.window = activity.getWindow();
    }

    public void start() {
        if (released || view != null) return;
        originalMode = window.getColorMode();
        thread = new HandlerThread("LineUpPhoto");
        thread.start();
        worker = new Handler(thread.getLooper());
        window.setColorMode(ActivityInfo.COLOR_MODE_DEFAULT);
        view = new PhotoView();
        root.addView(view, new FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT));
        ui.postDelayed(noCanvas, 3000);
    }

    public void release() {
        if (released) return;
        released = true;
        ui.removeCallbacks(noCanvas);
        Choreographer.getInstance().removeFrameCallback(animator);
        frames = null;
        if (listening) window.removeOnFrameMetricsAvailableListener(listener);
        if (pending != null) {
            pending.recycle();
            pending = null;
        }
        if (view != null) {
            // A render-thread display list may still reference textures after detachment.
            root.removeView(view);
            view.image = null;
            view.chart = null;
            view = null;
            window.setColorMode(originalMode);
        }
        if (thread != null) thread.quitSafely();
    }

    private void done() {
        release();
        logMemory("released");
        log("PHOTO_DONE");
        activity.finish();
    }

    private void initialize() {
        if (released) return;
        ui.removeCallbacks(noCanvas);
        Display display = view.getDisplay();
        Display.Mode mode = display.getMode();
        float hz = mode.getRefreshRate();
        periodNs = hz > 0 ? Math.round(1_000_000_000.0 / hz) : 0;
        Display.HdrCapabilities hdr = display.getHdrCapabilities();
        Configuration cfg = activity.getResources().getConfiguration();
        log(String.format(Locale.US, "PHOTO_DISPLAY window=%dx%d mode=%dx%d refresh_hz=%.3f"
                        + " hardware_canvas=%b max_bitmap=%dx%d focus=%b",
                view.getWidth(), view.getHeight(), mode.getPhysicalWidth(), mode.getPhysicalHeight(),
                hz, view.hardware, view.maxWidth, view.maxHeight, view.hasWindowFocus()));
        log(String.format(Locale.US, "PHOTO_COLOR_CAPS display_wide=%b config_wide=%b"
                        + " display_hdr=%b config_hdr=%b hdr_types=%s"
                        + " desired_min_max_avg_nits=%.3f,%.3f,%.3f original_window_mode=%d",
                display.isWideColorGamut(), cfg.isScreenWideColorGamut(), display.isHdr(),
                cfg.isScreenHdr(), hdr == null ? "unavailable" : Arrays.toString(hdr.getSupportedHdrTypes()),
                hdr == null ? -1 : hdr.getDesiredMinLuminance(),
                hdr == null ? -1 : hdr.getDesiredMaxLuminance(),
                hdr == null ? -1 : hdr.getDesiredMaxAverageLuminance(), originalMode));
        if (view.hardware) {
            window.addOnFrameMetricsAvailableListener(listener, worker);
            listening = true;
        }
        // Query the display already initialized by HWUI; do not initialize/terminate it ourselves.
        EGLDisplay egl = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY);
        String ext = egl == EGL14.EGL_NO_DISPLAY ? null : EGL14.eglQueryString(egl, EGL14.EGL_EXTENSIONS);
        log("PHOTO_HDR_EGL query=" + (ext == null ? "unavailable" : "ok")
                + " bt2020_pq=" + hasExtension(ext, "EGL_EXT_gl_colorspace_bt2020_pq")
                + " scrgb_linear=" + hasExtension(ext, "EGL_EXT_gl_colorspace_scrgb_linear")
                + " fp16=" + hasExtension(ext, "EGL_EXT_pixel_format_float")
                + " display_p3=" + hasExtension(ext, "EGL_EXT_gl_colorspace_display_p3"));
        nextPhoto();
    }

    private static boolean hasExtension(String list, String name) {
        if (list == null) return false;
        for (int offset = list.indexOf(name); offset >= 0; offset = list.indexOf(name, offset + 1)) {
            int end = offset + name.length();
            if ((offset == 0 || list.charAt(offset - 1) == ' ')
                    && (end == list.length() || list.charAt(end) == ' ')) return true;
        }
        return false;
    }

    private void nextPhoto() {
        if (released) return;
        if (index == SIZES.length) {
            worker.post(() -> {
                String encoded = probeEncodedHdr();
                ui.post(() -> {
                    if (released) return;
                    log(encoded);
                    startChart();
                });
            });
            return;
        }
        int width = SIZES[index][0];
        int height = SIZES[index][1];
        int maxWidth = view.maxWidth;
        int maxHeight = view.maxHeight;
        logMemory("before-" + width + "x" + height);
        worker.post(() -> preparePhoto(width, height, maxWidth, maxHeight));
    }

    private void preparePhoto(int width, int height, int maxWidth, int maxHeight) {
        File jpeg = null;
        Bitmap decoded = null;
        String label = width + "x" + height;
        try {
            if (released) return;
            jpeg = File.createTempFile("lineup-photo-", ".jpg", activity.getCacheDir());
            long generateStart = System.nanoTime();
            Bitmap source = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888, false);
            try {
                paintPattern(source);
                if (released) return;
                try (FileOutputStream stream = new FileOutputStream(jpeg)) {
                    if (!source.compress(Bitmap.CompressFormat.JPEG, 90, stream)) {
                        throw new IOException("JPEG compression failed");
                    }
                }
            } finally {
                source.recycle();
            }
            double generateMs = ms(System.nanoTime() - generateStart);
            int sample = activity.getIntent().getBooleanExtra("sample", false) && width > 3840 ? 2 : 1;
            while ((maxWidth > 0 && width / sample > maxWidth)
                    || (maxHeight > 0 && height / sample > maxHeight)) sample *= 2;
            BitmapFactory.Options opts = new BitmapFactory.Options();
            opts.inPreferredConfig = activity.getIntent().getBooleanExtra("hardware", false)
                    ? Bitmap.Config.HARDWARE : Bitmap.Config.ARGB_8888;
            opts.inScaled = false;
            long wallStart;
            long cpuStart;
            for (;;) {
                if (released) return;
                opts.inSampleSize = sample;
                wallStart = System.nanoTime();
                cpuStart = Debug.threadCpuTimeNanos();
                try (InputStream stream = new FileInputStream(jpeg)) {
                    decoded = BitmapFactory.decodeStream(stream, null, opts);
                } catch (OutOfMemoryError error) {
                    if (sample >= 4) throw error;
                    postLog("PHOTO_DECODE_RETRY source=" + label + " sample=" + sample + " reason=oom");
                    sample *= 2;
                    continue;
                }
                break;
            }
            long cpu = Debug.threadCpuTimeNanos() - cpuStart;
            long wall = System.nanoTime() - wallStart;
            if (decoded == null) throw new IOException("BitmapFactory returned null");
            double cpuMs = cpuStart < 0 ? -1 : ms(cpu);
            String result = String.format(Locale.US, "PHOTO_DECODE source=%s jpeg_bytes=%d"
                            + " synthetic_and_encode_ms=%.2f file_cache=warm sample=%d decoded=%dx%d"
                            + " wall_ms=%.2f thread_cpu_ms=%.2f bitmap_bytes=%d config=%s color=%s",
                    label, jpeg.length(), generateMs, sample, decoded.getWidth(), decoded.getHeight(),
                    ms(wall), cpuMs, decoded.getAllocationByteCount(), decoded.getConfig(),
                    colorName(decoded.getColorSpace()));
            Bitmap ready = decoded;
            ui.post(() -> showPhoto(label, ready, result));
            decoded = null;
        } catch (IOException | OutOfMemoryError error) {
            ui.post(() -> {
                if (released) return;
                log("PHOTO_DECODE_ERROR source=" + label + " error=" + error);
                ++index;
                nextPhoto();
            });
        } finally {
            if (decoded != null) decoded.recycle();
            if (jpeg != null && !jpeg.delete()) postLog("PHOTO_CACHE_ERROR could not delete synthetic JPEG");
        }
    }

    private void paintPattern(Bitmap target) {
        Canvas c = new Canvas(target);
        Paint paint = new Paint();
        int width = target.getWidth();
        int height = target.getHeight();
        paint.setShader(new LinearGradient(0, 0, width, height, 0xff10204a, 0xffffb563,
                Shader.TileMode.CLAMP));
        c.drawRect(0, 0, width, height, paint);
        paint.setShader(null);
        int seed = width * 387;
        for (int y = 0; y < height && !released; y += 24) {
            for (int x = 0; x < width; x += 24) {
                seed = seed * 1664525 + 1013904223;
                paint.setColor(0x70000000 | ((seed >>> 8) & 0x00ffffff));
                c.drawRect(x, y, x + 23, y + 23, paint);
                paint.setColor(((x + y) & 8) == 0 ? 0xb0ffffff : 0xb0000000);
                c.drawRect(x, y, x + 3, y + 24, paint);
            }
        }
    }

    private void showPhoto(String label, Bitmap bitmap, String decodeLog) {
        if (released) {
            bitmap.recycle();
            return;
        }
        log(decodeLog);
        logMemory("decoded-" + label);
        pending = bitmap;
        frames = new FrameRun(label, periodNs);
        Choreographer.getInstance().postFrameCallback(animator);
    }

    private void animate(long timestamp) {
        if (released) return;
        FrameRun run = frames;
        if (pending != null) {
            run.startNs = timestamp;
            view.image = pending;
            pending = null;
        }
        long elapsed = timestamp - run.startNs;
        if (elapsed < WARM_NS + STEADY_NS) {
            if (elapsed >= WARM_NS) run.appFrame(timestamp);
            view.seconds = elapsed / 1_000_000_000.0;
            view.invalidate();
            Choreographer.getInstance().postFrameCallback(animator);
        } else {
            // FrameMetrics arrives asynchronously; leave the last frame on screen while it drains.
            ui.postDelayed(() -> endPhoto(run), 250);
        }
    }

    private void endPhoto(FrameRun run) {
        if (released) return;
        frames = null;
        run.report(this, view.hasWindowFocus());
        logMemory("resident-" + run.source);
        view.image = null;
        view.invalidate();
        ++index;
        ui.postDelayed(this::nextPhoto, 150);
    }

    private String probeEncodedHdr() {
        BitmapFactory.Options bounds = new BitmapFactory.Options();
        bounds.inJustDecodeBounds = true;
        try (InputStream stream = activity.getAssets().open(HDR_ASSET)) {
            BitmapFactory.decodeStream(stream, null, bounds);
        } catch (FileNotFoundException absent) {
            return "PHOTO_HDR_ENCODED fixture=absent platform_heif_decode=Android9+"
                    + " platform_ultra_hdr_gain_map=Android14+";
        } catch (IOException error) {
            return "PHOTO_HDR_ENCODED fixture=" + HDR_ASSET + " error=" + error;
        }
        BitmapFactory.Options opts = new BitmapFactory.Options();
        opts.inPreferredConfig = Bitmap.Config.RGBA_F16;
        opts.inPreferredColorSpace = ColorSpace.get(ColorSpace.Named.LINEAR_EXTENDED_SRGB);
        opts.inSampleSize = 1;
        while (Math.max(bounds.outWidth, bounds.outHeight) / opts.inSampleSize > 768) {
            opts.inSampleSize *= 2;
        }
        long start = System.nanoTime();
        Bitmap bitmap = null;
        String prefix = "PHOTO_HDR_ENCODED fixture=" + HDR_ASSET + " bounds=" + bounds.outWidth + "x"
                + bounds.outHeight + " mime=" + bounds.outMimeType + " source_color="
                + colorName(bounds.outColorSpace);
        try (InputStream stream = activity.getAssets().open(HDR_ASSET)) {
            bitmap = BitmapFactory.decodeStream(stream, null, opts);
            if (bitmap == null) return prefix + " decoded=false";
            String peak = "unavailable";
            if (bitmap.getConfig() == Bitmap.Config.RGBA_F16) {
                ShortBuffer pixels = ShortBuffer.allocate(bitmap.getByteCount() / Short.BYTES);
                bitmap.copyPixelsToBuffer(pixels);
                float max = 0;
                for (int y = 0; y < bitmap.getHeight(); ++y) {
                    int offset = y * (bitmap.getRowBytes() / Short.BYTES);
                    for (int x = 0; x < bitmap.getWidth(); ++x) {
                        for (int channel = 0; channel < 3; ++channel) {
                            max = Math.max(max, Half.toFloat(pixels.get(offset + 4 * x + channel)));
                        }
                    }
                }
                peak = String.format(Locale.US, "%.3f", max);
            }
            return prefix + String.format(Locale.US, " decoded=true sample=%d config=%s color=%s"
                            + " max_stored_rgb_half=%s decode_and_inspect_ms=%.2f",
                    opts.inSampleSize, bitmap.getConfig(), colorName(bitmap.getColorSpace()),
                    peak, ms(System.nanoTime() - start));
        } catch (IOException | OutOfMemoryError error) {
            return prefix + " error=" + error;
        } finally {
            if (bitmap != null) bitmap.recycle();
        }
    }

    private void startChart() {
        ColorSpace linear = ColorSpace.get(ColorSpace.Named.LINEAR_EXTENDED_SRGB);
        ColorSpace srgb = ColorSpace.get(ColorSpace.Named.SRGB);
        ColorSpace p3 = ColorSpace.get(ColorSpace.Named.DISPLAY_P3);
        long start = System.nanoTime();
        int[] clip = new int[LIGHT.length];
        int[] map = new int[LIGHT.length];
        float[] linearRgb = new float[3 * LIGHT.length];
        for (int i = 0; i < LIGHT.length; ++i) {
            float light = LIGHT[i];
            Arrays.fill(linearRgb, i * 3, i * 3 + 3, light);
            clip[i] = srgbCode(Math.min(1, light));
            // Reinhard with a white point of 4x reference white. Input and mapping are linear.
            map[i] = srgbCode(light * (1 + light / 16) / (1 + light));
        }
        Bitmap raw = halfRow(linear, linearRgb);
        Bitmap standard = halfRow(srgb, new float[]{1, 0.5f, 0.25f, 0.25f, 0.75f, 0.5f});
        Bitmap wide = halfRow(p3, new float[]{1, 0.5f, 0.25f, 0.25f, 0.75f, 0.5f});
        view.chart = new Bitmap[]{raw, grayRow(clip), grayRow(map), standard, wide};
        log(String.format(Locale.US, "PHOTO_HDR_CHART source_linear=%s stored=%s"
                        + " clip_expected_r8=%s reinhard_white4_expected_r8=%s chart_build_ms=%.2f"
                        + " gamut_comparison=%s,%s readback=window_buffer_not_panel_output",
                Arrays.toString(LIGHT), colorName(raw.getColorSpace()), Arrays.toString(clip),
                Arrays.toString(map), ms(System.nanoTime() - start), colorName(standard.getColorSpace()),
                colorName(wide.getColorSpace())));
        chartMode(0);
    }

    private static Bitmap halfRow(ColorSpace color, float[] channels) {
        Bitmap row = Bitmap.createBitmap(channels.length / 3, 1, Bitmap.Config.RGBA_F16, false, color);
        ShortBuffer data = ShortBuffer.allocate(row.getByteCount() / Short.BYTES);
        for (int i = 0; i < channels.length; i += 3) {
            data.put(Half.toHalf(channels[i]));
            data.put(Half.toHalf(channels[i + 1]));
            data.put(Half.toHalf(channels[i + 2]));
            data.put(Half.toHalf(1));
        }
        data.rewind();
        row.copyPixelsFromBuffer(data);
        return row;
    }

    private static Bitmap grayRow(int[] codes) {
        int[] pixels = new int[codes.length];
        for (int i = 0; i < codes.length; ++i) pixels[i] = Color.rgb(codes[i], codes[i], codes[i]);
        return Bitmap.createBitmap(pixels, codes.length, 1, Bitmap.Config.ARGB_8888);
    }

    private static int srgbCode(float linear) {
        double encoded = linear <= 0.0031308 ? 12.92 * linear
                : 1.055 * Math.pow(linear, 1.0 / 2.4) - 0.055;
        return (int) Math.round(255 * encoded);
    }

    private void chartMode(int mode) {
        if (released) return;
        if (mode == COLOR_MODES.length) {
            done();
            return;
        }
        window.setColorMode(COLOR_MODES[mode]);
        view.invalidate();
        ui.postDelayed(() -> readChart(mode, false), 350);
    }

    private void readChart(int mode, boolean f16) {
        if (released) return;
        int[] position = new int[2];
        view.getLocationInWindow(position);
        Rect area = new Rect(position[0], position[1], position[0] + view.getWidth(),
                position[1] + view.getHeight());
        Bitmap readback = f16 ? Bitmap.createBitmap(96, 60, Bitmap.Config.RGBA_F16, false,
                ColorSpace.get(ColorSpace.Named.LINEAR_EXTENDED_SRGB))
                : Bitmap.createBitmap(96, 60, Bitmap.Config.ARGB_8888);
        String label = "PHOTO_HDR_WINDOW requested=" + MODE_NAMES[mode]
                + " window_mode_attr=" + window.getColorMode() + " copy_config=" + readback.getConfig();
        try {
            PixelCopy.request(window, area, readback, result -> {
                try {
                    if (released) return;
                    String samples = "";
                    if (result == PixelCopy.SUCCESS) {
                        samples = f16 ? " raw_stored_r_half=" + halfReds(readback)
                                + " copy_color=" + colorName(readback.getColorSpace())
                                : " raw_r8=" + reds(readback, 6) + " clip_r8=" + reds(readback, 18)
                                + " mapped_r8=" + reds(readback, 30) + " srgb_rgb8=" + rgbPair(readback, 42)
                                + " p3_rgb8=" + rgbPair(readback, 54);
                    }
                    log(label + " pixelcopy=" + result + samples);
                } finally {
                    readback.recycle();
                }
                nextChartCopy(mode, f16);
            }, ui);
        } catch (IllegalArgumentException error) {
            readback.recycle();
            log(label + " pixelcopy_error=" + error);
            nextChartCopy(mode, f16);
        }
    }

    private void nextChartCopy(int mode, boolean f16) {
        if (f16) chartMode(mode + 1);
        else readChart(mode, true);
    }

    private static String halfReds(Bitmap b) {
        ShortBuffer data = ShortBuffer.allocate(b.getByteCount() / Short.BYTES);
        b.copyPixelsToBuffer(data);
        float[] reds = new float[LIGHT.length];
        int row = 6 * (b.getRowBytes() / Short.BYTES);
        for (int i = 0; i < reds.length; ++i) {
            int x = (2 * i + 1) * b.getWidth() / (2 * reds.length);
            reds[i] = Half.toFloat(data.get(row + 4 * x));
        }
        return Arrays.toString(reds);
    }

    private static String reds(Bitmap b, int y) {
        int[] reds = new int[LIGHT.length];
        for (int i = 0; i < reds.length; ++i) {
            reds[i] = Color.red(b.getPixel((2 * i + 1) * b.getWidth() / (2 * reds.length), y));
        }
        return Arrays.toString(reds);
    }

    private static String rgbPair(Bitmap b, int y) {
        return String.format(Locale.US, "%06x,%06x", b.getPixel(24, y) & 0xffffff,
                b.getPixel(72, y) & 0xffffff);
    }

    private void logMemory(String phase) {
        Debug.MemoryInfo mem = new Debug.MemoryInfo();
        Debug.getMemoryInfo(mem);
        Runtime rt = Runtime.getRuntime();
        log(String.format(Locale.US, "PHOTO_MEMORY phase=%s pss_kib=%d dalvik_pss_kib=%d"
                        + " native_pss_kib=%d graphics_kib=%s native_heap_alloc_kib=%d"
                        + " java_heap_used_kib=%d java_heap_max_kib=%d",
                phase, mem.getTotalPss(), mem.dalvikPss, mem.nativePss,
                mem.getMemoryStat("summary.graphics"), Debug.getNativeHeapAllocatedSize() / 1024,
                (rt.totalMemory() - rt.freeMemory()) / 1024, rt.maxMemory() / 1024));
    }

    private void log(String message) {
        activity.log(message);
    }

    private void postLog(String message) {
        ui.post(() -> {
            if (!released) log(message);
        });
    }

    private static double ms(long nanos) {
        return nanos / 1_000_000.0;
    }

    private static String colorName(ColorSpace color) {
        return color == null ? "unknown" : color.getName();
    }

    private final class PhotoView extends View {
        private final Paint smooth = new Paint(Paint.FILTER_BITMAP_FLAG);
        private final RectF dest = new RectF();
        Bitmap image;
        Bitmap[] chart;
        double seconds;
        boolean hardware;
        int maxWidth;
        int maxHeight;

        PhotoView() {
            super(PhotoProbe.this.activity);
        }

        @Override
        protected void onDraw(Canvas canvas) {
            if (!initialized) {
                initialized = true;
                hardware = canvas.isHardwareAccelerated();
                maxWidth = canvas.getMaximumBitmapWidth();
                maxHeight = canvas.getMaximumBitmapHeight();
                ui.post(PhotoProbe.this::initialize);
            }
            int w = getWidth();
            int h = getHeight();
            if (chart != null) {
                for (int row = 0; row < chart.length; ++row) {
                    dest.set(0, row * h / chart.length, w, (row + 1) * h / chart.length);
                    canvas.drawBitmap(chart[row], null, dest, null);
                }
            } else if (image != null) {
                float scale = Math.max(w / (float) image.getWidth(), h / (float) image.getHeight())
                        * (float) (1.55 - 0.55 * Math.cos(seconds * 1.45));
                float iw = image.getWidth() * scale;
                float ih = image.getHeight() * scale;
                float x = (w - iw) * (float) (0.5 + 0.48 * Math.sin(seconds * 2.15));
                float y = (h - ih) * (float) (0.5 + 0.48 * Math.sin(seconds * 1.71 + 0.4));
                dest.set(x, y, x + iw, y + ih);
                canvas.drawBitmap(image, null, dest, smooth);
            } else {
                canvas.drawColor(Color.BLACK);
            }
        }
    }

    private static final class FrameRun {
        final String source;
        final long periodNs;
        final Samples totals = new Samples();
        final Samples windowGaps = new Samples();
        final Samples appGaps = new Samples();
        volatile long startNs;
        long lastWindow;
        long lastApp;
        long firstNs = -1;
        long firstSyncNs = -1;
        long firstCommandNs = -1;
        long firstSwapNs = -1;
        long worstWarmNs;
        int warmReports;
        int windowReports;
        int droppedReports;
        int firstDrawReports;
        int delayedUi;
        int overBudget;
        int missedWindow;
        int missedApp;

        FrameRun(String source, long periodNs) {
            this.source = source;
            this.periodNs = periodNs;
        }

        void appFrame(long vsync) {
            if (lastApp != 0) {
                long gap = vsync - lastApp;
                appGaps.add(gap);
                missedApp += missed(gap);
            }
            lastApp = vsync;
        }

        synchronized void windowFrame(FrameMetrics m, int dropped) {
            long start = startNs;
            long vsync = m.getMetric(FrameMetrics.VSYNC_TIMESTAMP);
            long elapsed = vsync - start;
            if (start == 0 || elapsed < 0 || elapsed >= WARM_NS + STEADY_NS) return;
            long total = m.getMetric(FrameMetrics.TOTAL_DURATION);
            if (total < 0) return;
            if (elapsed < WARM_NS) {
                if (warmReports++ == 0) {
                    firstNs = total;
                    firstSyncNs = m.getMetric(FrameMetrics.SYNC_DURATION);
                    firstCommandNs = m.getMetric(FrameMetrics.COMMAND_ISSUE_DURATION);
                    firstSwapNs = m.getMetric(FrameMetrics.SWAP_BUFFERS_DURATION);
                }
                worstWarmNs = Math.max(worstWarmNs, total);
                return;
            }
            ++windowReports;
            droppedReports += dropped;
            if (m.getMetric(FrameMetrics.FIRST_DRAW_FRAME) == 1) ++firstDrawReports;
            long intended = m.getMetric(FrameMetrics.INTENDED_VSYNC_TIMESTAMP);
            if (intended > 0 && vsync > intended) ++delayedUi;
            if (periodNs > 0 && total > periodNs) ++overBudget;
            totals.add(total);
            if (lastWindow != 0 && vsync > lastWindow) {
                long gap = vsync - lastWindow;
                windowGaps.add(gap);
                missedWindow += missed(gap);
            }
            lastWindow = vsync;
        }

        private int missed(long gap) {
            return periodNs > 0 ? (int) Math.max(0, Math.round((double) gap / periodNs) - 1) : 0;
        }

        synchronized void report(PhotoProbe probe, boolean focused) {
            probe.log(String.format(Locale.US, "PHOTO_WARM source=%s window_reports=%d"
                            + " first_total_ms=%.3f first_sync_ms=%.3f first_command_ms=%.3f"
                            + " first_swap_ms=%.3f worst_total_ms=%.3f",
                    source, warmReports, availableMs(firstNs), availableMs(firstSyncNs),
                    availableMs(firstCommandNs), availableMs(firstSwapNs),
                    warmReports == 0 ? -1 : ms(worstWarmNs)));
            probe.log(String.format(Locale.US, "PHOTO_FRAMES source=%s steady_ms=%.0f"
                            + " budget_ms=%.3f focus=%b window_reports=%d metrics_dropped=%d"
                            + " first_draw=%d delayed_ui=%d over_budget=%d app_callbacks=%d"
                            + " window_vsync_misses_est=%d app_vsync_misses_est=%d",
                    source, ms(STEADY_NS), periodNs == 0 ? -1 : ms(periodNs), focused, windowReports,
                    droppedReports, firstDrawReports, delayedUi, overBudget,
                    lastApp == 0 ? 0 : appGaps.count + 1, missedWindow, missedApp));
            probe.log("PHOTO_TIMES source=" + source + " ms_p50_p95_p99_max"
                    + " window_total=" + totals.summary() + " window_vsync_gap=" + windowGaps.summary()
                    + " app_vsync_gap=" + appGaps.summary());
        }

        private static double availableMs(long nanos) {
            return nanos < 0 ? -1 : ms(nanos);
        }
    }

    private static final class Samples {
        // Bounded 5-second run; grows only if the display runs above 120 Hz.
        private long[] values = new long[600];
        int count;

        void add(long value) {
            if (count == values.length) values = Arrays.copyOf(values, values.length * 2);
            values[count++] = value;
        }

        String summary() {
            if (count == 0) return "unavailable";
            Arrays.sort(values, 0, count);
            return String.format(Locale.US, "%.3f,%.3f,%.3f,%.3f", percentile(0.50),
                    percentile(0.95), percentile(0.99), ms(values[count - 1]));
        }

        private double percentile(double p) {
            return ms(values[(int) Math.ceil(p * count) - 1]);
        }
    }
}

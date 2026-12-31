package org.lineup.tv;

import android.content.Context;
import android.net.Uri;
import android.os.Handler;
import android.os.Process;
import android.os.SystemClock;
import android.util.Log;
import android.view.Display;
import androidx.media3.common.C;
import androidx.media3.common.Format;
import androidx.media3.common.MediaItem;
import androidx.media3.common.MimeTypes;
import androidx.media3.common.Timeline;
import androidx.media3.common.TrackGroup;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.common.util.Util;
import androidx.media3.database.StandaloneDatabaseProvider;
import androidx.media3.datasource.DataSource;
import androidx.media3.datasource.DataSpec;
import androidx.media3.datasource.DefaultHttpDataSource;
import androidx.media3.datasource.FileDataSource;
import androidx.media3.datasource.HttpDataSource;
import androidx.media3.datasource.TransferListener;
import androidx.media3.datasource.cache.Cache;
import androidx.media3.datasource.cache.CacheDataSource;
import androidx.media3.datasource.cache.ContentMetadata;
import androidx.media3.datasource.cache.ContentMetadataMutations;
import androidx.media3.datasource.cache.SimpleCache;
import androidx.media3.exoplayer.SeekParameters;
import androidx.media3.exoplayer.source.FilteringMediaSource;
import androidx.media3.exoplayer.source.ForwardingTimeline;
import androidx.media3.exoplayer.source.MediaPeriod;
import androidx.media3.exoplayer.source.MediaSource;
import androidx.media3.exoplayer.source.MergingMediaSource;
import androidx.media3.exoplayer.source.ProgressiveMediaSource;
import androidx.media3.exoplayer.source.SingleSampleMediaSource;
import androidx.media3.exoplayer.source.TrackGroupArray;
import androidx.media3.exoplayer.source.WrappingMediaSource;
import androidx.media3.exoplayer.upstream.Allocator;
import androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy;
import com.google.common.collect.ImmutableSet;
import java.io.File;
import java.io.IOException;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Consumer;
import org.json.JSONArray;
import org.json.JSONObject;

/** A bounded byte cache shared by players in this process. No index I/O on the UI thread. */
@UnstableApi
final class PlaybackCache {
    private static final String TAG = "LineUpHttp";
    // No credentials or caller-supplied transport headers. Range and encoding are loader-owned.
    private static final String[] HTTP_HEADERS = {"User-Agent", "Referer", "Origin", "Accept", "Accept-Language"};
    private static final ExecutorService DISK = Executors.newSingleThreadExecutor(job ->
            new Thread(() -> {
                Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND);
                job.run();
            }, "lineup-media-cache"));
    // Owned by DISK. Closing the last owner happens after it releases its player.
    private static SimpleCache store;
    private static CacheBudget budget;
    private static CacheCatalog catalog;
    private static StandaloneDatabaseProvider database;
    private static int owners;
    private static long hits, misses;
    private static final ExecutorService EXPORT = Executors.newSingleThreadExecutor(job ->
            new Thread(() -> {
                Process.setThreadPriority(Process.THREAD_PRIORITY_BACKGROUND);
                job.run();
            }, "lineup-cache-export"));
    private static final AtomicBoolean EXPORTING = new AtomicBoolean();
    private static boolean sweptExports;

    private static final DefaultLoadErrorHandlingPolicy LOAD_POLICY = new DefaultLoadErrorHandlingPolicy() {
        @Override public long getRetryDelayMsFor(LoadErrorInfo info) {
            // Only the engine can renew a stale URL. Never loop on a denial or rate limit.
            return httpAction(httpFailure(info.exception)) == MediaHttpPolicy.Action.DEFAULT
                    ? super.getRetryDelayMsFor(info) : C.TIME_UNSET;
        }
    };

    private final Context app;
    private final Handler main;
    private Consumer<JSONObject> reporter;
    private boolean reportAudio, released;
    private JSONObject previousReport;
    private final Runnable reportTick = this::scheduleReport;

    PlaybackCache(Context context, Handler main) {
        this.main = main;
        app = context.getApplicationContext();
        DISK.execute(() -> {
            if (owners++ != 0) return;
            File files = app.getFilesDir();
            File directory = new File(files, "playback-cache");
            if (!sweptExports) {
                CacheExport.sweep(app.getCacheDir());
                sweptExports = true;
            }
            database = new StandaloneDatabaseProvider(app);
            CacheBudget policy = new CacheBudget(files);
            SimpleCache opened = new SimpleCache(directory, policy, database);
            try {
                opened.checkInitialization();
                ContentMetadataMutations forgetRedirect =
                        ContentMetadataMutations.setRedirectedUri(new ContentMetadataMutations(), null);
                for (String key : opened.getKeys()) {
                    if (ContentMetadata.getRedirectedUri(opened.getContentMetadata(key)) != null) {
                        opened.applyContentMetadataMutations(key, forgetRedirect);
                    }
                }
                synchronized (opened) { policy.refresh(opened, true); }
                store = opened;
                budget = policy;
                catalog = new CacheCatalog(opened, policy);
            } catch (Cache.CacheException unusableCache) {
                opened.release();
                policy.close();
            }
        });
    }

    void release() {
        if (released) return;
        released = true;
        reporter = null;
        main.removeCallbacks(reportTick);
        DISK.execute(() -> {
            if (--owners != 0) return;
            if (store != null) {
                synchronized (store) {
                    store.release();
                    budget.close();
                }
                store = null;
                budget = null;
                catalog = null;
            }
            if (database != null) {
                database.close();
                database = null;
            }
        });
    }

    void setReporter(boolean audioOnly, Consumer<JSONObject> done) {
        if (released) return;
        reportAudio = audioOnly;
        reporter = done;
        previousReport = null;
        scheduleReport();
    }

    private void scheduleReport() {
        main.removeCallbacks(reportTick);
        Consumer<JSONObject> destination = reporter;
        if (released || destination == null) return;
        boolean audio = reportAudio;
        DISK.execute(() -> {
            JSONObject report = cacheReport(audio);
            main.post(() -> deliverReport(destination, audio, report));
        });
        main.postDelayed(reportTick, 2_000);
    }

    private static JSONObject cacheReport(boolean audio) {
        return catalog == null
                ? Engine.json("op", "cache_report", "cache", Engine.json("reason", "Media cache unavailable"),
                        "cache_coverage", new JSONObject(), "cache_downloads", new JSONObject())
                : catalog.report(audio, hits, misses);
    }

    private void deliverReport(Consumer<JSONObject> destination, boolean audio, JSONObject report) {
        if (released || destination == null || reporter != destination || reportAudio != audio) return;
        if (previousReport != null && previousReport.opt("cache_coverage") == report.opt("cache_coverage")
                && previousReport.opt("cache_downloads") == report.opt("cache_downloads")
                && previousReport.optJSONObject("cache").toString().equals(report.optJSONObject("cache").toString())) return;
        previousReport = report;
        destination.accept(report);
    }

    void configure(int percent, long gib) {
        DISK.execute(() -> {
            if (store != null) {
                synchronized (store) { budget.configure(store, percent, gib); }
            }
            main.post(reportTick);
        });
    }

    void clear(Runnable done) {
        boolean audio = reportAudio;
        Consumer<JSONObject> destination = reporter;
        DISK.execute(() -> {
            if (store != null) {
                synchronized (store) { budget.clear(store); }
            }
            hits = misses = 0;
            JSONObject report = destination == null ? null : cacheReport(audio);
            main.post(() -> {
                deliverReport(destination, audio, report);
                done.run();
            });
        });
    }

    void export(JSONObject command, Consumer<JSONObject> done) {
        String mode = command.optString("mode"), id = command.optString("id");
        if (!validId(id) || !("media".equals(mode) || "audio".equals(mode))) {
            done.accept(Engine.json("status", 400, "error", "Invalid download selection"));
            return;
        }
        if (!EXPORTING.compareAndSet(false, true)) {
            done.accept(Engine.json("status", 503, "error", "Media cache is busy"));
            return;
        }
        DISK.execute(() -> {
            CacheCatalog.Lease lease = catalog == null ? null : catalog.lease(id, "audio".equals(mode));
            if (lease == null) {
                EXPORTING.set(false);
                JSONObject failure = catalog == null ? Engine.json("status", 503, "error", "Media cache unavailable")
                        : Engine.json("status", 409, "error", "No complete cached media available for this selection");
                main.post(() -> done.accept(failure));
                return;
            }
            EXPORT.execute(() -> {
                JSONObject result;
                try (CacheCatalog.Lease selected = lease) {
                    result = CacheExport.prepare(app.getCacheDir(), selected);
                } finally {
                    EXPORTING.set(false);
                }
                JSONObject body = result;
                main.post(() -> {
                    String path = body.optString("path");
                    if (!path.isEmpty()) main.postDelayed(() -> new File(path).delete(), 120_000);
                    done.accept(body);
                });
            });
        });
    }

    void prepare(String key, String id, boolean audioOnly, boolean requireSdr, long defaultMs,
                 boolean alignQueued, Display preparedDisplay, boolean tunnelAllowed,
                 boolean preferFps, int maxHeight, SponsorRanges.Policy sponsorPolicy,
                 JSONObject media, Consumer<Result> done) {
        DISK.execute(() -> {
            Result result = build(key, id, audioOnly, requireSdr, defaultMs, alignQueued,
                    preparedDisplay, tunnelAllowed, preferFps, maxHeight, sponsorPolicy, media);
            if (result.cacheable()) {
                if (result.cached) hits++;
                else misses++;
            }
            main.post(() -> done.accept(result));
        });
    }

    void check(Result result, Consumer<Boolean> done) {
        DISK.execute(() -> {
            boolean cached = result.fullyCached();
            main.post(() -> done.accept(cached));
        });
    }

    static Result live(String slot, JSONObject media, boolean youtube, SponsorRanges.Policy sponsorPolicy) {
        MediaSource source = LiveMedia.source(slot, media, youtube);
        if (source == null) return new Result("source_unavailable", "No playable live media source was found");
        return new Result(source, null, null, new JSONArray(), media, false, media.optDouble("fps", 0),
                new SponsorRanges(null, sponsorPolicy), false, false);
    }

    private Result build(String key, String id, boolean audioOnly, boolean requireSdr,
                         long defaultMs, boolean alignQueued, Display preparedDisplay,
                         boolean tunnelAllowed, boolean preferFps, int maxHeight,
                         SponsorRanges.Policy sponsorPolicy, JSONObject media) {
        boolean immich = media.optBoolean("immich");
        if (immich) id = "";
        Track video = immich ? internalVideo(media.optString("video"))
                : track(media.optString("video"), id, "video", representation(media, "video"));
        Track audio = track(media.optString("audio"), id, "audio", representation(media, "audio"));
        // A muxed stream has one byte representation, irrespective of render mode.
        if (audio != null && video != null && audio.uri.equals(video.uri)) audio = null;
        if (catalog != null && video != null && video.cacheKey != null) {
            catalog.remember(video.cacheKey, media.optInt("height"), media.optDouble("fps", 0), audio == null);
        }
        Track primary = audioOnly && audio != null ? audio : video;
        Track secondary = audioOnly ? null : audio;
        JSONObject fallback = media.optJSONObject("_fallbackError");
        boolean cacheOnly = fallback != null;
        PreparedHdr prepared = !audioOnly && !requireSdr && preparedDisplay != null
                && video != null && video.remote() && secondary != null && (!cacheOnly || secondary.complete())
                ? PreparedHdr.find(app, preparedDisplay, tunnelAllowed, id, Engine.ms(media.optDouble("duration", 0)))
                : null;
        if (prepared != null && (maxHeight > 0 || preferFps)) {
            // Do not discard the only playable track when the resolved video is not cached.
            boolean hasResolvedVideo = !cacheOnly || video.complete();
            int minimumHeight = 0;
            double minimumFps = 0.0;
            if (hasResolvedVideo) {
                if (maxHeight > 0) {
                    minimumHeight = media.optInt("height");
                } else {
                    double selectedFps = media.optDouble("fps", 30.0);
                    minimumFps = selectedFps > 0.0 ? selectedFps : 30.0;
                }
            }
            if (!prepared.matchesPolicy(maxHeight, minimumHeight, minimumFps)) prepared = null;
        }
        if (prepared != null) {
            primary = new Track(prepared.uri, null);
            Log.i(TAG, "prepared-video slot=" + key);
        }
        boolean cached = fullyCached(primary, secondary, prepared != null);
        if (cacheOnly && !cached) {
            JSONObject alternate = media.optJSONObject("_alternate");
            if (alternate != null) return build(key, id, audioOnly, requireSdr, defaultMs, alignQueued,
                    preparedDisplay, tunnelAllowed, preferFps, maxHeight, sponsorPolicy, alternate);
            String code = Resolver.failureCode(fallback);
            if ("offline".equals(code)) {
                return new Result("offline_cache_miss", requireSdr ? fallback.optString("error")
                        : "This item is not completely cached for offline playback");
            }
            return new Result(code, fallback.optString("error"));
        }
        if (primary == null) return new Result("source_unavailable", "No playable media source was found");
        JSONObject headers = media.optJSONObject("headers");
        JSONObject primaryHeaders = media.optJSONObject(primary == audio ? "audioHeaders" : "videoHeaders");
        MediaSource first = progressive(key, primary == audio ? "audio" : secondary == null ? "muxed" : "video",
                primary, headers, primaryHeaders, cacheOnly);
        ArrayList<MediaSource> sources = new ArrayList<>();
        if (secondary == null) {
            sources.add(first);
        } else {
            sources.add(new FilteringMediaSource(first, ImmutableSet.of(C.TRACK_TYPE_VIDEO, C.TRACK_TYPE_TEXT)));
            sources.add(new FilteringMediaSource(
                    progressive(key, "audio", secondary, headers, media.optJSONObject("audioHeaders"), cacheOnly),
                    C.TRACK_TYPE_AUDIO));
        }

        JSONArray subtitles = new JSONArray();
        JSONArray listed = media.optJSONArray("subtitles");
        HashSet<String> trackIds = new HashSet<>();
        for (int i = 0; listed != null && i < listed.length(); i++) {
            JSONObject row = listed.optJSONObject(i);
            if (row == null) continue;
            String language = row.optString("language");
            String label = row.optString("label");
            String trackId = row.optString("id", language);
            String mime = row.optString("mime", MimeTypes.TEXT_VTT);
            if (language.isEmpty() || !MimeTypes.TEXT_VTT.equals(mime)) continue;
            Track text = track(row.optString("url"), id, "caption", row.optString("cacheId", language));
            if (text == null || (cacheOnly && text.remote() && !text.complete())
                    || !trackIds.add(trackId)) continue;
            MediaItem.SubtitleConfiguration.Builder caption = new MediaItem.SubtitleConfiguration.Builder(text.uri)
                    .setMimeType(mime).setLanguage(language).setId(trackId).setRoleFlags(C.ROLE_FLAG_CAPTION);
            if (!label.isEmpty()) caption.setLabel(label);
            // Captions are an optional lazy track. A missing caption must not terminate A/V playback.
            sources.add(new SingleSampleMediaSource.Factory(
                    dataSource(text, headers, row.optJSONObject("headers"), cacheOnly, null, null, null))
                    .setLoadErrorHandlingPolicy(new DefaultLoadErrorHandlingPolicy(1))
                    .setTreatLoadErrorsAsEndOfStream(true)
                    .createMediaSource(caption.build(), C.TIME_UNSET));
            subtitles.put(Engine.json("id", trackId, "language", language, "label", label));
        }
        // Split streams may have different timestamps and a slightly different tail. Optional
        // caption timelines have unset duration and do not clip the A/V timeline.
        MediaSource source = sources.size() == 1 ? first
                : new MergingMediaSource(true, secondary != null, sources.toArray(new MediaSource[0]));
        SponsorRanges sponsor = new SponsorRanges(media.optJSONArray("segments"), sponsorPolicy);
        boolean segmentsPending = media.optBoolean("segmentsPending");
        double fps = prepared == null ? media.optDouble("fps", 0) : prepared.fps;
        if (requireSdr || defaultMs > 0 || sponsor.hasMarkers() || segmentsPending) {
            source = new DefaultStartSource(source, defaultMs, fps, sponsor,
                    prepared == null && alignQueued && defaultMs > 0, requireSdr);
        }
        return new Result(source, primary, secondary, subtitles, media, cached, fps, sponsor,
                defaultMs > 0 || sponsor.hasOpeningRange() || segmentsPending, prepared != null);
    }

    private static MediaSource progressive(String key, String kind, Track track, JSONObject headers,
                                            JSONObject trackHeaders, boolean cacheOnly) {
        String audioRange = "audio".equals(kind) && !cacheOnly ? initialAudioRange(track.uri) : null;
        return new ProgressiveMediaSource.Factory(
                dataSource(track, headers, trackHeaders, cacheOnly, key, kind, audioRange))
                // 512 KiB at 128 kbps lets separate YouTube audio run ~33 s ahead before
                // Media3 rechecks demand. Poll sooner without opening any additional requests.
                .setContinueLoadingCheckIntervalBytes((audioRange == null ? 512 : 128) * 1024)
                .setLoadErrorHandlingPolicy(LOAD_POLICY)
                .createMediaSource(new MediaItem.Builder().setMediaId(key).setUri(track.uri).build());
    }

    private static String initialAudioRange(Uri uri) {
        String host = uri.getHost();
        return "https".equals(uri.getScheme()) && host != null
                && (host.equals("googlevideo.com") || host.endsWith(".googlevideo.com"))
                && "/videoplayback".equals(uri.getPath())
                ? MediaHttpPolicy.initialAudioHeader(uri.getQueryParameter("clen")) : null;
    }

    private static DataSource.Factory dataSource(Track track, JSONObject headers, JSONObject trackHeaders,
                                                  boolean cacheOnly, String slot, String kind, String audioRange) {
        if (!track.remote()) return FileDataSource::new;
        SimpleCache cache = store;
        CacheBudget policy = budget;
        CacheDataSource.Factory factory = cache == null || track.cacheKey == null ? null
                : new CacheDataSource.Factory().setCache(cache).setCacheKeyFactory(spec -> track.cacheKey);
        if (cacheOnly) return factory.setCacheWriteDataSinkFactory(null);
        boolean separateAudio = "audio".equals(kind);
        boolean networkAudio = separateAudio && "https".equals(track.uri.getScheme());
        DefaultHttpDataSource.Factory http = http(headers, trackHeaders, networkAudio);
        String label = slot == null ? null : " slot=" + slot + " track=" + kind;
        int sampleBytes = separateAudio ? 32 * 1024 : 256 * 1024;
        DataSource.Factory upstream = label == null ? http
                : () -> new MediaHttpSource(http.createDataSource(), false, label, sampleBytes, audioRange);
        if (factory == null) return upstream;
        factory.setCacheWriteDataSinkFactory(() -> policy.sink(cache))
                // CacheDataSource persists getUri() if it differs from the original DataSpec.
                .setUpstreamDataSourceFactory(
                        () -> new MediaHttpSource(http.createDataSource(), true, label, sampleBytes, audioRange))
                .setFlags(CacheDataSource.FLAG_IGNORE_CACHE_ON_ERROR);
        return () -> {
            boolean enabled;
            synchronized (cache) { enabled = policy.enabled(); }
            return enabled ? factory.createDataSource() : upstream.createDataSource();
        };
    }

    /** Time upstream calls only, outside the extractor and the cache read/write paths. */
    private static final class MediaHttpSource implements DataSource {
        private static final long SLOW_READ_MS = 1_000;
        private static final long LONG_GAP_MS = 15_000;
        private final DefaultHttpDataSource source;
        private final boolean originalUri;
        private final String label;
        private final int sampleBytes;
        private String audioRange;
        private DataSpec spec;
        private long opened, lastRead, firstByte, readMs, bytes;
        private boolean sampling;

        MediaHttpSource(DefaultHttpDataSource source, boolean originalUri, String label, int sampleBytes,
                        String audioRange) {
            this.source = source;
            this.originalUri = originalUri;
            this.label = label;
            this.sampleBytes = sampleBytes;
            this.audioRange = audioRange;
        }

        @Override public long open(DataSpec spec) throws IOException {
            this.spec = spec;
            if (label == null) return source.open(spec);
            long start = SystemClock.elapsedRealtime();
            boolean bounded = audioRange != null && spec.position == 0 && spec.length == C.LENGTH_UNSET;
            long length;
            try {
                length = bounded ? openAudio(spec) : source.open(spec);
            } catch (HttpDataSource.HttpDataSourceException error) {
                Log.w(TAG, "get-open" + label + range() + " status=" + httpStatus(error)
                        + " code=" + error.reason + " bounded=" + (bounded && audioRange != null)
                        + " open_ms=" + (SystemClock.elapsedRealtime() - start));
                throw error;
            }
            lastRead = opened = SystemClock.elapsedRealtime();
            firstByte = -1;
            readMs = bytes = 0;
            sampling = true;
            Log.i(TAG, "get-open" + label + range() + " status=" + source.getResponseCode()
                    + " bounded=" + (bounded && audioRange != null) + " open_ms=" + (opened - start));
            return length;
        }

        private long openAudio(DataSpec spec) throws HttpDataSource.HttpDataSourceException {
            // Leave DataSpec.length unset. If the origin ignores Range (200), Media3
            // still derives the real length from its response, not the declared clen.
            source.setRequestProperty("Range", audioRange);
            long length;
            try {
                length = source.open(spec);
            } finally {
                source.clearRequestProperty("Range");
            }
            int status = source.getResponseCode();
            if (!MediaHttpPolicy.retryUnbounded(status, length,
                    status == 206 ? source.getResponseHeaders().get("Content-Range") : null)) {
                return length;
            }
            // Do not hand a partial response to CacheDataSource as the full resource.
            // A rejected HTTP request throws above; only a successful partial 206 gets
            // the normal unbounded GET, once, on this source.
            audioRange = null;
            source.close();
            return source.open(spec);
        }

        @Override public int read(byte[] b, int offset, int count) throws IOException {
            if (label == null || count == 0) return source.read(b, offset, count);
            long start = SystemClock.elapsedRealtime();
            int read;
            try {
                read = source.read(b, offset, count);
            } catch (HttpDataSource.HttpDataSourceException error) {
                readFinished(start, 0, error);
                throw error;
            }
            readFinished(start, read, null);
            return read;
        }

        private void readFinished(long start, int read, HttpDataSource.HttpDataSourceException error) {
            long end = SystemClock.elapsedRealtime();
            long callMs = end - start, gapMs = start - lastRead;
            lastRead = end;
            if (error != null || callMs >= SLOW_READ_MS || gapMs >= LONG_GAP_MS) {
                // A long gap can be normal loader throttling, not a blocking socket read.
                Log.i(TAG, "get-read" + label + range() + " read_offset=" + (spec.position + bytes)
                        + " bytes=" + read + " read_ms=" + callMs + " outside_read_ms=" + gapMs
                        + " code=" + (error == null ? 0 : error.reason));
            }
            if (sampling) {
                readMs += callMs;
                if (read > 0 && bytes == 0) firstByte = end - opened;
            }
            if (read > 0) bytes += read;
            if (sampling && bytes >= sampleBytes) body("sample", end);
        }

        private void body(String stage, long end) {
            sampling = false;
            Log.i(TAG, "get-body" + label + " range_start=" + spec.position + " stage=" + stage
                    + " bytes=" + bytes + " first_body_ms=" + firstByte + " read_ms=" + readMs
                    + " outside_read_ms=" + (end - opened - readMs));
        }

        private String range() { return " range_start=" + spec.position + " range_length=" + spec.length; }

        @Override public Uri getUri() { return originalUri && spec != null ? spec.uri : source.getUri(); }
        @Override public Map<String, List<String>> getResponseHeaders() { return source.getResponseHeaders(); }
        @Override public void addTransferListener(TransferListener listener) { source.addTransferListener(listener); }
        @Override public void close() throws IOException {
            if (sampling) body("close", SystemClock.elapsedRealtime());
            try {
                source.close();
            } finally {
                spec = null;
            }
        }
    }

    static Map<String, String> requestHeaders(JSONObject headers, JSONObject trackHeaders) {
        HashMap<String, String> properties = new HashMap<>();
        for (String name : HTTP_HEADERS) {
            String value = header(trackHeaders, name);
            if (value == null) value = header(headers, name);
            if (value != null) properties.put(name, value);
        }
        properties.putIfAbsent("User-Agent", "LineUp");
        return properties;
    }

    private static DefaultHttpDataSource.Factory http(JSONObject headers, JSONObject trackHeaders,
                                                       boolean networkAudio) {
        // Media3 already resumes VOD loads promptly after their first read failure. Limit
        // how long a blocked audio read can delay that retry; leave video's budget alone.
        return new DefaultHttpDataSource.Factory().setDefaultRequestProperties(requestHeaders(headers, trackHeaders))
                .setConnectTimeoutMs(8_000).setReadTimeoutMs(networkAudio ? 5_000 : 12_000);
    }

    private static String header(JSONObject headers, String name) {
        Object candidate = headers == null ? null : headers.opt(name);
        if (!(candidate instanceof String)) return null;
        String value = (String) candidate;
        if (value.isEmpty() || value.length() > 2048) return null;
        for (int i = 0; i < value.length(); i++) {
            char c = value.charAt(i);
            if (c < 32 || c > 126) return null;
        }
        return value;
    }

    private static String representation(JSONObject media, String type) {
        return media.optString(type + "CacheId", media.optString(type + "Format"));
    }

    static native boolean validId(String id);

    private static native String nativeKey(String id, String type, String representation);

    private static Track internalVideo(String path) {
        Uri uri = Uri.parse(path);
        return "http".equals(uri.getScheme()) && "127.0.0.1".equals(uri.getHost())
                && uri.getPort() > 0 && uri.getUserInfo() == null ? new Track(uri, null) : null;
    }

    private static Track track(String path, String id, String type, String representation) {
        if (path.isEmpty()) return null;
        Uri uri = Uri.parse(path);
        if (uri.getScheme() == null && path.startsWith("/")) uri = Uri.fromFile(new File(path));
        if ("file".equals(uri.getScheme())) return new Track(uri, null);
        if (!"https".equals(uri.getScheme()) || uri.getHost() == null) return null;
        return new Track(uri, nativeKey(id, type, representation));
    }

    private static boolean fullyCached(Track primary, Track secondary, boolean prepared) {
        if (prepared) return secondary.complete();
        return primary != null && primary.complete() && (secondary == null || secondary.complete());
    }

    static HttpDataSource.HttpDataSourceException httpFailure(Throwable error) {
        for (; error != null; error = error.getCause()) {
            if (error instanceof HttpDataSource.HttpDataSourceException) return (HttpDataSource.HttpDataSourceException) error;
        }
        return null;
    }

    static int httpStatus(HttpDataSource.HttpDataSourceException error) {
        return error instanceof HttpDataSource.InvalidResponseCodeException
                ? ((HttpDataSource.InvalidResponseCodeException) error).responseCode : 0;
    }

    static MediaHttpPolicy.Action httpAction(HttpDataSource.HttpDataSourceException error) {
        if (!(error instanceof HttpDataSource.InvalidResponseCodeException)) return MediaHttpPolicy.Action.DEFAULT;
        HttpDataSource.InvalidResponseCodeException response = (HttpDataSource.InvalidResponseCodeException) error;
        return MediaHttpPolicy.onFailure(response.responseCode, response.headerFields.keySet());
    }

    /** Preserve the exact request, while exposing a safe earlier sync as the automatic default. */
    private static final class DefaultStartSource extends WrappingMediaSource {
        private static final long MAX_REPLAY_US = 5_000_000;
        private final long resumeMs;
        private final double fps;
        private final SponsorRanges sponsor;
        private final boolean probeAlignment, requireSdr;
        // The player owns the source and seeks on its playback thread. Each published timeline
        // captures its own sync position; the app thread only checks which default was advertised.
        private Timeline childTimeline;
        private Sync candidate;
        private volatile Sync advertised;
        private boolean alignmentAllowed, syncInspected;

        DefaultStartSource(MediaSource source, long resumeMs, double fps, SponsorRanges sponsor,
                           boolean probeAlignment, boolean requireSdr) {
            super(source);
            this.resumeMs = resumeMs;
            this.fps = fps;
            this.sponsor = sponsor;
            this.probeAlignment = probeAlignment;
            this.requireSdr = requireSdr;
        }

        @Override public Timeline getInitialTimeline() {
            Timeline timeline = super.getInitialTimeline();
            return timeline == null ? null : withStart(timeline, null);
        }

        @Override protected void onChildSourceInfoRefreshed(Timeline timeline) {
            childTimeline = timeline;
            publishStart();
        }

        @Override protected void releaseSourceInternal() {
            childTimeline = null;
            candidate = advertised = null;
            syncInspected = false;
            super.releaseSourceInternal();
        }

        @Override public MediaPeriod createPeriod(MediaPeriodId id, Allocator allocator, long startUs) {
            MediaPeriod child = super.createPeriod(id, allocator, startUs);
            boolean inspectSync = probeAlignment && !syncInspected;
            return requireSdr || inspectSync
                    ? new PreparedMediaPeriod(child, requireSdr, inspectSync ? this::findSync : null) : child;
        }

        @Override public void releasePeriod(MediaPeriod period) {
            super.releasePeriod(period instanceof PreparedMediaPeriod ? ((PreparedMediaPeriod) period).child : period);
        }

        void allowAlignment(boolean allow) {
            if (alignmentAllowed == allow) return;
            alignmentAllowed = allow;
            if (candidate != null && childTimeline != null) publishStart();
        }

        void refreshSponsorDefault() {
            if (childTimeline != null) publishStart();
        }

        long exactStartMs(Timeline.Window window) {
            return exactStartMs(window, sponsor.data(), sponsor.enabled());
        }

        private long exactStartMs(Timeline.Window window, SponsorRanges.Data data, int enabled) {
            return window.isSeekable || window.isPlaceholder
                    ? data.playbackStart(resumeMs, window.getDurationMs(), fps, enabled) : 0;
        }

        private void findSync(MediaPeriod period) {
            if (syncInspected || childTimeline == null || childTimeline.getWindowCount() != 1
                    || childTimeline.getPeriodCount() != 1) return;
            Timeline.Window window = childTimeline.getWindow(0, new Timeline.Window());
            if (!window.isSeekable || window.isPlaceholder || window.isLive() || window.isDynamic
                    || window.positionInFirstPeriodUs != 0 || window.durationUs == C.TIME_UNSET) return;
            syncInspected = true;
            if (exactStartMs(window) != resumeMs || !onlyClearVp9(period.getTrackGroups())) return;

            long requested = Util.msToUs(resumeMs);
            long sync = period.getAdjustedSeekPositionUs(requested, SeekParameters.PREVIOUS_SYNC);
            if (sync < 0 || sync >= requested || requested - sync > MAX_REPLAY_US) return;
            if (crossesSponsor(Util.usToMs(sync), window.getDurationMs(), sponsor.data(), sponsor.enabled())) return;

            // Publishing the real default matters: Media3 matches a preloaded period using its
            // exact start position, and derives the renderer offset from that same position.
            candidate = new Sync(sync, window.durationUs);
            if (alignmentAllowed) publishStart();
        }

        private static boolean onlyClearVp9(TrackGroupArray groups) {
            boolean found = false;
            for (int i = 0; i < groups.length; i++) {
                TrackGroup group = groups.get(i);
                if (group.type != C.TRACK_TYPE_VIDEO) continue;
                for (int j = 0; j < group.length; j++) {
                    Format format = group.getFormat(j);
                    if (!MimeTypes.VIDEO_VP9.equals(format.sampleMimeType) || format.drmInitData != null) return false;
                    found = true;
                }
            }
            return found;
        }

        private void publishStart() {
            Sync sync = alignmentAllowed ? candidate : null;
            advertised = sync;
            refreshSourceInfo(withStart(childTimeline, sync));
        }

        private boolean crossesSponsor(long start, long duration, SponsorRanges.Data data, int enabled) {
            long next = data.nextStart(start, duration, enabled);
            return data.skip(start, duration, enabled) > start || (next >= 0 && next < resumeMs);
        }

        private Timeline withStart(Timeline timeline, Sync sync) {
            SponsorRanges.Data data = sponsor.data();
            int enabled = sponsor.enabled();
            long[] startsUs = new long[timeline.getWindowCount()];
            Timeline.Window window = new Timeline.Window();
            for (int i = 0; i < startsUs.length; i++) {
                window = timeline.getWindow(i, window);
                long durationMs = window.getDurationMs();
                long start = data.playbackStart(resumeMs, durationMs, fps, enabled);
                if (start <= 0) {
                    startsUs[i] = C.TIME_UNSET;
                } else if (sync != null && start == resumeMs && window.durationUs == sync.durationUs
                        && !crossesSponsor(Util.usToMs(sync.positionUs), durationMs, data, enabled)) {
                    startsUs[i] = sync.positionUs;
                } else {
                    startsUs[i] = Util.msToUs(start);
                }
            }
            return new ForwardingTimeline(timeline) {
                @Override public Window getWindow(int index, Window window, long projectionUs) {
                    super.getWindow(index, window, projectionUs);
                    // Projection remains owned by the child. Only the duration-derived
                    // override is precomputed, so frequent window reads never call JNI.
                    if ((window.isSeekable || window.isPlaceholder) && startsUs[index] != C.TIME_UNSET) {
                        window.defaultPositionUs = startsUs[index];
                    }
                    return window;
                }
            };
        }

        private static final class Sync {
            final long positionUs, durationUs;

            Sync(long positionUs, long durationUs) {
                this.positionUs = positionUs;
                this.durationUs = durationUs;
            }
        }
    }

    private static final class Track {
        final Uri uri;
        final String cacheKey;

        Track(Uri uri, String cacheKey) {
            this.uri = uri;
            this.cacheKey = cacheKey;
        }

        boolean remote() { return !"file".equals(uri.getScheme()); }

        boolean complete() {
            if (store == null || cacheKey == null) return false;
            long length = ContentMetadata.getContentLength(store.getContentMetadata(cacheKey));
            return length > 0 && store.isCached(cacheKey, 0, length);
        }
    }

    static final class Result {
        final MediaSource source;
        private final Track primary, secondary;
        final JSONArray subtitles, audioTracks;
        final String audioTrack, defaultAudioId, audioLanguage, audioLabel, qualityNotice;
        final long durationMs;
        final double fps;
        final SponsorRanges sponsor;
        final boolean cached, nonzeroDefaultPossible, prepared;
        final JSONObject fallbackError;
        final String code, error;

        Result(MediaSource source, Track primary, Track secondary, JSONArray subtitles,
               JSONObject media, boolean cached, double fps, SponsorRanges sponsor,
               boolean nonzeroDefaultPossible, boolean prepared) {
            this.source = source;
            this.primary = primary;
            this.secondary = secondary;
            this.subtitles = subtitles;
            JSONArray listedAudio = media.optJSONArray("audio_tracks");
            audioTracks = listedAudio == null ? new JSONArray() : listedAudio;
            audioTrack = media.optString("audio_track");
            defaultAudioId = media.optString("default_audio_id");
            audioLanguage = media.optString("audio_language");
            audioLabel = media.optString("audio_label");
            durationMs = Engine.ms(media.optDouble("duration", 0));
            this.fps = fps;
            this.sponsor = sponsor;
            this.nonzeroDefaultPossible = nonzeroDefaultPossible;
            this.cached = cached;
            this.prepared = prepared;
            // A prepared local video replaces the stream selected by the resolver.
            qualityNotice = prepared ? "" : qualityNoticeCode(media.optString("qualityNotice"));
            fallbackError = media.optJSONObject("_fallbackError");
            code = error = "";
        }

        Result(String code, String error) {
            source = null;
            primary = secondary = null;
            subtitles = audioTracks = null;
            audioTrack = defaultAudioId = audioLanguage = audioLabel = qualityNotice = "";
            durationMs = 0;
            fps = 0;
            sponsor = null;
            cached = nonzeroDefaultPossible = prepared = false;
            fallbackError = null;
            this.code = code;
            this.error = error;
        }

        private static String qualityNoticeCode(String code) {
            switch (code) {
                case "timeout": case "unavailable": case "limited": case "rejected": return code;
                default: return "";
            }
        }

        boolean cacheable() { return primary != null && (prepared ? secondary : primary).cacheKey != null; }
        boolean fullyCached() { return PlaybackCache.fullyCached(primary, secondary, prepared); }
        boolean splitAudio() { return secondary != null; }

        boolean usesUpstream(Uri uri) {
            return fallbackError == null
                    && (!prepared && primary != null && primary.uri.equals(uri)
                            || secondary != null && secondary.uri.equals(uri));
        }

        String httpTrack(Uri uri, boolean audioOnly) {
            if (secondary != null && secondary.uri.equals(uri)) return "audio";
            if (primary != null && primary.uri.equals(uri)) return audioOnly ? "audio" : "video";
            return "other";
        }

        boolean canAlignDefault() {
            return source instanceof DefaultStartSource && ((DefaultStartSource) source).probeAlignment;
        }

        void allowAlignment(boolean enabled) {
            ((DefaultStartSource) source).allowAlignment(enabled);
        }

        void refreshSponsorDefault() {
            if (sponsor.hasMarkers() && source instanceof DefaultStartSource) {
                ((DefaultStartSource) source).refreshSponsorDefault();
            }
        }

        boolean alignedDefault(Timeline.Window window) {
            if (!canAlignDefault()) return false;
            DefaultStartSource.Sync sync = ((DefaultStartSource) source).advertised;
            return sync != null && sync.positionUs == window.defaultPositionUs && sync.durationUs == window.durationUs;
        }

        long exactDefaultMs(Timeline.Window window) {
            return source instanceof DefaultStartSource ? ((DefaultStartSource) source).exactStartMs(window)
                    : window.getDefaultPositionMs();
        }
    }
}

package org.lineup.tv;

import androidx.media3.common.C;
import androidx.media3.common.ColorInfo;
import androidx.media3.common.Format;
import androidx.media3.common.MimeTypes;
import androidx.media3.common.StreamKey;
import androidx.media3.common.TrackGroup;
import androidx.media3.common.util.UnstableApi;
import androidx.media3.exoplayer.LoadingInfo;
import androidx.media3.exoplayer.SeekParameters;
import androidx.media3.exoplayer.source.MediaPeriod;
import androidx.media3.exoplayer.source.SampleStream;
import androidx.media3.exoplayer.source.TrackGroupArray;
import androidx.media3.exoplayer.trackselection.ExoTrackSelection;
import java.io.IOException;
import java.util.List;
import java.util.function.Consumer;

/** Inspects the parsed tracks and seek map before the player can select tracks. */
@UnstableApi
final class PreparedMediaPeriod implements MediaPeriod, MediaPeriod.Callback {
    static final class UnexpectedHdr extends IOException {}

    final MediaPeriod child;
    private final boolean requireSdr;
    private final Consumer<MediaPeriod> inspectSeekMap;
    private Callback listener;
    private boolean unexpectedHdr;

    PreparedMediaPeriod(MediaPeriod child, boolean requireSdr, Consumer<MediaPeriod> inspectSeekMap) {
        this.child = child;
        this.requireSdr = requireSdr;
        this.inspectSeekMap = inspectSeekMap;
    }

    @Override public void prepare(Callback callback, long positionUs) {
        listener = callback;
        child.prepare(this, positionUs);
    }

    @Override public void onPrepared(MediaPeriod period) {
        if (requireSdr && hasHdr(period.getTrackGroups())) {
            unexpectedHdr = true;
            return;
        }
        if (inspectSeekMap != null) inspectSeekMap.accept(period);
        listener.onPrepared(this);
    }

    private static boolean hasHdr(TrackGroupArray groups) {
        for (int i = 0; i < groups.length; i++) {
            TrackGroup group = groups.get(i);
            if (group.type != C.TRACK_TYPE_VIDEO) continue;
            for (int j = 0; j < group.length; j++) {
                Format format = group.getFormat(j);
                ColorInfo color = format.colorInfo;
                if (ColorInfo.isTransferHdr(color) || MimeTypes.VIDEO_DOLBY_VISION.equals(format.sampleMimeType)
                        || color != null && color.colorTransfer == Format.NO_VALUE && color.hdrStaticInfo != null) {
                    return true;
                }
            }
        }
        return false;
    }

    @Override public void onContinueLoadingRequested(MediaPeriod period) { listener.onContinueLoadingRequested(this); }
    @Override public void maybeThrowPrepareError() throws IOException {
        if (unexpectedHdr) throw new UnexpectedHdr();
        child.maybeThrowPrepareError();
    }
    @Override public TrackGroupArray getTrackGroups() { return child.getTrackGroups(); }
    @Override public List<StreamKey> getStreamKeys(List<ExoTrackSelection> selections) { return child.getStreamKeys(selections); }

    @Override public long selectTracks(ExoTrackSelection[] selections, boolean[] retain, SampleStream[] streams,
                                       boolean[] reset, long positionUs) {
        return child.selectTracks(selections, retain, streams, reset, positionUs);
    }

    @Override public void discardBuffer(long positionUs, boolean toKeyframe) { child.discardBuffer(positionUs, toKeyframe); }
    @Override public long readDiscontinuity() { return child.readDiscontinuity(); }
    @Override public long seekToUs(long positionUs) { return child.seekToUs(positionUs); }
    @Override public long getAdjustedSeekPositionUs(long positionUs, SeekParameters parameters) {
        return child.getAdjustedSeekPositionUs(positionUs, parameters);
    }
    @Override public long getBufferedPositionUs() { return child.getBufferedPositionUs(); }
    @Override public long getNextLoadPositionUs() { return child.getNextLoadPositionUs(); }
    @Override public boolean continueLoading(LoadingInfo info) { return child.continueLoading(info); }
    @Override public boolean isLoading() { return child.isLoading(); }
    @Override public void reevaluateBuffer(long positionUs) { child.reevaluateBuffer(positionUs); }
}

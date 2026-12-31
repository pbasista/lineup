import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { cachedMediaFor, command, isLiveItem, photoRequest, usePhotoQuery } from './api.js';
import { Artwork, CachedDownload, Choice, Details, DynamicRangePicker, Icon, IconButton, LiveBadge, PlaybackCache, PlaybackModePicker, time, VideoPriorityPicker } from './ui.js';
import { activeAudioOutput, androidPlaybackMetrics, codecName, hasPlayback, join, playbackDecoding, playbackVideo, playerStatus, recommendationTitle, videoTier } from './capability.js';
import { previewArtworkHint, usePreviewStage } from './screen.js';
import { sponsorLabel } from './sponsorblock.js';
import { LivePhotoVideos } from './photo-editor.js';
import { locale, mark, message as systemMessage, n, t } from './i18n.js';

const emptySegments = [];
const emptyTracks = [];
const ratingsProvider = 'Return YouTube Dislike';
const ratingsSource = 'https://returnyoutubedislike.com/';
const estimateConsent = t("Estimate dislikes by sending this video's YouTube ID to {provider}.", { provider: ratingsProvider });
const markerMinWidth = 2;
const uploadDateFormat = new Intl.DateTimeFormat(locale, { day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC' });
const stillTimeFormat = new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'medium' });
const compactCount = new Intl.NumberFormat(locale, { notation: 'compact', maximumFractionDigits: 1 });
const exactCount = new Intl.NumberFormat(locale);
const dimension = new Intl.NumberFormat(locale, { useGrouping: false });
const percent = new Intl.NumberFormat(locale, { style: 'percent', maximumFractionDigits: 1 });
const fractionalSecond = new Intl.NumberFormat(locale, { maximumFractionDigits: 3 });
const languageNames = new Intl.DisplayNames(locale, { type: 'language', languageDisplay: 'standard', fallback: 'none' });
const englishLanguageNames = new Intl.DisplayNames('en', { type: 'language', languageDisplay: 'standard', fallback: 'none' });
const itemStatuses = new Map([
  ['queued', t('queued')], ['playing', t('playing')], ['ready', t('ready')],
  ['private', t('private')], ['deleted', t('deleted')], ['unavailable', t('unavailable')],
]);
const qualityNotices = new Map([
  ['timeout', t('Higher quality check timed out.')],
  ['unavailable', t('Could not check higher qualities.')],
  ['limited', t('YouTube offered only lower quality this time.')],
  ['rejected', t('The higher-quality stream was unavailable.')],
]);

// Keep links and <time> elements in their translated sentence positions.
const partSlot = '\0';
function withPart(sentence, part) {
  const [before, after] = sentence.split(partSlot);
  return [before, part, after];
}
const linkSlots = { linkStart: partSlot, linkEnd: partSlot };
function withLink(sentence, url) {
  const [before, label, after] = sentence.split(partSlot);
  return html`${before}<a href=${url}>${label}</a>${after}`;
}

function slideNumber({ index, count }) {
  return t('{current} / {total}', { current: exactCount.format(index + 1), total: exactCount.format(count) });
}

function bySegmentTime(a, b) { return a.start - b.start || a.end - b.end; }

function segmentTime(seconds) {
  const ms = Math.round(seconds * 1000);
  const fraction = ms % 1000;
  return `${time(ms / 1000)}${fraction ? fractionalSecond.format(fraction / 1000).slice(1) : ''}`;
}

function segmentTimes({ start, end }, withDuration = false) {
  const range = t('{start}–{end}', { start: segmentTime(start), end: segmentTime(end) });
  return withDuration ? t('{range} ({duration})', { range, duration: segmentTime(end - start) }) : range;
}
function segmentPolicy({ skip }) { return skip ? t('Auto-skip') : t('No auto-skip'); }

function SegmentInfo({ segment, withDuration }) {
  return html`<span class="sponsor-detail" data-sponsor-category=${segment.category} data-sponsor-skip=${String(segment.skip)}>
    <span class="sponsor-swatch" aria-hidden="true"></span><strong>${sponsorLabel(segment.category)}</strong> <span class="sponsor-time">${segmentTimes(segment, withDuration)}</span> <span class="sponsor-policy">${segmentPolicy(segment)}</span>
  </span>`;
}

function SegmentDetails({ segments }) {
  const [open, setOpen] = useState(false);
  return html`<details class="now-segments" onToggle=${(event) => setOpen(event.currentTarget.open)}>
    <summary><${Icon} name="info" /><span>${t('SponsorBlock segments')}</span><span class="count">${exactCount.format(segments.length)}</span><${Icon} name="down" /></summary>
    ${open && html`<ul>${[...segments].sort(bySegmentTime).map((segment, index) => html`<li key=${index}><${SegmentInfo} segment=${segment} /></li>`)}</ul>`}
  </details>`;
}

function reportedCount(value) {
  return Number.isInteger(value) && value >= 0 ? value : undefined;
}

function Fact({ icon, label, children }) {
  return html`<span class="now-fact" role="img" aria-label=${label} title=${label}><${Icon} name=${icon} />${children}</span>`;
}

function CountFact({ icon, count, label }) {
  return html`<${Fact} icon=${icon} label=${label}>${compactCount.format(count)}<//>`;
}

function VideoFacts({ item, uploadDate, youtubeUrl }) {
  const [ratings, setRatings] = useState({});
  const request = useRef(null);
  useLayoutEffect(() => () => request.current?.abort(), []);

  const views = reportedCount(item.view_count);
  const reportedLikes = reportedCount(item.like_count);
  const reportedDislikes = reportedCount(item.dislike_count);
  const allowEstimate = item.youtube_live !== true && reportedDislikes == null;
  const estimate = allowEstimate ? ratings.estimate : null;
  const likes = reportedLikes ?? estimate?.likes;
  const dislikes = reportedDislikes ?? estimate?.dislikes;
  const total = likes != null && dislikes != null ? likes + dislikes : 0;
  const ratio = total ? percent.format(likes / total) : null;
  const dislikeLabel = estimate && n('{count} estimated dislike', '{count} estimated dislikes', dislikes);
  const sourceLabel = dislikeLabel && t('{estimate} · Estimates from {provider} (opens in a new tab)', {
    estimate: dislikeLabel, provider: ratingsProvider,
  });
  const likeLabel = likes == null ? null : reportedLikes == null
    ? n('{count} estimated like', '{count} estimated likes', likes)
    : n('{count} like', '{count} likes', likes);
  const ratioArgs = ratio && { ratio, likes: exactCount.format(likes) };
  const ratioLabel = ratio && (estimate
    ? n('Estimated like ratio: {ratio} ({likes} of {count} rating)', 'Estimated like ratio: {ratio} ({likes} of {count} ratings)', total, ratioArgs)
    : n('Like ratio: {ratio} ({likes} of {count} rating)', 'Like ratio: {ratio} ({likes} of {count} ratings)', total, ratioArgs));
  const dislikeControl = useRef(null);
  const focusEstimate = useRef(false);
  useLayoutEffect(() => {
    if (estimate && focusEstimate.current) dislikeControl.current?.focus({ preventScroll: true });
    focusEstimate.current = false;
  }, [estimate]);

  async function estimateDislikes() {
    if (request.current) return;
    const controller = new AbortController();
    request.current = controller;
    setRatings({ pending: true });
    try {
      const result = await command({ op: 'ratings', key: item.key }, controller.signal);
      if (controller.signal.aborted) return;
      const dislikes = reportedCount(result.dislikes);
      focusEstimate.current = dislikes != null && document.activeElement === dislikeControl.current;
      setRatings(dislikes == null
        ? { error: t('No dislike estimate is available for this video.') }
        : { estimate: { dislikes, likes: reportedCount(result.likes) } });
    } catch (error) {
      if (!controller.signal.aborted) setRatings({ error: systemMessage(error.message) });
    } finally {
      request.current = null;
    }
  }

  if (!allowEstimate && !uploadDate && views == null && likes == null && dislikes == null) return null;
  return html`<div class="now-facts">
    <div class="now-facts-list">
      ${uploadDate && html`<a class="now-fact now-youtube" href=${youtubeUrl} target="_blank" rel="noreferrer"
        aria-label=${t('Uploaded {date} · Watch on YouTube (opens in a new tab)', { date: uploadDate })}
        title=${t('Uploaded {date} · Watch on YouTube (opens in a new tab)', { date: uploadDate })}>
        <${Icon} name="calendar" /><time datetime=${item.upload_date}>${uploadDate}</time>
      </a>`}
      ${views != null && html`<${CountFact} icon="eye" count=${views} label=${n('{count} view', '{count} views', views)} />`}
      ${likes != null && html`<${CountFact} icon="thumbUp" count=${likes} label=${likeLabel} />`}
      ${dislikes == null ? allowEstimate && html`<button ref=${dislikeControl} type="button" class="now-fact now-dislike-estimate"
        title=${estimateConsent} aria-label=${estimateConsent} aria-disabled=${Boolean(ratings.pending)} onClick=${estimateDislikes}>
        <${Icon} name="thumbDown" />?
      </button>` : estimate ? html`<a ref=${dislikeControl} class="now-fact now-ratings-source" href=${ratingsSource}
        target="_blank" rel="noreferrer" aria-label=${sourceLabel} title=${sourceLabel}>
        <${Icon} name="thumbDown" />${compactCount.format(dislikes)}
      </a>` : html`<${CountFact} icon="thumbDown" count=${dislikes} label=${n('{count} dislike', '{count} dislikes', dislikes)} />`}
      ${ratio && html`<${Fact} icon="percent" label=${ratioLabel}>${ratio}<//>`}
    </div>
    <div class="now-ratings-status" role="status">
      ${allowEstimate && ratings.pending && html`<span class="sr-only">${t('Looking up dislike estimate…')}</span>`}
      ${estimate && html`<span class="sr-only">${t('{estimate}. Estimates from {provider}.', { estimate: dislikeLabel, provider: ratingsProvider })}</span>`}
      ${allowEstimate && ratings.error && html`<p class="now-error">${ratings.error}</p>`}
    </div>
  </div>`;
}

function trackLanguage(tag, name) {
  // Extractor-supplied names may be custom. Only replace known language names or codes.
  if (tag === 'und' && (name === 'Audio' || name === tag)) return t('Unspecified language');
  try {
    if (name.toLowerCase() === tag || name === englishLanguageNames.of(tag)) return languageNames.of(tag) ?? name;
  } catch (error) {
    // The extractor can provide tags Intl does not support.
    if (!(error instanceof RangeError)) throw error;
  }
  return name;
}

function trackLabel(id, label) {
  if (locale === 'en') return label;
  const [kind, first, second, stable] = id.split('_');
  if (kind === 'sub') {
    const suffix = first === 'auto' ? ' (automatic)' : first === 'translated' ? ' (auto-translated)' : '';
    const name = trackLanguage(second, suffix && label.endsWith(suffix) ? label.slice(0, -suffix.length) : label);
    if (first === 'auto') return t('{name} (automatic)', { name });
    if (first === 'translated') return t('{name} (auto-translated)', { name });
    return name;
  }
  if (kind !== 'audio') return label;
  const stableSuffix = ' (stable volume)';
  const base = stable && label.endsWith(stableSuffix) ? label.slice(0, -stableSuffix.length) : label;
  const role = audioTrackRoles.get(second);
  const name = trackLanguage(first, role && base.endsWith(role[0]) ? base.slice(0, -role[0].length) : base);
  const track = role ? t(role[1], { name }) : name;
  return stable ? t('{name} (stable volume)', { name: track }) : track;
}

const audioTrackRoles = new Map([
  ['original', [' (original)', mark('{name} (original)')]],
  ['dub', [' (dubbed)', mark('{name} (dubbed)')]],
  ['auto', [' (auto-dubbed)', mark('{name} (auto-dubbed)')]],
  ['description', [' (audio description)', mark('{name} (audio description)')]],
  ['secondary', [' (secondary)', mark('{name} (secondary)')]],
]);

function TrackChoice({ icon, label, tracks, value, fallback, loading, update }) {
  const { options, selected } = useMemo(() => {
    const options = [['', fallback]];
    let selected = value ? null : fallback;
    for (const { id, label } of tracks) {
      const name = trackLabel(id, label);
      options.push([id, name]);
      if (id === value) selected = name;
    }
    if (selected == null) {
      selected = t('Unavailable');
      options.push([value, selected, true]);
    }
    return { options, selected };
  }, [tracks, fallback, value]);
  return html`<label class="now-choice" title=${t('{kind}: {track}', { kind: label, track: selected })}>
    <${Icon} name=${icon} />
    <${Choice} ...${{ label, value, options }} disabled=${loading} update=${update} />
  </label>`;
}

function MediaTracks({ item, tracks, opening, run }) {
  const { audio = emptyTracks, subtitles = emptyTracks, audio_id = '', subtitle_id = '', loading, error, video } = tracks || {};
  const busy = opening || loading;
  const chooseAudio = audio.length > 0 || Boolean(audio_id);
  const chooseSubtitles = video !== false && (subtitles.length > 0 || Boolean(subtitle_id));
  const hasChoices = chooseAudio || chooseSubtitles;
  const refreshLabel = hasChoices ? t('Refresh tracks') : t('Find tracks');
  return html`<div class="now-tracks">
    ${chooseAudio && html`<${TrackChoice} icon="speaker" label=${t('Audio track')} tracks=${audio} value=${audio_id} fallback=${t('Original / default')} loading=${busy}
      update=${(id) => run('audio_track', { key: item.key, id })} />`}
    ${chooseSubtitles && html`<${TrackChoice} icon="subtitles" label=${t('Subtitles')} tracks=${subtitles} value=${subtitle_id} fallback=${t('Off')} loading=${busy}
      update=${(id) => run('subtitle', { key: item.key, id })} />`}
    <button type="button" class=${hasChoices ? 'icon-button now-track-refresh' : 'now-track-refresh'}
      title=${refreshLabel} aria-label=${refreshLabel} aria-disabled=${Boolean(busy)}
      onClick=${() => { if (!busy) run('tracks', { key: item.key }); }}>
      <${Icon} name=${hasChoices ? 'refresh' : 'search'} />${!hasChoices && refreshLabel}
    </button>
    <div role="status" class=${hasChoices && busy ? 'sr-only' : 'now-track-status'}>
      ${opening ? t('Opening media…') : loading ? t('Updating tracks…') : error ? html`<span class="now-error">${systemMessage(error)}</span>` : tracks && !hasChoices
        ? video === false ? t('No alternate audio tracks found.') : t('No alternate audio tracks or subtitles found.')
        : null}
    </div>
  </div>`;
}

function StillDetails({ player }) {
  const captured = useMemo(() => {
    if (player.still_at == null) return null;
    const at = new Date(player.still_at);
    return html`<time datetime=${at.toISOString()}>${stillTimeFormat.format(at)}</time>`;
  }, [player.still_at]);
  const source = player.still_source === 'ONVIF' || player.still_source === 'FFmpeg' ? player.still_source : '';
  return html`<div class="now-tracks now-track-status now-still" data-still-state=${player.live_still}>
    <p class="now-live-warning">${t('This camera’s resolution is too high for live video on this device. Choose a lower-resolution camera substream.')}</p>
    ${captured
      ? html`<p>${withPart(source ? t('Last captured {time} via {source}.', { time: partSlot, source })
        : t('Last captured {time}.', { time: partSlot }), captured)}</p>`
      : html`<p>${player.live_still === 'unavailable' ? t('No snapshot available.') : t('No snapshot captured yet.')}</p>`}
    ${player.status !== 'paused' && player.still_interval > 0 && html`<p>${n('Auto-refresh every {count} second.', 'Auto-refresh every {count} seconds.', player.still_interval)}</p>`}
    ${player.status === 'playing' && player.audio_codec && html`<p>${t('Live audio · {codec}', { codec: player.audio_codec })}</p>`}
    ${player.still_refreshing && html`<p>${t('Capturing snapshot…')}</p>`}
    ${player.still_failed && html`<p class="now-live-warning" role="status">${captured ? t('Last refresh failed. The previous snapshot is still displayed.') : t('Snapshot capture failed.')}</p>`}
  </div>`;
}

function PlayerReadiness({ device, settings, connected }) {
  if (!connected) return t('Waiting for LineUp…');
  if (!device?.recommended) return t('Checking the display and speakers…');
  if (device.android !== true && device.mpv_available === false) return withLink(t('Install mpv on the player, then {linkStart}check outputs{linkEnd}.', linkSlots), '#hardware');
  if (device.android !== true && !device.audio?.length && settings.audio_device === 'auto') {
    return withLink(t('Connect speakers or choose an {linkStart}audio output in Settings{linkEnd}.', linkSlots), '#settings');
  }
  return withLink(t('Recommended: {recommendation}. {linkStart}Check hardware{linkEnd}', {
    ...linkSlots, recommendation: recommendationTitle(device),
  }), '#hardware');
}

function AndroidStats({ player }) {
  const [open, setOpen] = useState(false);
  return html`<details class="now-facts now-android-stats" onToggle=${(event) => setOpen(event.currentTarget.open)}>
    <summary>${t('Current playback')}</summary>${open && html`<${Details} rows=${androidPlaybackMetrics(player)} />`}
  </details>`;
}

export function NowPlaying({ item, player = {}, settings = {}, device, connected, cache = {}, cacheDownloads, segments = emptySegments, tracks, message, run }) {
  const android = device?.android === true;
  const camera = item?.provider === 'live';
  const live = isLiveItem(item);
  const still = camera && player.live_still;
  const active = !still && hasPlayback(player.status);
  const video = active && (playbackVideo(player) || (android && Boolean(player.video)));
  const media = cachedMediaFor(item, cacheDownloads);
  const quality = video && (videoTier(player.height, player.fps) || (android && player.quality));
  const playback = active && (android ? join(player.video, player.audio) : join(codecName(player.codec), playbackDecoding(player, video)));
  const sink = !android && activeAudioOutput(player);
  const title = item?.title || (item ? item.id : t('Nothing playing'));
  const immich = item?.provider === 'immich';
  const liveWarning = camera && (player.status === 'playing' || player.status === 'buffering') && player.live_warning;
  const youtubeUrl = item && !item.local && !immich && !camera ? `https://www.youtube.com/watch?v=${encodeURIComponent(item.id)}` : null;
  const qualityNotice = youtubeUrl && !live && video && qualityNotices.get(player.quality_notice);
  const error = !still && player.status === 'error' && message;
  const youtubePosition = error && !live && player.position >= 1 ? Math.floor(player.position) : 0;
  const date = item?.upload_date;
  const uploadDate = useMemo(() => {
    const timestamp = date ? Date.parse(`${date}T00:00:00Z`) : NaN;
    return Number.isFinite(timestamp) ? uploadDateFormat.format(timestamp) : null;
  }, [date]);
  return html`<section class="card now" aria-labelledby="now-title">
    <div class="now-hero">
      <${Artwork} key=${item?.key || 'idle'} item=${item} large=${true} />
      <div class="now-body">
        <div class="now-top"><p class="eyebrow" id="now-title">${item ? t('Now playing') : t('Playback')}</p>
          ${live && html`<${LiveBadge} still=${still} />`}
          ${item && html`<span class="tag ${!still && player.status === 'playing' ? 'tag-accent' : ''}">${still
            ? player.status === 'paused' ? t('Snapshots paused') : t('Snapshots')
            : !live && player.seeking && player.status === 'buffering' ? t('Seeking to {time}', { time: time(player.position) })
              : playerStatus(player.status) || itemStatuses.get(item.status) || t('Selected')}</span>`}
          ${item && quality && html`<span class="tag now-quality" title=${player.width > 0 && player.height > 0
            ? t('Video: {width} × {height}', { width: dimension.format(player.width), height: dimension.format(player.height) })
            : t('Current video quality')}>
            <${Icon} name="screen" />${quality}
          </span>`}
          ${item && android && video && typeof player.hdr === 'boolean' && html`<span class="tag">${player.hdr ? t('HDR') : t('SDR')}</span>`}
          <span role="status" class=${qualityNotice ? 'tag tag-warn now-quality-notice' : 'sr-only'}>${qualityNotice
            && html`<${Icon} name="alert" /><span>${qualityNotice}</span>`}</span>
          ${item && android && active && player.tunnel && html`<span class="tag">${t('Tunneled')}</span>`}
        </div>
        <h2>${youtubeUrl && !uploadDate ? html`<a class="now-youtube" href=${youtubeUrl} target="_blank" rel="noreferrer"
          aria-label=${t('{title} · Watch on YouTube (opens in a new tab)', { title })} title=${t('Watch on YouTube (opens in a new tab)')}>${title}</a>` : title}</h2>
        <p class="muted now-meta">${item ? join(immich ? t('Immich video') : item.channel, playback) : html`<${PlayerReadiness} ...${{ device, settings, connected }} />`}</p>
        ${sink && html`<p class="muted now-meta" title=${join(t('Active audio output'), settings.audio_device === 'auto' && t('Automatic'), sink)}>
          <${Icon} name="speaker" /> ${sink}</p>`}
      </div>
    </div>
    <div class="now-bottom">
      <div class="now-mode">
        <${PlaybackModePicker} value=${settings.mode ?? 'auto'} update=${(mode) => run('settings', { patch: { mode } })} />
        ${item && !live && html`<${PlaybackCache} ...${{ player, cache }} />`}
      </div>
      ${android && html`<${DynamicRangePicker} preferSdr=${settings.prefer_sdr} connected=${connected} update=${(prefer_sdr) => run('settings', { patch: { prefer_sdr } })} />`}
      <${VideoPriorityPicker} preferFps=${settings.prefer_fps} connected=${connected} update=${(prefer_fps) => run('settings', { patch: { prefer_fps } })} />
      ${media && html`<${CachedDownload} ...${{ item, media }} showSaved=${true} />`}
    </div>
    ${youtubeUrl && !live && active && (tracks || player.status === 'loading') && html`<${MediaTracks}
      key=${`tracks:${item.key}`} opening=${player.status === 'loading'} ...${{ item, tracks, run }} />`}
    ${immich && player.status === 'loading' && html`<p class="now-tracks now-track-status" role="status">${t('Opening Immich video…')}</p>`}
    ${still && html`<${StillDetails} player=${player} />`}
    ${live && !still && html`<p class=${`now-tracks now-track-status${liveWarning ? ' now-live-warning' : ''}`} role="status">${liveWarning ? systemMessage(liveWarning) : player.status === 'loading' ? t('Connecting to live stream…') : null}</p>`}
    ${error && html`<div class="now-tracks now-track-status now-error" role="alert">
      <span>${systemMessage(error)}</span>
      ${youtubeUrl && html`<a class="now-youtube" target="_blank" rel="noreferrer"
        href=${youtubePosition ? `${youtubeUrl}&t=${youtubePosition}s` : youtubeUrl}
        title=${t('Open this clip in a new tab on this device')}>${youtubePosition ? t('Watch on YouTube at {time}', { time: time(youtubePosition) }) : t('Watch on YouTube')}</a>`}
    </div>`}
    ${item && android && active && (player.video || player.audio || player.playing) && html`<${AndroidStats} player=${player} />`}
    ${youtubeUrl && html`<${VideoFacts} key=${`facts:${item.key}`} ...${{ item, uploadDate, youtubeUrl }} />`}
    ${youtubeUrl && !live && segments.length > 0 && html`<${SegmentDetails} key=${item.key} segments=${segments} />`}
  </section>`;
}

function arrangeMarkers(segments, duration) {
  const markers = [], laneEnds = [];
  for (const segment of segments.filter(({ start, end }) => end > start && end > 0 && start < duration).sort(bySegmentTime)) {
    const start = Math.max(0, segment.start), end = Math.min(duration, segment.end);
    // Keep overlapping segments on separate lanes so neither category hides the other.
    let lane = laneEnds.findIndex((previousEnd) => previousEnd <= start);
    if (lane < 0) lane = laneEnds.length;
    laneEnds[lane] = end;
    markers.push({ segment, start, end, lane });
  }
  return { markers, lanes: laneEnds.length };
}

function Timeline({ clipKey, duration, player, markers, lanes, connected, receivedAt, run }) {
  const [clock, setClock] = useState(0);
  const [drag, setDrag] = useState(null);
  const [probe, setProbe] = useState(null);
  const rail = useRef(null);
  const timeline = useRef(null);
  const advancing = connected && player.status === 'playing';
  useEffect(() => {
    if (!advancing) return;
    let timer;
    const end = receivedAt + 1000;
    // Stop waking once we reach the interpolation limit. A new player report restarts the clock.
    function tick() {
      const now = performance.now();
      setClock(Math.min(now, end));
      if (now < end) timer = setTimeout(tick, Math.min(250, end - now));
    }
    tick();
    return () => clearTimeout(timer);
  }, [advancing, receivedAt]);
  // Use the current report's time rather than carrying its predecessor's elapsed offset through a render.
  const elapsed = advancing ? Math.max(0, clock - receivedAt) / 1000 : 0;
  const position = drag ?? Math.min(duration || Infinity, Math.max(0, (player.position || 0) + elapsed));
  const markerSpans = useMemo(() => markers.map(({ segment, start, end, lane }, index) => html`<span key=${index} class="sponsor-marker"
    data-sponsor-category=${segment.category} data-sponsor-skip=${String(segment.skip)}
    style=${{ '--lane': lane, left: `${100 * start / duration}%`, width: `${100 * (end - start) / duration}%` }}></span>`), [markers, duration]);
  const keyboard = probe === 'keyboard';
  const inspectedAt = keyboard ? position : probe?.at;
  const minSpan = keyboard ? 0 : probe?.minSpan ?? 0;
  const matches = useMemo(() => inspectedAt == null ? emptySegments
    : markers.filter(({ start, end }) => start <= inspectedAt && inspectedAt <= Math.max(end, start + minSpan)), [markers, inspectedAt, minSpan]);
  const showingHint = matches.length > 0;
  const positionText = time(position);
  const durationText = duration ? time(duration) : '–:––';
  const progressText = t('{position} of {duration}', { position: positionText, duration: durationText });
  const valueText = keyboard && showingHint ? t('{progress}; {segments}', {
    progress: progressText,
    segments: matches.map(({ segment }) => t('{category}, {time}, {policy}', {
      category: sponsorLabel(segment.category), time: segmentTimes(segment, true), policy: segmentPolicy(segment),
    })).join('; '),
  }) : progressText;

  useEffect(() => {
    if (!showingHint) return;
    function dismiss(event) {
      if (event.type === 'keydown' ? event.key === 'Escape' : !timeline.current?.contains(event.target)) setProbe(null);
    }
    document.addEventListener('keydown', dismiss);
    document.addEventListener('pointerdown', dismiss, true);
    return () => {
      document.removeEventListener('keydown', dismiss);
      document.removeEventListener('pointerdown', dismiss, true);
    };
  }, [showingHint]);

  function inspectPointer(event) {
    if (event.pointerType === 'touch' || event.buttons) return;
    const { left, width } = rail.current.getBoundingClientRect();
    if (width > 0) setProbe({
      at: duration * Math.min(1, Math.max(0, (event.clientX - left) / width)),
      minSpan: duration * markerMinWidth / width,
    });
  }

  function leaveTimeline(event) {
    if (event.pointerType !== 'touch') setProbe((current) => current === 'keyboard' ? current : null);
  }

  return html`<div class="timeline" ref=${timeline} style=${{ '--clock-chars': Math.max(4, durationText.length) }}>
    <span class="clock" aria-hidden="true">${positionText}</span>
    <div class="seek-track" style=${{ '--progress': `${duration ? 100 * position / duration : 0}%` }}>
      <span class="seek-rail" ref=${rail} aria-hidden="true">
        ${lanes > 0 && html`<span class="seek-markers" style=${{ '--lanes': lanes, '--marker-min-width': `${markerMinWidth}px` }}>${markerSpans}</span>`}
      </span>
      <input type="range" min="0" max=${duration || 1} step="any" value=${position} aria-label=${t('Seek')} aria-valuetext=${valueText}
        aria-describedby=${lanes ? 'seek-sponsor-help' : undefined} disabled=${!connected || duration <= 0}
        onPointerEnter=${lanes ? inspectPointer : undefined} onPointerMove=${lanes ? inspectPointer : undefined}
        onPointerLeave=${leaveTimeline} onPointerDown=${() => setProbe(null)} onPointerCancel=${() => setProbe(null)}
        onFocus=${(event) => { if (lanes && event.currentTarget.matches(':focus-visible')) setProbe('keyboard'); }}
        onKeyDown=${(event) => { if (lanes && (event.key.startsWith('Arrow') || ['Home', 'End', 'PageUp', 'PageDown'].includes(event.key))) setProbe('keyboard'); }}
        onBlur=${() => setProbe((current) => current === 'keyboard' ? null : current)}
        onInput=${(event) => setDrag(event.currentTarget.valueAsNumber)}
        onChange=${async (event) => { const position = event.currentTarget.valueAsNumber; await run('seek', { position, key: clipKey }); setDrag(null); }} />
    </div>
    <span class="clock clock-end" aria-hidden="true">${durationText}</span>
    ${lanes > 0 && html`<span class="sr-only" id="seek-sponsor-help">${t('All SponsorBlock segments are listed in Now playing on the Playback tab.')}</span>`}
    ${showingHint && html`<div class="seek-tooltip" aria-hidden="true">${matches.map(({ segment }, index) => html`<${SegmentInfo} key=${index} segment=${segment} withDuration=${true} />`)}</div>`}
  </div>`;
}

export function PhotoControls({ presentation, run, connected, queueLength }) {
  const { active, paused, count, music_active } = presentation;
  const disabled = !active || !connected;
  const control = (action) => run('photo', { action });
  return html`<div class="play-group" role="group" aria-label=${t('Slideshow playback controls')}>
    <${IconButton} icon="previous" label=${t('Previous slide')} disabled=${disabled || count <= 1} onClick=${() => control('previous')} />
    <${IconButton} icon=${paused ? 'play' : 'pause'} className="play-button" label=${paused ? t('Resume slideshow') : t('Pause slideshow')} disabled=${disabled} onClick=${() => control('toggle')} />
    <${IconButton} icon="next" label=${t('Next slide')} disabled=${disabled || count <= 1} onClick=${() => control('next')} />
    <${IconButton} icon="stop" label=${t('Stop slideshow')} disabled=${disabled} onClick=${() => control('stop')} />
    ${music_active ? html`<button type="button" disabled=${disabled} onClick=${() => control('stop_music')}>
      <${Icon} name="speaker" />${t('Stop music')}
    </button>` : queueLength > 0 && html`<button type="button" disabled=${disabled}
      title=${t('Play the active playlist as background music')} onClick=${() => run('play')}>
      <${Icon} name="speaker" />${t('Play music')}
    </button>`}
  </div>`;
}

function PlaybackPhotos({ presentation, immich, active, connected, showPhotos, run, notify }) {
  const available = Boolean(immich?.configured);
  const shows = usePhotoQuery('shows', active && connected && available, immich?.epoch);
  const [picked, setPicked] = useState('');
  const [busy, setBusy] = useState(false);
  const options = useMemo(() => [['', t('Choose a saved slideshow…')],
    ...(shows.data ?? []).map(({ id, name }) => [id, name])], [shows.data]);
  const show = shows.data?.find(({ id }) => id === picked);
  const live = presentation?.active;
  const title = live && (presentation.name || t('Slideshow'));

  async function play(event) {
    event.preventDefault();
    if (!connected || !show || busy) return;
    setBusy(true);
    try {
      await photoRequest('play', { show });
      notify(t('Slideshow sent to the TV.'));
    } catch (error) {
      notify(systemMessage(error.message), { error: true });
    } finally {
      setBusy(false);
    }
  }

  return html`<div class="home-photos">
    <div class="home-media-heading">
      <div class="home-photos-copy">
        <p class="eyebrow">${t('Photos')}</p>
        ${live && html`<strong dir="auto" title=${title}>${title}</strong>`}
      </div>
      ${live && presentation.count > 0 && html`<small class="muted" title=${t('Current slide')}>${slideNumber(presentation)}</small>`}
      <button type="button" class="home-open-photos" title=${t('Open Photos')} aria-label=${t('Browse Photos')} onClick=${showPhotos}><${Icon} name="photo" />${t('verb|Browse')}</button>
    </div>
    ${live && presentation.title && presentation.title !== title && html`<small class="muted home-photo-title" dir="auto" title=${presentation.title}>${presentation.title}</small>`}
    ${live && presentation.audio_sink && html`<small class="muted home-photo-title">${t('Active audio output')}: ${presentation.audio_sink}</small>`}
    ${live && html`<${LivePhotoVideos} ...${{ presentation, connected, run }} compact />`}
    ${options.length > 1 && html`<form class="home-photo-picker" onSubmit=${play}>
      <${Choice} value=${show?.id ?? ''} label=${t('Saved slideshow')} options=${options} update=${setPicked} disabled=${busy || !connected} />
      <${IconButton} icon="play" className="primary" type="submit" label=${show ? t('Show {name} on TV', { name: show.name }) : t('Show slideshow on TV')} disabled=${!show || busy || !connected} />
    </form>`}
    ${(presentation?.error || shows.error) && html`<small class="home-tv-error test-error" role="status">${systemMessage(presentation?.error || shows.error)}</small>`}
  </div>`;
}

export function PlaybackScreen({ screen, device, presentation, immich, active, showTV, showPhotos, tvTheme, run, notify }) {
  const { frame, imageFailed, canCapture, busy, display, connected, paused, error, refresh, togglePaused, android, player } = screen;
  const stage = usePreviewStage(screen);
  const [size, setSize] = useState(null);
  const outputResolution = !android && device?.mode;
  const resolution = outputResolution || (size?.url === frame?.url ? size?.label : '');
  const status = screen.unavailable || (busy ? t('Capturing…') : paused ? t('Automatic updates paused')
    : frame ? t('Last image at {time}', { time: frame.time }) : screen.loading ? t('Waiting for playback') : t('No image yet'));
  const theme = tvTheme === 'light' ? 'dark' : 'light';

  return html`<section class="card home-tv" aria-labelledby="home-tv-title">
    <header class="home-media-heading">
      <h2 id="home-tv-title">${t('TV preview')}</h2>
      ${display !== false && html`<div class="actions">
        <${IconButton} icon="refresh" label=${t('Refresh TV preview')} disabled=${!canCapture || busy} onClick=${refresh} />
        <${IconButton} icon=${paused ? 'play' : 'pause'} label=${paused ? t('Resume live TV updates') : t('Pause live TV updates')} onClick=${togglePaused} />
        <${IconButton} icon=${theme === 'dark' ? 'sun' : 'moon'} label=${theme === 'dark' ? t('Switch TV to dark theme') : t('Switch TV to light theme')} disabled=${!connected} onClick=${() => run('settings', { patch: { tv_theme: theme } })} />
        <${IconButton} icon="expand" label=${t('Open TV screen and remote')} onClick=${showTV} />
      </div>`}
    </header>
    ${display !== false && html`<div class="screen-frame" ref=${stage}>
      ${frame ? html`<img key=${frame.url} src=${frame.url} alt=${t('Captured TV screen')} onError=${() => imageFailed(frame)}
        onLoad=${(event) => {
          if (outputResolution) return;
          const { naturalWidth, naturalHeight } = event.currentTarget;
          setSize({ url: frame.url, label: t('{width} × {height}', { width: dimension.format(naturalWidth), height: dimension.format(naturalHeight) }) });
        }} />` : html`<span class="home-tv-placeholder" aria-hidden="true"><${Icon} name="screen" /></span>`}
    </div>`}
    <div class="home-tv-caption">
      <small class="muted">${status}</small>
      ${resolution && html`<small class="tag" title=${outputResolution ? t('TV output resolution') : t('Captured frame resolution')}>${resolution}</small>`}
    </div>
    ${android && display === true && html`<small class="home-tv-error muted">${previewArtworkHint(player?.tunnel)}</small>`}
    ${error && html`<small class="home-tv-error muted" role="status">${device?.output === 'x11' || device?.output === 'wayland'
      ? t('Desktop previews may require a playing video. See TV screen for details.') : error}</small>`}
    <${PlaybackPhotos} ...${{ presentation, immich, active, connected, showPhotos, run, notify }} />
  </section>`;
}

export function Transport({ item, player = {}, settings = {}, queueLength, canGoBack, segments = emptySegments, connected, receivedAt, run, presentation, showPhotos }) {
  const active = ['playing', 'loading', 'buffering'].includes(player.status);
  const volume = player.volume ?? settings.volume ?? 100;
  const live = isLiveItem(item);
  const still = item?.provider === 'live' && player.live_still;
  const resumable = !live && item && (player.status === 'idle' || player.status === 'paused')
    && (player.position ?? 0) !== (item.start ?? 0);
  const playLabel = still ? active ? t('Pause snapshots') : t('Resume snapshots')
    : active ? t('Pause') : live ? t('Play at the live edge') : resumable ? t('Resume') : t('verb|Play');
  function togglePlayback() {
    if (active) return run('pause');
    if (still) return run('play');
    if (live) return run('play', { key: item.key, restart: true });
    return run(item && player.status === 'paused' ? 'toggle' : 'play');
  }
  const duration = item && !live ? Math.max(0, player.duration || item.duration || 0) : 0;
  const sponsorSegments = live || item?.provider === 'immich' || presentation?.active ? emptySegments : segments;
  const { markers, lanes } = useMemo(() => arrangeMarkers(sponsorSegments, duration), [sponsorSegments, duration]);
  const [sliding, setSliding] = useState(null);
  const lastVolume = useRef(100);
  if (volume > 0) lastVolume.current = volume;
  async function setVolume(value) {
    setSliding(value);
    await run('settings', { patch: { volume: value } });
    setSliding(null);
  }
  const volumeText = percent.format((sliding ?? volume) / 100);
  return html`<section class=${presentation?.active ? 'transport photo-transport' : 'transport'} aria-label=${t('Playback controls')}>
    ${presentation?.active ? html`
      <${PhotoControls} ...${{ presentation, connected, run, queueLength }} />
      <button type="button" class="photo-transport-meter" onClick=${showPhotos} title=${t('Open Photos')}>
        <${Icon} name="photo" /><span>${presentation.name || t('Slideshow')}</span>
        ${presentation.count > 0 && html`<small>${slideNumber(presentation)}</small>`}
      </button>` : html`
      <div class="play-group">
        <${IconButton} icon="previous" label=${t('Previous')} disabled=${!connected || !item || !canGoBack} onClick=${() => run('previous')} />
        ${item?.youtube_live !== true && html`<${IconButton} icon="rewind" label=${t('Rewind to clip start')} disabled=${!connected || !item || live}
          onClick=${() => run('seek', { position: item.start ?? 0, key: item.key })} />`}
        <${IconButton} icon=${active ? 'pause' : 'play'} className="play-button" label=${playLabel}
          disabled=${!connected || (!item && !queueLength)} onClick=${togglePlayback} />
        <${IconButton} icon="next" label=${t('Next')} disabled=${!connected || !item || (live && queueLength < 2)} onClick=${() => run('next')} />
        <${IconButton} icon="stop" label=${t('Stop')} disabled=${!connected || !item || player.status === 'idle'} onClick=${() => run('stop')} />
      </div>
      ${live ? html`<div class="live-transport-status">
        <${LiveBadge} still=${still} />
        ${still ? html`<button type="button" class="still-refresh-button" aria-label=${t('Refresh snapshot')}
          title=${t('Refresh snapshot')} disabled=${!connected || player.still_refreshing}
          onClick=${() => run('stream_refresh')}><${Icon} name="refresh" />${t('Refresh')}</button>` : html`
          ${player.status === 'paused' && html`<small class="muted">${t('Play returns to live.')}</small>`}
          ${player.status === 'error' && html`<small class="now-error">${t('Playback error')}</small>`}
        `}
      </div>` : html`<${Timeline} key=${item?.key || 'idle'} clipKey=${item?.key} ...${{ duration, player, markers, lanes, connected, receivedAt, run }} />`}`}
    <div class="volume-group">
      <${IconButton} icon=${(sliding ?? volume) ? 'volume' : 'mute'} label=${volume ? t('Mute') : t('Unmute')} disabled=${!connected} onClick=${() => setVolume(volume ? 0 : lastVolume.current)} />
      <input type="range" min="0" max="100" value=${sliding ?? volume} disabled=${!connected} aria-label=${t('Volume')} aria-valuetext=${volumeText} onInput=${(event) => setSliding(event.currentTarget.valueAsNumber)} onChange=${(event) => setVolume(event.currentTarget.valueAsNumber)} />
      <output aria-hidden="true">${volumeText}</output>
    </div>
  </section>`;
}

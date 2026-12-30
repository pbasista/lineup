import { Component, html, useState } from './vendor/preact-htm.module.js';
import { downloadUrl, photoImageUrl } from './api.js';
import { codecName, frameRate, join, videoTier } from './capability.js';
import { locale, message, t } from './i18n.js';

const wholeNumber = new Intl.NumberFormat(locale, { useGrouping: false });
const clockDigits = new Intl.NumberFormat(locale, { useGrouping: false, minimumIntegerDigits: 2 });
const fileSize = new Intl.NumberFormat(locale, { maximumFractionDigits: 1 });
const technicalNumber = new Intl.NumberFormat(locale, { useGrouping: false, maximumSignificantDigits: 17 });
const listFormat = new Intl.ListFormat(locale, { type: 'unit', style: 'short' });

const paths = {
  play: 'm9 5 11 7-11 7z', pause: 'M9 5v14m6-14v14', stop: 'M6 6h12v12H6z',
  next: 'm5 5 10 7-10 7zm14 0v14', previous: 'm19 5-10 7 10 7zM5 5v14',
  volume: 'M3 9h4l5-4v14l-5-4H3zm12-1a5 5 0 0 1 0 8m2-11a9 9 0 0 1 0 14',
  mute: 'M3 9h4l5-4v14l-5-4H3zm13 1 5 5m0-5-5 5',
  shuffle: 'M3 6h3c5 0 7 12 12 12h3m-3-3 3 3-3 3M3 18h3c1 0 2-.6 3-2m6-8c1-1 2-2 3-2h3m-3-3 3 3-3 3',
  repeat: 'm17 2 4 4-4 4m4-4H7a4 4 0 0 0-4 4v1m4 11-4-4 4-4m-4 4h14a4 4 0 0 0 4-4v-1',
  repeatOne: 'm17 2 4 4-4 4m4-4H7a4 4 0 0 0-4 4v1m4 11-4-4 4-4m-4 4h14a4 4 0 0 0 4-4v-1M10 11l2-2v6',
  repeatOff: 'M3 3l18 18M10 6h11l-4-4m4 4-4 4M3 11v-1q0-2 2-3m9 11H3l4 4m-4-4 4-4m14-1v1q0 2-2 3',
  settings: 'M4 7h16M4 17h16M8 4v6m8 4v6', info: 'M12 11v6m0-10h.01M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0z',
  link: 'm10 13 4-4m-6 7-1 1a3.5 3.5 0 0 1-5-5l4-4a3.5 3.5 0 0 1 5 0m2 0 1-1a3.5 3.5 0 0 1 5 5l-4 4a3.5 3.5 0 0 1-5 0',
  plus: 'M12 5v14M5 12h14', close: 'm6 6 12 12M18 6 6 18',
  activity: 'M8 5h12M8 12h12M8 19h12M4 5h.01M4 12h.01M4 19h.01',
  alert: 'M12 3 2 20h20L12 3zm0 6v5m0 3h.01',
  up: 'm6 14 6-6 6 6', down: 'm6 10 6 6 6-6',
  grip: 'M9 5h.01M15 5h.01M9 12h.01M15 12h.01M9 19h.01M15 19h.01',
  library: 'M4 5v14m5-14v14m5-14 5 14', queue: 'M4 6h16M4 12h16M4 18h10',
  speaker: 'M9 18V5l11-2v13M9 18a3 2 0 1 1-6 0 3 2 0 1 1 6 0zm11-2a3 2 0 1 1-6 0 3 2 0 1 1 6 0z',
  screen: 'M3 5h18v13H3zm5 16h8', screenWake: 'M3 5h18v13H3zm5 16h8m-4-7V8m-3 3 3-3 3 3',
  download: 'M12 3v12m-5-5 5 5 5-5M4 16v4h16v-4',
  audioDownload: 'M8 15V5l6-2v4L8 9m0 6a2.5 2 0 1 1-5 0 2.5 2 0 1 1 5 0zm9-5v10m-4-4 4 4 4-4',
  live: 'M12 12h.01M8.5 8.5a5 5 0 0 0 0 7m7-7a5 5 0 0 1 0 7m-10-10a9 9 0 0 0 0 13m13-13a9 9 0 0 1 0 13',
  photo: 'M3 4h18v16H3zM3 16l5-5 5 5 3-3 5 5M17 8h.01',
  automatic: 'M4 4h16v16H4zM8 16l4-8 4 8m-7-2h6',
  arrow: 'M4 12h16m-6-6 6 6-6 6', check: 'm5 12 4 4L19 6',
  chip: 'M6 6h12v12H6zM9 9h6v6H9zM9 3v3m6-3v3m-6 12v3m6-3v3M3 9h3m-3 6h3m12-6h3m-3 6h3',
  clients: 'M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2m20 0v-2a4 4 0 0 0-3-3.87M13 7a4 4 0 1 1-8 0 4 4 0 0 1 8 0zm4-3.87a4 4 0 0 1 0 7.74',
  browser: 'M3 5h18v14H3zm0 4h18M6 7h.01M9 7h.01',
  refresh: 'M21 5v5h-5M3 19v-5h5m-4.5-4A9 9 0 0 1 19 6l2 4m-18 4 2 4a9 9 0 0 0 15.5-4',
  undo: 'M9 15 4 10l5-5m-5 5h10a5 5 0 0 1 0 10h-3',
  redo: 'M15 15l5-5-5-5m5 5H10a5 5 0 0 0 0 10h3',
  restart: 'M4 5v14M9 5l11 7-11 7z',
  reset: 'M3 4v6h6M3 10a9 9 0 1 1 1 7M12 7v5l3 2',
  marquee: 'M3 7V3h4m4 0h2m4 0h4v4m0 4v2m0 4v4h-4m-4 0h-2m-4 0H3v-4m0-4v-2',
  finish: 'M5 21V4m0 1c5-5 10 4 15-1v10c-5 5-10-4-15 1',
  copy: 'M9 9h12v12H9zM5 15H3V3h12v2',
  trash: 'M3 6h18M9 6V3h6v3M5 6l1 15h12l1-15M10 10v7m4-7v7',
  broom: 'm14 10 6-7m-6 7 3 3-3 3-6-6 3-3zm0 6-5 5-6-6 5-5M6 18l3-3m-1 5 3-3',
  edit: 'M4 16 16 4a2.83 2.83 0 0 1 4 4L8 20l-5 1zM14 6l4 4',
  upload: 'M12 16V3m-5 5 5-5 5 5M4 16v4h16v-4',
  save: 'M4 3h13l4 4v14H3V3zM8 3v6h8V3M7 21v-8h10v8',
  search: 'M18 10.5a7.5 7.5 0 1 1-15 0 7.5 7.5 0 0 1 15 0zM16 16l5 5',
  listPlus: 'M3 5h16M3 11h10M3 17h6m8-5v10m-5-5h10',
  insertNext: 'M3 5h18M3 12h8M3 19h18m-4-11v8m-4-4h8',
  listNext: 'M3 5h18M3 11h7M3 17h7m4-7 7 5-7 5z',
  replace: 'M3 7h17m-4-4 4 4-4 4m5 6H4m4-4-4 4 4 4',
  addFolder: 'M2 6a2 2 0 0 1 2-2h5l3 3h8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2zM12 10v7m-3.5-3.5h7',
  selectAll: 'M7 3H3v4m14-4h4v4M3 17v4h4m10 0h4v-4M7 12l3 3 7-7',
  clear: 'M3 5h17M3 11h9M3 17h6m6-4 7 7m0-7-7 7',
  minus: 'M5 12h14', left: 'm15 6-6 6 6 6', right: 'm9 6 6 6-6 6',
  back: 'M21 12H3m7-7-7 7 7 7', menu: 'M3 5h18M3 12h18M3 19h18',
  expand: 'M9 3H3v6m12-6h6v6M3 15v6h6m12-6v6h-6',
  collapse: 'M3 9h6V3m6 0v6h6M3 15h6v6m6 0v-6h6',
  eye: 'M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12zm13 0a3 3 0 1 1-6 0 3 3 0 0 1 6 0z',
  eyeOff: 'm3 3 18 18M10.6 10.6a2 2 0 0 0 2.8 2.8M9.8 5.3A10 10 0 0 1 12 5c6 0 10 7 10 7a18 18 0 0 1-3.1 3.8M6.5 6.5A19 19 0 0 0 2 12s4 7 10 7a10 10 0 0 0 5.5-1.5',
  calendar: 'M5 5h14a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2zm3-2v4m8-4v4M3 10h18',
  thumbUp: 'M7 10v12M15 5.88 14 10h5.83a2 2 0 0 1 1.92 2.56l-2.33 8A2 2 0 0 1 17.5 22H4a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2h2.76a2 2 0 0 0 1.79-1.11L12 2a3.13 3.13 0 0 1 3 3.88z',
  thumbDown: 'M17 14V2M9 18.12 10 14H4.17a2 2 0 0 1-1.92-2.56l2.33-8A2 2 0 0 1 6.5 2H20a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-2.76a2 2 0 0 0-1.79 1.11L12 22a3.13 3.13 0 0 1-3-3.88z',
  percent: 'M5 19 19 5M10 7a3 3 0 1 1-6 0 3 3 0 0 1 6 0zm10 10a3 3 0 1 1-6 0 3 3 0 0 1 6 0z',
  subtitles: 'M3 5h18v14H3zm4 6h3m4 0h3m-10 4h6m3 0h1',
  sun: 'M16 12a4 4 0 1 1-8 0 4 4 0 0 1 8 0zM12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5',
  moon: 'M21 13A9 9 0 0 1 11 3a9 9 0 1 0 10 10z',
  power: 'M12 3v9M6.3 6.3a8 8 0 1 0 11.4 0',
  powerOff: 'M3 3l18 18M12 3v5M6.3 6.3a8 8 0 0 0 11.4 11.4m2.1-3.5a8 8 0 0 0-2.1-7.9',
  system: 'M2 4h20v13H2zM12 17v4m-5 0h10',
  forward: 'M3 5l9 7-9 7zM12 5l9 7-9 7z',
  rewind: 'M21 5l-9 7 9 7zM12 5l-9 7 9 7z',
};

export function Icon({ name }) {
  return html`<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d=${paths[name]} /></svg>`;
}

export function IconButton({ icon, label, active, className = '', ...props }) {
  return html`<button type="button" class=${`icon-button ${className}`} aria-label=${label} title=${label} aria-pressed=${active} ...${props}><${Icon} name=${icon} /></button>`;
}

export const playbackModeLabels = { auto: t('Auto'), video: t('Video'), audio: t('Audio only') };
const playbackModeButtons = [['auto', 'automatic'], ['video', 'screen'], ['audio', 'speaker']];

export function PlaybackModePicker({ value = 'auto', update }) {
  return html`<div class="now-mode-options" role="group" aria-label=${t('Playback mode')}>
    ${playbackModeButtons.map(([mode, icon]) => html`<${IconButton} key=${mode} icon=${icon} label=${playbackModeLabels[mode]}
      active=${value === mode} onClick=${() => { if (value !== mode) update(mode); }} />`)}
  </div>`;
}

export function OptionButtons({ label, value, options, disabled, update }) {
  return html`<div class="option-buttons" role="group" aria-label=${label}>
    ${options.map(([id, name]) => html`<button key=${id} type="button" disabled=${disabled}
      aria-pressed=${id === value} onClick=${() => { if (id !== value) update(id); }}>${name}</button>`)}
  </div>`;
}

function VideoOptionPicker({ label, groupLabel = label, value, options, connected, update }) {
  return html`<div class="field video-option"><span aria-hidden="true">${label}</span>
    <${OptionButtons} label=${groupLabel} value=${value === true} options=${options} disabled=${!connected} update=${update} />
  </div>`;
}

const dynamicRangeOptions = [[false, t('Auto')], [true, t('SDR only')]];
export function DynamicRangePicker({ preferSdr, connected, update }) {
  return html`<${VideoOptionPicker} label=${t('Dynamic range')} value=${preferSdr} options=${dynamicRangeOptions} ...${{ connected, update }} />`;
}

const videoPriorityOptions = [[false, t('Resolution')], [true, t('Frame rate')]];
export function VideoPriorityPicker({ preferFps, connected, update }) {
  return html`<${VideoOptionPicker} label=${t('Prefer')} groupLabel=${t('video priority')} value=${preferFps} options=${videoPriorityOptions} ...${{ connected, update }} />`;
}

export function LiveBadge({ still }) {
  return still
    ? html`<span class="tag tag-warn still-badge"><${Icon} name="photo" />${t('Not live')}</span>`
    : html`<span class="tag live-badge"><${Icon} name="live" />${t('Live')}</span>`;
}

export function CacheIcon({ coverage, label }) {
  return html`<span class="cache-icon" data-coverage=${coverage} role=${label ? 'img' : undefined}
    title=${label} aria-label=${label} aria-hidden=${label ? undefined : 'true'}>
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round" aria-hidden="true">
      <path d="M4 12v5.5a8 3 0 0 0 16 0V12" fill=${coverage !== 'none' ? 'currentColor' : 'none'} />
      <path d="M4 6.5V12a8 3 0 0 0 16 0V6.5" fill=${coverage === 'full' ? 'currentColor' : 'none'} />
      <ellipse cx="12" cy="6.5" rx="8" ry="3" />
    </svg>
  </span>`;
}

const playbackCoverage = new Map([
  ['cached', 'full'], ['hit', 'full'],
  ['partially cached', 'partial'], ['partial', 'partial'],
  ['streaming', 'none'], ['miss', 'none'],
]);
const playbackCacheLabels = { full: t('Fully cached'), partial: t('Partially cached'), none: t('Streaming (not cached)') };

export function PlaybackCache({ player, cache }) {
  const initial = playbackCoverage.get(player.cache_status?.toLowerCase());
  if (!initial) return null;
  const coverage = initial === 'full' ? initial : playbackCoverage.get(cache?.status?.toLowerCase()) ?? initial;
  const reason = coverage !== 'full' && (cache?.reason || cache?.bypass_reason || player.cache_reason);
  const label = join(t('Playback cache: {status}', { status: playbackCacheLabels[coverage] }), reason && message(reason));
  return html`<${CacheIcon} coverage=${coverage} label=${label} />`;
}

export function CachedDownload({ item, media, showSaved = false }) {
  const { kind, height, fps, bytes: size, codec } = media;
  const video = kind === 'video';
  const title = item.title || item.id;
  const details = join(video && videoTier(height, fps), codecName(codec), bytes(size));
  const videoLabel = showSaved ? t('Download saved video: {title}', { title }) : t('Download video: {title}', { title });
  const audioLabel = showSaved && !video ? t('Download saved audio only: {title}', { title }) : t('Download audio only: {title}', { title });

  return html`<div class="cached-downloads">
    ${video && html`<a class="button cached-download" href=${downloadUrl('clip', item.key)} download="" draggable=${false}
      aria-label=${videoLabel} title=${join(videoLabel, details)}>
      <${Icon} name="download" /><span>${showSaved ? t('Saved video') : t('Video')}</span>
      ${height > 0 && html`<small class="cached-download-quality">${wholeNumber.format(height)}p${fps >= 50 ? ` ${frameRate(fps)}` : ''}</small>`}
    </a>`}
    <a class="button audio-download" href=${downloadUrl('clip', item.key, video ? 'audio' : undefined)} download="" draggable=${false}
      aria-label=${audioLabel} title=${video ? audioLabel : join(audioLabel, details)}>
      <${Icon} name="audioDownload" /><span>${showSaved && !video ? t('Saved audio') : t('Audio')}</span>
    </a>
  </div>`;
}

// Preact rewrites option.value when reconciling its text. Even restoring the
// same value can reset a native picker while the playback clock is ticking.
export class Choice extends Component {
  shouldComponentUpdate(next) {
    const { options, value, disabled, label } = this.props;
    return value !== next.value || disabled !== next.disabled || label !== next.label || (options !== next.options && (
      options.length !== next.options.length ||
      options.some(([id, name, unavailable], i) => id !== next.options[i][0] || name !== next.options[i][1] || unavailable !== next.options[i][2])
    ));
  }

  async change(select) {
    const value = select.value;
    const result = await this.props.update(value);
    if (result === null && select.value === value) select.value = String(this.props.value);
  }

  render({ value, options, disabled, label }) {
    return html`<select aria-label=${label} value=${String(value)} disabled=${disabled}
      onChange=${(event) => this.change(event.currentTarget)}>
      ${options.map(([id, name, unavailable]) => html`<option value=${String(id)} key=${id} disabled=${unavailable}>${name}</option>`)}
    </select>`;
  }
}

export function asText(value) {
  if (value === true) return t('Yes');
  if (value === false) return t('No');
  if (Array.isArray(value)) return value.length ? listFormat.format(value.map(asText)) : t('None reported');
  if (value && typeof value === 'object') return Object.entries(value).map(([field, item]) => t('{field}: {value}', { field, value: asText(item) })).join(' · ');
  if (typeof value === 'number' && Number.isFinite(value)) return technicalNumber.format(value);
  return value == null || value === '' ? t('Not reported') : String(value);
}

export function time(seconds) {
  const value = Number.isFinite(seconds) ? Math.max(0, Math.floor(seconds)) : 0;
  const minute = Math.floor(value / 60) % 60;
  const second = clockDigits.format(value % 60);
  return value >= 3600 ? `${wholeNumber.format(Math.floor(value / 3600))}:${clockDigits.format(minute)}:${second}` : `${wholeNumber.format(minute)}:${second}`;
}

const byteUnits = [t('unit|B'), t('unit|KiB'), t('unit|MiB'), t('unit|GiB'), t('unit|TiB')];

export function bytes(size) {
  if (!Number.isFinite(size)) return t('Not reported');
  if (size < 1024) return `${wholeNumber.format(size)} ${byteUnits[0]}`;
  const unit = Math.min(byteUnits.length - 1, Math.floor(Math.log(size) / Math.log(1024)));
  return `${fileSize.format(size / 1024 ** unit)} ${byteUnits[unit]}`;
}

export function Artwork({ item, large = false }) {
  const [failed, setFailed] = useState(null);
  const live = item?.provider === 'live';
  let src;
  if (item?.provider === 'immich') {
    src = photoImageUrl(item.album, item.id);
  } else if (!live && item?.thumbnail) {
    try {
      const url = new URL(item.thumbnail, location.href);
      if (url.origin === location.origin || url.protocol === 'https:') src = url.href;
    } catch { /* Missing or malformed art is optional. */ }
  }
  return html`<div class=${`artwork ${large ? 'artwork-large' : ''}`}>
    <${Icon} name=${live ? 'live' : item?.provider === 'immich' ? 'photo' : large ? 'play' : 'speaker'} />
    ${src && failed !== src && html`<img src=${src} alt="" decoding="async" loading=${large ? 'eager' : 'lazy'} referrerpolicy="no-referrer" onError=${() => setFailed(src)} />`}
  </div>`;
}

export function clientIdLabel(id, address) {
  return /^\d+$/.test(id) ? t('Client #{id} · {address}', { id, address }) : address;
}

export function Notice({ notice, status, recent, open, toggle }) {
  const { error, text } = notice ?? {};
  const summary = text || status || t('Activity');
  const action = text
    ? open ? t('Hide activity: {text}', { text }) : t('Show activity: {text}', { text })
    : open ? t('Hide activity') : t('Show activity');
  const label = status ? t('{action}. Service status: {status}', { action, status }) : action;
  return html`<button id="activity-toggle" type="button" class=${`notice${error ? ' error' : recent ? ' recent' : ''}`}
    aria-label=${label} title=${label} aria-expanded=${open} aria-controls="activity-log" onClick=${toggle}>
    <${Icon} name=${error ? 'alert' : 'activity'} /><span class="notice-text">${summary}</span>
  </button>
  <span class="sr-only" role="status">${!error && (text || status)}</span>
  <span class="sr-only" role="alert">${error && text}</span>`;
}

export function Details({ rows }) {
  return html`<dl class="facts">${rows.map(([label, value, format = asText]) => html`<div key=${label}><dt>${label}</dt><dd>${format(value)}</dd></div>`)}</dl>`;
}

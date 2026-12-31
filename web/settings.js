import { Component, html, useLayoutEffect, useRef, useState } from './vendor/preact-htm.module.js';
import { bytes, Choice, Details, DynamicRangePicker, Icon, IconButton, OptionButtons, PlaybackCache, PlaybackModePicker, playbackModeLabels, VideoPriorityPicker } from './ui.js';
import { activeAudioOutput, androidRemoteHint, cecSetupHint, join, recommendationEvidence, recommendationTitle } from './capability.js';
import { ConfirmAction } from './confirm.js';
import { ImmichSettings } from './photo-settings.js';
import { defaultSponsorCategories, sponsorCategories } from './sponsorblock.js';
import { locale, message, t } from './i18n.js';

const remoteActions = [
  ['up', t('Up')], ['down', t('Down')], ['left', t('Left')], ['right', t('Right')], ['ok', t('OK')], ['back', t('Back')], ['menu', t('Menu')],
  ['play', t('verb|Play')], ['pause', t('Pause')], ['toggle', t('Play / pause')], ['previous', t('Previous')], ['next', t('Next')],
  ['rewind', t('Rewind')], ['fast_forward', t('Fast forward')], ['stop', t('Stop')],
  ['volume_up', t('Volume up')], ['volume_down', t('Volume down')], ['mute', t('Mute')],
];
const remoteLabels = new Map([...remoteActions, ['channel_up', t('Channel up')], ['channel_down', t('Channel down')]]);
const themes = [['dark', t('Dark'), 'moon'], ['light', t('Light'), 'sun']];
const browserThemes = [['system', t('Match device'), 'system'], ...themes];
const heights = [0, 360, 480, 720, 1080, 1440, 2160];
const [sponsorHelpBefore, sponsorHelpAfter] = t('Checked categories skip automatically. Unchecked categories still appear in muted colors on the timeline. Uncheck all categories to turn off auto-skip; LineUp still looks up markers from {sponsorBlock}.', { sponsorBlock: '\0' }).split('\0');

function SelectField({ label, value, options, update }) {
  if (options.length <= 4) return html`<div class="field">${label}<${OptionButtons} ...${{ label, value, options, update }} /></div>`;
  return html`<label class="field">${label}<${Choice} ...${{ value, options, update }} /></label>`;
}

function ThemePicker({ id, label, value, options, update }) {
  return html`<div class="field" role="group" aria-labelledby=${id}>
    <span id=${id}>${label}</span>
    <div class="actions theme-options">${options.map(([option, name, icon]) => html`<button key=${option} type="button" aria-pressed=${option === value} onClick=${() => update(option)}><${Icon} name=${icon} />${name}</button>`)}</div>
  </div>`;
}

function Switch({ label, checked, disabled, describedBy, update }) {
  return html`<label class="switch"><input type="checkbox" checked=${checked} disabled=${disabled} aria-describedby=${describedBy} onChange=${(event) => update(event.currentTarget.checked)} /><span>${label}</span></label>`;
}

const preferenceLimit = 8;
const languageNames = new Intl.DisplayNames(locale, { type: 'language', languageDisplay: 'standard', fallback: 'none' });
const languageOrder = new Intl.Collator(locale);
function languageName(tag) {
  if (tag === 'und') return t('Unspecified language');
  // YouTube tags can contain subtags that Intl doesn't recognize.
  try {
    const name = languageNames.of(tag);
    if (name) return name;
  } catch (error) {
    if (!(error instanceof RangeError)) throw error;
  }
  return t('Language ({tag})', { tag });
}

const languages = `af am ar az be bg bn bs ca cs cy da de de-at de-ch de-de el en en-au en-ca en-gb en-in en-us
  es es-419 es-es es-mx et eu fa fi fil fr fr-ca fr-fr ga gl gu he hi hr hu hy id is it ja ka kk km kn ko
  lt lv mk ml mn mr ms my ne nl no pa pl pt pt-br pt-pt ro ru sk sl sq sr sr-latn sv sw ta te th tr uk ur
  uz vi yue zh zh-cn zh-hans zh-hant zh-hk zh-tw`
  .split(/\s+/).map((tag) => [tag, languageName(tag)]).sort((a, b) => languageOrder.compare(a[1], b[1]));
const chooseLanguage = ['', t('Choose…'), true];
languages.push(['und', languageName('und')], ['other', t('Other language…')]);
const subtitleLanguages = [chooseLanguage, ...languages];
const audioLanguages = [chooseLanguage, ['original', t('Original (any language)')], ...languages];
const audioRoles = [
  ['main', t('Main')], ['original', t('Original')], ['dub', t('Dubbed')], ['auto', t('Auto-dubbed')],
  ['description', t('Audio description')], ['secondary', t('Secondary')],
];
const audioTypes = [...audioRoles, ...audioRoles.map(([role, name]) => [`${role}_drc`, t('{name} · stable volume', { name })])];
const subtitleTypes = [['manual', t('Manual')], ['auto', t('Auto-generated')], ['translated', t('Auto-translated')]];

function preferenceLabel(id) {
  if (id === 'original') return t('Original audio (any language)');
  const [kind, first, second, drc] = id.split('_');
  const audio = kind === 'audio';
  const type = audio ? second + (drc ? '_drc' : '') : first;
  const [, label] = (audio ? audioTypes : subtitleTypes).find(([key]) => key === type);
  return t('{language} · {type}', { language: languageName(audio ? first : second), type: label });
}

function AddPreference({ audio, items, busy, add }) {
  const [language, setLanguage] = useState('');
  const [code, setCode] = useState('');
  const types = audio ? audioTypes : subtitleTypes;
  const [type, setType] = useState(types[0][0]);
  const other = language === 'other';
  const tag = other ? code.trim().toLowerCase() : language;
  const original = audio && language === 'original';
  const valid = original || (tag.length <= 48 && /^[a-z]{2,8}(-[a-z0-9]{1,8})*$/.test(tag));
  const id = original ? 'original' : audio ? `audio_${tag}_${type}` : `sub_${type}_${tag}`;
  const full = items.length >= preferenceLimit;
  const duplicate = items.includes(id);
  const hint = full ? t('Limit of {limit} reached. Remove a preference to add another.', { limit: preferenceLimit.toLocaleString(locale) })
    : duplicate ? t('Already in the list.') : other && (valid ? languageName(tag) : t('Use a language code such as fr-CA or zh-Hant.'));
  const disabled = !valid || full || duplicate || busy;
  return html`<form class="language-form" onSubmit=${(event) => { event.preventDefault(); if (!disabled) add(id); }}>
    <${SelectField} label=${audio ? t('Audio language') : t('Subtitle language')} value=${language} options=${audio ? audioLanguages : subtitleLanguages} update=${setLanguage} />
    ${other && html`<label class="field">${t('Language code')}<input type="text" maxlength="48" required autocapitalize="off" spellcheck="false"
      value=${code} onInput=${(event) => setCode(event.currentTarget.value)} /></label>`}
    <div class="language-add">
      ${!original && html`<${SelectField} label=${audio ? t('Audio type') : t('Subtitle type')} value=${type} options=${types} update=${setType} />`}
      <button type="submit" aria-label=${audio ? t('Add audio preference') : t('Add subtitle preference')} disabled=${disabled}><${Icon} name="plus" />${t('Add')}</button>
    </div>
    <small class="muted" role="status">${hint}</small>
  </form>`;
}

function sameOrder(a, b) {
  return a === b || (a.length === b.length && a.every((value, i) => value === b[i]));
}

class LanguagePreferences extends Component {
  state = { busy: false, reset: false };

  shouldComponentUpdate({ items, enabled }, state) {
    return this.state !== state || this.props.enabled !== enabled || !sameOrder(this.props.items, items);
  }

  // A move (also from another controller) can detach a focused button.
  getSnapshotBeforeUpdate() {
    return this.base.contains(document.activeElement) ? document.activeElement : null;
  }

  componentDidUpdate(previous, _, focus) {
    if (!sameOrder(previous.items, this.props.items) && (this.state.busy || this.state.reset)) {
      this.setState({ busy: false, reset: false });
    }
    if (focus && document.activeElement === document.body) {
      const button = focus.isConnected && (focus.disabled ? focus.closest('li')?.querySelector('button:enabled') : focus);
      (button || this.base.querySelector('select')).focus({ preventScroll: true });
    }
  }

  async save(next) {
    if (this.state.busy) return;
    const { audio, items, update } = this.props;
    const patch = audio ? { audio_preferences: next } : { subtitle_preferences: next };
    if (!audio && (!items.length || !next.length)) patch.subtitles_enabled = next.length > 0;
    // Do not build another edit from the old order before the shared snapshot arrives.
    this.setState({ busy: true });
    if (!await update(patch)) this.setState({ busy: false });
  }

  move(index, offset) {
    const next = this.props.items.slice();
    const to = index + offset;
    [next[index], next[to]] = [next[to], next[index]];
    this.save(next);
  }

  render({ audio, items, enabled, update }, { reset, busy }) {
    const title = audio ? t('Audio') : t('Subtitles');
    const kind = audio ? 'audio' : 'subtitle';
    const heading = `${kind}-preferences-title`;
    return html`<div class="language-group" role="group" aria-labelledby=${heading}>
      <div class="language-heading">
        <h4 id=${heading}><${Icon} name=${audio ? 'speaker' : 'subtitles'} />${title}</h4>
        ${!audio && html`<${Switch} label=${t('Show subtitles')} checked=${enabled} disabled=${!items.length}
          update=${(subtitles_enabled) => update({ subtitles_enabled })} />`}
        ${items.length > 0 && html`<${ConfirmAction} icon="reset" text=${t('Reset')} label=${audio ? t('Reset audio preferences') : t('Reset subtitle preferences')}
          action=${audio ? t('Clear all audio preferences') : t('Clear all subtitle preferences')}
          cancelLabel=${audio ? t('Cancel resetting audio preferences') : t('Cancel resetting subtitle preferences')}
          armed=${reset} busy=${busy} onToggle=${() => this.setState({ reset: !reset })} onConfirm=${() => this.save([])} />`}
      </div>
      ${items.length ? html`<ol class="language-list" aria-label=${audio ? t('Audio priority') : t('Subtitles priority')}>${items.map((id, i) => {
        const label = preferenceLabel(id);
        return html`<li key=${id}>
          <span>${label}</span>
          <${IconButton} icon="up" label=${t('Move {label} up', { label })} disabled=${!i} aria-disabled=${busy || undefined} onClick=${() => this.move(i, -1)} />
          <${IconButton} icon="down" label=${t('Move {label} down', { label })} disabled=${i === items.length - 1} aria-disabled=${busy || undefined} onClick=${() => this.move(i, 1)} />
          <${IconButton} icon="close" label=${t('Remove {label}', { label })} aria-disabled=${busy || undefined} onClick=${() => this.save(items.filter((value) => value !== id))} />
        </li>`;
      })}</ol>` : html`<small class="muted">${audio ? t('Using original or default audio.') : t('Add a language to turn on subtitles.')}</small>`}
      <${AddPreference} ...${{ audio, items, busy }} add=${(id) => this.save([...items, id])} />
    </div>`;
  }
}

function CacheSettings({ settings, cache, player, update, run, youtubeLive }) {
  const percent = settings.cache_percent ?? 20;
  const gib = settings.cache_gib ?? 0;
  const mode = gib ? 'fixed' : percent ? 'auto' : 'off';
  const [desired, setDesired] = useState(null);
  const [amount, setAmount] = useState(null);
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const selected = desired ?? mode;
  const limit = amount ?? (selected === 'fixed' ? gib || 1 : percent || 20);
  async function apply(event) {
    event.preventDefault();
    const result = await update({ cache_percent: selected === 'auto' ? Number(limit) : 0, cache_gib: selected === 'fixed' ? Number(limit) : 0 });
    if (result) { setDesired(null); setAmount(null); }
  }
  async function clearCache(event, trigger) {
    const control = event.currentTarget;
    setBusy(true);
    if (await run('clear_cache', {}, { success: t('Cache cleared.') })) {
      if (document.activeElement === control) trigger.focus({ preventScroll: true });
      setConfirm(false);
    }
    setBusy(false);
  }
  const reason = cache.reason || cache.bypass_reason || player.cache_reason;
  return html`<section class="settings-block stack" aria-labelledby="cache-title">
    <div><h3 id="cache-title">${t('Replay cache')}</h3><p class="muted">${t('Retains eligible clips and Immich media for replay on this device. Clearing it also removes offline album media. Playlists are stored separately.')}</p></div>
    ${cache.limit > 0 && html`<progress value=${Math.min(cache.used || 0, cache.limit)} max=${cache.limit} aria-label=${t('Cache used')}></progress>`}
    <${Details} rows=${[
      [t('Used'), bytes(cache.used)], [t('Effective limit'), bytes(cache.limit)], [t('Disk free'), bytes(cache.free)], [t('Entries'), cache.entries],
      [t('Hits'), cache.hits], [t('Misses'), cache.misses], [t('Location'), cache.location ?? cache.path],
      ...(youtubeLive ? [] : [
        [t('Current playback'), player.cache_status, (status) => status ? html`<${PlaybackCache} ...${{ cache, player }} />` : t('Not reported')],
        [t('Cache bypass'), reason && message(reason)],
      ]),
    ]} />
    <form class="settings-form" onSubmit=${apply}>
      <${SelectField} label=${t('Cache policy')} value=${selected} options=${[['auto', t('Free space %')], ['fixed', t('Fixed GiB')], ['off', t('Off')]]} update=${(value) => { setDesired(value); setAmount(null); }} />
      ${selected !== 'off' && html`<label class="field">${selected === 'fixed' ? t('Limit (GiB)') : t('Available-space share (%)')}<input type="number" required min="1" max=${selected === 'auto' ? 100 : 100000} step="1" value=${limit} onInput=${(event) => setAmount(event.currentTarget.value)} /></label>`}
      <button type="submit"><${Icon} name="check" />${t('Apply cache policy')}</button>
    </form>
    <div><${ConfirmAction} icon="trash" label=${t('Clear cache')} text=${t('Clear cache…')} armed=${confirm} busy=${busy}
      action=${t('Clear cached media without deleting playlists')} cancelLabel=${t('Cancel clearing the cache')}
      onToggle=${() => setConfirm(!confirm)} onConfirm=${clearCache} /></div>
  </section>`;
}

export default function Settings({ snapshot, run, notify, showDiagnostics, theme, setTheme, active, connected, photoSetupRequest, youtubeLive }) {
  const { settings = {}, device = {}, cache = {}, player = {}, remote, immich, tv } = snapshot;
  const android = device.android === true;
  const openedPhotoSettings = useRef(0);
  useLayoutEffect(() => {
    if (active && photoSetupRequest !== openedPhotoSettings.current) {
      openedPhotoSettings.current = photoSetupRequest;
      document.getElementById('immich-settings')?.focus();
    }
  }, [active, photoSetupRequest]);
  const [dim, setDim] = useState(null);
  const [sleep, setSleep] = useState(null);
  const [remoteKey, setRemoteKey] = useState('up');
  const [remoteTarget, setRemoteTarget] = useState(null);
  const update = (patch) => run('settings', { patch });
  async function applyTimers(event) {
    event.preventDefault();
    const patch = {};
    if (dim !== null) patch.dim_seconds = Number(dim);
    if (!android && sleep !== null) patch.sleep_seconds = Number(sleep);
    if (await update(patch)) {
      setDim(null);
      setSleep(null);
    }
  }
  const mode = settings.mode ?? 'auto';
  const categories = settings.categories ?? defaultSponsorCategories;
  const map = settings.remote_map ?? {};
  const keys = new Map(remoteLabels);
  for (const key of Object.keys(map)) if (!keys.has(key)) keys.set(key, key);
  if (remote && !keys.has(remote)) keys.set(remote, remote);
  const defaultMapping = map[remoteKey] === 'previous_track' ? 'previous' : map[remoteKey] ?? '';
  const selectedMapping = remoteTarget ?? defaultMapping;
  const resolutions = [...new Set([...heights, settings.max_height || 0])].sort((a, b) => a - b);
  let audioOutput;
  let savedSinkUnavailable = false;
  if (!android) {
    const currentSink = settings.audio_device ?? 'auto';
    const audioSinks = new Map([['auto', t('Automatic (recommended)')]]);
    for (const { id, name } of device.audio_devices ?? []) {
      if (id) audioSinks.set(id, name);
    }
    const preferredSink = currentSink === 'auto' && audioSinks.get(device.auto_audio_device);
    const activeSink = snapshot.presentation?.audio_sink || activeAudioOutput(player);
    savedSinkUnavailable = !audioSinks.has(currentSink);
    if (savedSinkUnavailable) audioSinks.set(currentSink, t('Saved output (not available)'));
    audioOutput = html`<div class="stack">
      <${SelectField} label=${t('Audio output')} value=${currentSink} options=${[...audioSinks]} update=${(audio_device) => update({ audio_device })} />
      ${preferredSink && preferredSink !== activeSink && html`<p class="muted">${t('Preferred audio output')}: ${preferredSink}</p>`}
      ${activeSink && html`<p role="status">${t('Active audio output')}: <strong>${activeSink}</strong></p>`}
    </div>`;
  }
  return html`<div class="view-stack">
    <header class="view-heading"><div><p class="eyebrow">${t('Preferences')}</p><h2>${t('Settings')}</h2><p>${t('Set up this browser, shared playback, and the TV display.')}</p></div><span class="view-icon"><${Icon} name="settings" /></span></header>
    <div class="settings-layout">
    <div class="settings-stack">
    <section class="settings-block stack" aria-labelledby="appearance-title">
      <div><h3 id="appearance-title">${t('Appearance')}</h3><p class="muted">${t('The browser theme is saved locally. The TV theme applies to the shared screen.')}</p></div>
      <div class="theme-grid">
        <${ThemePicker} id="browser-theme-title" label=${t('Browser theme')} value=${theme} options=${browserThemes} update=${setTheme} />
        <${ThemePicker} id="tv-theme-title" label=${t('TV theme')} value=${settings.tv_theme ?? 'dark'} options=${themes} update=${(tv_theme) => update({ tv_theme })} />
      </div>
    </section>
    <section class="settings-block stack" aria-labelledby="output-title"><div><h3 id="output-title">${t('Playback & display')}</h3><p class="muted">${t('These settings apply to everyone using this player. Auto follows the device recommendation.')}</p>
      ${device.recommended && html`<p>${t('Recommended: {recommendation}', { recommendation: join(recommendationTitle(device), recommendationEvidence(device)) })}</p>`}
      ${!android && device.mpv_available === false ? html`<p class="muted">${t('Install mpv on the LineUp device before playing media.')}</p>`
        : device.display === false && html`<p class="muted">${t('Without a display, LineUp plays audio only.')}</p>`}
    </div>
      <div class="settings-grid">
        <div class="field">
          <span>${t('Mode · {mode}', { mode: playbackModeLabels[mode] })}</span>
          <${PlaybackModePicker} value=${mode} update=${(mode) => update({ mode })} />
        </div>
        <${SelectField} label=${t('Maximum video resolution')} value=${settings.max_height ?? 0} options=${resolutions.map((size) => [size, size ? `${size}p` : t('Automatic')])} update=${(size) => update({ max_height: Number(size) })} />
        ${audioOutput}
        <${SelectField} label=${t('Show on TV in audio mode')} value=${settings.scenes ?? 'auto'} options=${[['auto', t('Automatic')], ['artwork', t('Artwork only')], ['clips', t('Scene clips')]]} update=${(scenes) => update({ scenes })} />
      </div>
      ${savedSinkUnavailable && html`<p class="muted">${t('Reconnect the saved audio output, or select Automatic or another available output.')}</p>`}
      <div class="stack">
        <${VideoPriorityPicker} preferFps=${settings.prefer_fps} connected=${connected} update=${(prefer_fps) => update({ prefer_fps })} />
        <p class="muted">${t('Frame rate favors smoother motion, even at a lower resolution. The resolution limit still applies.')}</p>
      </div>
      ${android && html`<div class="stack">
        <${DynamicRangePicker} preferSdr=${settings.prefer_sdr} connected=${connected} update=${(prefer_sdr) => update({ prefer_sdr })} />
        <p class="muted">${t('HDR looks washed out? Try SDR only. This changes the YouTube stream, not the TV picture mode.')}</p>
        <div>
          <${Switch} label=${t('Experimental D65 white-point correction')} checked=${settings.correct_white_point === true} disabled=${!connected}
            describedBy="white-point-help" update=${(correct_white_point) => update({ correct_white_point })} />
          <p class="muted" id="white-point-help">${t('Fixes a specific error in HDR stream metadata where both mastering white-point coordinates are 0.3127. It does not change pixel values or calibrate the TV. Changing this setting can restart the video at its current position.')}</p>
        </div>
      </div>`}
      <${Switch} label=${t('Boost quiet audio in slideshow videos')} checked=${settings.slideshow_audio_boost ?? false} update=${(slideshow_audio_boost) => update({ slideshow_audio_boost })} />
      ${!android && html`<${Switch} label=${t('Use hardware decoding when available')} checked=${settings.hwdec ?? true} update=${(hwdec) => update({ hwdec })} />`}
      <${Switch} label=${t('Resume playback automatically after restart')} checked=${settings.autoplay ?? false} update=${(autoplay) => update({ autoplay })} />
      ${!android && html`<${Switch} label=${t('Wake TV and switch input on Play')} checked=${settings.wake_on_play ?? true} update=${(wake_on_play) => update({ wake_on_play })} />`}
      <form class="settings-form" onSubmit=${applyTimers}>
        <label class="field">${t('Dim idle screen (seconds)')}<input type="number" min="0" max="100000" step="1" required aria-describedby="tv-timer-help" value=${dim ?? settings.dim_seconds ?? 300} onInput=${(event) => setDim(event.currentTarget.value)} /></label>
        ${!android && html`<label class="field">${t('TV standby (idle seconds)')}<input type="number" min="0" max="86400" step="1" required aria-describedby="tv-timer-help" value=${sleep ?? settings.sleep_seconds ?? 0} onInput=${(event) => setSleep(event.currentTarget.value)} /></label>`}
        <button type="submit" disabled=${!connected || (dim === null && (android || sleep === null))}><${Icon} name="check" />${t('Set TV timers')}</button>
      </form>
      <p class="muted" id="tv-timer-help">${android ? t('Set to 0 to turn off idle dimming.')
        : `${t('Set either timer to 0 to turn it off. TV standby only takes effect when LineUp is paused or idle. It never shuts down the player.')} ${tv?.power === 'unavailable' ? t('Standby needs HDMI-CEC, which is currently unavailable.') : t('Standby needs HDMI-CEC.')}`}</p>
    </section>
    <section class="settings-block stack" aria-labelledby="languages-title">
      <div><h3 id="languages-title">${t('YouTube languages')}</h3><p class="muted">${t('Shared across all controllers. Each clip tries these preferences in order. Tracks you choose during playback move to the top. Turning subtitles off keeps your list.')}</p></div>
      <${LanguagePreferences} audio items=${settings.audio_preferences ?? []} update=${update} />
      <${LanguagePreferences} items=${settings.subtitle_preferences ?? []} enabled=${settings.subtitles_enabled ?? false} update=${update} />
    </section>
    <${CacheSettings} ...${{ settings, cache, player, update, run, youtubeLive }} />
    </div>
    <div class="settings-stack">
    ${active && html`<${ImmichSettings} key=${immich?.epoch} ...${{ immich, connected, notify }} />`}
    <section class="settings-block stack" aria-labelledby="sponsor-title">
      <div><h3 id="sponsor-title">SponsorBlock</h3><p class="muted">${sponsorHelpBefore}<a href="https://sponsor.ajay.app/" target="_blank" rel="noreferrer">SponsorBlock</a>${sponsorHelpAfter}</p></div>
      <div class="settings-grid" role="group" aria-labelledby="sponsor-title">${sponsorCategories.map(([id, label]) => {
        const checked = categories.includes(id);
        return html`<${Switch} key=${id} label=${html`<span class="sponsor-setting" data-sponsor-category=${id} data-sponsor-skip=${String(checked)}><span class="sponsor-swatch" aria-hidden="true"></span>${label}</span>`}
          checked=${checked} update=${(enabled) => update({ categories: enabled ? [...categories, id] : categories.filter((entry) => entry !== id) })} />`;
      })}</div>
    </section>
    <section class="settings-block stack" aria-labelledby="remote-title">
      <div><h3 id="remote-title">${t('TV remote mapping')}</h3><p class="muted">${t('Change what a physical TV remote key does in LineUp. This does not change the browser remote.')}</p></div>
      <${Details} rows=${[
        ...(!android ? [['HDMI-CEC', device.cec ? message(device.cec) : t('Not checked yet')]] : []),
        [t('Last TV remote key'), remoteLabels.get(remote) || remote || t('None received')],
      ]} />
      <form class="settings-form" onSubmit=${async (event) => {
        event.preventDefault();
        const remote_map = { ...map };
        if (selectedMapping) remote_map[remoteKey] = selectedMapping; else delete remote_map[remoteKey];
        if (await update({ remote_map })) setRemoteTarget(null);
      }}>
        <${SelectField} label=${t('Remote key')} value=${remoteKey} options=${[...keys]} update=${(key) => { setRemoteKey(key); setRemoteTarget(null); }} />
        <${SelectField} label=${t('Action')} value=${selectedMapping} options=${[['', t('Use original action')], ...remoteActions]} update=${setRemoteTarget} />
        <button type="submit" disabled=${!connected || selectedMapping === defaultMapping}><${Icon} name="check" />${t('Apply mapping')}</button>
      </form>
      <p class="muted">${android ? androidRemoteHint() : cecSetupHint(device.cec)}</p>
      <div><button type="button" onClick=${showDiagnostics}>${t('Open hardware diagnostics')} <${Icon} name="arrow" /></button></div>
    </section>
    </div>
    </div>
  </div>`;
}

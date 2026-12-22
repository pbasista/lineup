import { createContext, html, useCallback, useContext, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { cachedMediaFor, command } from './api.js';
import { frameRate, join } from './capability.js';
import { clipAction, useClipDrag, useClipMarquee } from './clip-gestures.js';
import { ConfirmAction } from './confirm.js';
import { locale, n, t } from './i18n.js';
import { Artwork, CachedDownload, CacheIcon, Choice, Icon, IconButton, LiveBadge, time } from './ui.js';

const empty = [];
const emptySelection = new Set();
const noSelectedClips = { keys: empty, selection: emptySelection, firstSelected: -1, lastSelected: -1 };
const selectionPrefix = 'lineup.track-selection.';
const selections = new Map();
const selectionEvents = new EventTarget();
const playbackPosition = createContext(undefined);
const cacheLabels = {
  full: t('Playback cache: Fully cached'), partial: t('Playback cache: Partially cached'), none: t('Playback cache: Not cached'),
};
const clipStatuses = {
  queued: t('queued'), ready: t('ready'), private: t('private'), deleted: t('deleted'),
  unavailable: t('unavailable'), playing: t('playing'),
};
const repeatOptions = [['off', 'repeatOff', t('No repeat')], ['one', 'repeatOne', t('Repeat clip')], ['all', 'repeat', t('Repeat list')]];
const stillSeconds = { min: 5, max: 300, default: 15 };
const normalize = (text) => text.trim().toLocaleLowerCase(locale);
const integer = new Intl.NumberFormat(locale);
const playCount = (count) => n('{count} play', '{count} plays', count);
const playable = ({ status }) => status !== 'private' && status !== 'deleted' && status !== 'unavailable';
const activeImportTargets = new Set(['now', 'next', 'queue']);

export const queueName = t('Queue');
export const listIsActive = (playlist, activePlaylist = '') => playlist === activePlaylist;
export const listTarget = (playlist) => playlist || 'standalone';

export function scrollListRow(viewport, row) {
  if (!row || !viewport.clientHeight) return;
  const box = viewport.getBoundingClientRect();
  const top = box.top + viewport.clientTop;
  const left = box.left + viewport.clientLeft;
  const rect = row.getBoundingClientRect();
  // Leave context on both sides of an offscreen item. The playlist rail
  // scrolls sideways on small screens; never scroll the outer page.
  if (rect.top < top || rect.bottom > top + viewport.clientHeight) {
    viewport.scrollTop += rect.top - top - (viewport.clientHeight - rect.height) / 2;
  }
  if (rect.left < left || rect.right > left + viewport.clientWidth) {
    viewport.scrollLeft += rect.left - left - (viewport.clientWidth - rect.width) / 2;
  }
}

function revealClipInPanel(viewport, row) {
  const panel = viewport.closest('[role="tabpanel"]');
  for (let ancestor = viewport.parentElement; panel?.contains(ancestor); ancestor = ancestor.parentElement) {
    if (ancestor.scrollHeight <= ancestor.clientHeight) continue;
    const { overflowY } = getComputedStyle(ancestor);
    if (overflowY !== 'auto' && overflowY !== 'scroll') continue;
    const top = ancestor.getBoundingClientRect().top + ancestor.clientTop;
    const rect = row.getBoundingClientRect();
    const start = rect.top - top;
    const end = rect.bottom - top - ancestor.clientHeight;
    // Scroll each clipping parent only as far as needed to show the row.
    if (start < 0 && end <= 0) ancestor.scrollTop += Math.max(start, end);
    else if (end > 0 && start >= 0) ancestor.scrollTop += Math.min(start, end);
  }
}

export function importsForList(imports, playlist, activePlaylist) {
  const target = listTarget(playlist);
  const usesActiveTargets = !playlist && !activePlaylist;
  return imports.filter((job) => job.target === target || (usesActiveTargets && activeImportTargets.has(job.target)));
}

export function ClearPlaylist({ playlist, name, canClear, connected, active, reset, heading, run, onArm }) {
  const [armed, setArmed] = useState(false);
  const [busy, setBusy] = useState(false);
  const controls = useRef(null);
  const enabled = connected && canClear;
  const confirming = armed && (enabled || busy) && active && !reset;

  useLayoutEffect(() => {
    if (!armed || confirming) return;
    if (active && controls.current.contains(document.activeElement)) heading.current?.focus({ preventScroll: true });
    setArmed(false);
  }, [active, armed, confirming, heading]);

  async function clear() {
    if (!confirming || busy) return;
    setBusy(true);
    const result = await run('clear', { playlist: listTarget(playlist) }, { success: t('{name} cleared.', { name }) });
    if (result) {
      if (controls.current?.contains(document.activeElement)) heading.current?.focus({ preventScroll: true });
      setArmed(false);
    }
    setBusy(false);
  }

  return html`<span class="playlist-clear" ref=${controls} hidden=${!canClear && !busy}>
    <${ConfirmAction} icon="broom" className="playlist-clear-button" label=${t('Clear {name}', { name })} armed=${confirming} end=${true}
      disabled=${!enabled} busy=${busy} action=${t('Clear all clips and cancel any pending imports in “{name}”', { name })}
      cancelLabel=${t('Cancel clearing “{name}”', { name })} onConfirm=${clear}
      onToggle=${() => { if (!confirming) onArm(); setArmed(!confirming); }} />
  </span>`;
}

export function copyTracks(run, source, target, move, destinationName) {
  const count = source.keys.length;
  if (!count || source.playlist === target) return null;
  const success = destinationName ? (move
    ? n('Moved {count} clip to {name}.', 'Moved {count} clips to {name}.', count, { name: destinationName })
    : n('Copied {count} clip to {name}.', 'Copied {count} clips to {name}.', count, { name: destinationName }))
    : move ? n('Moved {count} clip to the active list.', 'Moved {count} clips to the active list.', count)
      : n('Copied {count} clip to the active list.', 'Copied {count} clips to the active list.', count);
  return run('copy', {
    playlist: listTarget(source.playlist), keys: source.keys, target: listTarget(target), ...(move && { move: true }),
  }, { success });
}

function readSelection(storageKey) {
  if (selections.has(storageKey)) return selections.get(storageKey);
  let selected = emptySelection;
  try {
    const keys = JSON.parse(localStorage.getItem(storageKey));
    if (Array.isArray(keys) && keys.length) selected = new Set(keys);
  } catch { /* Selection still works when storage is denied or was cleared. */ }
  if (selected.size) selections.set(storageKey, selected);
  return selected;
}

window.addEventListener('storage', (event) => {
  if (event.storageArea !== localStorage || (event.key !== null && !event.key.startsWith(selectionPrefix))) return;
  for (const key of event.key === null ? [...selections.keys()] : [event.key]) {
    selections.delete(key);
    selectionEvents.dispatchEvent(new Event(key));
  }
});

function useListSelection(playlist) {
  const storageKey = selectionPrefix + playlist;
  const [selected, setSelected] = useState(() => readSelection(storageKey));
  useLayoutEffect(() => {
    const update = () => setSelected(readSelection(storageKey));
    selectionEvents.addEventListener(storageKey, update);
    update();
    return () => selectionEvents.removeEventListener(storageKey, update);
  }, [storageKey]);
  const persist = useCallback((update) => {
    const previous = readSelection(storageKey);
    const next = typeof update === 'function' ? update(previous) : update;
    if (next === previous) return;
    selections.set(storageKey, next);
    try {
      if (next.size) localStorage.setItem(storageKey, JSON.stringify([...next]));
      else {
        localStorage.removeItem(storageKey);
        selections.delete(storageKey);
      }
    } catch { /* Keep selection in memory when storage fails. */ }
    selectionEvents.dispatchEvent(new Event(storageKey));
  }, [storageKey]);
  return [selected, persist];
}

function RepeatLimit({ playlist, repeatLimit, run }) {
  const [draft, setDraft] = useState(null);
  function commit(event) {
    if (draft === null) return;
    const value = event.currentTarget.valueAsNumber;
    setDraft(null);
    if (event.currentTarget.validity.valid && Number.isSafeInteger(value) && value !== repeatLimit) {
      run('playlist_options', { playlist, repeat_limit: value });
    }
  }
  return html`<label class="list-repeat-limit" title=${t('Number of extra repeats. 0 means no limit.')}>
    <span>${t('Extra repeats')}</span>
    <input type="number" min="0" max="4294967295" step="1" inputmode="numeric" value=${draft ?? repeatLimit}
      aria-label=${t('Extra repeats (0 = unlimited)')} onInput=${(event) => setDraft(event.currentTarget.value)} onBlur=${commit}
      onKeyDown=${(event) => {
        if (event.key === 'Enter') { event.preventDefault(); commit(event); }
        if (event.key === 'Escape') { event.stopPropagation(); setDraft(null); }
      }} />
    <small>${t('0 = unlimited')}</small>
  </label>`;
}

function ListOptions({ playlist, playback, items, run, resetCounts, tools, searchField }) {
  const [expanded, setExpanded] = useState(false);
  const { repeat = 'off', repeat_limit: repeatLimit = 0, reshuffle = false } = playback ?? {};
  const configure = (options) => run('playlist_options', { playlist, ...options });
  return html`<div class="list-options" role="group" aria-label=${t('List options')}>
    <div class="list-options-bar">
      <div class="list-playback-options" role="group" aria-label=${t('List playback options')}>
        <${IconButton} icon="shuffle" label=${t('Shuffle this list once')} disabled=${items.length < 2}
          onClick=${() => run('shuffle', { playlist }, { success: t('List shuffled.') })} />
        <div class="list-repeat-mode" role="group" aria-label=${t('Repeat mode')}>
          ${repeatOptions.map(([mode, icon, label]) => html`<${IconButton} key=${mode} icon=${icon} label=${label}
            active=${repeat === mode} onClick=${() => { if (repeat !== mode) configure({ repeat: mode }); }} />`)}
        </div>
        <${IconButton} icon="settings" label=${t('Repeat limit and reshuffle settings')} aria-expanded=${expanded}
          onClick=${() => setExpanded(!expanded)} />
        ${resetCounts}
      </div>
      ${tools}
      ${searchField}
    </div>
    ${expanded && html`<div class="list-options-extra">
      <${RepeatLimit} key=${playlist} ...${{ playlist, repeatLimit, run }} />
      <label class="list-reshuffle" title=${t('Shuffle the order again when the list repeats')}>
        <input type="checkbox" checked=${reshuffle} onChange=${async (event) => {
          const input = event.currentTarget;
          const checked = input.checked;
          const result = await configure({ reshuffle: checked });
          if (!result && input.checked === checked) input.checked = reshuffle;
        }} /><span>${t('Reshuffle on repeat')}</span>
      </label>
    </div>`}
  </div>`;
}

function repeatsRemaining({ repeat_limit: limit = 0, repeats = 0 } = {}) {
  return limit ? Math.max(0, limit - repeats) : null;
}

function repeatSummary(remaining) {
  return remaining === 0 ? t('Repeat limit reached')
    : remaining === null ? t('Repeats without limit') : n('Repeats {count} more time', 'Repeats {count} more times', remaining);
}

function RepeatEnd({ playback, items }) {
  if (playback?.repeat !== 'all' || !items.some(playable)) return null;
  const remaining = repeatsRemaining(playback);
  const action = remaining === 0 ? t('End of list') : playback.reshuffle ? t('Reshuffle and start a new pass') : t('Loop back to the start');
  return html`<p class="clips-end"><${Icon} name=${remaining === 0 ? 'finish' : 'repeat'} />${action} · ${repeatSummary(remaining)}</p>`;
}

function TrackProgress({ item, position, isCurrent, rewind }) {
  const start = item.start || 0;
  if (!(position > start)) return null;
  const label = isCurrent ? t('Position {time}', { time: time(position) }) : t('Resume at {time}', { time: time(position) });
  const end = item.end > start ? item.end : item.duration;
  return html`<span class="clip-progress" title=${label}>
    ${end > start && html`<progress value=${Math.min(position - start, end - start)} max=${end - start} aria-label=${label} />`}
    <small>${label}</small>
    ${playable(item) && html`<${IconButton} className="clip-rewind" icon="rewind"
      label=${isCurrent ? t('Seek to the start of {title}', { title: item.title || item.id }) : t('Reset position for {title}', { title: item.title || item.id })}
      title=${isCurrent ? t('Seek to clip start') : t('Reset position')} onClick=${rewind} />`}
  </span>`;
}

function CurrentTrackProgress({ item, rewind }) {
  const position = useContext(playbackPosition);
  return html`<${TrackProgress} ...${{ item, rewind }} position=${Number.isFinite(position) ? position : item.resume} isCurrent />`;
}

function StreamEditor({ clipKey, id, close, run }) {
  const [draft, setDraft] = useState(null);
  const [revealed, setRevealed] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [profileSearch, setProfileSearch] = useState(null);
  const form = useRef(null);
  const lifetime = useRef(null);
  const savedUrl = useRef('');
  const profileRequest = useRef(null);

  useLayoutEffect(() => {
    const request = new AbortController();
    const { signal } = request;
    lifetime.current = signal;
    form.current.focus();
    const leave = () => close(false);
    const hide = () => { if (document.hidden) leave(); };
    document.addEventListener('visibilitychange', hide);
    window.addEventListener('pagehide', leave);
    command({ op: 'stream_details', key: clipKey }, signal).then(({ url, name, still_seconds = stillSeconds.default }) => {
      if (signal.aborted) return;
      savedUrl.current = url;
      setDraft({ url, name, still_seconds });
    }).catch(() => {
      if (!signal.aborted) setError(t('Could not load stream details. Close and reopen the editor to retry.'));
    });
    return () => {
      request.abort();
      profileRequest.current?.abort();
      document.removeEventListener('visibilitychange', hide);
      window.removeEventListener('pagehide', leave);
    };
  }, []);

  const rtsp = /^rtsp:\/\//i.test(savedUrl.current);
  const unchangedUrl = draft?.url.trim() === savedUrl.current;
  const profiles = profileSearch?.profiles;
  const profileOptions = useMemo(() => profiles?.length ? [['', t('Saved stream URL')],
    ...profiles.map(({ width, height, fps }, index) => [String(index),
      join(`${width} × ${height}`, frameRate(fps), t('Profile {number}', { number: integer.format(index + 1) }))]),
  ] : null, [profiles]);
  const selectedProfile = profiles?.findIndex(({ url }) => url === draft.url) ?? -1;

  async function findProfiles() {
    if (!rtsp || !unchangedUrl || saving || profileRequest.current) return;
    const request = new AbortController();
    profileRequest.current = request;
    setProfileSearch({ loading: true });
    try {
      const { profiles } = await command({ op: 'stream_profiles', key: clipKey }, request.signal);
      if (!request.signal.aborted) setProfileSearch({ profiles });
    } catch {
      if (!request.signal.aborted) setProfileSearch({ failed: true });
    } finally {
      if (profileRequest.current === request) profileRequest.current = null;
    }
  }

  function editUrl(url) {
    profileRequest.current?.abort();
    profileRequest.current = null;
    setProfileSearch(null);
    setDraft({ ...draft, url });
  }

  function useProfile(index) {
    const url = index === '' ? savedUrl.current : profiles[Number(index)].url;
    setRevealed(false);
    setDraft({ ...draft, url });
  }

  const profileStatus = profileSearch?.loading ? t('Looking for profiles on the saved camera…')
    : profileSearch?.failed ? t('Could not find ONVIF profiles on the saved camera.')
    : profiles?.length === 0 ? t('No ONVIF media profiles found.')
    : !unchangedUrl && !profileOptions ? t('Restore the saved URL or save this change to look up profiles.') : '';

  const canSave = draft && !saving && Boolean(draft.url.trim());
  async function save(event) {
    event.preventDefault();
    if (!canSave) return;
    const signal = lifetime.current;
    setSaving(true);
    setError('');
    setRevealed(false);
    try {
      await run('stream_edit', {
        key: clipKey, url: draft.url.trim(), name: draft.name.trim(), still_seconds: Number(draft.still_seconds),
      }, { quiet: true, success: t('Stream details saved.') });
      if (!signal.aborted) close(form.current.contains(document.activeElement) || document.activeElement === document.body);
    } catch {
      if (!signal.aborted) {
        setSaving(false);
        setError(t('Could not save stream details. Check the name, URL, and snapshot interval, then try again.'));
      }
    }
  }

  return html`<form id=${id} class="clip-stream-editor" aria-label=${t('Edit live stream')} autocomplete="off" tabIndex="-1" ref=${form}
    onSubmit=${save} onKeyDown=${(event) => {
      if (event.key === 'Escape' && !event.isComposing) {
        event.stopPropagation();
        if (!saving) close();
      }
    }}>
    ${draft ? html`
      <label class="clip-name-field">
        <span>${t('Friendly name')}</span>
        <input type="text" dir="auto" maxlength="120" placeholder=${t('Use the default name')} value=${draft.name} disabled=${saving}
          onInput=${(event) => setDraft({ ...draft, name: event.currentTarget.value })} />
      </label>
      <div class="clip-name-field">
        <label for=${`${id}-url`}>${t('Stream URL')}</label>
        <div class="clip-stream-address">
          <input id=${`${id}-url`} class="clip-stream-url" type=${revealed ? 'text' : 'password'} dir="ltr"
            inputmode="url" autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck=${false}
            value=${draft.url} disabled=${saving} required onInput=${(event) => editUrl(event.currentTarget.value)} />
          <${IconButton} icon=${revealed ? 'eyeOff' : 'eye'} label=${revealed ? t('Hide stream URL') : t('Reveal stream URL')}
            aria-controls=${`${id}-url`} disabled=${saving} onClick=${() => setRevealed(!revealed)} />
        </div>
      </div>
      <label class="clip-name-field clip-still-interval" title=${t('{min}–{max} seconds; default {default}', stillSeconds)}>
        <span>${t('Snapshot interval (seconds)')}</span>
        <input type="number" name="still_seconds" min=${stillSeconds.min} max=${stillSeconds.max} step="1" inputmode="numeric"
          value=${draft.still_seconds} disabled=${saving} required
          onInput=${(event) => setDraft({ ...draft, still_seconds: event.currentTarget.value })} />
      </label>
    ` : !error && html`<p class="clip-stream-status muted" role="status">${t('Loading stream details…')}</p>`}
    <div class="clip-stream-buttons">
      ${draft && html`<button type="submit" class="primary" aria-label=${t('Save stream details')} disabled=${!canSave}>${saving ? t('Saving…') : t('Save')}</button>`}
      <button type="button" aria-label=${t('Cancel stream editing')} disabled=${saving} onClick=${() => close()}>${t('Cancel')}</button>
    </div>
    ${rtsp && html`<div class="clip-stream-profiles">
      <button type="button" disabled=${saving || !unchangedUrl || profileSearch?.loading}
        onClick=${findProfiles}>${t('Find ONVIF profiles')}</button>
      ${profileOptions && html`<${Choice} label=${t('ONVIF media profile')} options=${profileOptions}
        value=${selectedProfile >= 0 ? String(selectedProfile) : ''} disabled=${saving} update=${useProfile} />`}
      ${profileStatus && html`<small class="muted" role="status">${profileStatus}</small>`}
    </div>`}
    ${error && html`<p class="field-error" role="alert">${error}</p>`}
  </form>`;
}

export function OrderedItems({ items = empty, ready = true, current, revision, playlist = '', activePlaylist = '',
  playback, player, presenting, cacheCoverage, cacheDownloads, run, active, leading, onSelect, choosePlaylist, showPlaylists, dropTracks, opening, reveal }) {
  const [searchOpen, setSearchOpen] = useState(false);
  const [search, setSearch] = useState('');
  const [editing, setEditing] = useState(null);
  const [selected, setSelected] = useListSelection(playlist);
  const [confirmation, setConfirmation] = useState(null);
  const [removing, setRemoving] = useState(false);
  const [countReset, setCountReset] = useState(null);
  const resettingCounts = useRef(false);
  const [multiple, setMultiple] = useState(false);
  const [marqueeMode, setMarqueeMode] = useState(false);
  const root = useRef(null);
  const searchInput = useRef(null);
  const searchButton = useRef(null);
  const handledReveal = useRef(null);
  const shortcut = useRef(null);
  const viewport = useRef(null);
  const anchor = useRef(null);
  const pendingFocus = useRef(null);
  const hasItems = items.length > 0;
  const query = hasItems ? normalize(search) : '';
  const ordering = !query && items.length > 1 && !editing;
  const isActive = listIsActive(playlist, activePlaylist);
  const nowKey = isActive ? current : null;
  const lastKey = isActive ? null : playback?.current;
  const hasPlays = useMemo(() => items.some(({ plays }) => plays > 0), [items]);
  const livePosition = nowKey && Math.floor(player?.position);
  const status = nowKey && player?.status;
  const liveStill = Boolean(nowKey && player?.live_still);
  const trackRepeat = playback?.repeat === 'one' ? repeatSummary(repeatsRemaining(playback)) : null;
  const visible = useMemo(() => {
    if (!query) return items;
    const matches = (value) => value?.toLocaleLowerCase(locale).includes(query);
    return items.filter(({ id, title, channel }) => matches(title) || matches(channel) || matches(id));
  }, [items, query]);
  const { keys, selection, firstSelected, lastSelected } = useMemo(() => {
    if (!selected.size) return noSelectedClips;
    let keys, firstSelected, lastSelected;
    for (let index = 0; index < items.length; index++) {
      const { key } = items[index];
      if (!selected.has(key)) continue;
      if (!keys) {
        keys = [];
        firstSelected = index;
      }
      keys.push(key);
      lastSelected = index;
      if (keys.length === selected.size) break;
    }
    return keys ? { keys, selection: keys.length === selected.size ? selected : new Set(keys), firstSelected, lastSelected }
      : noSelectedClips;
  }, [items, selected]);
  const confirming = confirmation === keys || (confirmation !== null && confirmation.length === keys.length &&
    keys.every((key, index) => key === confirmation[index]));
  const selectedVisible = useMemo(() => {
    if (visible === items) return selection.size;
    if (!selection.size) return 0;
    let count = 0;
    for (const { key } of visible) if (selection.has(key)) count++;
    return count;
  }, [visible, items, selection]);
  const allVisible = visible.length > 0 && selectedVisible === visible.length && selectedVisible === selection.size;
  const marquee = useClipMarquee({ active, visible, selection, mode: marqueeMode, editing, commit(drawn, original) {
    anchor.current = null;
    setConfirmation(null);
    if (drawn.size) setSelected((previous) => {
      const next = new Set(previous);
      for (const { key } of drawn) {
        if (original.has(key)) next.delete(key);
        else next.add(key);
      }
      return next;
    });
  } });
  const drag = useClipDrag({ playlist, ordering, visible, active, canTransfer: Boolean(choosePlaylist), showPlaylists, move, dropTracks });

  useLayoutEffect(() => {
    if (editing && (!active || !editing.control.isConnected)) setEditing(null);
  }, [active, editing, visible]);
  useLayoutEffect(() => {
    if (ready && selected !== selection) setSelected((previous) => previous === selected ? selection : previous);
  }, [ready, selected, selection, setSelected]);
  useLayoutEffect(() => { onSelect?.(keys.length ? { playlist, keys } : null); }, [onSelect, playlist, keys]);
  useLayoutEffect(() => {
    if (!hasItems) {
      setSearchOpen(false);
      setSearch('');
      setMultiple(false);
      setMarqueeMode(false);
    } else if (searchOpen) searchInput.current.focus();
  }, [hasItems, searchOpen]);
  useLayoutEffect(() => {
    // Follow the list marker only on opening, not as playback advances.
    if (!active || !ready || !(nowKey || lastKey) || (reveal && handledReveal.current !== reveal)) return;
    const scroll = viewport.current;
    const row = scroll.querySelector('.clip-row.list-marker');
    if (!row) return;
    scrollListRow(scroll, row);
    if (playlist && opening && !opening.pending && !document.activeElement?.closest('.paste')) {
      revealClipInPanel(scroll, row);
    }
  }, [active, ready, playlist, opening]);
  useLayoutEffect(() => {
    if (!active || !reveal || handledReveal.current === reveal) return;
    if (search) {
      if (items.some(({ key }) => key === reveal.key)) setSearch('');
      return;
    }
    const row = viewport.current.querySelector(`[data-clip-key="${CSS.escape(reveal.key)}"]`);
    if (!row) return;
    handledReveal.current = reveal;
    scrollListRow(viewport.current, row);
  }, [active, items, playlist, reveal, search]);
  useLayoutEffect(() => {
    if (countReset && !countReset.busy && (!active ||
        (countReset.key !== null && !visible.some(({ key }) => key === countReset.key)))) setCountReset(null);
  }, [active, countReset, visible]);
  useLayoutEffect(() => {
    if (confirmation && !confirming && !removing) {
      setConfirmation(null);
      if (document.activeElement === document.body) viewport.current?.focus();
    }
  }, [confirmation, confirming, removing]);
  useLayoutEffect(() => {
    const previous = pendingFocus.current;
    pendingFocus.current = null;
    if (previous?.isConnected && document.activeElement === document.body) previous.focus();
  }, [items]);
  useLayoutEffect(() => {
    if (!active) return;
    const panel = root.current.closest('[role="tabpanel"]') ?? root.current;
    function handleShortcut(event) {
      const target = event.target;
      if (event.defaultPrevented || event.isComposing || !(target instanceof Element) ||
        (target !== document.body && !panel.contains(target)) ||
        target.isContentEditable || target.closest('form, input, textarea, select, [role="textbox"], [role="dialog"]')) return;
      shortcut.current(event, target);
    }
    document.addEventListener('keydown', handleShortcut);
    return () => document.removeEventListener('keydown', handleShortcut);
  }, [active]);

  function updateSearch(value) {
    setSearch(value);
    viewport.current.scrollTop = 0;
  }
  function closeSearch() {
    setSearchOpen(false);
    if (search) updateSearch('');
    searchButton.current.focus();
  }
  function selectVisible() {
    setConfirmation(null);
    if (allVisible) return;
    anchor.current = null;
    setSelected(new Set(visible.map(({ key }) => key)));
  }
  function selectTrack(event, key, toggle = false, rangeStart = anchor.current) {
    toggle ||= event.ctrlKey || event.metaKey || multiple;
    setConfirmation(null);
    if (event.shiftKey && rangeStart !== null) {
      const from = visible.findIndex((item) => item.key === rangeStart);
      const to = visible.findIndex((item) => item.key === key);
      if (from >= 0 && to >= 0) {
        anchor.current = rangeStart;
        setSelected((previous) => {
          const next = toggle ? new Set(previous) : new Set();
          for (let index = Math.min(from, to), end = Math.max(from, to); index <= end; index++) next.add(visible[index].key);
          return next;
        });
        return;
      }
    }
    anchor.current = key;
    setSelected((previous) => {
      if (!toggle) return previous.size === 1 && previous.has(key) ? previous : new Set([key]);
      const next = new Set(previous);
      if (!next.delete(key)) next.add(key);
      return next;
    });
  }
  function clearSelection() {
    viewport.current.focus({ preventScroll: true });
    anchor.current = null;
    setMultiple(false);
    setSelected(emptySelection);
    setConfirmation(null);
  }
  function selectRow(event) {
    if (event.target.closest(clipAction)) return;
    const row = event.target.closest('.clip-row');
    if (!row) return;
    row.querySelector('.clip-select').focus({ preventScroll: true });
    selectTrack(event, row.dataset.clipKey, !event.detail);
  }
  function startTransfer(event) {
    const row = event.target.closest('.clip-row');
    if (!row?.draggable) return;
    if (marquee.blocksDrag()) {
      event.preventDefault();
      return;
    }
    const key = row.dataset.clipKey;
    const grouped = selection.has(key);
    const dragKeys = grouped ? keys : [key];
    const moving = grouped ? selection : new Set(dragKeys);
    if (!grouped) {
      anchor.current = key;
      setSelected(moving);
      setConfirmation(null);
    }
    let reorder = null;
    if (ordering) {
      const first = grouped ? firstSelected : items.findIndex((item) => item.key === key);
      const last = grouped ? lastSelected : first;
      reorder = { moving, version: revision,
        unchanged: last - first + 1 === dragKeys.length ? items[last + 1]?.key ?? null : undefined };
    }
    drag.start(event, row, dragKeys, reorder);
  }
  async function removeClips(removeKeys, control) {
    if (removing || !removeKeys.length) return;
    const row = removeKeys.length === 1 && control.closest('.clip-row');
    const neighbor = row && (row.nextElementSibling ?? row.previousElementSibling);
    setRemoving(true);
    const target = listTarget(playlist);
    const result = await (removeKeys.length === 1
      ? run('remove', { playlist: target, key: removeKeys[0] }, { success: t('Clip removed.') })
      : run('remove_many', { playlist: target, keys: removeKeys }, { success: n('Removed {count} clip.', 'Removed {count} clips.', removeKeys.length) }));
    if (result) {
      if (active && (document.activeElement === control || (!control.isConnected && document.activeElement === document.body))) {
        (neighbor?.isConnected ? neighbor.querySelector('.clip-select') : viewport.current)?.focus();
      }
      setConfirmation(null);
      setSelected((previous) => {
        if (!removeKeys.some((key) => previous.has(key))) return previous;
        const next = new Set(previous);
        for (const key of removeKeys) next.delete(key);
        return next;
      });
    }
    setRemoving(false);
  }
  function resetPlayCounts(key, disabled, title, text) {
    const armed = active && countReset?.key === key;
    const all = key === null;
    const label = all ? t('Reset all play counts in this list') : t('Reset play count for {title} ({plays})', { title, plays: text });
    const cancelLabel = all ? t('Cancel resetting all play counts in this list')
      : t('Cancel resetting play count for {title} ({plays})', { title, plays: text });
    const action = all ? t('Confirm resetting all play counts in this list') : t('Confirm resetting play count for {title}', { title });
    return html`<${ConfirmAction} icon="reset" label=${label} text=${text} cancelText=${text}
      armed=${armed} busy=${countReset?.busy} disabled=${disabled || !ready}
      cancelLabel=${cancelLabel} action=${action} onToggle=${() => {
        if (!resettingCounts.current) setCountReset(armed ? null : { key });
      }} onConfirm=${async (event, trigger) => {
        if (!armed || resettingCounts.current) return;
        const accept = event.currentTarget;
        resettingCounts.current = true;
        setCountReset({ key, busy: true });
        const result = await run('reset_plays', all ? { playlist } : { playlist, key }, {
          success: all ? t('Play counts reset.') : t('Play count reset.'),
        });
        if (result && (document.activeElement === accept || document.activeElement === trigger)) {
          (all ? searchButton.current : trigger.closest('.clip-row')?.querySelector('.clip-select'))?.focus({ preventScroll: true });
        }
        resettingCounts.current = false;
        setCountReset(result ? null : { key });
      }} />`;
  }
  function addToQueue(keys) {
    return copyTracks(run, { playlist, keys }, activePlaylist, false);
  }
  function play(key, restart = false) {
    return run('playlist_play', { playlist, key, ...(restart && { restart: true }) });
  }
  function move(moveKeys, before, version = revision) {
    return run('move', { keys: moveKeys, before, playlist: listTarget(playlist), revision: version });
  }
  function shift(moveKeys, first, last, delta, control) {
    if (!ordering || (delta < 0 ? first === 0 : last === items.length - 1)) return;
    if (document.activeElement === control) pendingFocus.current = control;
    move(moveKeys, items[delta < 0 ? first - 1 : last + 2]?.key ?? null).then((result) => {
      if (!result && pendingFocus.current === control) pendingFocus.current = null;
    });
  }
  shortcut.current = (event, target) => {
    if (editing || event.altKey || event.shiftKey) return;
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 'a' && visible.length) {
      event.preventDefault();
      if (!event.repeat) {
        selectVisible();
        viewport.current.focus({ preventScroll: true });
      }
    } else if (event.key === 'Delete' && !event.ctrlKey && !event.metaKey &&
        !target.closest('.home-list-scroll, .library-browser')) {
      const focusedKey = target.closest('.clip-row')?.dataset.clipKey;
      if (!keys.length && !focusedKey) return;
      event.preventDefault();
      if (event.repeat || removing || confirming) return;
      if (keys.length > 1) setConfirmation(keys);
      else removeClips(keys.length ? keys : [focusedKey], target);
    }
  };

  function onClipKeyDown(event, control) {
    if (event.defaultPrevented || event.isComposing || editing) return;
    const row = control.closest('.clip-row');
    const key = row.dataset.clipKey;
    if (event.key === ' ') {
      event.preventDefault();
      if (!event.repeat) selectTrack(event, key, true);
      return;
    }
    const delta = event.key === 'ArrowUp' ? -1 : event.key === 'ArrowDown' ? 1 : 0;
    if (!delta) return;
    if (event.altKey) {
      if (!ordering || event.ctrlKey || event.metaKey || event.shiftKey) return;
      event.preventDefault();
      if (!event.repeat) {
        if (selection.has(key)) shift(keys, firstSelected, lastSelected, delta, control);
        else {
          const index = items.findIndex((item) => item.key === key);
          shift([key], index, index, delta, control);
        }
      }
    } else {
      event.preventDefault();
      const neighbor = delta < 0 ? row.previousElementSibling : row.nextElementSibling;
      if (!neighbor) return;
      if (event.shiftKey) selectTrack(event, neighbor.dataset.clipKey, false, anchor.current ?? key);
      neighbor.querySelector('.clip-select').focus();
    }
  }

  function closeStream(restoreFocus = true) {
    setEditing((current) => current === editing ? null : current);
    if (restoreFocus) editing.control.focus({ preventScroll: true });
  }
  const rows = useMemo(() => visible.map((item) => {
    const { key, id } = item;
    const title = item.title || id;
    const live = item.provider === 'live';
    const editingStream = live && active && editing?.key === key;
    const editorId = editingStream ? `clip-stream-${key}` : null;
    const coverage = !live && cacheCoverage && Object.hasOwn(cacheCoverage, id) ? cacheCoverage[id] : 'none';
    const media = cachedMediaFor(item, cacheDownloads);
    const isCurrent = nowKey === key;
    const isLast = !isCurrent && lastKey === key;
    const checked = selection.has(key);
    const still = live && isCurrent && liveStill;
    const playing = isCurrent && status === 'playing' && !presenting;
    const resumable = !live && (item.resume > (item.start || 0) || (isCurrent && status === 'paused'));
    const playLabel = still ? (playing ? t('Pause snapshots for {title}', { title }) : t('Resume snapshots for {title}', { title }))
      : live ? t('Play {title} at the live edge', { title })
        : resumable ? t('Resume {title}', { title }) : t('Play {title}', { title });
    const reconnect = live && isCurrent && status !== 'idle';
    const currentLabel = playing ? null : status === 'paused' ? (still ? t('Snapshots paused') : t('Paused')) : t('Current');
    const details = join(isCurrent ? currentLabel : isLast ? t('Last played') : clipStatuses[item.status] ?? item.status,
      item.channel, !live && item.duration > 0 && time(item.duration),
      !live && item.start > 0 && t('Starts at {time}', { time: time(item.start) }));
    const description = playing ? join(t('Playing'), details) : details;
    const draggable = (ordering || Boolean(choosePlaylist)) && !marqueeMode && !editing;
    const rewind = !live && (isCurrent ? () => run('seek', { position: item.start || 0, key })
      : () => run('reset_position', { playlist: listTarget(playlist), key }));
    return html`<li key=${key} data-clip-key=${key} aria-current=${isCurrent ? 'true' : null} draggable=${draggable}
      class=${`clip-row${isCurrent ? ' clip-current list-marker' : isLast ? ' list-marker list-marker-muted' : ''}${checked ? ' clip-selected' : ''}`}>
      <div class="clip-art">
        <button type="button" class="clip-play" aria-label=${playLabel} title=${playable(item) ? playLabel : t('Clip unavailable')}
          disabled=${!playable(item)} onClick=${() => still ? run(playing ? 'pause' : 'play') : play(key, live)}>
          <${Artwork} item=${item} /><span><${Icon} name=${still && playing ? 'pause' : 'play'} /></span>
        </button>
      </div>
      <div class="clip-text">
        <button type="button" class="clip-select" aria-pressed=${checked} aria-label=${t('Select {title}', { title })} aria-description=${description || undefined}
          aria-keyshortcuts=${ordering ? 'Space Shift+Space ArrowUp ArrowDown Alt+ArrowUp Alt+ArrowDown' : 'Space Shift+Space ArrowUp ArrowDown'}
          title=${ordering ? t('{title} · Drag or press Alt+↑/↓ to reorder', { title })
            : query && items.length > 1 ? t('{title} · Clear search to reorder', { title }) : title}>
          <strong>${title}</strong>${details && html`<small>${details}</small>`}
        </button>
        <div class="clip-stats">
          ${playing && html`<span class="tag clip-playing" aria-hidden="true">${t('playing')}</span>`}
          ${live ? html`<${LiveBadge} still=${still} />` : html`
            ${item.plays > 0 || countReset?.key === key ? html`<span class="clip-plays">
              ${resetPlayCounts(key, !(item.plays > 0), title, playCount(item.plays || 0))}
            </span>` : html`<small>${playCount(0)}</small>`}
            ${isCurrent ? html`<${CurrentTrackProgress} ...${{ item, rewind }} />` : html`<${TrackProgress} ...${{ item, rewind }} position=${item.resume} />`}
            ${(isCurrent || isLast) && trackRepeat && html`<small class="clip-repeat"><${Icon} name="repeat" />${trackRepeat}</small>`}
          `}
        </div>
      </div>
      ${!live && html`<${CacheIcon} coverage=${coverage} label=${cacheLabels[coverage]} />`}
      <div class="clip-actions" role="group" aria-label=${t('Actions for {title}', { title })}>
        ${live && html`<${IconButton} className="clip-stream-details" icon="link" label=${t('Edit live stream: {title}', { title })}
          aria-expanded=${editingStream} aria-controls=${editorId}
          onClick=${(event) => editingStream ? closeStream() : setEditing({ key, control: event.currentTarget })} />`}
        ${media && html`<${CachedDownload} ...${{ item, media }} />`}
        ${reconnect && html`<${IconButton} icon="refresh" label=${t('Reconnect to {title}', { title })} disabled=${!playable(item)} onClick=${() => play(key, true)} />`}
        ${!isActive && html`<${IconButton} className="clip-enqueue" icon="listPlus" label=${t('Copy {title} to the active list', { title })} onClick=${() => addToQueue([key])} />`}
        <${IconButton} className="clip-remove clip-remove-single" icon="trash" label=${t('Remove {title}', { title })}
          aria-disabled=${removing || undefined} onClick=${(event) => removeClips([key], event.currentTarget)} />
      </div>
      ${editingStream && html`<${StreamEditor} clipKey=${key} id=${editorId} close=${closeStream} run=${run} />`}
    </li>`;
  }), [visible, items.length, query, nowKey, lastKey, status, liveStill, presenting, playlist, activePlaylist, cacheCoverage, cacheDownloads,
    run, selection, setSelected, ordering, choosePlaylist, marqueeMode, trackRepeat, active, editing, removing, ready, countReset]);
  const list = rows.length ? html`<ol class="clips-list" aria-label=${playlist ? t('Playlist play order') : t('Queue play order')}>${rows}</ol>` : null;

  return html`<${playbackPosition.Provider} value=${livePosition}><div class="clip-browser" ref=${root}>
    ${hasItems && html`<${ListOptions} ...${{ playlist, playback, items, run }} resetCounts=${resetPlayCounts(null, !hasPlays)}
      tools=${html`<div class="list-clip-options" role="group" aria-label=${t('Clip options')}>
      <button type="button" class="icon-button" aria-label=${t('Search clips')} title=${t('Search clips')} aria-expanded=${searchOpen}
        ref=${searchButton} onClick=${() => searchOpen ? closeSearch() : setSearchOpen(true)}><${Icon} name="search" /></button>
      <${IconButton} icon="check" active=${multiple} label=${t('Select multiple clips by tapping or clicking')} disabled=${!visible.length || Boolean(editing)}
        onClick=${() => { setMultiple(!multiple); setMarqueeMode(false); }} />
      <${IconButton} icon="selectAll" label=${t('Select all visible clips')} aria-keyshortcuts="Control+A Meta+A" disabled=${!visible.length || Boolean(editing)}
        onClick=${selectVisible} />
      <${IconButton} icon="marquee" className="clips-marquee-toggle" active=${marqueeMode}
        label=${t('Rectangle selection: drag across clips; Shift adds, Ctrl or Command toggles')} disabled=${!visible.length || Boolean(editing)}
        onClick=${() => { setMarqueeMode(!marqueeMode); setMultiple(false); }} />
    </div>`} searchField=${searchOpen && html`<div class="clips-search-row">
      <div class="clips-search">
        <input ref=${searchInput} type="text" enterkeyhint="search" aria-label=${t('Search clips')} placeholder=${t('Search clips')} value=${search}
          onInput=${(event) => updateSearch(event.currentTarget.value)} onKeyDown=${(event) => {
            if (event.key !== 'Escape' || event.isComposing) return;
            event.stopPropagation();
            closeSearch();
          }} />
        ${search && html`<${IconButton} icon="close" label=${t('Clear clip search')} onClick=${() => { updateSearch(''); searchInput.current.focus(); }} />`}
      </div>
      ${query && html`<span class="count clips-result-count" role="status">
        <span class="sr-only">${n('{matches} of {count} clip match', '{matches} of {count} clips match', items.length, { matches: integer.format(visible.length) })}</span>
        <span aria-hidden="true">${integer.format(visible.length)}/${integer.format(items.length)}</span>
      </span>`}
    </div>`} />`}
    ${selection.size > 0 && html`<div class="clips-batch" role="group" aria-label=${t('Selected clips')}>
      <p role="status"><strong>${t('{count} selected', { count: integer.format(selection.size) })}</strong>${selectedVisible < selection.size
        && html`<small> · ${t('{count} hidden by search', { count: integer.format(selection.size - selectedVisible) })}</small>`}</p>
      ${ordering && html`
        <${IconButton} icon="up" label=${t('Move selection up')} aria-disabled=${firstSelected === 0 || undefined}
          onClick=${(event) => shift(keys, firstSelected, lastSelected, -1, event.currentTarget)} />
        <${IconButton} icon="down" label=${t('Move selection down')} aria-disabled=${lastSelected === items.length - 1 || undefined}
          onClick=${(event) => shift(keys, firstSelected, lastSelected, 1, event.currentTarget)} />`}
      ${choosePlaylist && html`<button type="button" class="clips-choose" title=${t('Choose a list to copy or move the selected clips to')}
        aria-label=${t('Choose destination list')} onClick=${() => choosePlaylist({ playlist, keys })}><${Icon} name="library" /><span>${t('Choose list')}</span></button>`}
      ${!isActive && html`<${IconButton} className="clip-enqueue" icon="listPlus" label=${t('Copy selected clips to the active list')} onClick=${() => addToQueue(keys)} />`}
      <${ConfirmAction} className="clip-remove" icon="trash" label=${t('Remove selected clips')} end=${true} armed=${confirming} busy=${removing}
        action=${n('Remove {count} clip from this list', 'Remove {count} clips from this list', keys.length)} cancelLabel=${t('Cancel removing selected clips')}
        onToggle=${(event) => {
          if (keys.length === 1) removeClips(keys, event.currentTarget);
          else setConfirmation(confirming ? null : keys);
        }} onConfirm=${(event) => { if (confirming) removeClips(keys, event.currentTarget); }} />
      <${IconButton} icon="close" label=${t('Clear clip selection')} onClick=${clearSelection} />
    </div>`}
    <div class="clips-viewport-frame">
      <div class=${`clips-scroll${marqueeMode ? ' clips-marquee-mode' : ''}`} role="region"
        aria-label=${playlist ? t('Saved clips') : t('Queue clips and imports')} tabIndex="0" ref=${viewport}
        ...${marquee.events} ...${drag.events} onClick=${selectRow} onDragStart=${startTransfer} onKeyDown=${(event) => {
          if (event.key !== 'Escape') {
            const control = event.target.closest('.clip-select');
            if (control) onClipKeyDown(event, control);
            return;
          }
          if (event.isComposing) return;
          if (marquee.pending() || marqueeMode) {
            event.stopPropagation();
            marquee.cancel();
            setMarqueeMode(false);
          } else if (multiple || keys.length) {
            event.stopPropagation();
            clearSelection();
          }
        }}>
        ${leading}
        ${list ?? ((!leading || query) && html`
          <div class="empty-state" role=${query || !ready ? 'status' : undefined}>
            <${Icon} name=${query ? 'search' : playlist ? 'library' : 'queue'} />
            <p>${!ready ? t('Loading clips…') : query ? t('No matching clips.') : playlist ? t('This playlist is empty.') : t('Queue is empty.')}</p>
          </div>`)}
        ${list && !query && html`<${RepeatEnd} ...${{ playback, items }} />`}
      </div>
      <div class="clips-marquee-layer" aria-hidden="true"><div class="clips-marquee-box" ref=${marquee.box} hidden /></div>
    </div>
  </div><//>`;
}

export function PlaylistName({ playlist, saveQueue = false, close, run }) {
  const [name, setName] = useState(playlist?.name ?? '');
  const [busy, setBusy] = useState(false);
  const input = useRef(null);
  const title = saveQueue ? t('Save Queue as playlist') : playlist ? t('Rename playlist') : t('New playlist');
  const trimmed = name.trim();
  useLayoutEffect(() => { input.current.focus(); }, []);
  async function submit(event) {
    event.preventDefault();
    if (!trimmed || busy) return;
    setBusy(true);
    const result = playlist
      ? await run('playlist_rename', { key: playlist.key, name: trimmed }, { success: t('Playlist renamed.') })
      : await run('playlist_create', { name: trimmed, save_queue: saveQueue }, { success: t('Playlist saved.') });
    if (!input.current) return;
    setBusy(false);
    if (result) close(result);
  }
  return html`<form onSubmit=${submit} class="inline-form clip-name-form" aria-label=${title}
    onKeyDown=${(event) => { if (event.key === 'Escape' && !event.isComposing && !busy) { event.stopPropagation(); close(); } }}>
    <label class="clip-name-field"><span>${title}</span><input ref=${input} aria-label=${t('Playlist name')} placeholder=${t('Playlist name')} required
      value=${name} onInput=${(event) => setName(event.currentTarget.value)} disabled=${busy} /></label>
    <${IconButton} icon="save" className="primary" type="submit" label=${playlist ? t('Save playlist name') : t('Save playlist')} disabled=${busy || !trimmed} />
    <${IconButton} icon="close" label=${t('Cancel')} onClick=${() => close()} disabled=${busy} />
  </form>`;
}


import { html, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { cachedMediaFor, downloadUrl, exportUrl } from './api.js';
import { ConfirmAction } from './confirm.js';
import { locale, message, n, t } from './i18n.js';
import { PasteBox } from './paste.js';
import { ClearPlaylist, copyTracks, listIsActive, listTarget, OrderedItems, PlaylistName, scrollListRow } from './queue.js';
import { draggedTracks } from './clip-gestures.js';
import { clipCount, PlaylistImports, PlaylistRowControls, usePlaylistPlay } from './lists.js';
import { Artwork, Icon, IconButton, OptionButtons } from './ui.js';

const empty = [];
const compactLayout = '(max-width: 740px)';
const formats = [['json', 'JSON'], ['m3u', 'M3U8']];
const zipFormats = [['download', t('Download media ZIP')], ['audioDownload', t('Download audio-only ZIP'), 'audio']];
const integer = new Intl.NumberFormat(locale);
const enumeration = new Intl.ListFormat(locale, { type: 'unit' });
const nameKey = (name) => name.normalize('NFKD').toLocaleLowerCase(locale).replace(/\p{M}/gu, '');

function zipCoverage(items, cacheDownloads, keys) {
  let included = 0, live = 0, immich = 0, local = 0, unavailable = 0;
  if (keys?.length === 0) return { included, omitted: 0, reasons: empty };
  const selection = keys && new Set(keys);
  for (const item of items) {
    if (selection && !selection.has(item.key)) continue;
    if (item.provider === 'live') live++;
    else if (item.provider === 'immich') immich++;
    else if (item.local) local++;
    else if (cachedMediaFor(item, cacheDownloads)) included++;
    else unavailable++;
  }
  const reasons = [];
  if (unavailable) reasons.push(n('{count} without a complete cached copy available', '{count} without a complete cached copy available', unavailable));
  if (live) reasons.push(n('{count} live stream', '{count} live streams', live));
  if (immich) reasons.push(n('{count} Immich item', '{count} Immich items', immich));
  if (local) reasons.push(n('{count} local file', '{count} local files', local));
  return { included, omitted: unavailable + live + immich + local, reasons };
}

function PlaylistZipDownloads({ playlist, cacheDownloads, selectedKeys }) {
  const [scope, setScope] = useState('all');
  const keys = scope === 'selected' ? selectedKeys : null;
  const { included, omitted, reasons } = useMemo(
    () => zipCoverage(playlist.items, cacheDownloads, keys), [playlist.items, cacheDownloads, keys]);
  const actions = zipFormats.map(([icon, label, mode]) => {
    const content = html`<${Icon} name=${icon} /><span>${label}</span>`;
    return !keys && included
      ? html`<a key=${icon} class="button library-media-zip" href=${downloadUrl('playlist', playlist.key, mode)}
          download="" aria-describedby="playlist-zip-coverage">${content}</a>`
      : html`<button key=${icon} class="library-media-zip" type=${keys ? 'submit' : 'button'} name=${mode ? 'mode' : undefined}
          value=${mode} disabled=${!included} aria-describedby="playlist-zip-coverage">${content}</button>`;
  });
  return html`<section class="library-export-media" aria-labelledby="playlist-zip-title">
    <div class="library-zip-scope">
      <h4 id="playlist-zip-title">${t('Cached media')}</h4>
      <${OptionButtons} label=${t('ZIP download scope')} value=${scope} update=${setScope}
        options=${[['all', t('All')], ['selected', t('Selected ({count})', { count: integer.format(selectedKeys.length) })]]} />
    </div>
    ${keys ? html`<form class="library-zip-actions" action="./api/download" method="post" enctype="application/x-www-form-urlencoded">
      <input type="hidden" name="playlist" value=${playlist.key} />
      <input type="hidden" name="keys" value=${JSON.stringify(keys)} />
      ${actions}
    </form>` : html`<div class="library-zip-actions">${actions}</div>`}
    <small id="playlist-zip-coverage" role="status">
      <strong>${n('{count} clip included', '{count} clips included', included)} · ${n('{count} omitted', '{count} omitted', omitted)}</strong>${reasons.length
        ? t(': {reasons}.', { reasons: enumeration.format(reasons) }) : ''}
      ${keys?.length === 0 ? t('Select clips in the playlist below.') : ''}
    </small>
  </section>`;
}

function ExportLinks({ playlist, cacheDownloads, selectedKeys = empty, close }) {
  const label = playlist?.name ?? t('LineUp library');
  const warningId = !playlist || playlist.items.some((item) => item.provider === 'live') ? 'library-export-warning' : null;
  const immich = !playlist || playlist.items.some((item) => item.provider === 'immich');
  return html`<section class="library-tool library-export" aria-label=${t('Export {name}', { name: label })} onKeyDown=${(event) => {
    if (event.key === 'Escape') close();
  }}>
    <h3>${playlist ? t('Playlist data') : t('Export all playlists')}</h3>
    <div class="library-export-formats">
      ${formats.map(([format, extension], index) => html`<a key=${format} class="button" href=${exportUrl(format, playlist?.key)} download=${`${label}.${extension.toLowerCase()}`}
        title=${t('Download {format}: {name}', { format: extension, name: label })}
        aria-label=${t('Download {format} for {name}', { format: extension, name: label })} aria-describedby=${warningId}
        data-library-focus=${index === 0 ? '' : null}><${Icon} name="download" /><span>${extension}</span></a>`)}
    </div>
    <${IconButton} icon="close" label=${t('Close export options')} onClick=${close} />
    ${warningId && html`<small id=${warningId} class="library-export-warning">
      ${t('JSON and M3U8 exports include full live stream URLs and any credentials in plaintext. Keep these files private.')}</small>`}
    ${immich && html`<small class="library-export-note muted">${t('Use JSON for Immich entries; M3U8 does not include them.')}</small>`}
    ${playlist && html`<${PlaylistZipDownloads} ...${{ playlist, cacheDownloads, selectedKeys }} />`}
  </section>`;
}

function ImportForm({ playlists, close, run, notify }) {
  const [text, setText] = useState('');
  const [filename, setFilename] = useState('');
  const [preview, setPreview] = useState(null);
  const [busy, setBusy] = useState(false);
  const fileInput = useRef(null);

  function update(value, file = '') {
    setText(value);
    setFilename(file);
    setPreview(null);
  }
  async function readFile(event) {
    const input = event.currentTarget;
    const file = input.files[0];
    if (!file) return;
    input.value = '';
    setBusy(true);
    try { update(await file.text(), file.name); }
    catch (error) { notify(message(error.message), { error: true }); }
    finally { setBusy(false); }
  }
  async function submit(event) {
    event.preventDefault();
    if (busy || !text.trim() || (preview && !preview.valid)) return;
    setBusy(true);
    const result = await run('import', { text, confirm: Boolean(preview) }, { success: preview ? t('Playlists imported.') : '' });
    setBusy(false);
    if (result && preview) close(result);
    else if (result) setPreview(result);
  }
  const collisions = useMemo(() => {
    if (!preview?.names.length) return empty;
    const existing = new Set(playlists.map(({ name }) => name));
    const duplicates = new Set();
    for (const name of preview.names) {
      if (existing.has(name)) duplicates.add(name);
      existing.add(name);
    }
    return [...duplicates];
  }, [playlists, preview]);
  const submitLabel = preview ? t('Import valid clips') : t('Preview import');
  return html`<form class="library-tool library-import" aria-labelledby="library-import-title" onSubmit=${submit} onKeyDown=${(event) => {
    if (event.key === 'Escape' && !event.isComposing && !busy) close();
  }}>
    <header class="library-tool-head">
      <h3 id="library-import-title">${t('Import playlists')}</h3>
      <${IconButton} icon="upload" label=${t('Choose a JSON, M3U or M3U8 file')} data-library-focus disabled=${busy} onClick=${() => fileInput.current.click()} />
      <input ref=${fileInput} type="file" accept=".json,.m3u,.m3u8,application/json,audio/x-mpegurl,application/vnd.apple.mpegurl" hidden onChange=${readFile} />
      <${IconButton} icon="close" label=${t('Cancel import')} disabled=${busy} onClick=${() => close()} />
    </header>
    ${filename && html`<p class="library-import-filename muted" title=${filename}>${filename}</p>`}
    <small id="library-import-privacy" class="muted">
      ${t('JSON and M3U8 files can contain full live stream URLs and credentials in plaintext. Keep these files private.')}</small>
    <textarea rows="3" data-library-import-text aria-label=${t('Playlist file contents')} aria-describedby="library-import-privacy" placeholder=${t('Or paste JSON / M3U8 contents')}
      value=${filename ? '' : text} disabled=${busy} spellcheck=${false} onInput=${(event) => update(event.currentTarget.value)}></textarea>
    <div class="library-import-review">
      ${preview ? html`<div class="library-import-result" role="status">
        <p><strong>${n('{count} valid', '{count} valid', preview.valid)}</strong> · ${n('{count} invalid', '{count} invalid', preview.invalid)}</p>
        <p title=${preview.names.join(' · ')}>${preview.names.join(' · ')}</p>
        ${collisions.length > 0 && html`<small>${t('Names already in use will get a numbered suffix: {names}.', { names: enumeration.format(collisions) })}</small>`}
      </div>` : html`<small class="muted">${t('Review the clips before importing.')}</small>`}
      <${IconButton} icon=${preview ? 'check' : 'eye'} label=${submitLabel} type="submit" className=${preview ? 'primary' : ''} disabled=${busy || !text.trim() || Boolean(preview && !preview.valid)} />
    </div>
  </form>`;
}

export default function Library({ browser, snapshot, run, notify, active, connected }) {
  const { playlists = empty, active_playlist: activePlaylist = '', playback, current, player, revision,
    cache_coverage: cacheCoverage, cache_downloads: cacheDownloads } = snapshot;
  const { lists, selection, waiting, choose, open, created, hasAnchor, onAdded, playlistImports, opening, reveal } = browser;
  const playlist = waiting ? null : browser.playlist;
  const { pending, play, playing } = usePlaylistPlay(snapshot, connected, run);
  const [tool, setTool] = useState(null);
  const [busy, setBusy] = useState(false);
  const [pendingDelete, setPendingDelete] = useState(null);
  const [trackSelection, setTrackSelection] = useState(null);
  const [transferring, setTransferring] = useState(false);
  const [query, setQuery] = useState('');
  const [filterOpen, setFilterOpen] = useState(false);
  const filterToggle = useRef(null);
  const [cursor, setCursor] = useState(null);
  const [browsing, setBrowsing] = useState(false);
  const [compact, setCompact] = useState(() => matchMedia(compactLayout).matches);
  const root = useRef(null);
  const search = useRef(null);
  const list = useRef(null);
  const heading = useRef(null);
  const focusNext = useRef(null);
  const dropRow = useRef(null);
  const railTool = tool && tool.key == null ? tool : null;
  const detailTool = tool?.key != null && tool.key === playlist?.key ? tool : null;
  const browseVisible = compact && Boolean(browsing || railTool);
  const latest = useRef(null);
  latest.current = { tool, playlist, lists, selection };
  const offered = trackSelection?.playlist === playlist?.key ? trackSelection : null;
  const canChoosePlaylist = lists.length > 1;
  const libraryCount = integer.format(lists.length);
  const selectedIsActive = playlist && listIsActive(playlist.key, activePlaylist);
  const chooseDestination = useCallback(() => {
    if (compact) {
      focusNext.current = 'browse';
      setBrowsing(true);
    } else (list.current?.querySelector('.library-row-transfer button') ?? search.current ?? filterToggle.current)?.focus();
  }, [compact]);

  function clearDrop() {
    dropRow.current?.classList.remove('library-drop', 'library-drop-move');
    dropRow.current = null;
  }

  useEffect(() => {
    const media = matchMedia(compactLayout);
    const resize = () => setCompact(media.matches);
    media.addEventListener('change', resize);
    return () => media.removeEventListener('change', resize);
  }, []);
  useLayoutEffect(() => {
    if (!active) setPendingDelete(null);
  }, [active]);
  useEffect(() => {
    if (tool?.key != null && tool.key !== playlist?.key) setTool((current) => current === tool ? null : current);
  }, [tool, playlist?.key]);
  useLayoutEffect(() => {
    if (pendingDelete && !busy && !pendingDelete.trigger.isConnected) {
      setPendingDelete(null);
      if (active && document.activeElement === document.body) (search.current ?? filterToggle.current)?.focus();
    }
  }, [active, busy, pendingDelete, playlists]);
  useLayoutEffect(() => {
    if (!active) return;
    if (compact && draggedTracks()) setBrowsing(true);
  }, [active, compact]);
  useLayoutEffect(() => {
    if (active && list.current) scrollListRow(list.current, list.current.querySelector('.library-option[aria-current="true"]')?.parentElement);
  }, [active, browseVisible, playlist?.key]);
  useEffect(() => {
    if (!active) return;
    window.addEventListener('dragend', clearDrop, true);
    return () => { window.removeEventListener('dragend', clearDrop, true); clearDrop(); };
  }, [active]);
  useLayoutEffect(() => {
    const next = focusNext.current;
    if (!next) return;
    if (active && ((next === 'detail' && waiting) || (next === 'browse' && compact && !browseVisible))) return;
    focusNext.current = null;
    if (!active) return;
    if (next === 'browse') (list.current?.querySelector('.library-option[tabindex="0"]') ?? search.current ?? filterToggle.current)?.focus();
    else if (next === 'tool') root.current.querySelector('[data-library-focus]')?.focus();
    else if (next === 'import') root.current.querySelector('[data-library-import-text]')?.focus();
    else if (next === 'switch') root.current.querySelector('.library-browse-toggle')?.focus({ preventScroll: true });
    else if (next !== 'detail' && next.isConnected && !next.disabled && next.getClientRects().length) next.focus({ preventScroll: true });
    else heading.current?.focus({ preventScroll: true });
  });

  const filtered = useMemo(() => {
    const filter = nameKey(query.trim());
    return filter ? lists.filter(({ name }) => nameKey(name).includes(filter)) : lists;
  }, [lists, query]);
  const tabbable = filtered.some(({ key }) => key === cursor) ? cursor
    : filtered.some(({ key }) => key === playlist?.key) ? playlist.key : filtered[0]?.key;

  function changeQuery(value) {
    setQuery(value);
    setCursor(null);
    if (!busy) setPendingDelete(null);
    if (list.current) list.current.scrollTop = 0;
  }
  function closeFilter() {
    changeQuery('');
    setFilterOpen(false);
    focusNext.current = filterToggle.current;
  }
  function selectPlaylist(key) {
    open(key);
    setPendingDelete(null);
    if (detailTool || compact) setTool(null);
    if (compact) {
      setBrowsing(false);
      focusNext.current = 'switch';
    }
  }
  function showCreated(key) {
    created(key);
    changeQuery('');
    setFilterOpen(false);
    setBrowsing(false);
    focusNext.current = 'detail';
  }
  function toggleBrowse() {
    if (browseVisible) {
      if (railTool) setTool(null);
      setBrowsing(false);
    } else {
      setBrowsing(true);
      focusNext.current = 'browse';
    }
  }
  function toggleTool(event, kind, key) {
    if (tool?.kind === kind && tool.key === key) {
      setTool(null);
      return;
    }
    setTool({ kind, key, trigger: event.currentTarget });
    if (kind !== 'new' && kind !== 'rename' && kind !== 'replace') focusNext.current = kind === 'import' && !compact ? 'import' : 'tool';
  }
  function closeTool(expected, result) {
    if (latest.current.tool !== expected) return;
    setTool(null);
    if (expected.kind === 'new' && result?.key) showCreated(result.key);
    else {
      if (expected.kind === 'import' && result && compact) setBrowsing(true);
      focusNext.current = expected.trigger;
    }
  }
  async function changePlaylist(kind) {
    if (busy || (kind !== 'duplicate' && (!playlist.items.length || selectedIsActive))) return;
    const source = playlist;
    const editing = detailTool;
    setBusy(true);
    const result = kind === 'duplicate'
      ? await run('playlist_duplicate', { key: source.key }, { success: t('Playlist duplicated.') })
      : await run('playlist_enqueue', { key: source.key, replace: kind === 'replace' },
        { success: kind === 'replace' ? t('Active list replaced.') : t('Playlist appended to the active list.') });
    setBusy(false);
    if (!result) return;
    if (kind === 'duplicate' && result.key && latest.current.playlist?.key === source.key) {
      if (latest.current.tool?.key === source.key) setTool(null);
      showCreated(result.key);
    } else if (kind === 'replace') closeTool(editing);
  }
  function cancelDelete() {
    focusNext.current = pendingDelete.trigger;
    setPendingDelete(null);
  }
  function askDelete(event, key) {
    if (pendingDelete?.key === key) cancelDelete();
    else setPendingDelete({ key, trigger: event.currentTarget });
  }
  async function deletePlaylist(event, key) {
    if (busy || pendingDelete?.key !== key) return;
    const row = event.currentTarget.closest('.library-row');
    const neighbor = row.nextElementSibling ?? row.previousElementSibling;
    setBusy(true);
    const result = await run('playlist_delete', { key }, { success: t('Playlist deleted.') });
    setBusy(false);
    if (!result) return;

    if (key === playlist?.key && latest.current.selection === selection) {
      const index = lists.findIndex((entry) => entry.key === key);
      const remaining = latest.current.lists.filter((entry) => entry.key !== key);
      const next = remaining[Math.min(index, remaining.length - 1)];
      choose(next.key);
      if (latest.current.tool?.key === key) setTool(null);
    }
    if (row.contains(document.activeElement) || document.activeElement === document.body) {
      focusNext.current = neighbor?.querySelector('.library-option') ?? search.current ?? filterToggle.current;
    }
    setPendingDelete(null);
  }
  async function transferTracks(source, target, move, control) {
    if (transferring || source.playlist === target.key) return;
    const destination = control?.closest('.library-row').querySelector('.library-option');
    setTransferring(true);
    const result = await copyTracks(run, source, target.key, move, target.name);
    if (result && move && control &&
      (document.activeElement === control || (!control.isConnected && document.activeElement === document.body))) destination?.focus();
    setTransferring(false);
  }
  function hoverDrop(event) {
    const source = draggedTracks(event);
    const row = event.target.closest('.library-row');
    if (!source || !row || source.playlist === row.dataset.playlistKey || transferring) {
      clearDrop();
      return;
    }
    event.preventDefault();
    const moving = event.altKey;
    event.dataTransfer.dropEffect = moving ? 'move' : 'copy';
    if (dropRow.current !== row) {
      clearDrop();
      dropRow.current = row;
      row.classList.add('library-drop');
    }
    row.classList.toggle('library-drop-move', moving);
  }
  function dropTracks(event) {
    clearDrop();
    const source = draggedTracks(event);
    const row = event.target.closest('.library-row');
    if (!source || !row || source.playlist === row.dataset.playlistKey) return;
    const target = filtered.find(({ key }) => key === row.dataset.playlistKey);
    event.preventDefault();
    transferTracks(source, target, event.altKey);
  }
  function browseKeys(event) {
    const option = event.target.closest('.library-option');
    if (!option || event.isComposing || event.altKey || event.ctrlKey || event.metaKey) return;
    const row = option.closest('.library-row');
    if (event.key === 'Delete') {
      event.preventDefault();
      event.stopPropagation();
      const key = row.dataset.playlistKey;
      if (key && connected && !busy && !event.repeat) setPendingDelete({ key, trigger: option });
      return;
    }
    if (!['ArrowUp', 'ArrowDown', 'Home', 'End'].includes(event.key)) return;
    event.preventDefault();
    const target = event.key === 'ArrowUp' ? row.previousElementSibling ?? list.current.lastElementChild
      : event.key === 'ArrowDown' ? row.nextElementSibling ?? list.current.firstElementChild
      : event.key === 'Home' ? list.current.firstElementChild : list.current.lastElementChild;
    target?.querySelector('.library-option').focus();
  }

  return html`<div ref=${root} class=${`library-workspace${browseVisible ? ' library-browsing' : ''}`}>
    <section class="card library-rail" aria-labelledby="library-title">
      <header class="library-rail-head">
        <div class=${`library-title${filterOpen && (!compact || browseVisible) ? ' sr-only' : ''}`}><h2 id="library-title">${t('Playlists')}</h2>
          <span class="count"><span aria-hidden="true">${libraryCount}</span>
            <span class="sr-only">${t('{count} including Queue', { count: libraryCount })}</span></span>
        </div>
        ${filterOpen && (!compact || browseVisible) && html`<input ref=${search} autoFocus type="search" aria-label=${t('Filter playlists by name')}
          placeholder=${t('Filter playlists')} value=${query} onInput=${(event) => changeQuery(event.currentTarget.value)}
          onKeyDown=${(event) => {
            if (event.isComposing) return;
            if (event.key === 'Escape') { event.preventDefault(); closeFilter(); }
            if (event.key === 'ArrowDown' && filtered.length) {
              event.preventDefault();
              list.current?.querySelector('.library-option[tabindex="0"]')?.focus();
            }
          }} />`}
        <div class="library-actions" role="group" aria-label=${t('Library actions')}>
          ${(!compact || browseVisible) && html`<button ref=${filterToggle} class="icon-button" type="button" aria-expanded=${filterOpen}
            aria-label=${filterOpen ? t('Close playlist filter') : t('Find playlist')} title=${filterOpen ? t('Close playlist filter') : t('Find playlist')}
            onClick=${() => filterOpen ? closeFilter() : setFilterOpen(true)}><${Icon} name=${filterOpen ? 'close' : 'search'} /></button>`}
          <${IconButton} icon=${browseVisible ? 'back' : 'queue'} label=${browseVisible ? t('Show selected playlist') : t('Browse playlists')} className="library-browse-toggle" aria-expanded=${browseVisible} aria-controls="library-browser" onClick=${toggleBrowse} />
          ${(!filterOpen || (compact && !browseVisible)) && html`<${IconButton} icon="plus" label=${t('New playlist')} className="primary" aria-expanded=${railTool?.kind === 'new'} onClick=${(event) => toggleTool(event, 'new')} />
          <${IconButton} icon="upload" label=${t('Import playlists')} aria-expanded=${railTool?.kind === 'import'} onClick=${(event) => toggleTool(event, 'import')} />
          <${IconButton} icon="download" label=${t('Export all playlists')} aria-expanded=${railTool?.kind === 'export-all'} onClick=${(event) => toggleTool(event, 'export-all')} />`}
        </div>
      </header>
      ${railTool?.kind === 'new' && html`<div class="library-tool library-name"><${PlaylistName} close=${(result) => closeTool(railTool, result)} run=${run} /></div>`}
      ${railTool?.kind === 'import' && html`<${ImportForm} ...${{ playlists, run, notify }} close=${(result) => closeTool(railTool, result)} />`}
      ${railTool?.kind === 'export-all' && html`<${ExportLinks} close=${() => closeTool(railTool)} />`}
      <div id="library-browser" class="library-browser" onKeyDown=${(event) => {
        if (event.key !== 'Escape' || event.isComposing || busy) return;
        if (pendingDelete) { event.preventDefault(); cancelDelete(); }
        else if (filterOpen) { event.preventDefault(); closeFilter(); }
        else if (compact) { toggleBrowse(); focusNext.current = 'switch'; }
      }}>
        ${offered && canChoosePlaylist && html`<div class="library-transfer">
          <p><strong>${n('{count} clip selected.', '{count} clips selected.', offered.keys.length)}</strong> ${t('Choose copy or move on another list.')}
            <span class="library-drag-hint"> ${t('Drag to copy; hold Alt to move.')}</span>
          </p>
        </div>`}
        ${filtered.length > 0 ? html`<ul ref=${list} class="library-list" data-transferring-tracks=${Boolean(offered && canChoosePlaylist)}
          role="list" aria-label=${t('Queue and saved playlists')} onKeyDown=${browseKeys}
          onDragOver=${hoverDrop} onDrop=${dropTracks} onDragLeave=${(event) => {
            if (dropRow.current && !dropRow.current.contains(event.relatedTarget)) clearDrop();
          }}>
          ${filtered.map((entry) => {
            const { key, name } = entry;
            const canTransfer = offered && offered.playlist !== key;
            const confirming = pendingDelete?.key === key;
            const tabIndex = key === tabbable ? 0 : -1;
            const isActive = listIsActive(key, activePlaylist);
            return html`<li key=${key} class=${`library-row${isActive ? ' list-marker' : ''}`} data-playlist-key=${key} onFocusin=${() => setCursor(key)}>
              <${PlaylistRowControls} list=${entry} active=${isActive} resumeKey=${(isActive ? current : null) ?? playback?.[key]?.current}
                running=${isActive && playing} disabled=${!connected || pending || confirming}
                onPlay=${() => { setPendingDelete(null); play(key); }}
                browse=${{
                  class: 'library-option',
                  'aria-current': key === playlist?.key ? 'true' : null,
                  'aria-keyshortcuts': key ? 'Delete' : undefined,
                  tabIndex,
                  onClick: () => selectPlaylist(key),
                }} />
              ${canTransfer && !confirming && html`<div class="library-row-transfer">
                <${IconButton} icon="copy" className="library-copy" label=${t('Copy selected clips to {name}', { name })} tabIndex=${tabIndex}
                  aria-disabled=${transferring || undefined} onClick=${(event) => transferTracks(offered, entry, false, event.currentTarget)} />
                <${IconButton} icon="arrow" className="library-copy" label=${t('Move selected clips to {name}', { name })} tabIndex=${tabIndex}
                  aria-disabled=${transferring || undefined} onClick=${(event) => transferTracks(offered, entry, true, event.currentTarget)} />
              </div>`}
              ${key && html`<div class="library-row-delete" data-armed=${confirming}><${ConfirmAction} icon="trash" className="library-delete"
                label=${t('Delete playlist {name}', { name })} tabIndex=${tabIndex} end=${true} armed=${confirming} busy=${busy} action=${t('Delete playlist “{name}”', { name })}
                cancelLabel=${t('Cancel deleting playlist “{name}”', { name })} onToggle=${(event) => askDelete(event, key)}
                onConfirm=${(event) => deletePlaylist(event, key)} /></div>`}
            </li>`;
          })}
        </ul>` : html`<div class="empty-state library-empty" role="status"><${Icon} name="search" />
          <p>${t('No matching lists')}</p><small>${t('Try another name or clear the filter.')}</small>
        </div>`}
      </div>
    </section>
    <section class="card library-detail" aria-labelledby="library-playlist-title">
      ${playlist ? html`
        <header class="library-detail-head">
          <div class="library-detail-title">
            <${Artwork} item=${playlist.items[0]} />
            <div class="library-detail-name"><p class="eyebrow">${t('Play order')}</p>
              <h2 id="library-playlist-title" ref=${heading} tabIndex="-1" title=${playlist.name}
                aria-label=${selectedIsActive ? t('{name}, active playlist', { name: playlist.name }) : undefined}><bdi>${playlist.name}</bdi></h2></div>
            <span class="count"><span aria-hidden="true">${integer.format(playlist.items.length)}</span>
              <span class="sr-only">${clipCount(playlist.items.length)}</span></span>
          </div>
          <div class="library-actions library-detail-actions" role="group" aria-label=${t('Selected playlist actions')}>
            <${IconButton} icon="play" label=${t('Play or resume {name}', { name: playlist.name })} className="primary" disabled=${!playlist.items.length}
              onClick=${() => run('playlist_play', { playlist: playlist.key })} />
            ${playlist.key && !selectedIsActive && html`
              <${IconButton} icon="listPlus" label=${t('Append playlist to the active list')} disabled=${busy || !playlist.items.length} onClick=${() => changePlaylist('append')} />
              <${ConfirmAction} key=${playlist.key} icon="replace" label=${t('Replace the active list with this playlist')} end=${true}
                armed=${detailTool?.kind === 'replace'} busy=${busy} disabled=${!playlist.items.length}
                action=${n('Replace the active list with {count} clip from “{name}”', 'Replace the active list with {count} clips from “{name}”',
                  playlist.items.length, { name: playlist.name })}
                cancelLabel=${t('Cancel replacing the active list')}
                onToggle=${(event) => toggleTool(event, 'replace', playlist.key)} onConfirm=${() => changePlaylist('replace')} />
            `}
            ${playlist.key ? html`
              <${IconButton} icon="edit" label=${t('Rename playlist')} aria-expanded=${detailTool?.kind === 'rename'} disabled=${busy} onClick=${(event) => toggleTool(event, 'rename', playlist.key)} />
              <${IconButton} icon="copy" label=${t('Duplicate playlist')} disabled=${busy} onClick=${() => changePlaylist('duplicate')} />
              <${IconButton} icon="download" label=${t('Export playlist data or download cached media')} aria-expanded=${detailTool?.kind === 'export-one'} onClick=${(event) => toggleTool(event, 'export-one', playlist.key)} />
            ` : selectedIsActive && html`<${IconButton} icon="save" label=${t('Save Queue as playlist')} disabled=${!playlist.items.length}
              aria-expanded=${detailTool?.kind === 'save'} onClick=${(event) => toggleTool(event, 'save', '')} />`}
            <${ClearPlaylist} key=${playlist.key} playlist=${playlist.key} name=${playlist.name} active=${active && !browseVisible}
              ...${{ connected, heading, run }} canClear=${Boolean(playlist.items.length || playlistImports.length)}
              reset=${Boolean(detailTool || pendingDelete)} onArm=${() => { setTool(null); setPendingDelete(null); }} />
          </div>
        </header>
        ${detailTool?.kind === 'rename' && html`<div class="library-tool library-name"><${PlaylistName} key=${playlist.key} ...${{ playlist, run }} close=${(result) => closeTool(detailTool, result)} /></div>`}
        ${selectedIsActive && detailTool?.kind === 'save' && html`<div class="library-tool library-name"><${PlaylistName} saveQueue=${true} run=${run}
          close=${(result) => { closeTool(detailTool); if (result?.key) showCreated(result.key); }} /></div>`}
        ${detailTool?.kind === 'export-one' && html`<${ExportLinks} ...${{ playlist, cacheDownloads }} selectedKeys=${offered?.keys} close=${() => closeTool(detailTool)} />`}
      ` : html`<header class="library-detail-head">
        <h2 id="library-playlist-title" ref=${heading} tabIndex="-1">${waiting ? t('Opening playlist…') : t('Add links')}</h2>
      </header>`}
      ${!waiting && html`<${PasteBox} key=${playlist?.key} inLibrary targetKey=${playlist ? listTarget(playlist.key) : null}
        active=${active && !browseVisible}
        ...${{ playlists, run, notify, hasAnchor, onAdded }} onPlaylistCreated=${(key) => {
          const selectedKey = latest.current.playlist?.key;
          if (selectedKey === playlist?.key || selectedKey === key) showCreated(key);
        }} />`}
      ${playlist && html`
        <div class="library-tracks">
          <${OrderedItems} key=${playlist.key} items=${playlist.items} ready=${Boolean(snapshot.queue)} playlist=${playlist.key} playback=${playback?.[playlist.key]} active=${active && !browseVisible}
            ...${{ activePlaylist, current, player, revision, cacheCoverage, cacheDownloads, run, opening, reveal }}
            presenting=${snapshot.presentation?.active} onSelect=${setTrackSelection}
            leading=${playlistImports.length ? html`<${PlaylistImports} imports=${playlistImports} run=${run} emptyList=${!playlist.items.length} />` : null}
            choosePlaylist=${canChoosePlaylist ? chooseDestination : null} dropTracks=${(source) => transferTracks(source, playlist, source.move)} />
        </div>
      `}
    </section>
  </div>`;
}

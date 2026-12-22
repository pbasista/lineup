import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { photoImageUrl, photoRequest, usePhotoQuery } from './api.js';
import { CacheIcon, Choice, Icon, IconButton, OptionButtons, time } from './ui.js';
import { PhotoControls } from './playback.js';
import { maxPhotoRefs, newShow, PhotoEditor, photoRefKey } from './photo-editor.js';
import { locale, message, n, t } from './i18n.js';

const empty = [];
const pageSize = 30;
const albumPageSize = 8;
const filters = [['all', t('All media')], ['image', t('Photos')], ['video', t('Videos')]];
const cacheText = { full: t('Fully cached on LineUp'), partial: t('Partially cached on LineUp'), none: t('Not cached on LineUp') };
const photoDate = new Intl.DateTimeFormat(locale, { dateStyle: 'medium' });
const number = new Intl.NumberFormat(locale).format;
const pageRange = (start, end, total) => t('{start}–{end} of {total}', { start: number(start), end: number(end), total: number(total) });
const assetQuery = (album, offset, limit, type) => `assets?${new URLSearchParams({ album, offset, limit, ...(type !== 'all' && { type }) })}`;
const assetTitle = (asset) => asset.title || (asset.type === 'video' ? t('Untitled video') : t('Untitled photo'));

function PhotoImage({ album, id, type, preview, eager }) {
  const [unavailable, setUnavailable] = useState(false);
  const src = photoImageUrl(album, id, preview);
  return html`<span class="photo-image" data-unavailable=${unavailable || undefined}>
    <${Icon} name=${type === 'video' ? 'play' : 'photo'} />
    ${!unavailable && src && html`<img src=${src} alt="" decoding="async" loading=${eager ? 'eager' : 'lazy'} referrerpolicy="no-referrer" draggable=${false} onError=${() => setUnavailable(true)} />`}
    ${unavailable && html`<small>${t('Image unavailable')}</small>`}
  </span>`;
}

function OnTV({ presentation, connected, run, showTV }) {
  const [target, setTarget] = useState(null);
  const { active, paused, loading, video, standby, index, count, name, title, album, id, error, interval } = presentation;
  if (!active && !error) return null;
  if (!active) return html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(error)}</span></p>`;
  async function jump(event) {
    event.preventDefault();
    const index = Number(target) - 1;
    if (Number.isInteger(index) && index >= 0 && index < count && await run('photo', { action: 'jump', index })) setTarget(null);
  }
  return html`<section class="card photo-card photo-on-tv" aria-labelledby="photo-live-title">
    ${album && id && html`<${PhotoImage} key=${`${album}/${id}`} ...${{ album, id }} type=${video ? 'video' : 'image'} />`}
    <div class="photo-live-copy"><p class="eyebrow">${t('Now on TV')}</p><h3 id="photo-live-title" dir="auto">${name || t('Slideshow')}</h3>
      ${title && html`<p class="muted" dir="auto">${title}</p>`}
      <div class="photo-status"><span class="tag tag-accent">${standby ? t('Standby') : loading ? t('Preparing slide') : paused ? t('Paused') : interval === 0 ? t('Manual advance') : t('Playing')}</span>
        ${count > 0 && html`<small>${t('Slide {position} of {total}', { position: number(index + 1), total: number(count) })}</small>`}</div>
      ${error && html`<small class="photo-field-error" role="status">${message(error)}</small>`}
    </div>
    <div class="photo-live-actions">
      <${PhotoControls} ...${{ presentation, connected, run }} />
      <div class="actions">
        ${count > 1 && html`<form class="actions photo-jump" onSubmit=${jump}>
          <label class="sr-only" for="photo-jump-index">${t('Slide number')}</label><input id="photo-jump-index" type="number" required min="1" max=${count} step="1" value=${target ?? index + 1} disabled=${!connected} onInput=${(event) => setTarget(event.currentTarget.value)} />
          <button type="submit" disabled=${!connected || target == null}>${t('Jump')}</button>
        </form>`}
        <button type="button" onClick=${showTV}><${Icon} name="screen" />${t('TV preview')}</button>
      </div>
    </div>
  </section>`;
}

function AssetDetails({ asset, album, index, count, canMove, move, loading, pageError, retry, playlists, connected, dismiss, notify, showPlaylists }) {
  const heading = useRef(null);
  const title = assetTitle(asset);
  const video = asset.type === 'video';
  const [playlist, setPlaylist] = useState('');
  const [busy, setBusy] = useState('');
  const [error, setError] = useState('');
  const taken = Date.parse(asset.date);
  const actionsDisabled = !connected || Boolean(busy) || loading;
  const previousDisabled = Boolean(busy) || !canMove(-1);
  const nextDisabled = Boolean(busy) || !canMove(1);
  useLayoutEffect(() => { heading.current.focus(); }, []);
  useLayoutEffect(() => {
    setPlaylist('');
    setError('');
  }, [asset.id]);

  function browse(step, fromKeyboard = false) {
    if (step < 0 ? previousDisabled : nextDisabled) return;
    if (fromKeyboard) heading.current.focus({ preventScroll: true });
    move(step);
  }
  function onKeyDown(event) {
    if (busy || event.defaultPrevented || event.isComposing || event.altKey || event.ctrlKey || event.metaKey ||
        event.shiftKey || event.target.isContentEditable || event.target.closest('input, select, textarea')) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      dismiss();
    } else if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
      event.preventDefault();
      browse(event.key === 'ArrowLeft' ? -1 : 1, true);
    }
  }
  async function useAsset(action) {
    if (actionsDisabled) return;
    setBusy(action);
    setError('');
    try {
      if (video) {
        await photoRequest('play', { album: album.id, id: asset.id, ...(action === 'enqueue' && { enqueue: true }), ...(action === 'save' && { playlist }) });
        notify(action === 'play' ? t('Immich video sent to the TV.') : action === 'enqueue' ? t('Immich video added to the queue.') : t('Immich video saved to the playlist.'));
      } else {
        const show = { ...newShow(), name: t('Photo'), refs: [{ album: album.id, id: asset.id }], interval: 0, layout: 'fit', music: null };
        await photoRequest('play', { show });
        notify(t('Immich photo sent to the TV.'));
      }
      dismiss();
    } catch (failure) {
      setError(message(failure.message));
    } finally {
      setBusy('');
    }
  }
  const position = count > 1 && !loading ? { position: number(index + 1), total: number(count) } : null;
  return html`<section class="stack photo-asset-details" aria-labelledby="photo-detail-title" tabIndex="-1" onKeyDown=${onKeyDown}>
      <header class="photo-card-head"><div><p class="eyebrow">${video ? t('Immich video') : t('Immich photo')}</p><h3 id="photo-detail-title" ref=${heading} tabIndex="-1" dir="auto">${title}</h3></div>
        <button type="button" aria-keyshortcuts="Escape" disabled=${Boolean(busy)} onClick=${dismiss}><${Icon} name="back" />${t('Back to album')}</button>
      </header>
      <${PhotoImage} key=${asset.id} album=${album.id} id=${asset.id} type=${asset.type} preview=${!video} eager=${true} />
      ${count > 1 && html`<nav class="photo-pager photo-detail-nav" aria-label=${t('Album media')}>
        <${IconButton} icon="left" label=${t('Previous item')} aria-keyshortcuts="ArrowLeft" aria-disabled=${previousDisabled} onClick=${() => browse(-1)} />
        <small role="status">${loading ? t('Loading…') : html`<span class="sr-only">${t('{title}, item {position} of {total}', { title, ...position })}</span><span aria-hidden="true">${t('{position} of {total}', position)}</span>`}</small>
        <${IconButton} icon="right" label=${t('Next item')} aria-keyshortcuts="ArrowRight" aria-disabled=${nextDisabled} onClick=${() => browse(1)} />
      </nav>`}
      ${pageError && html`<div class="stack">
        <p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${pageError}</span></p>
        <div class="actions"><button type="button" disabled=${actionsDisabled} onClick=${() => {
          heading.current.focus({ preventScroll: true });
          retry();
        }}><${Icon} name="refresh" />${t('Retry loading album page')}</button></div>
      </div>`}
      <div class="photo-status"><span class="tag" dir="auto">${album.name}</span>${asset.duration > 0 && html`<small>${time(asset.duration)}</small>`}
        ${Number.isFinite(taken) && html`<small>${photoDate.format(taken)}</small>`}
        ${cacheText[asset.cache] && html`<${CacheIcon} coverage=${asset.cache} label=${cacheText[asset.cache]} />`}</div>
      ${video && html`<div class="stack">
        <div class="actions">
          <button type="button" class="primary" disabled=${actionsDisabled} onClick=${() => useAsset('play')}><${Icon} name="play" />${busy === 'play' ? t('Starting…') : t('Play video on TV')}</button>
          <button type="button" disabled=${actionsDisabled} onClick=${() => useAsset('enqueue')}><${Icon} name="listPlus" />${busy === 'enqueue' ? t('Adding…') : t('Add to queue')}</button>
        </div>
        ${playlists.length ? html`<form class="photo-save-video" onSubmit=${(event) => { event.preventDefault(); if (playlist) useAsset('save'); }}>
          <label class="field">${t('Save in a playlist')}<${Choice} value=${playlist} options=${[['', t('Choose playlist')], ...playlists.map(({ key, name }) => [key, name])]} update=${setPlaylist} disabled=${actionsDisabled} /></label>
          <button type="submit" disabled=${actionsDisabled || !playlists.some(({ key }) => key === playlist)}><${Icon} name="save" />${busy === 'save' ? t('Saving…') : t('Save video')}</button>
        </form>` : html`<div class="actions"><small class="muted">${t('Create a playlist before saving videos.')}</small><button type="button" disabled=${Boolean(busy)} onClick=${() => { dismiss(); showPlaylists(); }}>${t('Open Playlists')}</button></div>`}
      </div>`}
      ${!video && html`<div class="actions"><button type="button" class="primary" disabled=${actionsDisabled} onClick=${() => useAsset('play')}><${Icon} name="screen" />${busy ? t('Starting…') : t('Show photo on TV')}</button><small class="muted">${t('Stays on screen until you stop the slideshow.')}</small></div>`}
      ${error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${error}</span></p>`}
  </section>`;
}

function AlbumPicker({ albums, selected, choose, disabled, imageVersion }) {
  const [offset, setOffset] = useState(() => Math.max(0, Math.floor(albums.findIndex(({ id }) => id === selected) / albumPageSize)));
  const page = Math.min(offset, Math.ceil(albums.length / albumPageSize) - 1);
  const start = page * albumPageSize;
  const end = Math.min(start + albumPageSize, albums.length);
  return html`<section class="stack photo-albums" aria-label=${t('Choose an Immich album')}>
    <ul class="photo-album-grid">${albums.slice(start, end).map(({ id, name, count, cover }) => html`<li key=${id}>
      <button type="button" class="photo-album-card" aria-pressed=${id === selected} disabled=${disabled} onClick=${() => choose(id)}>
        <${PhotoImage} key=${`${cover}/${imageVersion}`} album=${id} id=${cover} />
        <span class="photo-album-title" dir="auto" title=${name}>${name || t('Untitled album')}</span>
        ${typeof count === 'number' && html`<small>${n('{count} item', '{count} items', count)}</small>`}
      </button>
    </li>`)}</ul>
    ${albums.length > albumPageSize && html`<nav class="photo-pager" aria-label=${t('Pages of albums')}>
      <${IconButton} icon="left" label=${t('Previous albums')} disabled=${disabled || page === 0} onClick=${() => setOffset(page - 1)} />
      <small>${pageRange(start + 1, end, albums.length)}</small>
      <${IconButton} icon="right" label=${t('Next albums')} disabled=${disabled || end === albums.length} onClick=${() => setOffset(page + 1)} />
    </nav>`}
  </section>`;
}

function PageButtons({ page, total, move, disabled, label }) {
  return html`<nav class="photo-pager" aria-label=${label}>
    <${IconButton} icon="left" label=${t('Previous photo page')} disabled=${disabled || page === 0} onClick=${() => move(page - 1)} />
    <small>${pageRange(page * pageSize + 1, Math.min((page + 1) * pageSize, total), total)}</small>
    <${IconButton} icon="right" label=${t('Next photo page')} disabled=${disabled || (page + 1) * pageSize >= total} onClick=${() => move(page + 1)} />
  </nav>`;
}

function OfflineAlbum({ pinned, progress, disabled, busy, toggle }) {
  const state = progress?.state;
  const pending = state === 'queued' || state === 'running';
  return html`<div class="photo-offline">
    <div class="actions"><button type="button" aria-pressed=${pinned} disabled=${disabled || busy} onClick=${() => toggle(!pinned)}><${Icon} name="download" />${busy ? t('Updating…') : t('Keep album offline')}</button>
      ${state === 'error' && pinned && html`<button type="button" disabled=${disabled || busy} onClick=${() => toggle(true)}><${Icon} name="refresh" />${t('Retry offline download')}</button>`}
    </div>
    ${pinned && html`<div class="photo-offline-status" role="status">
      <small>${state === 'ready' ? t('Ready for offline playback') : pending
        ? progress.total > 0 ? t('Preparing offline · {done} of {total}', { done: number(progress.done ?? 0), total: number(progress.total) }) : t('Preparing offline…')
        : state === 'error' ? t('Offline download incomplete') : t('Marked for offline playback')}</small>
      ${pending && html`<progress value=${progress.total > 0 ? progress.done ?? 0 : undefined} max=${progress.total || 1} aria-label=${t('Album offline download')} />`}
      ${state === 'error' && progress.error && html`<small class="photo-field-error">${message(progress.error)}</small>`}
    </div>`}
  </div>`;
}

function PhotoTile({ asset, album, selected, anchor, disabled, select, inspect, imageVersion }) {
  const { type, id, duration, revision, cache } = asset;
  const title = assetTitle(asset);
  return html`<li class="photo-tile" data-selected=${selected}>
    <button type="button" class="photo-tile-select" aria-pressed=${selected} aria-label=${t('Select {title}', { title })} disabled=${disabled} onClick=${select}>
      <${PhotoImage} key=${`${revision ?? ''}/${imageVersion}`} album=${album} id=${id} type=${type} />
      <span class="photo-tile-selected"><${Icon} name=${selected ? 'check' : 'plus'} /></span>
      ${anchor && html`<span class="photo-tile-range">${t('Range start')}</span>`}
      ${type === 'video' && html`<span class="photo-tile-video"><${Icon} name="play" />${duration > 0 ? time(duration) : t('Video')}</span>`}
    </button>
    <div class="photo-tile-caption">
      <div class="row-copy"><strong dir="auto" title=${title}>${title}</strong></div>
      ${cacheText[cache] && html`<${CacheIcon} coverage=${cache} label=${cacheText[cache]} />`}
      <${IconButton} icon=${type === 'video' ? 'play' : 'expand'} label=${type === 'video' ? t('Video actions for {title}', { title }) : t('Preview {title}', { title })} data-inspect=${id} onClick=${inspect} />
    </div>
  </li>`;
}

function PhotoWorkspace({ snapshot, active, connected, notify, showPlaylists, showPhotoSettings }) {
  const { immich, playlists = empty } = snapshot;
  const visible = active && connected;
  const albums = usePhotoQuery('albums', visible);
  const shows = usePhotoQuery('shows', visible);
  const [chosenAlbum, setChosenAlbum] = useState('');
  const [filter, setFilter] = useState('all');
  const [page, setPage] = useState(0);
  const [show, setShow] = useState(newShow);
  const [dirty, setDirty] = useState(false);
  const [editorBusy, setEditorBusy] = useState(false);
  const [inspected, setInspected] = useState(null);
  const [rangeMode, setRangeMode] = useState(false);
  const [anchor, setAnchor] = useState(null);
  const [rangeBusy, setRangeBusy] = useState(false);
  const [pinBusy, setPinBusy] = useState(false);
  const [albumPlayBusy, setAlbumPlayBusy] = useState(false);
  const [imageVersion, setImageVersion] = useState(0);
  const rangeRequest = useRef(null);
  const metadata = useRef(new Map());
  const gallery = useRef(null);
  const grid = useRef(null);
  const focusPage = useRef(false);
  const restoreAsset = useRef(null);
  const connection = immich.connection;
  const denied = connection === 'denied';
  const albumList = denied ? empty : albums.data ?? empty;
  const albumMap = useMemo(() => new Map(albumList.map((album) => [album.id, album])), [albumList]);
  const album = albumMap.get(chosenAlbum) ?? albumList[0];
  const progress = album && immich.progress?.[album.id];
  const pinned = album && (immich.offline ?? empty).includes(album.id);
  const inspecting = active && inspected?.album.id === album?.id ? inspected : null;
  const target = inspecting?.target;
  // Keep the gallery page at the displayed item until a cross-page move succeeds.
  const assetPage = target == null ? page : Math.floor(target / pageSize);
  const assetOffset = assetPage * pageSize;
  const assets = usePhotoQuery(album ? assetQuery(album.id, assetOffset, pageSize, filter) : '', visible && Boolean(album), progress?.state === 'ready');
  const items = assets.data?.items ?? empty;
  const total = assets.data?.total ?? (filter === 'all' ? album?.count ?? 0 : 0);
  const inspectCount = target == null ? assets.data?.total ?? inspecting?.count : inspecting.count;
  const targetAsset = target == null ? null : items[target - assetOffset];
  const pageError = target == null ? null : assets.error ? message(assets.error)
    : !assets.loading && assets.data && !targetAsset ? t('The album changed while browsing.') : null;
  const mediaVersion = `${imageVersion}/${connection}/${progress?.state === 'ready'}`;
  const selection = useMemo(() => new Set(show.refs.map(photoRefKey)), [show.refs]);
  const whole = album && selection.has(album.id);
  const blocked = rangeBusy || editorBusy;

  useEffect(() => () => rangeRequest.current?.abort(), []);
  useLayoutEffect(() => {
    if (focusPage.current) {
      gallery.current?.focus();
      focusPage.current = false;
    }
  }, [page]);
  useLayoutEffect(() => {
    if (targetAsset) {
      setPage(assetPage);
      setInspected({ album, asset: targetAsset, index: target, count: total });
    }
  }, [album, assetPage, target, targetAsset, total]);
  useLayoutEffect(() => {
    if (!inspected && restoreAsset.current) {
      if (active) {
        const button = grid.current?.querySelector(`[data-inspect="${CSS.escape(restoreAsset.current)}"]`);
        (button ?? gallery.current)?.focus();
      }
      restoreAsset.current = null;
    }
  }, [active, inspected]);
  useEffect(() => {
    if (!inspecting && assets.data && page > 0 && page * pageSize >= total) setPage(Math.max(0, Math.ceil(total / pageSize) - 1));
  }, [inspecting, page, total, assets.data]);
  useEffect(() => {
    if (inspected && !inspecting) setInspected(null);
  }, [inspected, inspecting]);
  useEffect(() => {
    if (!active) rangeRequest.current?.abort();
  }, [active]);

  function retainLabels(refs) {
    const keep = new Set(refs.map(photoRefKey));
    for (const key of metadata.current.keys()) if (!keep.has(key)) metadata.current.delete(key);
  }
  function change(patch) {
    if (patch.refs) retainLabels(patch.refs);
    setShow((previous) => ({ ...previous, ...patch }));
    setDirty(true);
  }
  function load(next, imported = false) {
    retainLabels(next.refs);
    setShow({ ...newShow(), ...next });
    setAnchor(null);
    setRangeMode(false);
    setDirty(imported);
  }
  function resetPage() {
    setPage(0);
    setAnchor(null);
    setRangeMode(false);
  }
  function chooseAlbum(id) {
    if (album?.id === id) return;
    setChosenAlbum(id);
    resetPage();
  }
  function dismissAsset() {
    setInspected((current) => {
      if (current !== inspected) return current;
      restoreAsset.current = current.asset.id;
      return null;
    });
  }
  function inspectAsset(asset, index) {
    setChosenAlbum(album.id);
    setInspected({ album, asset, index: assetOffset + index, count: total });
  }
  function canMoveAsset(step) {
    const next = inspecting.index + step;
    return target == null && next >= 0 && next < inspectCount && (connected || Boolean(items[next - assetOffset]));
  }
  function moveAsset(step) {
    const index = inspecting.index + step;
    const asset = items[index - assetOffset];
    if (asset) setInspected({ album, asset, index, count: total });
    else setInspected({ ...inspecting, target: index });
  }
  function pageTo(next, focus = false) {
    focusPage.current = focus;
    setPage(next);
  }
  function review() { document.getElementById('photo-editor')?.focus(); }
  function refresh() {
    albums.refresh();
    shows.refresh();
    if (album) assets.refresh();
    setImageVersion((current) => current + 1);
  }
  async function playAlbum() {
    if (!connected || albumPlayBusy) return;
    setAlbumPlayBusy(true);
    try {
      const name = Array.from(album.name || t('Album slideshow')).slice(0, 120).join('');
      await photoRequest('play', { show: { ...newShow(), name, refs: [{ album: album.id }], music: null } });
      notify(t('Album slideshow sent to the TV.'));
    } catch (error) {
      notify(message(error.message), { error: true });
    } finally {
      setAlbumPlayBusy(false);
    }
  }
  async function togglePin(enabled) {
    if (pinBusy || !connected) return;
    setPinBusy(true);
    try {
      await photoRequest('offline', { album: album.id, enabled });
      assets.refresh();
      notify(enabled ? t('Offline album download requested.') : t('Offline album copy unpinned.'));
    } catch (error) {
      notify(message(error.message), { error: true });
    } finally {
      setPinBusy(false);
    }
  }
  function replaceAlbum() {
    const first = show.refs.findIndex((ref) => ref.album === album.id);
    const refs = show.refs.filter((ref) => ref.album !== album.id);
    if (!whole) {
      if (refs.length === maxPhotoRefs) { notify(n('Limit: {count} selection per presentation.', 'Limit: {count} selections per presentation.', maxPhotoRefs), { error: true }); return; }
      refs.splice(first < 0 ? refs.length : first, 0, { album: album.id });
    }
    setRangeMode(false);
    setAnchor(null);
    change({ refs });
  }
  function add(items) {
    const refs = show.refs.slice();
    const added = [];
    for (const asset of items) {
      const ref = { album: album.id, id: asset.id };
      const key = photoRefKey(ref);
      if (!selection.has(key)) {
        refs.push(ref);
        added.push([key, asset]);
      }
    }
    if (refs.length > maxPhotoRefs) throw new Error(n('Limit: {count} selection per presentation.', 'Limit: {count} selections per presentation.', maxPhotoRefs));
    if (!added.length) return;
    for (const [key, item] of added) metadata.current.set(key, item);
    change({ refs });
  }
  function addPage() {
    try { add(items); } catch (error) { notify(error.message, { error: true }); }
  }
  async function selectRange(start, end) {
    const low = Math.min(start.index, end.index);
    const high = Math.max(start.index, end.index);
    if (high - low + 1 > maxPhotoRefs) throw new Error(n('Select at most {count} item in a range.', 'Select at most {count} items in a range.', maxPhotoRefs));
    const withinPage = low >= assetOffset && high < assetOffset + items.length;
    if (withinPage && items[start.index - assetOffset]?.id === start.id) {
      add(items.slice(low - assetOffset, high - assetOffset + 1));
      return;
    }
    const controller = new AbortController();
    rangeRequest.current = controller;
    setRangeBusy(true);
    try {
      const selected = [];
      for (let offset = low; offset <= high; offset += 100) {
        const limit = Math.min(100, high + 1 - offset);
        const { items } = await photoRequest(assetQuery(album.id, offset, limit, filter), undefined, controller.signal);
        for (const item of items) selected.push(item);
      }
      if (controller.signal.aborted) return;
      if (selected.length !== high - low + 1 || selected[start.index - low]?.id !== start.id || selected[end.index - low]?.id !== end.id) {
        setAnchor(null);
        assets.refresh();
        throw new Error(t('The album changed while selecting this range. Pick a new start and end.'));
      }
      add(selected);
    } catch (error) {
      if (!controller.signal.aborted) throw error;
    } finally {
      rangeRequest.current = null;
      setRangeBusy(false);
    }
  }
  async function select(event, asset, index) {
    if (whole || blocked) return;
    const current = { album: album.id, id: asset.id, index: assetOffset + index };
    const from = anchor?.album === album.id ? anchor : null;
    try {
      if (from && (rangeMode || event.shiftKey)) {
        await selectRange(from, current);
        setRangeMode(false);
      } else if (!rangeMode) {
        const key = photoRefKey(current);
        if (selection.has(key)) change({ refs: show.refs.filter((ref) => photoRefKey(ref) !== key) });
        else add([asset]);
      }
      setAnchor(current);
    } catch (error) { notify(message(error.message), { error: true }); }
  }

  return html`<div class="photo-workspace">
    <section class="card photo-card stack" aria-labelledby="photo-gallery-title">
      <header class="photo-card-head" ref=${gallery} tabIndex="-1"><div><p class="eyebrow">${t('Shared from Immich')}</p><h3 id="photo-gallery-title">${t('Albums')}</h3></div>
        <div class="actions"><${IconButton} icon="refresh" label=${t('Refresh photos and cache status')} disabled=${!connected || blocked} onClick=${refresh} />
          <${IconButton} icon="settings" label=${t('Open Immich settings')} onClick=${showPhotoSettings} /></div>
      </header>
      ${!connected && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${t('Waiting for this browser to reconnect to LineUp.')}</span></p>`}
      ${connected && connection === 'offline' && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${t('Immich is offline. Previously loaded albums and media cached on LineUp may still be available.')}</span></p>`}
      ${connected && connection === 'denied' && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${t('Immich denied access. Test or replace the API key in Settings.')}</span></p>`}
      ${albums.error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(albums.error)}</span></p>`}
      ${!denied && !album && (albums.loading ? html`<p class="muted" role="status">${t('Loading albums…')}</p>` : albums.data && html`<div class="empty-state"><${Icon} name="photo" /><p>${t('No albums are shared with LineUp.')}</p><button type="button" onClick=${showPhotoSettings}>${t('Select albums in Settings')}</button></div>`)}
      ${inspecting ? html`<${AssetDetails} asset=${inspecting.asset} album=${inspecting.album} index=${inspecting.index} count=${inspectCount}
        ...${{ playlists, connected, notify, showPlaylists, pageError }} canMove=${canMoveAsset} move=${moveAsset}
        loading=${target != null && !pageError} retry=${assets.refresh} dismiss=${dismissAsset} />`
        : album && html`<div class="stack">
        ${albumList.length > 1 && html`<${AlbumPicker} albums=${albumList} selected=${album.id} choose=${chooseAlbum} disabled=${rangeBusy || pinBusy || !connected} imageVersion=${mediaVersion} />`}
        <div class="photo-album-tools">
          <button type="button" class="primary" disabled=${!connected || albumPlayBusy} onClick=${playAlbum}><${Icon} name="play" />${albumPlayBusy ? t('Starting…') : t('Play album')}</button>
          <${OfflineAlbum} ...${{ pinned, progress }} disabled=${!connected} busy=${pinBusy} toggle=${togglePin} />
        </div>
        <div class="photo-selection stack">
          <div class="actions" role="group" aria-label=${t('Album selection')}>
            <button type="button" disabled=${blocked} aria-pressed=${Boolean(whole)} onClick=${replaceAlbum}><${Icon} name="library" />${whole ? t('Remove whole album') : t('Add whole album')}</button>
            <button type="button" disabled=${blocked || whole || !items.length} onClick=${addPage}><${Icon} name="selectAll" />${t('Select page')}</button>
            <button type="button" disabled=${blocked || whole || !items.length} aria-pressed=${rangeMode} onClick=${() => { setRangeMode(!rangeMode); setAnchor(null); }}><${Icon} name="grip" />${t('Select range')}</button>
            <button type="button" class="photo-review" onClick=${review}><${Icon} name="arrow" />${t('Review selection')} <span class="count">${number(show.refs.length)}</span></button>
          </div>
          <small class="muted" role="status">${rangeBusy ? t('Selecting range…') : whole ? t('The whole album is in your presentation. Remove it to select individual items.')
            : rangeMode ? anchor ? t('Choose the last item. You can change pages.') : t('Choose the first item in the range.')
            : t('Tap a photo to select it. Shift-click or choose Select range to add a series of photos and videos.')}</small>
        </div>
        <div class="photo-gallery-meta">
          <h4 dir="auto">${album.name || t('Untitled album')} <span class="count">${number(total)}</span></h4>
          <div class="actions"><${OptionButtons} label=${t('Filter album media')} value=${filter} options=${filters} disabled=${rangeBusy || !connected} update=${(next) => {
            setFilter(next);
            resetPage();
          }} />
          ${total > pageSize && html`<${PageButtons} ...${{ page, total }} label=${t('Album pages')} disabled=${rangeBusy || !connected} move=${pageTo} />`}</div>
        </div>
        ${assets.error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(assets.error)}</span></p>`}
        ${!items.length && (assets.loading ? html`<p class="muted" role="status">${t('Loading album…')}</p>` : assets.data && html`<p class="muted">${filter === 'all' ? t('No photos or videos in this album.') : t('No media matches this filter.')}</p>`)}
        ${items.length > 0 && html`<ul class="photo-grid" aria-label=${t('Album photos and videos')} ref=${grid}>${items.map((asset, index) => html`<${PhotoTile} key=${asset.id} asset=${asset} imageVersion=${mediaVersion} album=${album.id}
          selected=${Boolean(whole || selection.has(photoRefKey({ album: album.id, id: asset.id })))} anchor=${rangeMode && anchor?.id === asset.id}
          disabled=${blocked || Boolean(whole)} select=${(event) => select(event, asset, index)} inspect=${() => inspectAsset(asset, index)} />`)}</ul>`}
        ${total > pageSize && items.length > 0 && html`<${PageButtons} ...${{ page, total }} label=${t('More album pages')} disabled=${rangeBusy || !connected} move=${(next) => pageTo(next, true)} />`}
      </div>`}
    </section>
    ${!denied && html`<${PhotoEditor} ...${{ show, dirty, load, change, playlists, connected, shows, notify }} albums=${albumMap} metadata=${metadata.current} blocked=${rangeBusy} onBusy=${setEditorBusy} />`}
  </div>`;
}

export default function Photos({ snapshot, active, connected, run, notify, showPhotoSettings, showTV, showPlaylists }) {
  const { immich, presentation } = snapshot;
  return html`<div class="view-stack">
    ${!immich?.configured && html`<header class="view-heading"><div><h2>${t('Photos')}</h2><p>${t('Show photos and videos from an Immich server on the TV, with or without music.')}</p></div><span class="view-icon"><${Icon} name="photo" /></span></header>`}
    ${presentation && html`<${OnTV} ...${{ presentation, connected, run, showTV }} />`}
    ${immich?.configured ? html`<${PhotoWorkspace} key=${immich.epoch} ...${{ snapshot, active, connected, notify, showPhotoSettings, showPlaylists }} />`
      : html`<section class="card photo-card empty-state"><${Icon} name="photo" />
          <h3>${connected ? t('Connect Immich') : t('Waiting for LineUp')}</h3>
          <p>${connected ? t('You’ll need the server address and an API key to choose which albums to share.') : t('Photos will appear when the controller reconnects.')}</p>
          ${connected && html`<button type="button" class="primary" onClick=${showPhotoSettings}><${Icon} name="settings" />${t('Open Immich settings')}</button>`}
        </section>`}
  </div>`;
}

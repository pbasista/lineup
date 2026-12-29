import { Component, html, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { photoImageUrl, photoRequest, usePhotoQuery } from './api.js';
import { ConfirmAction } from './confirm.js';
import { CacheIcon, Choice, Icon, IconButton, OptionButtons, time } from './ui.js';
import { PhotoControls } from './playback.js';
import { LivePhotoVideos, maxPhotoRefs, newShow, PhotoEditor, photoPlaybackProblem, photoRefKey, playPhotoShow } from './photo-editor.js';
import { PhotoOrder, photoOrders } from './photo-settings.js';
import { locale, message, n, t } from './i18n.js';

const empty = [];
const pageSize = 48;
const albumBatch = 24;
const emptyFeed = { pages: empty, count: 0, total: null, error: null };
const filters = [['all', t('All media')], ['image', t('Photos')], ['video', t('Videos')]];
const cacheText = { full: t('Fully cached on LineUp'), partial: t('Partially cached on LineUp'), none: t('Not cached on LineUp') };
const photoDate = new Intl.DateTimeFormat(locale, { dateStyle: 'medium' });
const number = new Intl.NumberFormat(locale).format;
const assetQuery = (album, offset, limit, type) => `assets?${new URLSearchParams({ album, offset, limit, ...(type !== 'all' && { type }) })}`;
const assetTitle = (asset) => asset.title || (asset.type === 'video' ? t('Untitled video') : t('Untitled photo'));
const assetAt = (pages, index) => pages[Math.floor(index / pageSize)]?.[index % pageSize];

const showAlbum = ({ refs }) => refs.length === 1 && !refs[0].id ? refs[0].album : null;

function shortenName(name, limit) {
  if (name.length <= limit) return name;
  const characters = Array.from(name);
  return characters.length > limit ? `${characters.slice(0, limit - 1).join('').trimEnd()}…` : name;
}

function selectionName(refs, albums) {
  const ids = new Set(refs.map(({ album }) => album));
  const names = Array.from(ids, (id) => albums.get(id)?.name?.replace(/\p{Cc}+/gu, ' ').trim() || t('Untitled album'));
  const combined = names.join(' + ');
  const shortened = shortenName(combined, 120);
  if (names.length === 1 || combined === shortened) return shortened;
  // Leave room for the second album even if the first has a very long name.
  names[0] = shortenName(names[0], 58);
  return shortenName(names.join(' + '), 120);
}

function useScrollMore(enabled, next, root, rootMargin = '280px') {
  const sentinel = useRef(null);
  useEffect(() => {
    const node = sentinel.current;
    if (!enabled || !node) return;
    const observer = new IntersectionObserver(([entry]) => {
      if (entry.isIntersecting) next();
    }, { root: root?.current ?? node.closest('.tab-panel'), rootMargin });
    observer.observe(node);
    return () => observer.disconnect();
  }, [enabled, next, root, rootMargin]);
  return sentinel;
}

function useAssetFeed(key, album, filter, enabled) {
  const [stored, setStored] = useState(emptyFeed);
  const [requested, setRequested] = useState(null);
  const feed = stored.key === key ? stored : emptyFeed;
  const { pages, count, total, error } = feed;
  const more = total == null || count < total;
  const loading = enabled && more && !error && (!pages.length || (requested?.key === key && requested.count === count));
  const next = useCallback(() => setRequested({ key, count }), [key, count]);

  useEffect(() => {
    if (!loading) return;
    const controller = new AbortController();
    const overlap = Number(count > 0);
    const path = assetQuery(album, count - overlap, pageSize + overlap, filter);
    photoRequest(path, undefined, controller.signal).then(({ items, total }) => {
      if (controller.signal.aborted) return;
      // An overlapping item detects an album that shifted while we were scrolling.
      if ((overlap && items[0]?.id !== assetAt(pages, count - 1).id) || items.length - overlap !== Math.min(pageSize, total - count)) {
        setStored({ ...feed, key, changed: true, error: t('The album changed while browsing.') });
        return;
      }
      const page = overlap ? items.slice(1) : items;
      const ids = feed.ids ?? new Set();
      if (page.some(({ id }) => ids.has(id))) {
        setStored({ ...feed, key, changed: true, error: t('The album changed while browsing.') });
        return;
      }
      for (const { id } of page) ids.add(id);
      setStored({ key, ids, pages: [...pages, page], count: count + page.length, total, error: null });
    }, (failure) => {
      if (!controller.signal.aborted) setStored({ ...feed, key, error: message(failure.message) });
    });
    return () => controller.abort();
  }, [loading, key, album, filter, feed, pages, count]);

  return { ...feed, loading, more, next, retry: () => setStored({ ...feed, error: null }) };
}

function PhotoImage({ album, id, type, preview, eager }) {
  const [unavailable, setUnavailable] = useState(false);
  const src = photoImageUrl(album, id, preview);
  return html`<span class="photo-image" data-unavailable=${unavailable || undefined}>
    <${Icon} name=${type === 'video' ? 'play' : 'photo'} />
    ${!unavailable && src && html`<img src=${src} alt="" decoding="async" loading=${eager ? 'eager' : 'lazy'} referrerpolicy="no-referrer" draggable=${false} onError=${() => setUnavailable(true)} />`}
    ${unavailable && html`<small>${t('Image unavailable')}</small>`}
  </span>`;
}

function OnTV({ presentation, connected, run, showTV, queueLength }) {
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
      <${PhotoControls} ...${{ presentation, connected, run, queueLength }} />
      <div class="actions">
        ${count > 1 && html`<form class="actions photo-jump" onSubmit=${jump}>
          <label class="sr-only" for="photo-jump-index">${t('Slide number')}</label><input id="photo-jump-index" type="number" required min="1" max=${count} step="1" value=${target ?? index + 1} disabled=${!connected} onInput=${(event) => setTarget(event.currentTarget.value)} />
          <button type="submit" disabled=${!connected || target == null}>${t('Jump')}</button>
        </form>`}
        <button type="button" onClick=${showTV}><${Icon} name="screen" />${t('TV preview')}</button>
      </div>
    </div>
    <${LivePhotoVideos} ...${{ presentation, connected, run }} />
  </section>`;
}

function AssetDetails({ asset, album, index, count, canMove, move, loading, pageError, retry, playlists, connected, play, playDisabled, playbackProblem, dismiss, notify, showPlaylists, offlineReady }) {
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
    if (actionsDisabled || (action === 'play' && playDisabled)) return;
    setBusy(action);
    setError('');
    try {
      if (action === 'play') {
        await play(asset);
      } else {
        await photoRequest('play', { album: album.id, id: asset.id, ...(action === 'enqueue' ? { enqueue: true } : { playlist }) });
        notify(action === 'enqueue' ? t('Immich video added to the active playlist.') : t('Immich video saved to the playlist.'));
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
        }}><${Icon} name="refresh" />${t('Retry loading album')}</button></div>
      </div>`}
      <div class="photo-status"><span class="tag" dir="auto">${album.name}</span>${asset.duration > 0 && html`<small>${time(asset.duration)}</small>`}
        ${Number.isFinite(taken) && html`<small>${photoDate.format(taken)}</small>`}
        <${PhotoCache} asset=${asset} offlineReady=${offlineReady} /></div>
      ${video && html`<div class="stack">
        <div class="actions">
          <button type="button" class="primary" disabled=${actionsDisabled || playDisabled} onClick=${() => useAsset('play')}><${Icon} name="play" />${busy === 'play' ? t('Starting…') : t('Play video on TV')}</button>
          <button type="button" disabled=${actionsDisabled || !playlists.length} onClick=${() => useAsset('enqueue')}><${Icon} name="listPlus" />${busy === 'enqueue' ? t('Adding…') : t('Add to active playlist')}</button>
        </div>
        ${playlists.length ? html`<form class="photo-save-video" onSubmit=${(event) => { event.preventDefault(); if (playlist) useAsset('save'); }}>
          <label class="field">${t('Save in a playlist')}<${Choice} value=${playlist} options=${[['', t('Choose playlist')], ...playlists.map(({ key, name }) => [key, name])]} update=${setPlaylist} disabled=${actionsDisabled} /></label>
          <button type="submit" disabled=${actionsDisabled || !playlists.some(({ key }) => key === playlist)}><${Icon} name="save" />${busy === 'save' ? t('Saving…') : t('Save video')}</button>
        </form>` : html`<div class="actions"><small class="muted">${t('Create a playlist before saving videos.')}</small><button type="button" disabled=${Boolean(busy)} onClick=${() => { dismiss(); showPlaylists(); }}>${t('Open Playlists')}</button></div>`}
      </div>`}
      ${!video && html`<div class="actions"><button type="button" class="primary" disabled=${actionsDisabled || playDisabled} onClick=${() => useAsset('play')}><${Icon} name="screen" />${busy ? t('Starting…') : t('Show photo on TV')}</button></div>`}
      ${playbackProblem && html`<small class="muted">${playbackProblem}</small>`}
      ${error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${error}</span></p>`}
  </section>`;
}

function AlbumPicker({ albums, browsed, positions, choose, toggle, active, disabled, selectionDisabled, imageVersion }) {
  const [filter, setFilter] = useState('');
  const [limit, setLimit] = useState(albumBatch);
  const list = useRef(null);
  const untitled = t('Untitled album');
  const query = filter.trim().toLocaleLowerCase(locale);
  const visible = useMemo(() => query ? albums.filter(({ name }) => (name || untitled).toLocaleLowerCase(locale).includes(query)) : albums,
    [albums, query, untitled]);
  const next = useCallback(() => setLimit(limit + albumBatch), [limit]);
  const more = limit < visible.length;
  const sentinel = useScrollMore(active && more, next, list, '88px');
  return html`<div class="stack photo-albums">
    <small class="muted">${t('Tap a cover to browse, + to add an album, or its number to remove it.')}</small>
    ${(albums.length > 8 || filter) && html`<label class="field photo-album-search">${t('Filter albums')}<input type="search" value=${filter} onInput=${(event) => {
      setFilter(event.currentTarget.value);
      setLimit(albumBatch);
      if (list.current) list.current.scrollTo(0, 0);
    }} /></label>`}
    ${visible.length ? html`<ul class="photo-album-grid" ref=${list} aria-label=${t('Albums')}>${visible.slice(0, limit).map(({ id, name, count, cover }) => {
      const album = name || untitled;
      const position = positions.get(id);
      const picked = position != null;
      const partial = position === null;
      const label = picked ? t('Remove {album} from selection (position {position})', { album, position: number(position) })
        : partial ? t('Replace selected items from {album} with the whole album', { album }) : t('Add {album} to selection', { album });
      return html`<li key=${id}>
        <button type="button" class="photo-album-card" aria-current=${id === browsed ? 'true' : undefined}
          aria-label=${t('Browse {album}', { album })} disabled=${disabled} onClick=${() => choose(id)}>
          <${PhotoImage} key=${`${cover}/${imageVersion}`} album=${id} id=${cover} />
          <span class="photo-album-title" dir="auto" title=${album}>${album}</span>
          ${partial ? html`<small>${t('Some items selected')}</small>` : typeof count === 'number' && html`<small>${n('{count} item', '{count} items', count)}</small>`}
        </button>
        <button type="button" class="photo-album-pick" data-selected=${picked} disabled=${selectionDisabled}
          aria-label=${label} title=${label} onClick=${() => toggle(id)}>${picked ? number(position) : html`<${Icon} name="plus" />`}</button>
      </li>`;
    })}
    ${more && html`<li ref=${sentinel} class="photo-scroll-end" aria-hidden="true"></li>`}</ul>`
      : html`<p class="muted" role="status">${t('No matching albums.')}</p>`}
  </div>`;
}

function AlbumPermissions({ albums, allowed, update, active, disabled }) {
  const [filter, setFilter] = useState('');
  const [limit, setLimit] = useState(albumBatch);
  const list = useRef(null);
  const query = filter.trim().toLocaleLowerCase(locale);
  const visible = useMemo(() => query ? albums.filter(({ name }) => name?.toLocaleLowerCase(locale).includes(query)) : albums, [albums, query]);
  const next = useCallback(() => setLimit(limit + albumBatch), [limit]);
  const more = limit < visible.length;
  const sentinel = useScrollMore(active && more, next, list, '88px');
  return html`<fieldset class="photo-album-permissions stack" disabled=${disabled}>
    <legend>${t('Albums visible in LineUp')} <span class="count">${number(allowed.size)}</span></legend>
    <p class="muted">${t('Only checked albums can be browsed or played. You can leave all albums unchecked.')}</p>
    ${albums.length > 8 && html`<label class="field">${t('Filter albums')}<input type="search" value=${filter} onInput=${(event) => {
      setFilter(event.currentTarget.value);
      setLimit(albumBatch);
      if (list.current) list.current.scrollTop = 0;
    }} /></label>`}
    ${visible.length ? html`<div class="photo-album-checklist" ref=${list}>${visible.slice(0, limit).map(({ id, name, count }) => html`
      <label class="switch" key=${id}>
        <input type="checkbox" checked=${allowed.has(id)} onChange=${(event) => {
          const next = new Set(allowed);
          if (event.currentTarget.checked) next.add(id); else next.delete(id);
          update(next);
        }} />
        <span dir="auto">${name || t('Untitled album')}</span>${Number.isFinite(count) && html`<span class="tag">${number(count)}</span>`}
      </label>`)}
      ${more && html`<div ref=${sentinel} class="photo-scroll-end" aria-hidden="true"></div>`}
    </div>` : html`<p class="muted">${query ? t('No matching albums.') : t('No albums were reported by this account.')}</p>`}
  </fieldset>`;
}

function AlbumSharing({ active, connected, connection, close, saved, notify }) {
  const config = usePhotoQuery('config', active && connected);
  const [chosen, setChosen] = useState(null);
  const [busy, setBusy] = useState(false);
  const [confirm, setConfirm] = useState(false);
  const [error, setError] = useState('');
  const heading = useRef(null);
  const allowed = useMemo(() => new Set(config.data?.allowed ?? empty), [config.data]);
  const next = chosen ?? allowed;
  const removing = [...allowed].some((id) => !next.has(id));
  const changed = removing || next.size !== allowed.size;
  const disabled = !connected || connection === 'offline' || busy;
  useLayoutEffect(() => heading.current.focus(), []);

  async function save() {
    if (disabled || !changed) return;
    setError('');
    setBusy(true);
    try {
      await photoRequest('config', { action: 'save', url: config.data.url, allowed: [...next] });
      saved();
      notify(t('Album access saved.'));
    } catch (failure) {
      setError(message(failure.message));
    } finally {
      setBusy(false);
    }
  }

  return html`<section class="stack" aria-labelledby="photo-sharing-title">
    <header class="photo-card-head"><h4 id="photo-sharing-title" ref=${heading} tabIndex="-1">${t('Share albums')}</h4>
      <button type="button" disabled=${busy} onClick=${close}><${Icon} name="back" />${t('Back to albums')}</button></header>
    ${config.loading && html`<p class="muted" role="status">${t('Loading albums…')}</p>`}
    ${config.error && html`<div class="actions">
      <p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(config.error)}</span></p>
      <button type="button" disabled=${!connected} onClick=${config.refresh}>${t('Retry')}</button>
    </div>`}
    ${config.data?.configured && html`<div class="stack">
      <${AlbumPermissions} albums=${config.data.albums ?? empty} allowed=${next} ...${{ active, disabled }}
        update=${(next) => { setConfirm(false); setChosen(next); }} />
      <div class="actions">${removing ? html`<${ConfirmAction} icon="save" text=${t('Save album access…')} label=${t('Save album access')}
        armed=${confirm} ...${{ busy, disabled }} action=${t('Save album access')} cancelLabel=${t('Cancel album access changes')}
        onToggle=${() => setConfirm(!confirm)} onConfirm=${save} />`
        : html`<button type="button" class="primary" disabled=${disabled || !changed} onClick=${save}><${Icon} name="save" />${busy ? t('Saving…') : t('Save album access')}</button>`}</div>
      ${confirm && html`<p class="photo-message warning"><${Icon} name="alert" /><span>${t('LineUp will remove offline media for deselected albums and stop sharing them with controllers.')}</span></p>`}
    </div>`}
    ${error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${error}</span></p>`}
  </section>`;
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

function PhotoCache({ asset, offlineReady }) {
  const coverage = offlineReady ? 'full' : asset.cache;
  return cacheText[coverage] && html`<${CacheIcon} ...${{ coverage }} label=${cacheText[coverage]} />`;
}

function PhotoTile({ asset, album, selected, anchor, selectDisabled, playDisabled, rangeMode, select, play, inspect, imageVersion, offlineReady }) {
  const { type, id, duration, revision } = asset;
  const title = assetTitle(asset);
  const video = type === 'video';
  const action = rangeMode ? t('Select {title}', { title }) : t('Show {title} on TV', { title });
  return html`<li class="photo-tile" data-selected=${selected}>
    <div class="photo-tile-media">
      <button type="button" class="photo-tile-play" aria-disabled=${playDisabled} aria-label=${action} title=${action} onClick=${play}>
        <${PhotoImage} key=${`${revision ?? ''}/${imageVersion}`} album=${album} id=${id} type=${type} />
        ${anchor && html`<span class="photo-tile-range">${t('Range start')}</span>`}
        ${video && html`<span class="photo-tile-video"><${Icon} name="play" />${duration > 0 ? time(duration) : t('Video')}</span>`}
      </button>
      <${IconButton} className="photo-tile-selected" icon=${selected ? 'check' : 'plus'} active=${selected}
        label=${selected ? t('Deselect {title}', { title }) : t('Select {title}', { title })} disabled=${selectDisabled} onClick=${select} />
    </div>
    <div class="photo-tile-caption">
      <div class="row-copy"><strong dir="auto" title=${title}>${title}</strong></div>
      <${PhotoCache} ...${{ asset, offlineReady }} />
      <${IconButton} icon="expand" label=${video ? t('Video actions for {title}', { title }) : t('Preview {title}', { title })} data-inspect=${id} onClick=${inspect} />
    </div>
  </li>`;
}

class AssetBatch extends Component {
  shouldComponentUpdate(next) {
    const { items, imageVersion, offlineReady, selectDisabled, playDisabled, rangeMode, anchorId, whole, selection } = this.props;
    return items !== next.items || imageVersion !== next.imageVersion || offlineReady !== next.offlineReady ||
      selectDisabled !== next.selectDisabled || playDisabled !== next.playDisabled || rangeMode !== next.rangeMode ||
      anchorId !== next.anchorId || whole !== next.whole || selection !== next.selection;
  }

  render({ items, start, album, imageVersion, offlineReady, selectDisabled, playDisabled, rangeMode, anchorId, whole, selection }) {
    return items.map((asset, offset) => {
      const index = start + offset;
      return html`<${PhotoTile} key=${asset.id} ...${{ asset, album, imageVersion, offlineReady, selectDisabled, playDisabled, rangeMode }}
        selected=${whole || selection.has(photoRefKey({ album, id: asset.id }))} anchor=${rangeMode && anchorId === asset.id}
        select=${(event) => this.props.select(event, asset, index)} play=${(event) => this.props.play(event, asset, index)}
        inspect=${() => this.props.inspect(asset, index)} />`;
    });
  }
}

function PhotoWorkspace({ snapshot, active, connected, notify, showPlaylists, showPhotoSettings }) {
  const { immich, presentation } = snapshot;
  const playlists = useMemo(() => snapshot.playlists?.filter(({ key }) => key) ?? empty, [snapshot.playlists]);
  const connection = immich.connection;
  const denied = connection === 'denied';
  const visible = active && connected && !denied;
  const albums = usePhotoQuery('albums', visible, immich.epoch);
  const shows = usePhotoQuery('shows', visible, immich.epoch);
  // Open the album on TV for a new controller, without moving a browser
  // that's already browsing or editing when another client starts a show.
  const [chosenAlbum, setChosenAlbum] = useState(presentation?.show_album ?? '');
  const [filter, setFilter] = useState('all');
  const [sharing, setSharing] = useState(false);
  const [draft, setDraft] = useState(null);
  const [dirty, setDirty] = useState(false);
  const [nameEdited, setNameEdited] = useState(false);
  const [followsAlbum, setFollowsAlbum] = useState(true);
  const [editorBusy, setEditorBusy] = useState(false);
  const [inspected, setInspected] = useState(null);
  const [rangeKey, setRangeKey] = useState(null);
  const [rangeAnchor, setRangeAnchor] = useState(null);
  const [pinBusy, setPinBusy] = useState(false);
  const [playBusy, setPlayBusy] = useState('');
  const [revision, setRevision] = useState(0);
  const [changedOrder, setChangedOrder] = useState(null);
  const metadata = useRef(new Map());
  const gallery = useRef(null);
  const grid = useRef(null);
  const restoreAsset = useRef(null);
  const restoreGallery = useRef(false);

  const albumList = denied ? empty : albums.data ?? empty;
  const albumMap = useMemo(() => new Map(albumList.map((album) => [album.id, album])), [albumList]);
  const album = albumMap.get(chosenAlbum) ?? albumList[0];
  const albumDraft = useMemo(() => newShow(album), [album]);
  const livePolicy = presentation?.active ? presentation.videos : null;
  const liveAlbum = presentation?.active ? presentation.show_album : null;
  const liveSaved = presentation?.active ? presentation.show_id : null;
  const liveGeneration = presentation?.active ? presentation.show_generation : null;
  const seenGeneration = useRef(liveGeneration);
  const show = useMemo(() => {
    if (draft) return draft;
    return livePolicy && !liveSaved && liveAlbum && liveAlbum === showAlbum(albumDraft) && livePolicy !== albumDraft.videos
      ? { ...albumDraft, videos: livePolicy } : albumDraft;
  }, [draft, albumDraft, liveAlbum, liveSaved, livePolicy]);
  const progress = album && immich.progress?.[album.id];
  const offlineReady = progress?.state === 'ready';
  const pinned = album && (immich.offline ?? empty).includes(album.id);
  const defaultOrder = immich.default_order ?? 'oldest';
  const savedOrder = immich.orders?.[album?.id] ?? 'default';
  const override = changedOrder?.album === album?.id && changedOrder?.before === savedOrder ? changedOrder.value : savedOrder;
  const order = override === 'default' ? defaultOrder : override;
  const orderOptions = useMemo(() => [['default', t('Use default ({order})', { order: photoOrders.find(([id]) => id === defaultOrder)?.[1] })], ...photoOrders], [defaultOrder]);
  const assetKey = `${immich.epoch}/${album?.id}/${filter}/${order}/${revision}`;
  const inspecting = active && inspected?.key === assetKey ? inspected : null;
  const managing = sharing && !denied;
  const feed = useAssetFeed(assetKey, album?.id, filter, visible && Boolean(album) && !managing);
  const total = feed.total ?? (filter === 'all' ? album?.count : null);
  const target = inspecting?.target;
  const targetAsset = target == null ? null : assetAt(feed.pages, target);
  const pageError = target == null ? null : feed.error ?? (!feed.more && !targetAsset ? t('The album changed while browsing.') : null);
  const sentinel = useScrollMore(visible && Boolean(album) && !managing && !inspecting && feed.more && !feed.loading && !feed.error, feed.next);
  const rangeMode = rangeKey === assetKey;
  const anchor = rangeAnchor?.key === assetKey ? rangeAnchor : null;
  const imageVersion = `${revision}/${connection}`;
  const { selection, positions } = useMemo(() => {
    const selection = new Set();
    const positions = new Map();
    for (let index = 0; index < show.refs.length; index++) {
      const ref = show.refs[index];
      if (!ref.id) {
        positions.set(ref.album, index + 1);
      } else {
        selection.add(photoRefKey(ref));
        if (!positions.has(ref.album)) positions.set(ref.album, null);
      }
    }
    return { selection, positions };
  }, [show.refs]);
  const albumPosition = positions.get(album?.id);
  const whole = albumPosition != null;
  const albumUsesDraft = whole && show.refs.length === 1;
  const separateSelection = show.refs.length > 0 && !albumUsesDraft;
  const draftProblem = photoPlaybackProblem(show, playlists);
  const playbackProblem = albumUsesDraft ? draftProblem : '';
  const selectionProblem = separateSelection ? draftProblem || (show.refs.some(({ album }) => !albumMap.has(album))
    ? t('Remove unavailable albums or share them from the Photos tab.') : '') : '';
  const draftBusy = editorBusy || Boolean(playBusy);
  const canPlay = connected && !draftBusy && !playbackProblem && !(filter === 'all' && feed.total === 0);
  const selectDisabled = draftBusy || whole;

  // Seed the first album once. Browsing thereafter never changes the draft.
  useLayoutEffect(() => {
    if (!draft && album) setDraft(show);
  }, [draft, album, show]);

  // Follow changes to the current live policy, not edits, saves or newly started shows.
  useLayoutEffect(() => {
    const sameShow = seenGeneration.current === liveGeneration;
    seenGeneration.current = liveGeneration;
    if (!sameShow || !draft || dirty || draftBusy || !livePolicy || draft.videos === livePolicy) return;
    if (liveSaved ? draft.id === liveSaved : followsAlbum && !draft.id && liveAlbum && showAlbum(draft) === liveAlbum) {
      setDraft({ ...draft, videos: livePolicy });
    }
  }, [liveGeneration, livePolicy, liveAlbum, liveSaved]);

  useEffect(() => {
    if (changedOrder && (immich.orders?.[changedOrder.album] ?? 'default') !== changedOrder.before) setChangedOrder(null);
  }, [immich.orders, changedOrder]);
  useLayoutEffect(() => {
    if (targetAsset) setInspected({ key: assetKey, index: target, asset: targetAsset });
  }, [assetKey, target, targetAsset]);
  useLayoutEffect(() => {
    if (active && !inspecting && (inspected || restoreAsset.current)) {
      const button = restoreAsset.current && grid.current?.querySelector(`[data-inspect="${CSS.escape(restoreAsset.current)}"]`);
      (button || gallery.current)?.focus();
      restoreAsset.current = null;
    }
    if (active && !managing && restoreGallery.current) {
      gallery.current?.focus();
      restoreGallery.current = false;
    }
  }, [active, inspected, inspecting, managing]);
  useEffect(() => {
    if (inspected && !inspecting) setInspected(null);
  }, [inspected, inspecting]);

  function retainLabels(refs) {
    const keep = new Set(refs.map(photoRefKey));
    for (const key of metadata.current.keys()) if (!keep.has(key)) metadata.current.delete(key);
  }
  function change(patch) {
    if (patch.name != null) setNameEdited(true);
    if (patch.refs) {
      retainLabels(patch.refs);
      if (!show.id && !nameEdited && patch.name == null && patch.refs.length) {
        patch = { ...patch, name: selectionName(patch.refs, albumMap) };
      }
    }
    setDraft((previous) => ({ ...(previous ?? show), ...patch }));
    setDirty(true);
  }
  function resetRange() {
    setRangeKey(null);
    setRangeAnchor(null);
  }
  function load(next, { imported = false, followAlbum = false } = {}) {
    retainLabels(next.refs);
    setDraft(next);
    resetRange();
    setDirty(imported);
    if (!followAlbum) setNameEdited(imported || Boolean(next.id));
    setFollowsAlbum(followAlbum);
  }
  function chooseAlbum(id) {
    if (album?.id === id) return;
    setChosenAlbum(id);
    resetRange();
  }
  function closeSharing() {
    restoreGallery.current = true;
    setSharing(false);
  }
  function dismissAsset() {
    restoreAsset.current = inspecting.asset.id;
    setInspected(null);
  }
  function canMoveAsset(step) {
    const next = inspecting.index + step;
    return target == null && next >= 0 && next < (feed.total ?? 0) && (connected || next < feed.count);
  }
  function moveAsset(step) {
    const index = inspecting.index + step;
    const asset = assetAt(feed.pages, index);
    if (asset) setInspected({ key: assetKey, index, asset });
    else {
      setInspected({ ...inspecting, target: index });
      feed.next();
    }
  }
  function reloadAssets() {
    setRevision((value) => value + 1);
    resetRange();
  }
  function refresh() {
    albums.refresh();
    shows.refresh();
    reloadAssets();
  }
  function retryAssets() {
    if (feed.changed || (target != null && target >= feed.total)) {
      if (inspecting) dismissAsset();
      reloadAssets();
    } else {
      feed.retry();
    }
  }
  function canUseSavedShow() {
    return Boolean(show.id && !dirty && (shows.loading || shows.error || !Array.isArray(shows.data) || shows.data.some(({ id }) => id === show.id)));
  }
  async function startAlbum(action, asset) {
    const selection = albumUsesDraft ? show : albumDraft;
    const forceVideo = asset?.type === 'video' && (selection.videos === 'skip' || selection.videos === 'poster');
    setPlayBusy(action);
    try {
      await playPhotoShow(forceVideo ? { ...selection, videos: 'play' } : selection,
        { ...(asset && { start_id: asset.id }), ...(action === 'restart' && { restart: true }) }, albumUsesDraft && !forceVideo && canUseSavedShow());
      if (albumUsesDraft && !dirty && !show.id) setFollowsAlbum(true);
      notify(asset ? asset.type === 'video' ? t('Immich video sent to the TV.') : t('Immich photo sent to the TV.') : t('Album slideshow sent to the TV.'));
    } finally {
      setPlayBusy('');
    }
  }
  async function playAlbum(action, asset) {
    if (!canPlay) return;
    try {
      await startAlbum(action, asset);
    } catch (error) {
      notify(message(error.message), { error: true });
    }
  }
  async function playSelection() {
    if (!connected || draftBusy || !separateSelection || selectionProblem) return;
    setPlayBusy('selection');
    try {
      await playPhotoShow(show, {}, canUseSavedShow());
      if (!dirty && !show.id) setFollowsAlbum(true);
      notify(t('Slideshow sent to the TV.'));
    } catch (error) {
      notify(message(error.message), { error: true });
    } finally {
      setPlayBusy('');
    }
  }
  async function togglePin(enabled) {
    if (pinBusy || !connected) return;
    setPinBusy(true);
    try {
      await photoRequest('offline', { album: album.id, enabled });
      notify(enabled ? t('Offline album download requested.') : t('Offline album copy unpinned.'));
    } catch (error) {
      notify(message(error.message), { error: true });
    } finally {
      setPinBusy(false);
    }
  }
  function toggleAlbum(id) {
    if (draftBusy) return;
    const first = show.refs.findIndex((ref) => ref.album === id);
    if (first < 0 && show.refs.length === maxPhotoRefs) {
      notify(n('Limit: {count} selection per presentation.', 'Limit: {count} selections per presentation.', maxPhotoRefs), { error: true });
      return;
    }
    const refs = first < 0 ? [...show.refs, { album: id }] : show.refs.filter((ref) => ref.album !== id);
    if (positions.get(id) === null) refs.splice(first, 0, { album: id });
    if (id === album.id) resetRange();
    change({ refs });
  }
  function addRange(low, high) {
    const added = [];
    for (let index = low; index <= high; index++) {
      const asset = assetAt(feed.pages, index);
      const key = photoRefKey({ album: album.id, id: asset.id });
      if (selection.has(key)) continue;
      if (show.refs.length + added.length === maxPhotoRefs) {
        notify(n('Limit: {count} selection per presentation.', 'Limit: {count} selections per presentation.', maxPhotoRefs), { error: true });
        return false;
      }
      added.push([key, asset]);
    }
    if (added.length) {
      const refs = show.refs.slice();
      for (const [key, asset] of added) {
        refs.push({ album: album.id, id: asset.id });
        metadata.current.set(key, asset);
      }
      change({ refs });
    }
    return true;
  }
  function select(event, asset, index) {
    if (selectDisabled) return;
    if (anchor && (rangeMode || event.shiftKey)) {
      const low = Math.min(anchor.index, index);
      const high = Math.max(anchor.index, index);
      if (high - low + 1 > maxPhotoRefs) {
        notify(n('Select at most {count} item in a range.', 'Select at most {count} items in a range.', maxPhotoRefs), { error: true });
        return;
      }
      if (!addRange(low, high)) return;
      setRangeKey(null);
    } else if (!rangeMode) {
      const key = photoRefKey({ album: album.id, id: asset.id });
      if (selection.has(key)) change({ refs: show.refs.filter((ref) => photoRefKey(ref) !== key) });
      else if (!addRange(index, index)) return;
    }
    setRangeAnchor({ key: assetKey, id: asset.id, index });
  }

  function reviewSelection() {
    const editor = document.getElementById('photo-editor');
    editor.focus({ preventScroll: true });
    editor.scrollIntoView({ block: 'start' });
  }

  const albumActions = html`
    <button type="button" class=${separateSelection ? undefined : 'primary'} disabled=${!canPlay} onClick=${() => playAlbum('resume')}><${Icon} name="play" />${playBusy === 'resume' ? t('Starting…')
      : albumUsesDraft ? t('Play or resume album') : t('Play just this album')}</button>
    <button type="button" disabled=${!canPlay} onClick=${() => playAlbum('restart')}><${Icon} name="restart" />${playBusy === 'restart' ? t('Starting…') : t('Restart album')}</button>`;

  return html`<div class="photo-workspace">
    <section class="card photo-card stack" aria-labelledby="photo-gallery-title">
      <header class="photo-card-head" ref=${gallery} tabIndex="-1"><div><p class="eyebrow">${t('Shared from Immich')}</p><h3 id="photo-gallery-title">${t('Albums')}</h3></div>
        <div class="actions">
          ${!denied && !managing && !inspecting && html`<button type="button" disabled=${!connected || pinBusy} onClick=${() => setSharing(true)}><${Icon} name="library" />${t('Share albums')}</button>`}
          <${IconButton} icon="refresh" label=${t('Refresh photos and cache status')} disabled=${!connected || managing || Boolean(inspecting)} onClick=${refresh} />
          <${IconButton} icon="settings" label=${t('Open Immich settings')} onClick=${showPhotoSettings} />
        </div>
      </header>
      ${!connected && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${t('Waiting for this browser to reconnect to LineUp.')}</span></p>`}
      ${connected && connection === 'offline' && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${t('Immich is offline. Previously loaded albums and media cached on LineUp may still be available.')}</span></p>`}
      ${connected && denied && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${t('Immich denied access. Test or replace the API key in Settings.')}</span></p>`}
      ${managing && html`<${AlbumSharing} key=${immich.epoch} ...${{ active, connected, connection, notify }} close=${closeSharing} saved=${() => {
        albums.refresh();
        shows.refresh();
        closeSharing();
      }} />`}
      ${inspecting && html`<${AssetDetails} asset=${inspecting.asset} ...${{ album, playlists, connected, notify, showPlaylists, pageError, offlineReady }}
        index=${inspecting.index} count=${feed.total ?? 0} canMove=${canMoveAsset} move=${moveAsset} loading=${target != null && !pageError}
        play=${(asset) => startAlbum('item', asset)} playDisabled=${!canPlay} playbackProblem=${playbackProblem} retry=${retryAssets} dismiss=${dismissAsset} />`}
      <div class="stack" hidden=${managing || Boolean(inspecting)}>
        ${albums.error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(albums.error)}</span></p>`}
        ${!denied && !album && (albums.loading ? html`<p class="muted" role="status">${t('Loading albums…')}</p>` : albums.data && html`<div class="empty-state"><${Icon} name="photo" /><p>${t('No albums are shared with LineUp.')}</p></div>`)}
        ${album && html`<div class="stack">
          ${albumList.length > 1 && html`<${AlbumPicker} albums=${albumList} browsed=${album.id} positions=${positions} choose=${chooseAlbum} toggle=${toggleAlbum}
            active=${active && !managing && !inspecting} disabled=${pinBusy || !connected} selectionDisabled=${draftBusy} imageVersion=${imageVersion} />`}
          <div class="stack photo-album-play">
            <div class="actions">
              ${separateSelection ? html`<button type="button" class="primary" disabled=${!connected || draftBusy || Boolean(selectionProblem)}
                onClick=${playSelection}><${Icon} name="play" />${playBusy === 'selection' ? t('Starting…') : t('Play selection')}</button>` : albumActions}
              <button type="button" class="photo-review" onClick=${reviewSelection}><${Icon} name="arrow" />${t('Review selection')} <span class="count">${number(show.refs.length)}</span></button>
            </div>
            ${selectionProblem && html`<small class="muted">${selectionProblem}</small>`}
            ${albumUsesDraft && html`<small class="muted">${playbackProblem || t('Play and restart use this album’s draft settings.')}</small>`}
          </div>
          <div class="photo-album-tools">
            ${separateSelection && html`<div class="stack photo-album-play">
              <h4 dir="auto">${album.name || t('Untitled album')}</h4>
              <div class="actions">${albumActions}</div>
              <small class="muted">${t('Album and item playback leave your selection unchanged.')}</small>
            </div>`}
            <${OfflineAlbum} ...${{ pinned, progress }} disabled=${!connected} busy=${pinBusy} toggle=${togglePin} />
          </div>
          <div class="photo-selection stack">
            ${(albumList.length === 1 || !whole) && html`<div class="actions" role="group" aria-label=${t('Album selection')}>
              ${albumList.length === 1 && html`<button type="button" disabled=${draftBusy} onClick=${() => toggleAlbum(album.id)}><${Icon} name="library" />${whole ? t('Remove whole album')
                : albumPosition === null ? t('Replace with whole album') : t('Add whole album')}</button>`}
              ${!whole && html`<button type="button" disabled=${draftBusy || !feed.count} onClick=${() => addRange(0, feed.count - 1)}><${Icon} name="selectAll" />${t('Select loaded items')}</button>
              <button type="button" disabled=${draftBusy || !feed.count} aria-pressed=${rangeMode} onClick=${() => {
                setRangeKey(rangeMode ? null : assetKey);
                setRangeAnchor(null);
              }}><${Icon} name="grip" />${t('Select range')}</button>`}
            </div>`}
            <small class="muted" role="status">${rangeMode ? anchor ? t('Scroll to the last item in the range and select it.') : t('Choose the first item in the range.')
              : whole ? t('The whole album is in your presentation. Remove it to select individual items.')
              : t('Tap an item to show it on TV. Use + to add it to your presentation, or Shift-click or choose Select range to add a series.')}</small>
          </div>
          <div class="photo-gallery-meta">
            <h4 dir="auto">${album.name || t('Untitled album')} ${total != null && html`<span class="count">${number(total)}</span>`}</h4>
            <div class="actions">
              <${OptionButtons} label=${t('Filter album media')} value=${filter} options=${filters} disabled=${!connected} update=${(next) => {
                setFilter(next);
                resetRange();
              }} />
              <${PhotoOrder} key=${album.id} label=${t('Album order')} album=${album.id} value=${override} options=${orderOptions}
                disabled=${!connected} notify=${notify} update=${(data) => {
                  setChangedOrder({ album: album.id, before: savedOrder, value: data.orders?.[album.id] ?? 'default' });
                  resetRange();
                }} />
            </div>
          </div>
          ${feed.count > 0 && html`<ul key=${assetKey} class="photo-grid" aria-label=${t('Album photos and videos')} ref=${grid}>
            ${feed.pages.map((items, chunk) => html`<${AssetBatch} key=${chunk} start=${chunk * pageSize} album=${album.id}
              ...${{ items, offlineReady, selectDisabled, rangeMode, whole, selection, select }} imageVersion=${`${imageVersion}/${offlineReady}`} anchorId=${anchor?.id}
              playDisabled=${rangeMode ? selectDisabled : !canPlay} play=${(event, asset, index) => {
                if (rangeMode || event.shiftKey) select(event, asset, index);
                else playAlbum('item', asset);
              }} inspect=${(asset, index) => setInspected({ key: assetKey, asset, index })} />`)}
          </ul>`}
          ${feed.loading && html`<p class="muted" role="status">${feed.count ? t('Loading more media…') : t('Loading album…')}</p>`}
          ${feed.total === 0 && html`<p class="muted">${filter === 'all' ? t('No photos or videos in this album.') : t('No media matches this filter.')}</p>`}
          ${feed.error && html`<div class="actions">
            <p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${feed.error}</span></p>
            <button type="button" disabled=${!connected} onClick=${retryAssets}>${t('Retry loading album')}</button>
          </div>`}
          ${feed.more && html`<div ref=${sentinel} class="photo-scroll-end" aria-hidden="true"></div>`}
        </div>`}
      </div>
    </section>
    ${!denied && html`<${PhotoEditor} ...${{ show, dirty, load, change, albumDraft, playlists, connected, shows, notify }}
      albums=${albumMap} metadata=${metadata.current} blocked=${Boolean(playBusy)} onBusy=${setEditorBusy} />`}
  </div>`;
}

export default function Photos({ snapshot, active, connected, run, notify, showPhotoSettings, showTV, showPlaylists }) {
  const { immich, presentation } = snapshot;
  return html`<div class="view-stack">
    ${!immich?.configured && html`<header class="view-heading"><div><h2>${t('Photos')}</h2><p>${t('Show photos and videos from an Immich server on the TV, with or without music.')}</p></div><span class="view-icon"><${Icon} name="photo" /></span></header>`}
    ${presentation && html`<${OnTV} ...${{ presentation, connected, run, showTV }} queueLength=${snapshot.queue?.length} />`}
    ${immich?.configured ? html`<${PhotoWorkspace} key=${immich.scope} ...${{ snapshot, active, connected, notify, showPhotoSettings, showPlaylists }} />`
      : html`<section class="card photo-card empty-state"><${Icon} name="photo" />
          <h3>${connected ? t('Connect Immich') : t('Waiting for LineUp')}</h3>
          <p>${connected ? t('You’ll need the server address and an API key to choose which albums to share.') : t('Photos will appear when the controller reconnects.')}</p>
          ${connected && html`<button type="button" class="primary" onClick=${showPhotoSettings}><${Icon} name="settings" />${t('Open Immich settings')}</button>`}
        </section>`}
  </div>`;
}

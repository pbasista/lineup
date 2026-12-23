import { html, useEffect, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { command, preloadMedia } from './api.js';
import { CameraPicker } from './cameras.js';
import { message, n, t } from './i18n.js';
import { clipCount } from './lists.js';
import { queueName } from './queue.js';
import { Artwork, Icon, IconButton, LiveBadge, time } from './ui.js';

const youtubeHost = /(?:^|\.)(?:youtube\.com|youtu\.be|youtube-nocookie\.com)\.?$/i;
const explicitScheme = /^(?:https?|rtsp|htsp):\/\//i;
const closing = { '(': ')', '[': ']', '{': '}' };
// Split at the destination so its name retains its own bidi isolation.
const [headingBefore, headingAfter] = t('Add to {destination}', { destination: '\u0000' }).split('\u0000');

// Identify links and playlist scope. The source adapter validates them.
function pastedLinks(text) {
  const links = [];
  const candidates = text.matchAll(/(^|[\s([{<"'])((?:(?:https?|rtsp|htsp):\/\/|(?:[\w-]+\.)*(?:youtube\.com|youtu\.be|youtube-nocookie\.com))[^\s<>"']*)/gi);
  for (const [, boundary, candidate] of candidates) {
    const closer = closing[boundary];
    const link = closer && candidate.endsWith(closer) ? candidate.slice(0, -1) : candidate;
    const explicit = explicitScheme.test(link);
    const source = explicit ? link : `https://${link}`;
    let url;
    try { url = new URL(source); } catch { continue; }
    if (!url.hostname) continue;
    const web = url.protocol === 'http:' || url.protocol === 'https:';
    if (youtubeHost.test(url.hostname)) {
      if (!web) continue;
      url = new URL(source.replace(/[),.;!?\]}]+$/, ''));
      const list = Boolean(url.searchParams.get('list'));
      const path = url.pathname.replace(/\/$/, '');
      const video = url.hostname === 'youtu.be' ? path.length > 1
        : path === '/watch' ? Boolean(url.searchParams.get('v')) : /^\/(?:shorts|live|embed)\/.+/.test(path);
      if (list || video) links.push({ url: url.href, label: `${url.hostname}${url.pathname}`, list, video });
    } else if (explicit) {
      // Keep the endpoint unchanged for the controller, but never render it as a preview label.
      links.push({ url: link, live: { host: url.host, protocol: url.protocol.slice(0, -1).toUpperCase() } });
    }
  }
  return links;
}

const pendingPreviews = new WeakMap();
let previewObserver;

function singleClip(links) {
  return links.length === 1 && links[0].video && !links[0].list;
}

function observePreview(row, load) {
  previewObserver ??= new IntersectionObserver((entries, observer) => {
    for (const { target, isIntersecting } of entries) {
      if (!isIntersecting) continue;
      observer.unobserve(target);
      const load = pendingPreviews.get(target);
      pendingPreviews.delete(target);
      load?.();
    }
  });
  pendingPreviews.set(row, load);
  previewObserver.observe(row);
  return () => {
    previewObserver.unobserve(row);
    pendingPreviews.delete(row);
  };
}

function PreviewAction({ icon, label, title, primary, busy, onClick }) {
  return html`<button type="button" class=${`preview-action${primary ? ' primary' : ''}`} title=${title}
    aria-disabled=${busy || undefined} onClick=${onClick}><${Icon} name=${icon} /><span>${label}</span></button>`;
}

function MediaActions({ scope, indices, destinationName: destination, hasAnchor, busy, add }) {
  return html`<div class="preview-actions" role="group" aria-label=${t('{scope} actions for {destination}', { scope, destination })}>
    <${PreviewAction} icon="play" label=${t('Play now')} title=${t('Play now in {destination}', { destination })} primary=${true} busy=${busy}
      onClick=${() => add(indices, 'next', { play: true })} />
    ${hasAnchor && html`<${PreviewAction} icon="insertNext" label=${t('Add next')} title=${t('Add after the current or last clip in {destination} without starting playback', { destination })}
      busy=${busy} onClick=${() => add(indices, 'next')} />`}
    <${PreviewAction} icon="listPlus" label=${t('Add to end')} title=${t('Add to the end of {destination} without starting playback', { destination })}
      busy=${busy} onClick=${() => add(indices, 'end')} />
  </div>`;
}

function LivePreview({ live, index, draft, busy, change, ...actions }) {
  return html`<div class="preview-entry preview-row">
    <${LiveBadge} />
    <div class="row-copy"><strong dir="auto" title=${live.host}>${live.host}</strong><small>${t('{protocol} stream', { protocol: live.protocol })}</small></div>
    <input class="live-name" type="text" aria-label=${t('Name for stream from {host}', { host: live.host })} placeholder=${t('Name (optional)')}
      dir="auto" maxlength="120" value=${draft ?? ''} readOnly=${busy} onInput=${(event) => change(index, event.currentTarget.value)} />
    <${MediaActions} scope=${t('Stream from {host}', { host: live.host })} indices=${[index]} busy=${busy} ...${actions} />
  </div>`;
}

function LinkPreview({ url, label, entry, previewTitles, busy, create, add, destinationName, hasAnchor, immediate }) {
  const { key, index, list } = entry;
  const row = useRef(null);
  const [preview, setPreview] = useState(null);

  useEffect(() => {
    let request, timer, unobserve;

    async function load() {
      request = new AbortController();
      try {
        const result = await command({ op: 'preview', url, playlist: list }, request.signal);
        if (!request.signal.aborted) {
          if (list && result.title) previewTitles.set(key, result.title);
          setPreview(result);
        }
      } catch {
        // Actions remain available when optional metadata cannot be loaded.
      }
    }

    if (immediate) load();
    else unobserve = observePreview(row.current, () => { timer = setTimeout(load, 250); });
    return () => {
      unobserve?.();
      clearTimeout(timer);
      request?.abort();
      if (list) previewTitles.delete(key);
    };
  }, [url, key, list, previewTitles, immediate]);

  const item = preview?.item;
  const kind = list ? t('YouTube playlist') : t('YouTube clip');
  const title = (list ? preview?.title : item?.title) || kind;
  const metadata = list
    ? [Number.isInteger(preview?.count) && clipCount(preview.count), preview?.author]
    : [item?.channel, item?.duration > 0 && time(item.duration)];
  const detail = [title !== kind && kind, ...metadata].filter(Boolean).join(' · ') || label;

  return html`<div class="preview-entry preview-row" ref=${row}>
    ${item?.thumbnail ? html`<${Artwork} item=${item} />` : html`<span class="preview-icon"><${Icon} name=${list ? 'library' : 'play'} /></span>`}
    <div class="row-copy"><strong dir="auto" title=${title}>${title}</strong><small title=${detail}>${detail}</small></div>
    ${list ? html`<div class="preview-actions" role="group" aria-label=${t('Playlist actions for {title}', { title })}>
      <${PreviewAction} icon="addFolder" label=${t('New playlist')} title=${t('Create a new playlist with all these clips')}
        primary=${true} busy=${busy} onClick=${() => create(entry)} />
      <${PreviewAction} icon="listPlus" label=${t('Add all here')} title=${t('Add all playlist clips to the end of {destination}', { destination: destinationName })}
        busy=${busy} onClick=${() => add([index], 'end', { playlist: true })} />
    </div>` : html`<${MediaActions} scope=${title} indices=${[index]} ...${{ destinationName, hasAnchor, busy, add }} />`}
  </div>`;
}

export function PasteBox({ playlists, run, notify, active, showPlayback, inLibrary, targetKey, browseTarget, hasAnchor, disabledGlobalPaste, onPlaylistCreated, onAdded }) {
  const [text, setText] = useState('');
  const [pasted, setPasted] = useState(false);
  const [edits, setEdits] = useState({});
  const [busy, setBusy] = useState(false);
  const [openCameraContext, setOpenCameraContext] = useState(null);
  const composer = useRef(null);
  const input = useRef(null);
  const cameraToggle = useRef(null);
  const focusOnReveal = useRef(false);
  const removedFocus = useRef(null);
  const titles = useRef(null);
  const previewTitles = titles.current ??= new Map();
  const { links, previews, singles, firstPlaylist, streams } = useMemo(() => {
    const links = pastedLinks(text);
    const singles = [];
    const previews = [];
    const copies = new Map();
    let firstPlaylist, streams = 0;
    links.forEach(({ url, list, video, live }, index) => {
      const copy = copies.get(url) ?? 0;
      copies.set(url, copy + 1);
      const key = `${copy}:${url}`;
      if (video || live) previews.push({ key, index, list: false });
      if (list) {
        const entry = { key: `playlist:${key}`, index, list: true };
        previews.push(entry);
        firstPlaylist ??= entry;
      } else singles.push(index);
      if (live) streams++;
    });
    return { links, previews, singles, firstPlaylist, streams };
  }, [text]);
  const target = targetKey || browseTarget || 'standalone';
  const destinationName = playlists.find(({ key }) => key === target)?.name ?? queueName;
  const cameraOpen = active && openCameraContext === target;
  const variant = inLibrary ? 'playlist' : 'playback';
  const cameraId = `${variant}-camera-picker`;
  const helpId = `${variant}-paste-help`;
  const listen = !cameraOpen && (inLibrary ? active : !disabledGlobalPaste);
  const bulkLabel = singles.length > 1 && (streams === singles.length
    ? n('{count} stream together', '{count} streams together', singles.length)
    : streams ? n('{count} clip and stream together', '{count} clips and streams together', singles.length)
    : n('{count} clip together', '{count} clips together', singles.length));
  const actions = { destinationName, hasAnchor, busy, add };

  useLayoutEffect(() => setOpenCameraContext(null), [active, target]);
  useLayoutEffect(() => {
    const control = removedFocus.current;
    removedFocus.current = null;
    if (active && control && !control.isConnected && document.activeElement === document.body) composer.current.focus({ preventScroll: true });
  }, [text, active]);

  function closeCameras() {
    setOpenCameraContext(null);
    cameraToggle.current.focus();
  }

  function update(value, pasted = false, accepted) {
    setText(value);
    setPasted(pasted);
    setEdits({});
    if (pasted) {
      const links = accepted ?? pastedLinks(value);
      if (singleClip(links)) preloadMedia({ playlist: target === 'standalone' ? '' : target, url: links[0].url });
    }
  }

  function change(index, name) {
    setEdits((current) => ({ ...current, [index]: name }));
  }

  function remove(isAdded) {
    const focused = document.activeElement;
    if (composer.current?.contains(focused) && focused.closest('.preview-actions')) removedFocus.current = focused;
    const remaining = [];
    const retained = {};
    links.forEach(({ url }, index) => {
      if (isAdded(index)) return;
      if (edits[index] !== undefined) retained[remaining.length] = edits[index];
      remaining.push(url);
    });
    setText(remaining.join('\n'));
    setPasted(false);
    setEdits(retained);
  }

  useEffect(() => {
    if (!listen) return;
    function paste(event) {
      if (busy || event.target.closest?.('input, textarea, select, [role="textbox"]') || event.target.isContentEditable) return;
      const value = event.clipboardData?.getData('text/plain');
      if (!value) return;
      const accepted = pastedLinks(value);
      if (!accepted.length) return;
      event.preventDefault();
      update(accepted.map(({ url }) => url).join('\n'), true, accepted);
      if (active) input.current.focus();
      else {
        focusOnReveal.current = true;
        showPlayback();
      }
    }
    document.addEventListener('paste', paste);
    return () => document.removeEventListener('paste', paste);
  }, [active, busy, showPlayback, listen, target]);

  useLayoutEffect(() => {
    if (active && focusOnReveal.current) {
      focusOnReveal.current = false;
      input.current.focus();
    }
  }, [active]);

  async function create({ key, index }) {
    if (busy) return;
    setBusy(true);
    const previewTitle = previewTitles.get(key);
    const result = await run('playlist_import', {
      url: links[index].url, ...(previewTitle && { preview_title: previewTitle }),
    }, {
      success: t('Playlist created. Importing clips…'),
    });
    setBusy(false);
    if (!result) return;
    remove((position) => position === index);
    if (links.length === 1) onPlaylistCreated?.(result.playlist_key);
  }

  async function add(indices, position, { play = false, playlist = false } = {}) {
    if (!indices.length || busy) return;
    setBusy(true);
    // The first Play now becomes the anchor; insert the rest in reverse after it.
    // Play next without a saved/current clip appends, so keep the input order.
    const order = indices.length < 2 ? indices : play ? [indices[0], ...indices.slice(1).reverse()]
      : position === 'next' && hasAnchor ? indices.slice().reverse() : indices;
    const added = new Set();
    let failure, firstKey;
    let firstIndex = Infinity;
    for (const index of order) {
      const { url, live } = links[index];
      const name = live && edits[index]?.trim();
      try {
        const result = await run('add', {
          url, playlist, target, position, play: play && index === indices[0], ...(name && { name }),
        }, { quiet: true });
        added.add(index);
        if (!result.list && index < firstIndex) {
          firstIndex = index;
          firstKey = result.key;
        }
      } catch (error) {
        failure = message(error.message);
        break;
      }
    }
    if (added.size) remove((index) => added.has(index));
    const summary = playlist ? t('Importing playlist into {destination}…', { destination: destinationName })
      : n('Added {count} clip to {destination}.', 'Added {count} clips to {destination}.', added.size, { destination: destinationName });
    if (failure) notify(added.size ? `${summary} ${failure}` : failure, { error: true });
    else notify(summary);
    setBusy(false);
    if (firstKey) onAdded?.(target, firstKey);
  }

  function submit() {
    if (firstPlaylist) create(firstPlaylist);
    else add(singles, 'end');
  }

  const immediate = pasted && singleClip(links);
  const heading = (!inLibrary || !targetKey) && (target === 'standalone'
    ? t('Add to queue')
    : html`${headingBefore}<bdi>${destinationName}</bdi>${headingAfter}`);

  return html`<div class=${inLibrary ? 'paste playlist-paste' : 'card paste playback-paste'}>
    ${!inLibrary && html`<div class="paste-head"><h2 title=${destinationName}>${heading}</h2>${!disabledGlobalPaste && html`<span class="keyboard-hint">${t('Paste anywhere')}</span>`}</div>`}
    <form class="paste-form" ref=${composer} tabIndex="-1" aria-label=${t('Add links to {destination}', { destination: destinationName })} onSubmit=${(event) => event.preventDefault()}>
      ${inLibrary && !targetKey && html`<p class="paste-help">${heading}</p>`}
      <div class="paste-compose">
        <div class="paste-field"><${Icon} name="link" /><textarea ref=${input} value=${text} aria-label=${t('Links for {destination}', { destination: destinationName })}
          aria-describedby=${!text || links.length ? helpId : undefined} aria-keyshortcuts=${links.length ? 'Enter Shift+Enter Escape' : undefined}
          rows=${!inLibrary && text.includes('\n') ? 3 : 1} placeholder=${t('Paste a link')} readOnly=${busy}
          inputmode="url" enterkeyhint="send" autocapitalize="off" autocorrect="off" spellcheck=${false}
          onInput=${(event) => update(event.currentTarget.value, event.inputType === 'insertFromPaste')} onKeyDown=${(event) => {
            if (event.isComposing || busy) return;
            if (event.key === 'Enter' && !event.shiftKey && links.length) { event.preventDefault(); submit(); }
            if (event.key === 'Escape' && text) { event.stopPropagation(); update(''); }
          }}></textarea>
          ${text && html`<${IconButton} icon="close" label=${t('Clear links')} disabled=${busy} onClick=${() => { update(''); input.current.focus(); }} />`}
        </div>
        <button type="button" class="icon-button camera-toggle" ref=${cameraToggle} title=${t('Discover cameras')} aria-label=${t('Discover cameras')}
          aria-expanded=${cameraOpen} aria-controls=${cameraOpen ? cameraId : undefined}
          onClick=${() => cameraOpen ? closeCameras() : setOpenCameraContext(target)}><${Icon} name="live" /></button>
      </div>
      ${!text ? html`<p class="paste-help" id=${helpId}>${t('YouTube clips, playlists and stream links')}</p>` : links.length > 0 && html`
        <span class="sr-only" id=${helpId}>${firstPlaylist
          ? t('Enter creates a new playlist. Shift+Enter adds a line. Escape clears links.')
          : t('Enter adds to the end. Shift+Enter adds a line. Escape clears links.')}</span>`}
      ${bulkLabel && html`<div class="paste-bulk"><small>${bulkLabel}</small><${MediaActions} scope=${bulkLabel} indices=${singles} ...${actions} /></div>`}
      ${text.trim() && (links.length ? html`
        <div class="paste-preview" role="region" aria-label=${t('Link previews')} tabIndex="0">
          ${previews.map((entry) => {
            const { key, index } = entry;
            const { url, label, live } = links[index];
            return live
              ? html`<${LivePreview} key=${key} ...${{ live, index, change }} ...${actions} draft=${edits[index]} />`
              : html`<${LinkPreview} key=${key} ...${{ url, label, entry, previewTitles, create, immediate }} ...${actions} />`;
          })}
        </div>
      ` : html`<p class="field-error" role="status">${t('No YouTube or stream link found.')}</p>`)}
    </form>
    ${cameraOpen && html`<${CameraPicker} id=${cameraId} ...${{ target, destinationName, run, notify, onAdded }} close=${closeCameras} />`}
  </div>`;
}

import { html, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { isPhotoId, photoRequest } from './api.js';
import { ConfirmAction } from './confirm.js';
import { Artwork, Choice, Icon, IconButton, OptionButtons } from './ui.js';
import { locale, message, n, t } from './i18n.js';

export const maxPhotoRefs = 1000;
export const photoRefKey = ({ album, id }) => id ? `${album}/${id}` : album;
export function newShow(album) {
  const name = album ? (album.name ?? '').replace(/\p{Cc}+/gu, ' ').trim() || t('Album slideshow') : '';
  return { name: Array.from(name).slice(0, 120).join(''), refs: album ? [{ album: album.id }] : [],
    interval: 12, shuffle: false, repeat: true, layout: 'pan', videos: album ? 'play' : 'skip', music: '', transition: 'cut' };
}

const layouts = [
  ['pan', t('Full screen & pan'), t('Fill the screen and slowly pan across the photo.')],
  ['auto', t('Auto'), t('Choose the slide layout automatically.')],
  ['fit', t('Full photo'), t('Show one photo at a time without cropping.')],
  ['pair', t('Side by side'), t('Group two consecutive photos on a slide.')],
  ['mosaic', t('Mosaic'), t('Group up to four consecutive photos on a slide.')],
  ['frame', t('Photo frame'), t('Present the photo with a frame.')],
  ['ambient', t('Ambient'), t('Show the photo in an ambient backdrop.')],
  ['memories', t('Memories'), t('Show photo captions alongside the image.')],
  ['music', t('Music & photos'), t('Display photos with playback information. Choose a playlist or keep existing audio-only playback.')],
];
const videos = [['skip', t('Skip videos')], ['poster', t('Show video stills')], ['play', t('Play with sound')], ['silent', t('Play muted')]];
const videoHelp = t('Clip sound pauses background music. Muted videos let it continue.');
const intervalHelp = t('Use 0 for manual advance, or a whole number from 3 to 600.');
const missingMusicHelp = t('Choose a different music playlist or clear the playlist choice.');
const reconnectHelp = t('Waiting for this browser to reconnect to LineUp.');
const transitions = [['cut', t('transition|Cut')], ['fade', t('Fade')]];
const fileLimit = 256 * 1024;
const number = new Intl.NumberFormat(locale).format;

function portable({ name, refs, interval, shuffle, repeat, layout, videos, music, transition }) {
  return { name: name.trim(), refs, interval: Number(interval), shuffle, repeat, layout, videos, ...(music && { music }), transition };
}

function validInterval(value) {
  const interval = Number(value);
  return value !== '' && Number.isInteger(interval) && (interval === 0 || (interval >= 3 && interval <= 600));
}

const validName = (name) => /^[^\p{Cc}]{1,120}$/u.test(name.trim());
const missingPlaylist = (music, playlists) => Boolean(music && !playlists.some(({ key }) => key === music));

export function photoPlaybackProblem({ interval, music }, playlists) {
  return !validInterval(interval) ? intervalHelp : missingPlaylist(music, playlists) ? missingMusicHelp : '';
}

export function playPhotoShow(show, options = {}, saved = false) {
  const fields = portable(show);
  if (!validName(fields.name)) fields.name = t('Slideshow');
  if (saved && show.id) fields.id = show.id;
  return photoRequest('play', { show: fields, ...options });
}

function PhotoVideoButtons({ label, value, disabled, update }) {
  return html`<${OptionButtons} ...${{ label, value, disabled, update }} options=${videos} />`;
}

export function LivePhotoVideos({ presentation, connected, run, compact = false }) {
  if (!presentation?.active || (compact && !presentation.has_videos)) return null;
  const { videos: value, has_videos: hasVideos } = presentation;
  const label = t('Videos on TV');
  const disabled = !connected || !hasVideos;
  const next = t('Next video');
  return html`<div class="photo-video-policy">
    ${!compact && html`<strong>${label}</strong>`}
    <div class="photo-video-controls">
      <${PhotoVideoButtons} ...${{ label, value, disabled }} update=${(videos) => run('photo', { action: 'videos', videos })} />
      ${hasVideos && (value === 'play' || value === 'silent') && (compact
        ? html`<${IconButton} icon="next" label=${next} disabled=${disabled} onClick=${() => run('photo', { action: 'next_video' })} />`
        : html`<button type="button" disabled=${disabled} onClick=${() => run('photo', { action: 'next_video' })}><${Icon} name="next" />${next}</button>`)}
    </div>
    ${(!compact || !connected) && html`<small class="muted" role="status">${!hasVideos ? t('This presentation has no videos.') : !connected ? reconnectHelp : videoHelp}</small>`}
  </div>`;
}

function importShow(text) {
  const doc = JSON.parse(text);
  if (doc?.format !== 'lineup-presentation' || doc.version !== 1 || !doc.show) throw new Error(t('Choose a LineUp presentation JSON file.'));
  const { name, refs, interval, shuffle, repeat, layout, videos: videoPolicy, music, transition } = doc.show;
  if (typeof name !== 'string' || !validName(name) ||
    !Array.isArray(refs) || !refs.length || refs.length > maxPhotoRefs || typeof interval !== 'number' || !validInterval(interval) ||
    typeof shuffle !== 'boolean' || typeof repeat !== 'boolean' || !layouts.some(([id]) => id === layout) ||
    !videos.some(([id]) => id === videoPolicy) || !transitions.some(([id]) => id === transition) ||
    (music != null && typeof music !== 'string')) throw new Error(t('The presentation file has invalid or missing options.'));
  const wholeAlbums = new Set();
  const selected = new Set();
  const ordered = refs.map((ref) => {
    if (!isPhotoId(ref?.album) || (ref.id != null && !isPhotoId(ref.id))) throw new Error(t('The file has an invalid album or asset reference.'));
    const album = ref.album.toLowerCase();
    const id = ref.id?.toLowerCase();
    const normalized = id ? { album, id } : { album };
    const key = photoRefKey(normalized);
    if (selected.has(key)) throw new Error(t('The file repeats a selection.'));
    selected.add(key);
    if (!id) wholeAlbums.add(album);
    return normalized;
  });
  if (ordered.some(({ album, id }) => id && wholeAlbums.has(album))) throw new Error(t('The file selects both a whole album and individual items within it.'));
  return { ...newShow(), ...portable({ name, refs: ordered, interval, shuffle, repeat, layout, videos: videoPolicy, music, transition }) };
}

function downloadShow(show) {
  const text = JSON.stringify({ format: 'lineup-presentation', version: 1, show: portable(show) }, null, 2);
  const url = URL.createObjectURL(new Blob([text, '\n'], { type: 'application/json' }));
  const link = document.createElement('a');
  link.href = url;
  link.download = `${show.name.trim().replace(/[\\/:*?"<>|\x00-\x1f]/g, '_')}.lineup-presentation.json`;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function Field({ label, value, options, disabled, update }) {
  if (options === transitions) {
    return html`<div class="field">${label}<${OptionButtons} ...${{ label, value, options, disabled, update }} /></div>`;
  }
  return html`<label class="field">${label}<${Choice} ...${{ value, options, disabled, update }} /></label>`;
}

function OrderedSelection({ refs, albums, metadata, disabled, update }) {
  const [confirmRefs, setConfirmRefs] = useState(null);
  const heading = useRef(null);
  const list = useRef(null);
  const focus = useRef(null);
  const dragged = useRef(null);
  const marked = useRef(null);
  const clearing = refs === confirmRefs;
  const clearLabel = t('Clear selection');
  const rows = useMemo(() => refs.map((ref, index) => {
    const key = photoRefKey(ref);
    const album = albums.get(ref.album);
    const albumName = album ? album.name || t('Untitled album') : t('Album not available');
    const asset = ref.id ? metadata.get(key) : undefined;
    const kind = !ref.id ? t('Whole album') : asset?.type === 'video' ? t('Video') : asset?.type === 'image' ? t('Photo') : t('Individual item');
    const title = !ref.id ? albumName : asset?.title || (asset?.type === 'video' ? t('Untitled video')
      : asset?.type === 'image' ? t('Untitled photo') : t('Selected item'));
    const detail = ref.id ? albumName : Number.isFinite(album?.count) ? n('{count} item', '{count} items', album.count) : '';
    const position = number(index + 1);
    return html`<li key=${key} data-order-index=${index}>
      ${refs.length > 1 && html`<span class="photo-order-grip" draggable=${!disabled} aria-hidden="true" title=${t('Drag to reorder')}><${Icon} name="grip" /></span>`}
      <span class="photo-order-number" aria-hidden="true">${position}</span>
      <${Artwork} item=${{ provider: 'immich', album: ref.album, id: album && (ref.id ?? album.cover) }} />
      <div class="row-copy" data-order-focus tabIndex="-1">
        <strong dir="auto">${title}</strong>
        <small title=${detail ? `${kind} · ${detail}` : undefined}>${kind}${detail && html` <span aria-hidden="true">·</span> <bdi>${detail}</bdi>`}</small>
      </div>
      <${IconButton} icon="up" label=${t('Move {title} at position {position} earlier', { title, position })} disabled=${disabled}
        aria-disabled=${index === 0 || undefined} tabIndex=${index === 0 ? -1 : undefined} data-order-action="up" />
      <${IconButton} icon="down" label=${t('Move {title} at position {position} later', { title, position })} disabled=${disabled}
        aria-disabled=${index === refs.length - 1 || undefined} tabIndex=${index === refs.length - 1 ? -1 : undefined} data-order-action="down" />
      <${IconButton} icon="close" label=${t('Remove {title} at position {position}', { title, position })} disabled=${disabled} data-order-action="remove" />
    </li>`;
  }), [refs, albums, metadata, disabled]);

  useLayoutEffect(() => {
    setConfirmRefs(null);
    const pending = focus.current;
    if (!pending) return;
    focus.current = null;
    const row = list.current?.children[pending.index];
    const control = pending.action && row?.querySelector(`[data-order-action="${pending.action}"]:not(:disabled)`);
    const target = control || row?.querySelector('[data-order-focus]') || heading.current;
    target.focus({ preventScroll: true });
    (row || target).scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }, [refs]);

  function move(index, next, action) {
    if (index === next) return;
    const updated = refs.slice();
    updated.splice(index, 1);
    updated.splice(next, 0, refs[index]);
    focus.current = { index: next, action };
    update(updated);
  }
  function onClick(event) {
    const button = event.target.closest('button[data-order-action]');
    if (!button || button.disabled || button.getAttribute('aria-disabled') === 'true') return;
    const index = Number(button.closest('[data-order-index]').dataset.orderIndex);
    const action = button.dataset.orderAction;
    if (action === 'remove') {
      const updated = refs.slice();
      updated.splice(index, 1);
      focus.current = { index: Math.min(index, updated.length - 1), action };
      update(updated);
    } else {
      move(index, index + (action === 'up' ? -1 : 1), action);
    }
  }
  function clearSelection() {
    focus.current = { index: -1 };
    update([]);
  }
  function clearDropMark() {
    marked.current?.removeAttribute('data-drop');
    marked.current = null;
  }
  function dragEnd() {
    dragged.current = null;
    clearDropMark();
  }
  function dropBefore(event, row) {
    const bounds = row.getBoundingClientRect();
    return event.clientY < bounds.top + bounds.height / 2;
  }
  function onDragStart(event) {
    if (disabled || !event.target.matches('.photo-order-grip')) {
      event.preventDefault();
      return;
    }
    dragged.current = refs[Number(event.target.closest('[data-order-index]').dataset.orderIndex)];
    event.dataTransfer.effectAllowed = 'move';
    event.dataTransfer.setData('application/x-lineup-photo-order', '1');
  }
  function onDragOver(event) {
    const row = event.target.closest('[data-order-index]');
    if (!row || !dragged.current || disabled) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'move';
    const edge = dropBefore(event, row) ? 'before' : 'after';
    // Update only the drag indicator, not the whole list.
    if (marked.current !== row) {
      clearDropMark();
      marked.current = row;
    }
    if (row.dataset.drop !== edge) row.dataset.drop = edge;
  }
  function onDrop(event) {
    const row = event.target.closest('[data-order-index]');
    if (!row || !dragged.current || disabled) return;
    event.preventDefault();
    const from = refs.indexOf(dragged.current);
    const position = Number(row.dataset.orderIndex) + Number(!dropBefore(event, row));
    dragEnd();
    if (from >= 0) move(from, position - Number(from < position));
  }

  return html`<section class="photo-order stack" aria-labelledby="photo-order-title">
    <div class="photo-order-head">
      <div class="photo-status"><h4 id="photo-order-title" ref=${heading} tabIndex="-1">${t('Presentation order')}</h4><span class="count">${number(refs.length)}</span></div>
      ${refs.length > 0 && html`<${ConfirmAction} icon="broom" label=${clearLabel} text=${clearLabel} armed=${clearing} disabled=${disabled}
        action=${clearLabel} cancelLabel=${t('Cancel')} cancelText=${t('Cancel')} onConfirm=${clearSelection}
        onToggle=${() => { if (clearing) setConfirmRefs(null); else if (refs.length > 1) setConfirmRefs(refs); else clearSelection(); }} />`}
    </div>
    ${clearing && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${t('Clear the entire selection? Your presentation settings will stay the same.')}</span></p>`}
    ${refs.length ? html`<ol ref=${list} role="list" aria-labelledby="photo-order-title" tabIndex="0"
      onClick=${onClick} onDragStart=${onDragStart} onDragOver=${onDragOver} onDrop=${onDrop} onDragEnd=${dragEnd}
      onDragLeave=${(event) => { if (!event.currentTarget.contains(event.relatedTarget)) clearDropMark(); }}>${rows}</ol>`
      : html`<p class="muted">${t('Select photos, videos, or a whole album to begin. Selections stay here when you switch albums.')}</p>`}
  </section>`;
}

export function PhotoEditor({ show, dirty, load, change, albumDraft, albums, metadata, playlists, connected, shows, blocked, notify, onBusy }) {
  const [busy, setBusy] = useState('');
  const [error, setError] = useState('');
  const [deleting, setDeleting] = useState(false);
  const [pendingDraft, setPendingDraft] = useState(null);
  const upload = useRef(null);
  const nameInput = useRef(null);
  const { id, name, refs, interval, layout, music, transition, shuffle, repeat } = show;
  const unavailable = !shows.loading && !shows.error && id && Array.isArray(shows.data) && !shows.data.some((saved) => saved.id === id);
  const missingAlbum = refs.some((ref) => !albums.has(ref.album));
  const missingMusic = missingPlaylist(music, playlists);
  const intervalOK = validInterval(interval);
  const valid = refs.length > 0 && intervalOK;
  const named = validName(name);
  const writable = !busy && !blocked;
  const editable = connected && writable;
  const saveReason = !connected ? reconnectHelp : !writable ? t('Wait for the current presentation action to finish.')
    : !refs.length ? t('Select an album or items to save.') : !named ? t('Enter a presentation name of 1–120 characters')
    : missingAlbum ? t('Remove unavailable albums or share them from the Photos tab.')
    : missingMusic ? missingMusicHelp : !intervalOK ? intervalHelp : '';
  const choiceOptions = [['', t('Unsaved presentation')], ...(shows.data ?? []).map(({ id, name }) => [id, name])];
  if (id && !choiceOptions.some(([key]) => key === id)) choiceOptions.push([id, t('Current presentation')]);
  const musicOptions = [['', t('No playlist selected')], ...playlists.map(({ key, name }) => [key, name])];
  if (missingMusic) musicOptions.push([music, t('Saved playlist unavailable'), true]);

  function openDraft(next, imported) {
    setPendingDraft(null);
    setError('');
    setDeleting(false);
    load(next, { imported });
    if (imported) notify(t('Presentation imported as a draft. Review it and save to keep it.'));
  }
  function switchDraft(next, imported = false) {
    if (dirty) {
      setPendingDraft({ next, imported });
      return null;
    }
    openDraft(next, imported);
  }
  function busyWith(action) {
    setBusy(action);
    onBusy(Boolean(action));
  }
  async function submit(action, selection = show, savedSelection = false) {
    if (!editable || (action === 'save' && saveReason)) return;
    busyWith(action);
    setError('');
    try {
      if (action === 'play') {
        await playPhotoShow(selection, {}, savedSelection || (!dirty && !unavailable));
        if (!dirty) {
          if (savedSelection) openDraft(selection);
          else if (!id) load(selection, { followAlbum: true });
        }
        notify(t('Slideshow sent to the TV.'));
      } else if (action === 'save') {
        const saved = await photoRequest('shows', { action, show: { ...portable(show), ...(id && !unavailable && { id }) } });
        load(saved);
        shows.refresh();
        notify(t('Presentation saved.'));
      } else {
        await photoRequest('shows', { action, id });
        load(albumDraft);
        shows.refresh();
        setDeleting(false);
        nameInput.current?.focus();
        notify(t('Presentation deleted.'));
      }
    } catch (failure) {
      setError(message(failure.message));
    } finally {
      busyWith('');
    }
  }
  async function readImport(event) {
    const input = event.currentTarget;
    const [file] = input.files;
    input.value = '';
    if (!file || !writable) return;
    busyWith('import');
    setError('');
    try {
      if (file.size > fileLimit) throw new Error(t('The presentation file is too large.'));
      switchDraft(importShow(await file.text()), true);
    } catch (failure) {
      setError(failure instanceof SyntaxError ? t('The file does not contain valid JSON.')
        : failure instanceof DOMException ? t('Could not read the presentation file.') : failure.message);
    } finally {
      busyWith('');
    }
  }

  return html`<section class="card photo-card stack" id="photo-editor" tabIndex="-1" aria-labelledby="photo-editor-title">
    <header class="photo-card-head"><div><p class="eyebrow">${t('TV slideshow')}</p><h3 id="photo-editor-title">${t('Presentation draft')}</h3></div>
      <div class="actions">
        <button type="button" disabled=${!writable} onClick=${() => { if (switchDraft(albumDraft) !== null) nameInput.current?.focus(); }}><${Icon} name="plus" />${t('New presentation')}</button>
        <${IconButton} icon="upload" label=${t('Import presentation JSON')} disabled=${!writable} onClick=${() => upload.current.click()} />
        <${IconButton} icon="download" label=${t('Export presentation JSON')} disabled=${!named || !valid || !writable} onClick=${() => downloadShow(show)} />
        <input hidden type="file" accept=".json,application/json" ref=${upload} onChange=${readImport} />
      </div>
    </header>
    ${shows.data?.length > 0 && html`<div class="photo-saved" role="group" aria-label=${t('Play a saved presentation')}>
      ${shows.data.map((saved) => html`<button key=${saved.id} type="button" disabled=${!editable} title=${t('Play {name} on TV', { name: saved.name })}
        onClick=${() => submit('play', saved, true)}><${Icon} name="play" /><span dir="auto">${saved.name}</span></button>`)}
    </div>`}
    <${Field} label=${t('Open a saved presentation')} value=${id ?? ''} options=${choiceOptions} disabled=${!writable || !shows.data} update=${(next) => {
      const selected = shows.data?.find((saved) => saved.id === next);
      return switchDraft(selected ?? albumDraft);
    }} />
    ${shows.error && html`<div class="actions"><p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(shows.error)}</span></p><button type="button" disabled=${!connected || Boolean(busy)} onClick=${shows.refresh}>${t('Retry')}</button></div>`}
    ${pendingDraft && html`<div class="actions">
      <p class="photo-message warning"><${Icon} name="alert" /><span>${t('Opening another presentation discards unsaved changes.')}</span></p>
      <${ConfirmAction} icon="replace" label=${t('Discard changes')} armed=${true} busy=${Boolean(busy)} disabled=${blocked}
        action=${t('Discard changes and open presentation')} cancelLabel=${t('Keep editing current presentation')} onToggle=${() => setPendingDraft(null)}
        onConfirm=${() => openDraft(pendingDraft.next, pendingDraft.imported)} />
    </div>`}
    ${unavailable && html`<p class="photo-message warning"><${Icon} name="alert" /><span>${t('This presentation is no longer saved. Saving here creates a new copy.')}</span></p>`}
    <form class="stack" onSubmit=${(event) => { event.preventDefault(); submit('save'); }}>
      <div class="stack photo-draft-actions">
        <div class="actions">
          <button type="button" class="primary" disabled=${!editable || !valid || missingAlbum || missingMusic} onClick=${() => submit('play')}><${Icon} name="play" />${busy === 'play' ? t('Starting…') : t('Play draft on TV')}</button>
          <button type="submit" disabled=${Boolean(saveReason)} aria-describedby="photo-save-help"><${Icon} name="save" />${busy === 'save' ? t('Saving…') : t('Save presentation')}</button>
          ${id && !unavailable && html`<${ConfirmAction} icon="trash" label=${t('Delete presentation')} armed=${deleting} busy=${busy === 'delete'} disabled=${!editable}
            action=${t('Delete saved presentation')} cancelLabel=${t('Cancel deleting the presentation')} onToggle=${() => setDeleting(!deleting)} onConfirm=${() => submit('delete')} />`}
        </div>
        <small class="muted" id="photo-save-help" role="status">${saveReason || t('Saving keeps the draft without changing what’s on TV.')}</small>
        ${error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${error}</span></p>`}
      </div>
      <label class="field">${t('Presentation name')}<input ref=${nameInput} value=${name} maxLength="120" disabled=${!writable} dir="auto" placeholder=${t('For example: Family evening')} onInput=${(event) => change({ name: event.currentTarget.value })} /></label>
      <${OrderedSelection} key=${id || 'draft'} ...${{ refs, albums, metadata }} disabled=${!writable} update=${(refs) => change({ refs })} />
      <div class="photo-options">
        <${Field} label=${t('Layout')} value=${layout} options=${layouts} disabled=${!writable} update=${(layout) => change({ layout })} />
        <${Field} label=${t('Transition')} value=${transition} options=${transitions} disabled=${!writable} update=${(transition) => change({ transition })} />
        <label class="field">${t('Seconds per slide')}<input type="number" min="0" max="600" step="1" required value=${interval} disabled=${!writable}
          aria-describedby="photo-interval-help" onInput=${(event) => change({ interval: event.currentTarget.value })} /></label>
      </div>
      <small class=${intervalOK ? 'muted' : 'photo-field-error'} id="photo-interval-help">${intervalHelp}</small>
      <p class="muted">${layouts.find(([id]) => id === layout)?.[2]}</p>
      <div class="field">${t('Videos in the slideshow')}
        <${PhotoVideoButtons} label=${t('Videos in the slideshow')} value=${show.videos} disabled=${!writable} update=${(videos) => change({ videos })} />
        <small>${videoHelp}</small>
      </div>
      <${Field} label=${t('Background music playlist')} value=${music ?? ''} options=${musicOptions} disabled=${!writable} update=${(music) => change({ music })} />
      <small class="muted">${t('The soundtrack uses YouTube clips from the playlist. You can also start audio-only playback before the slideshow.')}</small>
      <div class="actions photo-checks">
        <label class="switch"><input type="checkbox" checked=${shuffle} disabled=${!writable} onChange=${(event) => change({ shuffle: event.currentTarget.checked })} /><span>${t('Shuffle')}</span></label>
        <label class="switch"><input type="checkbox" checked=${repeat} disabled=${!writable} onChange=${(event) => change({ repeat: event.currentTarget.checked })} /><span>${t('Repeat')}</span></label>
      </div>
    </form>
    <small class="muted">${t('JSON exports contain the name, media references and settings, not the media or API key. Keep them private if the selections are sensitive.')}</small>
  </section>`;
}

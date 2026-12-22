import { html, useLayoutEffect, useRef, useState } from './vendor/preact-htm.module.js';
import { isPhotoId, photoRequest } from './api.js';
import { ConfirmAction } from './confirm.js';
import { Artwork, Choice, Icon, IconButton, OptionButtons } from './ui.js';
import { locale, message, t } from './i18n.js';

export const maxPhotoRefs = 1000;
export const photoRefKey = ({ album, id }) => id ? `${album}/${id}` : album;
export const newShow = () => ({ name: '', refs: [], interval: 12, shuffle: false, repeat: true, layout: 'auto', videos: 'skip', music: '', transition: 'cut' });

const layouts = [
  ['auto', t('Auto'), t('Choose the presentation automatically.')],
  ['fit', t('Full photo'), t('Show one photo at a time without cropping.')],
  ['pair', t('Side by side'), t('Group two consecutive photos on a slide.')],
  ['mosaic', t('Mosaic'), t('Group up to four consecutive photos on a slide.')],
  ['frame', t('Photo frame'), t('Present the photo with a frame.')],
  ['ambient', t('Ambient'), t('Show the photo in an ambient backdrop.')],
  ['memories', t('Memories'), t('Show photo captions alongside the image.')],
  ['music', t('Music & photos'), t('Display photos with playback information. Choose a playlist or keep existing audio-only playback.')],
];
const videos = [['skip', t('Skip videos')], ['poster', t('Show video stills')], ['play', t('Play with sound')], ['silent', t('Play muted')]];
const transitions = [['cut', t('transition|Cut')], ['fade', t('Fade')]];
const orderedPage = 10;
const fileLimit = 256 * 1024;
const number = new Intl.NumberFormat(locale).format;

function portable({ name, refs, interval, shuffle, repeat, layout, videos, music, transition }) {
  return { name: name.trim(), refs, interval: Number(interval), shuffle, repeat, layout, videos, ...(music && { music }), transition };
}

function validInterval(value) {
  const interval = Number(value);
  return value !== '' && Number.isInteger(interval) && (interval === 0 || (interval >= 3 && interval <= 600));
}

function importShow(text) {
  const doc = JSON.parse(text);
  if (doc?.format !== 'lineup-presentation' || doc.version !== 1 || !doc.show) throw new Error(t('Choose a LineUp presentation JSON file.'));
  const { name, refs, interval, shuffle, repeat, layout, videos: videoPolicy, music, transition } = doc.show;
  if (typeof name !== 'string' || !name.trim() || Array.from(name.trim()).length > 120 ||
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
  if (options === transitions || options === videos) {
    return html`<div class="field">${label}<${OptionButtons} ...${{ label, value, options, disabled, update }} /></div>`;
  }
  return html`<label class="field">${label}<${Choice} ...${{ value, options, disabled, update }} /></label>`;
}

function OrderedSelection({ refs, albums, metadata, disabled, update }) {
  const [offset, setOffset] = useState(0);
  const [dropMark, setDropMark] = useState(null);
  const list = useRef(null);
  const focus = useRef(null);
  const dragged = useRef('');
  const page = Math.min(offset, Math.max(0, Math.ceil(refs.length / orderedPage) - 1));
  const start = page * orderedPage;
  const end = Math.min(start + orderedPage, refs.length);
  useLayoutEffect(() => {
    if (focus.current != null) {
      list.current?.querySelector(`[data-order-index="${focus.current}"] [data-order-focus]`)?.focus({ preventScroll: true });
      focus.current = null;
    }
  }, [refs]);
  function move(index, next) {
    if (index === next) return;
    const updated = refs.slice();
    const [ref] = updated.splice(index, 1);
    updated.splice(next, 0, ref);
    focus.current = next;
    setOffset(Math.floor(next / orderedPage));
    update(updated);
  }
  function dragEnd() {
    dragged.current = '';
    setDropMark(null);
  }
  function dropAt(event, index) {
    const bounds = event.currentTarget.getBoundingClientRect();
    return event.clientY < bounds.top + bounds.height / 2 ? index : index + 1;
  }
  return html`<section class="photo-order stack" aria-labelledby="photo-order-title">
    <div class="photo-status"><h4 id="photo-order-title">${t('Presentation order')}</h4><span class="count">${number(refs.length)}</span></div>
    ${!refs.length ? html`<p class="muted">${t('Select photos, videos, or a whole album to begin. Selections stay here when you switch albums.')}</p>`
      : html`<ol start=${start + 1} ref=${list}>${refs.slice(start, end).map((ref, localIndex) => {
        const index = start + localIndex;
        const key = photoRefKey(ref);
        const album = albums.get(ref.album);
        const asset = metadata.get(key);
        const title = ref.id ? asset?.title || t('Selected item') : t('Whole album');
        const position = number(index + 1);
        return html`<li key=${key} data-order-index=${index} data-drop=${dropMark?.index === index ? dropMark.edge : undefined}
          onDragOver=${(event) => {
            if (!dragged.current || disabled) return;
            event.preventDefault();
            event.dataTransfer.dropEffect = 'move';
            const edge = dropAt(event, index) === index ? 'before' : 'after';
            if (dropMark?.index !== index || dropMark.edge !== edge) setDropMark({ index, edge });
          }}
          onDragLeave=${(event) => { if (!event.currentTarget.contains(event.relatedTarget)) setDropMark(null); }}
          onDrop=${(event) => {
            if (!dragged.current || disabled) return;
            event.preventDefault();
            const from = refs.findIndex((ref) => photoRefKey(ref) === dragged.current);
            const position = dropAt(event, index);
            dragEnd();
            if (from >= 0) move(from, position - Number(from < position));
          }}>
          <span class="photo-order-grip" draggable=${!disabled} aria-hidden="true" title=${t('Drag to reorder')} onDragStart=${(event) => {
            if (disabled) { event.preventDefault(); return; }
            dragged.current = key;
            event.dataTransfer.effectAllowed = 'move';
            event.dataTransfer.setData('application/x-lineup-photo-order', '1');
          }} onDragEnd=${dragEnd}><${Icon} name="grip" /></span>
          <span class="photo-order-number" aria-hidden="true">${position}</span>
          ${album && ref.id && html`<${Artwork} item=${{ provider: 'immich', ...ref }} />`}
          <div class="row-copy" data-order-focus tabIndex="-1"><strong dir="auto" title=${title}>${title}</strong>
            <small dir="auto" title=${album?.name}>${album?.name || t('Album not available')}</small></div>
          <${IconButton} icon="up" label=${t('Move {title} at position {position} earlier', { title, position })} disabled=${disabled || index === 0} onClick=${() => move(index, index - 1)} />
          <${IconButton} icon="down" label=${t('Move {title} at position {position} later', { title, position })} disabled=${disabled || index === refs.length - 1} onClick=${() => move(index, index + 1)} />
          <${IconButton} icon="close" label=${t('Remove {title} at position {position}', { title, position })} disabled=${disabled} onClick=${() => {
            focus.current = Math.min(index, refs.length - 2);
            update(refs.filter((_, position) => position !== index));
          }} />
        </li>`;
      })}</ol>`}
    ${refs.length > orderedPage && html`<nav class="photo-pager" aria-label=${t('Presentation order pages')}>
      <${IconButton} icon="left" label=${t('Previous selections')} disabled=${page === 0} onClick=${() => setOffset(page - 1)} />
      <small>${t('{start}–{end} of {total}', { start: number(start + 1), end: number(end), total: number(refs.length) })}</small>
      <${IconButton} icon="right" label=${t('Next selections')} disabled=${end === refs.length} onClick=${() => setOffset(page + 1)} />
    </nav>`}
  </section>`;
}

export function PhotoEditor({ show, dirty, load, change, albums, metadata, playlists, connected, shows, blocked, notify, onBusy }) {
  const [busy, setBusy] = useState('');
  const [error, setError] = useState('');
  const [deleting, setDeleting] = useState(false);
  const [pendingDraft, setPendingDraft] = useState(null);
  const upload = useRef(null);
  const nameInput = useRef(null);
  const { id, name, refs, interval, layout, music, transition, shuffle, repeat } = show;
  const unavailable = !shows.loading && id && Array.isArray(shows.data) && !shows.data.some((saved) => saved.id === id);
  const missingAlbum = refs.some((ref) => !albums.has(ref.album));
  const missingMusic = music && !playlists.some(({ key }) => key === music);
  const valid = refs.length > 0 && validInterval(interval);
  const named = Boolean(name.trim());
  const writable = !busy && !blocked;
  const editable = connected && writable;
  const choiceOptions = [['', t('Unsaved presentation')], ...(shows.data ?? []).map(({ id, name }) => [id, name])];
  if (id && !choiceOptions.some(([key]) => key === id)) choiceOptions.push([id, t('Current presentation')]);
  const musicOptions = [['', t('No playlist selected')], ...playlists.map(({ key, name }) => [key, name])];
  if (missingMusic) musicOptions.push([music, t('Saved playlist unavailable'), true]);

  function openDraft(next, imported) {
    setPendingDraft(null);
    setError('');
    setDeleting(false);
    load(next, imported);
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
  async function submit(action, selection = show) {
    if (!editable) return;
    const fields = portable(selection);
    busyWith(action);
    setError('');
    try {
      if (action === 'play') {
        await photoRequest('play', { show: { ...fields, name: fields.name || t('Slideshow') } });
        notify(t('Slideshow sent to the TV.'));
      } else if (action === 'save') {
        const saved = await photoRequest('shows', { action, show: { ...fields, ...(id && !unavailable && { id }) } });
        load(saved);
        shows.refresh();
        notify(t('Presentation saved.'));
      } else {
        await photoRequest('shows', { action, id });
        load(newShow());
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
    <header class="photo-card-head"><div><p class="eyebrow">${t('TV slideshow')}</p><h3 id="photo-editor-title">${t('Presentation')}</h3></div>
      <div class="actions">
        <${IconButton} icon="plus" label=${t('New presentation')} disabled=${!writable} onClick=${() => { if (switchDraft(newShow()) !== null) nameInput.current?.focus(); }} />
        <${IconButton} icon="upload" label=${t('Import presentation JSON')} disabled=${!writable} onClick=${() => upload.current.click()} />
        <${IconButton} icon="download" label=${t('Export presentation JSON')} disabled=${!named || !valid || !writable} onClick=${() => downloadShow(show)} />
        <input hidden type="file" accept=".json,application/json" ref=${upload} onChange=${readImport} />
      </div>
    </header>
    ${shows.data?.length > 0 && html`<div class="photo-saved" role="group" aria-label=${t('Play a saved presentation')}>
      ${shows.data.map((saved) => html`<button key=${saved.id} type="button" disabled=${!editable} title=${t('Play {name} on TV', { name: saved.name })}
        onClick=${() => submit('play', saved)}><${Icon} name="play" /><span dir="auto">${saved.name}</span></button>`)}
    </div>`}
    <${Field} label=${t('Open a saved presentation')} value=${id ?? ''} options=${choiceOptions} disabled=${!writable || !shows.data} update=${(next) => {
      const selected = shows.data?.find((saved) => saved.id === next);
      return switchDraft(selected ?? newShow());
    }} />
    ${shows.error && html`<div class="actions"><p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(shows.error)}</span></p><button type="button" disabled=${!connected || Boolean(busy)} onClick=${shows.refresh}>${t('Retry')}</button></div>`}
    ${pendingDraft && html`<div class="actions">
      <p class="photo-message warning"><${Icon} name="alert" /><span>${t('Opening another presentation discards unsaved changes.')}</span></p>
      <${ConfirmAction} icon="replace" label=${t('Discard changes')} armed=${true} busy=${Boolean(busy)} disabled=${blocked}
        action=${t('Discard changes and open presentation')} cancelLabel=${t('Keep editing current presentation')} onToggle=${() => setPendingDraft(null)}
        onConfirm=${() => openDraft(pendingDraft.next, pendingDraft.imported)} />
    </div>`}
    ${unavailable && html`<p class="photo-message warning"><${Icon} name="alert" /><span>${t('This presentation is no longer saved. Saving here creates a new copy.')}</span></p>`}
    <${OrderedSelection} key=${id || 'draft'} ...${{ refs, albums, metadata }} disabled=${!writable} update=${(refs) => change({ refs })} />
    <form class="stack" onSubmit=${(event) => { event.preventDefault(); if (valid && named && !missingAlbum && !missingMusic) submit('save'); }}>
      <label class="field">${t('Presentation name')}<input ref=${nameInput} value=${name} maxLength="120" disabled=${!writable} placeholder=${t('For example: Family evening')} onInput=${(event) => change({ name: event.currentTarget.value })} /></label>
      <div class="photo-options">
        <${Field} label=${t('Layout')} value=${layout} options=${layouts} disabled=${!writable} update=${(layout) => change({ layout })} />
        <${Field} label=${t('Transition')} value=${transition} options=${transitions} disabled=${!writable} update=${(transition) => change({ transition })} />
        <label class="field">${t('Seconds per slide')}<input type="number" min="0" max="600" step="1" required value=${interval} disabled=${!writable}
          aria-describedby="photo-interval-help" onInput=${(event) => change({ interval: event.currentTarget.value })} /></label>
        <${Field} label=${t('Videos in the slideshow')} value=${show.videos} options=${videos} disabled=${!writable} update=${(videos) => change({ videos })} />
      </div>
      <small class=${validInterval(interval) ? 'muted' : 'photo-field-error'} id="photo-interval-help">${t('Use 0 for manual advance, or a whole number from 3 to 600.')}</small>
      <p class="muted">${layouts.find(([id]) => id === layout)?.[2]}</p>
      <${Field} label=${t('Background music playlist')} value=${music ?? ''} options=${musicOptions} disabled=${!writable} update=${(music) => change({ music })} />
      <small class="muted">${t('The soundtrack uses YouTube clips from the playlist. You can also start audio-only playback before the slideshow.')}</small>
      <div class="actions photo-checks">
        <label class="switch"><input type="checkbox" checked=${shuffle} disabled=${!writable} onChange=${(event) => change({ shuffle: event.currentTarget.checked })} /><span>${t('Shuffle')}</span></label>
        <label class="switch"><input type="checkbox" checked=${repeat} disabled=${!writable} onChange=${(event) => change({ repeat: event.currentTarget.checked })} /><span>${t('Repeat')}</span></label>
      </div>
      ${(missingAlbum || missingMusic) && html`<p class="photo-message warning" role="status"><${Icon} name="alert" /><span>${missingAlbum ? t('Remove unavailable albums or enable them in Immich settings.') : ''}${missingAlbum && missingMusic ? ' ' : ''}${missingMusic ? t('Choose a different music playlist or clear the playlist choice.') : ''}</span></p>`}
      ${error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${error}</span></p>`}
      <div class="actions">
        <button type="button" class="primary" disabled=${!editable || !valid || missingAlbum || missingMusic} onClick=${() => submit('play')}><${Icon} name="play" />${busy === 'play' ? t('Starting…') : t('Play on TV')}</button>
        <button type="submit" disabled=${!editable || !valid || !named || missingAlbum || missingMusic}><${Icon} name="save" />${busy === 'save' ? t('Saving…') : t('Save presentation')}</button>
        ${id && !unavailable && html`<${ConfirmAction} icon="trash" label=${t('Delete presentation')} armed=${deleting} busy=${busy === 'delete'} disabled=${!editable}
          action=${t('Delete saved presentation')} cancelLabel=${t('Cancel deleting the presentation')} onToggle=${() => setDeleting(!deleting)} onConfirm=${() => submit('delete')} />`}
      </div>
    </form>
    <small class="muted">${t('JSON exports contain the name, media references and settings, not the media or API key. Keep them private if the selections are sensitive.')}</small>
  </section>`;
}

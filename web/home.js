import { html, useCallback, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { PasteBox } from './paste.js';
import { NowPlaying, PlaybackScreen } from './playback.js';
import { ClearPlaylist, copyTracks, OrderedItems, PlaylistName, scrollListRow } from './queue.js';
import { draggedTracks } from './clip-gestures.js';
import { ConfirmAction } from './confirm.js';
import { PlaylistImports, PlaylistRowControls, usePlaylistPlay } from './lists.js';
import { Choice, Icon, IconButton } from './ui.js';
import { locale, n, t } from './i18n.js';

const empty = [];
const emptyState = {};
const countFormat = new Intl.NumberFormat(locale);

function PlaylistPicker({ lists, selected, activePlaylist, current, playing, playback, pending, connected, choose, open, created, play, run, showPlaylists, active }) {
  const [creating, setCreating] = useState(false);
  const [deleting, setDeleting] = useState(null);
  const [busy, setBusy] = useState(false);
  const addButton = useRef(null);
  const listScroll = useRef(null);
  const canDropClips = lists.length > 1 && lists.some(({ items }) => items.length > 0);

  useLayoutEffect(() => {
    if (active) scrollListRow(listScroll.current, listScroll.current.querySelector('[data-browsed="true"]'));
  }, [selected, active]);
  useLayoutEffect(() => {
    if (!active) setDeleting(null);
    else if (deleting && !busy && !deleting.trigger.isConnected) {
      if (document.activeElement === document.body) {
        (listScroll.current.querySelector('[data-browsed="true"] .home-list-browse') ?? addButton.current).focus();
      }
      setDeleting(null);
    }
  }, [active, busy, deleting, lists]);

  function cancelDelete() {
    deleting.trigger.focus({ preventScroll: true });
    setDeleting(null);
  }

  async function remove() {
    if (busy) return;
    const { key, trigger } = deleting;
    const row = trigger.closest('li');
    const neighbor = row.nextElementSibling ?? row.previousElementSibling;
    setBusy(true);
    const result = await run('playlist_delete', { key }, { success: t('Playlist deleted.') });
    if (result) {
      if (row.contains(document.activeElement) || document.activeElement === document.body) {
        const browsed = !row.isConnected && listScroll.current?.querySelector('[data-browsed="true"] .home-list-browse');
        (neighbor?.isConnected ? neighbor.querySelector('.home-list-browse') : browsed || addButton.current)?.focus();
      }
      setDeleting(null);
    }
    setBusy(false);
  }

  function close(result) {
    setCreating(false);
    addButton.current?.focus();
    if (result?.key) created(result.key);
  }

  return html`<section class="card home-playlists" aria-labelledby="home-lists-title">
    <header class="home-list-heading">
      <h2 id="home-lists-title">${t('Playlists')}</h2>
      <div class="actions">
        <button type="button" class="icon-button" ref=${addButton} aria-label=${t('New playlist')} title=${t('New playlist')}
          aria-expanded=${creating} disabled=${!connected} onClick=${() => setCreating(!creating)}><${Icon} name="plus" /></button>
        <${IconButton} icon="library" label=${t('Open full playlist library')} onClick=${showPlaylists} />
      </div>
    </header>
    ${creating && html`<${PlaylistName} ...${{ close, run }} />`}
    <div class="home-list-scroll" ref=${listScroll} role="region" aria-label=${t('Browse or play a list')} tabIndex="0">
      <ul class="home-list-menu" aria-describedby=${canDropClips ? 'home-transfer-help' : undefined}>
        ${lists.map((list) => {
          const { key, name } = list;
          const live = activePlaylist === key;
          const confirming = deleting?.key === key;
          function clearDrop(event) { event.currentTarget.classList.remove('home-list-drop'); }
          return html`<li key=${key} class=${`home-list-entry${live ? ' list-marker' : ''}`} data-playlist-key=${key} data-browsed=${selected === key}
            onDragOver=${(event) => {
              const source = draggedTracks(event);
              if (!connected || !source || source.playlist === key) return;
              event.preventDefault();
              event.dataTransfer.dropEffect = event.altKey ? 'move' : 'copy';
              event.currentTarget.classList.add('home-list-drop');
            }} onDragLeave=${(event) => { if (!event.currentTarget.contains(event.relatedTarget)) clearDrop(event); }}
            onDrop=${(event) => {
              clearDrop(event);
              const source = draggedTracks(event);
              if (!connected || !source || source.playlist === key) return;
              event.preventDefault();
              copyTracks(run, source, key, event.altKey, name);
            }}>
            <${PlaylistRowControls} list=${list} active=${live} resumeKey=${(live ? current : null) ?? playback[key]?.current}
              running=${live && playing} disabled=${!connected || pending}
              onPlay=${confirming || !list.items.length ? null : () => { setDeleting(null); choose(key); play(key); }}
              browse=${{
                class: 'home-list-browse',
                'aria-pressed': selected === key,
                'aria-keyshortcuts': 'Delete',
                onClick: () => { setDeleting(null); open(key); },
                onKeyDown: (event) => {
                  if (event.key !== 'Delete' || event.isComposing || event.altKey || event.ctrlKey || event.metaKey) return;
                  event.preventDefault();
                  event.stopPropagation();
                  if (connected && !busy && !event.repeat) setDeleting({ key, trigger: event.currentTarget });
                },
              }} />
            <${ConfirmAction} icon="trash" className="home-list-delete" label=${t('Delete playlist {name}', { name })}
              armed=${confirming} busy=${busy} end disabled=${!connected} action=${t('Delete playlist “{name}”', { name })}
              cancelLabel=${t('Cancel deleting playlist “{name}”', { name })}
              onToggle=${confirming ? cancelDelete : (event) => setDeleting({ key, trigger: event.currentTarget })} onConfirm=${remove} />
          </li>`;
        })}
      </ul>
    </div>
    ${canDropClips && html`<p class="home-list-hint" id="home-transfer-help">${t('Drop clips here to copy. Hold Alt to move.')}</p>`}
  </section>`;
}

function TrackTransfer({ lists, source, run, close }) {
  const [destination, setDestination] = useState(null);
  const [busy, setBusy] = useState(false);
  const form = useRef(null);
  const targets = useMemo(() => lists.filter(({ key }) => key !== source.playlist), [lists, source.playlist]);
  const list = targets.length === 1 ? targets[0] : targets.find(({ key }) => key === destination);
  const options = useMemo(() => [['', t('Choose destination…')], ...targets.map(({ key, name }) => [key, name])], [targets]);
  useLayoutEffect(() => { form.current?.querySelector('select, button:not(:disabled)')?.focus(); }, []);

  async function submit(move) {
    if (!list || busy) return;
    setBusy(true);
    const result = await copyTracks(run, source, list.key, move, list.name);
    setBusy(false);
    if (result) close();
  }

  return html`<form class="home-transfer" aria-label=${t('Transfer selected clips')} ref=${form}
    onSubmit=${(event) => { event.preventDefault(); submit(false); }} onKeyDown=${(event) => {
      if (event.key === 'Escape' && !event.isComposing && !busy) { event.stopPropagation(); close(); }
    }}>
    ${targets.length <= 4 ? html`<div class="home-transfer-targets" role="group" aria-label=${t('Destination for selected clips')}>
      ${targets.map(({ key, name }) => html`<button type="button" key=${key} aria-pressed=${key === list?.key} title=${name}
        disabled=${busy} onClick=${() => setDestination(key)}><bdi>${name}</bdi></button>`)}
    </div>` : html`<${Choice} value=${list?.key ?? ''} label=${t('Destination for selected clips')}
      update=${setDestination} options=${options} disabled=${busy} />`}
    <button type="submit" disabled=${!list || busy} title=${list ? t('Copy selected clips to {name}', { name: list.name }) : t('Copy selected clips')}><${Icon} name="copy" />${t('verb|Copy')}</button>
    <button type="button" disabled=${!list || busy} title=${list ? t('Move selected clips to {name}', { name: list.name }) : t('Move selected clips')} onClick=${() => submit(true)}><${Icon} name="arrow" />${t('verb|Move')}</button>
    <${IconButton} icon="close" label=${t('Cancel clip transfer')} disabled=${busy} onClick=${close} />
  </form>`;
}

function ListDetail({ list, lists, listImports, opening, reveal, activePlaylist, playback, snapshot, connected, pending, playing, run, play, showPlaylists, active }) {
  const { key: playlist, name, items } = list;
  const { current, revision, player, cache_coverage: cacheCoverage, cache_downloads: cacheDownloads } = snapshot;
  const live = activePlaylist === playlist;
  const [naming, setNaming] = useState(false);
  const [trackSelection, setTrackSelection] = useState(null);
  const [transfer, setTransfer] = useState(false);
  const transferTrigger = useRef(null);
  const nameButton = useRef(null);
  const heading = useRef(null);
  const canClear = Boolean(items.length || listImports.length);
  const running = live && playing;
  const resumeKey = (live ? current : null) ?? playback.current;
  const resumeItem = !running && resumeKey && items.find(({ key }) => key === resumeKey);
  const playLabel = running ? t('{name} is playing', { name })
    : resumeItem && resumeItem.youtube_live !== true ? t('Resume {name}', { name }) : t('Play {name}', { name });
  const count = countFormat.format(items.length);
  const renameLabel = t('Rename playlist');
  const selectTracks = useCallback((source) => {
    setTrackSelection(source);
    if (source === null) setTransfer(false);
  }, []);
  const choosePlaylist = useCallback((source) => {
    setTrackSelection(source);
    transferTrigger.current = document.activeElement?.closest('button');
    setTransfer(true);
  }, []);
  function closeTransfer() {
    setTransfer(false);
    if (transferTrigger.current?.isConnected) transferTrigger.current.focus();
    else heading.current?.focus();
  }
  return html`<section class="card collection queue-card home-order" aria-labelledby="home-order-title">
    <header class="panel-heading">
      <div><p class="eyebrow">${t('Play order')}</p><h2 id="home-order-title" ref=${heading} tabIndex="-1"
        aria-label=${live ? n('{name}, active playlist, {count} clip', '{name}, active playlist, {count} clips', items.length, { name }) : undefined}><bdi>${name}</bdi> <span class="count">${count}</span></h2></div>
      <div class="actions queue-actions" role="group" aria-label=${t('Actions for this list')}>
        ${items.length > 0 && html`<${IconButton} className="primary" icon="play" label=${playLabel} disabled=${!connected || running || pending} onClick=${() => play(playlist)} />`}
        <button type="button" class="icon-button" ref=${nameButton}
          aria-label=${renameLabel} title=${renameLabel}
          disabled=${!connected} aria-expanded=${naming} onClick=${() => setNaming(!naming)}><${Icon} name="edit" /></button>
        <${ClearPlaylist} ...${{ playlist, name, connected, active, heading, run, canClear }}
          reset=${naming} onArm=${() => setNaming(false)} />
      </div>
    </header>
    ${naming && html`<${PlaylistName} playlist=${list} run=${run}
      close=${() => { setNaming(false); nameButton.current?.focus(); }} />`}
    ${transfer && trackSelection && lists.length > 1 && html`<${TrackTransfer} ...${{ lists, run }} source=${trackSelection} close=${closeTransfer} />`}
    <div class="collection-body">
      <${OrderedItems} ...${{ playlist, activePlaylist, playback, items, revision, cacheCoverage, cacheDownloads, run, showPlaylists, active, opening, reveal }}
        current=${live ? current : null} player=${live ? player : undefined} presenting=${snapshot.presentation?.active}
        onSelect=${selectTracks} choosePlaylist=${lists.length > 1 ? choosePlaylist : null}
        leading=${listImports.length ? html`<${PlaylistImports} imports=${listImports} run=${run} emptyList=${!items.length} />` : null} />
    </div>
  </section>`;
}

export function PlaybackHome({ browser, snapshot, run, notify, screen, showTV, showPhotos, showPlaylists, active, disabledGlobalPaste, showPlayback }) {
  const { queue = empty, active_playlist: activePlaylist, playback = emptyState,
    current, player = emptyState, settings, device, presentation, immich } = snapshot;
  const { lists, playlist: list, playlistImports: listImports, choose, open, created, hasAnchor, onAdded, opening, reveal } = browser;
  const connected = screen.connected;
  const { pending, play, playing } = usePlaylistPlay(snapshot, connected, run);
  const item = useMemo(() => queue.find(({ key }) => key === current), [queue, current]);

  return html`<div class="playback-home">
    <${PasteBox} ...${{ run, notify, active, disabledGlobalPaste, showPlayback }} destination=${list}
      onPlaylistCreated=${created} ...${{ hasAnchor, onAdded }} />
    <${PlaylistPicker} ...${{ lists, activePlaylist, current, playing, playback, pending, connected, choose, open, created, play, run, showPlaylists, active }} selected=${list?.key} />
    ${list ? html`<${ListDetail} key=${list.key} ...${{ list, lists, listImports, opening, reveal, activePlaylist, snapshot, connected, pending, playing, run, play, showPlaylists, active }}
      playback=${playback[list.key] ?? emptyState} />`
      : html`<p class="home-order view-status muted" role="status">${t('Loading clips…')}</p>`}
    <div class="home-media" role="region" aria-label=${t('Current media and TV preview')} tabIndex="0">
      <${NowPlaying} ...${{ item, player, settings, run, device, connected }} cache=${snapshot.cache} cacheDownloads=${snapshot.cache_downloads}
        segments=${snapshot.segments} tracks=${snapshot.tracks} message=${snapshot.message} />
      <${PlaybackScreen} ...${{ screen, device, presentation, immich, active, showTV, showPhotos, run, notify }} tvTheme=${settings?.tv_theme} />
    </div>
  </div>`;
}

import { html, useCallback, useLayoutEffect, useMemo, useState } from './vendor/preact-htm.module.js';
import { preloadMedia } from './api.js';
import { locale, message, n, t } from './i18n.js';
import { importsForList, listTarget, queueName } from './queue.js';
import { Artwork, Icon, IconButton } from './ui.js';

const empty = [];
const integer = new Intl.NumberFormat(locale);
export const clipCount = (count) => n('{count} clip', '{count} clips', count);

// Browsing belongs to this tab, not to the shared player. Both views must
// target the same list even when another controller changes playback.
export function usePlaylistBrowser(snapshot, tab, connected) {
  const { queue = empty, standalone = empty, playlists = empty, active_playlist: active = '', imports = empty } = snapshot;
  const [selection, setSelection] = useState(null);
  const [addition, setAddition] = useState(null);
  const lists = useMemo(() => [
    { key: '', name: queueName, items: active ? standalone : queue },
    ...playlists.map((list) => list.key === active && list.items !== queue ? { ...list, items: queue } : list),
  ], [active, playlists, queue, standalone]);
  const displayed = selection && lists.find(({ key }) => key === selection.key);
  const playlist = displayed || lists.find(({ key }) => key === active) || lists[0];
  const playlistImports = useMemo(() => importsForList(imports, playlist.key, active), [imports, playlist.key, active]);
  const choose = useCallback((key) => setSelection({ key }), []);
  const open = useCallback((key) => {
    choose(key);
    if (connected) preloadMedia({ playlist: key });
  }, [choose, connected]);
  const created = useCallback((key) => setSelection({ key, pending: true }), []);
  const onAdded = useCallback((target, key) => setAddition({ target, key, tab }), [tab]);
  useLayoutEffect(() => {
    if (selection?.pending && displayed) choose(displayed.key);
    else if (selection && !selection.pending && !displayed) setSelection(null);
  }, [selection, displayed, choose]);
  useLayoutEffect(() => { setAddition(null); }, [playlist.key, tab]);
  const hasAnchor = Boolean((playlist.key === active && snapshot.current) || snapshot.playback?.[playlist.key]?.current);
  return { lists, playlist, playlistImports, selection, choose, open, created, hasAnchor, onAdded,
    opening: displayed ? selection : null, waiting: selection?.pending && !displayed,
    reveal: addition?.tab === tab && addition.target === listTarget(playlist.key) ? addition : null };
}

export function usePlaylistPlay({ player, presentation }, connected, run) {
  const [pending, setPending] = useState(false);
  const status = player?.status;
  const playing = !presentation?.active && (status === 'playing' || status === 'loading' || status === 'buffering');

  async function play(playlist) {
    if (!connected || pending) return;
    setPending(true);
    try {
      await run('playlist_play', { playlist });
    } finally {
      setPending(false);
    }
  }

  return { pending, play, playing };
}

export function PlaylistRowControls({ list: { name, items }, active, resumeKey, running, disabled, browse, onPlay }) {
  const resumeItem = resumeKey && items.find(({ key }) => key === resumeKey);
  const resumeTitle = resumeItem?.title || resumeItem?.id;
  const playLabel = running ? t('{name} is playing', { name }) : resumeItem ? t('Resume {name}', { name }) : t('Play {name}', { name });
  const blocked = disabled || !items.length || running;
  const count = items.length;
  const browseLabel = active
    ? resumeTitle
      ? n('{name}, {count} clip, active playlist, last played: {title}', '{name}, {count} clips, active playlist, last played: {title}', count, { name, title: resumeTitle })
      : n('{name}, {count} clip, active playlist', '{name}, {count} clips, active playlist', count, { name })
    : resumeTitle
      ? n('{name}, {count} clip, last played: {title}', '{name}, {count} clips, last played: {title}', count, { name, title: resumeTitle })
      : n('{name}, {count} clip', '{name}, {count} clips', count, { name });

  return html`<button type="button" ...${browse} title=${name} aria-label=${browseLabel}>
    <strong class="playlist-row-title" dir="auto">${name}</strong>
    <span class="count playlist-row-count" aria-hidden="true">${integer.format(count)}</span>
  </button>
  ${onPlay && html`<button type="button" class="playlist-row-play" aria-label=${playLabel} title=${playLabel}
    aria-disabled=${blocked || undefined} tabIndex=${blocked ? -1 : browse.tabIndex} onClick=${blocked ? undefined : onPlay}>
    <${Artwork} item=${resumeItem || items[0]} /><span><${Icon} name="play" /></span>
  </button>`}`;
}

export function PlaylistImports({ imports, run, emptyList }) {
  const loading = emptyList && imports.some((job) => job.status !== 'error');
  return html`<div aria-label=${t('Playlist imports')} role="region">
    ${imports.map(({ key, url, count, status, error }) => html`<div class="import-progress" key=${key}>
      <div role="status"><strong>${status === 'error' ? t('Import interrupted') : status === 'waiting' ? t('Import waiting') : t('Importing playlist…')}</strong>
        <small title=${url}>${n('{count} clip added', '{count} clips added', count || 0)}</small>${error && html`<p class="field-error">${message(error)}</p>`}
      </div><${IconButton} icon="close" label=${t('Cancel playlist import')} onClick=${() => run('cancel_import', { key }, { success: t('Import cancelled.') })} />
    </div>`)}
    ${loading && html`<div class="import-skeleton" aria-hidden="true"><i></i><i></i><i></i></div>`}
  </div>`;
}

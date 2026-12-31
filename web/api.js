import { useEffect, useState } from './vendor/preact-htm.module.js';
import { message, t } from './i18n.js';

/** @typedef {{key: string, id: string, title?: string, channel?: string, duration?: number, thumbnail?: string, start?: number, resume?: number, plays?: number, status?: string, local?: boolean, provider?: string, album?: string, youtube_live?: boolean}} Item */
/** @typedef {{key: string, name: string, items: Item[]}} Playlist */
/** @typedef {{kind: 'audio'|'video', height: number, fps: number, bytes: number, codec: string}} CachedMedia */
/** @typedef {{label:string, client:string, at:number, change_id:string}} Change */
/** @typedef {{current?: string|null, repeat: 'off'|'one'|'all', repeats: number, repeat_limit: number, reshuffle: boolean}} Playback */
/** @typedef {{timestamp:number, quick:boolean, retained:boolean, recommended:'video'|'audio', max_height:number, fps:number, recommended_codec?:string|null, tests:object[]}} PlaybackTest */
/** @typedef {{revision?: number, queue?: Item[], current?: string|null, playlists?: Playlist[], active_playlist?:string, playback?:Record<string, Playback>, history?:{token:string, undo:Change[], redo:Change[]}, settings?: object, player?: object, device?: object, benchmark_history?:PlaybackTest[], benchmark_running?:boolean, benchmark_error?:string, cache?: object, cache_downloads?: Record<string, CachedMedia>, tools?: object, message?: string, imports?: object[], segments?: object[], undo_skip?: boolean, remote?: string, version?: string, hostname?: string|null, local_hostname?: string|null, base_url?: string, address?: string}} Snapshot */
/** @typedef {{id: string, name: string, address: string}} Client */
/** @typedef {{id: number, at: number, client: Client, text: string, error: boolean, change_id?: string}} ActivityEntry */
/** @typedef {{snapshot: Snapshot, connection: 'connecting'|'live'|'offline', receivedAt: number, clients: Client[], selfId: string|null, activity: ActivityEntry[]}} ControllerState */

// Commands also originate outside App (for example previews and ratings).
let selfClientId = null;

/** @param {{op: string, [field: string]: unknown}} body */
export async function command(body, signal) {
  const response = await fetch('./api/command', {
    method: 'POST',
    cache: 'no-store',
    headers: {
      'Content-Type': 'application/json',
      ...(selfClientId && { 'X-LineUp-Client': selfClientId }),
    },
    body: JSON.stringify(body),
    signal,
  });
  const data = await response.json().catch(() => null);
  if (!response.ok || !data?.ok) {
    throw new Error(data?.error ? message(data.error) : t('LineUp could not complete the request (HTTP {status}).', { status: response.status }));
  }
  return data;
}

let latestMediaIntent;
let sendingMediaIntent = false;

export async function preloadMedia(fields) {
  // Order hints from this tab and skip intermediate selections. Commands
  // acknowledge scheduling, not media I/O, and Play never waits on them.
  latestMediaIntent = fields;
  if (sendingMediaIntent) return;
  sendingMediaIntent = true;
  while (latestMediaIntent) {
    const next = latestMediaIntent;
    latestMediaIntent = null;
    try {
      await command({ op: 'preload', ...next });
    } catch {
      // Playback reports its own errors; a speculative hint is optional.
    }
  }
  sendingMediaIntent = false;
}

export function isPhotoId(value) {
  return typeof value === 'string' && /^[a-f\d]{8}(?:-[a-f\d]{4}){3}-[a-f\d]{12}$/i.test(value);
}

export function photoImageUrl(album, id, preview = false) {
  if (isPhotoId(album) && isPhotoId(id)) return `./api/photos/image/${album}/${id}${preview ? '?preview=true' : ''}`;
}

export async function photoRequest(path, body, signal) {
  const response = await fetch(`./api/photos/${path}`, {
    cache: 'no-store',
    redirect: 'error',
    signal,
    ...(body !== undefined && {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        ...(selfClientId && { 'X-LineUp-Client': selfClientId }),
      },
      body: JSON.stringify(body),
    }),
  });
  const result = await response.json().catch(() => null);
  if (!response.ok || result?.ok === false || result == null) {
    throw new Error(result?.error ? message(result.error) : t('LineUp could not complete the photo request (HTTP {status}).', { status: response.status }));
  }
  return result;
}

export function usePhotoQuery(path, enabled, version) {
  const [result, setResult] = useState(null);
  const [generation, setGeneration] = useState(0);
  useEffect(() => {
    if (!enabled) return;
    const controller = new AbortController();
    const update = (fields) => {
      if (!controller.signal.aborted) setResult((previous) => ({
        data: previous?.path === path && previous.version === version ? previous.data : null,
        path, version, generation, ...fields,
      }));
    };
    photoRequest(path, undefined, controller.signal).then(
      (data) => update({ data }),
      (error) => update({ error: error.message }),
    );
    return () => controller.abort();
  }, [path, enabled, version, generation]);
  const current = result?.path === path && result.version === version;
  const settled = current && result.generation === generation;
  return {
    data: current ? result.data : null,
    error: settled ? result.error : null,
    loading: enabled && !settled,
    refresh: () => setGeneration((value) => value + 1),
  };
}

export async function captureScreen(signal, preview = false) {
  const response = await fetch('./api/screen', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: preview ? '{"preview":true}' : '{}',
    cache: 'no-store',
    signal,
  }).catch(() => { throw new Error(t('Could not reach LineUp for the TV capture. Try Refresh.')); });
  if (!response.ok) {
    const data = await response.json().catch(() => null);
    const detail = typeof data?.error === 'string' && data.error.trim();
    const text = detail ? message(detail) : response.status === 503
      ? t('TV capture is not ready. Check that the player is running.')
      : t('LineUp could not capture the TV (HTTP {status}).', { status: response.status });
    const retryAfter = Number(response.headers.get('Retry-After'));
    if (preview && response.status === 503 && Number.isFinite(retryAfter) && retryAfter > 0) {
      return { retryAfter: retryAfter * 1000, message: text };
    }
    throw new Error(text);
  }

  const type = response.headers.get('Content-Type')?.split(';', 1)[0].trim().toLowerCase();
  const extension = type === 'image/jpeg' ? 'jpg' : type === 'image/png' ? 'png' : null;
  if (!extension) throw new Error(t('LineUp did not return a TV image.'));
  const blob = await response.blob().catch(() => { throw new Error(t('Could not download the TV image. Try Refresh.')); });
  if (!blob.size) throw new Error(t('LineUp returned an empty TV image. Try Refresh.'));
  return { blob, extension };
}

export function exportUrl(format, key) {
  const query = new URLSearchParams({ format });
  if (key) query.set('key', key);
  return `./api/export?${query}`;
}

/** @param {'clip'|'playlist'} target @param {string} key @param {'audio'} [mode] */
export function downloadUrl(target, key, mode) {
  const query = new URLSearchParams({ [target]: key });
  if (mode) query.set('mode', mode);
  return `./api/download?${query}`;
}

/** @param {Item|undefined} item */
export function isLiveItem(item) {
  return item?.provider === 'live' || item?.youtube_live === true;
}

/** @param {Item|undefined} item @param {Snapshot['cache_downloads']} downloads */
export function cachedMediaFor(item, downloads) {
  return item && !item.local && item.provider !== 'immich' && !isLiveItem(item)
    && downloads && Object.hasOwn(downloads, item.id) ? downloads[item.id] : undefined;
}

// Each delta lists every surviving playlist in display order. Only changed
// clips travel over the wire; null points to the queue in this same patch.
function mergePlaylists(previous, delta, queue) {
  if (!Array.isArray(delta)) return null;
  const byKey = new Map(previous.map((list) => [list.key, list]));
  const lists = [];
  for (const list of delta) {
    if (typeof list?.key !== 'string' || !list.key || typeof list.name !== 'string') return null;
    const old = byKey.get(list.key);
    const items = list.items === null ? queue : list.items ?? old?.items;
    if (!Array.isArray(items)) return null;
    lists.push(old?.items === items && old.name === list.name ? old : { ...list, items });
  }
  return lists;
}

const EVENT_STALE_MS = 40_000; // More than two server heartbeat intervals.
const EVENT_RETRY_MS = 500;

/** @param {(update: (previous: ControllerState) => ControllerState) => void} setState */
export function subscribeController(setState) {
  let source = null;
  let timer;
  let lastFrameAt = 0;
  let retryDelay = EVENT_RETRY_MS;

  function close() {
    clearTimeout(timer);
    source?.close();
    source = null;
    selfClientId = null;
  }

  function reconnect(delay = retryDelay) {
    close();
    setState((previous) => ({ ...previous, connection: 'offline', clients: [], selfId: null }));
    timer = setTimeout(connect, delay);
    retryDelay = Math.min(retryDelay * 2, 10_000);
  }

  // Wall time also advances during device sleep, unlike performance.now() on
  // some platforms. Only playback interpolation uses the performance clock.
  function silence(now = Date.now()) {
    const age = now - lastFrameAt;
    return age < 0 ? Infinity : age;
  }

  function watch() {
    const remaining = EVENT_STALE_MS - silence();
    if (remaining <= 0) reconnect();
    else timer = setTimeout(watch, remaining);
  }

  function connect() {
    clearTimeout(timer);
    const events = new EventSource('./api/events?lists=1');
    source = events;
    let version = null;
    let playlists = [];
    lastFrameAt = Date.now();
    timer = setTimeout(watch, EVENT_STALE_MS);

    function listen(name, receive) {
      events.addEventListener(name, (event) => {
        if (source !== events) return;
        const now = Date.now();
        // A suspended page can get queued messages before its wake handlers.
        if (silence(now) >= EVENT_STALE_MS) reconnect(0);
        else if (receive(event) && version !== null) lastFrameAt = now;
      });
    }

    function accept(event, patch) {
      const id = event.lastEventId;
      const separator = patch ? id.indexOf(':') : -1;
      const next = id.slice(separator + 1);
      const number = Number(next);
      if (!Number.isSafeInteger(number) || number < 0 || String(number) !== next
          || (patch && (version === null || separator !== version.length || !id.startsWith(version)))
          || (version !== null && number <= Number(version))) return reconnect();
      const value = decode(event);
      if (!value || typeof value !== 'object' || Array.isArray(value)) return reconnect();
      if (Object.hasOwn(value, 'playlist_delta')) {
        if (!patch) return reconnect();
        value.playlists = mergePlaylists(playlists, value.playlist_delta, value.queue);
        delete value.playlist_delta;
      }
      if (!patch || Object.hasOwn(value, 'playlists')) {
        if (value.playlists !== undefined && !Array.isArray(value.playlists)) return reconnect();
        playlists = value.playlists ?? [];
      }

      version = next;
      retryDelay = EVENT_RETRY_MS;
      const receivedAt = !patch || Object.hasOwn(value, 'player') ? performance.now() : null;
      setState((previous) => ({
        ...previous,
        snapshot: patch ? { ...previous.snapshot, ...value } : value,
        receivedAt: receivedAt ?? previous.receivedAt,
        connection: 'live',
      }));
      return true;
    }

    listen('message', (event) => accept(event, false));
    listen('patch', (event) => accept(event, true));
    listen('heartbeat', (event) => event.data === version || reconnect());
    listen('self', (event) => {
      const selfId = decode(event);
      if (typeof selfId !== 'string') return false;
      selfClientId = selfId;
      setState((previous) => ({ ...previous, selfId }));
      return true;
    });
    for (const name of ['clients', 'activity']) listen(name, (event) => {
      const value = decode(event);
      if (!Array.isArray(value)) return false;
      setState((previous) => ({ ...previous, [name]: value }));
      return true;
    });
    // EventSource does not always retry errors (for example HTTP 429). Own the
    // retry so a dead stream never strands a controller with its old snapshot.
    listen('error', () => reconnect());
  }

  function resume() {
    if (document.visibilityState !== 'visible') return;
    if (!source) connect();
    else if (silence() >= EVENT_STALE_MS) reconnect(0);
  }

  function show(event) { if (event.persisted) resume(); }
  function online() {
    // The old TCP stream can remain half-open when the network comes back.
    if (source) reconnect(0);
    else connect();
  }

  connect();
  document.addEventListener('visibilitychange', resume);
  window.addEventListener('pageshow', show);
  window.addEventListener('online', online);
  return () => {
    close();
    document.removeEventListener('visibilitychange', resume);
    window.removeEventListener('pageshow', show);
    window.removeEventListener('online', online);
  };
}

function decode(event) {
  try { return JSON.parse(event.data); } catch { return null; }
}

/** @returns {ControllerState} */
export function useController() {
  const [state, setState] = useState(/** @type {ControllerState} */ ({
    snapshot: {}, connection: 'connecting', receivedAt: 0, clients: [], selfId: null, activity: [],
  }));
  useEffect(() => subscribeController(setState), []);
  const ready = state.connection === 'live' && state.snapshot.device?.android !== true && state.snapshot.tools?.status === 'ready';
  useEffect(() => {
    if (!ready) return;
    // Start the interpreter while the user is choosing a link. Never send
    // clipboard data or block playback on this optional optimization.
    function prepare() {
      if (document.visibilityState === 'visible') command({ op: 'prime' }).catch(() => {});
    }
    prepare();
    document.addEventListener('visibilitychange', prepare);
    return () => document.removeEventListener('visibilitychange', prepare);
  }, [ready]);
  return state;
}

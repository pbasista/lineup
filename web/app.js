import { html, render, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { command, isLiveItem, preloadMedia, useController } from './api.js';
import { Icon, IconButton, Notice, clientIdLabel } from './ui.js';
import { ActivityLog } from './activity.js';
import { Transport } from './playback.js';
import { hasPreviousClip } from './queue.js';
import { PlaybackHome } from './home.js';
import { usePlaylistBrowser } from './lists.js';
import { ScreenPreview, TvPowerButton, useScreenPreview } from './screen.js';
import { chooseLanguage, languages, locale, message as translateMessage, n, t } from './i18n.js';

const loadLibrary = () => import('./library.js');
const loadPhotos = () => import('./photos.js');
const loadSettings = () => import('./settings.js');
const loadDiagnostics = () => import('./diagnostics.js');
const tabs = [
  ['playback', t('Playback'), 'play'], ['playlists', t('Playlists'), 'library'], ['photos', t('Photos'), 'photo'], ['tv', t('TV screen'), 'screen'],
  ['hardware', t('Hardware'), 'chip'], ['settings', t('Settings'), 'settings'], ['clients', t('Clients'), 'clients'],
];
const statusCopy = { connecting: t('Connecting'), live: t('Connected'), offline: t('Reconnecting') };
const repository = 'https://github.com/pbasista/lineup';
const localhost = /(?:^|\.)localhost(?:\.localdomain)?$/i;
const genericModel = /^(?:unknown(?: unknown)?|generic|android|linux|default string|system product name|to be filled by o\.e\.m\.?)$/i;
const themeKey = 'lineup.browser-theme';
const browserThemes = {
  system: { label: t('System'), icon: 'system', next: 'light' },
  light: { label: t('Light'), icon: 'sun', next: 'dark' },
  dark: { label: t('Dark'), icon: 'moon', next: 'system' },
};
const empty = [];

function hostnameOf(value) {
  return value?.trim().replace(/\.$/, '') || '';
}

function isDnsName(name) {
  return name.length <= 253 && !localhost.test(name) && /[a-z]/i.test(name)
    && /^(?:[a-z\d](?:[a-z\d-]{0,61}[a-z\d])?\.)*[a-z\d](?:[a-z\d-]{0,61}[a-z\d])?$/i.test(name);
}

const browserHost = hostnameOf(location.hostname);
const browserDns = browserHost.includes('.') && isDnsName(browserHost) ? browserHost : '';

function controllerUrl(value) {
  if (!value) return null;
  try {
    const url = new URL(value);
    return url.protocol === 'http:' || url.protocol === 'https:' ? url : null;
  } catch {
    return null;
  }
}

function Brand({ snapshot: { version, hostname, local_hostname, address, base_url, device } }) {
  const { name, model, arch, description } = device ?? {};
  const { instance, title } = useMemo(() => {
    const serverName = hostnameOf(hostname);
    const localName = hostnameOf(local_hostname);
    const url = controllerUrl(base_url);
    const advertisedHost = hostnameOf(url?.hostname);
    // A bare server name matching the local hostname is only a local fallback.
    const serverDns = isDnsName(serverName) && (serverName.includes('.') || serverName.toLowerCase() !== localName.toLowerCase())
      ? serverName : isDnsName(advertisedHost) ? advertisedHost : '';
    const dns = serverDns || browserDns;
    const local = localName || (serverName !== serverDns ? serverName : '');
    const friendly = name?.trim();
    const hardware = model?.trim() || '';
    const namedHardware = genericModel.test(hardware) || hardware === `Linux ${arch}` ? '' : hardware;
    const endpoint = url ?? location;
    const addressWithPort = address || `${hostnameOf(endpoint.hostname)}:${endpoint.port || (endpoint.protocol === 'https:' ? '443' : '80')}`;
    const instance = dns || (!localhost.test(local) && local) || friendly || namedHardware
      || (address ? address.slice(0, address.lastIndexOf(':')) : advertisedHost || browserHost);
    const seen = new Set();
    const lines = [];
    for (const [label, value] of [
      [t('Device'), dns], [t('On the device'), local], [t('Friendly name'), friendly],
      [t('Hardware'), description?.trim()], [t('Hardware'), hardware], [t('Controller address'), addressWithPort],
    ]) {
      if (!value) continue;
      const key = value.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      lines.push(`${label}: ${value}`);
    }
    return { instance, title: lines.join('\n') };
  }, [hostname, local_hostname, address, base_url, name, model, arch, description]);

  useLayoutEffect(() => {
    const controller = t('LineUp — Playback controller');
    document.title = instance ? `${instance} · ${controller}` : controller;
  }, [instance]);

  return html`<div class="brand">
    <img src="./lineup.svg" width="36" height="36" alt="" />
    <div class="brand-copy">
      <h1><a href=${repository} target="_blank" rel="noreferrer">LineUp</a></h1>
      ${version && html`<a class="brand-version" href=${`${repository}/releases/tag/v${encodeURIComponent(version)}`} target="_blank" rel="noreferrer" title=${`LineUp v${version} · GitHub`}>v${version}</a>`}
    </div>
    <div class="brand-instance" title=${title}>
      <${Icon} name="screen" /><bdi>${instance}</bdi>
    </div>
  </div>`;
}

function LazyView({ load, ...props }) {
  const [view, setView] = useState(null);
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let mounted = true;
    load().then((module) => {
      if (mounted) setView({ component: module.default });
    }).catch(() => {
      if (mounted) setView({ error: true });
    });
    return () => { mounted = false; };
  }, [load, attempt]);
  if (view?.component) return html`<${view.component} ...${props} />`;
  if (view?.error) return html`<div class="card view-status"><p>${t('Could not load this view.')}</p><button type="button" onClick=${() => { setView(null); setAttempt(attempt + 1); }}>${t('Retry')}</button></div>`;
  return html`<p class="view-status muted" role="status">${t('Loading view…')}</p>`;
}

function tabFromLocation() {
  const id = location.hash.slice(1);
  return tabs.some(([tab]) => tab === id) ? id : 'playback';
}

function Tabs({ active, navigate }) {
  useLayoutEffect(() => {
    document.getElementById(`tab-${active}`).scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }, [active]);
  function onKeyDown(event) {
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    const index = tabs.findIndex(([id]) => id === active);
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? tabs.length - 1
      : event.key === 'ArrowLeft' ? (index + tabs.length - 1) % tabs.length
      : event.key === 'ArrowRight' ? (index + 1) % tabs.length : null;
    if (next === null) return;
    event.preventDefault();
    const [id] = tabs[next];
    navigate(id);
    document.getElementById(`tab-${id}`).focus();
  }
  return html`<nav class="tab-rail" aria-label=${t('Controller sections')}><div class="tabs" role="tablist" aria-label=${t('Controller sections')} onKeyDown=${onKeyDown}>
    ${tabs.map(([id, label, icon]) => html`<button key=${id} id=${`tab-${id}`} class="tab" type="button" role="tab" aria-selected=${active === id} aria-controls=${`panel-${id}`} tabIndex=${active === id ? 0 : -1} onClick=${() => navigate(id)}>
      <${Icon} name=${icon} /><span>${label}</span>
    </button>`)}
  </div></nav>`;
}

function Clients({ clients, selfId, connection }) {
  const live = connection === 'live';
  const count = clients.length;
  return html`<div class="view-stack">
    <header class="view-heading"><div><h2>${t('Connected clients')}</h2><p>${t('Each browser tab appears separately. All tabs control the same player without signing in.')}</p></div><span class="view-icon"><${Icon} name="clients" /></span></header>
    <section class="card clients-card" aria-label=${t('Connected browsers')}>
      <header class="panel-heading"><h3 role="status">${live ? n('{count} open tab', '{count} open tabs', count) : t('Waiting for LineUp')}</h3></header>
      ${live && count ? html`<ul class="clients-list">${clients.map(({ id, name, address }) => html`<li key=${id}>
        <span class="client-icon"><${Icon} name="browser" /></span><div class="client-copy"><strong>${name}</strong><span>${clientIdLabel(id, address)}</span></div>${id === selfId && html`<span class="tag tag-accent">${t('This tab')}</span>`}
      </li>`)}</ul>` : html`<div class="empty-state"><${Icon} name="clients" /><p>${live ? t('No browsers reported yet.') : t('The live list will return when LineUp reconnects.')}</p></div>`}
    </section>
  </div>`;
}

function ControllerLanguage() {
  const title = t('Controller language: {language}', { language: languages[locale] });
  return html`<label class="controller-language" title=${title}>
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" aria-hidden="true">
      <circle cx="12" cy="12" r="10" /><ellipse cx="12" cy="12" rx="4.3" ry="10" /><path d="M2 12h20" />
    </svg>
    <span aria-hidden="true">${locale.toUpperCase()}</span>
    <select aria-label=${t('Controller language')} value=${locale} onChange=${event => chooseLanguage(event.currentTarget.value)}>
      ${Object.entries(languages).map(([code, name]) => html`<option value=${code} lang=${code}>${name}</option>`)}
    </select>
  </label>`;
}

function browserTheme(value) {
  return value === 'dark' || value === 'light' ? value : 'system';
}

function useBrowserTheme() {
  const [theme, setTheme] = useState(() => {
    try { return browserTheme(localStorage.getItem(themeKey)); } catch { return 'system'; }
  });
  useLayoutEffect(() => {
    if (theme === 'system') delete document.documentElement.dataset.theme;
    else document.documentElement.dataset.theme = theme;
  }, [theme]);
  useEffect(() => {
    function sync(event) {
      if (event.key === themeKey || event.key === null) setTheme(browserTheme(event.newValue));
    }
    window.addEventListener('storage', sync);
    return () => window.removeEventListener('storage', sync);
  }, []);
  const update = useCallback((value) => {
    setTheme(value);
    try {
      if (value === 'system') localStorage.removeItem(themeKey);
      else localStorage.setItem(themeKey, value);
    } catch { /* The preference still applies in this tab. */ }
  }, []);
  return [theme, update];
}

function useKeyboardViewport() {
  useEffect(() => {
    const viewport = window.visualViewport;
    if (!viewport) return;
    const root = document.documentElement;
    const editable = 'textarea, input:is([type="text"], [type="password"], [type="number"], [type="url"], :not([type]))';
    let fullHeight = viewport.height;
    let width = viewport.width;
    let frame;
    function update() {
      const focused = document.activeElement?.matches(editable);
      const unzoomed = Math.abs(viewport.scale - 1) < 0.01;
      if (unzoomed && (width !== viewport.width || !focused)) {
        width = viewport.width;
        fullHeight = viewport.height;
      }
      // Some mobile browsers resize only the visual viewport when typing.
      const open = focused && unzoomed && Math.max(fullHeight, window.innerHeight) - viewport.height > 100;
      root.classList.toggle('keyboard-open', open);
      if (open) root.style.setProperty('--keyboard-height', `${viewport.height}px`);
    }
    function onViewportChange() {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(update);
    }
    viewport.addEventListener('resize', onViewportChange);
    document.addEventListener('focusin', onViewportChange);
    document.addEventListener('focusout', onViewportChange);
    return () => {
      cancelAnimationFrame(frame);
      viewport.removeEventListener('resize', onViewportChange);
      document.removeEventListener('focusin', onViewportChange);
      document.removeEventListener('focusout', onViewportChange);
      root.classList.remove('keyboard-open');
      root.style.removeProperty('--keyboard-height');
    };
  }, []);
}

function App() {
  useKeyboardViewport();
  const { snapshot, connection, receivedAt, clients, selfId, activity } = useController();
  const [theme, setTheme] = useBrowserTheme();
  const { label: currentTheme, icon: themeIcon, next: nextTheme } = browserThemes[theme];
  const [notice, setNotice] = useState(null);
  const [preferStatus, setPreferStatus] = useState(false);
  const [settledNotice, setSettledNotice] = useState(null);
  const [feedback, setFeedback] = useState(empty);
  const feedbackId = useRef(0);
  const [activityOpen, setActivityOpen] = useState(false);
  const [active, setActive] = useState(tabFromLocation);
  const browser = usePlaylistBrowser(snapshot, active, connection === 'live');
  const playlistKey = browser.playlist?.key;
  const [captureRequest, setCaptureRequest] = useState(0);
  const [photoSetupRequest, setPhotoSetupRequest] = useState(0);
  const [visited] = useState(() => new Set(['playback']));
  visited.add(active);
  useEffect(() => {
    const sync = () => setActive(tabFromLocation());
    window.addEventListener('hashchange', sync);
    return () => window.removeEventListener('hashchange', sync);
  }, []);
  const navigate = useCallback((id) => {
    if (tabFromLocation() !== id) {
      history.pushState(null, '', `#${id}`);
      if (id === 'playlists' && connection === 'live' && playlistKey) preloadMedia({ playlist: playlistKey });
    }
    setActive(id);
  }, [playlistKey, connection]);
  const showPlayback = useCallback(() => navigate('playback'), [navigate]);
  const showPlaylists = useCallback(() => navigate('playlists'), [navigate]);
  const showPhotos = () => { navigate('photos'); document.getElementById('tab-photos').focus(); };
  const showPhotoSettings = () => { setPhotoSetupRequest((request) => request + 1); navigate('settings'); };
  const showTV = () => { navigate('tv'); document.getElementById('tab-tv').focus(); };
  const showDiagnostics = () => { navigate('hardware'); document.getElementById('tab-hardware').focus(); };
  const showClients = () => { navigate('clients'); document.getElementById('tab-clients').focus(); };
  const captureTV = () => { setCaptureRequest((request) => request + 1); showTV(); };
  const closeActivity = useCallback((returnFocus) => {
    setActivityOpen(false);
    if (returnFocus) document.getElementById('activity-toggle').focus();
  }, []);
  const showNotice = useCallback((entry) => {
    setNotice(entry);
    setPreferStatus(false);
  }, []);
  const latest = activity.at(-1);
  useLayoutEffect(() => {
    if (latest) showNotice({ ...latest, text: translateMessage(latest.text) });
  }, [latest?.id, latest?.at, showNotice]);
  const notify = useCallback((text, { error = false } = {}) => {
    const entry = { key: `browser:${++feedbackId.current}`, at: Date.now(), client: t('This browser'), text, error };
    setFeedback((previous) => [...previous.slice(-79), entry]);
    showNotice(entry);
  }, [showNotice]);
  const run = useCallback(async (op, fields = {}, { success, quiet } = {}) => {
    try {
      const result = await command({ op, ...fields });
      if (success) showNotice({ text: success });
      return result;
    } catch (error) {
      if (quiet) throw error;
      notify(error.message, { error: true });
      return null;
    }
  }, [notify, showNotice]);
  const changes = snapshot.history;
  const connected = connection === 'live';
  const android = snapshot.device?.android === true;
  const tvPower = connected && !android ? snapshot.tv?.power ?? 'unavailable' : 'unavailable';
  const [pendingPower, setPendingPower] = useState(null);
  const power = {
    state: pendingPower === tvPower ? (tvPower === 'on' ? 'sleeping' : 'waking') : tvPower,
    locked: pendingPower !== null,
    async request(action) {
      if (pendingPower !== null) return;
      setPendingPower(tvPower);
      try {
        await run('tv_power', { action });
      } finally {
        setPendingPower(null);
      }
    },
  };
  const liveHistory = useRef(null);
  const pendingHistory = useRef(null);
  const [historyBusy, setHistoryBusy] = useState(false);
  useLayoutEffect(() => {
    liveHistory.current = connected ? changes : null;
    const pending = pendingHistory.current;
    if (pending?.settled && liveHistory.current?.token !== pending.token) {
      pendingHistory.current = null;
      setHistoryBusy(false);
    }
  }, [connected, changes]);
  const changeHistory = useCallback(async (op, steps, token) => {
    const history = liveHistory.current;
    if (!history || pendingHistory.current) return;
    if (token !== history.token) {
      notify(t('History changed. Review the timeline and try again.'), { error: true });
      return;
    }
    if (steps > (history[op]?.length ?? 0)) return;
    const pending = { token, settled: false };
    pendingHistory.current = pending;
    setHistoryBusy(true);
    const result = await run(op, { token, steps }, {
      success: op === 'undo' ? n('{count} change undone.', '{count} changes undone.', steps)
        : n('{count} change redone.', '{count} changes redone.', steps),
    });
    // The response can arrive before events with the replacement token.
    // Keep the accepted token locked until the timeline catches up.
    pending.settled = true;
    if (!result || liveHistory.current?.token !== token) {
      pendingHistory.current = null;
      setHistoryBusy(false);
    }
  }, [notify, run]);
  useEffect(() => {
    function shortcut(event) {
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.isComposing || event.defaultPrevented ||
          event.target.isContentEditable || event.target.closest('textarea, select, input:not([type="range"]):not([type="checkbox"])')) return;
      const key = event.key.toLowerCase();
      const op = key === 'z' && !event.shiftKey ? 'undo' : key === 'y' || key === 'z' ? 'redo' : null;
      const history = liveHistory.current;
      if (!op || !history?.[op]?.length) return;
      event.preventDefault();
      if (!event.repeat) changeHistory(op, 1, history.token);
    }
    document.addEventListener('keydown', shortcut);
    return () => document.removeEventListener('keydown', shortcut);
  }, [changeHistory]);
  useEffect(() => {
    if (!notice || notice.error) return;
    const timer = setTimeout(() => setSettledNotice(notice), 4200);
    return () => clearTimeout(timer);
  }, [notice]);
  const { queue = empty, current, player = {}, settings, device, tools, message, benchmark_running, benchmark_error, presentation } = snapshot;
  const item = useMemo(() => queue.find(({ key }) => key === current), [queue, current]);
  const repeat = snapshot.playback?.[snapshot.active_playlist]?.repeat;
  const canGoBack = useMemo(() => hasPreviousClip(queue, current, repeat), [queue, current, repeat]);
  const clientLabel = connected
    ? n('{count} connected client. Open Clients', '{count} connected clients. Open Clients', clients.length)
    : t('{status}. Open Clients', { status: statusCopy[connection] });
  const screen = useScreenPreview(connected, device?.display, active === 'playback' || active === 'tv', captureRequest, snapshot);
  const toolsError = !android && tools?.status === 'error' && t('YouTube setup failed. See Hardware for details.');
  const inlineError = active === 'playback' && player.status === 'error' && !(item?.provider === 'live' && player.live_still);
  const powerError = !android && snapshot.tv?.power_error;
  const status = toolsError || (!inlineError && !benchmark_running && message !== benchmark_error
    && message !== device?.reason && message !== powerError && translateMessage(message))
    || (!android && tools?.status === 'missing' ? t('Preparing YouTube playback') : '');
  useLayoutEffect(() => { setPreferStatus(!!status); }, [status]);
  const headerNotice = powerError ? { error: true, text: t('Failed: {error}', { error: translateMessage(powerError) }) }
    : preferStatus && status ? null : notice;
  function view(id) {
    switch (id) {
      case 'playback': return html`<${PlaybackHome} ...${{ browser, snapshot, run, notify, screen, showTV, showPhotos, showPlaylists, showPlayback }}
        active=${active === 'playback'} disabledGlobalPaste=${['playlists', 'photos', 'settings'].includes(active)} />`;
      case 'playlists': return html`<${LazyView} load=${loadLibrary} ...${{ browser, snapshot, run, notify, connected }} active=${active === 'playlists'} />`;
      case 'photos': return html`<${LazyView} load=${loadPhotos} ...${{ snapshot, run, notify, connected, showPhotoSettings, showTV, showPlaylists }} active=${active === 'photos'} />`;
      case 'tv': return html`<${ScreenPreview} ...${{ screen, run, power }} active=${active === 'tv'} tvTheme=${settings?.tv_theme} />`;
      case 'hardware': return html`<${LazyView} load=${loadDiagnostics} ...${{ snapshot, run, captureTV, connected }}
        screenAvailable=${screen.canCapture} youtubeLive=${item?.youtube_live === true} />`;
      case 'settings': return html`<${LazyView} load=${loadSettings} ...${{ snapshot, run, notify, connected, showDiagnostics, theme, setTheme, photoSetupRequest }}
        active=${active === 'settings'} youtubeLive=${item?.youtube_live === true} />`;
      case 'clients': return html`<${Clients} ...${{ clients, selfId, connection }} />`;
    }
  }
  return html`
    <header class="topbar"><div class="topbar-inner">
      <${Brand} snapshot=${snapshot} />
      <${Transport} ...${{ item, player, settings, receivedAt, run, connected, showPhotos, presentation, canGoBack }} queueLength=${queue.length} segments=${snapshot.segments} />
      <div class="topbar-end">
        ${snapshot.undo_skip && item && item.provider !== 'immich' && !isLiveItem(item) && !presentation?.active && html`<${IconButton} icon="undo" className="skip-button" label=${t('Undo SponsorBlock skip')} onClick=${() => run('undo_skip')} />`}
        ${tvPower !== 'unavailable' && html`<${TvPowerButton} power=${power} />`}
        <${ControllerLanguage} />
        <${IconButton} icon=${themeIcon} className="theme-cycle" label=${t('Browser theme: {current}. Switch to {next}', { current: currentTheme, next: browserThemes[nextTheme].label })} onClick=${() => setTheme(nextTheme)} />
        <span class="sr-only" role="status">${statusCopy[connection]}</span>
        <button type="button" class=${`connection connection-${connection} clients-link`} aria-label=${clientLabel} aria-controls="panel-clients" title=${clientLabel} onClick=${showClients}>
          <${Icon} name="clients" />${connected ? clients.length : html`<span class="clients-label">${statusCopy[connection]}</span>`}
        </button>
      </div>
    </div>
      <div class="section-rail">
        <${Tabs} active=${active} navigate=${navigate} />
        <${Notice} notice=${headerNotice} status=${status} recent=${!!headerNotice && !headerNotice.error && settledNotice !== headerNotice}
          open=${activityOpen} toggle=${() => setActivityOpen((open) => !open)} />
      </div>
    </header>
    <${ActivityLog} ...${{ entries: activity, feedback, selfId, connection, status, changes, historyBusy, changeHistory }}
      open=${activityOpen} close=${closeActivity} showDiagnostics=${() => { closeActivity(false); showDiagnostics(); }} />
    <main class="workspace">
      ${tabs.map(([id]) => html`<section key=${id} id=${`panel-${id}`} class=${`tab-panel ${id}-panel`} role="tabpanel" aria-labelledby=${`tab-${id}`} hidden=${active !== id} tabIndex="0">
        ${visited.has(id) && view(id)}
      </section>`)}
    </main>`;
}

render(html`<${App} />`, document.getElementById('root'));

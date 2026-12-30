import { html, useCallback, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { captureScreen } from './api.js';
import { androidDisplayFacts, displayHelp } from './capability.js';
import { Details, Icon, IconButton } from './ui.js';
import { languages, locale, t } from './i18n.js';

const interval = 10000;
const captureTimeout = 16000;
// Longer than the gap between slow key repeats, so the TV gets a chance
// to paint the final cursor without readback between presses.
const settle = 650;
const pauseKey = 'lineup.tv-preview-paused';
const arrowKeys = { ArrowUp: 'up', ArrowDown: 'down', ArrowLeft: 'left', ArrowRight: 'right' };

function loadPaused() {
  try { return localStorage.getItem(pauseKey) === 'true'; } catch { return false; }
}

export function useScreenPreview(connected, display, active, requested, snapshot) {
  const [visible, setVisible] = useState(() => !document.hidden);
  const [inView, setInView] = useState(false);
  const [visibleFrames] = useState(() => new Set());
  const reportFrameVisibility = useCallback((element, visible) => {
    if (visible) visibleFrames.add(element);
    else visibleFrames.delete(element);
    setInView(visibleFrames.size > 0);
  }, [visibleFrames]);
  const [paused, setPaused] = useState(loadPaused);
  const [frame, setFrame] = useState(null);
  const [progress, setProgress] = useState(null);
  const latest = useRef(null);
  const scheduler = useRef(null);
  const prevRequest = useRef(requested);
  const navigating = useRef(false);
  const { tv, settings, player, current, presentation, device, benchmark_running: testing } = snapshot;
  const android = device?.android === true;
  const mode = snapshot.mode ?? settings?.mode;
  const showingPhotos = presentation?.active === true;
  const source = showingPhotos ? presentation.id : current;
  const scope = useMemo(() => android ? { showingPhotos, source, mode } : null, [android, showingPhotos, source, mode]);
  const stillAt = player?.live_still ? player.still_at : null;
  const loading = player?.status === 'loading' || (android && player?.loading === true) || presentation?.loading === true;
  const powerState = !android && tv?.power;
  const unavailable = !connected ? t('Waiting for LineUp')
    : !android && device?.mpv_available === false ? t('Install mpv on the LineUp device')
    : !android && testing ? t('Preview paused during playback tests')
    : powerState === 'standby' ? t('TV in standby')
    : powerState === 'waking' ? t('Waiting for the TV to wake')
    : powerState === 'sleeping' ? t('TV entering standby')
    : display === false ? t('No display detected')
    : display !== true ? t('Checking for a display') : '';
  const automatic = useRef(false);
  automatic.current = !paused && !loading && (!android || inView || !('IntersectionObserver' in window));
  const canCapture = visible && !unavailable;
  const enabled = canCapture && active;

  function releaseFrame() {
    if (!latest.current) return;
    URL.revokeObjectURL(latest.current.url);
    latest.current = null;
  }
  useLayoutEffect(() => {
    const syncVisibility = () => setVisible(!document.hidden);
    const syncPaused = (event) => {
      if (event.key === pauseKey || event.key === null) setPaused(loadPaused());
    };
    document.addEventListener('visibilitychange', syncVisibility);
    window.addEventListener('storage', syncPaused);
    syncVisibility();
    return () => {
      document.removeEventListener('visibilitychange', syncVisibility);
      window.removeEventListener('storage', syncPaused);
      releaseFrame();
    };
  }, []);

  useLayoutEffect(() => {
    if (latest.current && latest.current.scope !== scope) {
      releaseFrame();
      setFrame(null);
    }
    setProgress(null);
    if (!enabled) return;
    let next;
    let interaction;
    let inFlight;
    let pendingPreview = false;
    let pendingExplicit;

    function clearInteraction() {
      clearTimeout(interaction);
      interaction = null;
      pendingPreview = false;
    }

    function tick(delay = interval) {
      clearTimeout(next);
      if (!automatic.current) return;
      next = setTimeout(() => {
        if (navigating.current || interaction != null) tick();
        else if (!inFlight) capture('preview');
      }, delay);
    }

    function settleSoon(delay, retried = false) {
      clearInteraction();
      if (!automatic.current || navigating.current) return;
      interaction = setTimeout(() => {
        interaction = null;
        capture('preview', retried);
      }, delay);
    }

    async function capture(kind, retried = false) {
      if (document.hidden) return;
      const preview = kind === 'preview';
      if (preview && (!automatic.current || navigating.current || interaction != null)) return;
      if (inFlight) {
        if (preview) pendingPreview = true;
        else if (pendingExplicit !== 'save') pendingExplicit = kind;
        return;
      }
      clearTimeout(next);
      if (!preview) pendingPreview = false;
      const started = performance.now();
      const controller = new AbortController();
      const request = { controller, timeout: setTimeout(() => {
        controller.abort();
        finish(t('TV capture timed out. Try Refresh.'));
      }, captureTimeout) };
      inFlight = request;
      setProgress({ busy: true });

      function finish(error, retryAfter) {
        if (inFlight !== request) return;
        clearTimeout(request.timeout);
        inFlight = null;
        if (document.hidden) return;
        const settled = automatic.current && !navigating.current && interaction == null && !pendingPreview;
        const reportError = error && (!retryAfter || (retried && settled && !pendingExplicit));
        setProgress(reportError ? { error } : null);
        tick(error ? interval : Math.max(0, interval - (performance.now() - started)));
        if (pendingExplicit) {
          const kind = pendingExplicit;
          pendingExplicit = null;
          capture(kind);
        } else if (pendingPreview) {
          pendingPreview = false;
          capture('preview');
        } else if (retryAfter && !retried && settled) {
          settleSoon(retryAfter, true);
        }
      }

      try {
        const { blob, extension, retryAfter, message } = await captureScreen(controller.signal, preview);
        if (retryAfter) {
          finish(message, retryAfter);
          return;
        }
        if (inFlight === request && !document.hidden
            && (!preview || (automatic.current && !navigating.current && interaction == null && !pendingPreview))) {
          const captured = {
            url: URL.createObjectURL(blob),
            filename: `lineup-tv.${extension}`,
            time: new Date().toLocaleTimeString(locale, { hour: 'numeric', minute: '2-digit', second: '2-digit' }),
            full: !preview || android,
            scope,
          };
          releaseFrame();
          latest.current = captured;
          setFrame(captured);
          if (kind === 'save') {
            const link = document.createElement('a');
            link.href = captured.url;
            link.download = captured.filename;
            link.click();
          }
        }
        finish();
      } catch (error) {
        finish(error.message);
      }
    }

    tick();
    scheduler.current = {
      capture,
      clearInteraction,
      settle: settleSoon,
    };
    return () => {
      scheduler.current = null;
      clearTimeout(next);
      clearInteraction();
      if (inFlight) {
        clearTimeout(inFlight.timeout);
        inFlight.controller.abort();
        inFlight = null;
      }
    };
  }, [enabled, scope]);

  // Only the trailing edge of navigation or source loading needs a frame.
  // Wait for the TV to paint it, without moving or dropping any key presses.
  useLayoutEffect(() => {
    if (prevRequest.current === requested) scheduler.current?.settle(settle);
  }, [enabled, paused, loading, inView, scope, tv?.control, tv?.focus, tv?.scene_focus, tv?.playlist_focus, tv?.playlist_name,
    tv?.interacting, powerState, tv?.power_error, settings?.tv_theme, settings?.tv_language, current, player?.status === 'paused', stillAt]);

  useLayoutEffect(() => {
    if (!enabled || prevRequest.current === requested) return;
    prevRequest.current = requested;
    scheduler.current?.capture('full');
  }, [enabled, requested]);

  function togglePaused() {
    const next = !paused;
    setPaused(next);
    try { localStorage.setItem(pauseKey, String(next)); } catch { /* Storage may be disabled. */ }
  }

  function imageFailed(captured) {
    if (latest.current !== captured) return;
    releaseFrame();
    setFrame(null);
    setProgress((current) => ({ ...current, error: t('The captured TV image could not be displayed.') }));
  }

  return {
    connected, display, device, player, android, powerState, visible, paused, loading, unavailable, canCapture, reportFrameVisibility,
    frame: frame?.scope === scope ? frame : null, busy: Boolean(progress?.busy),
    language: settings?.tv_language ?? 'en',
    error: progress?.error, togglePaused, imageFailed,
    refresh: () => scheduler.current?.capture('full'),
    save: () => scheduler.current?.capture('save'),
    beginNavigation() {
      navigating.current = true;
      scheduler.current?.clearInteraction();
    },
    endNavigation(changed) {
      navigating.current = false;
      if (changed) scheduler.current?.settle(settle);
    },
  };
}

export function usePreviewStage({ android, display, reportFrameVisibility }) {
  const stage = useRef(null);
  useLayoutEffect(() => {
    const element = stage.current;
    if (!android || !element || !('IntersectionObserver' in window)) return;
    const observer = new IntersectionObserver(([entry]) => reportFrameVisibility(element, entry.isIntersecting));
    observer.observe(element);
    return () => {
      observer.disconnect();
      reportFrameVisibility(element, false);
    };
  }, [android, display, reportFrameVisibility]);
  return stage;
}

export function previewArtworkHint(tunneled) {
  return tunneled ? t('Tunneled video appears as artwork in the preview.') : t('Artwork may replace video that cannot be captured.');
}

function ScreenFrame({ screen }) {
  const { frame, busy, canCapture, imageFailed } = screen;
  const stage = usePreviewStage(screen);
  return html`<div class="screen-frame" ref=${stage}>
    ${frame
      ? html`<img key=${frame.url} src=${frame.url} alt=${t('Last captured LineUp screen')} onError=${() => imageFailed(frame)} />`
      : html`<p class="screen-placeholder"><${Icon} name="screen" />${busy ? t('Capturing the screen…') : canCapture ? t('No image captured yet') : t('Preview unavailable')}</p>`}
  </div>`;
}

function ScreenStatus({ screen, compact }) {
  const { display, device, player, android, connected, visible, paused, loading, unavailable, frame, busy, error, canCapture } = screen;
  const lastFrame = frame && t('Last image at {time}.', { time: frame.time });
  const status = unavailable ? (!android && connected && display === false ? displayHelp(device) : `${unavailable}.`)
    : !visible ? t('Automatic updates pause while this browser tab is hidden.')
    : busy ? t('Refreshing the preview…')
    : paused ? t('Automatic updates are paused. You can still refresh manually.')
    : loading ? t('Automatic updates wait for playback to finish loading.')
    : error ? t('LineUp will try again automatically.')
    : compact && lastFrame ? lastFrame
    : t('Updates about every 10 seconds. This is not a video stream.');
  const desktop = device?.output === 'wayland' || device?.output === 'x11';
  return html`<div class="screen-status">
    <p class="muted">${status}</p>
    ${lastFrame && status !== lastFrame && html`<p class="muted">${lastFrame}</p>`}
    ${android && display === true && html`<p class="muted">${previewArtworkHint(player?.tunnel)}</p>`}
    ${canCapture && error && html`<p class="test-error" role="status">${error}</p>
      <p class="muted">${desktop ? t('There may be no LineUp window to capture while idle or playing audio. Start a video, then refresh.')
        : t('Make sure the display is on and showing LineUp, then refresh.')}</p>`}
  </div>`;
}

function TvTheme({ screen, run, tvTheme }) {
  const light = tvTheme === 'light';
  const next = light ? 'dark' : 'light';
  const label = light ? t('TV theme: Light. Switch TV to dark theme') : t('TV theme: Dark. Switch TV to light theme');
  function toggle() {
    return run('settings', { patch: { tv_theme: next } });
  }
  return html`<${IconButton} icon=${light ? 'sun' : 'moon'} label=${label} disabled=${!screen.connected} onClick=${toggle} />`;
}

function ScreenActions({ screen, run, tvTheme }) {
  return html`<div class="actions">
    <${TvTheme} ...${{ screen, run, tvTheme }} />
    <label class="tv-language">${t('TV language')}
      <select value=${screen.language} disabled=${!screen.connected}
        onChange=${event => run('settings', { patch: { tv_language: event.currentTarget.value } })}>
        ${Object.entries(languages).map(([code, name]) => html`<option value=${code} lang=${code}>${name}</option>`)}
      </select>
    </label>
    <button type="button" disabled=${!screen.canCapture || screen.busy} onClick=${screen.refresh}><${Icon} name="refresh" />${t('Refresh')}</button>
    <button type="button" onClick=${screen.togglePaused}><${Icon} name=${screen.paused ? 'play' : 'pause'} />${screen.paused ? t('Resume automatic updates') : t('Pause automatic updates')}</button>
    ${screen.frame?.full
      ? html`<a class="button" href=${screen.frame.url} download=${screen.frame.filename}><${Icon} name="download" />${t('Save image')}</a>`
      : screen.frame && html`<button type="button" disabled=${!screen.canCapture || screen.busy} onClick=${screen.save}><${Icon} name="download" />${t('Save image')}</button>`}
  </div>`;
}

const powerControl = {
  on: { icon: 'power', label: t('Put TV in standby'), action: 'standby' },
  standby: { icon: 'screenWake', label: t('Wake TV'), action: 'wake' },
  sleeping: { icon: 'power', label: t('Putting TV in standby…') },
  waking: { icon: 'screenWake', label: t('Waking TV…') },
  unavailable: { icon: 'powerOff', label: t('TV power unavailable') },
};

export function TvPowerButton({ power }) {
  const { state, locked, request } = power;
  const { icon, label, action } = powerControl[state];
  const disabled = locked || !action;
  return html`<${IconButton} className="tv-power" icon=${icon} label=${label} data-power=${state}
    aria-disabled=${disabled ? 'true' : undefined} onClick=${disabled ? undefined : () => request(action)} />`;
}

function Remote({ screen, run, active, power }) {
  const queued = useRef(null);
  const visible = useRef(active);
  const captureNeeded = useRef(false);
  useLayoutEffect(() => {
    visible.current = active;
    return () => {
      visible.current = false;
      captureNeeded.current = false;
      if (queued.current) screen.endNavigation(false);
    };
  }, [active]);
  function press(key) {
    if (!screen.connected) return;
    screen.beginNavigation();
    const request = (queued.current ?? Promise.resolve()).then(() => run('remote', { key })).then((result) => {
      if (result && visible.current) captureNeeded.current = true;
      if (queued.current !== request) return;
      queued.current = null;
      if (visible.current) screen.endNavigation(captureNeeded.current);
      captureNeeded.current = false;
    });
    queued.current = request;
  }
  return html`<section class="card remote-card" aria-labelledby="remote-control-title">
    <header class="panel-heading"><div><p class="eyebrow">${t('TV controls')}</p><h3 id="remote-control-title">${t('Browser remote')}</h3></div>${!screen.android && html`<${TvPowerButton} power=${power} />`}</header>
    <div class="remote-controls" onKeyDown=${(event) => {
      if (event.altKey || event.ctrlKey || event.metaKey) return;
      const key = arrowKeys[event.key];
      if (key) { event.preventDefault(); press(key); }
    }}>
      <div class="dpad" role="group" aria-label=${t('Directional pad')}>
        <${IconButton} className="dpad-up" icon="up" label=${t('Up')} disabled=${!screen.connected} onClick=${() => press('up')} />
        <${IconButton} className="dpad-left" icon="left" label=${t('Left')} disabled=${!screen.connected} onClick=${() => press('left')} />
        <button type="button" class="dpad-ok" aria-label=${t('OK, select')} title=${t('OK, select')} disabled=${!screen.connected} onClick=${() => press('ok')}>OK</button>
        <${IconButton} className="dpad-right" icon="right" label=${t('Right')} disabled=${!screen.connected} onClick=${() => press('right')} />
        <${IconButton} className="dpad-down" icon="down" label=${t('Down')} disabled=${!screen.connected} onClick=${() => press('down')} />
      </div>
      <div class="actions remote-actions"><button type="button" disabled=${!screen.connected} onClick=${() => press('back')}><${Icon} name="back" />${t('Back')}</button><button type="button" disabled=${!screen.connected} onClick=${() => press('menu')}><${Icon} name="menu" />${t('Menu')}</button></div>
    </div>
    ${screen.connected && html`<div class="remote-help muted">
      ${screen.display === false && screen.powerState !== 'standby'
        ? html`<p>${t('No display detected.')} <a href="#playback">${t('Control audio in Playback')}</a></p>`
        : html`<p>${t('Focus a remote button to use your keyboard arrows. OK selects and Back closes.')}</p>`}
      ${!screen.android && power.state === 'unavailable' && screen.display === true && html`<p>${t('Standby and wake need HDMI-CEC. The browser remote does not.')}</p>`}
      ${screen.display === true && html`<details><summary>${t('TV navigation')}</summary><p>${t('← and → move through playback controls. ↑ opens Scenes in audio mode; ↓ opens the play order. From the play order, → opens Playlists and ← returns.')}</p></details>`}
    </div>`}
  </section>`;
}

export function ScreenPreview({ screen, open, run, active, tvTheme, power }) {
  if (open) return html`<section class="card screen-overview" aria-labelledby="screen-overview-title">
    <${ScreenFrame} screen=${screen} />
    <div class="screen-overview-copy"><p class="eyebrow">${t('On the device')}</p><h2 id="screen-overview-title">${t('TV preview')}</h2><${ScreenStatus} screen=${screen} compact=${true} />
      <div class="actions">
        <${IconButton} icon="expand" label=${t('Open TV screen and remote')} onClick=${open} />
        <${TvTheme} ...${{ screen, run, tvTheme }} />
      </div>
    </div>
  </section>`;
  return html`<div class="tv-workspace">
    <header class="view-heading"><div><p class="eyebrow">${t('On the device')}</p><h2>${t('TV screen')}</h2><p>${screen.android
      ? t('Preview LineUp on this Android TV, not the entire TV screen.')
      : t('Preview LineUp’s TV or desktop window, not the entire desktop.')}</p></div><span class="view-icon"><${Icon} name="screen" /></span></header>
    <div class="tv-layout">
      <section class="card screen-preview" aria-label=${t('TV capture')}><${ScreenFrame} screen=${screen} /></section>
      <${Remote} ...${{ screen, run, active, power }} />
      <section class="card screen-controls" aria-label=${t('Capture controls')}>
        <${ScreenStatus} screen=${screen} />
        <${ScreenActions} ...${{ screen, run, tvTheme }} />
        ${screen.android && html`<${Details} rows=${androidDisplayFacts(screen.device, screen.player)} />`}
      </section>
    </div>
  </div>`;
}

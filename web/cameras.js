import { html, useEffect, useLayoutEffect, useRef, useState } from './vendor/preact-htm.module.js';
import { command } from './api.js';
import { locale, message, n, t } from './i18n.js';
import { Icon, IconButton } from './ui.js';

const profileProblem = t('No usable profiles. Check the address, enable ONVIF on the camera, and verify any viewer credentials.');
const addProblem = t('Could not confirm this camera clip was added. Check the list before trying again.');
const number = new Intl.NumberFormat(locale);
const profileNumber = new Intl.NumberFormat(locale, { useGrouping: false, maximumSignificantDigits: 21 });
const jpegPreview = /^data:image\/jpeg;base64,[A-Za-z0-9+/]+={0,2}$/;

function privateAddress(value) {
  const parts = value.trim().split('.');
  if (parts.length !== 4 || parts.some((part) => !/^(?:0|[1-9]\d{0,2})$/.test(part) || +part > 255)) return;
  const [a, b] = parts.map(Number);
  if (a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168)) return parts.join('.');
}

function profileLabel({ width, height, fps, recommended }, index) {
  const name = t('Profile {number}', { number: number.format(index + 1) });
  const dimensions = `${profileNumber.format(width)} × ${profileNumber.format(height)}`;
  const rate = fps == null ? '' : ` · ${t('{fps} fps', { fps: profileNumber.format(fps) })}`;
  return `${name} · ${dimensions}${rate}${recommended ? ` · ${t('Recommended')}` : ''}`;
}

function CameraRow({ row, busy, toggle, update }) {
  const { host, name, model, manufacturer, saved, discovered, manual, selected, added, profiles, profile, preview, draft, problem } = row;
  const label = name || model || host;
  const detail = [host, manufacturer, model].filter((part) => part && part !== label).join(' · ');
  return html`<li class="camera-row" data-camera-host=${host}>
    <label class="camera-choice">
      <input type="checkbox" aria-label=${label === host ? t('Select camera {host}', { host }) : t('Select camera {name} ({host})', { name: label, host })}
        checked=${Boolean(selected)} disabled=${Boolean(busy || added)} onChange=${(event) => toggle(row, event.currentTarget.checked)} />
      <span class="camera-identity"><strong dir="auto">${label}</strong>${detail && html`<small dir="auto">${detail}</small>`}</span>
      <span class="camera-badges">
        ${discovered && html`<span class="tag camera-found" title=${t('Found by ONVIF multicast')}>${t('Discovered')}</span>`}
        ${saved && html`<span class="tag" title=${t('Address from an existing LineUp stream')}>${t('Saved IP')}</span>`}
        ${!discovered && !saved && html`<span class="tag">${manual ? t('Manual IP') : t('Previous result')}</span>`}
        ${added && html`<span class="tag camera-found"><${Icon} name="check" />${t('Added')}</span>`}
      </span>
    </label>
    ${selected && profiles && html`<div class="camera-review">
      ${preview && html`<img class="camera-preview" src=${preview} width="128" height="72" alt=${t('Snapshot from camera {host}', { host })} />`}
      <div class="camera-fields">
        <label><span>${t('Stream profile')}</span><select aria-label=${t('Stream profile for {host}', { host })} disabled=${Boolean(busy)} value=${String(profile)}
          onChange=${(event) => update(host, { profile: Number(event.currentTarget.value) })}>
          ${profiles.map((entry, index) => html`<option value=${String(index)}>${profileLabel(entry, index)}</option>`)}
        </select></label>
        <label><span>${t('Camera name')}</span><input type="text" aria-label=${t('Camera name for {host}', { host })} dir="auto" maxlength="120" disabled=${Boolean(busy)}
          value=${draft} placeholder=${label} onInput=${(event) => update(host, { draft: event.currentTarget.value })} /></label>
      </div>
    </div>`}
    ${selected && problem && html`<p class="camera-problem" role="status">${problem}</p>`}
  </li>`;
}

export function CameraPicker({ id, target, destinationName, run, notify, onAdded, close }) {
  const [rows, setRows] = useState(() => new Map());
  const [busy, setBusy] = useState('');
  const [scanProblem, setScanProblem] = useState('');
  const [addressProblem, setAddressProblem] = useState('');
  const title = useRef(null);
  const username = useRef(null);
  const password = useRef(null);
  const address = useRef(null);
  const operation = useRef(null);
  // Only the add command consumes profile URLs. Keep them out of rendered state.
  const urls = useRef(new Map());
  const cameras = [...rows.values()];
  const selected = cameras.filter((row) => row.selected);
  const unready = selected.filter((row) => !row.profiles);
  const ready = selected.filter((row) => row.profiles);

  function begin(action) {
    if (operation.current) return;
    const request = new AbortController();
    operation.current = request;
    setBusy(action);
    return request;
  }

  function finish(request) {
    if (request.signal.aborted) return;
    operation.current = null;
    setBusy('');
  }

  function update(host, fields) {
    setRows((current) => new Map(current).set(host, { ...current.get(host), ...fields }));
  }

  function clearCredentials() {
    username.current.value = '';
    password.current.value = '';
  }

  function toggle(row, checked) {
    if (checked) update(row.host, { selected: true });
    else {
      urls.current.delete(row.host);
      if (selected.length === 1) clearCredentials();
      update(row.host, { selected: false, profiles: null, profile: null, preview: null, draft: null, problem: '' });
    }
  }

  async function discover() {
    const request = begin('scan');
    if (!request) return;
    setScanProblem('');
    try {
      const { cameras, warning } = await command({ op: 'camera_discover' }, request.signal);
      if (request.signal.aborted) return;
      if (warning) setScanProblem(message(warning));
      setRows((current) => {
        const found = new Map();
        for (const { host, name, model, manufacturer, saved, discovered } of cameras) {
          const previous = current.get(host);
          found.set(host, { ...previous, host, saved, discovered, name: name || previous?.name,
            model: model || previous?.model, manufacturer: manufacturer || previous?.manufacturer });
        }
        for (const [host, row] of current) {
          if (!found.has(host) && (row.manual || row.selected || row.added)) found.set(host, { ...row, discovered: false, saved: false });
        }
        return found;
      });
    } catch {
      if (!request.signal.aborted) setScanProblem(t('LAN discovery is unavailable. You can try again or enter a camera IP directly.'));
    } finally {
      finish(request);
    }
  }

  useLayoutEffect(() => {
    title.current.focus();
    return () => {
      operation.current?.abort();
      urls.current.clear();
    };
  }, []);
  useEffect(() => { discover(); }, []);

  function addAddress(event) {
    event.preventDefault();
    if (operation.current) return;
    const host = privateAddress(address.current.value);
    if (!host) {
      setAddressProblem(t('Enter one private IPv4 address, without a port or URL.'));
      address.current.focus();
      return;
    }
    if (rows.get(host)?.added) {
      setAddressProblem(t('This camera was already added from this chooser.'));
      return;
    }
    update(host, { host, manual: true, selected: true });
    address.current.value = '';
    setAddressProblem('');
  }

  async function loadProfiles(event) {
    event.preventDefault();
    if (!unready.length) return;
    const request = begin('profiles');
    if (!request) return;
    const credentials = { username: username.current.value, password: password.current.value };
    clearCredentials();
    for (const { host } of unready) update(host, { problem: '' });
    // Bound ONVIF and snapshot requests while still loading independent cameras concurrently.
    let next = 0;
    async function loadNext() {
      while (next < unready.length && !request.signal.aborted) {
        const row = unready[next++];
        const { host } = row;
        try {
          const result = await command({ op: 'camera_profiles', host, ...credentials }, request.signal);
          if (request.signal.aborted) return;
          if (!result.profiles.length) {
            update(host, { problem: profileProblem });
            continue;
          }
          const profiles = result.profiles.map(({ width, height, fps, recommended }) => ({ width, height, fps, recommended }));
          const name = result.name || row.name || result.model || row.model || host;
          urls.current.set(host, result.profiles.map(({ url }) => url));
          update(host, { name, manufacturer: result.manufacturer || row.manufacturer, model: result.model || row.model, profiles,
            profile: Math.max(0, profiles.findIndex(({ recommended }) => recommended)), draft: name.slice(0, 120),
            preview: jpegPreview.test(result.preview) ? result.preview : null });
        } catch {
          if (!request.signal.aborted) update(host, { problem: profileProblem });
        }
      }
    }
    await Promise.all(Array.from({ length: Math.min(unready.length, 2) }, loadNext));
    finish(request);
  }

  async function addSelected() {
    if (!ready.length) return;
    const request = begin('add');
    if (!request) return;
    let added = 0, failed = 0, firstKey;
    for (const { host } of ready) update(host, { problem: '' });
    for (const { host, profile, draft } of ready) {
      if (request.signal.aborted) break;
      const url = urls.current.get(host)[profile];
      try {
        const result = await run('add', { target, position: 'end', playlist: false, url, name: draft.trim() }, { quiet: true });
        added++;
        firstKey ??= result.key;
        urls.current.delete(host);
        if (!request.signal.aborted) update(host, { selected: false, added: true, profiles: null, profile: null, preview: null, draft: null });
      } catch {
        failed++;
        if (!request.signal.aborted) update(host, { problem: addProblem });
      }
    }
    finish(request);
    const summary = added && n('Added {count} camera clip to {destination}.', 'Added {count} camera clips to {destination}.', added, { destination: destinationName });
    if (failed) {
      const failure = failed === 1 ? addProblem : n(
        'Could not confirm {count} camera clip was added. Check the list before trying again.',
        'Could not confirm {count} camera clips were added. Check the list before trying again.', failed);
      notify(added ? `${summary} ${failure}` : failure, { error: true });
    } else if (added) notify(summary);
    if (firstKey) onAdded?.(target, firstKey);
  }

  return html`<section class="camera-picker" id=${id} aria-labelledby=${`${id}-title`} onKeyDown=${(event) => {
    if (event.key === 'Escape' && !event.isComposing && !event.defaultPrevented) { event.preventDefault(); close(); }
  }}>
    <header class="camera-head">
      <span class="camera-icon"><${Icon} name="live" /></span>
      <div><h3 id=${`${id}-title`} ref=${title} tabIndex="-1">${t('Choose cameras')}</h3><p>${t('Find ONVIF cameras and add their live streams as clips.')}</p></div>
      <${IconButton} icon="close" label=${t('Close camera chooser')} onClick=${close} />
    </header>
    <div class="camera-body">
      <div class="camera-scan">
        <p role="status">${busy === 'scan' ? t('Discovering cameras on the LAN…') : scanProblem || (cameras.length
          ? t('Select cameras to look up. Saved IPs may be on another subnet.') : t('No cameras found on this LAN.'))}</p>
        <button type="button" class="camera-rescan" disabled=${Boolean(busy)} onClick=${discover}><${Icon} name="refresh" />${t('Scan again')}</button>
      </div>
      ${cameras.length > 0 && html`<ul class="camera-list" aria-label=${t('Available cameras')}>
        ${cameras.map((row) => html`<${CameraRow} key=${row.host} ...${{ row, busy, toggle, update }} />`)}
      </ul>`}
      <form class="camera-address" onSubmit=${addAddress}>
        <label><span>${t('Camera IP address')}</span><input type="text" ref=${address} placeholder=${t('Private IPv4 address')} maxlength="15" autocomplete="off" inputmode="url"
          autocapitalize="off" spellcheck=${false} disabled=${Boolean(busy)} aria-invalid=${Boolean(addressProblem)}
          aria-describedby=${`${id}-ip-hint`} onInput=${() => setAddressProblem('')} /></label>
        <button type="submit" disabled=${Boolean(busy)}><${Icon} name="plus" />${t('Select IP')}</button>
        <small id=${`${id}-ip-hint`}>${t("Enter a known IP if discovery can't cross your router. Selecting an IP does not contact the camera.")}</small>
        ${addressProblem && html`<p class="camera-problem" role="status">${addressProblem}</p>`}
      </form>
      <form class="camera-credentials" autocomplete="off" onSubmit=${loadProfiles}>
        <div><h4>${t('Viewer credentials')} <small>${t('viewer credentials|(optional)')}</small></h4><p>${t('Use a read-only account. Only selected cameras receive these details. Anyone with controller access can view or export passwords for streams you add.')}</p></div>
        <div class="camera-fields">
          <label><span>${t('Viewer username')}</span><input type="text" ref=${username} autocomplete="off" autocapitalize="off" spellcheck=${false} disabled=${Boolean(busy || !unready.length)} /></label>
          <label><span>${t('Viewer password')}</span><input type="password" ref=${password} autocomplete="new-password" disabled=${Boolean(busy || !unready.length)} /></label>
        </div>
        <button type="submit" class="camera-load" disabled=${Boolean(busy || !unready.length)}><${Icon} name="search" />
          ${busy === 'profiles' ? t('Loading profiles…') : unready.length ? t('Load profiles for {count} selected', { count: number.format(unready.length) }) : t('Load profiles')}</button>
      </form>
    </div>
    <footer class="camera-footer">
      <div role="status"><strong dir="auto">${t('Add to {destination}', { destination: destinationName })}</strong><small>${t('{count} ready', { count: number.format(ready.length) })}${unready.length ? ` · ${n('{count} needs profiles', '{count} need profiles', unready.length)}` : ''}</small></div>
      <button type="button" class="primary camera-add" disabled=${Boolean(busy || !ready.length)} onClick=${addSelected}><${Icon} name="listPlus" />
        ${busy === 'add' ? t('Adding clips…') : ready.length ? n('Add {count} clip', 'Add {count} clips', ready.length) : t('Add clips')}</button>
    </footer>
  </section>`;
}

import { html, useEffect, useRef, useState } from './vendor/preact-htm.module.js';
import { photoRequest, usePhotoQuery } from './api.js';
import { ConfirmAction } from './confirm.js';
import { Icon } from './ui.js';
import { locale, message, t } from './i18n.js';

const empty = [];
const states = { online: t('Connected'), offline: t('Immich offline'), denied: t('Access denied'), unknown: t('Not checked') };
const number = new Intl.NumberFormat(locale).format;
const keyHelp = t('Use a dedicated API key with {albumRead}, {assetRead}, and {assetView} from an Immich account with access only to media you want to share.', {
  albumRead: 'album.read', assetRead: 'asset.read', assetView: 'asset.view',
}).split(/(album\.read|asset\.read|asset\.view)/);

function AlbumPermissions({ albums, allowed, update, disabled }) {
  const [filter, setFilter] = useState('');
  const query = filter.trim().toLocaleLowerCase(locale);
  const visible = query ? albums.filter(({ name }) => name?.toLocaleLowerCase(locale).includes(query)) : albums;
  return html`<fieldset class="photo-album-permissions stack" disabled=${disabled}>
    <legend>${t('Albums visible in LineUp')} <span class="count">${number(allowed.size)}</span></legend>
    <p class="muted">${t('Only checked albums can be browsed or played. You can leave all albums unchecked.')}</p>
    ${albums.length > 8 && html`<label class="field">${t('Filter albums')}<input type="search" value=${filter} onInput=${(event) => setFilter(event.currentTarget.value)} /></label>`}
    ${visible.length ? html`<div class="photo-album-checklist">${visible.map(({ id, name, count }) => html`
      <label class="switch" key=${id}>
        <input type="checkbox" checked=${allowed.has(id)} onChange=${(event) => {
          const next = new Set(allowed);
          if (event.currentTarget.checked) next.add(id); else next.delete(id);
          update(next);
        }} />
        <span dir="auto">${name || t('Untitled album')}</span>${Number.isFinite(count) && html`<span class="tag">${number(count)}</span>`}
      </label>`)}</div>` : html`<p class="muted">${query ? t('No matching albums.') : t('No albums were reported by this account.')}</p>`}
  </fieldset>`;
}

function ImmichForm({ config, connected, immich, notify, updated }) {
  const [url, setUrl] = useState(null);
  const [key, setKey] = useState('');
  const [tested, setTested] = useState(null);
  const [chosen, setChosen] = useState(null);
  const [busy, setBusy] = useState('');
  const [error, setError] = useState('');
  const [disconnect, setDisconnect] = useState(false);
  const [confirmSave, setConfirmSave] = useState(false);
  const testRequest = useRef(null);
  useEffect(() => () => testRequest.current?.abort(), []);
  const configured = config.configured;
  const address = (url ?? config.url ?? '').trim();
  const same = configured && address === config.url && !key.trim();
  const base = tested ?? (same ? config : null);
  const albums = base?.albums ?? empty;
  const allowed = chosen ?? new Set(base?.allowed ?? empty);
  const savedIds = config.allowed ?? empty;
  const changedAlbums = allowed.size !== savedIds.length || savedIds.some((id) => !allowed.has(id));
  const ready = Boolean(address && (same || key.trim()));
  const canSave = connected && !busy && (same ? changedAlbums : Boolean(tested));
  const replacing = configured && !same;
  const removing = same && savedIds.some((id) => !allowed.has(id));
  const caution = replacing ? t('If the server URL or API key changes, LineUp will remove the old cached media, saved presentations and Immich playback entries.')
    : removing ? t('LineUp will remove offline media for deselected albums and stop sharing them with controllers.') : '';
  const saveLabel = replacing ? t('Replace connection') : configured ? t('Save album access') : t('Connect Immich');
  const saveIcon = replacing ? 'replace' : 'save';
  const connection = immich?.connection ?? config.connection;

  function change(set, value) {
    set(value);
    setTested(null);
    setChosen(null);
    setDisconnect(false);
    setConfirmSave(false);
    setError('');
  }
  async function submit(action) {
    if (!connected || busy) return;
    if (action === 'save' && !canSave) return;
    setError('');
    setBusy(action);
    if (action === 'test') setTested(null);
    const request = action === 'test' ? new AbortController() : null;
    testRequest.current = request;
    try {
      const result = await photoRequest('config', action === 'disconnect' ? { action }
        : { action, url: address, key: key.trim(), allowed: [...allowed] }, request?.signal);
      if (request?.signal.aborted) return;
      if (action === 'test') {
        setTested(result);
        const selected = chosen ?? (same ? new Set(savedIds) : new Set());
        setChosen(new Set((result.albums ?? empty).map(({ id }) => id).filter((id) => selected.has(id))));
      } else {
        setUrl(null);
        setKey('');
        setChosen(null);
        setTested(null);
        setDisconnect(false);
        setConfirmSave(false);
        updated(result);
        notify(action === 'disconnect' ? t('Immich disconnected.') : t('Immich settings saved.'));
      }
    } catch (failure) {
      if (!request?.signal.aborted) setError(message(failure.message));
    } finally {
      testRequest.current = null;
      if (!request?.signal.aborted) setBusy('');
    }
  }

  return html`<div class="stack">
    ${configured && html`<div class="photo-status"><span class=${`tag${connection === 'online' ? ' tag-accent' : ' tag-warn'}`}>${states[connection] || t('Configured')}</span>
      ${config.version && html`<small>${t('Immich {version}', { version: config.version })}</small>`}<small dir="auto">${config.url}</small></div>`}
    <form class="stack" autoComplete="off" onSubmit=${(event) => {
      event.preventDefault();
      if (!canSave) return;
      if (caution) { setDisconnect(false); setConfirmSave(true); } else submit('save');
    }}>
      <div class="settings-grid">
        <label class="field">${t('Immich server URL')}<input type="url" required value=${url ?? config.url ?? ''} disabled=${Boolean(busy)}
          placeholder="https://immich.example.net" spellcheck="false" autocapitalize="none" onInput=${(event) => change(setUrl, event.currentTarget.value)} /></label>
        <label class="field">${t('Immich API key')}<input type="password" autoComplete="new-password" value=${key} disabled=${Boolean(busy)}
          placeholder=${configured ? t('Leave blank to keep the saved key') : t('Paste a dedicated API key')} onInput=${(event) => change(setKey, event.currentTarget.value)} /></label>
      </div>
      ${address.toLowerCase().startsWith('http:') && html`<p class="photo-message warning"><${Icon} name="alert" /><span>${t('LineUp will send the API key and request your photos over unencrypted HTTP to this Immich address. Use HTTPS if available.')}</span></p>`}
      <div class="actions">
        <button type="button" disabled=${!ready || !connected || Boolean(busy)} onClick=${() => { setConfirmSave(false); setDisconnect(false); submit('test'); }}><${Icon} name="link" />${busy === 'test' ? t('Testing…') : t('Test connection')}</button>
        ${tested && html`<span class="tag tag-accent" role="status">${tested.version ? t('Test passed · {version}', { version: tested.version }) : t('Test passed')}</span>`}
      </div>
      ${base && html`<${AlbumPermissions} key=${tested?.url ?? config.url} ...${{ albums, allowed }} update=${(next) => {
        setConfirmSave(false);
        setDisconnect(false);
        setChosen(next);
      }} disabled=${Boolean(busy)} />`}
      ${error && html`<p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${error}</span></p>`}
      <div class="actions">
        ${caution ? html`<${ConfirmAction} icon=${saveIcon} text=${t('{action}…', { action: saveLabel })} label=${saveLabel} armed=${confirmSave} busy=${busy === 'save'} disabled=${!canSave}
          action=${saveLabel} cancelLabel=${t('Cancel Immich changes')} onToggle=${() => { setDisconnect(false); setConfirmSave(!confirmSave); }} onConfirm=${() => submit('save')} />`
          : html`<button type="submit" class="primary" disabled=${!canSave}><${Icon} name=${saveIcon} />${busy === 'save' ? t('Saving…') : saveLabel}</button>`}
        ${configured && html`<${ConfirmAction} icon="close" text=${t('Disconnect…')} label=${t('Disconnect Immich')} armed=${disconnect} busy=${busy === 'disconnect'} disabled=${!connected || Boolean(busy)}
          action=${t('Disconnect Immich and remove its LineUp data')} cancelLabel=${t('Cancel Immich disconnection')} onToggle=${() => { setConfirmSave(false); setDisconnect(!disconnect); }} onConfirm=${() => submit('disconnect')} />`}
      </div>
      ${confirmSave && caution && html`<p class="photo-message warning"><${Icon} name="alert" /><span>${caution}</span></p>`}
      ${disconnect && html`<p class="photo-message warning"><${Icon} name="alert" /><span>${t('Disconnecting stops Immich playback and removes the API key, cached media and saved presentations from LineUp. It does not delete anything on Immich.')}</span></p>`}
    </form>
  </div>`;
}

export function ImmichSettings({ immich, connected, notify }) {
  const config = usePhotoQuery('config', connected);
  const [saved, setSaved] = useState(null);
  const current = saved ?? config.data;
  return html`<section class="settings-block stack" id="immich-settings" aria-labelledby="immich-title" tabIndex="-1">
    <div><h3 id="immich-title">${t('Immich photos & videos')}</h3><p class="muted">${keyHelp.map((part, index) => index % 2 ? html`<code>${part}</code>` : part)}</p></div>
    <p class="photo-message warning"><${Icon} name="alert" /><span><strong>${t('Use a trusted network.')}</strong> ${t('Anyone who can reach LineUp can view photos and change album access without signing in.')}${location.protocol === 'http:' && ` ${t('This browser sends the key to LineUp over unencrypted HTTP.')}`}</span></p>
    ${!connected && html`<p class="muted" role="status">${t('Waiting for LineUp to reconnect…')}</p>`}
    ${config.error && html`<div class="actions"><p class="photo-message error" role="alert"><${Icon} name="alert" /><span>${message(config.error)}</span></p><button type="button" disabled=${!connected} onClick=${config.refresh}>${t('Retry')}</button></div>`}
    ${current ? html`<${ImmichForm} config=${current} ...${{ connected, immich, notify }} updated=${setSaved} />`
      : config.loading && html`<p class="muted" role="status">${t('Loading Immich settings…')}</p>`}
  </section>`;
}

import { html, useLayoutEffect, useMemo, useRef, useState } from './vendor/preact-htm.module.js';
import { locale, message, n, t } from './i18n.js';
import { Icon, IconButton, clientIdLabel } from './ui.js';

const timestamp = new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'medium' });
const number = new Intl.NumberFormat(locale);
const ctrl = t('key|Ctrl');
const redoShortcuts = t('{first} or {second}', { first: `${ctrl}/⌘+${t('key|Shift')}+Z`, second: `${ctrl}+Y` });
const directions = [
  { op: 'undo', verb: t('Undo'), label: t('Undo last change ({shortcut})', { shortcut: `${ctrl}/⌘+Z` }), ariaShortcut: 'Control+Z Meta+Z' },
  { op: 'redo', verb: t('Redo'), label: t('Redo next change ({shortcut})', { shortcut: redoShortcuts }), ariaShortcut: 'Control+Shift+Z Meta+Shift+Z Control+Y' },
];

function timeline(entries, feedback, changes) {
  const rows = [];
  const edits = new Map();
  for (const op of ['redo', 'undo']) {
    const stack = changes?.[op];
    if (!stack) continue;
    for (let offset = 0; offset < stack.length; offset++) {
      // Redo is stored in application order, but these rows belong at their
      // original place in the newest-first timeline.
      const index = op === 'undo' ? offset : stack.length - offset - 1;
      const { at, client, label, change_id } = stack[index];
      const key = change_id == null ? `edit:${at}:${client}:${label}:${rows.length}` : `edit:${change_id}`;
      const row = { key, at, client, text: label, error: false, op, steps: index + 1 };
      rows.push(row);
      if (change_id != null) edits.set(change_id, row);
    }
  }
  for (let index = entries.length - 1; index >= 0; index--) {
    const { id, at, client, text, error, change_id } = entries[index];
    // Never infer identity from timestamps, actor labels or action text.
    const edit = edits.get(change_id);
    if (edit) {
      edit.client = client;
      // Seek and volume summaries carry both values, unlike journal text.
      if (!edit.text.includes(' → ')) edit.text = text;
    } else {
      rows.push({ key: change_id == null ? `event:${id}` : `edit:${change_id}`, at, client, text, error });
    }
  }
  for (const row of rows) row.displayText = message(row.text);
  for (let index = feedback.length - 1; index >= 0; index--) rows.push({ ...feedback[index] });
  // Format once per timeline update, not on every pointer or focus preview.
  for (const row of rows) {
    const date = new Date(row.at);
    row.dateTime = date.toISOString();
    row.time = timestamp.format(date);
  }
  return rows.sort((a, b) => b.at - a.at);
}

function clientName(client) {
  if (typeof client === 'string') {
    if (client === 'This browser') return t('This browser');
    if (client === 'TV remote') return t('TV remote');
    return client;
  }
  return client.id === 'cec' ? t('TV remote') : client.name;
}

function attribution(client, name, selfId) {
  if (typeof client === 'string') return html`<span class="activity-client"><strong>${name}</strong></span>`;
  const address = client.id === client.name && client.address === 'Remote control' ? t('Remote control') : client.address;
  return html`<span class="activity-client">
    <strong>${name}</strong>${client.id === selfId && html`<span class="tag tag-accent">${t('This browser')}</span>`}
    ${address && html`<span class="activity-client-detail muted">${clientIdLabel(client.id, address)}</span>`}
  </span>`;
}

function rangeLabel({ op, steps }) {
  if (steps === 1) return op === 'undo' ? t('Undo 1 change.') : t('Redo 1 change.');
  return op === 'undo'
    ? n('Undo {count} change · highlighted in the timeline.', 'Undo {count} changes · highlighted in the timeline.', steps)
    : n('Redo {count} change · highlighted in the timeline.', 'Redo {count} changes · highlighted in the timeline.', steps);
}

function changeLabel({ op, steps }, action, client) {
  if (steps === 1) return op === 'undo'
    ? t('Undo 1 change: {action} · {client}', { action, client })
    : t('Redo 1 change: {action} · {client}', { action, client });
  return op === 'undo'
    ? n('Undo {count} change through {action} · {client}', 'Undo {count} changes through {action} · {client}', steps, { action, client })
    : n('Redo {count} change through {action} · {client}', 'Redo {count} changes through {action} · {client}', steps, { action, client });
}

export function ActivityLog({ open, entries, feedback, selfId, connection, status, changes, historyBusy, changeHistory, close, showDiagnostics }) {
  const live = connection === 'live';
  const token = changes?.token;
  const ready = live && !!token && !historyBusy;
  const panel = useRef(null);
  const pressed = useRef(null);
  const [hovered, setHovered] = useState(null);
  const [focused, setFocused] = useState(null);
  const rows = useMemo(() => open ? timeline(entries, feedback, changes) : [], [open, entries, feedback, changes]);
  useLayoutEffect(() => {
    if (open) panel.current.focus();
    else {
      pressed.current = null;
      setHovered(null);
      setFocused(null);
    }
  }, [open]);
  useLayoutEffect(() => {
    if (!open) return;
    function escape(event) {
      if (event.key !== 'Escape' || event.defaultPrevented || event.isComposing) return;
      event.preventDefault();
      close(panel.current.contains(document.activeElement));
    }
    document.addEventListener('keydown', escape);
    return () => document.removeEventListener('keydown', escape);
  }, [open, close]);

  useLayoutEffect(() => {
    if (open && focused?.startsWith('edit:') && !rows.some((row) => row.key === focused && row.op) &&
        document.activeElement === document.body) {
      setFocused(null);
      panel.current.focus();
    }
  }, [open, focused, rows]);
  const activeKey = hovered ?? focused;
  const preview = ready && (directions.some(({ op }) => op === activeKey && changes?.[op]?.length)
    ? { op: activeKey, steps: 1 }
    : rows.find((row) => row.key === activeKey && row.op));
  function actionProps({ key, op, steps }, enabled = ready) {
    return {
      'aria-disabled': !enabled,
      onPointerEnter: (event) => { if (event.pointerType !== 'touch') setHovered(key); },
      onPointerLeave: () => setHovered((value) => value === key ? null : value),
      onFocus: (event) => {
        setFocused(key);
        if (event.currentTarget.matches(':focus-visible')) setHovered(null);
      },
      onBlur: () => setFocused((value) => value === key ? null : value),
      onPointerDown: (event) => { if (event.button === 0) pressed.current = { key, token }; },
      onPointerCancel: () => { pressed.current = null; },
      onKeyDown: (event) => { if (event.key === 'Enter' && event.repeat) event.preventDefault(); },
      onClick: (event) => {
        const start = pressed.current;
        pressed.current = null;
        if (enabled && (!event.detail || !start || start.key === key)) {
          changeHistory(op, steps, event.detail && start ? start.token : token);
        }
      },
    };
  }

  return html`<section class="activity-panel" id="activity-log" aria-labelledby="activity-heading" tabIndex="-1" ref=${panel} hidden=${!open}>
    ${open && html`<header class="activity-head">
      <h2 id="activity-heading">${t('Activity')}</h2>
      ${directions.map(({ op, verb, label, ariaShortcut }) => html`<button key=${op} type="button" class="history-quick" aria-label=${label} title=${label} aria-keyshortcuts=${ariaShortcut}
        ...${actionProps({ key: op, op, steps: 1 }, ready && !!changes?.[op]?.length)}><${Icon} name=${op} />${verb}</button>`)}
      <${IconButton} icon="close" label=${t('Close activity log')} onClick=${() => close(true)} />
    </header>
    <p class="history-hint" id="activity-range">${preview ? rangeLabel(preview)
      : historyBusy ? t('Updating shared history…')
      : !live ? t('Reconnect to undo or redo changes.')
      : t('Shared timeline. Undo includes newer edits; redo restores edits in order.')}</p>
    <div class="activity-body" tabIndex="0" role="region" aria-label=${t('Recent activity')} aria-describedby="activity-range">
      ${status && html`<div class="activity-service"><${Icon} name="alert" /><p>${message(status)}</p><button type="button" onClick=${showDiagnostics}>${t('Hardware')}</button></div>`}
      ${rows.length ? html`<ol class="activity-list">${rows.map((row) => {
        const { key, client, text, displayText = text, error, op, steps, dateTime, time } = row;
        const inRange = preview && op === preview.op && steps <= preview.steps;
        const name = clientName(client);
        const label = op && changeLabel(row, displayText, name);
        const contents = html`<span class="activity-action"><${Icon} name=${error ? 'alert' : 'check'} />
          <span>${error && !text.startsWith('Failed: ') && html`<span class="sr-only">${t('Failed:')} </span>`}${displayText}</span></span>
          ${attribution(client, name, selfId)}
          <time dateTime=${dateTime}>${time}</time>`;
        return html`<li key=${key} class=${`activity-entry${error ? ' error' : ''}${op === 'redo' ? ' undone' : ''}${inRange ? ' in-range' : ''}${inRange && preview.key === key ? ' range-target' : ''}`}>
          ${op ? html`<button type="button" class="activity-row history-change" aria-label=${label} title=${label} ...${actionProps(row)}>
            ${contents}<span class="history-label"><${Icon} name=${op} /><span>${op === 'undo'
              ? steps > 1 ? t('Undo {count}', { count: number.format(steps) }) : t('Undo')
              : steps > 1 ? t('Redo {count}', { count: number.format(steps) }) : t('Redo')}</span></span>
          </button>` : html`<div class="activity-row">${contents}</div>`}
        </li>`;
      })}</ol>` : html`<p class="activity-empty muted">${live ? t('No recent activity.') : t('Waiting for activity…')}</p>`}
    </div>`}
  </section>`;
}

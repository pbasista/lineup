// English is the source language. Only fetch the chosen catalog, before any
// module-level labels or Intl formatters are constructed. No server preference
// or Accept-Language negotiation: two controllers can use different languages.
export const languages = {
  en: 'English', fr: 'Français', es: 'Español', sk: 'Slovenčina', cs: 'Čeština',
  pl: 'Polski', uk: 'Українська', hu: 'Magyar', de: 'Deutsch',
};
const storageKey = 'lineup.browser-language';

function preference() {
  if (typeof document === 'undefined') return 'en';
  let code = new URL(location.href).searchParams.get('lang');
  try { code ??= localStorage.getItem(storageKey); } catch { /* Private browsing. */ }
  return Object.hasOwn(languages, code) ? code : 'en';
}

export function chooseLanguage(code) {
  if (!Object.hasOwn(languages, code)) return;
  const url = new URL(location.href);
  try {
    localStorage.setItem(storageKey, code);
    url.searchParams.delete('lang');
  } catch {
    url.searchParams.set('lang', code);
  }
  // Recreate locale-specific formatters and lazy views together, preserving
  // the current tab. This reloads only the controller, never the player.
  history.replaceState(history.state, '', url.href);
  location.reload();
}

export let locale = preference();
let catalog = Object.create(null);
if (locale !== 'en') {
  try {
    const response = await fetch(new URL(`./locales/${locale}.json`, import.meta.url));
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    catalog = Object.assign(Object.create(null), await response.json());
  } catch (error) {
    console.warn('LineUp: translation unavailable', error);
    locale = 'en';
  }
}
const english = key => key.slice(key.indexOf('|') + 1);
const format = (text, args) => text.replace(/\{(\w+)\}/g, (field, key) => args[key] ?? field);
export const mark = key => key;

export function translator(code, entries) {
  const plurals = new Intl.PluralRules(code);
  const numbers = new Intl.NumberFormat(code);
  return {
    t(key, args) {
      const text = entries[key] ?? english(key);
      return args ? format(text, args) : text;
    },
    n(one, other, count, args) {
      const pattern = entries[one]?.[plurals.select(count)] ?? english(count === 1 ? one : other);
      return format(pattern, { ...args, count: numbers.format(count) });
    },
  };
}

export const { t, n } = translator(locale, catalog);

// The journal and diagnostics are shared by all clients. Translate recognized
// system messages on display, never mutate snapshots or look up media names.
const listActions = [
  mark('Play {list}'), mark('Reorder {list}'), mark('Shuffle {list}'), mark('Clear {list}'),
  mark('Delete {list}'), mark('Rename {list}'), mark('Duplicate {list}'),
  mark('Add media to {list}'), mark('Remove clip from {list}'),
  mark('Change playback rules for {list}'), mark('Reset play count in {list}'), mark('Reset clip position in {list}'),
  mark('Add link to {list}'), mark('Add playlist to {list}'), mark('Add link next in {list}'),
  mark('Add playlist next in {list}'), mark('Play link in {list}'), mark('Play playlist in {list}'),
  mark('Create playlist: {list}'), mark('Import playlist: {list}'),
];
const listKeys = new Map(listActions.map(key => [key.slice(0, -6), key]));

// Quoted names belong to the user, even when they match a catalog key.
function journalList(value) {
  if (value === 'playlist') return t('[name unavailable]');
  return t('“{name}”', { name: value.slice(1, -1) });
}

function journal(text) {
  const rename = /^Rename (“.*”|playlist) to (“.*”)$/.exec(text);
  if (rename) return t('Rename {from} to {to}', { from: journalList(rename[1]), to: journalList(rename[2]) });
  const replace = /^Replace (“.*”|playlist) with (“.*”|playlist)$/.exec(text);
  if (replace) return t('Replace {target} with {source}', { target: journalList(replace[1]), source: journalList(replace[2]) });
  const enqueue = /^Queue (“.*”|playlist) in (“.*”|playlist)$/.exec(text);
  if (enqueue) return t('Queue {source} in {target}', { source: journalList(enqueue[1]), target: journalList(enqueue[2]) });
  const transfer = /^(Move|Copy) (\d+) clips? from (“.*”|playlist) to (“.*”|playlist)$/.exec(text);
  if (transfer) {
    const [, op, count, source, target] = transfer;
    const from = journalList(source), to = journalList(target);
    return op === 'Move'
      ? n('Move {count} clip from {from} to {to}', 'Move {count} clips from {from} to {to}', +count, { from, to })
      : n('Copy {count} clip from {from} to {to}', 'Copy {count} clips from {from} to {to}', +count, { from, to });
  }
  const change = /^(Remove|Insert) (\d+) clips? (?:from|in) (“.*”|playlist)$/.exec(text);
  if (change) return change[1] === 'Remove'
    ? n('Remove {count} clip from {list}', 'Remove {count} clips from {list}', +change[2], { list: journalList(change[3]) })
    : n('Insert {count} clip in {list}', 'Insert {count} clips in {list}', +change[2], { list: journalList(change[3]) });
  const item = /^([^“]+ )(“.*”|playlist)$/.exec(text);
  if (item && listKeys.has(item[1])) return t(listKeys.get(item[1]), { list: journalList(item[2]) });
  const undo = /^(Undo|Redo) (\d+) changes?$/.exec(text);
  if (undo) return undo[1] === 'Undo'
    ? n('Undo {count} change', 'Undo {count} changes', +undo[2])
    : n('Redo {count} change', 'Redo {count} changes', +undo[2]);
  const seek = /^(Seek|Volume) · ([\d:%]+ → [\d:%]+)$/.exec(text);
  if (seek) return `${t(seek[1])} · ${seek[2]}`;
  const imported = /^Import (\d+) playlists? \((\d+) clips?\)$/.exec(text);
  if (imported) return n('Import {count} playlist', 'Import {count} playlists', +imported[1]) + ` (${n('{count} clip', '{count} clips', +imported[2])})`;
  return text;
}

function deviceMessage(text) {
  const exit = /^(mpv (?:did not report playback data|exited after starting V4L2 hardware decoding)) (\(.+\))$/.exec(text);
  if (exit) return `${t(exit[1])} ${exit[2]}`;
  const match = /^(.+) passed the muted local playback test \(([^)]+)\)(?:; (.+?): (.*))?$/.exec(text);
  if (match) {
    const [, sample, decoder, label, reason] = match;
    return t('{sample} passed the muted local playback test ({decoder})', { sample, decoder: message(decoder) })
      + (label ? `; ${label}: ${message(reason)}` : '');
  }
  const suffix = '. Retest after checking the display and audio outputs';
  if (text.endsWith(suffix)) return t('{reason}. Retest after checking the display and audio outputs', { reason: message(text.slice(0, -suffix.length)) });
  if (text.startsWith('Audio not verified: ')) return t('Audio not verified: {reason}', { reason: message(text.slice(20)) });
  const trial = /^Audio passed; (.+) did not pass: (.*)$/.exec(text);
  if (trial) return t('Audio passed; {sample} did not pass: {reason}', { sample: trial[1], reason: message(trial[2]) });
  const dropped = /^Dropped frames after startup: (\d+)$/.exec(text);
  if (dropped) return t('Dropped frames after startup: {count}', { count: dropped[1] });
  const mode = /^(.+) \((selected for DRM|active|advertised|advertised; refresh unknown)\)$/.exec(text);
  if (mode) return `${mode[1]} (${t(mode[2])})`;
  const codec = /^(stateful|stateless) V4L2: (.+)$/.exec(text);
  if (codec) return codec[1] === 'stateful' ? t('Stateful V4L2: {driver}', { driver: codec[2] }) : t('Stateless V4L2: {driver}', { driver: codec[2] });
  if (text.startsWith('/dev/cec')) return text.split('; ').map(description => {
    const parts = /^(\/dev\/cec\d+): (.*?)(, [^,]+, caps \d+)?$/.exec(description);
    if (!parts) return description;
    const address = /^playback address registered at (.+?) \(logical (\d+)\) \(raw remote messages\)$/.exec(parts[2]);
    const status = address ? t('Playback address {address} (logical {number}, raw remote messages)', { address: address[1], number: address[2] }) : message(parts[2]);
    return `${parts[1]}: ${status}${parts[3] || ''}`;
  }).join('; ');
  const scene = /^(Storyboard|Video clip|Video still)( · \d+ KiB · \d+ ms)$/.exec(text);
  if (scene) return t(scene[1]) + scene[2].replace('KiB', t('unit|KiB'));
  return text;
}

export function message(text) {
  if (locale === 'en' || !text || typeof text !== 'string') return text;
  if (typeof catalog[text] === 'string') return catalog[text];
  if (text.startsWith('Controller: ')) return t('Controller: {error}', { error: message(text.slice(12)) });
  if (text.startsWith('Playback failed (') && text.endsWith(')')) return t('Playback failed ({code})', { code: text.slice(17, -1) });
  const http = /\bHTTP (\d{3})\b/.exec(text);
  if (http) {
    const key = text.replace(http[0], 'HTTP {status}');
    if (typeof catalog[key] === 'string') return t(key, { status: http[1] });
  }
  if (text.startsWith('Failed: ')) return t('Failed: {error}', { error: message(text.slice(8)) });
  if (text.startsWith('TV language: ')) return t('TV language: {language}', { language: text.slice(13) });
  if (text.startsWith('Seek to ')) return t('Seek to {time}', { time: text.slice(8) });
  if (text.startsWith('Set volume to ')) return t('Set volume to {volume}', { volume: text.slice(14) });
  if (text.startsWith('Change settings: ')) return t('Change settings: {settings}', { settings: text.slice(17).split(', ').map(key => catalog[key] ?? key).join(', ') });
  if (text.startsWith('Change ') && typeof catalog[text.slice(7)] === 'string') return t('Change {setting}', { setting: catalog[text.slice(7)] });
  const imported = /^Imported (\d+) videos$/.exec(text);
  if (imported) return n('Imported {count} video', 'Imported {count} videos', +imported[1]);
  const stopped = /^Import stopped at the (\d+)-video limit$/.exec(text);
  if (stopped) return t('Import stopped at the {limit}-video limit', { limit: stopped[1] });
  const error = /^Playlist import interrupted: (.*)\. Add the same link to resume\.$/.exec(text);
  if (error) return t('Playlist import interrupted: {error}. Add the same link to resume.', { error: message(error[1]) });
  const limit = /^Video playback is overloaded; reducing quality to (\d+)p or lower$/.exec(text);
  if (limit) return t('Video playback is overloaded; reducing quality to {cap}p or lower', { cap: limit[1] });
  const rollback = /^Rolled back yt-dlp (\S+) to (\S+)$/.exec(text);
  if (rollback) return t('Rolled back yt-dlp {from} to {to}', { from: rollback[1], to: rollback[2] });
  if (text.startsWith('startup check failed: ')) return t('Startup check failed: {error}', { error: message(text.slice(22)) });
  const action = journal(text);
  return action !== text ? action : deviceMessage(text);
}

if (typeof document !== 'undefined') document.documentElement.lang = locale;

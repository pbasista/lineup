import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { languages, translator } from '../web/i18n.js';

function controller(code) {
  const file = new URL(`../web/locales/${code}.json`, import.meta.url);
  return translator(code, JSON.parse(readFileSync(file, 'utf8')));
}

test('changing controller language preserves titles even when they look like keys or placeholders', () => {
  const title = 'Playlists — {name} $&';
  for (const code of Object.keys(languages).filter(code => code !== 'en')) {
    const { t } = controller(code);
    const command = t('Play {name}', { name: title });
    assert.ok(command.includes(title), `${code}: ${command}`);
    assert.notEqual(command, `Play ${title}`);
    assert.notEqual(t('Playlists'), 'Playlists');
  }
});

test('integer counts distinguish Czech, Slovak, Polish and Ukrainian plural rules', () => {
  for (const [code, expected] of [
    ['cs', ['1 klip', '2 klipy', '5 klipů', '21 klipů', '22 klipů']],
    ['sk', ['1 klip', '2 klipy', '5 klipov', '21 klipov', '22 klipov']],
    ['pl', ['1 klip', '2 klipy', '5 klipów', '21 klipów', '22 klipy']],
    ['uk', ['1 кліп', '2 кліпи', '5 кліпів', '21 кліп', '22 кліпи']],
  ]) {
    const { n } = controller(code);
    assert.deepEqual([1, 2, 5, 21, 22].map(count => n('{count} clip', '{count} clips', count)), expected);
  }
});

test('missing translations use English without context prefixes or foreign plural rules', () => {
  const { t, n } = translator('fr', {});
  assert.equal(t('transport|Play {name}', { name: 'Été' }), 'Play Été');
  assert.equal(n('{count} clip', '{count} clips', 0), '0 clips');
});

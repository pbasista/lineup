import assert from 'node:assert/strict';
import { test } from 'node:test';
import { cachedMediaFor, command, subscribeController } from '../web/api.js';

function controller(t) {
  t.mock.timers.enable({ apis: ['Date', 'setTimeout'] });
  const streams = [];
  class Stream extends EventTarget {
    constructor() {
      super();
      streams.push(this);
    }
    close() { this.closed = true; }
    send(name, data, lastEventId = '') {
      this.dispatchEvent(new MessageEvent(name, { data: JSON.stringify(data), lastEventId }));
    }
  }
  const globals = {
    EventSource: Stream,
    document: Object.assign(new EventTarget(), { visibilityState: 'visible' }),
    window: new EventTarget(),
  };
  const original = Object.fromEntries(Object.keys(globals).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)]));
  Object.assign(globalThis, globals);
  let state = { snapshot: {}, connection: 'connecting', receivedAt: 0, clients: [], selfId: null, activity: [] };
  const stop = subscribeController((update) => { state = update(state); });
  t.after(() => {
    stop();
    for (const [key, descriptor] of Object.entries(original)) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  });
  return { streams, get state() { return state; } };
}

test('coalesced patches update the queue, while a gap replaces the stream before accepting more state', async (t) => {
  const sync = controller(t);
  const post = t.mock.method(globalThis, 'fetch', async () => Response.json({ ok: true }));
  const [first] = sync.streams;
  first.send('self', '1');
  first.send('message', { current: 'a', queue: [{ key: 'a' }], player: { position: 11 }, obsolete: true }, '4');
  const anchor = sync.state.receivedAt;
  first.send('patch', { queue: [{ key: 'a' }, { key: 'b' }] }, '4:7');
  assert.deepEqual(sync.state.snapshot.queue.map((item) => item.key), ['a', 'b']);
  assert.equal(sync.state.receivedAt, anchor);
  first.send('patch', { current: 'd', player: { position: 50 } }, '8:9');
  assert.equal(sync.state.connection, 'offline');
  assert.equal(sync.state.snapshot.current, 'a');
  assert.equal(sync.state.snapshot.player.position, 11);
  assert.equal(first.closed, true);

  t.mock.timers.tick(500);
  const second = sync.streams[1];
  second.send('self', '2');
  second.send('message', { current: 'b', queue: [{ key: 'b' }], player: { position: 20 } }, '1');
  first.send('message', { current: 'a' }, '10');
  assert.equal(sync.state.connection, 'live');
  assert.equal(sync.state.snapshot.current, 'b');
  assert.equal(sync.state.snapshot.obsolete, undefined);
  second.send('patch', { player: { position: 21 } }, '1:2');
  assert.equal(sync.state.snapshot.player.position, 21);
  assert.ok(sync.state.receivedAt > anchor);
  await command({ op: 'pause' });
  assert.equal(post.mock.calls[0].arguments[1].headers['X-LineUp-Client'], '2');
});

test('playlist patches reuse unchanged clips, share the active queue and reflect deletion and order', (t) => {
  const sync = controller(t);
  const [stream] = sync.streams;
  stream.send('message', { active_playlist: 'a', queue: [{ key: '1' }], playlists: [
    { key: 'a', name: 'One', items: [{ key: '1' }] },
    { key: 'b', name: 'Two', items: [{ key: '2' }] },
    { key: 'c', name: 'Three', items: [] },
  ] }, '1');
  const [old, , unchanged] = sync.state.snapshot.playlists;
  stream.send('patch', { queue: [{ key: '4' }], active_playlist: 'd', playlist_delta: [
    { key: 'c', name: 'Three' },
    { key: 'a', name: 'Renamed' },
    { key: 'd', name: 'Four', items: null },
  ] }, '1:5');
  const { snapshot } = sync.state;
  assert.deepEqual(snapshot.playlists.map((p) => p.name), ['Three', 'Renamed', 'Four']);
  assert.equal(snapshot.playlists[0], unchanged);
  assert.equal(snapshot.playlists[1].items, old.items);
  assert.equal(snapshot.playlists[2].items, snapshot.queue);
  assert.equal(old.name, 'One');
  stream.send('patch', { active_playlist: 'a', queue: [{ key: '1' }], playlist_delta: [{ key: 'a', name: 'Renamed' }] }, '5:6');
  assert.deepEqual(sync.state.snapshot.playlists, [{ key: 'a', name: 'Renamed', items: [{ key: '1' }] }]);
});

test('YouTube live patches hide stale downloads until the broadcast becomes a recording', (t) => {
  const sync = controller(t);
  const [stream] = sync.streams;
  const video = { key: 'clip', id: 'example1234', title: 'Broadcast', thumbnail: 'https://i.ytimg.com/example.jpg' };
  const vod = { ...video, duration: 60 };
  const recording = { kind: 'video', height: 720 };
  const playlist = { key: 'list', name: 'Broadcasts' };
  stream.send('message', {
    active_playlist: 'list', current: video.key, queue: [vod],
    playlists: [{ ...playlist, items: [vod] }], cache_downloads: { [video.id]: recording },
  }, '1');

  function update(item, eventId, expectedDownload) {
    stream.send('patch', { queue: [item], playlist_delta: [{ ...playlist, items: null }] }, eventId);
    const { queue, playlists, cache_downloads } = sync.state.snapshot;
    assert.deepEqual(cachedMediaFor(queue[0], cache_downloads), expectedDownload);
    assert.deepEqual(cachedMediaFor(playlists[0].items[0], cache_downloads), expectedDownload);
  }

  update({ ...video, duration: 0, youtube_live: true }, '1:2', undefined);
  update({ ...vod, youtube_live: false }, '2:3', recording);
});

test('deleting the last playlist and undoing and redoing its replacement keep the active clips in sync', (t) => {
  const sync = controller(t);
  const [stream] = sync.streams;
  const items = [{ key: 'clip' }];
  stream.send('message', {
    active_playlist: 'original', current: 'clip', queue: items,
    playlists: [{ key: 'original', name: 'My mix', items }],
  }, '1');
  const replacement = { key: 'replacement', name: 'Queue', items: null };
  stream.send('patch', {
    active_playlist: replacement.key, current: null, queue: [], playlist_delta: [replacement],
  }, '1:2');
  assert.equal(sync.state.snapshot.active_playlist, replacement.key);
  assert.deepEqual(sync.state.snapshot.playlists, [{ ...replacement, items: [] }]);
  assert.equal(sync.state.snapshot.playlists[0].items, sync.state.snapshot.queue);
  assert.equal(sync.state.snapshot.current, null);

  stream.send('patch', {
    active_playlist: 'original', current: 'clip', queue: items,
    playlist_delta: [{ key: 'original', name: 'My mix', items: null }],
  }, '2:3');
  assert.equal(sync.state.snapshot.active_playlist, 'original');
  assert.deepEqual(sync.state.snapshot.playlists, [{ key: 'original', name: 'My mix', items }]);
  assert.equal(sync.state.snapshot.current, 'clip');

  const newItems = [{ key: 'new-clip' }];
  stream.send('patch', {
    active_playlist: replacement.key, current: 'new-clip', queue: newItems,
    playlist_delta: [{ ...replacement, name: 'Radio' }],
  }, '3:5');
  assert.equal(sync.state.connection, 'live');
  assert.equal(sync.state.snapshot.active_playlist, replacement.key);
  assert.deepEqual(sync.state.snapshot.playlists, [{ ...replacement, name: 'Radio', items: newItems }]);
  assert.equal(sync.state.snapshot.playlists[0].items, sync.state.snapshot.queue);
  assert.equal(sync.state.snapshot.current, 'new-clip');
});

test('missing playlist baselines force a resync without applying the rest of the patch', (t) => {
  const sync = controller(t);
  const [stream] = sync.streams;
  stream.send('message', { playlists: [], current: 'one' }, '2');
  stream.send('patch', { current: 'two', playlist_delta: [{ key: 'gone', name: 'Old' }] }, '2:3');
  assert.equal(sync.state.snapshot.current, 'one');
  assert.equal(sync.state.connection, 'offline');
  t.mock.timers.tick(500);
  sync.streams[1].send('message', { playlists: [], current: 'three' }, '4');
  assert.equal(sync.state.snapshot.current, 'three');
  assert.equal(sync.state.connection, 'live');
});

test('heartbeats keep an idle stream and its identity, but a silent stream is recovered', (t) => {
  const sync = controller(t);
  const [first] = sync.streams;
  first.send('self', '1');
  first.send('message', { player: { position: 6 } }, '0');
  const anchor = sync.state.receivedAt;
  for (let i = 0; i < 4; i++) {
    t.mock.timers.tick(15_000);
    first.send('heartbeat', 0);
  }
  document.dispatchEvent(new Event('visibilitychange'));
  assert.equal(sync.streams.length, 1);
  assert.equal(sync.state.connection, 'live');
  assert.equal(sync.state.selfId, '1');
  assert.equal(sync.state.receivedAt, anchor);

  t.mock.timers.tick(40_000);
  assert.equal(sync.state.connection, 'offline');
  assert.equal(first.closed, true);
  t.mock.timers.tick(500);
  sync.streams[1].send('message', { current: 'new', player: { position: 26 } }, '5');
  assert.equal(sync.state.connection, 'live');
  assert.equal(sync.state.snapshot.current, 'new');
});

test('a terminal stream error retries and a missed tail patch is detected without another mutation', (t) => {
  const sync = controller(t);
  const [first] = sync.streams;
  first.dispatchEvent(new Event('error'));
  t.mock.timers.tick(500);
  const second = sync.streams[1];
  second.send('message', { queue: [{ key: 'a' }] }, '6');
  second.send('heartbeat', 7);
  assert.equal(sync.state.connection, 'offline');
  assert.equal(second.closed, true);

  t.mock.timers.tick(500);
  sync.streams[2].send('message', { queue: [{ key: 'a' }, { key: 'b' }] }, '7');
  assert.deepEqual(sync.state.snapshot.queue.map((item) => item.key), ['a', 'b']);
});

test('after a network change, a patch cannot use the abandoned stream’s baseline', (t) => {
  const sync = controller(t);
  const [first] = sync.streams;
  first.send('message', { current: 'a', queue: [{ key: 'a' }] }, '1');
  window.dispatchEvent(new Event('online'));
  assert.equal(first.closed, true);
  t.mock.timers.tick(0);

  const second = sync.streams[1];
  second.send('patch', { current: 'b' }, '1:2');
  assert.equal(second.closed, true);
  assert.equal(sync.state.connection, 'offline');
  assert.equal(sync.state.snapshot.current, 'a');
});

test('frames queued during device sleep cannot advance playback before foregrounding', (t) => {
  const sync = controller(t);
  const [first] = sync.streams;
  first.send('message', { player: { position: 11 } }, '1');
  const anchor = sync.state.receivedAt;
  document.visibilityState = 'hidden';
  t.mock.timers.setTime(Date.now() + 60_000);

  first.send('patch', { player: { position: 52 } }, '1:2');
  assert.equal(first.closed, true);
  assert.equal(sync.state.snapshot.player.position, 11);
  assert.equal(sync.state.receivedAt, anchor);

  document.visibilityState = 'visible';
  document.dispatchEvent(new Event('visibilitychange'));
  t.mock.timers.tick(0);
  assert.equal(sync.streams.length, 2);
  sync.streams[1].send('message', { player: { position: 53 } }, '2');
  assert.equal(sync.state.snapshot.player.position, 53);
});

test('foregrounding after device sleep recovers even when timers were suspended', (t) => {
  const sync = controller(t);
  const [first] = sync.streams;
  first.send('message', { current: 'a' }, '1');
  document.visibilityState = 'hidden';
  t.mock.timers.setTime(Date.now() + 60_000);
  document.visibilityState = 'visible';
  document.dispatchEvent(new Event('visibilitychange'));
  first.send('patch', { current: 'stale' }, '1:2');
  assert.equal(sync.state.snapshot.current, 'a');
  assert.equal(first.closed, true);
  t.mock.timers.tick(0);
  sync.streams[1].send('message', { current: 'b' }, '3');
  assert.equal(sync.state.snapshot.current, 'b');
});

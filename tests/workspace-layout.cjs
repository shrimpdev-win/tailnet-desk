'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const settings = new Map();
global.window = { TD: {
  peerSetting: (key, peer) => settings.get(peer + key),
  savePeerSetting: (key, peer, value) => settings.set(peer + key, value),
} };
require('../ui/scripts/workspace-layout.js');
const layout = window.TD.layout;
const screens = [0, 20, 3, 45].map((id, index) => ({
  id, name: 'Display ' + index, isVirtual: index === 2, originX: (index - 1) * 1920, originY: 0,
  width: 1920, height: 1080, dpiScalePercent: 100,
}));

test('normalized drop zones have deterministic ties, inclusive edges and cancellation', () => {
  const r = { left: -100, top: 10, width: 400, height: 100 };
  assert.equal(layout.zone(r, -8, 60), 'left');
  assert.equal(layout.zone(r, -7, 60), 'swap');
  assert.equal(layout.zone(r, 208, 60), 'right');
  assert.equal(layout.zone(r, 100, 87), 'bottom');
  assert.equal(layout.zone(r, -60, 20), 'left');
  assert.equal(layout.zone(r, 260, 20), 'top');
  assert.equal(layout.zone(r, 260, 100), 'right');
  assert.equal(layout.zone(r, 301, 60), null);
  assert.equal(layout.zone({ ...r, width: 0 }, 0, 0), null);
});

test('insert before/after in either direction, swap and no-op', () => {
  const ids = [1, 2, 3, 4];
  for (const edge of ['top', 'left']) assert.deepEqual(layout.rearrange(ids, 4, 2, edge), [1, 4, 2, 3]);
  for (const edge of ['bottom', 'right']) assert.deepEqual(layout.rearrange(ids, 4, 2, edge), [1, 2, 4, 3]);
  assert.deepEqual(layout.rearrange(ids, 4, 2, 'swap'), [1, 4, 3, 2]);
  assert.deepEqual(layout.rearrange(ids, 1, 3, 'right'), [2, 3, 1, 4]);
  assert.equal(layout.rearrange(ids, 1, 2, 'left'), ids);
  assert.equal(layout.rearrange(ids, 1, 1, 'swap'), ids);
  assert.equal(layout.rearrange(ids, 1, 2, null), ids);
  assert.deepEqual(ids, [1, 2, 3, 4]);
});

test('order survives hiding, detaching, rejoining, and host ID changes', () => {
  const peer = 'alpha';
  layout.place(peer, screens, [0, 45, 20, 3]);
  layout.place(peer, screens, [3, 45, 0]);
  assert.deepEqual(layout.order(peer, screens), [3, 45, 20, 0]);
  assert.deepEqual(layout.order('beta', screens), [0, 20, 3, 45]);
  const changed = screens.map((m, i) => ({ ...m, id: [45, 0, 20, 3][i] }));
  assert.deepEqual(layout.order(peer, changed), [20, 3, 0, 45]);
  const replacement = [{ ...screens[0], name: 'New' }, ...screens.slice(1)];
  assert.deepEqual(layout.order(peer, replacement), [3, 45, 20, 0]);
  layout.remember(peer, screens, [0], [3, 0]);
  const last = window.TD.peerSetting(layout.LAST_KEY, peer);
  assert.equal(last.mode, 'allWindows');
  assert.deepEqual(layout.restore(changed, last), [20, 45]);
  layout.reset(peer, screens);
  assert.deepEqual(layout.order(peer, screens), [0, 20, 3, 45]);
});

test('unknown legacy IDs, ambiguous screens and damaged snapshots cannot select a different device', () => {
  assert.deepEqual(layout.restore(screens, { ids: [3, 0] }), []);
  assert.deepEqual(layout.restore(screens, { screens: 'bad' }), []);
  const saved = layout.snapshot(screens, [0]);
  assert.deepEqual(layout.restore([{ ...screens[1], id: 0 }], saved), []);
  assert.deepEqual(layout.restore([...screens, { ...screens[0], id: 77 }], saved), []);
  const ambiguous = layout.snapshot([...screens, { ...screens[0], id: 77 }], [77, 20]);
  assert.deepEqual(layout.restore(screens, ambiguous), [20]);
  const reused = screens.map((m, i) => ({ ...m, id: [20, 0, 3, 45][i] }));
  assert.deepEqual(layout.restore(reused, saved), [20]);
});

test('reconnect honors primary, saved identity and user order without sorting the host list', () => {
  const peer = 'gamma';
  const host = screens.map((m, i) => ({ ...m, isPrimary: i === 2 }));
  assert.deepEqual(layout.initial(peer, [], 'split'), { kind: 'primary', ids: [] });
  assert.deepEqual(layout.initial(peer, host, 'primary').ids, [3]);
  assert.deepEqual(layout.initial(peer, host, 'last', null).ids, [3]);
  assert.deepEqual(layout.initial(peer, host, 'split').ids, [0, 20, 3, 45]);
  const idsOnly = { mode: 'allWindows', ids: [0, 3] };
  assert.deepEqual(layout.initial(peer, host, 'last', idsOnly), { kind: 'allWindows', ids: [0, 20] });
  layout.place(peer, host, [3, 20, 0, 45]);
  const changed = host.map(m => ({ ...m, id: m.id + 1 }));
  assert.deepEqual(layout.initial(peer, changed, 'split').ids, [4, 21, 1, 46]);
  const recent = { mode: 'split', ...layout.snapshot(host, [20, 45]) };
  assert.deepEqual(layout.initial(peer, changed, 'last', recent), { kind: 'split', ids: [21, 46] });
  assert.deepEqual(layout.initial(peer, changed.slice(0, 3), 'last', recent), { kind: 'primary', ids: [4], fallback: 'changed' });
  const single = { mode: 'primary', ...layout.snapshot(host, [0]) };
  assert.deepEqual(layout.initial(peer, changed, 'last', single).ids, [1]);
  assert.deepEqual(layout.initial(peer, changed.slice(1), 'last', single).ids, [4]);
});

test('last layout detects added, removed or changed displays, including hidden ones', () => {
  const peer = 'reconnect';
  const host = screens.map((m, i) => ({ ...m, isPrimary: i === 1 }));
  layout.remember(peer, host, [3, 45], [3, 45]);
  const last = window.TD.peerSetting(layout.LAST_KEY, peer);
  const open = list => layout.initial(peer, list, 'last', last);
  const fallback = { kind: 'primary', ids: [20], fallback: 'changed' };
  assert.deepEqual(open([...host].reverse()), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open(host.map(m => ({ ...m, id: m.id + 10 }))), { kind: 'split', ids: [13, 55] });
  assert.deepEqual(open(host.slice(1)), fallback);
  assert.deepEqual(open(host.slice(0, 3)), fallback);
  assert.deepEqual(open(host.concat({ ...host[3], id: 57, originX: 9600 })), fallback);
  assert.deepEqual(open([{ ...host[0], width: 2560 }, ...host.slice(1)]), fallback);
  assert.deepEqual(open(host.map((m, i) => ({ ...m, isPrimary: i === 0 }))), { ...fallback, ids: [0] });
  assert.deepEqual(open([]), { ...fallback, ids: [] });
  assert.deepEqual(layout.initial(peer, host.slice(0, 2), 'last', { mode: 'split', ids: [5,6,7] }), fallback);
  assert.deepEqual(layout.initial(peer, host, 'last', null), { kind: 'primary', ids: [20] });
});

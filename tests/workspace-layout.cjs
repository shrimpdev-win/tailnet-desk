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

test('a sash and both padded edges are drop targets even over the source', () => {
  const boxes = [
    { id: 0, left: 0, top: 0, width: 2174, height: 1370 },
    { id: 3, left: 2178, top: 0, width: 382, height: 683 },
    { id: 2, left: 2178, top: 687, width: 382, height: 683 },
  ];
  for (const x of [2100, 2170, 2174, 2175, 2176, 2178, 2182]) {
    assert.deepEqual(layout.dropAt(boxes, 3, x, 445), { to: 0, edge: 'right' });
  }
  assert.deepEqual(layout.dropAt(boxes, 0, 2360, 685), { to: 3, edge: 'bottom' });
  assert.deepEqual(layout.dropAt(boxes, 2, 2176, 685), { to: 0, edge: 'right' });
  assert.deepEqual(layout.dropAt(boxes, 3, 2181, 685, 'x'), { to: 2, edge: 'left' });
  assert.equal(layout.dropAt(boxes, 3, 2370, 465), null);
  assert.equal(layout.dropAt(boxes, 3, -100, 120), null);
  assert.equal(layout.dropAt(boxes, 3, NaN, 120), null);
});

test('inserting a stacked pane at the main divider creates a real slot between the other two', () => {
  const ids = [1, 3, 2];
  const columns = { ids, layout: 'cols-3' };
  assert.deepEqual(layout.dropPlan(ids, 'hero-left-3', 3, 1, 'right'), columns);
  assert.deepEqual(layout.dropPlan(ids, 'hero-left-3', 3, 2, 'left'), columns);
  assert.deepEqual(layout.dropPlan(ids, 'cols-3', 3, 2, 'top'), { ids, layout: 'hero-left-3' });
  assert.deepEqual(layout.dropPlan(ids, 'cols-3', 3, 1, 'bottom'), { ids: [2, 1, 3], layout: 'hero-right-3' });
  assert.deepEqual(layout.dropPlan(ids, 'rows-3', 3, 2, 'left'), { ids, layout: 'hero-top-3' });
  assert.deepEqual(layout.dropPlan(ids, 'rows-3', 3, 1, 'right'), { ids, layout: 'grid-2x2' });
  assert.deepEqual(layout.dropPlan(ids, 'hero-left-3', 2, 1, 'right'), { ids: [1, 2, 3], layout: 'cols-3' });
  assert.deepEqual(layout.dropPlan(ids, 'hero-right-3', 3, 1, 'left'), { ids: [2, 3, 1], layout: 'cols-3' });
  assert.deepEqual(layout.dropPlan(ids, 'hero-top-3', 3, 1, 'bottom'), { ids, layout: 'rows-3' });
  assert.deepEqual(layout.dropPlan(ids, 'film-3', 1, 2, 'left'), { ids: [3, 1, 2], layout: 'cols-3' });
  assert.deepEqual(layout.dropPlan(ids, 'hero-left-3', 1, 2, 'top'), { ids: [3, 1, 2], layout: 'rows-3' });
  assert.deepEqual(layout.dropPlan(ids, 'grid-2x2', 3, 2, 'top'), { ids, layout: 'rows-3' });
  assert.deepEqual(layout.dropPlan([1, 2], 'cols-2', 1, 2, 'top'), { ids: [1, 2], layout: 'rows-2' });
  assert.deepEqual(layout.dropPlan([1, 2], 'rows-2', 1, 2, 'right'), { ids: [2, 1], layout: 'cols-2' });
  assert.deepEqual(layout.dropPlan([1, 2, 3, 4], 'hero-left-4', 4, 1, 'right'),
    { ids: [1, 4, 2, 3], layout: 'cols-4' });
  assert.deepEqual(layout.dropPlan([1, 2, 3, 4], 'hero-top-4', 4, 1, 'bottom'),
    { ids: [1, 4, 2, 3], layout: 'rows-4' });
  assert.deepEqual(layout.dropPlan(ids, 'hero-left-3', 3, 1, 'swap'), { ids: [3, 1, 2], layout: 'hero-left-3' });
  assert.equal(layout.dropPlan(ids, 'cols-3', 3, 1, 'right'), null);
  assert.equal(layout.dropPlan(ids, 'cols-3', 3, 3, 'left'), null);
  assert.equal(layout.dropPlan(ids, 'hero-left-3', 3, 2, 'top'), null);
  assert.equal(layout.dropPlan(ids, 'hero-left-3', 3, 2, 'invalid'), null);
  for (const current of ['hero-left-3', 'hero-right-3', 'hero-top-3', 'film-3', 'grid-2x2']) {
    for (const from of ids) {
      const inserted = layout.between(ids, current, from);
      assert.equal(inserted.ids[1], from);
      assert.deepEqual([...inserted.ids].sort(), [1, 2, 3]);
      assert.match(inserted.layout, /^(cols|rows)-3$/);
    }
  }
  assert.equal(layout.between(ids, 'cols-3', 3), null);
  assert.deepEqual(ids, [1, 3, 2]);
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

test('last layout preserves split across benign metadata shifts and detects real loss or ambiguity', () => {
  const peer = 'reconnect';
  const host = screens.map((m, i) => ({ ...m, isPrimary: i === 1 }));
  layout.remember(peer, host, [3, 45], [3, 45]);
  const last = window.TD.peerSetting(layout.LAST_KEY, peer);
  const open = list => layout.initial(peer, list, 'last', last);
  const fallback = { kind: 'primary', ids: [20], fallback: 'changed' };
  assert.deepEqual(open([...host].reverse()), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open(host.map(m => ({ ...m, id: m.id + 10 }))), { kind: 'split', ids: [13, 55] });
  // Benign shifts: unused monitor removed/added/resized, DPI-only change, renumbering, primary flip, uniform translation.
  assert.deepEqual(open(host.slice(1)), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open(host.concat({ ...host[3], id: 57, originX: 9600 })), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open([{ ...host[0], width: 2560 }, ...host.slice(1)]), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open(host.map((m, i) => ({ ...m, isPrimary: i === 0 }))), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open(host.map(m => ({ ...m, dpiScalePercent: 150 }))), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open(host.map((m, i) => ({ ...m, name: '\\\\.\\DISPLAY' + (9 + i) }))), { kind: 'split', ids: [3, 45] });
  assert.deepEqual(open(host.map((m, i) => ({ ...m, id: m.id + 100, isPrimary: i === 0, originX: m.originX + 1920, originY: m.originY + 120 }))), { kind: 'split', ids: [103, 145] });
  // Real topology loss on used screens MUST still fall back safely.
  assert.deepEqual(open(host.slice(0, 3)), fallback);
  assert.deepEqual(open(host.map(m => m.id === 3 ? { ...m, width: 2560 } : m)), fallback);
  assert.deepEqual(open([]), { ...fallback, ids: [] });
  assert.deepEqual(layout.initial(peer, host.slice(0, 2), 'last', { mode: 'split', ids: [5,6,7] }), fallback);
  assert.deepEqual(layout.initial(peer, host, 'last', null), { kind: 'primary', ids: [20] });
});

test('each set of monitors keeps its own split layout', () => {
  const peer = 'splits';
  const saved = () => window.TD.peerSetting(layout.SPLIT_KEY, peer);
  const save = (ids, template, ratios = {}) => layout.saveSplit(peer, screens, ids, { template, ratios });
  const found = (ids, list = screens) => { const s = layout.savedSplit(peer, list, ids); return s && [s.template, s.ratios]; };
  assert.equal(found([0, 20]), undefined);
  // The form saved by earlier versions: one layout for each number of monitors.
  const old = { template: 'rows-2', ratios: { y: 62 }, ...layout.snapshot(screens, [0, 20]) };
  settings.set(peer + layout.SPLIT_KEY, { ...old, bySize: { 2: old } });
  assert.deepEqual(found([3, 45]), ['rows-2', { y: 62 }]);
  settings.set(peer + layout.SPLIT_KEY, old);
  assert.deepEqual(found([3, 45]), ['rows-2', { y: 62 }]);

  save([0, 20], 'cols-2', { x: 30 });
  save([3, 45], 'rows-2', { y: 70 });
  assert.deepEqual(found([0, 20]), ['cols-2', { x: 30 }]);
  assert.deepEqual(found([45, 3]), ['rows-2', { y: 70 }]);
  // The same screens under new capture IDs.
  const renumbered = screens.map(m => ({ ...m, id: m.id + 100 }));
  assert.deepEqual(found([100, 120], renumbered), ['cols-2', { x: 30 }]);
  // A set without a layout of its own starts from the last one of that size, and earlier versions still find theirs.
  assert.deepEqual(found([20, 3]), ['rows-2', { y: 70 }]);
  assert.equal(saved().bySize[2].template, 'rows-2');
  assert.equal(saved().template, 'rows-2');
  // Saving again replaces the entry of that set.
  save([20, 0], 'rows-2', { y: 40 });
  assert.equal(saved().bySet.length, 2);
  assert.deepEqual(found([0, 20]), ['rows-2', { y: 40 }]);
  // Only the most recently saved sets are kept.
  for (let i = 0; i < 40; i++) layout.saveSplit(peer, screens.map(m => ({ ...m, name: m.name + '/' + i, width: 2000 + i })), [0, 20], { template: 'cols-2', ratios: {} });
  assert.equal(saved().bySet.length, 12);
  // Damaged entries are skipped.
  for (const bySet of ['x', null, [null, 1, {}, { screens: 'x' }]]) {
    settings.set(peer + layout.SPLIT_KEY, { ...old, bySize: { 2: old }, bySet });
    assert.deepEqual(found([0, 20]), ['rows-2', { y: 62 }]);
    save([0, 20], 'cols-2', { x: 30 });
    assert.deepEqual(found([0, 20]), ['cols-2', { x: 30 }]);
  }
});

test('split and separate windows are remembered together, whichever window saves last', () => {
  const peer = 'mixed';
  const saved = () => window.TD.peerSetting(layout.LAST_KEY, peer);
  const open = (list = screens) => layout.initial(peer, list, 'last', saved());
  const split = () => layout.remember(peer, screens, [0, 20], [0, 20, 3]);
  const alone = () => layout.remember(peer, screens, [3], [0, 20, 3]);
  // The split window was there first, then the third monitor got a window of its own.
  layout.remember(peer, screens, [0, 20], [0, 20]);
  assert.equal(saved().groups, undefined);
  for (const save of [alone, split, alone, () => { split(); split(); }]) {
    save();
    assert.equal(saved().mode, 'allWindows');
    assert.deepEqual(open(), { kind: 'allWindows', ids: [0, 20, 3], groups: [[0, 20], [3]] });
  }
  // The same screens under new capture IDs.
  assert.deepEqual(open(screens.map(m => ({ ...m, id: m.id + 100 }))).groups, [[100, 120], [103]]);
  // A monitor moves over to the other window. Each window saves its own part.
  layout.remember(peer, screens, [0], [0, 20, 3]);
  layout.remember(peer, screens, [20, 3], [0, 20, 3]);
  assert.deepEqual(open().groups, [[0], [20, 3]]);
  // A plain arrangement is stored just as before.
  layout.remember(peer, screens, [20], [0, 20, 3]);
  layout.remember(peer, screens, [3], [0, 20, 3]);
  assert.equal(saved().groups, undefined);
  assert.deepEqual(open(), { kind: 'allWindows', ids: [0, 20, 3] });
  // Damaged groups fall back to one window for each monitor.
  split();
  const good = saved();
  for (const groups of ['x', [], [[0, 20]], [[0, 20], [20]], [[0, 20], [45]], [[0, 20], [3], []], [0, [20, 3]], [null]]) {
    assert.deepEqual(layout.initial(peer, screens, 'last', { ...good, groups }), { kind: 'allWindows', ids: [0, 20, 3] });
  }
  // A missing screen still opens the default window.
  assert.equal(open(screens.filter(m => m.id !== 3)).fallback, 'changed');
});

test('the first detached window saving after reconnect keeps other windows grouped by screen, not retired IDs', () => {
  const peer = 'detached-remap';
  layout.remember(peer, screens, [20, 3], [0, 20, 3, 45]);
  const saveFromLast = monitors => {
    const ids = monitors.map(m => m.id);
    layout.remember(peer, monitors, [ids.at(-1)], ids);
    return layout.initial(peer, monitors, 'last', window.TD.peerSetting(layout.LAST_KEY, peer)).groups;
  };
  const reused = screens.map((m, i) => ({ ...m, id: [20, 45, 0, 3][i] }));
  assert.deepEqual(saveFromLast(reused), [[20], [45, 0], [3]]);
  // The first group disappears. Compacting a partial result would shift every following group.
  const fewer = reused.slice(1).map((m, i) => ({ ...m, id: [20, 3, 0][i] }));
  assert.deepEqual(saveFromLast(fewer), [[20, 3], [0]]);
});

test('live selection follows a shifted survivor, never an old slot or an indistinguishable neighbour', () => {
  const before = ['A', 'B', 'C'].map((name, i) => ({ ...screens[0], name, id: i, originX: i * 1920 }));
  const active = (id, host = before) => ({ ...layout.snapshot(host, [id]), inventory: layout.inventory(host) });
  const after = [{ ...before[2], id: 1, originX: 1920 }, { ...before[1], id: 0, originX: 0 }];
  assert.deepEqual(layout.restore(after, active(0)), []);
  assert.deepEqual(layout.restore(after, active(1)), [0]);
  assert.deepEqual(layout.restore(after, active(2)), [1]);
  const peer = 'survivors';
  layout.remember(peer, before, [1], [1, 2]);
  assert.deepEqual(layout.initial(peer, after, 'last', window.TD.peerSetting(layout.LAST_KEY, peer)),
    { kind: 'allWindows', ids: [0, 1] });
  const swapped = before.map((m, i) => ({ ...m, name: before[2 - i].name }));
  assert.deepEqual(layout.restore(swapped, active(2)), [0]);
  const newcomer = [{ ...before[0], name: 'D' }, ...before.slice(1)];
  assert.deepEqual(layout.restore(newcomer, active(0)), []);
  const twins = before.map(m => ({ ...m, name: 'Twin' }));
  assert.deepEqual(layout.restore(twins.slice(0, 2), active(1, twins)), []);
  assert.deepEqual(layout.restore(twins.slice().reverse(), active(1, twins)), [1]);
});

test('tiered matching survives VDD renumbering and translation while refusing ambiguous twins', () => {
  const peer = 'vdd-tier';
  const vdds = [0, 1, 2, 3].map(i => ({
    id: 10 + i, name: '\\\\.\\DISPLAY' + (5 + i), isVirtual: true,
    originX: i * 1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: i === 0,
  }));
  layout.place(peer, vdds, [12, 10, 13, 11]);
  layout.remember(peer, vdds, [12, 10, 13, 11], [12, 10, 13, 11]);
  const last = window.TD.peerSetting(layout.LAST_KEY, peer);
  // Renumbered DISPLAY5~8 -> DISPLAY9~12, DPI 100 -> 125, primary moved to slot 1 with Windows origin shift (-1920, 0).
  const shifted = vdds.map((m, i) => ({
    ...m, id: 20 + i, name: '\\\\.\\DISPLAY' + (9 + i), dpiScalePercent: 125,
    isPrimary: i === 1, originX: m.originX - 1920,
  }));
  assert.deepEqual(layout.initial(peer, shifted, 'last', last), { kind: 'split', ids: [22, 20, 23, 21] });
  assert.deepEqual(layout.initial(peer, shifted, 'split'), { kind: 'split', ids: [22, 20, 23, 21] });

  // Ambiguous twins (identical virtual flag, geometry, and origin) must never guess.
  const twins = [
    { id: 30, name: '\\\\.\\DISPLAY9', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 31, name: '\\\\.\\DISPLAY10', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  assert.deepEqual(layout.initial(peer, twins, 'last', last), { kind: 'primary', ids: [30], fallback: 'changed' });
  const twinPeer = 'twins-saved';
  const twinOrig = [
    { id: 1, name: 'VDD', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 2, name: 'VDD', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  layout.remember(twinPeer, twinOrig, [1, 2], [1, 2]);
  assert.deepEqual(layout.initial(twinPeer, twinOrig, 'last', window.TD.peerSetting(layout.LAST_KEY, twinPeer)),
    { kind: 'primary', ids: [1], fallback: 'changed' });
});

test('P2-2: removing primary A from equal-resolution [A,B,C] shifted left must not silently bind [A,B] to [B,C]', () => {
  for (const isVirtual of [false, true]) {
    const peer = 'p22-' + (isVirtual ? 'vdd' : 'phys');
    const abc = [
      { id: 1, name: '\\\\.\\DISPLAY1', isVirtual, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
      { id: 2, name: '\\\\.\\DISPLAY2', isVirtual, originX: 1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
      { id: 3, name: '\\\\.\\DISPLAY3', isVirtual, originX: 3840, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    ];
    layout.remember(peer, abc, [1, 2], [1, 2]);
    const last = window.TD.peerSetting(layout.LAST_KEY, peer);
    // Primary A removed; B becomes primary at x=0 and C shifts left to x=1920 keeping their names DISPLAY2/DISPLAY3.
    const shiftedBC = [
      { id: 12, name: '\\\\.\\DISPLAY2', isVirtual, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
      { id: 13, name: '\\\\.\\DISPLAY3', isVirtual, originX: 1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    ];
    assert.deepEqual(
      layout.initial(peer, shiftedBC, 'last', last),
      { kind: 'primary', ids: [12], fallback: 'changed' },
      'must not silently rebind [A,B] to [B,C] when A was removed',
    );
    // When A returns at its original layout, saved [A,B] still restores cleanly.
    assert.deepEqual(layout.initial(peer, abc, 'last', last), { kind: 'split', ids: [1, 2] });
  }
});

test('P2-3: single active recovery selection with inventory restores exact active panel B under -1920 shift', () => {
  const abc = [
    { id: 1, name: '\\\\.\\DISPLAY5', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 2, name: '\\\\.\\DISPLAY6', isVirtual: true, originX: 1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 3, name: '\\\\.\\DISPLAY7', isVirtual: true, originX: 3840, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  const recovery = { ...layout.snapshot(abc, [2]), inventory: layout.inventory(abc) };
  // All 3 monitors shift by -1920 (B becomes primary at 0) with new IDs [10, 11, 12] and renumbered names DISPLAY9~11.
  const shifted = [
    { id: 10, name: '\\\\.\\DISPLAY9', isVirtual: true, originX: -1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 11, name: '\\\\.\\DISPLAY10', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 12, name: '\\\\.\\DISPLAY11', isVirtual: true, originX: 1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  assert.deepEqual(layout.restore(shifted, recovery), [11], 'active panel B must restore to 11, not C (12)');
});

test('RC #4: DEV-UMPC 4-monitor DISPLAY6..9 -> DISPLAY7..10 sequential renumbering restores all 4 while preserving P2-2 removal and swap guards', () => {
  const peer = 'dev-umpc-shift';
  // Exact live DEV-UMPC 4-monitor geometry (ParsecVDA primary + 3 MttVDD above).
  const before = [
    { id: 0, name: '\\\\.\\DISPLAY9', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 1, name: '\\\\.\\DISPLAY6', isVirtual: true, originX: -640, originY: -1080, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 2, name: '\\\\.\\DISPLAY7', isVirtual: true, originX: 1280, originY: -1080, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 3, name: '\\\\.\\DISPLAY8', isVirtual: true, originX: 3200, originY: -1080, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  layout.place(peer, before, [1, 2, 3, 0]);
  layout.remember(peer, before, [1, 2, 3, 0], [1, 2, 3, 0]);
  const last = window.TD.peerSetting(layout.LAST_KEY, peer);

  // Windows renumbers DISPLAY6..9 -> DISPLAY7..10 while physical coordinates remain 100% identical.
  const shifted = [
    { id: 0, name: '\\\\.\\DISPLAY10', isVirtual: true, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 1, name: '\\\\.\\DISPLAY7', isVirtual: true, originX: -640, originY: -1080, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 2, name: '\\\\.\\DISPLAY8', isVirtual: true, originX: 1280, originY: -1080, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 3, name: '\\\\.\\DISPLAY9', isVirtual: true, originX: 3200, originY: -1080, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  assert.deepEqual(layout.initial(peer, shifted, 'last', last), { kind: 'split', ids: [1, 2, 3, 0] });
  assert.deepEqual(layout.initial(peer, shifted, 'split'), { kind: 'split', ids: [1, 2, 3, 0] });

  // Also with reassigned capture IDs AND uniform translation (primary switch) + overlapping DISPLAY+1 shift.
  const shiftedTranslated = shifted.map((m, i) => ({
    ...m, id: 10 + i, isPrimary: i === 1,
    originX: m.originX + 640, originY: m.originY + 1080,
  }));
  assert.deepEqual(layout.initial(peer, shiftedTranslated, 'last', last), { kind: 'split', ids: [11, 12, 13, 10] });
  assert.deepEqual(layout.initial(peer, shiftedTranslated, 'split'), { kind: 'split', ids: [11, 12, 13, 10] });

  // Removing a monitor (count changed 4 -> 3) must STILL trigger P2-2 safety fallback.
  const removed = shifted.slice(0, 3);
  assert.deepEqual(layout.initial(peer, removed, 'last', last), { kind: 'primary', ids: [0], fallback: 'changed' });

  // Pure permutation/swap of the exact same monitor names must NOT silently rebind.
  const swapped = [
    before[0],
    { ...before[1], name: before[2].name },
    { ...before[2], name: before[1].name },
    before[3],
  ];
  assert.deepEqual(layout.initial(peer, swapped, 'last', last), { kind: 'primary', ids: [0], fallback: 'changed' });

  // Unplugging A@(0,0) and plugging D@(5760,0) while B/C keep their exact (name, coords) must NOT be misclassified as a uniform +1920 shift.
  const linePeer = 'unplug-add-line';
  const abc = [
    { id: 1, name: '\\\\.\\DISPLAY1', isVirtual: false, originX: 0, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 2, name: '\\\\.\\DISPLAY2', isVirtual: false, originX: 1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 3, name: '\\\\.\\DISPLAY3', isVirtual: false, originX: 3840, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  layout.remember(linePeer, abc, [1, 2], [1, 2]);
  const lineLast = window.TD.peerSetting(layout.LAST_KEY, linePeer);
  const bcd = [
    { id: 2, name: '\\\\.\\DISPLAY2', isVirtual: false, originX: 1920, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: true },
    { id: 3, name: '\\\\.\\DISPLAY3', isVirtual: false, originX: 3840, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
    { id: 4, name: '\\\\.\\DISPLAY4', isVirtual: false, originX: 5760, originY: 0, width: 1920, height: 1080, dpiScalePercent: 100, isPrimary: false },
  ];
  assert.deepEqual(layout.initial(linePeer, bcd, 'last', lineLast), { kind: 'primary', ids: [2], fallback: 'changed' });
});

test('showNotice returns the fallback reason once and clears it', () => {
  const toasts = [];
  window.TD.t = s => s;
  window.TD.toast = (msg, kind, opts) => toasts.push({ msg, kind, opts });
  const peer = 'notice-peer';
  assert.equal(layout.notify(peer, 'sess-1', 'unavailable'), true);
  assert.equal(layout.showNotice(peer, 'sess-other'), null);
  assert.equal(layout.showNotice(peer, 'sess-1'), 'unavailable');
  assert.equal(layout.showNotice(peer, 'sess-1'), null);
  assert.equal(toasts.length, 1);
  assert.match(toasts[0].msg, /이전 배치를 불러올 수 없어/);
  assert.equal(layout.notify(peer, 'sess-2', 'changed'), true);
  assert.equal(layout.showNotice(peer, 'sess-2'), 'changed');
  assert.equal(toasts.length, 2);
  assert.match(toasts[1].msg, /모니터 구성이 달라져/);
});

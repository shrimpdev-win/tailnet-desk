'use strict';

const assert = require('node:assert/strict');
const { test } = require('node:test');
const { scenarios, recommend } = require('../scripts/verify/catalog.cjs');

const all = Array.from({ length: 10 }, (_, i) => 'S' + (i + 1));
const app = 'tailnet-desk';
const service = 'tailnet-desk-service';

test('catalog uses stable check identities and complete CI suites', () => {
  assert.deepEqual(Object.keys(scenarios), all);
  const workspace = require('../package.json').scripts['test:workspace'].split(/\s+/);
  const seen = new Map();
  for (const { title, windows, checks } of Object.values(scenarios)) {
    assert.ok(title.trim() && windows.trim() && checks.length);
    assert.equal(new Set(checks.map(c => c.id)).size, checks.length);
    for (const check of checks) {
      assert.match(check.id, /^[a-z][a-z0-9-]*$/);
      assert.ok(['app', 'service', 'viewer', 'shared'].includes(check.host));
      if (seen.has(check.id)) assert.deepEqual(check, seen.get(check.id));
      seen.set(check.id, check);
      if (check.kind === 'rust') {
        assert.ok([app, service, 'tailnet-desk-input', 'tailnet-desk-capture', 'tailnet-desk-tailnet'].includes(check.pkg));
        assert.ok(check.filters.length);
        assert.equal(new Set(check.filters).size, check.filters.length);
        for (const filter of check.filters) assert.match(filter, /^[a-z][a-z0-9_]+$/);
      } else if (check.kind === 'node') {
        assert.deepEqual(Object.keys(check).sort(), ['file', 'host', 'id', 'kind']);
        assert.match(check.file, /^tests\/[a-z0-9-]+\.cjs$/);
        assert.ok(workspace.includes(check.file));
      } else {
        assert.equal(check.kind, 'hooks');
      }
    }
  }
  assert.ok(scenarios.S10.checks.some(c => c.kind === 'hooks'));
});

test('host evidence is independent and the first upload includes the viewer writer', () => {
  for (const id of all.slice(0, 9)) {
    for (const [host, pkg] of [['app', app], ['service', service]]) {
      const proof = scenarios[id].checks.find(c => c.kind === 'rust' && c.host === host && c.pkg === pkg);
      assert.ok(proof, id + ' ' + host);
      if (id === 'S1') assert.ok(proof.filters.includes('fresh_approval_during_recovery_uses_its_own_deadline'));
    }
  }
  const paste = scenarios.S3.checks.filter(c => c.pkg === app).flatMap(c => c.filters);
  assert.ok(paste.includes('a_first_image_paste_cannot_pass_a_discarded_or_refused_upload'));
  assert.ok(paste.includes('viewer_write_first_image_waits_for_layout_ack_but_not_later_controls'));
  assert.ok(scenarios.S3.checks.some(c => c.file === 'tests/paste-sync-order.cjs'));
});

test('F8 reaches input, both hosts, viewer feedback, undo and snap', () => {
  for (const file of [
    '.\\CRATES\\input\\src\\window_move\\candidate.rs',
    'crates/input/src/window_move.rs',
    'crates/service/src/window_move.rs',
    'src-tauri/src/window_move.rs',
    'ui/scripts/window-move.js',
  ]) {
    const result = recommend([file]);
    assert.deepEqual(result.ids, ['S2', 'S5', 'S6', 'S7']);
    assert.equal(result.compatibility, true);
    assert.equal(result.full, false);
  }
  const move = scenarios.S6.checks;
  assert.ok(move.some(c => c.pkg === 'tailnet-desk-input'));
  assert.ok(move.some(c => c.host === 'viewer' && c.filters?.some(f => f.includes('undo'))));
  assert.ok(move.some(c => c.file === 'tests/workspace-browser.cjs'));
});

test('layout consumers and policy consumers stay in scope', () => {
  for (const file of ['src-tauri/src/transport/display.rs', 'crates/service/src/host_worker/display.rs']) {
    const result = recommend([file]);
    assert.equal(result.full, false);
    for (const id of ['S2', 'S3', 'S5']) assert.ok(result.ids.includes(id));
  }
  for (const file of ['ui/scripts/settings.js', 'src-tauri/src/settings_access.rs',
    'crates/service/src/settings_access.rs', 'crates/service/src/store/peer_policy.rs']) {
    assert.deepEqual(recommend([file]).ids, ['S1', 'S4', 'S5', 'S9']);
  }
});

test('both rename endpoints contribute once in scenario order', () => {
  const old = 'crates\\input\\src\\clipboard\\image.rs';
  const next = 'src-tauri/nsis/hooks.nsh';
  const result = recommend([next, old, next]);
  assert.deepEqual(result.ids, ['S2', 'S3', 'S5', 'S8', 'S10']);
  assert.equal(result.full, false);
  assert.equal(result.compatibility, true);
  assert.equal(result.reasons.length, 2);
  assert.equal(recommend([old]).compatibility, true);
});

test('unknown, shared and ambiguous changes cannot narrow or expose paths', () => {
  const known = 'ui/scripts/window-move.js';
  for (const paths of [
    [], null, known, [null], ['Cargo.lock'], ['package-lock.json'], ['crates/input/src/lib.rs'],
    ['crates/protocol/src/window_move.rs'], ['crates/service/src/host_worker/session.rs'],
    ['src-tauri/src/transport.rs'], ['ui/scripts/ipc.js'], ['src-tauri/src/state.rs'],
    [known, 'private/window-move.js'], ['private/old.js', known], [known + ' -> private/new.js'],
    ['C:\\private\\ui\\scripts\\window-move.js'], ['../' + known], ['crates/input/src/window_move/new.rs'],
  ]) {
    const result = recommend(paths);
    assert.deepEqual(result.ids, all);
    assert.equal(result.full, true);
    assert.equal(result.compatibility, true);
    assert.ok(result.reasons.length);
    assert.doesNotMatch(result.reasons.join(' '), /private/i);
  }
});

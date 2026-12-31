'use strict';

const assert = require('node:assert/strict');
const { test } = require('node:test');
const { scenarios } = require('../scripts/verify/catalog.cjs');
const { jobsFor, judge } = require('../scripts/verify/run.cjs');
const { nativeJobs } = require('../scripts/verify/native.cjs');

test('jobsFor merges Rust checks by package without repeating checks or filters', () => {
  const ids = ['S6', 'S7'];
  const jobs = jobsFor([...ids, ...ids], 'rust');
  const selected = ids.flatMap(id => scenarios[id].checks).filter(c => c.kind === 'rust');
  const expected = Map.groupBy(selected, c => c.pkg);
  assert.ok(expected.size);
  assert.equal(jobs.length, expected.size);
  for (const { kind, pkg, checks, filters } of jobs) {
    assert.equal(kind, 'rust');
    const group = expected.get(pkg);
    assert.ok(group, pkg);
    assert.deepEqual(checks.map(c => c.id).sort(), [...new Set(group.map(c => c.id))].sort());
    assert.deepEqual([...filters].sort(), [...new Set(group.flatMap(c => c.filters))].sort());
    expected.delete(pkg);
  }
});

test('a service retry leaves the successful viewer and app out of the queue', () => {
  const selected = jobsFor(['S1', 'S2', 'S3', 'S5', 'S9'], 'service');
  assert.deepEqual(selected.map(job => job.pkg), ['tailnet-desk-service']);
  assert.ok(selected[0].filters.includes('fresh_approval_during_recovery_uses_its_own_deadline'));
  assert.ok(selected[0].filters.includes('pre_downgrade_ticket_can_resume_only_as_viewer'));
});

test('jobsFor rejects empty and unknown selections without broadening scope', () => {
  assert.throws(() => jobsFor([]));
  assert.throws(() => jobsFor(['S6', 'toString']));
  assert.throws(() => jobsFor(['S6'], 'unknown-check'));
});

const rust = { kind: 'rust', filters: ['move', 'undo'] };
const moved = 'test viewer::move ... ok';
const undone = 'test viewer::undo ... ok';
const summary = n => `test result: ok. ${n} passed; 0 failed; 0 ignored; 0 measured; 3 filtered out`;
const libtest = (...lines) => judge(rust, 0, lines.join('\r\n'));

test('libtest requires exact cases and a matching nonzero total', () => {
  assert.deepEqual(libtest(moved, undone, summary(2)), { status: 'pass', count: 2 });
  assert.equal(libtest('running 0 tests', summary(0)).status, 'inconclusive');
  assert.equal(libtest(moved, undone, summary(0)).issue, 'invalid-count');
  assert.deepEqual(libtest(moved, summary(1)), {
    status: 'inconclusive', issue: 'missing-case', first: 'undo',
  });
  assert.deepEqual(libtest(moved, 'test viewer::undo ... ignored, manual'), {
    status: 'inconclusive', issue: 'ignored', first: 'undo',
  });
});

test('libtest rejects extra substring matches and repeated leaf names', () => {
  for (const extra of ['move_again', 'move']) {
    assert.deepEqual(libtest(moved, undone, `test host::${extra} ... ok`, summary(3)), {
      status: 'inconclusive', issue: 'unexpected-or-duplicate-case',
    });
  }
});

const suite = { kind: 'node', file: 'tests/workspace-browser.cjs' };
const tap = '# tests 2\n# pass 2\n# skipped 0\n';
const report = ran => ({ cases: ['move', 'undo'], ran });
const complete = report([['undo', 0], ['move', 12]]);

test('a targeted pass never counts for another case or for a full browser run', () => {
  const one = '# tests 1\n# pass 1\n';
  const [job] = jobsFor(['S4'], 'node-settings-protection', 'move');
  const ran = report([['move', 0]]);
  assert.deepEqual(judge(job, 0, one, ran), { status: 'pass', count: 1 });
  for (const evidence of [report([]), report([['undo', 0]]), complete, { cases: ['undo'], ran: ran.ran }]) {
    assert.equal(judge(job, 0, one, evidence).status, 'inconclusive');
  }
  assert.equal(judge(job, 0, tap, ran).status, 'inconclusive');
  assert.equal(judge({ ...job, caseName: undefined }, 0, one, ran).status, 'inconclusive');
  assert.throws(() => jobsFor(['S4'], 'node', 'move'));
  assert.throws(() => jobsFor(['S4'], 'node-settings-protection', ''));
  assert.throws(() => jobsFor(['S3'], 'node-paste-sync-order', 'move'));
  assert.throws(() => jobsFor(['S4'], 'settings-app', 'move'));
});

test('the isolated runner never starts unrelated ignored cases or combines WebView event loops', () => {
  const jobs = nativeJobs(['S2', 'S8', 'S6', 'S2', 'S8']);
  const windows = jobs.filter(job => job.pkg === 'tailnet-desk');
  assert.equal(windows.length, 2);
  for (const job of jobs) {
    const exact = job.command.indexOf('--exact');
    assert.ok(exact > job.command.indexOf('--') && job.command.includes('--ignored'));
    const names = job.command.filter(arg => arg.includes('::'));
    assert.deepEqual(names.map(name => name.split('::').at(-1)), job.filters);
    if (job.pkg === 'tailnet-desk-capture') {
      assert.deepEqual(names, ['memory::desktop::constrained_capture_survives_windows_job_limit']);
    } else {
      assert.ok(names.every(name => name.startsWith('viewer::tests::') || name.startsWith('window_move::candidate::')));
    }
  }
  assert.ok(windows.every(job => job.filters.length === 1));
  assert.equal(jobs.filter(job => job.pkg === 'tailnet-desk-capture').length, 1);
  assert.ok(!nativeJobs(['S6']).some(job => job.pkg === 'tailnet-desk-capture'));
  assert.throws(() => nativeJobs(['S8', 'S10']));
  assert.throws(() => nativeJobs([]));
});

test('TND_RAN must cover each declared case exactly once even with passing TAP', () => {
  assert.equal(judge(suite, 0, tap, complete).status, 'pass');
  for (const parts of [
    null, { cases: [], ran: [] }, report([['move', 12]]),
    report([['move', 12], ['move', 0]]), report([['move', 12], ['other', 0]]),
    { cases: ['move', 'move'], ran: [['move', 12]] },
  ]) {
    assert.equal(judge(suite, 0, tap, parts).status, 'inconclusive');
  }
});

test('TND_RAN requires a finite nonnegative duration for every completed case', () => {
  for (const row of [['undo'], ['undo', null], ['undo', '0'], ['undo', -1], ['undo', Infinity]]) {
    assert.equal(judge(suite, 0, tap, report([['move', 12], row])).status, 'inconclusive');
  }
});

test('TAP totals cannot hide skipped or empty runs', () => {
  const job = { kind: 'node', file: 'tests/frame-decoder.cjs' };
  assert.equal(judge(job, 0, tap).status, 'pass');
  assert.equal(judge(job, 0, '# tests 2\n# pass 1\n# skipped 1\n').status, 'inconclusive');
  assert.equal(judge(job, 0, '# tests 0\n# pass 0\n').status, 'inconclusive');
});

for (const [file, marker] of [
  ['tests/quick-actions.cjs', 'Quick actions passed: drawer, pinned'],
  ['tests/paste-sync-order.cjs', 'paste-sync-order.cjs OK'],
  ['tests/v13-loupe-filters.cjs', 'Summary: 15/15 passed'],
  ['tests/viewer-tools.cjs', 'Viewer tools passed: all toggles'],
  ['tests/pane-drag.cjs', 'Pane insertion, keyboard and drag passed.'],
  ['tests/prelogin-settings.cjs', 'prelogin-settings.cjs OK'],
  ['tests/update-check.cjs', 'update-check.cjs OK'],
  ['tests/v13-integration-wiring.cjs', 'ALL v1.3 integration wiring checks passed!'],
]) {
  test(`${file} requires its own completion line`, () => {
    const job = { kind: 'node', file };
    assert.equal(judge(job, 0, `# ${marker}\r\n${tap}`).status, 'pass');
    assert.equal(judge(job, 0, tap).status, 'inconclusive');
    assert.equal(judge(job, 0, `# Expected: ${marker}\n${tap}`).status, 'inconclusive');
  });
}

test('a stopped child overrides otherwise complete evidence', () => {
  const interrupted = { status: 'inconclusive', issue: 'interrupted' };
  assert.deepEqual(judge(rust, null, [moved, undone, summary(2)].join('\n')), interrupted);
  assert.deepEqual(judge(suite, null, tap, complete), interrupted);
});

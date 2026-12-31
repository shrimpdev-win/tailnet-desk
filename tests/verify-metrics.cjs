'use strict';

const assert = require('node:assert/strict');
const { test } = require('node:test');
const { compare } = require('../scripts/verify/metrics.cjs');

function batch(tag, scale = 1) {
  return ['app', 'service'].flatMap(host => Array.from({ length: 5 }, (_, i) => [100, 10, 20].map((time, j) => ({
    scenario: `S${i + 1}`, host, environment: 'e'.repeat(64), protocol: 'f'.repeat(64),
    build: tag.repeat(64), runId: `private-${tag}-${host}-${i}-${j}`, source: 'run', status: 'pass',
    elapsedMs: time * scale, handsOnMs: [1, 3, 2][j] * scale,
  }))).flat());
}

function measured(tag, scale) {
  return batch(tag, scale).map(row => ({ ...row, duplicate: false }));
}

test('empty inputs need three runs on each side of all ten required cases', () => {
  const { diagnostics } = compare([], []);
  assert.equal(diagnostics.remaining, 60);
  assert.deepEqual(diagnostics.blockers, []);
  assert.deepEqual(diagnostics.remainingByCondition, ['S1', 'S2', 'S3', 'S4', 'S5'].flatMap(scenario =>
    ['app', 'service'].map(host => ({ scenario, host, baseline: 3, candidate: 3 }))));
});

test('sums independent case medians, including even samples and regressions', () => {
  const before = batch('a');
  before.push({ ...before[0], runId: 'fourth', elapsedMs: 30, handsOnMs: 4 });
  const report = compare(before.map(Object.freeze), batch('b', 2));
  assert.equal(report.complete, true);
  assert.deepEqual(report.cases[0].baseline.median, { elapsedMs: 25, handsOnMs: 2.5 });
  assert.deepEqual(report.totals.baseline, { elapsedMs: 205, handsOnMs: 20.5 });
  assert.deepEqual(report.totals.candidate, { elapsedMs: 400, handsOnMs: 40 });
  assert.equal(report.improvement.elapsedMs, -195 / 205);
  assert.equal(report.diagnostics.remaining, 0);
  assert.equal(report.improvement.duplicate, null);
  assert.doesNotMatch(JSON.stringify(report), /private|[a-f0-9]{64}/);
  assert.deepEqual(JSON.parse(JSON.stringify(report)), report);
});

test('joined and reused references cannot supply missing runs or consume real IDs', () => {
  const rows = batch('b');
  const last = rows.pop();
  const input = [{ ...rows[0], source: 'joined' }, ...rows, rows[0], { ...last, source: 'reused' }];
  const report = compare(batch('a'), input);
  assert.equal(report.cases.at(-1).candidate.samples, 2);
  assert.equal(report.cases.at(-1).candidate.median, null);
  assert.equal(report.stats.candidate.started.count, 29);
  assert.equal(report.stats.candidate.repeated, 1);
  assert.equal(report.stats.candidate.joined.elapsedMs, 100);
  assert.equal(report.stats.candidate.reused.elapsedMs, 20);
  assert.deepEqual(report.missing, []);
  assert.equal(report.diagnostics.remaining, 1);
  assert.deepEqual(report.diagnostics.remainingByCondition.filter(item => item.baseline || item.candidate),
    [{ scenario: 'S5', host: 'service', baseline: 0, candidate: 1 }]);
  assert.deepEqual(report.diagnostics.blockers, []);
  assert.equal(report.totals.baseline, null);
  assert.equal(report.improvement.elapsedMs, null);
});

test('requires full coverage, matching conditions and one distinct build per side', () => {
  assert.deepEqual(compare([], []).missing, ['S1', 'S2', 'S3', 'S4', 'S5']);
  for (const patch of [{ host: 'service' }, { environment: 'c'.repeat(64) },
    { protocol: 'd'.repeat(64) }, { build: 'c'.repeat(64) }]) {
    const rows = batch('b');
    Object.assign(rows[0], patch);
    assert.equal(compare(batch('a'), rows).complete, false);
  }
  const same = batch('b').map(row => ({ ...row, build: 'a'.repeat(64) }));
  assert.equal(compare(batch('a'), same).distinctBuilds, false);
  const apps = tag => batch(tag).filter(row => row.host === 'app');
  assert.equal(compare(apps('a'), apps('b')).complete, false);
  assert.equal(compare(apps('a'), batch('b')).complete, false);
});

test('separate environments and protocols cannot fill a missing third run', () => {
  for (const field of ['environment', 'protocol']) {
    const after = batch('b');
    after[0][field] = 'c'.repeat(64);
    const report = compare(batch('a'), after);
    assert.equal(report.complete, false);
    assert.deepEqual(report.missing, []);
    assert.deepEqual(report.diagnostics.remainingByCondition.filter(item => item.scenario === 'S1' && item.host === 'app'), [
      { scenario: 'S1', host: 'app', baseline: 3, candidate: 2 },
      { scenario: 'S1', host: 'app', baseline: 0, candidate: 1 },
    ]);
    assert.equal(report.diagnostics.remaining, 6);
    assert.doesNotMatch(JSON.stringify(report.diagnostics), /private|[a-f0-9]{64}/);
  }
});

test('full sample counts do not conceal blockers that more passes cannot resolve', () => {
  const before = batch('a');
  const after = batch('b');
  const mixed = batch('b');
  mixed[0].build = 'c'.repeat(64);
  for (const [rows, blocker] of [
    [mixed, 'mixed-builds'],
    [after.map(row => ({ ...row, build: before[0].build })), 'same-build'],
    [[...after, { ...after[0], host: 'viewer', runId: 'extra' }], 'unsupported-host'],
    [[...after, { ...after[0], status: 'fail', runId: 'failure' }], 'unsuccessful-run'],
  ]) {
    const report = compare(before, rows);
    assert.equal(report.complete, false);
    assert.equal(report.diagnostics.remaining, 0);
    assert.deepEqual(report.diagnostics.blockers, [blocker]);
  }
});

test('coverage needs paired samples for each role and rejects unmatched extra groups', () => {
  const before = batch('a');
  const after = batch('b', 0.5);
  assert.deepEqual(compare(before, after.slice(3)).missing, ['S1']);
  const other = after.slice(0, 3).map(row => ({
    ...row, environment: 'c'.repeat(64), runId: row.runId + '-other',
  }));
  assert.deepEqual(compare(before, [...other, ...after.slice(3)]).missing, ['S1']);
  const report = compare(before, [...after, ...other]);
  assert.deepEqual(report.missing, []);
  assert.equal(report.complete, false);
  assert.deepEqual(report.totals, { baseline: null, candidate: null });
  assert.deepEqual(report.improvement, { elapsedMs: null, handsOnMs: null, duplicate: null });
});

test('even fully paired viewer or shared runs block S1-S5 savings', () => {
  for (const host of ['viewer', 'shared']) {
    const mixed = rows => rows.concat(rows.slice(0, 3).map(row => ({
      ...row, host, runId: row.runId + '-extra',
    })));
    const report = compare(mixed(batch('a')), mixed(batch('b', 0.5)));
    assert.equal(report.cases.find(item => item.host === host).comparable, false);
    assert.equal(report.complete, false);
    assert.deepEqual(report.improvement, { elapsedMs: null, handsOnMs: null, duplicate: null });
  }
});

test('whitespace cannot turn a repeated run into a third sample or hide conflicts', () => {
  const [first, second] = batch('a');
  const again = { ...first, runId: ' ' + first.runId + ' ', retry: false, duplicate: false };
  const report = compare([first, second, again], []);
  assert.equal(report.stats.baseline.repeated, 1);
  assert.equal(report.cases[0].baseline.samples, 2);
  assert.equal(report.cases[0].baseline.median, null);
  assert.throws(() => compare([first], [again]), /Conflicting run ID/);
});

test('unsuccessful attempts block savings even with enough passes and retain costs', () => {
  const rows = batch('b', 0.5);
  const extra = [
    { status: 'fail' }, { status: 'fail', retry: true }, { status: 'not-run' },
    ...['tool', 'environment', 'product', undefined].map(reason => ({ status: 'inconclusive', reason })),
  ].map((patch, i) => ({ ...rows[0], ...patch, runId: String(i) }));
  for (const row of extra) assert.equal(compare(batch('a'), [...rows, row]).improvement.elapsedMs, null);
  const { stats: { candidate: stats } } = compare(batch('a'), [...rows, ...extra]);
  assert.equal(stats.firstFailure.count, 1);
  assert.equal(stats.fail.elapsedMs, 100);
  assert.equal(stats.retry.handsOnMs, 0.5);
  assert.equal(stats['not-run'].count, 1);
  assert.equal(stats.inconclusive.count, 4);
  assert.equal(stats.unknown.count, 1);
  assert.equal(stats.unstable.elapsedMs, 100);
  assert.equal(stats.unstableRate, 2 / 36);
});

test('separates extra work and excludes S6-S10 from time and duplicate reductions', () => {
  const rows = measured('a');
  rows.push({ ...rows[0], runId: 'duplicate', duplicate: true });
  const after = measured('b', 0.5);
  after.push({ ...after[0], runId: 'retry', retry: true },
    { ...after[0], runId: 'other', scenario: 'S10', duplicate: true, status: 'fail' });
  const report = compare(rows, after);
  assert.equal(report.stats.candidate.duplicate.count, 1);
  assert.equal(report.cases[0].candidate.samples, 3);
  assert.deepEqual(report.improvement, { elapsedMs: 0.5, handsOnMs: 0.5, duplicate: 1 });
  after[1].retry = true;
  assert.equal(compare(rows, after).complete, false);
});

test('only explicit duplicate measurements support savings, including a measured zero', () => {
  const before = measured('a');
  const after = measured('b', 0.5);
  assert.equal(compare(before, after).improvement.duplicate, null);
  before.push({ ...before[0], runId: 'extra', duplicate: true });
  const references = ['joined', 'reused'].map(source => ({ ...after[0], source, duplicate: undefined }));
  const outside = { ...after[0], scenario: 'S6', runId: 'outside', duplicate: undefined };
  assert.equal(compare(before, [...references, outside, ...after]).improvement.duplicate, 1);
  assert.equal(compare(before, [...after, { ...after[0], runId: 'duplicate', duplicate: true }]).improvement.duplicate, 0);
  assert.equal(compare(before, [...after, { ...after[0], runId: 'fourth' }]).improvement.duplicate, null);
  const retry = { ...after[0], runId: 'retry', retry: true, duplicate: undefined };
  assert.equal(compare(before, [...after, retry]).improvement.duplicate, null);
  for (const rows of [before, after]) {
    const [first, ...rest] = rows;
    const unknown = { ...first, runId: ` ${first.runId} ` };
    delete unknown.duplicate;
    for (const input of [[unknown, ...rest], [unknown, ...rows], [...rows, unknown]]) {
      const report = rows === before ? compare(input, after) : compare(before, input);
      assert.equal(report.complete, true);
      assert.deepEqual(report.improvement, { elapsedMs: 0.5, handsOnMs: 0.5, duplicate: null });
    }
  }
});

test('zero denominators stay null independently', () => {
  const rows = batch('a').map(row => ({ ...row, handsOnMs: 0 }));
  assert.deepEqual(compare(rows, batch('b')).improvement, { elapsedMs: 0, handsOnMs: null, duplicate: null });
  assert.equal(compare(batch('a', 0), batch('b')).improvement.elapsedMs, null);
  assert.equal(compare([], []).stats.baseline.unstableRate, null);
});

test('rejects conflicting IDs and malformed inputs without echoing values', () => {
  const [row] = batch('a');
  for (const invalid of [Object.assign([], row), Object.assign(() => {}, row)]) {
    assert.throws(() => compare([invalid], []), /^TypeError: Invalid verification sample$/);
  }
  for (const patch of [{ elapsedMs: Infinity }, { handsOnMs: -1 }, { retry: 1 }, { scenario: 'S11' },
    { duplicate: null }, { host: 'private' },
    { build: 'private' }, { source: 'private' }, { runId: ' ' }, { status: 'private' }]) {
    assert.throws(() => compare([{ ...row, ...patch }], []), /^TypeError: Invalid verification sample$/);
  }
  assert.throws(() => compare([row, { ...row, status: 'fail' }], []), /Conflicting run ID/);
  assert.throws(() => compare([row], [row]), /Conflicting run ID/);
});

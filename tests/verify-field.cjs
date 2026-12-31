'use strict';

const assert = require('node:assert/strict');
const { describeField, evaluateField, preflight } = require('../scripts/verify/field.cjs');

const candidate = {
  id: 'a'.repeat(64), version: '1.5.0', setupSha256: 'b'.repeat(64),
  appSha256: 'c'.repeat(64), serviceSha256: 'd'.repeat(64),
};
const prior = { version: '1.4.3', appSha256: 'e'.repeat(64), serviceSha256: 'f'.repeat(64) };
const identity = {
  candidateId: candidate.id, setupSha256: candidate.setupSha256,
  runId: '12345678-1234-4321-8123-123456789abc',
};

function probe(target, service = true) {
  return {
    status: 'ok', windowsVersion: '10.0.26100', gpuDrivers: ['32.0.15.1234'],
    interactive: true, foreground: true, inputDown: false, clipboard: 'empty', freeMiB: 4096,
    app: target ? { state: 'running', version: target.version, sha256: target.appSha256 } : { state: 'absent' },
    service: !target ? { state: 'absent' } : service
      ? { state: 'running', version: target.version, sha256: target.serviceSha256.toUpperCase() }
      : { state: 'stopped' },
    screens: [
      { x: 0, y: 0, primary: true, width: 1920, height: 1080, dpi: 96, scale: 100 },
      { x: -2560, y: -360, primary: false, width: 2560, height: 1440, dpi: 120, scale: 125 },
    ],
  };
}

function session(scenario = 'S3', host = 'app') {
  const task = describeField(scenario, host);
  const record = { ...identity, scenario, host, state: 'completed' };
  for (const phase of ['preconditions', 'observations', 'cleanup']) {
    record[phase] = task[phase].map(name => ({ name, result: 'pass' }));
  }
  if (scenario === 'S10') {
    record.prior = { ...prior };
    record.before = { fresh: probe(null), upgrade: probe(prior), rollback: probe(prior) };
    record.after = { fresh: probe(candidate), upgrade: probe(candidate), rollback: probe(prior) };
  } else {
    record.before = { viewer: probe(candidate, false), host: probe(candidate, host === 'service') };
    record.after = structuredClone(record.before);
    record.after.viewer.screens.reverse();
    record.after.host.clipboard = 'present';
  }
  return record;
}

function check(record, status = 'inconclusive', target = candidate) {
  const result = evaluateField(target, record);
  assert.equal(result.status, status);
  assert.ok(result.issues.every(issue => typeof issue === 'string'));
  assert.equal(result.issues.length > 0, ['fail', 'inconclusive'].includes(status));
  assert.ok(!JSON.stringify(result).includes('private-value'));
  return result;
}

for (let i = 1; i <= 10; i++) {
  for (const host of i === 10 ? ['shared'] : ['app', 'service']) {
    const record = session('S' + i, host);
    const result = check(record, 'pass');
    assert.deepEqual(preflight(candidate, record), []);
    check({ ...record, observations: record.observations.slice().reverse() });
    assert.equal(result.runId, identity.runId);
    assert.equal(result.candidateId, identity.candidateId);
    assert.equal(result.setupSha256, identity.setupSha256);
    for (const phase of ['preconditions', 'observations', 'cleanup']) {
      const rows = record[phase];
      check({ ...record, [phase]: rows.slice(1) });
      check({ ...record, [phase]: [rows[0], ...rows] });
      check({ ...record, [phase]: [...rows, { name: 'private-value', result: 'pass' }] });
      for (const value of ['not-run', 'inconclusive', 'private-value', null, 'fail']) {
        rows[0].result = value;
        check(record, phase === 'observations' && value === 'fail' ? 'fail' : 'inconclusive');
      }
      rows[0].result = 'pass';
    }
  }
}

check(null, 'not-run');
const skipped = { ...identity, scenario: 'S1', host: 'app', state: 'not-run' };
check(skipped, 'not-run');
check({ ...skipped, observations: [] });
for (const state of ['stopped', 'tool-error', 'not-run', undefined]) check({ ...session(), state });
for (const key of ['candidateId', 'setupSha256', 'runId', 'host', 'scenario']) {
  check({ ...session(), [key]: 'private-value' });
}
for (const key of ['id', 'setupSha256', 'appSha256', 'serviceSha256']) {
  check(session(), 'inconclusive', { ...candidate, [key]: candidate[key].toUpperCase() });
}
check({ ...session(), setupSha256: prior.appSha256 });
check({ ...session(), candidateId: prior.appSha256 });
assert.throws(() => describeField('S10', 'app'), TypeError);
assert.throws(() => describeField('S1', 'shared'), TypeError);
assert.throws(() => describeField('__proto__', 'service'), TypeError);

const paste = session();
const stale = paste.observations.find(row => row.name === 'refusedPasteLeavesNoStaleContent');
stale.result = 'fail';
paste.observations.at(-1).result = 'fail';
assert.equal(check(paste, 'fail').firstMismatch, stale.name);
paste.cleanup[0].result = 'fail';
assert.equal(check(paste).firstMismatch, stale.name);

for (const side of ['viewer', 'host']) {
  for (const phase of ['before', 'after']) {
    for (const change of [{ inputDown: true }, { status: 'unavailable' }, { foreground: false },
      { app: { state: 'stopped' } }, { app: probe(prior).app }, { service: probe(prior).service }]) {
      const record = session('S3', 'service');
      Object.assign(record[phase][side], change);
      check(record);
    }
  }
  const dirty = session();
  dirty.before[side].clipboard = 'present';
  check(dirty);
}
const receiver = session();
receiver.before.host.service = probe(candidate).service;
check(receiver);
const stopped = session('S5', 'service');
stopped.after.host.service = { state: 'stopped' };
check(stopped);
check({ ...session('S5', 'service'), observations: session('S5').observations });

for (const host of ['app', 'service']) {
  for (const [scenario, prerequisite] of [
    ['S2', 'remoteDisplayPairSelectable'],
    ['S2', 'physicalAndVirtualDisplays'],
    ['S6', 'remoteDisplayPairSelectable'],
    ['S6', 'actualKakaoTalkAvailable'],
    ['S7', 'remoteDisplayPairSelectable'],
    ['S7', 'newSessionBeforeFirstDrag'],
    ['S7', 'blockSnapEnabled'],
    ['S9', 'realTaggedTestPeersAvailable'],
    ['S9', 'overlapAndRevocationTestReady'],
  ]) {
    const record = session(scenario, host);
    const index = record.preconditions.findIndex(row => row.name === prerequisite);
    assert.notEqual(index, -1);
    for (const result of ['not-run', 'inconclusive', 'fail']) {
      record.preconditions[index].result = result;
      assert.ok(preflight(candidate, record).includes('Unverified prerequisite: ' + prerequisite));
      assert.ok(check(record).issues.includes('preconditions unverified: ' + prerequisite));
    }
    record.preconditions.splice(index, 1);
    assert.ok(preflight(candidate, record).includes('Unverified prerequisite: ' + prerequisite));
    assert.ok(check(record).issues.includes('preconditions missing: ' + prerequisite));
  }
}

const move = session('S6');
move.observations.find(row => row.name.includes('KakaoTalk')).name = 'substitute';
check(move);
for (const scenario of ['S2', 'S6']) {
  const record = session(scenario);
  for (const phase of ['before', 'after']) Object.assign(record[phase].host.screens[1], { dpi: 96, scale: 100 });
  assert.ok(check(record).issues.includes('before.host: Mixed host monitor scales required'));
}

for (const scenario of ['S2', 'S6', 'S7']) {
  const reordered = session(scenario);
  const rows = reordered.preconditions;
  const index = rows.findIndex(row => row.name === 'remoteDisplayPairSelectable');
  const next = { S2: 'physicalAndVirtualDisplays', S6: 'actualKakaoTalkAvailable', S7: 'newSessionBeforeFirstDrag' };
  assert.equal(rows[index + 1].name, next[scenario]);
  [rows[index], rows[index + 1]] = [rows[index + 1], rows[index]];
  assert.ok(preflight(candidate, reordered).includes('Unverified prerequisite: remoteDisplayPairSelectable'));
  check(reordered);

  const restored = session(scenario, 'service');
  for (const phase of ['before', 'after']) {
    const { viewer, host } = restored[phase];
    viewer.screens = [{ width: 1280, height: 720, dpi: 96, scale: 100 }];
    const [primary] = host.screens;
    if (scenario === 'S7') host.screens.pop();
    host.screens.push({ ...primary, x: 1920, primary: false });
  }
  restored.after.host.screens.reverse();
  assert.deepEqual(preflight(candidate, restored), []);
  check(restored, 'pass');
  for (const change of [{ x: 1921 }, { y: 1 }, { x: 0, y: -1080 }]) {
    const moved = structuredClone(restored);
    Object.assign(moved.after.host.screens[0], change);
    const gap = scenario === 'S7' && change.x === 1921;
    assert.deepEqual(check(moved).issues, [gap ? 'after.host: Shared host monitor edge required' : 'host environment changed']);
  }

  for (const mutate of [
    ([a]) => { delete a.x; },
    ([, b]) => { delete b.y; },
    ([, b]) => { delete b.primary; },
    ([a]) => { a.primary = false; },
    ([, b]) => { b.primary = true; },
    ([, b]) => { b.primary = 0; },
    ([a]) => { a.x = 1; },
    ([, b]) => { b.x = 'private-value'; },
    ([, b]) => { b.y = -0.5; },
    ([, b]) => { b.x = -2147483649; },
    ([, b]) => { b.y = 2147483647; },
    ([, b]) => { b.width = 0; },
    ([, b]) => { b.height = 1.5; },
    ([, b]) => { b.scale = 100; },
    ([, b]) => { b.x++; },
    screens => { screens.push({ ...screens[1] }); },
  ]) {
    const invalid = session(scenario);
    mutate(invalid.before.host.screens);
    invalid.after.host.screens = structuredClone(invalid.before.host.screens);
    assert.ok(preflight(candidate, invalid).some(issue => issue.startsWith('before.host:')));
    assert.ok(check(invalid).issues.some(issue => issue.startsWith('after.host:')));
  }
}

// The secondary output is 2560 x 1440; the primary spans (0,0) to (1920,1080).
for (const [x, y] of [[-2561, 0], [0, 1081], [-2560, -1440], [1920, 1080], [1920, -1441]]) {
  const record = session('S7');
  for (const phase of ['before', 'after']) Object.assign(record[phase].host.screens[1], { x, y });
  assert.deepEqual(preflight(candidate, record), ['before.host: Shared host monitor edge required']);
  assert.deepEqual(check(record).issues, [
    'before.host: Shared host monitor edge required', 'after.host: Shared host monitor edge required',
  ]);
}

for (const [x, y] of [[-2560, -1439], [1919, -1440], [1920, 1079], [-2559, 1080]]) {
  const record = session('S7');
  Object.assign(record.before.host.screens[1], { x, y });
  record.after.host.screens = structuredClone(record.before.host.screens).reverse();
  assert.deepEqual(preflight(candidate, record), []);
  check(record, 'pass');
}

// Only the two non-primary outputs share a boundary.
const multi = session('S7', 'service');
for (const phase of ['before', 'after']) {
  const screens = multi[phase].host.screens;
  screens[1].x = -2561;
  screens.push({ ...screens[1], y: 1080 });
}
assert.deepEqual(preflight(candidate, multi), []);
check(multi, 'pass');

const drag = session('S7');
for (const name of ['firstDragCrossesRealEdgeWithoutSnap', 'originalBehaviorAfterRelease',
  'originalBehaviorAfterCancel', 'originalBehaviorAfterDisconnect']) {
  check({ ...drag, observations: drag.observations.filter(row => row.name !== name) });
}
drag.after.host.screens.pop();
check(drag);
const oneScreen = session('S7');
for (const step of ['before', 'after']) oneScreen[step].host.screens.pop();
check(oneScreen);
const resourceVersion = session('S1');
resourceVersion.before.host.app.version += '.0';
check(resourceVersion, 'pass');
const changedDriver = session('S7');
changedDriver.after.host.gpuDrivers = ['30.0.0.1'];
check(changedDriver);
const partial = session('S3');
partial.before.host.clipboard = 'present';
assert.ok(preflight(candidate, partial).includes('before.host: Clipboard unknown or not fresh'));

for (const invalid of [null, { ...candidate, serviceSha256: candidate.appSha256 },
  { ...candidate, setupSha256: candidate.serviceSha256 }]) {
  const record = session();
  assert.deepEqual(preflight(invalid, record), ['Invalid candidate']);
  check(record, 'inconclusive', invalid);
}

// An internally consistent prior installation is still invalid if its
// executable hashes identify this candidate or the same file in both roles.
for (const patch of [{ appSha256: prior.serviceSha256 }, { appSha256: candidate.appSha256 },
  { appSha256: candidate.serviceSha256 }, { serviceSha256: candidate.serviceSha256 },
  { serviceSha256: candidate.appSha256 }, { serviceSha256: candidate.setupSha256 }]) {
  const record = session('S10', 'shared');
  Object.assign(record.prior, patch);
  record.before.upgrade = record.before.rollback = record.after.rollback = probe(record.prior);
  assert.deepEqual(preflight(candidate, record), ['Invalid prior public release']);
  assert.ok(check(record).issues.includes('Invalid prior public release'));
}

for (const phase of ['before', 'after']) {
  for (const key of ['fresh', 'upgrade', 'rollback']) {
    const record = session('S10', 'shared');
    delete record[phase][key];
    check(record);
  }
}
for (const mutate of [
  r => { r.before.fresh = probe(prior); },
  r => { r.before.fresh.inputDown = true; },
  r => { r.before.upgrade = probe(candidate); },
  r => { r.after.upgrade = probe(prior); },
  r => { r.after.rollback = probe(candidate); },
  r => { r.after.rollback.service.state = 'stopped'; },
  r => { r.after.rollback.app.sha256 = candidate.appSha256; },
  r => { r.prior = candidate; r.before.upgrade = r.before.rollback = r.after.rollback = probe(candidate); },
]) {
  const record = session('S10', 'shared');
  mutate(record);
  check(record);
}

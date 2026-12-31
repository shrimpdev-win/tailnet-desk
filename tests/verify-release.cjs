'use strict';

const assert = require('node:assert/strict');
const { randomUUID } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const { PassThrough } = require('node:stream');
const { digest, fileHash } = require('../scripts/verify/source.cjs');
const { candidateFrom, tasks, decide, fieldResults, fieldDir } = require('../scripts/verify/release.cjs');
const { describeField } = require('../scripts/verify/field.cjs');
const { collect } = require('../scripts/verify/session.cjs');
const { main } = require('../scripts/verify.cjs');

const current = { revision: '1'.repeat(40), tree: '2'.repeat(64), version: '1.5.0', required: ['3'.repeat(40)] };
const ci = { status: 'pass', misses: [] };
const local = [{ ...current, runId: randomUUID(), status: 'pass', checks: [{ id: 'nsis-hooks' }] }];

function fixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'td-manifest-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const setup = path.join(dir, 'setup');
  fs.writeFileSync(setup, Buffer.alloc(1024 * 1024 + 5, 7));
  const manifest = path.join(dir, 'manifest.json');
  const inputs = { ...current, buildId: randomUUID(), setupSha256: fileHash(setup),
    appSha256: '4'.repeat(64), serviceSha256: '5'.repeat(64) };
  fs.writeFileSync(manifest, JSON.stringify({ id: digest(inputs), ...inputs }));
  return { manifest, setup, dir, candidate: candidateFrom(manifest) };
}

test('a changed inclusion list or binary must not inherit a candidate identity', t => {
  const { manifest, candidate } = fixture(t);
  for (const change of [{ required: [] }, { serviceSha256: candidate.appSha256 }, { buildId: randomUUID() }]) {
    fs.writeFileSync(manifest, JSON.stringify({ ...candidate, ...change }));
    assert.throws(() => candidateFrom(manifest), /Invalid candidate/);
  }
  const { id, ...inputs } = candidate;
  for (const change of [{ serviceSha256: inputs.appSha256 }, { serviceSha256: inputs.setupSha256 },
    { appSha256: inputs.setupSha256 }]) {
    const altered = { ...inputs, ...change };
    fs.writeFileSync(manifest, JSON.stringify({ ...altered, id: digest(altered) }));
    assert.throws(() => candidateFrom(manifest), /Invalid candidate/);
  }
});

test('gate requires the actual setup, both hosts, all field tasks, local hooks and complete CI together', t => {
  const { candidate, setup } = fixture(t);
  const evidence = tasks.map(task => {
    const [scenario, host] = task.split(':');
    const runId = randomUUID();
    const sample = { scenario, host, runId, source: 'run', status: 'pass', build: candidate.setupSha256,
      environment: digest('lab'), protocol: digest(describeField(scenario, host)),
      elapsedMs: 100, preparedMs: 10, handsOnMs: 50, installMs: 20, restoreMs: 10 };
    return { scenario, host, candidateId: candidate.id, runId, sample, setupSha256: candidate.setupSha256,
      evidence: digest(task), status: 'pass', firstMismatch: null, issues: [] };
  });
  const check = (rows = evidence, source = current, checks = ci, hooks = local) =>
    decide(candidate, source, fileHash(setup), checks, rows, hooks);
  assert.equal(check().ok, true);
  assert.equal(check([]).missing.length, 19);
  assert.deepEqual(check(evidence.slice(0, -1)).missing, ['S10:shared']);
  assert.equal(check(evidence.filter(r => r.host !== 'service')).ok, false);
  assert.equal(check([...evidence, evidence[0]]).ok, false);
  for (const patch of [{ status: 'inconclusive' }, { status: 'not-run' }, { status: 'fail' },
    { firstMismatch: 'ignored' }, { setupSha256: '7'.repeat(64) }, { candidateId: '8'.repeat(64) }]) {
    const runId = randomUUID();
    const earlier = { ...evidence[0], runId, ...patch,
      sample: { ...evidence[0].sample, runId, status: patch.status ?? 'pass' } };
    assert.equal(check([earlier, ...evidence]).ok, false, JSON.stringify(patch));
  }
  const first = evidence[0];
  const replace = patch => check([{ ...first, ...patch }, ...evidence.slice(1)]);
  for (const patch of [{ unstable: true }, { sample: undefined }, { scenario: 'unknown' }, { host: 'unknown' }]) {
    assert.equal(replace(patch).ok, false);
  }
  for (const patch of [{ source: 'manual' }, { unstable: true }, { runId: randomUUID() }, { status: 'fail' },
    { retry: 1 }, { duplicate: 'false' },
    { environment: 'bad' }, { protocol: evidence[1].sample.protocol }, { build: candidate.appSha256 },
    { elapsedMs: undefined }, { restoreMs: 81 }, { host: 'service' }, { scenario: 'S2' }]) {
    assert.equal(replace({ sample: { ...first.sample, ...patch } }).ok, false, JSON.stringify(patch));
  }
  assert.equal(check(evidence, { ...current, tree: '9'.repeat(64) }).ok, false);
  assert.equal(check(evidence, { ...current, required: [...current.required, 'a'.repeat(40)] }).ok, false);
  assert.equal(check(evidence, { ...current, version: '1.4.3' }).ok, false);
  assert.equal(check(evidence, { ...current, version: 'not-semver' }).ok, false);
  assert.equal(check(evidence, current, { ...ci, unstable: true }).ok, false);
  assert.equal(check(evidence, current, { status: 'not-run' }).ok, false);
  assert.equal(check(evidence, current, ci, []).ok, false);
  assert.equal(check(evidence, current, ci, [{ ...local[0], unstable: true }]).ok, false);
  fs.appendFileSync(setup, 'changed');
  assert.equal(check().ok, false);
});

test('collect rejects unknown task suffixes before recording a start', async t => {
  const { candidate, setup, dir } = fixture(t);
  await assert.rejects(collect(candidate, setup, ['S3:app:unknown'], null, null, dir), /unique field tasks/);
  assert.deepEqual(fieldResults(candidate, dir), []);
});

function probe(candidate) {
  return { status: 'ok', app: { state: 'running', version: candidate.version, sha256: candidate.appSha256 },
    service: { state: 'stopped' }, windowsVersion: '10.0.22621', gpuDrivers: ['31.0.1.1'], freeMiB: 2048,
    interactive: true, foreground: true, inputDown: false, clipboard: 'empty',
    screens: [{ width: 1920, height: 1080, dpi: 96, scale: 100 }] };
}

test('batch preflight isolates blocked tasks without starting a trial or echoing probe contents', async t => {
  const { manifest, candidate, setup, dir } = fixture(t);
  const file = path.join(dir, 'checks.json');
  const run = records => {
    fs.writeFileSync(file, JSON.stringify(records));
    return main(['preflight', manifest, setup, file]);
  };
  const prepare = (scenario, host) => {
    const machine = probe(candidate);
    if (host === 'service') {
      machine.service = { state: 'running', version: candidate.version, sha256: candidate.serviceSha256 };
    }
    return { candidateId: candidate.id, setupSha256: candidate.setupSha256, scenario, host,
      before: { viewer: probe(candidate), host: machine },
      preconditions: describeField(scenario, host).preconditions.map(name => ({ name, result: 'pass' })) };
  };
  const image = prepare('S3', 'app');
  const tags = prepare('S9', 'service');
  const move = prepare('S6', 'service');
  tags.preconditions.at(-1).result = 'not-run';
  tags.before.viewer.note = 'private text';
  move.preconditions.at(-1).name = 'private text';
  const report = await run([tags, image, move]);
  assert.equal(report.ok, false);
  assert.equal(report.field, 'not-run');
  assert.deepEqual(report.ready, ['S3:app']);
  assert.deepEqual(report.blocked.map(b => b.task), ['S9:service', 'S6:service']);
  assert.ok(report.blocked[0].issues.some(issue => issue.includes('overlapAndRevocationTestReady')));
  assert.ok(report.blocked[1].issues.some(issue => issue.includes('actualKakaoTalkAvailable')));
  assert.ok(report.blocked[1].issues.includes('before.host: Too few screens'));
  assert.ok(!JSON.stringify(report).includes('private text'));
  assert.deepEqual(await run([image]), { ok: true, field: 'not-run', ready: ['S3:app'], blocked: [] });
  image.before.viewer.clipboard = 'present';
  assert.deepEqual((await run([image])).ready, []);
  assert.equal(fs.existsSync(fieldDir(candidate)), false);
  await assert.rejects(run([image, image]), /unique field tasks/);
  await assert.rejects(run([]), /unique field tasks/);
  const valid = prepare('S9', 'app');
  for (const patch of [{ candidateId: '0'.repeat(64) }, { setupSha256: '1'.repeat(64) }, { unstable: true },
    { runId: randomUUID() }, { state: 'stopped' }, { prior: candidate }, { after: valid.before },
    { before: { ...valid.before, extra: probe(candidate) } }, { preconditions: [...valid.preconditions, {}] }]) {
    assert.equal((await run([{ ...valid, ...patch }])).ok, false);
  }
  for (const row of [null, { ...valid, scenario: ['S9'] }, { ...valid, host: ['app'] }]) {
    await assert.rejects(run([row]), /Invalid field preparation/);
  }
  const service = prepare('S9', 'service');
  service.before.host.service.state = 'stopped';
  valid.before.viewer.app.sha256 = '9'.repeat(64);
  assert.deepEqual((await run([valid, service])).ready, []);
  assert.equal(fs.existsSync(fieldDir(candidate)), false);
  fs.appendFileSync(setup, 'changed');
  await assert.rejects(run([valid]), /Wrong installer/);
});

async function collectPass({ candidate, setup, dir }, task, machines, flags = {}) {
  const input = new PassThrough();
  const pass = names => names.map(name => ({ name, result: 'pass' }));
  let id;
  try {
    const result = await collect(candidate, setup, [task], input, event => {
      const { phase, candidateId, runId } = event;
      if (phase === 'result') {
        id = runId;
        return;
      }
      const reply = phase === 'prepare'
        ? { before: machines, preconditions: pass(event.task.preconditions) }
        : { after: machines, state: 'completed', observations: pass(event.observations),
          cleanup: pass(event.cleanup), handsOnMs: 0, installMs: 0, restoreMs: 0, ...flags };
      input.write(JSON.stringify({ phase, candidateId, runId, ...reply }) + '\n');
    }, dir);
    assert.equal(result.status, 'pass');
    return id;
  } finally {
    input.destroy();
  }
}

test('timings follow actual monitor placement, not enumeration order', async t => {
  const lab = fixture(t);
  const { candidate, dir } = lab;
  const primary = { x: 0, y: 0, primary: true, width: 1920, height: 1080, dpi: 96, scale: 100 };
  const left = { ...primary, x: -1920, primary: false, dpi: 144, scale: 150 };
  const runIds = [];
  for (const screens of [[primary, left], [left, primary], [primary, { ...left, x: 1920 }]]) {
    const machines = { viewer: probe(candidate), host: { ...probe(candidate), screens } };
    // Viewer placement is not used or validated in this host topology trial.
    if (screens[0] === left) Object.assign(machines.viewer.screens[0], { x: -3072, y: 1, primary: false });
    runIds.push(await collectPass(lab, 'S2:app', machines));
  }
  const records = fieldResults(candidate, dir);
  const [original, reordered, moved] = runIds.map(id => records.find(r => r.runId === id).sample.environment);
  assert.equal(reordered, original);
  assert.notEqual(moved, original);
});

test('only independent lab runs contribute to timing medians; unmeasured duplication stays unknown', async t => {
  const lab = fixture(t);
  const { candidate, dir } = lab;
  const machines = { viewer: probe(candidate), host: probe(candidate) };
  for (const flags of [{}, { retry: false, duplicate: false }, { retry: true }, { duplicate: true }]) {
    await collectPass(lab, 'S3:app', machines, flags);
  }
  const samples = fieldResults(candidate, dir).map(row => row.sample);
  const before = path.join(dir, 'before.json'), after = path.join(dir, 'after.json');
  fs.writeFileSync(before, '[]');
  fs.writeFileSync(after, JSON.stringify(samples));
  const report = await main(['compare', before, after]);
  assert.equal(report.stats.candidate.started.count, 4);
  assert.equal(report.stats.candidate.duplicate.count, 1);
  assert.equal(report.stats.candidate.retry.count, 1);
  assert.equal(report.cases[0].candidate.samples, 2);
  assert.equal(report.cases[0].candidate.median, null);
  assert.equal(samples.filter(s => s.duplicate === false).length, 1);
  assert.equal(samples.filter(s => !Object.hasOwn(s, 'duplicate')).length, 2);
});

for (const outcome of ['pass', 'wrong binary', 'cancel', 'changed setup', 'stale', 'unclean', 'extra machine', 'extra after',
  'prepare phase', 'observe phase', 'prepare candidate', 'observe candidate', 'prepare run', 'observe missing phase',
  'invalid retry', 'invalid duplicate']) {
  test('a lab batch stops at the first invalid observation: ' + outcome, async t => {
    const { candidate, setup, dir } = fixture(t);
    const input = new PassThrough();
    const before = { viewer: probe(candidate), host: probe(candidate) };
    if (outcome === 'wrong binary') before.host.app.sha256 = candidate.serviceSha256;
    if (outcome === 'extra machine') before.unrelated = null;
    const rows = names => names.map(name => ({ name, result: 'pass' }));
    const events = [];
    const report = await collect(candidate, setup, ['S3:app', 'S1:app'], input, event => {
      events.push(event.phase);
      const { phase, runId, candidateId } = event;
      const echo = { phase, runId, candidateId };
      if (outcome === phase + ' phase') echo.phase = phase === 'prepare' ? 'observe' : 'unknown';
      if (outcome === phase + ' candidate') echo.candidateId = digest('other');
      if (outcome === 'observe missing phase' && phase === 'observe') delete echo.phase;
      if ((outcome === 'prepare run' && phase === 'prepare') || (outcome === 'stale' && phase === 'observe')) {
        echo.runId = randomUUID();
      }
      if (event.phase === 'prepare') {
        if (outcome === 'cancel') return input.end();
        input.write(JSON.stringify({ ...echo, before, preconditions: rows(event.task.preconditions) }) + '\n');
      } else if (event.phase === 'observe') {
        if (outcome === 'changed setup') fs.appendFileSync(setup, 'replacement');
        if (outcome === 'invalid retry') echo.retry = 0;
        if (outcome === 'invalid duplicate') echo.duplicate = 'false';
        const cleanup = rows(event.cleanup);
        if (outcome === 'unclean') cleanup[0].result = 'fail';
        const after = outcome === 'extra after' ? { ...before, oldHost: probe(candidate) } : before;
        input.write(JSON.stringify({ ...echo, after,
          state: 'completed', observations: rows(event.observations), cleanup, handsOnMs: 0, installMs: 0, restoreMs: 0 }) + '\n');
      }
    }, dir);
    input.destroy();
    assert.equal(report.status, outcome === 'pass' ? 'pass' : 'inconclusive');
    assert.equal(report.remaining.length, outcome === 'pass' ? 0 : 2);
    assert.equal(events.filter(e => e === 'prepare').length, outcome === 'pass' ? 2 : 1);
    if (outcome === 'wrong binary' || outcome === 'extra machine' || outcome.startsWith('prepare')) {
      assert.deepEqual(events, ['prepare']);
    }
    const records = fieldResults(candidate, dir);
    assert.equal(records.length, outcome === 'pass' ? 2 : 1);
    assert.equal(records[0].status, report.status);
    if (outcome === 'pass') {
      assert.equal(records[0].sample.build, candidate.setupSha256);
      assert.equal(decide(candidate, current, fileHash(setup), ci, records, local).verified, 2);
      const folder = fieldDir(candidate, dir);
      const name = records[0].runId + '.json';
      const receipt = path.join(folder, name);
      const renamed = path.join(folder, randomUUID() + '.json');
      fs.renameSync(receipt, renamed);
      assert.throws(() => fieldResults(candidate, dir), /Invalid field filename/);
      fs.renameSync(renamed, receipt);
      fs.unlinkSync(path.join(folder, 'started', name));
      assert.throws(() => fieldResults(candidate, dir), /Missing or mismatched field start/);
    }
    assert.ok(!JSON.stringify(records).includes('"screens"'));
  });
}

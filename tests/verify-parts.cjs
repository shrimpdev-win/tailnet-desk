'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const fixture = `
  const { chosen, parted } = require('./parts.cjs');
  const test = require('node:test');
  const [mode, explicit] = process.argv.slice(1);
  async function other() {
    await Promise.resolve();
    throw new Error('deliberate failure');
  }
  async function target() {
    await new Promise(resolve => setImmediate(resolve));
  }
  if (mode === 'parted') {
    const register = parted(test);
    register('target extra', other);
    register('target', target);
    register('last', target);
  } else {
    for (const run of chosen([other, target, function last() {}], explicit)) test(run.name, run);
  }
`;

function probe(mode, selectors, explicit) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tnd-parts-'));
  try {
    const report = path.join(dir, 'ran.jsonl');
    const env = { ...process.env };
    for (const key of ['NODE_TEST_CONTEXT', 'NODE_OPTIONS', 'TND_CASE', 'TND_PART', 'TND_CONTROLS']) delete env[key];
    const args = ['-e', fixture, mode];
    if (explicit) args.push(explicit);
    const child = spawnSync(process.execPath, args, {
      cwd: __dirname, env: { ...env, ...selectors, TND_RAN: report }, stdio: 'ignore', timeout: 10000,
    });
    assert.ok(Number.isInteger(child.status), 'fixture must exit normally');
    assert.ok(fs.existsSync(report), 'fixture must write a report');
    return { status: child.status, ...JSON.parse(fs.readFileSync(report, 'utf8')) };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

function completed(result, names) {
  assert.deepEqual(result.ran.map(item => item[0]), names);
  for (const item of result.ran) assert.ok(item.length === 2 && Number.isFinite(item[1]) && item[1] >= 0);
}

for (const mode of ['chosen', 'parted']) {
  const cases = [mode === 'chosen' ? 'other' : 'target extra', 'target', 'last'];
  test(mode + ' selects only the exact case and retains registration order', () => {
    const result = probe(mode, { TND_CASE: 'target' });
    assert.equal(result.status, 0);
    assert.deepEqual(result.cases, cases);
    completed(result, ['target']);
  });

  test(mode + ' rejects a partial name and a simultaneous shard', () => {
    const typo = probe(mode, { TND_CASE: 'targe' });
    assert.equal(typo.status, 1);
    assert.deepEqual(typo.cases, cases);
    completed(typo, []);
    const mixed = probe(mode, { TND_CASE: 'target', TND_PART: '2/3' });
    assert.equal(mixed.status, 1);
    completed(mixed, []);
  });

  test(mode + ' keeps shard indexing and excludes rejected callbacks from completions', () => {
    const shard = probe(mode, { TND_PART: '2/3' });
    assert.equal(shard.status, 0);
    assert.deepEqual(shard.cases, cases);
    completed(shard, ['target']);
    const all = probe(mode, {});
    assert.equal(all.status, 1);
    assert.deepEqual(all.cases, cases);
    completed(all, ['target', 'last']);
    const failed = probe(mode, { TND_CASE: cases[0] });
    assert.equal(failed.status, 1);
    completed(failed, []);
  });
}

test('chosen counts an explicit name and rejects a conflicting TND_CASE', () => {
  const explicit = probe('chosen', {}, 'target');
  assert.equal(explicit.status, 0);
  completed(explicit, ['target']);
  const conflict = probe('chosen', { TND_CASE: 'last' }, 'target');
  assert.equal(conflict.status, 1);
  completed(conflict, []);
});

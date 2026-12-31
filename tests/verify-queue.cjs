'use strict';

const assert = require('node:assert/strict');
const { fork } = require('node:child_process');
const { on, once } = require('node:events');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { coordinate } = require('../scripts/verify/queue.cjs');

const key = 'a'.repeat(64);
const other = 'b'.repeat(64);
const pass = { status: 'pass' };
const failure = { status: 'fail', count: 2 };

// The child reports contention after the queue's first synchronous claim.
// No timer determines when a blocked execution may proceed.
if (process.argv[2] === '--queue-worker') {
  process.once('disconnect', () => process.exit(0));
  process.once('message', async options => {
    let entered = false;
    const pending = coordinate({
      ...options,
      execute: async () => {
        entered = true;
        process.send('entered');
        const [command] = await once(process, 'message');
        if (command === 'interrupt') process.exit(0);
        return command;
      },
    });
    setImmediate(() => {
      if (!entered && process.connected) process.send('waiting');
    });
    process.send(await pending, () => process.disconnect());
  });
} else {
  const test = require('node:test');

  function setup(t) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'td-queue-'));
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
    return { dir, key, resource: 'cargo', execute: async () => pass };
  }

  function worker(t, { dir, key, resource }) {
    const child = fork(__filename, ['--queue-worker'], { execArgv: [], silent: true });
    const exit = once(child, 'exit');
    const messages = on(child, 'message', { close: ['close'] });
    t.after(async () => {
      if (child.connected) child.disconnect();
      await exit;
    });
    child.send({ dir, key, resource });
    return {
      async next() {
        const message = await messages.next();
        assert.ok(!message.done, 'worker exited before reporting its result');
        return message.value[0];
      },
      send: value => child.send(value),
      exit,
    };
  }

  test('separate processes share one failure and keep the first failure across retries',
    { timeout: 15000 }, async t => {
      const options = setup(t);
      const owner = worker(t, options);
      assert.equal(await owner.next(), 'entered');
      const joiner = worker(t, options);
      assert.equal(await joiner.next(), 'waiting');
      owner.send(failure);
      const first = await owner.next();
      assert.equal(first.source, 'run');
      assert.deepEqual(first.result, failure);
      const retry = await coordinate({ ...options, execute: async () => ({ ...failure, count: 3 }) });
      assert.equal(retry.source, 'run');
      const joined = await joiner.next();
      assert.equal(joined.source, 'joined');
      assert.deepEqual(joined.result, failure);
      assert.ok(Number.isInteger(joined.waitMs) && joined.waitMs >= 0);
      for (let i = 0; i < 2; i++) {
        const next = await coordinate(options);
        assert.equal(next.source, 'run');
        assert.deepEqual(next.result, { ...pass, unstable: true });
      }
      const file = path.join(options.dir, 'queue', key, 'failure.json');
      assert.deepEqual(JSON.parse(fs.readFileSync(file, 'utf8')).result, failure);
    });

  test('machine resource excludes other keys while unrelated checks proceed',
    { timeout: 15000 }, async t => {
      const options = setup(t);
      const owner = worker(t, options);
      assert.equal(await owner.next(), 'entered');
      const contender = worker(t, { ...options, key: other });
      assert.equal(await contender.next(), 'waiting');
      for (const resource of [null, 'browser']) {
        const result = await coordinate({ ...options, resource, key: 'c'.repeat(64), ttlMs: 0 });
        assert.equal(result.source, 'run');
      }
      owner.send(pass);
      assert.equal((await owner.next()).source, 'run');
      assert.equal(await contender.next(), 'entered');
      contender.send(pass);
      assert.equal((await contender.next()).source, 'run');
      assert.equal((await coordinate(options)).source, 'reused');
    });

  test('an interrupted process releases both claims on the next request',
    { timeout: 15000 }, async t => {
      const options = setup(t);
      const owner = worker(t, options);
      assert.equal(await owner.next(), 'entered');
      const joined = coordinate(options);
      owner.send('interrupt');
      assert.deepEqual(await owner.exit, [0, null]);
      assert.equal((await joined).result.status, 'inconclusive');
      assert.equal((await coordinate(options)).source, 'run');
    });

  test('only fresh complete passes are reused', async t => {
    const options = setup(t);
    const folder = path.join(options.dir, 'queue', key);
    function latest() {
      const token = fs.readdirSync(folder).find(name => name.startsWith('ready-'));
      return path.join(folder, token.slice(6) + '.json');
    }
    assert.equal((await coordinate(options)).source, 'run');
    assert.equal((await coordinate({ ...options, key: key.toUpperCase() })).source, 'reused');
    assert.equal((await coordinate({ ...options, ttlMs: 0 })).source, 'run');
    for (const at of [Date.now() - 1800001, Date.now() + 86400000]) {
      fs.writeFileSync(latest(), JSON.stringify({ at, result: pass }));
      assert.equal((await coordinate(options)).source, 'run');
    }
    fs.writeFileSync(latest(), '{');
    assert.equal((await coordinate(options)).source, 'run');
    const skipped = await coordinate({ ...options, ttlMs: 0, execute: async () => ({ status: 'not-run' }) });
    assert.equal(skipped.result.status, 'not-run');
    for (const result of [{ status: 'inconclusive' }, pass]) {
      const next = await coordinate({ ...options, execute: async () => result });
      assert.equal(next.source, 'run');
      assert.deepEqual(next.result, result);
    }
  });

  test('a partial publication cannot replace a result and expired generations are pruned', async t => {
    const options = setup(t);
    const folder = path.join(options.dir, 'queue', key);
    await coordinate(options);
    const old = path.join(folder, fs.readdirSync(folder).find(name => name.endsWith('.json')));
    const temp = old + '.tmp';
    fs.writeFileSync(temp, '{');
    for (const file of [old, temp]) fs.utimesSync(file, 1, 1);
    const result = await coordinate({ ...options, ttlMs: 0, execute: async () => ({ status: 'unknown' }) });
    assert.equal(result.result.status, 'inconclusive');
    assert.ok(!fs.existsSync(temp) && !fs.existsSync(old));
  });

  test('callback errors are shared without exception text and release the resource', async t => {
    const options = setup(t);
    let calls = 0;
    const execute = async () => { calls++; throw new Error('private'); };
    const results = await Promise.all([coordinate({ ...options, execute }), coordinate(options)]);
    assert.equal(calls, 1);
    assert.deepEqual(results.map(item => item.source), ['run', 'joined']);
    for (const item of results) assert.deepEqual(item.result, { status: 'inconclusive' });
    assert.equal((await coordinate(options)).source, 'run');
  });

  test('invalid inputs and ambiguous ownership fail closed', async t => {
    const options = setup(t);
    for (const invalid of [{ dir: '.' }, { key: '../' }, { resource: '' }, { ttlMs: -1 }, { execute: null }]) {
      await assert.rejects(coordinate({ ...options, ...invalid }), TypeError);
    }
    const folder = path.join(options.dir, 'queue', key);
    fs.mkdirSync(folder, { recursive: true });
    fs.writeFileSync(path.join(folder, 'running-partial'), '');
    await assert.rejects(coordinate(options), /Invalid queue token/);
  });
}

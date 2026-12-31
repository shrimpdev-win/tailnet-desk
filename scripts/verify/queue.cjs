'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { createHash, randomUUID } = require('node:crypto');
const { setTimeout: delay } = require('node:timers/promises');

const statuses = new Set(['pass', 'fail', 'inconclusive', 'not-run']);
const uuid = '[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}';
const ownerPattern = new RegExp(`^running-([1-9]\\d{0,9})-(${uuid})$`);
const readyPattern = new RegExp(`^ready-(${uuid})$`);
const retentionMs = 24 * 60 * 60 * 1000;
const heartbeatMs = 5000;

// Publish a populated directory so an interrupted initializer cannot leave a
// lock without an owner. Only the token filename changes after initialization.
function initialize(folder) {
  if (fs.existsSync(folder)) return;
  const staging = fs.mkdtempSync(folder + '.');
  try {
    fs.writeFileSync(path.join(staging, 'ready'), '');
    try {
      fs.renameSync(staging, folder);
    } catch (error) {
      if (!fs.existsSync(folder)) throw error;
    }
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
}

function move(folder, from, to) {
  try {
    fs.renameSync(path.join(folder, from), path.join(folder, to));
    return true;
  } catch (error) {
    if (error.code === 'ENOENT') return false;
    throw error;
  }
}

function alive(pid) {
  try {
    process.kill(pid, 0); // Existence probe only. Never signal or evict a live owner.
    return true;
  } catch (error) {
    if (error.code === 'ESRCH') return false;
    throw error;
  }
}

function claim(folder, token, id) {
  const file = path.join(folder, token);
  function touch() {
    const now = new Date();
    fs.utimesSync(file, now, now);
  }
  const timer = setInterval(() => {
    try { touch(); } catch { /* Waiters fail closed on a stale heartbeat. */ }
  }, heartbeatMs).unref();
  return {
    id,
    release(completed = false) {
      clearInterval(timer);
      if (!move(folder, token, completed ? 'ready-' + id : 'ready')) {
        throw new Error('Queue ownership lost');
      }
    },
  };
}

async function waitForOwner(file, pid, started) {
  // A reused PID or a blocked event loop cannot prove ownership was abandoned.
  // Require one heartbeat within a minute, even if the idle token was old.
  let lastChange = performance.now();
  let modified;
  for (;;) {
    const stat = fs.statSync(file, { throwIfNoEntry: false });
    if (!stat || !alive(pid)) return;
    const now = performance.now();
    if (stat.mtimeMs !== modified) {
      modified = stat.mtimeMs;
      lastChange = now;
    }
    if (now - lastChange >= 60000 || now - started >= retentionMs) {
      throw new Error('Queue wait timed out');
    }
    await delay(25);
  }
}

function read(file, status) {
  try {
    const entry = JSON.parse(fs.readFileSync(file, 'utf8'));
    if (Number.isSafeInteger(entry?.at) && entry.at > 0 &&
        statuses.has(entry.result?.status) && (!status || entry.result.status === status)) {
      return entry;
    }
  } catch (error) {
    if (error.code !== 'ENOENT' && !(error instanceof SyntaxError)) throw error;
  }
  return null;
}

function publish(file, result) {
  const temp = file + '.tmp';
  try {
    fs.writeFileSync(temp, JSON.stringify({ at: Date.now(), result }), { mode: 0o600 });
    fs.renameSync(temp, file);
  } finally {
    fs.rmSync(temp, { force: true });
  }
}

// Retain old generations for delayed joiners even if a retry finishes first.
function prune(folder) {
  for (const name of fs.readdirSync(folder)) {
    if (!/^[a-f0-9-]{36}\.json(?:\.tmp)?$/.test(name)) continue;
    const file = path.join(folder, name);
    if (Date.now() - fs.statSync(file).mtimeMs > retentionMs) fs.unlinkSync(file);
  }
}

async function acquire(folder, ttlMs) {
  initialize(folder);
  const id = randomUUID();
  const token = `running-${process.pid}-${id}`;
  const started = performance.now();
  for (;;) {
    const tokens = fs.readdirSync(folder).filter(name => /^(ready|running)/.test(name));
    if (tokens.length !== 1) {
      // Directory enumeration may straddle a rename.
      if (performance.now() - started > 1000) throw new Error('Invalid queue state');
      await delay(25);
      continue;
    }
    const [current] = tokens;
    const owner = ownerPattern.exec(current);
    const ready = readyPattern.exec(current);
    if (owner && alive(Number(owner[1]))) {
      await waitForOwner(path.join(folder, current), Number(owner[1]), started);
      if (ttlMs !== undefined) {
        const file = path.join(folder, owner[2] + '.json');
        return { source: 'joined', result: read(file)?.result ?? { status: 'inconclusive' } };
      }
      continue;
    }
    if (!owner && !ready && current !== 'ready') throw new Error('Invalid queue token');
    if (ready && ttlMs > 0) {
      const entry = read(path.join(folder, ready[1] + '.json'), 'pass');
      const age = Date.now() - entry?.at;
      if (age >= 0 && age < ttlMs && !entry.result.unstable &&
          !fs.existsSync(path.join(folder, 'failure.json')) && fs.existsSync(path.join(folder, current))) {
        return { source: 'reused', result: entry.result };
      }
    }
    // A stale observation cannot replace a successor's unique running token.
    if (move(folder, current, token)) return claim(folder, token, id);
  }
}

async function coordinate({ dir, key, resource = null, ttlMs = 1800000, execute }) {
  if (typeof dir !== 'string' || !path.isAbsolute(dir) ||
      typeof key !== 'string' || !/^[a-f0-9]{64}$/i.test(key) ||
      (resource !== null && (typeof resource !== 'string' || !resource.trim())) ||
      !Number.isSafeInteger(ttlMs) || ttlMs < 0 || typeof execute !== 'function') {
    throw new TypeError('Invalid queue options');
  }
  const start = performance.now();
  const elapsed = () => Math.round(performance.now() - start);
  const root = path.join(dir, 'queue');
  fs.mkdirSync(root, { recursive: true });
  const folder = path.join(root, key.toLowerCase());
  const run = await acquire(folder, ttlMs);
  if (run.source) return { ...run, waitMs: elapsed() };

  let completed = false;
  try {
    prune(folder);
    const failure = path.join(folder, 'failure.json');
    const previous = read(failure, 'fail');
    if (!previous && fs.existsSync(failure)) throw new Error('Invalid queue failure record');
    const lock = resource === null ? null : await acquire(path.join(root,
      'resource-' + createHash('sha256').update(resource).digest('hex')));
    const waitMs = elapsed();
    let result;
    try {
      result = JSON.parse(JSON.stringify(await execute()));
      if (!statuses.has(result?.status)) throw new TypeError('Invalid verification result');
    } catch {
      result = { status: 'inconclusive' };
    } finally {
      lock?.release();
    }
    if (result.status === 'fail' && !previous) publish(failure, result);
    if (result.status === 'pass' && previous) result.unstable = true;
    publish(path.join(folder, run.id + '.json'), result);
    completed = true;
    return { source: 'run', result, waitMs };
  } finally {
    run.release(completed);
  }
}

module.exports = { coordinate };

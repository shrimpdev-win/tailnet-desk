'use strict';

const path = require('node:path');
const os = require('node:os');
const { randomUUID } = require('node:crypto');
const { createInterface } = require('node:readline');
const { digest, fileHash, save } = require('./source.cjs');
const { coordinate } = require('./queue.cjs');
const { tasks, fieldDir } = require('./release.cjs');
const { preflight, describeField, evaluateField, environment } = require('./field.cjs');

function beginField(candidate, identity, ledger) {
  // An abrupt process exit leaves the attempt visible in the denominator.
  save(path.join(fieldDir(candidate, ledger), 'started'), identity.runId, {
    ...identity, status: 'inconclusive', issues: ['Interrupted session'], at: Date.now(),
  });
}

function recordField(candidate, record, timing, ledger) {
  const verdict = evaluateField(candidate, record);
  if (verdict.candidateId === candidate.id && verdict.setupSha256 === candidate.setupSha256 && verdict.runId === record.runId) {
    // Persist only allowlisted results; never copy raw lab documents into the ledger.
    const { scenario, host, runId, status } = verdict;
    const sample = { ...timing, scenario, host, runId, status, source: 'run', build: candidate.setupSha256 };
    if (status === 'inconclusive') sample.reason = record.state === 'tool-error' ? 'tool' : 'environment';
    save(fieldDir(candidate, ledger), runId, { ...verdict, at: Date.now(), evidence: digest(record), sample });
  }
  return verdict;
}

function validateSelection(selected) {
  if (!Array.isArray(selected) || !selected.length || selected.some(item => !tasks.includes(item)) ||
      new Set(selected).size !== selected.length) throw new Error('Expected unique field tasks');
}

// A preview never reserves the lab or starts a trial. Actual sessions still
// require fresh probes, a new run ID and every preparation in order.
function preview(candidate, setup, records) {
  if (!Array.isArray(records)) throw new TypeError('Expected an array of field preparations');
  const selected = records.map(record => {
    if (typeof record?.scenario !== 'string' || typeof record.host !== 'string') {
      throw new Error('Invalid field preparation');
    }
    return `${record.scenario}:${record.host}`;
  });
  validateSelection(selected);
  if (fileHash(setup) !== candidate.setupSha256) throw new Error('Wrong installer');
  const ready = [], blocked = [];
  const fields = ['candidateId', 'setupSha256', 'scenario', 'host', 'before', 'preconditions'];
  for (const [i, record] of records.entries()) {
    const task = selected[i];
    // Only accept preparations, never a prior observation or aborted receipt.
    if (Object.keys(record).some(key => !fields.includes(key) && !(key === 'prior' && record.scenario === 'S10'))) {
      blocked.push({ task, issues: ['Unexpected preparation fields'] });
    } else if (record.candidateId !== candidate.id || record.setupSha256 !== candidate.setupSha256) {
      blocked.push({ task, issues: ['Unrelated candidate'] });
    } else {
      const issues = preflight(candidate, record);
      if (issues.length) blocked.push({ task, issues });
      else ready.push(task);
    }
  }
  return { ok: !blocked.length, field: 'not-run', ready, blocked };
}

// The operator owns the desktops. Never log in, install or operate the user's input here.
async function collect(candidate, setup, selected, input, emit, ledger) {
  validateSelection(selected);
  const stream = createInterface({ input, crlfDelay: Infinity, terminal: false });
  const rows = stream[Symbol.asyncIterator]();
  const completed = [];
  const stop = (status, issue) => ({ status, issue, completed, remaining: selected.slice(completed.length) });
  async function next(phase, identity) {
    const row = await rows.next();
    if (row.done) return null;
    let step;
    try { step = JSON.parse(row.value); } catch { return null; }
    if (step?.phase !== phase || step.runId !== identity.runId || step.candidateId !== identity.candidateId ||
        step.unstable || ['scenario', 'host', 'setupSha256'].some(key => Object.hasOwn(step, key) && step[key] !== identity[key])) {
      return null;
    }
    return step;
  }
  try {
    for (const item of selected) {
      const start = performance.now();
      const [scenario, host] = item.split(':');
      const task = describeField(scenario, host);
      const identity = { runId: randomUUID(), scenario, host, candidateId: candidate.id, setupSha256: candidate.setupSha256 };
      beginField(candidate, identity, ledger);
      emit({ phase: 'prepare', ...identity, task });
      const first = await next('prepare', identity);
      if (!first) return stop('inconclusive', 'Missing or unrelated start');
      const record = { ...identity, before: first.before, preconditions: first.preconditions, prior: first.prior };
      const issues = preflight(candidate, record);
      if (issues.length) return stop('inconclusive', issues[0]);
      const preparedMs = Math.round(performance.now() - start);
      emit({ phase: 'observe', ...identity, observations: task.observations, cleanup: task.cleanup });
      const last = await next('observe', identity);
      const elapsedMs = Math.round(performance.now() - start);
      if (!last || fileHash(setup) !== candidate.setupSha256) return stop('inconclusive', 'Interrupted or modified setup');
      Object.assign(record, { after: last.after, state: last.state, observations: last.observations, cleanup: last.cleanup });
      const { handsOnMs, installMs, restoreMs } = last;
      if (![handsOnMs, installMs, restoreMs].every(ms => Number.isSafeInteger(ms) && ms >= 0 && ms <= elapsedMs) ||
          installMs + restoreMs > elapsedMs) return stop('inconclusive', 'Invalid or missing work timings');
      const timing = { elapsedMs, preparedMs, handsOnMs, installMs, restoreMs,
        environment: digest(environment(record)), protocol: digest(task) };
      // Only the controller knows whether a replicate was planned, retried or redundant.
      for (const flag of ['retry', 'duplicate']) {
        if (!Object.hasOwn(last, flag)) continue;
        if (typeof last[flag] !== 'boolean') return stop('inconclusive', 'Invalid work classification');
        timing[flag] = last[flag];
      }
      const result = recordField(candidate, record, timing, ledger);
      emit({ phase: 'result', ...result });
      if (result.status !== 'pass') return stop(result.status, result.issues[0] || 'Incomplete session');
      completed.push(item);
    }
    return { status: 'pass', completed, remaining: [] };
  } finally {
    stream.close();
  }
}

async function session(candidate, setup, selected, input, emit) {
  validateSelection(selected);
  if (fileHash(setup) !== candidate.setupSha256) throw new Error('Wrong installer');
  // Coalesce overlapping requests for the same session, but never reuse an
  // earlier physical trial. Even identical trials need independent observations.
  const outcome = await coordinate({
    dir: path.join(os.tmpdir(), 'tailnetdesk-verify-v1'),
    key: digest(['field', candidate.id, selected]), resource: 'windows-lab', ttlMs: 0,
    execute: () => collect(candidate, setup, selected, input, emit),
  });
  return { ...outcome, ok: outcome.result.status === 'pass' && !outcome.result.unstable };
}

module.exports = { session, collect, preview };

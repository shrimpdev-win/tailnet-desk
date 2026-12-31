'use strict';

const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const { randomUUID } = require('node:crypto');
const { spawn } = require('node:child_process');
const { root, state, snapshot, digest, platform, readJson, save } = require('./source.cjs');
const { scenarios } = require('./catalog.cjs');
const { coordinate } = require('./queue.cjs');
const { nativeJobs, desktopFor } = require('./native.cjs');

// All worktrees on this machine contend for the same Cargo slot. Receipts are
// project-local; the shared coordination files have no paths or command output.
const queueDir = path.join(os.tmpdir(), 'tailnetdesk-verify-v1');
const receipts = path.join(state, 'receipts');

function jobsFor(ids, only, caseName) {
  if (!ids.length || ids.some(id => !Object.hasOwn(scenarios, id))) throw new Error('Select S1 through S10');
  const groups = new Map();
  for (const id of ids) {
    for (const check of scenarios[id].checks) {
      if (only && only !== check.kind && only !== check.id && only !== check.host) continue;
      const name = check.pkg || check.id;
      if (!groups.has(name)) groups.set(name, new Map());
      groups.get(name).set(check.id, check);
    }
  }
  if (!groups.size) throw new Error('No checks selected');
  if (caseName !== undefined && (typeof caseName !== 'string' || !caseName.trim() || !groups.has(only) || groups.size !== 1)) {
    throw new Error('Select one browser check by ID and an exact case name');
  }
  return Array.from(groups.values(), group => {
    const checks = [...group.values()].sort((a, b) => a.id.localeCompare(b.id));
    const { kind, pkg, file } = checks[0];
    if (caseName !== undefined && (kind !== 'node' || !reportsCases(file))) throw new Error('This check cannot run by case');
    if (kind === 'rust') {
      const filters = [...new Set(checks.flatMap(c => c.filters))].sort();
      if (!filters.length || filters.some(name => !/^[a-z0-9_]+$/i.test(name))) throw new Error('Expected named Rust cases');
      return { kind, checks, pkg, filters, command: ['cargo', 'test', '--locked', '-p', pkg, '--lib', '--', '--format', 'pretty', ...filters] };
    }
    if (kind === 'node') return { kind, checks, file, caseName, command: [process.execPath, '--test', '--test-reporter=tap', file] };
    if (kind === 'hooks') return { kind, checks, command: ['powershell.exe', '-NoProfile', '-NonInteractive', '-File', 'src-tauri/nsis/check-hooks.ps1'] };
    throw new Error('Unsupported check type');
  });
}

const standalone = {
  'tests/quick-actions.cjs': /^# Quick actions passed: .+$/m,
  'tests/paste-sync-order.cjs': /^# paste-sync-order\.cjs OK$/m,
  'tests/viewer-tools.cjs': /^# Viewer tools passed: .+$/m,
  'tests/pane-drag.cjs': /^# Pane insertion, .+ passed\.$/m,
  'tests/prelogin-settings.cjs': /^# prelogin-settings\.cjs OK$/m,
  'tests/update-check.cjs': /^# update-check\.cjs OK$/m,
  'tests/v13-integration-wiring.cjs': /^# ALL v1\.3 integration wiring checks passed!$/m,
  'tests/v13-loupe-filters.cjs': /^# Summary: ([1-9]\d*)\/\1 passed$/m,
};

function reportsCases(file) {
  return !Object.hasOwn(standalone, file) &&
    !['tests/frame-decoder.cjs', 'tests/workspace-layout.cjs', 'tests/v13-settings-auth.cjs'].includes(file);
}

function nodeComplete(file, text, parts, caseName) {
  const count = Number(/^# tests (\d+)\s*$/m.exec(text)?.[1]);
  if (!(count > 0) || count !== Number(/^# pass (\d+)\s*$/m.exec(text)?.[1]) ||
      /^# (?:skipped|cancelled|todo|fail) [1-9]/m.test(text)) return false;
  if (!reportsCases(file)) return caseName === undefined && (!Object.hasOwn(standalone, file) || standalone[file].test(text));
  if (!Array.isArray(parts?.cases) || !parts.cases.length || !Array.isArray(parts.ran)) return false;
  const expected = new Set(parts.cases);
  if (expected.size !== parts.cases.length) return false;
  if (caseName !== undefined) {
    if (count !== 1 || !expected.has(caseName)) return false;
    expected.clear();
    expected.add(caseName);
  }
  for (const item of parts.ran) {
    if (!Array.isArray(item) || item.length !== 2 || !Number.isFinite(item[1]) || item[1] < 0 || !expected.delete(item[0])) return false;
  }
  return expected.size === 0;
}

// Parse only known check names and counters. Do not copy console output, which
// can include assertions with screen content, local paths or clipboard data.
function judge(job, code, text, parts) {
  if (code === null) return { status: 'inconclusive', issue: 'interrupted' };
  if (job.kind !== 'rust') {
    const complete = job.kind === 'node' ? nodeComplete(job.file, text, parts, job.caseName) : /^NSIS .+ \/WX passed for /m.test(text);
    if (job.caseName && !parts?.cases?.includes(job.caseName)) return { status: 'inconclusive', issue: 'case-not-registered' };
    if (code !== 0) return /Executable doesn't exist|ENOENT|Cannot find module|not recognized/i.test(text)
      ? { status: 'inconclusive', issue: 'tool' } : { status: 'fail', first: job.checks[0].id };
    if (!complete) return { status: 'inconclusive', issue: 'missing-completion' };
    if (job.kind !== 'node') return { status: 'pass' };
    const count = reportsCases(job.file) ? parts.ran.length : Number(/^# tests (\d+)/m.exec(text)[1]);
    return { status: 'pass', count };
  }
  const seen = new Set();
  const expected = new Set(job.filters);
  for (const match of text.matchAll(/^test (?:\w+::)*(\w+) \.\.\. (ok|FAILED|ignored)\b/gm)) {
    const [, name, result] = match;
    if (!expected.has(name) || seen.has(name)) return { status: 'inconclusive', issue: 'unexpected-or-duplicate-case' };
    if (result === 'FAILED') return { status: 'fail', first: name };
    if (result === 'ignored') return { status: 'inconclusive', issue: 'ignored', first: name };
    seen.add(name);
  }
  if (code !== 0) return { status: 'inconclusive', issue: 'build-or-harness' };
  const missing = job.filters.find(name => !seen.has(name));
  if (missing) return { status: 'inconclusive', issue: 'missing-case', first: missing };
  const total = /^test result: ok\. (\d+) passed; 0 failed; 0 ignored;/m.exec(text);
  return Number(total?.[1]) === expected.size ? { status: 'pass', count: seen.size }
    : { status: 'inconclusive', issue: 'invalid-count' };
}

function command(job, report) {
  const env = { ...process.env };
  for (const key of Object.keys(env)) {
    if (/^(TND_(?:CASE|PART|CONTROLS|RAN|.+_SHOTS)|TD_CAPTURE_LIMIT_TEST_CHILD|NODE_TEST_CONTEXT)$/i.test(key)) delete env[key];
  }
  if (job.kind === 'node') env.TND_RAN = report;
  if (job.caseName) env.TND_CASE = job.caseName;
  return new Promise((resolve, reject) => {
    const [program, ...args] = job.command;
    const child = spawn(program, args, { cwd: root, env, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
    let text = '', overflow = false, buildMs = null;
    const start = performance.now();
    for (const stream of [child.stdout, child.stderr]) {
      stream.setEncoding('utf8');
      stream.on('data', chunk => {
        if (job.kind === 'rust' && buildMs === null && /running \d+ tests?\b/.test(chunk)) buildMs = Math.round(performance.now() - start);
        if (text.length + chunk.length > 4 * 1024 * 1024) overflow = true;
        if (!overflow) text += chunk;
      });
    }
    child.once('error', reject);
    child.once('close', code => resolve({ code, text, overflow, buildMs, elapsedMs: Math.round(performance.now() - start) }));
  });
}

function inputs(job, source) {
  return job.pkg === 'tailnet-desk-input' ? source.input : source.tree;
}

function changedSince(job, source) {
  const now = snapshot();
  return now.revision !== source.revision || inputs(job, now) !== inputs(job, source);
}

async function execute(job) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tnd-check-'));
  const report = path.join(dir, 'cases.json');
  try {
    const { code, text, overflow, elapsedMs, buildMs } = await command(job, report);
    const parts = fs.existsSync(report) ? readJson(report) : null;
    const verdict = overflow ? { status: 'inconclusive', issue: 'output-limit' } : judge(job, code, text, parts);
    if (verdict.status !== 'pass') {
      const locations = text.match(/(?:^error\[E\d{4}\]|(?:src-tauri|crates|tests)[\\/][\w.\\/-]+\.(?:rs|cjs):\d+:\d+)/gm);
      if (locations) console.error(job.checks[0].id, [...new Set(locations)].slice(0, 12).join(' '));
    }
    const testMs = job.kind !== 'rust' ? elapsedMs : buildMs === null ? null : elapsedMs - buildMs;
    return { ...verdict, elapsedMs, buildMs, testMs };
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function runOne(job, source, environment) {
  const commandKey = job.caseName ? [job.command, job.caseName] : job.command;
  const key = digest([source.revision, inputs(job, source), environment, commandKey]);
  const checks = job.checks.map(({ id, host }) => ({ id, host }));
  // Unknown names come from the command line. Do not log them verbatim.
  if (job.caseName) checks[0].caseDigest = digest(job.caseName);
  const requestId = randomUUID();
  const { source: origin, result, waitMs } = await coordinate({ dir: queueDir, key,
    resource: job.kind === 'rust' ? 'cargo' : null,
    // Live native requests may join; a past desktop/runtime cannot prove the current one.
    ttlMs: job.minScreens ? 0 : undefined,
    execute: async () => {
      const runId = randomUUID();
      if (changedSince(job, source)) return { runId, status: 'not-run', issue: 'inputs-changed' };
      const before = job.minScreens && desktopFor(job);
      if (before?.issue) return { runId, status: 'not-run', issue: before.issue };
      const verdict = await execute(job);
      if (before) {
        verdict.desktop = before.profile;
        const after = desktopFor(job);
        if (after.issue || digest(after.profile) !== digest(before.profile)) {
          verdict.status = 'inconclusive';
          verdict.issue = after.issue || 'desktop-changed';
        }
      }
      if (changedSince(job, source) || platform(job.kind) !== environment) return { runId, status: 'inconclusive', issue: 'inputs-changed' };
      return { runId, ...verdict };
    },
  });
  const receipt = { requestId, key, at: Date.now(), revision: source.revision, tree: source.tree,
    environment, checks, source: origin, waitMs, ...result };
  if (!result.runId || (origin !== 'run' && (changedSince(job, source) || platform(job.kind) !== environment))) {
    receipt.status = 'inconclusive';
    receipt.issue = result.runId ? 'inputs-changed' : 'no-execution-record';
  } else if (result.desktop && origin === 'joined' && digest(desktopFor(job).profile ?? null) !== digest(result.desktop)) {
    receipt.status = 'inconclusive';
    receipt.issue = 'desktop-changed';
  }
  save(receipts, requestId, receipt);
  return receipt;
}

function run(ids, only, caseName) {
  return runJobs(jobsFor(ids, only, caseName));
}

function runNative(ids) {
  return runJobs(nativeJobs(ids));
}

async function runJobs(jobs) {
  const source = snapshot();
  const environments = new Map();
  const results = [];
  // No concurrent Cargo jobs, even across CLI sessions. Node work goes on
  // while Rust builds, without launching every Playwright suite at once.
  async function lane(selected) {
    for (const job of selected) {
      if (!environments.has(job.kind)) environments.set(job.kind, platform(job.kind));
      const receipt = await runOne(job, source, environments.get(job.kind));
      results.push(receipt);
      if (receipt.issue === 'inputs-changed') break;
    }
  }
  await Promise.all([lane(jobs.filter(j => j.kind === 'rust')), lane(jobs.filter(j => j.kind !== 'rust'))]);
  const current = snapshot();
  const complete = current.revision === source.revision && results.length === jobs.length &&
    jobs.every(job => inputs(job, current) === inputs(job, source)) && results.every(r => !['not-run', 'inconclusive'].includes(r.status));
  return { ok: complete && results.every(r => r.status === 'pass' && !r.unstable), complete, results };
}

module.exports = { jobsFor, judge, nodeComplete, run, runNative, receipts };

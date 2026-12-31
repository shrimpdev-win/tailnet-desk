'use strict';

const { execFileSync } = require('node:child_process');
const path = require('node:path');
const { scenarios } = require('./catalog.cjs');

const rust = [
  'Run cargo check --workspace --locked',
  'Run cargo clippy --workspace --all-targets --locked -- -D warnings',
  'Run cargo test --workspace --locked',
];
const workspace = 'Test the viewer and launcher with isolated peers';
const groups = Array.from({ length: 5 }, (_, i) => 'workspace (' + (i + 1) + ')');
const required = new Map([
  ['check (1.92.0)', rust],
  ['check (stable)', rust],
  ...groups.map(name => [name, [workspace]]),
  ['policy', [
    'Check browser, logging and dependency policies',
    'Check verification evidence',
    'Run cargo fmt --all -- --check',
    'Check advisories, bans and licenses for the Windows target in deny.toml',
  ]],
]);

// Snapshot the runner's own partition outside the pure comparison functions.
function listGroups() {
  const files = new Map();
  try {
    for (const [i, name] of groups.entries()) {
      const output = execFileSync(process.execPath, [
        'tests/run-all.cjs', '--list', '--shard=' + (i + 1) + '/5',
      ], { cwd: path.resolve(__dirname, '../..'), encoding: 'utf8', stdio: 'pipe', windowsHide: true });
      const list = output.trim().split(/\r?\n/);
      if (list.every(file => /^tests\/[\w.-]+\.cjs$/.test(file))) files.set(name, list);
    }
  } catch {
    // Unavailable membership cannot establish coverage.
    files.clear();
  }
  return files;
}

let members;

function shadowMisses(failedNames, selection) {
  if (!selection.full && [...failedNames].some(name => groups.includes(name))) members ??= listGroups();
  const selected = new Set();
  for (const id of selection.ids) {
    for (const check of scenarios[id].checks) {
      if (check.kind === 'node') selected.add(check.file);
    }
  }
  const misses = new Set();
  for (const name of failedNames) {
    if (!required.has(name)) misses.add('unknown-job');
    // Full scope already requests CI review. Filtered Rust tests cannot cover
    // a toolchain job, and one selected file cannot cover a mixed shard.
    else if (!selection.full && !members?.get(name)?.every(file => selected.has(file))) misses.add(name);
  }
  return [...misses];
}

function evaluateCI(run, revision, selection) {
  const issues = new Set();
  const failed = new Set();
  function result(status) {
    return { status, issues: [...issues], misses: failed.size ? shadowMisses(failed, selection) : [] };
  }
  if (run == null) return result('not-run');
  if (run.workflowName !== 'Checks') issues.add('Unexpected workflow');
  if (typeof revision !== 'string' || !/^[a-f0-9]{40}$/.test(revision) || run.headSha !== revision) {
    issues.add('Missing or mismatched revision');
  }
  if (!Number.isSafeInteger(run.databaseId) || run.databaseId <= 0) issues.add('Invalid run ID');
  if (issues.size) return result('inconclusive');

  function inspect(item, kind) {
    if (item?.status !== 'completed') issues.add(kind + ' incomplete');
    if (item?.conclusion === 'failure') {
      issues.add(kind + ' failed');
      return true;
    }
    if (item?.conclusion !== 'success') issues.add(kind + ' did not succeed');
    return false;
  }

  const workflowFailed = inspect(run, 'Workflow');
  const seen = new Set();
  for (const job of Array.isArray(run.jobs) ? run.jobs : []) {
    const name = job?.name;
    const expected = required.get(name);
    if (!expected) issues.add('Unknown job');
    if (seen.has(name)) issues.add('Duplicate job');
    seen.add(name);
    const jobFailed = inspect(job, 'Job');
    let setupFailed = false;

    const steps = Array.isArray(job?.steps) ? job.steps : [];
    for (const step of steps) {
      if (step?.conclusion === 'skipped' && !expected?.includes(step.name)) continue;
      if (inspect(step, 'Step')) {
        if (!expected || expected.includes(step.name)) failed.add(name);
        else setupFailed = true;
      }
    }
    if (jobFailed && !setupFailed) failed.add(name);
    for (const label of expected ?? []) {
      const matches = steps.filter(step => step?.name === label);
      if (matches.length !== 1) issues.add('Missing or duplicate required step');
    }
  }
  if ([...required.keys()].some(name => !seen.has(name))) issues.add('Missing job');
  if (workflowFailed && !failed.size && !issues.has('Step failed')) failed.add('unknown-job');
  if (failed.size) return result('fail');
  return result(issues.size ? 'inconclusive' : 'pass');
}

module.exports = { evaluateCI, shadowMisses };

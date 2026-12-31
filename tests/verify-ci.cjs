'use strict';

const assert = require('node:assert/strict');
const { test } = require('node:test');
const { recommend } = require('../scripts/verify/catalog.cjs');
const { evaluateCI, shadowMisses } = require('../scripts/verify/ci.cjs');

const revision = 'abc12345'.repeat(5);
const move = recommend(['ui/scripts/window-move.js']);
const settings = recommend(['ui/scripts/settings.js']);
const success = { status: 'completed', conclusion: 'success' };

function job(name, labels) {
  const steps = ['Set up job', ...labels, 'Post Run actions/checkout', 'Complete job']
    .map((name, i) => ({ name, number: i + 1, ...success }));
  steps.at(-2).conclusion = 'skipped';
  return { name, ...success, steps };
}

function green() {
  return {
    headSha: revision, workflowName: 'Checks', ...success, databaseId: 52359569136,
    jobs: [
      ...['1.92.0', 'stable'].map(version => job('check (' + version + ')', [
        'Run cargo check --workspace --locked',
        'Run cargo clippy --workspace --all-targets --locked -- -D warnings',
        'Run cargo test --workspace --locked',
      ])),
      ...[1, 2, 3, 4, 5].map(i => job('workspace (' + i + ')', [
        'Test the viewer and launcher with isolated peers',
      ])),
      job('policy', [
        'Check browser, logging and dependency policies',
        'Check verification evidence',
        'Run cargo fmt --all -- --check',
        'Check advisories, bans and licenses for the Windows target in deny.toml',
      ]),
    ],
  };
}

test('a complete Checks run accepts skipped cleanup and arbitrary job order', () => {
  const run = green();
  run.jobs.reverse();
  const before = structuredClone(run);
  assert.deepEqual(evaluateCI(run, revision, move), { status: 'pass', issues: [], misses: [] });
  assert.deepEqual(run, before);
  assert.equal(evaluateCI(null, revision, move).status, 'not-run');
});

test('incomplete or unrelated green evidence cannot pass', () => {
  for (const change of [
    run => { run.workflowName = 'Other'; },
    run => { run.headSha = 'b'.repeat(40); },
    run => { run.databaseId = null; },
    run => { run.status = 'in_progress'; },
    run => { run.conclusion = 'cancelled'; },
    run => { run.jobs = null; },
    run => { run.jobs.pop(); },
    run => { run.jobs.push(run.jobs[0]); },
    run => { run.jobs[4] = run.jobs[5]; },
    run => { run.jobs.push(job('Other', [])); },
    run => { run.jobs[1].status = 'queued'; },
    run => { run.jobs[2].conclusion = 'timed_out'; },
    run => { run.jobs[3].steps = null; },
    run => { run.jobs[4].steps.splice(1, 1); },
    run => { run.jobs[5].steps[1].conclusion = 'skipped'; },
    run => { run.jobs[0].steps[3].conclusion = 'skipped'; },
    run => { run.jobs[1].steps[2].status = 'in_progress'; },
    run => { run.jobs[7].steps[3].conclusion = 'skipped'; },
    run => { run.jobs[7].steps.push(run.jobs[7].steps[1]); },
  ]) {
    const run = green();
    change(run);
    const result = evaluateCI(run, revision, move);
    assert.equal(result.status, 'inconclusive', String(change));
    assert.ok(result.issues.length);
  }
});

test('a missing failed shard stays visible even with incomplete evidence', () => {
  const run = green();
  run.conclusion = 'failure';
  run.jobs[2].conclusion = 'failure';
  run.jobs[2].steps[1].conclusion = 'failure';
  const installer = recommend(['src-tauri/nsis/hooks.nsh']);
  const result = evaluateCI(run, revision, installer);
  assert.equal(result.status, 'fail');
  assert.deepEqual(result.misses, ['workspace (1)']);
  assert.deepEqual(evaluateCI(run, revision, settings).misses, []);
  assert.deepEqual(evaluateCI(run, revision, move).misses, []);
  run.jobs.splice(2, 1);
  assert.deepEqual(evaluateCI(run, revision, settings).misses, ['unknown-job']);
  assert.deepEqual(evaluateCI(run, 'd'.repeat(40), settings).misses, []);
});

test('toolchain setup failures block release without implicating an untested product path', () => {
  const run = green();
  run.conclusion = run.jobs[0].conclusion = 'failure';
  run.jobs[0].steps[0].conclusion = 'failure';
  for (const step of run.jobs[0].steps.slice(1)) step.conclusion = 'skipped';
  const result = evaluateCI(run, revision, move);
  assert.equal(result.status, 'inconclusive');
  assert.deepEqual(result.misses, []);
});

test('only whole shards are covered and compatibility does not imply Rust coverage', () => {
  const mixed = 'workspace (3)';
  assert.deepEqual(shadowMisses([mixed], move), [mixed]);
  assert.deepEqual(shadowMisses([mixed], settings), [mixed]);
  const both = recommend(['ui/scripts/settings.js', 'ui/scripts/window-move.js']);
  assert.deepEqual(shadowMisses([mixed], both), []);
  const coarse = ['check (1.92.0)', 'check (stable)', 'policy'];
  assert.deepEqual(shadowMisses(coarse, move), coarse);
  assert.deepEqual(shadowMisses(coarse, recommend([])), []);
});

test('failed steps override green summaries and unknown names never escape', () => {
  const run = green();
  run.jobs[0].steps[1].conclusion = 'failure';
  const extra = job('private/path', ['private diagnostic']);
  extra.conclusion = 'failure';
  run.jobs.push(extra, extra);
  const result = evaluateCI(run, revision, move);
  assert.equal(result.status, 'fail');
  assert.deepEqual(result.misses, ['check (1.92.0)', 'unknown-job']);
  assert.doesNotMatch(JSON.stringify(result), /private/);
});

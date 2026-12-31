'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { randomUUID } = require('node:crypto');
const { root, state, snapshot, changed, fileHash, readJson, save } = require('./verify/source.cjs');
const { scenarios, recommend } = require('./verify/catalog.cjs');
const { run, runNative, receipts } = require('./verify/run.cjs');
const { describe, protocols, replay } = require('./verify/replay.cjs');
const { candidateFrom, fieldResults, gate } = require('./verify/release.cjs');

const usage = `node scripts/verify.cjs COMMAND
  plan [--base REF | FILE...]            recommend checks only; default: staged, unstaged and new files
  run S1 [S2 ...] [--only SELECTOR]      run a kind (rust, node, hooks), host (app, service, viewer, shared) or check ID
  run S4 --only CHECK --case NAME        run one exact registered browser case in the named check
  native S2 [S6 S8]                      isolated viewer, Win32 placement, capture pressure and WebView2 recovery (not field evidence)
  history                               show the latest 20 local receipts
  replay [NAME [app|service [TRACE]]]    list protocols, show a contract or judge a JSON event array
  pair NAME TRACES                      compare independent app and service observations
  probe                                 collect local Windows facts without changing the desktop
  field S1 app|service                  show the required observations (use shared for S10)
  preflight MANIFEST SETUP CHECKS_JSON   check an array of preparations without opening a session
  session MANIFEST SETUP S1:app [...]    supervised lab session over JSON lines
  samples MANIFEST                      export field timing samples for comparison
  compare BASELINE CANDIDATE             compare two JSON sample arrays
  audit CI_JSON [--base REF | FILE...]   compare suggested scope to a Checks run
  gate MANIFEST SETUP CI_JSON SCOPE      verify required work, frozen source, installer, CI and field evidence`;

function scope(args) {
  if (args[0] === '--base' && args.length === 2) return changed(args[1]);
  if (args.some(arg => arg.startsWith('-'))) throw new Error('Invalid change scope');
  return args.length ? args : changed();
}

function plan(args) {
  const selected = recommend(scope(args));
  // A failure outside the suggested subset suspends narrowing until the
  // catalog is revised. This never turns off a CI job or omits a field gate.
  const reviewDir = path.join(state, 'misses', fileHash(path.join(root, 'scripts/verify/catalog.cjs')));
  if (fs.existsSync(reviewDir) && fs.readdirSync(reviewDir).some(entry => entry.endsWith('.json'))) {
    return { ...recommend([]), reasons: ['Review recorded coverage misses before narrowing'], reviewDir };
  }
  return { ...selected, reviewDir };
}

function history() {
  if (!fs.existsSync(receipts)) return [];
  return fs.readdirSync(receipts).filter(file => file.endsWith('.json')).map(file => readJson(path.join(receipts, file)))
    .sort((a, b) => b.at - a.at).slice(0, 20);
}

async function main([cmd, ...args]) {
  if (!cmd || cmd === '--help' || cmd === 'help') return usage;
  if (cmd === 'plan') {
    const { reviewDir, ...recommendation } = plan(args);
    return { ...recommendation, advisory: true, fullCIRequired: true,
      scenarios: recommendation.ids.map(id => ({ id, ...scenarios[id] })) };
  }
  if (cmd === 'audit' && args.length) {
    const ci = readJson(args.shift());
    const { reviewDir, ...recommendation } = plan(args);
    const { revision } = snapshot();
    if (changed().length) return { ok: false, status: 'inconclusive', issues: ['CI cannot attest to an uncommitted checkout'] };
    const result = require('./verify/ci.cjs').evaluateCI(ci, revision, recommendation);
    if (result.misses.length) save(reviewDir, randomUUID(), { revision, misses: result.misses });
    return { ok: result.status === 'pass', ...result, recommendation };
  }
  if (cmd === 'native' && args.length) {
    const report = await runNative(args);
    return { ...report, scope: 'isolated-windows', field: 'not-run', fullCIRequired: true };
  }
  if (cmd === 'run') {
    const selector = args.indexOf('--case');
    if (selector !== -1 && (selector !== args.length - 2 || !args[selector + 1])) return usage;
    const caseName = selector === -1 ? undefined : args.splice(selector)[1];
    const option = args.indexOf('--only');
    if (option !== -1 && (option !== args.length - 2 || !args[option + 1])) return usage;
    const only = option === -1 ? undefined : args.splice(option)[1];
    if (!args.length) return usage;
    const report = await run(args, only, caseName);
    return { ...report, scope: 'local', windows: 'not-run', fullCIRequired: true };
  }
  if (cmd === 'history' && !args.length) return history();
  if (cmd === 'replay') {
    if (!args.length) return Object.keys(protocols);
    if (args.length <= 2) return describe(args[0], args[1] ?? 'app');
    if (args.length === 3) {
      const result = replay(args[0], args[1], readJson(args[2]));
      return { ok: result.status === 'pass', ...result };
    }
  }
  if (cmd === 'pair' && args.length === 2) {
    const observations = readJson(args[1]);
    const app = replay(args[0], 'app', observations.app);
    const service = replay(args[0], 'service', observations.service);
    return { ok: app.status === 'pass' && service.status === 'pass', app, service };
  }
  if (cmd === 'probe' && !args.length) {
    const facts = require('./verify/windows.cjs').probe();
    if (facts.status !== 'ok') process.exitCode = 2;
    return facts;
  }
  if (cmd === 'field' && args.length === 2) return require('./verify/field.cjs').describeField(...args);
  if (cmd === 'preflight' && args.length === 3) {
    return require('./verify/session.cjs').preview(candidateFrom(args[0]), args[1], readJson(args[2]));
  }
  if (cmd === 'session' && args.length >= 3) {
    return require('./verify/session.cjs').session(candidateFrom(args[0]), args[1], args.slice(2), process.stdin,
      row => console.log(JSON.stringify(row)));
  }
  if (cmd === 'samples' && args.length === 1) {
    const rows = fieldResults(candidateFrom(args[0]));
    if (rows.some(row => !row.sample)) throw new Error('Cannot omit untimed sessions');
    return rows.map(row => row.sample);
  }
  if (cmd === 'compare' && args.length === 2) {
    const report = require('./verify/metrics.cjs').compare(readJson(args[0]), readJson(args[1]));
    return { ok: report.complete, ...report };
  }
  if (cmd === 'gate' && args.length === 4) return gate(candidateFrom(args[0]), args[1], readJson(args[2]), args[3]);
  throw new Error('Invalid invocation');
}

if (require.main === module) {
  const args = process.argv.slice(2);
  main(args).then(result => {
    if (typeof result === 'string') {
      console.log(result);
      if (args.length && !['--help', 'help'].includes(args[0])) process.exitCode = 2;
    } else {
      console.log(JSON.stringify(result, null, 2));
      if (result.ok === false) process.exitCode = 1;
    }
  }, () => {
    // Child errors can contain commands, private file names or input snippets.
    console.error('Verification incomplete. Check arguments, input records, tool availability and source state. See --help.');
    process.exitCode = 2;
  });
}

module.exports = { main };

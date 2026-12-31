'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { randomUUID } = require('node:crypto');
const { root, state, snapshot, fileHash, digest, output, changed, readJson, save } = require('./source.cjs');
const { scenarios } = require('./catalog.cjs');
const { describeField } = require('./field.cjs');

const builds = path.join(state, 'builds');
const candidates = path.join(state, 'candidates');
const semver = value => typeof value === 'string' && /^\d+\.\d+\.\d+$/.test(value);
const sha = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);
const revision = value => typeof value === 'string' && /^[a-f0-9]{40}$/.test(value);
const uuid = value => typeof value === 'string' && /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/.test(value);
const tasks = Object.keys(scenarios).flatMap(scenario => (scenario === 'S10' ? ['shared'] : ['app', 'service'])
  .map(host => `${scenario}:${host}`));

function targetVersion(cwd = root) {
  const version = readJson(path.join(cwd, 'package.json'))?.version;
  if (!semver(version)) throw new Error('Unexpected release version');
  return version;
}

function requiredSet(required) {
  if (!Array.isArray(required) || !required.length || !required.every(revision)) throw new Error('Expected required commit IDs');
  return [...new Set(required)].sort();
}

function readScope(file) {
  const scope = readJson(file);
  if (!semver(scope?.version) || Object.keys(scope).length !== 2 || !Object.hasOwn(scope, 'required')) {
    throw new Error('Invalid release scope');
  }
  return scope;
}

function frozenSource({ required, version }, cwd = root) {
  if (!semver(version) || targetVersion(cwd) !== version) {
    throw new Error('Unexpected release version');
  }
  required = requiredSet(required);
  const { revision: head, tree } = snapshot(cwd);
  if (changed(head, cwd).length) throw new Error('Release requires a clean source checkout');
  for (const commit of required) output('git', ['merge-base', '--is-ancestor', commit, head], cwd);
  return { revision: head, tree, version, required };
}

function begin(scopeFile) {
  const buildId = randomUUID();
  save(builds, buildId, frozenSource(readScope(scopeFile)));
  return buildId;
}

function distinctArtifacts({ setupSha256, appSha256, serviceSha256 }) {
  const hashes = [setupSha256, appSha256, serviceSha256];
  return hashes.every(sha) && new Set(hashes).size === 3;
}

// makensis sees the bundle marker before Tauri restores the original GUI.
// Bind its two compile-time hashes to the file makensis actually produced.
function stamp(buildId, receipt, raw, app, svc) {
  const info = fs.lstatSync(receipt);
  if (!uuid(buildId) || !info.isFile() || info.size !== 0 ||
      path.basename(receipt) !== `tailnet-desk.exe.${buildId}.sha256` ||
      !/^[A-F0-9]{64}$/.test(app) || !/^[A-F0-9]{64}$/.test(svc) || app === svc) {
    throw new Error('Invalid NSIS reservation');
  }
  fs.writeFileSync(receipt, [buildId, app, svc, fileHash(raw)].join(':'), { flag: 'r+' });
}

function bundledBinaries(buildId, receipt, service, rawSha256) {
  const info = fs.lstatSync(receipt);
  if (!info.isFile() || info.size !== 36 + 3 * 65) throw new Error('Expected a single NSIS receipt');
  const [id, app, svc, raw] = fs.readFileSync(receipt, 'utf8').split(':');
  if (!uuid(buildId) || id !== buildId || !sha(raw) || raw !== rawSha256 ||
      !/^[A-F0-9]{64}$/.test(app) || !/^[A-F0-9]{64}$/.test(svc) ||
      svc.toLowerCase() !== fileHash(service) || app === svc) {
    throw new Error('Invalid NSIS payload receipt');
  }
  return { appSha256: app.toLowerCase(), serviceSha256: svc.toLowerCase() };
}

function seal(setup, setupSha256, buildId, receipt, service, rawSha256) {
  if (!uuid(buildId) || setupSha256 !== fileHash(setup)) throw new Error('Published installer mismatch');
  const ticket = path.join(builds, buildId + '.json');
  const start = readJson(ticket);
  const inputs = { ...start, buildId, setupSha256, ...bundledBinaries(buildId, receipt, service, rawSha256) };
  if (!distinctArtifacts(inputs)) throw new Error('Expected distinct artifacts');
  if (digest(frozenSource(start)) !== digest(start)) throw new Error('Source changed during packaging');
  const id = digest(inputs);
  save(candidates, id, { id, ...inputs });
  fs.unlinkSync(ticket);
  return path.join(candidates, id + '.json');
}

function candidateFrom(file) {
  const { id, ...inputs } = readJson(file);
  if (!sha(id) || id !== digest(inputs) || !uuid(inputs.buildId) || !revision(inputs.revision) ||
      !sha(inputs.tree) || !distinctArtifacts(inputs) ||
      !Array.isArray(inputs.required) || !inputs.required.length || !inputs.required.every(revision) ||
      !semver(inputs.version)) {
    throw new Error('Invalid candidate manifest');
  }
  return { id, ...inputs };
}

function fieldDir(candidate, ledger = state) {
  return path.join(ledger, 'field', candidate.id);
}

function fieldResults(candidate, ledger) {
  const dir = fieldDir(candidate, ledger);
  if (!fs.existsSync(dir)) return [];
  const results = new Map();
  for (const location of [path.join(dir, 'started'), dir]) {
    if (!fs.existsSync(location)) continue;
    for (const file of fs.readdirSync(location)) {
      if (!file.endsWith('.json')) continue;
      const row = readJson(path.join(location, file));
      if (!uuid(row?.runId) || file !== row.runId + '.json') throw new Error('Invalid field filename');
      if (location === dir) {
        const start = results.get(file);
        if (!start || start.unstable || ['candidateId', 'setupSha256', 'scenario', 'host'].some(key => start[key] !== row[key])) {
          throw new Error('Missing or mismatched field start');
        }
      } else if (row.status !== 'inconclusive') throw new Error('Invalid field start');
      results.set(file, row);
    }
  }
  return [...results.values()];
}

function measured(row) {
  const { sample, scenario, host, runId } = row;
  return sample?.source === 'run' && !sample.unstable && sample.runId === runId &&
    sample.build === row.setupSha256 && sample.scenario === scenario && sample.host === host &&
    sample.status === row.status && sha(sample.environment) && sample.protocol === digest(describeField(scenario, host)) &&
    [sample.retry, sample.duplicate].every(flag => flag === undefined || typeof flag === 'boolean') &&
    ['elapsedMs', 'preparedMs', 'handsOnMs', 'installMs', 'restoreMs'].every(key =>
      Number.isSafeInteger(sample[key]) && sample[key] >= 0 && sample[key] <= sample.elapsedMs) &&
    sample.installMs + sample.restoreMs <= sample.elapsedMs;
}

function decide(candidate, current, setupHash, ci, results, local) {
  const issues = new Set();
  if (current.revision !== candidate.revision || current.tree !== candidate.tree || !semver(current.version) ||
      current.version !== candidate.version || digest(requiredSet(current.required)) !== digest(requiredSet(candidate.required))) {
    issues.add('Candidate source changed');
  }
  if (!distinctArtifacts(candidate) || setupHash !== candidate.setupSha256) issues.add('Installer changed');
  if (ci.status !== 'pass' || ci.unstable || ci.misses.length) issues.add('Required CI evidence unavailable');
  const hooks = local.filter(row => row.tree === candidate.tree && row.revision === candidate.revision &&
    row.checks?.some(check => check.id === 'nsis-hooks'));
  if (!hooks.length || hooks.some(row => row.status !== 'pass' || row.unstable || !uuid(row.runId))) {
    issues.add('NSIS hook verification missing or unresolved');
  }
  const seen = new Set(), covered = new Set();
  for (const row of results) {
    const task = `${row?.scenario}:${row?.host}`;
    if (!tasks.includes(task) || typeof row.scenario !== 'string' || typeof row.host !== 'string' ||
        row.candidateId !== candidate.id || row.setupSha256 !== candidate.setupSha256 ||
        !uuid(row.runId) || seen.has(row.runId) || !sha(row.evidence) || row.unstable || !measured(row)) {
      issues.add('Duplicate or unrelated evidence');
      continue;
    }
    seen.add(row.runId);
    if (row.status !== 'pass' || row.firstMismatch !== null || !Array.isArray(row.issues) || row.issues.length) {
      issues.add(task + ' has unresolved evidence');
    } else covered.add(task);
  }
  const missing = tasks.filter(task => !covered.has(task));
  return { ok: !issues.size && !missing.length, issues: [...issues], missing, verified: covered.size, required: tasks.length, ci };
}

function gate(candidate, setup, run, scopeFile) {
  const current = frozenSource(readScope(scopeFile));
  const ci = require('./ci.cjs').evaluateCI(run, candidate.revision, { ids: Object.keys(scenarios), full: true });
  if (run?.unstable) ci.unstable = true;
  const { receipts } = require('./run.cjs');
  const local = fs.existsSync(receipts) ? fs.readdirSync(receipts).filter(file => file.endsWith('.json'))
    .map(file => readJson(path.join(receipts, file))) : [];
  return decide(candidate, current, fileHash(setup), ci, fieldResults(candidate), local);
}

module.exports = { candidateFrom, fieldDir, fieldResults, targetVersion, tasks, decide, gate };

if (require.main === module) {
  const [action, ...args] = process.argv.slice(2);
  try {
    if (action === 'begin' && args.length === 1) console.log(begin(...args));
    else if (action === 'stamp' && args.length === 5) stamp(...args);
    else if (action === 'payload' && args.length === 4) console.log(JSON.stringify(bundledBinaries(...args)));
    else if (action === 'seal' && args.length === 6) console.log(seal(...args));
    else throw new Error('Invalid arguments');
  } catch {
    console.error(action === 'stamp' || action === 'payload'
      ? 'NSIS verification failed: check the build reservation, installer and bundled binaries.'
      : 'Candidate not recorded: check the required commits, clean checkout, build inputs and verified artifacts.');
    process.exitCode = 2;
  }
}

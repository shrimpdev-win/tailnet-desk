'use strict';

const required = ['S1', 'S2', 'S3', 'S4', 'S5'];
const requiredHosts = ['app', 'service'];
const minimumSamples = 3;
const hosts = [...requiredHosts, 'viewer', 'shared'];
const sides = ['baseline', 'candidate'];
const costs = ['elapsedMs', 'handsOnMs'];
const reasons = ['tool', 'environment', 'product'];
const digest = value => typeof value === 'string' && /^[a-f0-9]{64}$/i.test(value);

function validate(row) {
  if (!row || typeof row !== 'object' || Array.isArray(row) ||
      typeof row.scenario !== 'string' || !/^S([1-9]|10)$/.test(row.scenario) ||
      !hosts.includes(row.host) ||
      ![row.environment, row.protocol, row.build].every(digest) ||
      typeof row.runId !== 'string' || !row.runId.trim() ||
      !['pass', 'fail', 'inconclusive', 'not-run'].includes(row.status) ||
      !['run', 'joined', 'reused'].includes(row.source) ||
      !costs.every(key => Number.isFinite(row[key]) && row[key] >= 0) || row.handsOnMs > row.elapsedMs ||
      ![row.retry, row.duplicate].every(v => v === undefined || typeof v === 'boolean') ||
      (row.reason !== undefined && !reasons.includes(row.reason))) {
    throw new TypeError('Invalid verification sample');
  }
}

function summary() {
  const buckets = ['started', 'pass', 'fail', 'inconclusive', 'not-run', 'retry',
    'duplicate', 'unstable', 'joined', 'reused', 'firstFailure', ...reasons, 'unknown'];
  return {
    repeated: 0,
    ...Object.fromEntries(buckets.map(key => [key, { count: 0, elapsedMs: 0, handsOnMs: 0 }])),
    unstableRate: null,
  };
}

function add(a, b) {
  if (!Number.isFinite(a + b)) throw new RangeError('Verification cost overflow');
  return a + b;
}

function record(bucket, row) {
  bucket.count++;
  for (const key of costs) bucket[key] = add(bucket[key], row[key]);
}

function account(stats, row) {
  record(stats[row.status], row);
  if (row.status === 'not-run') return;
  record(stats.started, row);
  if (row.retry) record(stats.retry, row);
  if (row.duplicate) record(stats.duplicate, row);
  if (row.status === 'fail' && !row.retry) record(stats.firstFailure, row);
  if (row.status === 'inconclusive') {
    record(stats[row.reason ?? 'unknown'], row);
    if (row.reason === 'tool' || row.reason === 'environment') record(stats.unstable, row);
  }
  stats.unstableRate = stats.unstable.count / stats.started.count;
}

function median(rows, key) {
  const values = rows.map(row => row[key]).sort((a, b) => a - b);
  const mid = Math.floor(values.length / 2);
  if (values.length % 2) return values[mid];
  return values[mid - 1] + (values[mid] - values[mid - 1]) / 2;
}

function measure(rows, builds) {
  const passes = rows.filter(row => row.status === 'pass' && !row.retry && !row.duplicate);
  return {
    samples: passes.length,
    incomplete: rows.some(row => row.status !== 'pass'),
    median: builds.size !== 1 || passes.length < minimumSamples ? null : {
      elapsedMs: median(passes, 'elapsedMs'),
      handsOnMs: median(passes, 'handsOnMs'),
    },
  };
}

function reduction(before, after) {
  if (!before) return null;
  const result = (before - after) / before;
  return Number.isFinite(result) ? result : null;
}

function diagnose(cases, builds, distinctBuilds) {
  const blockers = [];
  if (sides.some(side => builds[side].size > 1)) blockers.push('mixed-builds');
  else if (builds.baseline.size && builds.candidate.size && !distinctBuilds) blockers.push('same-build');
  if (cases.some(item => !requiredHosts.includes(item.host))) blockers.push('unsupported-host');
  if (cases.some(item => item.baseline.incomplete || item.candidate.incomplete)) blockers.push('unsuccessful-run');

  const remainingByCondition = [];
  let remaining = 0;
  for (const scenario of required) {
    for (const host of requiredHosts) {
      // Every observed condition must stand on its own, including unmatched extra groups.
      const matches = cases.filter(item => item.scenario === scenario && item.host === host);
      if (!matches.length) matches.push(null);
      for (const item of matches) {
        const baseline = Math.max(0, minimumSamples - (item?.baseline.samples ?? 0));
        const candidate = Math.max(0, minimumSamples - (item?.candidate.samples ?? 0));
        remainingByCondition.push({ scenario, host, baseline, candidate });
        remaining += baseline + candidate;
      }
    }
  }
  return { remaining, remainingByCondition, blockers };
}

function compare(baseline, candidate) {
  const inputs = { baseline, candidate };
  const stats = { baseline: summary(), candidate: summary() };
  const builds = { baseline: new Set(), candidate: new Set() };
  const runs = new Map();
  const groups = new Map();
  let duplicatesKnown = true;

  for (const side of sides) {
    if (!Array.isArray(inputs[side])) throw new TypeError('Expected sample arrays');
    for (const row of inputs[side]) {
      validate(row);
      if (row.source !== 'run') {
        record(stats[side][row.source], row);
        continue;
      }
      const { scenario, host } = row;
      const inScope = required.includes(scenario);
      // A replay with an explicit false cannot certify a previously unmeasured run, or vice versa.
      if (inScope && requiredHosts.includes(host) && row.duplicate === undefined) duplicatesKnown = false;
      const runId = row.runId.trim();
      const key = [scenario, host, row.environment.toLowerCase(), row.protocol.toLowerCase()].join('/');
      const build = row.build.toLowerCase();
      const signature = [side, key, build, row.status, row.elapsedMs, row.handsOnMs,
        !!row.retry, !!row.duplicate, row.reason].join('|');
      if (runs.has(runId)) {
        if (runs.get(runId) !== signature) throw new TypeError('Conflicting run ID');
        stats[side].repeated++;
        continue;
      }
      runs.set(runId, signature);
      account(stats[side], row);
      if (!inScope) continue;
      builds[side].add(build);
      if (!groups.has(key)) groups.set(key, { scenario, host, baseline: [], candidate: [] });
      groups.get(key)[side].push(row);
    }
  }

  const singleBuilds = sides.every(side => builds[side].size === 1);
  const distinctBuilds = singleBuilds && [...builds.baseline][0] !== [...builds.candidate][0];
  const cases = [...groups.keys()].sort().map(key => {
    const group = groups.get(key);
    const before = measure(group.baseline, builds.baseline);
    const after = measure(group.candidate, builds.candidate);
    const comparable = requiredHosts.includes(group.host) && distinctBuilds &&
      [before, after].every(m => m.median && !m.incomplete);
    return { scenario: group.scenario, host: group.host, baseline: before, candidate: after, comparable };
  });
  const missing = required.filter(id => !requiredHosts.every(host =>
    cases.some(item => item.scenario === id && item.host === host &&
      item.baseline.samples > 0 && item.candidate.samples > 0)));
  const complete = !missing.length && cases.every(item => item.comparable);
  const totals = { baseline: null, candidate: null };
  const improvement = { elapsedMs: null, handsOnMs: null, duplicate: null };
  if (complete) {
    for (const side of sides) {
      totals[side] = { elapsedMs: 0, handsOnMs: 0 };
      for (const item of cases) {
        for (const key of costs) {
          totals[side][key] = add(totals[side][key], item[side].median[key]);
        }
      }
    }
    for (const key of costs) improvement[key] = reduction(totals.baseline[key], totals.candidate[key]);
    const duplicates = side => [...groups.values()].reduce((sum, group) =>
      sum + group[side].filter(row => row.duplicate).length, 0);
    if (duplicatesKnown && cases.every(item => item.baseline.samples === item.candidate.samples)) {
      improvement.duplicate = reduction(duplicates('baseline'), duplicates('candidate'));
    }
  }
  const diagnostics = diagnose(cases, builds, distinctBuilds);
  return { complete, distinctBuilds, missing, cases, totals, improvement, stats, diagnostics };
}

module.exports = { compare };

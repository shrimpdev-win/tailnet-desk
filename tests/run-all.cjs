'use strict';

// All files of `npm run test:workspace`, several at a time. The slow ones run in parts, so that no process waits for one long file.
// node tests/run-all.cjs [processes, 5 if not given] [--times: the slowest cases] [--shard=1/5] [--list]
const { spawn } = require('node:child_process');
const { nodeComplete } = require('../scripts/verify/run.cjs');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
let processes, shard, times = false, list = false;
for (const arg of process.argv.slice(2)) {
  const match = /^--shard=([1-5])\/5$/.exec(arg);
  if (match && !shard) shard = Number(match[1]);
  else if (/^\d+$/.test(arg) && processes === undefined) processes = Number(arg);
  else if (arg === '--times' && !times) times = true;
  else if (arg === '--list' && !list) list = true;
  else throw new Error('Invalid or repeated argument: ' + arg + ' (expected [processes] [--times] [--shard=1/5 through 5/5] [--list])');
}
processes ||= 5;
// The slowest first. A file that is not named here runs in one piece, after these.
const PARTS = { __proto__: null, 'settings-protection': 15, 'viewer-controls': 10, 'peer-access-policy': 6, 'display-privacy': 6, 'workspace-browser': 4, 'device-access': 4, shortcuts: 4, 'uac-settings': 3 };

const script = JSON.parse(fs.readFileSync(path.join(root, 'package.json'), 'utf8')).scripts['test:workspace'];
const allFiles = script.trim().split(/\s+/).slice(1).filter(arg => !arg.startsWith('-')).map(file => {
  if (!/^tests\/[\w.-]+\.cjs$/.test(file)) throw new Error('Unexpected test:workspace argument: ' + file);
  return path.basename(file, '.cjs');
});
const remaining = new Set(allFiles);
if (remaining.size !== allFiles.length) throw new Error('Duplicate file in test:workspace');
for (const name of Object.keys(PARTS)) if (!remaining.has(name)) throw new Error('Not in test:workspace: ' + name);

// Balance by whole-file runtime. Keep every part of a file on one runner for case accounting.
const shards = [
  ['viewer-controls'],
  ['peer-access-policy', 'viewer-tools'],
  ['settings-protection', 'quick-actions'],
  ['display-privacy', 'device-access', 'uac-settings'],
];
for (const group of shards) for (const name of group) {
  if (!remaining.delete(name)) throw new Error('Unknown or repeated shard file: ' + name);
}
shards.push([...remaining]); // New workspace files automatically join shard 5.
if (shards.length !== 5 || shards.some(group => !group.length)) throw new Error('Expected five nonempty workspace shards');
const files = shard ? shards[shard - 1] : allFiles;
if (list) {
  for (const name of files) console.log(`tests/${name}.cjs`);
  return;
}

const queue = [...Object.keys(PARTS).filter(name => files.includes(name)), ...files.filter(name => !PARTS[name])].flatMap(name =>
  Array.from({ length: PARTS[name] || 1 }, (_, i) => ({ name, part: PARTS[name] ? i + 1 + '/' + PARTS[name] : '' })));

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tnd-tests-'));
const failed = [], reports = {}, start = Date.now();

function run(job) {
  return new Promise(resolve => {
    const log = path.join(dir, job.name + '-' + (job.part || '1').replace('/', '-'));
    const env = { ...process.env, TND_PART: job.part, TND_RAN: log };
    for (const only of ['TND_CASE', 'TND_CONTROLS', 'NODE_TEST_CONTEXT']) delete env[only];
    const file = `tests/${job.name}.cjs`;
    const args = job.part ? [file] : ['--test', '--test-reporter=tap', file];
    const child = spawn(process.execPath, args, { cwd: root, env, stdio: ['ignore', 'pipe', 'pipe'] });
    let output = '';
    for (const stream of [child.stdout, child.stderr]) stream.setEncoding('utf8').on('data', text => { output += text; });
    const from = Date.now();
    child.on('error', e => { output += e.stack; });
    child.on('close', code => {
      const label = job.name + (job.part && ' ' + job.part);
      const report = fs.existsSync(log) ? JSON.parse(fs.readFileSync(log, 'utf8')) : { cases: [], ran: [] };
      const ok = code === 0 && (job.part || nodeComplete(file, output, report));
      console.log((ok ? 'ok   ' : 'FAIL ') + label + ' ' + ((Date.now() - from) / 1000).toFixed(0) + ' s');
      if (!ok) { failed.push(label); console.log(output); }
      if (job.part) (reports[job.name] ??= []).push(report);
      resolve();
    });
  });
}

/* Each case ran to its end exactly once, over all parts of its file. */
function missingOrTwice(name, parts) {
  const all = parts[0].cases, ran = parts.flatMap(part => part.ran.map(([one]) => one));
  if (!all.length || parts.some(part => JSON.stringify(part.cases) !== JSON.stringify(all))) return [name + ': its parts do not know the same cases'];
  return all.map(one => [one, ran.filter(other => other === one).length]).filter(([, times]) => times !== 1).map(([one, times]) => name + ', ' + one + ': ran ' + times + ' times');
}

(async () => {
  await Promise.all(Array.from({ length: processes }, async () => { while (queue.length) await run(queue.shift()); }));
  const wrong = Object.entries(reports).flatMap(([name, parts]) => missingOrTwice(name, parts));
  const cases = Object.entries(reports).flatMap(([name, parts]) => parts.flatMap(part => part.ran.map(([one, ms]) => ({ name, one, ms }))));
  if (times) for (const { name, one, ms } of cases.sort((a, b) => b.ms - a.ms).slice(0, 40)) console.log((ms / 1000).toFixed(1).padStart(6) + ' s  ' + name + ', ' + one);
  fs.rmSync(dir, { recursive: true, force: true });
  for (const line of wrong) console.log('FAIL ' + line);
  console.log(`${cases.length} cases in parts, ${files.length} files, ${((Date.now() - start) / 1000).toFixed(0)} s` + (failed.length ? ', failed: ' + failed.join(', ') : ''));
  process.exitCode = failed.length || wrong.length ? 1 : 0;
})();

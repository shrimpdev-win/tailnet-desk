'use strict';

// A slow test file can run in parts, each in a process of its own: TND_PART=2/5 runs the second of five parts.
// TND_CASE selects one exact name instead. With neither selector, all cases run.
const fs = require('node:fs');

function partOf(value = process.env.TND_PART) {
  if (!value) return () => true;
  const [, part, parts] = /^(\d+)\/(\d+)$/.exec(value)?.map(Number) || [];
  if (!(part >= 1 && part <= parts)) throw new Error('TND_PART must look like 2/5');
  return index => index % parts === part - 1;
}

/* For run-all: the cases that this file has, and those that ran to their end here. */
const cases = [], ran = [];
if (process.env.TND_RAN) process.on('exit', () => fs.appendFileSync(process.env.TND_RAN, JSON.stringify({ cases, ran }) + '\n'));
function counted(name, run) {
  if (!process.env.TND_RAN) return run;
  const counting = async (...args) => {
    const start = Date.now();
    await run(...args);
    ran.push([name, Date.now() - start]);
  };
  return Object.defineProperty(counting, 'name', { value: name });
}
function known(name) {
  if (!name || cases.includes(name)) throw new Error('Each test case needs a name of its own: ' + name);
  cases.push(name);
}

function selection(name) {
  if (process.env.TND_CASE !== undefined && name !== process.env.TND_CASE) throw new Error('Conflicting test case names');
  if (name !== undefined) {
    if (process.env.TND_PART) throw new Error('Cannot combine TND_PART with a test case');
    if (!name) throw new Error('Expected a test case name');
    return candidate => candidate === name;
  }
  const mine = partOf();
  return (_, index) => mine(index);
}

function chosen(runs, name = process.env.TND_CASE) {
  runs.forEach(run => known(run.name));
  const include = selection(name);
  const found = runs.filter((run, i) => include(run.name, i));
  if (name && !found.length) throw new Error('Unknown test case');
  return found.map(run => counted(run.name, run));
}

/* The same for a file that is written with node:test. */
function parted(test) {
  const selected = process.env.TND_CASE;
  const include = selection(selected);
  // Registration is incremental. An empty node:test run can otherwise exit successfully.
  let matched = false;
  if (selected) process.once('exit', () => {
    if (!matched) {
      console.error('Unknown test case');
      process.exitCode = 1;
    }
  });
  return (name, run) => {
    known(name);
    if (!include(name, cases.length - 1)) return;
    matched = true;
    test(name, counted(name, run));
  };
}

module.exports = { chosen, parted };

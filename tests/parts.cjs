'use strict';

// A slow test file can run in parts, each in a process of its own: TND_PART=2/5 runs the second of five parts.
// Without it a file runs all of its cases. tests/run-all.cjs starts the parts and checks that no case is missing or runs twice.
const fs = require('node:fs');

function partOf(value = process.env.TND_PART) {
  if (!value) return () => true;
  const [, part, parts] = /^(\d+)\/(\d+)$/.exec(value)?.map(Number) || [];
  if (!(part >= 1 && part <= parts)) throw new Error('TND_PART must look like 2/5: ' + value);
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

/* The cases to run: all, those of this part, or the one whose function name is given. A wrong name must not look like a success. */
function chosen(runs, name = process.env.TND_CASE) {
  runs.forEach(run => known(run.name));
  if (!name) return runs.filter((_, i) => partOf()(i)).map(run => counted(run.name, run));
  const found = runs.filter(run => run.name === name);
  if (!found.length) throw new Error('Unknown test case: ' + name);
  return found;
}

/* The same for a file that is written with node:test. */
function parted(test) {
  const mine = partOf();
  return (name, run) => {
    known(name);
    if (mine(cases.length - 1)) test(name, counted(name, run));
  };
}

module.exports = { chosen, parted };

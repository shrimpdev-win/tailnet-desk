'use strict';

const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const { isDeepStrictEqual } = require('node:util');

const { chromium } = require('playwright-core');
const { chosen } = require('./parts.cjs');

const origin = 'https://viewer.test';
const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve(__dirname, '../ui');

async function launch(args = []) {
  const options = { headless: true, ignoreDefaultArgs: ['--hide-scrollbars'], args };
  if (process.env.CHROME_PATH) return chromium.launch({ ...options, executablePath: process.env.CHROME_PATH });
  // Each start of the installed Chrome with a new profile counts as a failed Windows sign-in,
  // so a full run can lock the developer's account. Playwright's headless shell does not do that.
  try {
    return await chromium.launch(options);
  } catch (e) {
    // Only CI may fall back to the installed browser: its account cannot be locked out.
    if (!process.env.CI || !/Executable doesn't exist/.test(e.message)) throw e;
  }
  const roots = process.platform === 'win32' ? [process.env.ProgramFiles, process.env['ProgramFiles(x86)']].filter(Boolean) : [];
  const installed = ['Google/Chrome/Application/chrome.exe', 'Microsoft/Edge/Application/msedge.exe'];
  const executablePath = installed.flatMap(file => roots.map(root => path.join(root, file))).find(file => fs.existsSync(file));
  return chromium.launch({ ...options, ...(executablePath ? { executablePath } : { channel: 'chrome' }) });
}

async function context(browser, errors, options) {
  const ctx = await browser.newContext({ reducedMotion: 'reduce', viewport: { width: 1080, height: 700 }, ...options });
  ctx.setDefaultTimeout(12000);
  ctx.on('page', page => {
    page.on('pageerror', e => errors.push(e.stack || e.message));
    page.on('console', e => { if (e.type() === 'error') errors.push(e.text()); });
  });
  await ctx.route('**/*', route => {
    const url = new URL(route.request().url());
    const file = path.resolve(ui, '.' + url.pathname);
    if (url.origin !== origin || !file.startsWith(ui + path.sep) || !fs.existsSync(file)) {
      errors.push(url.origin + url.pathname);
      return route.abort();
    }
    return route.fulfill({ path: file, headers: { 'content-security-policy': csp } });
  });
  return ctx;
}

/* waitForFunction does not wait for an async condition: the promise itself counts as true. */
async function until(page, condition, arg) {
  for (const end = Date.now() + 15000; Date.now() < end; await page.waitForTimeout(20)) if (await page.evaluate(condition, arg)) return;
  throw new Error('Never true: ' + condition);
}

/* A reconnect that lasts until the test ends it. One with a length of its own can be over before a busy PC has looked. */
async function reconnecting(page) {
  await page.evaluate(() => TD.mock.simulateReconnect(null, { fail: true, ms: 1e9 }));
  await page.waitForFunction(() => TD.viewerState().reconnecting);
}
const reconnected = (page, reason) => page.evaluate(reason => TD.mock.simulateReconnect(null, { okAt: 1, reason }), reason);

/* What was changed is on the screen: laid out, painted, and its transitions are over. */
const drawn = page => page.evaluate(async () => {
  const frame = () => new Promise(resolve => requestAnimationFrame(resolve));
  await frame(); await frame();
  await Promise.all(document.getAnimations().filter(a => a.playState === 'running' && a.effect?.getComputedTiming().endTime !== Infinity).map(a => a.finished.catch(() => {})));
});

/* Moves the mouse and waits until the page has dealt with it, so that nothing of it arrives later. */
async function moveTo(page, x, y) {
  await page.evaluate(() => { window.movedThere = false; window.addEventListener('pointermove', () => { window.movedThere = true; }, { capture: true, once: true }); });
  await page.mouse.move(x, y);
  await page.waitForFunction(() => window.movedThere);
  await drawn(page);
}

/* Reads until it is what is wanted. For a state that is on its way, in place of a wait that a busy PC outlasts. */
async function becomes(read, want, label) {
  let seen = await read();
  for (const end = Date.now() + 10000; !isDeepStrictEqual(seen, want) && Date.now() < end; seen = await read()) await new Promise(resolve => setTimeout(resolve, 20));
  assert.deepEqual(seen, want, label);
}

module.exports = { origin, launch, context, until, chosen, reconnecting, reconnected, drawn, moveTo, becomes };

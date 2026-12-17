'use strict';

const fs = require('node:fs');
const path = require('node:path');

const { chromium } = require('playwright-core');

const origin = 'https://viewer.test';
const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve(__dirname, '../ui');

async function launch() {
  const roots = process.platform === 'win32' ? [process.env.ProgramFiles, process.env['ProgramFiles(x86)']].filter(Boolean) : [];
  const installed = ['Google/Chrome/Application/chrome.exe', 'Microsoft/Edge/Application/msedge.exe'];
  const executablePath = process.env.CHROME_PATH || installed.flatMap(file => roots.map(root => path.join(root, file))).find(file => fs.existsSync(file));
  return chromium.launch({
    ...(executablePath ? { executablePath } : { channel: 'chrome' }),
    headless: true, ignoreDefaultArgs: ['--hide-scrollbars'],
  });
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

module.exports = { origin, launch, context };

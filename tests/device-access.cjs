// Run with node tests/device-access.cjs. All requests are fulfilled locally.
// Only the launcher and synthetic peer data are involved. No native IPC or PIN store.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch } = require('./browser-support.cjs');

const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve('ui');
const origin = 'https://device-access.test';
const shots = process.env.TND_DEVICE_SHOTS;
const errors = [];
if (shots) fs.mkdirSync(shots, { recursive: true });

async function boot(page, query) {
  await page.goto(origin + '/?mock=1&qaconnect=30' + query);
  await page.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
  await page.evaluate(() => {
    if (TD.ipc.isTauri) throw Error('Mock only');
    // Observe the request to open a viewer without starting video or a new OS window.
    window.open = () => null;
    const invoke = TD.mock.invoke;
    TD.mock.opened = [];
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'open_viewer_window') {
        TD.mock.opened.push(args);
        return Promise.resolve(true);
      }
      return invoke(cmd, args);
    };
  });
}

async function open(browser, query = '', language = 'ko', theme = 'light', width = 960, height = 640) {
  const context = await browser.newContext({ viewport: { width, height }, reducedMotion: 'reduce', colorScheme: theme });
  context.setDefaultTimeout(15000);
  await context.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) { errors.push('Unexpected origin ' + url.origin); return route.abort(); }
    const file = path.resolve(ui, url.pathname === '/' ? 'index.html' : '.' + url.pathname);
    if (!file.startsWith(ui + path.sep) || !fs.existsSync(file)) {
      errors.push('Missing local asset ' + url.pathname);
      return route.abort();
    }
    const headers = url.pathname === '/' ? { 'content-security-policy': csp } : {};
    return route.fulfill({ path: file, headers });
  });
  await context.addInitScript(({ language, theme, origin }) => {
    if (location.origin === origin) localStorage.setItem('td.mock.prefs', JSON.stringify({ language, theme }));
  }, { language, theme, origin });
  const page = await context.newPage();
  page.on('pageerror', e => errors.push(e.stack || String(e)));
  page.on('console', e => { if (e.type() === 'error') errors.push(e.text()); });
  page.on('response', r => { if (r.status() >= 400) errors.push(r.url()); });
  await boot(page, query);
  return page;
}

async function audit(page, name) {
  await page.evaluate(() => document.fonts.ready);
  const issues = await page.evaluate(() => {
    const problems = [];
    if (document.documentElement.scrollWidth > innerWidth + 1) problems.push('horizontal overflow');
    for (const img of document.images) if (!img.complete || !img.naturalWidth) problems.push('broken image');
    const nodes = 'main,section,iframe,[role=tabpanel],.remember-box,.remember-check,.remember-policy,.remember-policy button,.dlg-f button';
    for (const el of document.querySelectorAll(nodes)) {
      if (el.hidden || !el.checkVisibility() || el.classList.contains('toasts')) continue;
      const r = el.getBoundingClientRect();
      if (!r.width || !r.height) problems.push('collapsed ' + el.className);
      if (el.scrollWidth > el.clientWidth + 2) problems.push('overflow ' + el.className);
    }
    for (const btn of document.querySelectorAll('.dlg-f button')) {
      if (!btn.checkVisibility()) continue;
      const r = btn.getBoundingClientRect();
      const front = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
      if (front?.closest('.toast')) problems.push('obscured button ' + btn.className);
    }
    return problems;
  });
  if (issues.length) errors.push([name, issues]);
  if (shots) await page.screenshot({ path: path.join(shots, name + '.png'), animations: 'disabled' });
}

const access = page => page.evaluate(async () => (await TD.ipc.getAppState()).deviceAccess);
const opened = (page, n = 1) => page.waitForFunction(count => TD.mock.opened.length === count, n);
const settings = async page => {
  await page.evaluate(() => TD.settings.open('host'));
  await page.locator('#settings-panel').waitFor();
};
async function disconnect(page) {
  await page.evaluate(async () => {
    const app = await TD.ipc.getAppState();
    for (const session of app.viewerSessions) await TD.ipc.disconnectSession(session.sessionId);
  });
}
async function connect(page, view = false, pin = false) {
  const peer = pin ? 'nT7kQ2CNTRL' : 'rP5m2DCNTRL';
  await page.locator('[data-fk="' + peer + ':' + (view ? 'eye' : 'connect') + '"]').click();
  if (pin) await page.locator('.connect input[type=password]').fill('839247');
  await page.locator('.connect .dlg-f .primary').click();
}
async function consent(page) {
  const check = page.locator('#remember-viewer');
  await check.waitFor();
  assert.equal(await check.isChecked(), false);
  await check.check();
  await page.locator('.remember-consent .primary').click();
}

async function hostPolicy(browser) {
  const page = await open(browser, '&rememberAccepted=1');
  try {
    await settings(page);
    assert.equal(await page.locator('.remember-policy [data-v=always]').getAttribute('aria-pressed'), 'true');
    await page.locator('.remember-policy [data-v=day]').click();
    await page.locator('.remember-policy [data-v=day][aria-pressed=true]').waitFor();
    await page.keyboard.press('Escape');
    for (const remember of [false, true]) {
      await page.evaluate(() => TD.mock.simulateApproval(true));
      const box = page.locator('#remember-host');
      await box.waitFor();
      assert.equal(await box.isChecked(), false);
      const expected = await page.evaluate(() => TD.deviceScope(true));
      assert.equal(await page.locator('.approval-scope').textContent(), expected);
      if (remember) await box.check();
      assert.equal(await page.locator('.approval-scope').textContent(), expected);
      await audit(page, remember ? 'after-host-consent' : 'after-once');
      await page.locator('.dlg-f .btn.primary').click();
      assert.equal((await access(page)).host.devices.length, Number(remember));
      assert.equal(await page.evaluate(() => TD.mock.lastApproval.remember), remember);
    }
    await settings(page);
    await page.locator('[data-row^=revoke-] button').click();
    await page.waitForFunction(async () => (await TD.ipc.getAppState()).deviceAccess.host.devices.length === 0);
    await page.keyboard.press('Escape');
  } finally { await page.context().close(); }
}

async function cannotElevate(page) {
  const blocked = await page.evaluate(async () => {
    const sessionId = (await TD.ipc.getAppState()).viewerSessions[0].sessionId;
    try {
      await TD.mock.invoke('send_session_control', { sessionId, command: { kind: 'setViewOnly', viewOnly: false } });
      return false;
    } catch (e) { return String(e).includes('rememberViewOnly'); }
  });
  assert(blocked);
}

async function viewerConsent(browser) {
  const page = await open(browser, '&remember=1');
  try {
    await connect(page, true);
    const check = page.locator('#remember-viewer');
    await check.waitFor();
    assert.equal(await check.isChecked(), false);
    await audit(page, 'after-consent');
    await check.check();
    await page.keyboard.press('Escape');
    await opened(page);
    assert.equal((await access(page)).remembered.length, 0);
    await cannotElevate(page);
    await disconnect(page);
    await connect(page, false, true);
    await consent(page);
    await opened(page, 2);
    const initial = (await access(page)).remembered[0];
    assert(initial.expiresAtUnix);
    assert.equal(initial.viewOnly, false);
    assert.equal(await page.evaluate(() => TD.mock.lastRequest.pin), '***');
    await disconnect(page);
    // Tailnet discovery may not know this service host is locked yet. A
    // PIN-only challenge must leave a usable grant for the unlocked desktop.
    await boot(page, '&remember=1&pinRequired=1');
    await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
    await page.locator('.connect .primary').click();
    await page.locator('.connect input[type=password]').waitFor();
    assert.equal(await page.evaluate(() => TD.mock.lastRequest.mode), 'rememberedDevice');
    assert.equal(await page.locator('.connect .lede').innerText(), await page.evaluate(() => TD.t(TD.i18n.CODES['auth.pinRequired'])));
    assert.equal(await page.locator('.connect input[type=password]').inputValue(), '');
    await page.locator('.connect .dlg-f .ghost').click();
    await page.locator('.connect').waitFor({ state: 'detached' });
    await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
    await page.locator('.connect .remember-box').waitFor();
    assert.equal(await page.locator('.connect input[type=password]').isVisible(), false);
    assert.equal((await access(page)).remembered[0].expiresAtUnix, initial.expiresAtUnix);
    assert.equal(await page.evaluate(() => TD.mock.opened.length), 0);
    await boot(page, '&remember=1');
    await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
    await page.locator('.connect .remember-box').waitFor();
    await audit(page, 'after-reconnect');
    assert.equal(await page.locator('.connect input[type=password]').isVisible(), false);
    await page.locator('.connect .primary').click();
    await opened(page);
    assert.equal(await page.evaluate(() => TD.mock.lastRequest.mode), 'rememberedDevice');
    assert.equal(await page.evaluate(() => TD.mock.lastRequest.pin), null);
    assert.equal((await access(page)).remembered[0].expiresAtUnix, initial.expiresAtUnix);
    // A full-control session may enter view-only voluntarily and return to control.
    await page.evaluate(async () => {
      const sessionId = (await TD.ipc.getAppState()).viewerSessions[0].sessionId;
      for (const viewOnly of [true, false]) {
        await TD.mock.invoke('send_session_control', { sessionId, command: { kind: 'setViewOnly', viewOnly } });
      }
    });
    await disconnect(page);
    await boot(page, '&remember=1&rememberRevoked=1');
    await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
    await page.locator('.connect .primary').click();
    await page.locator('.connect input[type=password]').waitFor();
    assert.equal(await page.evaluate(() => TD.mock.opened.length), 0);
    assert.equal(await page.locator('.connect input[type=password]').inputValue(), '');
    await audit(page, 'after-reauthenticate');
    await page.locator('.connect .dlg-f .ghost').click();
    await page.locator('.connect').waitFor({ state: 'detached' });
    assert.equal(await page.locator('[data-peer="nT7kQ2CNTRL"] .st-t').first().innerText(), await page.evaluate(() => TD.t('다시 인증')));
    await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
    await page.locator('.connect input[type=password]').waitFor();
    assert.equal(await page.locator('.connect input[type=password]').inputValue(), '');
    assert.equal(await page.evaluate(() => TD.mock.opened.length), 0);
    await boot(page, '&remember=1&tofu=1');
    await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
    await page.locator('.connect .primary').click();
    await page.locator('.dlg.tofu').waitFor();
    assert.equal(await page.locator('.connect').count(), 0);
    assert.equal(await page.evaluate(() => TD.mock.opened.length), 0);
    await boot(page, '&remember=1');
    await settings(page);
    await page.locator('[data-row^=forget-] button').click();
    await page.waitForFunction(async () => (await TD.ipc.getAppState()).deviceAccess.remembered.length === 0);
    await page.keyboard.press('Escape');
    await connect(page, true);
    await consent(page);
    await opened(page);
    await cannotElevate(page);
    await disconnect(page);
    await page.locator('[data-fk="rP5m2DCNTRL:connect"]').click();
    await page.locator('.connect .remember-box').waitFor();
    await audit(page, 'after-need-control');
    assert.equal(await page.locator('.connect .conn-mode').isVisible(), true);
    await page.keyboard.press('Escape');
    await page.evaluate(() => {
      const data = JSON.parse(localStorage.getItem('td.mock.devices'));
      data.remembered[0].expiresAtUnix = Math.floor(Date.now() / 1000) + 60;
      localStorage.setItem('td.mock.devices', JSON.stringify(data));
    });
    await page.clock.install();
    await boot(page, '&remember=1');
    await page.locator('[data-fk="rP5m2DCNTRL:eye"]').click();
    await page.locator('.connect .remember-box').waitFor();
    await page.clock.fastForward(61000);
    await page.locator('.connect .conn-mode').waitFor();
    assert.equal((await access(page)).remembered.length, 0);
    await page.locator('.connect .primary').click();
    await check.check();
    await page.clock.fastForward(31000);
    await opened(page);
    assert.equal((await access(page)).remembered.length, 0);
  } finally { await page.context().close(); }
}

async function edgeCases(browser) {
  const page = await open(browser, '&scenario=empty&qabusy=500');
  try {
    await settings(page);
    await page.locator('.remember-policy [data-v=day]').click();
    await page.locator('.remember-policy[aria-busy=true]').waitFor();
    await audit(page, 'after-empty-busy');
    await page.locator('.remember-policy [data-v=day][aria-pressed=true]').waitFor();
    assert.equal(await page.evaluate(async () => (await TD.ipc.getAppState()).host.enabled), false);
    await boot(page, '&rememberError=1&remember=1');
    await settings(page);
    await page.locator('.remember-policy [data-v=always]').click();
    await page.locator('.kv-err').waitFor();
    await audit(page, 'after-policy-error');
    await page.keyboard.press('Escape');
    await connect(page);
    await consent(page);
    await opened(page);
    assert.equal((await access(page)).remembered.length, 0);
    await disconnect(page);
    await boot(page, '&rememberLegacy=1');
    await settings(page);
    assert.equal(await page.locator('.remember-policy').count(), 0);
    await page.keyboard.press('Escape');
    await connect(page);
    await opened(page);
    assert.equal(await page.locator('#remember-viewer').count(), 0);
  } finally { await page.context().close(); }
}

async function layout(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const theme of ['light', 'dark']) {
    const page = await open(browser, '&remember=1&rememberPolicy=1', lang, theme);
    try {
      assert.equal(await page.evaluate(() => TD.i18n.lang), lang);
      assert.equal(await page.evaluate(() => document.documentElement.dataset.theme), theme);
      await settings(page);
      for (const [width, height] of [[720, 440], [840, 540], [960, 640], [1280, 800], [1600, 920]]) {
        await page.setViewportSize({ width, height });
        await audit(page, ['after-policy', lang, theme, width].join('-'));
      }
      await page.setViewportSize({ width: 720, height: 440 });
      await page.keyboard.press('Escape');
      await page.evaluate(() => TD.mock.simulateApproval(true));
      await page.locator('#remember-host').waitFor();
      assert(await page.locator('#remember-host').evaluate(input => {
        const box = input.getBoundingClientRect(), body = input.closest('.dlg-b').getBoundingClientRect();
        return box.y >= body.y && box.bottom <= body.bottom;
      }));
      await page.locator('#remember-host').check();
      await audit(page, ['after-minimum-approval', lang, theme].join('-'));
      await page.setViewportSize({ width: 960, height: 640 });
      await audit(page, ['after-approval', lang, theme].join('-'));
      await page.keyboard.press('Escape');
      await connect(page);
      await page.locator('#remember-viewer').waitFor();
      await audit(page, ['after-offer', lang, theme].join('-'));
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), []);
    } finally { await page.context().close(); }
  }
}

(async () => {
  const browser = await launch();
  try {
    await hostPolicy(browser);
    await viewerConsent(browser);
    await edgeCases(browser);
    await layout(browser);
    assert.deepEqual(errors, []);
    console.log('Device access passed: consent, expiry, revocation, reauthentication, fingerprint, permissions and 40 locale/theme/viewport combinations.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

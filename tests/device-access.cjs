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
    TD.mock.accessEvents = [];
    TD.mock.noticeKeys = [];
    const notify = TD.toast;
    TD.toast = (message, tone, options) => {
      if (options?.key) TD.mock.noticeKeys.push(options.key);
      return notify(message, tone, options);
    };
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'get_device_access') TD.mock.accessEvents.push('offer');
      if (cmd === 'remember_device') TD.mock.accessEvents.push(args.remember ? 'save' : 'skip');
      if (cmd === 'open_viewer_window') {
        TD.mock.accessEvents.push('open');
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
    const panel = document.querySelector('#settings-panel');
    if (panel) {
      if (panel.querySelector('.set-title')) problems.push('duplicate settings tab title');
      const heading = document.querySelector('.settings .dlg-h').getBoundingClientRect();
      if (heading.height > document.querySelector('.td-title').getBoundingClientRect().height) problems.push('oversized settings header');
      if (panel.getAttribute('aria-labelledby') !== document.querySelector('.set-nav [aria-selected=true]')?.id)
        problems.push('incorrect settings tab label');
    }
    for (const img of document.images) if (!img.complete || !img.naturalWidth) problems.push('broken image');
    const nodes = 'main,section,iframe,[role=tabpanel],.remember-box,.remember-check,.remember-policy,.remember-policy button,.dlg-f button';
    for (const el of document.querySelectorAll(nodes)) {
      if (el.hidden || !el.checkVisibility() || el.classList.contains('toasts')) continue;
      const r = el.getBoundingClientRect();
      if (!r.width || !r.height) problems.push('collapsed ' + el.className);
      if (el.scrollWidth > el.clientWidth + 2) problems.push('overflow ' + el.className);
    }
    // The initial choice and host policy must be visible without scrolling.
    for (const el of document.querySelectorAll('.remember-check, .remember-policy')) {
      if (!el.checkVisibility()) continue;
      const r = el.getBoundingClientRect(), panel = el.closest('.dlg-b, .dlg-f, .set-pane').getBoundingClientRect();
      if (el.classList.contains('remember-check') && r.height > 30) problems.push('oversize remember checkbox ' + r.height);
      if (r.top < panel.top - 1 || r.bottom > panel.bottom + 1) problems.push('choice offscreen ' + el.className);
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
  await page.locator('#settings-btn').click();
  await page.locator('#settings-panel').waitFor();
};
async function disconnect(page) {
  await page.evaluate(async () => {
    const app = await TD.ipc.getAppState();
    for (const session of app.viewerSessions) await TD.ipc.disconnectSession(session.sessionId);
  });
}
async function showConnect(page, view = false, pin = false) {
  const peer = pin ? 'nT7kQ2CNTRL' : 'rP5m2DCNTRL';
  await page.locator('[data-fk="' + peer + ':' + (view ? 'eye' : 'connect') + '"]').click();
  const check = page.locator('.connect #remember-viewer');
  await check.waitFor();
  assert.equal(await check.isChecked(), false);
  assert.equal(await check.isEnabled(), true);
  assert.equal(await check.evaluate(input => !!input.closest('.dlg-f')), true);
  assert.equal(await page.locator('#remember-viewer-title').innerText(), await page.evaluate(() => TD.t('24시간 인증 유지')));
  const hostSettings = await page.evaluate(() => TD.t('호스트 보안'));
  assert((await page.locator('#remember-viewer-hint').innerText()).includes(hostSettings));
  assert((await page.locator('.connect .remember-check').getAttribute('data-tip')).includes(hostSettings));
  return check;
}
async function connect(page, view = false, pin = false, remember = false) {
  const check = await showConnect(page, view, pin);
  if (remember) await check.check();
  if (pin) await page.locator('.connect input[type=password]').fill('839247');
  await page.locator('.connect .dlg-f .primary').click();
}
const events = page => page.evaluate(() => TD.mock.accessEvents);
const notices = page => page.evaluate(() => TD.mock.noticeKeys);

async function upgradeRecovery(browser) {
  const page = await open(browser, '&scenario=empty&rememberPolicy=1', 'ko', 'dark');
  try {
    await page.evaluate(() => {
      const recovery = { enableHost: true, resetPin: true, reauthorizeDevices: true };
      TD.mock.simulateHostStop(recovery);
      TD.mock.simulateHostStop(recovery);
    });
    await page.locator('.toast.info .btn').click();
    assert.deepEqual((await notices(page)).filter(key => key === 'host-recovery'), ['host-recovery']);
    const panel = page.locator('#settings-panel');
    await panel.waitFor();
    const text = await panel.innerText();
    assert.match(text, /이전 설정의 계정/);
    assert.match(text, /이전 PIN/);
    assert.match(text, /다시 인증해야/);
    assert.equal(await page.locator('#sw-host').getAttribute('aria-checked'), 'false');
    await audit(page, 'after-host-recovery');
    await page.evaluate(() => {
      const original = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => cmd === 'set_host_enabled'
        ? Promise.reject('[td:host.adminRequired] private service detail') : original(cmd, args);
    });
    await page.locator('#sw-host').click();
    const error = page.locator('[data-row=host] + .kv-err');
    await error.waitFor();
    assert.match(await error.innerText(), /관리자 권한/);
    assert.doesNotMatch(await error.innerText(), /private/);
    assert.equal(await page.locator('#sw-host').getAttribute('aria-checked'), 'false');
    await audit(page, 'after-host-admin');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => cmd === 'set_host_enabled'
        ? { ...(await TD.ipc.getAppState()).host, enabled: true, bindIp: null } : invoke(cmd, args);
    });
    await error.locator('button').click();
    await page.locator('#sw-host[aria-checked=true]:not([aria-busy])').waitFor();
    assert.match(await panel.innerText(), /수신 주소 확인 중/);
    assert.match(await page.locator('#self').getAttribute('data-tip'), /수신 주소 확인 중/);
    assert.equal(await page.locator('#self-dot.ok').count(), 0);
  } finally { await page.context().close(); }
}

async function hostPolicy(browser) {
  const page = await open(browser, '&rememberAccepted=1');
  try {
    await settings(page);
    assert.equal(await page.locator('[data-row=remember-policy] .lbl-t').innerText(), '24시간 인증 유지');
    assert.equal(await page.locator('.remember-policy [data-v=always]').getAttribute('aria-pressed'), 'true');
    await audit(page, 'host-settings-default');
    await page.keyboard.press('Escape');
    await page.evaluate(() => TD.mock.simulateApproval(true));
    await page.locator('.approval .remember-hint').waitFor();
    assert.equal(await page.locator('#remember-host').count(), 0);
    assert((await page.locator('.remember-hint').innerText()).includes('호스트 보안'));
    await audit(page, 'host-policy-off');
    await page.keyboard.press('Escape');
    await page.keyboard.press('Control+k');
    await page.locator('input[role=combobox]').fill('24시간');
    await page.keyboard.press('Enter');
    await page.locator('.remember-policy [data-v=day]').click();
    await page.locator('.remember-policy [data-v=day][aria-pressed=true]').waitFor();
    await page.keyboard.press('Escape');
    // Rejecting an approval must ignore even an explicitly selected checkbox.
    await page.evaluate(() => TD.mock.simulateApproval(false));
    await page.locator('#remember-host').check();
    await page.locator('.approval .dlg-f .ghost').click();
    assert.equal(await page.evaluate(() => TD.mock.lastApproval.allow), false);
    assert.equal(await page.evaluate(() => TD.mock.lastApproval.remember), false);
    assert.equal((await access(page)).host.devices.length, 0);
    for (const remember of [false, true]) {
      await page.evaluate(() => TD.mock.simulateApproval(true));
      const box = page.locator('#remember-host');
      await box.waitFor();
      assert.equal(await box.isChecked(), false);
      const expected = await page.evaluate(() => TD.deviceScope(true));
      assert.equal(await page.locator('.approval-scope').textContent(), expected);
      if (remember) await box.check();
      assert.equal(await page.locator('.approval .primary').innerText(), remember ? '24시간 허용' : '이번 한 번만 허용');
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
    const check = await showConnect(page, true);
    await audit(page, 'viewer-before-approval');
    await check.check();
    await page.keyboard.press('Escape');
    assert.deepEqual(await events(page), []);
    assert.equal((await access(page)).remembered.length, 0);
    // Every attempt starts unchecked. Declining must not block the viewer.
    await connect(page, true);
    await opened(page);
    assert.deepEqual(await events(page), ['skip', 'open']);
    assert.equal((await access(page)).remembered.length, 0);
    await cannotElevate(page);
    await disconnect(page);
    await connect(page, false, true, true);
    await opened(page, 2);
    assert.deepEqual(await events(page), ['skip', 'open', 'offer', 'save', 'open']);
    assert((await notices(page)).includes('remember-saved'));
    assert.equal(await page.locator('.remember-consent').count(), 0);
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
    assert.equal(await page.locator('#remember-viewer').isDisabled(), true);
    assert.equal(await page.locator('#remember-viewer').isChecked(), false);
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
    assert.equal(await page.locator('#remember-viewer').isVisible(), false);
    assert.equal(await page.locator('.connect input[type=password]').isVisible(), false);
    await page.locator('.connect .primary').click();
    await opened(page);
    assert.equal(await page.evaluate(() => TD.mock.lastRequest.mode), 'rememberedDevice');
    assert.equal(await page.evaluate(() => TD.mock.lastRequest.pin), null);
    assert.deepEqual(await events(page), ['open']);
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
    await page.setViewportSize({ width: 720, height: 440 });
    await audit(page, 'minimum-reauthenticate');
    await page.setViewportSize({ width: 960, height: 640 });
    assert.equal(await page.locator('#remember-viewer').isChecked(), false);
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
    await connect(page, true, false, true);
    await opened(page);
    assert.deepEqual(await events(page), ['offer', 'save', 'open']);
    assert.equal((await access(page)).remembered[0].viewOnly, true);
    await cannotElevate(page);
    await disconnect(page);
    await page.locator('[data-fk="rP5m2DCNTRL:connect"]').click();
    await page.locator('.connect .remember-box').waitFor();
    await audit(page, 'after-need-control');
    await page.setViewportSize({ width: 720, height: 440 });
    await page.locator('.conn-mode [role=switch]').click();
    await audit(page, 'minimum-need-control');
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
    assert.equal(await check.isChecked(), false);
    await page.locator('.connect .primary').click();
    await opened(page);
    assert.deepEqual(await events(page), ['skip', 'open']);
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
    await connect(page, false, false, true);
    await opened(page);
    assert.equal((await access(page)).remembered.length, 0);
    assert((await notices(page)).includes('remember-failed'));
    assert(!(await notices(page)).includes('remember-saved'));
    await disconnect(page);

    // A local host setting is not evidence that the remote PC has opted in.
    await boot(page, '&rememberPolicy=1');
    await connect(page, false, false, true);
    await opened(page);
    assert.deepEqual(await events(page), ['offer', 'skip', 'open']);
    assert((await notices(page)).includes('remember-unavailable'));
    assert(!(await notices(page)).includes('remember-saved'));
    assert.equal((await access(page)).remembered.length, 0);
    await disconnect(page);
    await boot(page, '&rememberLegacy=1');
    await settings(page);
    assert.equal(await page.locator('.remember-policy').count(), 0);
    assert((await page.locator('[data-row=remember-policy]').innerText()).includes('사용 불가'));
    await audit(page, 'host-unavailable');
    await page.keyboard.press('Escape');
    await connect(page, false, false, true);
    await opened(page);
    assert.deepEqual(await events(page), ['open']);
    assert((await notices(page)).includes('remember-unavailable'));
    assert(!(await notices(page)).includes('remember-saved'));
    assert.equal((await access(page)).remembered.length, 0);
    await disconnect(page);
    await boot(page, '&remember=1');
    await page.locator('[data-fk="pL3x9ACNTRL:connect"]').click();
    assert.equal(await page.locator('#remember-viewer').isDisabled(), true);
    assert.equal(await page.locator('#remember-viewer').isChecked(), false);
    await audit(page, 'viewer-locked');
    await page.keyboard.press('Escape');
    const check = await showConnect(page, false, true);
    await check.check();
    await page.locator('.connect input[type=password]').fill('000000');
    await page.locator('.connect .primary').click();
    await page.waitForFunction(() => TD.mock.lastRequest && !document.querySelector('.state.busy'));
    assert.deepEqual(await events(page), []);
    assert.equal((await access(page)).remembered.length, 0);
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
      await page.setViewportSize({ width: 960, height: 640 });
      await page.keyboard.press('Escape');
      await showConnect(page);
      await audit(page, ['connect-approval', lang, theme].join('-'));
      await page.setViewportSize({ width: 720, height: 440 });
      await audit(page, ['minimum-approval-request', lang, theme].join('-'));
      await page.locator('#remember-viewer').check();
      await page.locator('.conn-mode [role=switch]').click();
      assert.equal(await page.locator('#remember-viewer').isChecked(), true);
      await audit(page, ['minimum-pin', lang, theme].join('-'));
      await page.setViewportSize({ width: 960, height: 640 });
      await audit(page, ['connect-pin', lang, theme].join('-'));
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
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), []);
    } finally { await page.context().close(); }
  }
}

(async () => {
  const browser = await launch();
  try {
    await hostPolicy(browser);
    await upgradeRecovery(browser);
    await viewerConsent(browser);
    await edgeCases(browser);
    await layout(browser);
    assert.deepEqual(errors, []);
    console.log('Device access passed: initial choice, PIN, approvals, session-only fallback, expiry, revocation, reauthentication, fingerprint, permissions and 40 locale/theme/viewport combinations.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

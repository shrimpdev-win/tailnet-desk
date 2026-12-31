// Run with node tests/device-access.cjs. All requests are fulfilled locally.
// Only the launcher and synthetic peer data are involved. No native IPC or PIN store.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch, until, chosen } = require('./browser-support.cjs');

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
    TD.mock.rememberResults = [];
    TD.ipc.listen(TD.ipc.EVENTS.deviceRemembered, result => TD.mock.rememberResults.push(result));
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
  await page.locator('#tab-host').click();
  await page.locator('#tab-host[aria-selected="true"]').waitFor();
};
const devicesTab = async page => {
  await page.locator('#tab-devices').click();
  await page.locator('#remembered-devices').waitFor();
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
  const hostSettings = await page.evaluate(() => TD.t('원격 수신 보안'));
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
async function lockedChoice(page) {
  const check = page.locator('.connect #remember-viewer');
  await check.waitFor();
  assert.equal(await check.isEnabled(), true);
  assert.equal(await check.isChecked(), false);
  assert.equal(await page.locator('.connect .remember-box').count(), 0);
  assert.equal(await page.locator('.connect .conn-mode [role=switch]').isDisabled(), true);
  assert.equal(await page.locator('.connect input[type=password]').isVisible(), true);
  const hint = await page.locator('#remember-viewer-hint').innerText();
  assert.match(hint, /Windows/);
  assert.match(hint, /24/);
  assert(hint.includes(await page.evaluate(() => TD.t('원격 수신 보안'))));
  assert.equal(await page.locator('.connect .remember-check').getAttribute('data-tip'), hint);
  return check;
}
const events = page => page.evaluate(() => TD.mock.accessEvents);
const notices = page => page.evaluate(() => TD.mock.noticeKeys);
const results = page => page.evaluate(() => TD.mock.rememberResults);
const signIn = (page, id) => page.evaluate(sid => {
  const now = Math.floor(Date.now() / 1000);
  TD.mock.simulateDesktop(sid, 'ready', { desktop: 'default' });
  return now;
}, id);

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
    const reason = await error.innerText();
    assert.match(reason, /Windows 관리자 확인\(UAC\)/);
    assert.match(reason, /다시 시도/);
    assert.doesNotMatch(reason, /private|다시 실행|재실행/);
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
    assert((await page.locator('.remember-hint').innerText()).includes('원격 수신 보안'));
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
    // Remembering needs unlocked settings. A refusal keeps the request open, so it can still be allowed once.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => {
        if (cmd !== 'respond_approval' || !args.remember) return invoke(cmd, args);
        TD.mock.invoke = invoke;
        return Promise.reject('[td:settings.authRequired] Authenticate to access settings');
      };
      TD.mock.simulateApproval(false);
    });
    await page.locator('#remember-host').check();
    await page.locator('.approval .primary').click();
    await page.waitForFunction(() => document.querySelector('.approval .err-msg')?.textContent.includes('등록해 둔 PIN이나 OTP'));
    assert.match(await page.locator('.approval .err-msg').textContent(), /이번 한 번만 허용/);
    assert.equal(await page.locator('#remember-host').isChecked(), false);
    assert.equal(await page.locator('.approval .primary').innerText(), '이번 한 번만 허용');
    await page.locator('.approval .primary').click();
    await page.locator('.approval').waitFor({ state: 'detached' });
    assert.deepEqual(await page.evaluate(() => [TD.mock.lastApproval.allow, TD.mock.lastApproval.remember]), [true, false]);
    await settings(page);
    assert.equal(await page.locator('#settings-panel :is([data-row^=revoke-], [data-row^=remembered-devices], #btn-remembered-list)').count(), 0, 'the host tab lists no devices');
    await devicesTab(page);
    assert.equal(await page.locator('#remembered-list [data-row^=revoke-]').count(), 1);
    await audit(page, 'devices-remembered');
    await page.locator('#remembered-list [data-row^=revoke-] button').click();
    await until(page, async () => (await TD.ipc.getAppState()).deviceAccess.host.devices.length === 0);
    await page.locator('#remembered-list').waitFor({ state: 'detached' });
    await page.keyboard.press('Escape');
  } finally { await page.context().close(); }
}

// A request that cannot be remembered still says what is being allowed.
async function approvalScope(browser) {
  const page = await open(browser, '&rules=pL3x9ACNTRL:alwaysApprove');
  try {
    for (const viewOnly of [false, true]) {
      await page.evaluate(viewOnly => TD.mock.simulateApproval(viewOnly), viewOnly);
      await page.locator('.approval').waitFor();
      assert.equal(await page.locator('#remember-host').count(), 0);
      assert.equal(await page.locator('.approval-scope').textContent(), await page.evaluate(viewOnly => TD.deviceScope(viewOnly), viewOnly));
      assert.equal(await page.locator('.approval .primary').innerText(), viewOnly ? '이번 한 번만 허용' : '원격 제어 허용');
      assert.equal(await page.locator('.approval .scope-note').count(), viewOnly ? 0 : 1);
      if (!viewOnly) assert.match(await page.locator('.approval .scope-note').innerText(), /키보드·마우스.*클립보드와 파일/);
      await audit(page, viewOnly ? 'approval-view' : 'approval-control');
      await page.locator('.approval .dlg-f .ghost').click();
      await page.locator('.approval').waitFor({ state: 'detached' });
    }
    // The whole fingerprint, in the groups that the connecting PC shows.
    await settings(page);
    const shown = await page.locator('[data-row=fingerprint] .fp-hex span').allInnerTexts();
    const full = await page.evaluate(async () => (await TD.ipc.getAppState()).host.hostFingerprintSha256);
    assert.equal(shown.join(''), full.replace(/:/g, '').toUpperCase());
    assert.ok(shown.length === 16 && shown.every(group => /^[0-9A-F]{4}$/.test(group)), shown.join(' '));
    await audit(page, 'settings-fingerprint');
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
    await lockedChoice(page);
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
    assert.equal(await page.locator('#settings-panel [data-row^=forget-]').count(), 0);
    await devicesTab(page);
    await page.locator('#local-remembered-list [data-row^=forget-] button').click();
    await until(page, async () => (await TD.ipc.getAppState()).deviceAccess.remembered.length === 0);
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

async function winlogonConsent(browser) {
  const page = await open(browser, '&remember=1');
  const locked = async remember => {
    await page.locator('[data-fk="pL3x9ACNTRL:connect"]').click();
    const check = await lockedChoice(page);
    if (remember) await check.check();
    await page.locator('.connect input[type=password]').fill('839247');
    await page.locator('.connect .primary').click();
    await opened(page);
    assert.equal(await page.evaluate(() => TD.mock.lastRequest.mode), 'unattendedPin');
    assert.deepEqual(await events(page), remember ? ['offer', 'save', 'open'] : ['skip', 'open']);
    assert.deepEqual(await results(page), []);
    assert(!(await notices(page)).some(key => key.startsWith('remember-')));
    const [session] = await page.evaluate(async () => (await TD.ipc.getAppState()).viewerSessions);
    assert.equal(session.activeDesktop, 'winlogon');
    return session.sessionId;
  };
  try {
    // A fresh PIN session opens the viewer before login. Only an eligible
    // Default desktop may complete consent, even if several states arrive.
    await page.clock.install();
    const sid = await locked(true);
    await page.clock.fastForward(120000);
    await page.evaluate(id => {
      TD.mock.simulateDesktop(id, 'desktopHeld', { desktop: 'default' });
      TD.mock.simulateDesktop(id, 'ready', { desktop: 'default', uipiBlocked: true });
    }, sid);
    assert.deepEqual(await results(page), []);
    assert.deepEqual((await access(page)).remembered, []);
    await settings(page);
    await devicesTab(page);
    assert.equal(await page.locator('#local-remembered-list').count(), 0);
    await page.evaluate(id => TD.mock.simulateHostPrivacy(id, true), sid);
    await signIn(page, sid);
    assert.deepEqual(await results(page), []);
    assert.deepEqual((await access(page)).remembered, []);
    // Privacy can resume without another desktop change.
    const now = await page.evaluate(id => {
      TD.mock.simulateHostPrivacy(id, false);
      return Math.floor(Date.now() / 1000);
    }, sid);
    await page.locator('#local-remembered-list [data-row^=forget-]').waitFor();
    assert((await page.locator('#local-remembered-list').innerText()).includes('STUDY-LAPTOP'));
    const [grant] = (await access(page)).remembered;
    assert.equal(grant.viewOnly, false);
    assert(Math.abs(grant.expiresAtUnix - now - 86400) <= 1);
    await signIn(page, sid);
    assert.deepEqual(await results(page), [{ sessionId: sid, peerId: 'pL3x9ACNTRL', expiresAtUnix: grant.expiresAtUnix }]);
    assert.equal((await notices(page)).filter(key => key === 'remember-saved').length, 1);
    await disconnect(page);

    // Even with an existing grant, a locked PC still requires the PIN. Neither
    // declining nor losing this transport before login can extend that grant.
    for (const scenario of ['unchecked', 'disconnected', 'resumed', 'disallowed', 'scopeChanged', 'expired', 'saved']) {
      await boot(page, scenario === 'disallowed' ? '' : '&remember=1');
      const id = await locked(scenario !== 'unchecked');
      assert.deepEqual((await access(page)).remembered, [grant]);
      if (scenario === 'disconnected') await disconnect(page);
      if (scenario === 'scopeChanged') {
        await page.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: true }), id);
      }
      if (scenario === 'expired') await page.clock.fastForward(16 * 60000);
      if (scenario === 'resumed') {
        // Reconnecting sessions are absent from getAppState(). Wait for this
        // transport's actual recovery before simulating login and disconnect.
        await page.evaluate(async sid => {
          TD.mock.recoveryStates = [];
          await TD.ipc.listen(TD.ipc.EVENTS.sessionState, info => {
            if (info.sessionId === sid) TD.mock.recoveryStates.push(info.state);
          });
          TD.mock.simulateReconnect(sid, { okAt: 2, ms: 10 });
        }, id);
        await page.waitForFunction(() => TD.mock.recoveryStates.includes('connected'));
        assert.deepEqual(await page.evaluate(() => TD.mock.recoveryStates), ['reconnecting', 'connected']);
      }
      await signIn(page, id);
      if (scenario === 'saved') {
        const [updated] = (await access(page)).remembered;
        assert.equal(updated.viewOnly, false);
        assert.equal((await access(page)).remembered.length, 1);
        assert((await notices(page)).includes('remember-saved'));
      } else {
        assert.deepEqual((await access(page)).remembered, [grant]);
        assert(!(await notices(page)).includes('remember-saved'));
        if (['disallowed', 'scopeChanged', 'expired'].includes(scenario)) {
          assert.deepEqual(await results(page), [{ sessionId: id, peerId: 'pL3x9ACNTRL', expiresAtUnix: null }]);
          assert((await notices(page)).includes('remember-unavailable'));
        } else assert.deepEqual(await results(page), []);
      }
      await disconnect(page);
    }
    // Forgetting the old grant during Winlogon also cancels the new consent.
    await boot(page, '&remember=1');
    const forgotten = await locked(true);
    await settings(page);
    await devicesTab(page);
    await page.locator('#local-remembered-list [data-row^=forget-] button').click();
    await page.locator('#local-remembered-list').waitFor({ state: 'detached' });
    await signIn(page, forgotten);
    assert.deepEqual((await access(page)).remembered, []);
    assert.deepEqual(await results(page), []);
    await disconnect(page);
  } finally { await page.context().close(); }
}

async function pinRefresh(browser) {
  const page = await open(browser, '&remember=1');
  try {
    await connect(page, false, true, true);
    await opened(page);
    await disconnect(page);
    for (const challenge of [true, false]) {
      const previous = await page.evaluate(() => {
        const data = JSON.parse(localStorage.getItem('td.mock.devices'));
        data.remembered[0].expiresAtUnix = Math.floor(Date.now() / 1000) + 10 * 3600;
        localStorage.setItem('td.mock.devices', JSON.stringify(data));
        return data.remembered[0];
      });
      await boot(page, challenge ? '&remember=1&pinRequired=1' : '&remember=1');
      if (challenge) {
        // The initial IPC response may still show the legacy HelloAck desktop.
        await page.evaluate(() => {
          const invoke = TD.mock.invoke;
          TD.mock.invoke = async (cmd, args) => {
            const value = await invoke(cmd, args);
            return cmd === 'connect_peer' ? { ...value, activeDesktop: 'default' } : value;
          };
        });
      }
      await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
      if (challenge) {
        await page.locator('.connect .primary').click();
        await lockedChoice(page);
      } else {
        await page.locator('.connect .remember-box button').filter({ hasText: '다시 인증' }).click();
      }
      await page.locator('#remember-viewer').check();
      await page.locator('.connect input[type=password]').fill('839247');
      const before = await page.evaluate(() => Math.floor(Date.now() / 1000));
      await page.locator('.connect .primary').click();
      await opened(page);
      assert.equal(await page.evaluate(() => TD.mock.lastRequest.mode), 'unattendedPin');
      if (challenge) {
        assert.deepEqual((await access(page)).remembered, [previous]);
        assert.deepEqual(await results(page), []);
        const sid = await page.evaluate(() => TD.mock.opened[0].sessionId);
        await signIn(page, sid);
      }
      const current = (await access(page)).remembered;
      assert.equal(current.length, 1);
      assert.equal(current[0].peerId, previous.peerId);
      assert(current[0].expiresAtUnix >= before + 86400);
      assert(current[0].expiresAtUnix <= await page.evaluate(() => Math.floor(Date.now() / 1000) + 86400));
      assert((await notices(page)).includes('remember-saved'));
      await disconnect(page);
    }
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
    await boot(page, '');
    await connect(page, false, true, true);
    await opened(page);
    assert((await notices(page)).includes('remember-unavailable'), 'an unlocked host with policy off does not wait for a lock cycle');
    assert.deepEqual(await results(page), []);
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
    await lockedChoice(page);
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

// The session can end while its viewer window is still opening. The row must not stay "connected".
// List 11-73: the app answers with a time, with nothing or with a word. The page never takes the word for a time.
async function rememberAnswers(browser) {
  const page = await open(browser, '&remember=1');
  // offered: the other PC named the end before it was asked. Without that it is still locked, and the end comes later.
  const ask = async (offered, answer) => {
    await boot(page, '&remember=1');
    const until = await page.evaluate(([offered, answer]) => {
      const until = Math.floor(Date.now() / 1000) + 86400;
      const { invoke } = TD.mock, { rememberDevice } = TD.ipc, notify = TD.toast;
      TD.mock.texts = [];
      TD.toast = (message, tone, options) => {
        if (options?.key?.startsWith('remember-')) TD.mock.texts.push([options.key, message]);
        return notify(message, tone, options);
      };
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'get_device_access') return offered ? until : null;
        return cmd === 'remember_device' ? (answer === 'time' ? until : answer) : invoke(cmd, args);
      };
      TD.ipc.rememberDevice = async (...args) => TD.mock.answered = await rememberDevice(...args);
      return until;
    }, [offered, answer]);
    await connect(page, false, true, true);
    await opened(page);
    const seen = await page.evaluate((until) => ({ answered: TD.mock.answered, texts: TD.mock.texts, end: TD.deviceTime(until) }), until);
    const [session] = await page.evaluate(async () => (await TD.ipc.getAppState()).viewerSessions);
    return { ...seen, until, session };
  };
  const keys = seen => seen.texts.map(([key]) => key);
  try {
    let seen = await ask(true, 'time');
    assert.deepEqual(seen.answered, { state: 'saved', expiresAtUnix: seen.until });
    assert.deepEqual(keys(seen), ['remember-saved']);
    assert(seen.texts[0][1].includes(seen.end), 'the notice names the end');
    await disconnect(page);
    for (const offered of [true, false]) {
      seen = await ask(offered, null);
      assert.deepEqual(seen.answered, { state: 'none', expiresAtUnix: null });
      assert.deepEqual(keys(seen), ['remember-unavailable'], 'nothing was saved, and the user is told');
      await disconnect(page);
    }
    // An end was offered, so there is nothing to wait for: the word is no time and nothing counts as saved.
    seen = await ask(true, 'pendingUnlock');
    assert.deepEqual(seen.answered, { state: 'pendingUnlock', expiresAtUnix: null });
    assert.deepEqual(keys(seen), ['remember-unavailable']);
    await disconnect(page);
    // Still locked: no notice until the end arrives.
    seen = await ask(false, 'pendingUnlock');
    assert.deepEqual(seen.answered, { state: 'pendingUnlock', expiresAtUnix: null });
    assert.deepEqual(keys(seen), []);
    await page.evaluate(([sessionId, peerId, expiresAtUnix]) => TD.mock.emit('tailnet://device-remembered', { sessionId, peerId, expiresAtUnix }),
      [seen.session.sessionId, seen.session.peerId, seen.until]);
    await page.waitForFunction(() => TD.mock.texts.length);
    assert.deepEqual(await page.evaluate(() => TD.mock.texts.map(([key]) => key)), ['remember-saved']);
    assert((await page.evaluate(() => TD.mock.texts[0][1])).includes(seen.end));
    await disconnect(page);
  } finally { await page.context().close(); }
}

async function endedWhileOpening(browser) {
  const page = await open(browser, '&remember=1');
  try {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'open_viewer_window' && TD.mock.endOnOpen) await invoke('disconnect_session', { sessionId: args.sessionId });
        return invoke(cmd, args);
      };
      TD.mock.endOnOpen = true;
    });
    const state = () => page.evaluate(() => TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL'));
    await connect(page, false, false, false);
    await opened(page);
    await page.locator('.toasts .toast', { hasText: '연결 종료' }).waitFor();
    const row = await state();
    assert.deepEqual([row.phase, row.sessionId], ['idle', null]);
    await page.locator('[data-fk="rP5m2DCNTRL:connect"]').waitFor();
    // The next attempt is a new session and is not affected by the one that ended.
    await page.evaluate(() => { TD.mock.endOnOpen = false; });
    await connect(page, false, false, false);
    await opened(page, 2);
    await page.waitForFunction(() => TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL').phase === 'live');
    await disconnect(page);
  } finally { await page.context().close(); }
}

// The row stays connected when the session could not be ended. One that is already gone is simply over.
async function disconnectFails(browser) {
  for (const [language, error, gone] of [['ko', 'Background task stopped'], ['en', 'State unavailable'], ['ja', 'Unknown session', true]]) {
    const page = await open(browser, '&remember=1', language);
    try {
      await connect(page, false, false, false);
      await opened(page);
      const phase = () => page.evaluate(() => TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL').phase);
      const button = page.locator('[data-fk="rP5m2DCNTRL:disconnect"]');
      await button.waitFor();
      await page.evaluate(error => {
        const invoke = TD.mock.invoke;
        TD.mock.refuse = true;
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'disconnect_session' && TD.mock.refuse) throw error;
          return invoke(cmd, args);
        };
      }, error);
      await button.click();
      if (!gone) {
        await page.locator('.toast.err').waitFor();
        const [text, expected] = await page.evaluate(error => [document.querySelector('.toast.err .toast-message').textContent, TD.t('연결을 끊지 못했습니다') + ' · ' + TD.ipc.errText(error)], error);
        assert.equal(text, expected);
        assert.equal(await phase(), 'live', language);
        await page.evaluate(() => { TD.mock.refuse = false; });
        await button.click();
      }
      await page.locator('[data-fk="rP5m2DCNTRL:connect"]').waitFor();
      assert.equal(await phase(), 'idle');
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), []);
      await page.evaluate(() => { TD.mock.refuse = false; });
      await disconnect(page);
    } finally { await page.context().close(); }
  }
}

// The answer to an old disconnect can arrive after the same PC was connected again. The new connection is not touched.
async function lateDisconnectAnswer(browser) {
  for (const failure of [null, 'Unknown session', 'State unavailable']) {
    const page = await open(browser, '&remember=1');
    try {
      const state = () => page.evaluate(() => { const r = TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL'); return [r.phase, r.sessionId]; });
      const live = () => page.waitForFunction(() => TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL')?.phase === 'live');
      await connect(page, false, false, false);
      await opened(page);
      await live();
      const [, first] = await state();
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.ends = [];
        TD.mock.closed = [];
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'close_viewer_window') { TD.mock.closed.push(args.sessionId); return true; }
          if (cmd !== 'disconnect_session') return invoke(cmd, args);
          TD.mock.ends.push(args.sessionId);
          if (TD.mock.ends.length > 1) return invoke(cmd, args);
          // The first answer waits. Whether the session ends before it is decided by the test.
          const failure = await new Promise(resolve => { TD.mock.answer = resolve; });
          if (failure) throw failure;
          return true;
        };
        TD.mock.endNow = sessionId => invoke('disconnect_session', { sessionId });
      });
      const button = page.locator('[data-fk="rP5m2DCNTRL:disconnect"]');
      await button.click();
      await button.click();
      assert.deepEqual(await page.evaluate(() => TD.mock.ends), [first], 'a second press while the first is on its way asks nothing again');
      await page.evaluate(id => TD.mock.endNow(id), first);
      await page.locator('[data-fk="rP5m2DCNTRL:connect"]').waitFor();
      await connect(page, false, false, false);
      await opened(page, 2);
      await live();
      const [, second] = await state();
      assert.notEqual(second, first);
      await page.evaluate(failure => TD.mock.answer(failure), failure);
      await page.evaluate(() => new Promise(resolve => setTimeout(resolve, 100)));
      assert.deepEqual(await state(), ['live', second], String(failure));
      assert.deepEqual(await page.evaluate(() => TD.mock.closed.filter(Boolean)), failure === 'State unavailable' ? [] : [first], 'only the windows of the old session are closed');
      assert.equal(await page.locator('.toast.err').count(), 0, 'nothing failed for the connection that is shown');
      // The new connection can be ended as usual.
      await button.click();
      await page.locator('[data-fk="rP5m2DCNTRL:connect"]').waitFor();
      assert.deepEqual(await page.evaluate(() => TD.mock.ends), [first, second]);
    } finally { await page.context().close(); }
  }
}

/* A disconnect that is never answered does not block the button for good, and it touches no later connection. */
async function disconnectWithoutAnswer(browser) {
  for (const [lang, late] of [['ko', null], ['en', 'State unavailable'], ['zh', null], ['ja', 'State unavailable']]) {
    const page = await open(browser, '&remember=1', lang);
    try {
      const state = () => page.evaluate(() => { const r = TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL'); return [r.phase, r.sessionId]; });
      const live = () => page.waitForFunction(() => TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL')?.phase === 'live');
      await connect(page, false, false, false);
      await opened(page);
      await live();
      const [, first] = await state();
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.ends = [];
        TD.mock.answers = [];
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'close_viewer_window') return true;
          if (cmd !== 'disconnect_session') return invoke(cmd, args);
          TD.mock.ends.push(args.sessionId);
          if (TD.mock.ends.length > 2) return invoke(cmd, args);
          const failure = await new Promise(resolve => TD.mock.answers.push(resolve));
          if (failure) throw failure;
          return true;
        };
        TD.mock.endNow = sessionId => invoke('disconnect_session', { sessionId });
      });
      const button = page.locator('[data-fk="rP5m2DCNTRL:disconnect"]');
      const note = page.locator('.toast.warn', { hasText: await page.evaluate(() => TD.t('{name} 연결 끊기가 끝나지 않았습니다 · 다시 시도하세요').split('{name}').sort((a, b) => b.length - a.length)[0]) });
      await button.click();
      await note.waitFor({ timeout: 9000 });
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
      assert.deepEqual(await state(), ['live', first], 'nobody says that it has ended');
      // Trying again asks again. The late failure of the first attempt says nothing about the second.
      await button.click();
      assert.deepEqual(await page.evaluate(() => TD.mock.ends), [first, first]);
      if (late) {
        await page.evaluate(late => TD.mock.answers[0](late), late);
        await note.waitFor({ state: 'detached', timeout: 1500 }); // its own notice goes with it
        assert.equal(await page.locator('.toast.err').count(), 0);
      }
      // The session ends and a new one is made. The old answers and their time limit leave it alone.
      await page.evaluate(id => TD.mock.endNow(id), first);
      await page.locator('[data-fk="rP5m2DCNTRL:connect"]').waitFor();
      await connect(page, false, false, false);
      await opened(page, 2);
      await live();
      const [, second] = await state();
      await page.evaluate(() => document.querySelectorAll('.toast .ib').forEach(close => close.click()));
      await page.waitForTimeout(6200);
      assert.equal(await note.count(), 0, 'the limit of the old attempt says nothing about the new connection');
      await page.evaluate(() => TD.mock.answers.forEach(answer => answer(null)));
      await page.evaluate(() => new Promise(resolve => setTimeout(resolve, 60)));
      assert.deepEqual(await state(), ['live', second], lang);
      await button.click();
      await page.locator('[data-fk="rP5m2DCNTRL:connect"]').waitFor();
    } finally { await page.context().close(); }
  }
}

// A request that arrives while the pending list is being read is missing from that older list. It is not gone.
async function approvalDuringResync(browser) {
  const page = await open(browser);
  try {
    await page.waitForFunction(() => performance.now() > 450); // the launcher re-reads at most every 400 ms
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.reads = 0;
      TD.mock.invoke = async (cmd, args) => {
        const res = await invoke(cmd, args);
        if (cmd !== 'get_pending_approvals') return res;
        const stale = res.slice();
        if (TD.mock.holdRead) await new Promise(resolve => { TD.mock.releaseRead = resolve; });
        TD.mock.reads += 1;
        return stale;
      };
      TD.mock.holdRead = true;
      window.dispatchEvent(new Event('focus'));
    });
    await page.waitForFunction(() => TD.mock.releaseRead);
    const ids = await page.evaluate(() => [TD.mock.simulateApproval().requestId, TD.mock.simulateApproval().requestId]);
    await page.locator('.approval').waitFor();
    await page.evaluate(() => { TD.mock.holdRead = false; TD.mock.releaseRead(); });
    await page.waitForFunction(() => TD.mock.reads === 1);
    await page.waitForTimeout(300);
    const state = () => page.evaluate(() => { const s = TD.launcherState(); return [s.approvalOpen, ...s.approvals]; });
    assert.deepEqual(await state(), ids, 'both the open request and the waiting one survive');
    assert.equal(await page.locator('.approval').count(), 1);
    assert(!(await notices(page)).includes('approval-gone'));
    // The viewer cancels while the host leaves the window focused. Only the other request survives.
    await page.evaluate(id => {
      const invoke = TD.mock.invoke;
      TD.mock.answers = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'respond_approval') TD.mock.answers.push(args);
        const result = await invoke(cmd, args);
        return cmd === 'get_pending_approvals' ? result.filter(r => r.requestId === id) : result;
      };
    }, ids[1]);
    await page.waitForFunction(id => TD.launcherState().approvalOpen === id, ids[1], { timeout: 5000 });
    assert.deepEqual(await state(), [ids[1]]);
    assert.equal(await page.locator('.approval').count(), 1);
    assert((await notices(page)).includes('approval-gone'));
    // A focus refresh can still remove the last request. Neither dismissal sends a denial.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => (cmd === 'get_pending_approvals' ? [] : invoke(cmd, args));
    });
    await page.waitForTimeout(450);
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    await page.locator('.approval').waitFor({ state: 'detached' });
    assert.deepEqual(await state(), [null]);
    assert.deepEqual(await page.evaluate(() => TD.mock.answers), []);
    assert((await notices(page)).includes('approval-gone'));
  } finally { await page.context().close(); }
}

// Closing the request with Escape declines it. It may only be reported as declined once the answer was delivered.
async function declineByEscape(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const closeButton of [false, true]) {
    const page = await open(browser, '', lang);
    try {
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.answers = [];
        TD.mock.failAnswer = true;
        TD.mock.invoke = (cmd, args) => {
          if (cmd !== 'respond_approval') return invoke(cmd, args);
          TD.mock.answers.push(args.allow);
          if (TD.mock.gone) return Promise.resolve(false);
          return TD.mock.failAnswer ? Promise.reject('pipe closed') : invoke(cmd, args);
        };
        TD.mock.simulateApproval();
      });
      const close = async () => {
        await page.locator('.approval').waitFor();
        if (closeButton) await page.locator('.approval .dlg-x').click();
        else await page.keyboard.press('Escape');
      };
      await close();
      const failed = page.locator('.toasts .toast.err');
      await failed.waitFor();
      const declined = page.locator('.toasts .toast', { hasText: await page.evaluate(() => TD.t('{name} 연결 거부', { name: 'STUDY-LAPTOP' })) });
      assert.equal(await page.locator('.approval').count(), 0);
      assert.equal(await declined.count(), 0, 'an answer that was not delivered is not reported as declined');
      assert((await failed.innerText()).includes(await page.evaluate(() => TD.t('{name}에게 거부를 전달하지 못했습니다', { name: 'STUDY-LAPTOP' }))));
      await page.evaluate(() => { TD.mock.failAnswer = false; });
      await failed.locator('button', { hasText: await page.evaluate(() => TD.t('다시 시도')) }).click();
      await declined.waitFor();
      assert.deepEqual(await page.evaluate(() => TD.mock.answers), [false, false]);
      assert.equal(await page.evaluate(() => TD.mock.lastApproval.allow), false);
      // The request was over before the answer arrived: it was not declined by this user.
      await page.evaluate(() => { document.querySelectorAll('.toasts .toast .toast-n ~ button').forEach((b) => b.click()); TD.mock.gone = true; TD.mock.simulateApproval(); });
      await close();
      await page.locator('.toasts .toast.warn', { hasText: await page.evaluate(() => TD.t('이미 만료되었거나 취소된 요청입니다')) }).waitFor();
      assert.equal(await declined.count(), 0, 'an expired request is not reported as declined');
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally { await page.context().close(); }
  }
}

// An answer was sent and its reply got lost: the PC may be connected. However the request ends then, nobody may read that it expired or was refused.
async function answerWithoutReply(browser) {
  const GONE = '[td:host.approvalGone] The answer was probably carried out', UNCHECKED = '[td:host.unchecked] The result could not be checked';
  const AGAIN = '응답이 전달되었는지 확인하지 못했습니다 · 요청이 아직 남아 있을 수 있으니 다시 응답하세요';
  const expected = {
    ko: '요청이 더는 남아 있지 않습니다. 답변이 처리되었을 수 있으니 현재 연결 상태를 확인해 주세요.',
    en: 'The request is no longer waiting. Your answer was probably carried out; check who is connected now.',
    zh: '该请求已不再等待。您的答复可能已生效，请确认当前的连接状态。',
    ja: 'この要求はもう待機していません。応答は処理された可能性があります。現在の接続状況を確認してください。',
  };
  const langs = Object.keys(expected);
  const cases = [];
  for (const end of ['again', 'again gone', 'list', 'timer', 'escape', 'escape gone', 'at once', 'closed', 'closed gone']) for (const lost of [UNCHECKED, 'pipe closed']) cases.push([end, lost, langs[cases.length % 4]]);
  for (const [end, lost, lang] of cases) {
    const page = await open(browser, '', lang);
    const label = [end, lost, lang].join(' · ');
    try {
      await page.clock.install();
      await page.evaluate((first) => {
        const invoke = TD.mock.invoke;
        TD.mock.replies = [first];
        TD.mock.answers = [];
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'get_pending_approvals' && TD.mock.listed) return [];
          if (cmd !== 'respond_approval') return invoke(cmd, args);
          TD.mock.answers.push(args.allow);
          const reply = TD.mock.replies.shift();
          if (TD.mock.hold) await new Promise((resolve) => { TD.mock.release = resolve; TD.mock.hold = false; });
          if (typeof reply === 'string') throw reply;
          return reply;
        };
        TD.mock.simulateApproval();
      }, end === 'at once' || end === 'closed gone' ? GONE : lost);
      if (end.startsWith('closed')) await page.evaluate(() => { TD.mock.hold = true; }); // the window is closed before the reply is lost
      const dialog = page.locator('.approval'), allow = dialog.locator('.btn.primary');
      const texts = () => page.locator('.toasts .toast-message').allInnerTexts();
      await dialog.waitFor();
      await page.clock.runFor(1600);
      await allow.click();
      if (end.startsWith('closed')) {
        await page.waitForFunction(() => TD.mock.release);
        await page.keyboard.press('Escape');
        await dialog.waitFor({ state: 'detached' });
        await page.evaluate(() => { TD.mock.release(); });
      } else if (end !== 'at once') {
        const error = dialog.locator('.err-msg');
        await page.waitForFunction(() => document.querySelector('.approval .err-msg').textContent);
        assert.equal(await error.innerText(), await page.evaluate((key) => TD.t(key), AGAIN), label);
        assert.deepEqual(await texts(), [], label);
      }
      if (end.startsWith('again')) {
        await page.evaluate((reply) => { TD.mock.replies = [reply]; }, end === 'again' ? false : GONE);
        await allow.click();
      } else if (end === 'list') {
        await page.evaluate(() => { TD.mock.listed = true; });
        await page.clock.runFor(500);
        await page.evaluate(() => window.dispatchEvent(new Event('focus')));
      } else if (end === 'timer') {
        await page.clock.runFor(29000);
      } else if (end.startsWith('escape')) {
        await page.evaluate((reply) => { TD.mock.replies = [reply]; }, end === 'escape' ? lost : GONE);
        await page.keyboard.press('Escape');
      }
      await dialog.waitFor({ state: 'detached' });
      await page.locator('.toasts .toast').first().waitFor();
      if (end === 'escape') {
        // Not known, and the refusal can be sent again. It was over by then.
        assert.deepEqual(await texts(), [await page.evaluate((key) => TD.t(key), AGAIN)], label);
        await page.evaluate(() => { TD.mock.replies = [false]; });
        await page.locator('.toasts .toast .btn', { hasText: await page.evaluate(() => TD.t('다시 시도')) }).click();
        await page.locator('.toasts .toast', { hasText: expected[lang] }).waitFor();
      } else {
        assert.deepEqual(await texts(), [expected[lang]], label);
        assert.equal(await page.locator('.toasts .toast .btn').count(), 0, label + ': nothing is left to send again');
      }
      assert.deepEqual(await page.evaluate(() => TD.mock.answers), { again: [true, true], 'again gone': [true, true], escape: [true, false, false], 'escape gone': [true, false], closed: [true, false] }[end] || [true], label);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], label);
    } finally { await page.context().close(); }
  }
  // Allowed for 24 hours, the window closed meanwhile, and no answer: the PC may be remembered now, so the list is read again.
  for (const lost of [GONE, UNCHECKED]) {
    const page = await open(browser, '&rememberAccepted=1');
    try {
      await page.evaluate(async (lost) => {
        await TD.ipc.setRememberPolicy(true);
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          if (cmd !== 'respond_approval') return invoke(cmd, args);
          if (!args.allow) return false; // over by then
          await new Promise((resolve) => { TD.mock.release = resolve; });
          await invoke(cmd, args);
          throw lost;
        };
      }, lost);
      await page.evaluate(() => TD.mock.simulateApproval());
      await page.locator('#remember-host').check();
      await page.locator('.approval .btn.primary').click();
      await page.waitForFunction(() => TD.mock.release);
      await page.keyboard.press('Escape');
      await page.locator('.approval').waitFor({ state: 'detached' });
      await settings(page);
      await page.locator('#tab-devices').click();
      await page.locator('#tab-devices[aria-selected=true]').waitFor();
      const row = page.locator('#remembered-devices .kv');
      const before = await row.count();
      await page.evaluate(() => TD.mock.release());
      await page.waitForFunction((n) => document.querySelectorAll('#remembered-devices .kv').length > n, before);
    } finally { await page.context().close(); }
  }
  // The settings lock refuses with a reason: that is an answer, and today's texts stay.
  const page = await open(browser);
  try {
    await page.clock.install();
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => { if (cmd === 'respond_approval') throw '[td:settings.locked] Settings are locked'; return invoke(cmd, args); };
      TD.mock.simulateApproval();
    });
    await page.locator('.approval').waitFor();
    await page.clock.runFor(1600);
    await page.locator('.approval .btn.primary').click();
    await page.waitForFunction(() => document.querySelector('.approval .err-msg').textContent);
    await page.clock.runFor(29000);
    await page.locator('.approval').waitFor({ state: 'detached' });
    assert.deepEqual(await page.locator('.toasts .toast-message').allInnerTexts(), ['응답 시간 초과 · 자동 거부']);
  } finally { await page.context().close(); }
}

/* Only the code says that the certificate changed. A text that merely sounds like it is a failure like any other. */
async function onlyTheCodeMeansMismatch(browser) {
  for (const [error, mismatch] of [['[td:tofu.mismatch] Host fingerprint changed', true], ['tofu mismatch while reading a file', false]]) {
    const page = await open(browser);
    try {
      await page.evaluate(error => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' ? Promise.reject(error) : invoke(cmd, args));
      }, error);
      await connect(page);
      await page.waitForFunction(() => TD.launcherState().rows.some(row => row.phase === 'failed'));
      const { error: shown } = await page.evaluate(() => TD.launcherState().rows.find(row => row.phase === 'failed'));
      assert.equal(shown.startsWith('인증서 지문 불일치'), mismatch, error);
      assert.equal(await page.locator('.toasts .toast.err').count(), mismatch ? 0 : 1, error);
    } finally { await page.context().close(); }
  }
}

/* The app and the service have certificates of their own, so switching the service on or off is one more harmless reason. Nothing is trusted faster. */
async function fingerprintReasons(browser) {
  for (const [lang, service] of [['ko', /Windows 서비스/], ['en', /Windows service/], ['zh', /Windows 服务/], ['ja', /Windows サービス/]]) {
    const page = await open(browser, '', lang);
    try {
      await page.setViewportSize({ width: 720, height: 480 });
      await page.evaluate(() => TD.mock.simulateTofu());
      const dialog = page.locator('.dlg.tofu');
      await dialog.waitFor();
      assert.equal(await dialog.locator('.btn.danger').isDisabled(), true, lang);
      assert.match(await dialog.locator('.lede').innerText(), service);
      const cut = await dialog.evaluate(el => [...el.querySelectorAll('.lede, .guard, .dlg-f, .fp-grid')].filter(x => x.scrollWidth > x.clientWidth + 1).map(x => x.className));
      assert.deepEqual(cut, [], lang);
      if (process.env.TND_ACCESS_SHOTS) await page.screenshot({ path: process.env.TND_ACCESS_SHOTS + '/tofu-' + lang + '.png' });
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally { await page.context().close(); }
  }
}

/* An answer on its way belongs to its own request. Whatever comes late or never, the next request stays open, and nobody
 * else answers it. `held` keeps every answer until the test lets it go. */
async function answersStayApart(browser) {
  const start = async (lang = 'ko') => {
    const page = await open(browser, '', lang);
    await page.clock.install();
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.answers = []; TD.mock.held = [];
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'get_pending_approvals' && TD.mock.listed) return Promise.resolve(TD.mock.listed);
        if (cmd !== 'respond_approval') return invoke(cmd, args);
        TD.mock.answers.push([args.requestId, args.allow]);
        return new Promise((resolve, reject) => { TD.mock.held.push({ resolve, reject }); });
      };
    });
    return page;
  };
  const ask = page => page.evaluate(() => TD.mock.simulateApproval().requestId);
  const opened = (page, id) => page.waitForFunction(id => TD.launcherState().approvalOpen === id && document.querySelector('.approval'), id);
  const texts = page => page.locator('.toasts .toast-message').allInnerTexts();
  const answers = page => page.evaluate(() => TD.mock.answers);
  const unsure = page => page.evaluate(() => TD.t('요청이 더는 남아 있지 않습니다. 답변이 처리되었을 수 있으니 현재 연결 상태를 확인해 주세요.'));
  const allow = page => page.locator('.approval .btn.primary').click();
  const reconnect = page => page.evaluate(() => {
    const newValue = JSON.stringify({ peerId: 'rP5m2DCNTRL', sessionId: 'ended', at: Date.now() });
    window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect', newValue }));
  });

  // The late answer of the first request, while the second one waits for its own.
  let page = await start();
  try {
    const first = await ask(page), second = await ask(page);
    await opened(page, first);
    await page.clock.runFor(1600);
    await allow(page);
    await page.keyboard.press('Escape');
    await page.clock.runFor(200);
    await opened(page, second);
    await page.clock.runFor(1600);
    await allow(page);
    await page.evaluate(() => { TD.mock.held[0].resolve(true); TD.mock.listed = []; });
    await page.clock.runFor(500);
    await page.evaluate(() => window.dispatchEvent(new Event('focus')));
    await page.clock.runFor(100);
    await opened(page, second);
    assert.equal((await texts(page)).length, 1, 'only the first one was answered');
    await page.evaluate(() => { TD.mock.held[1].resolve(true); });
    await page.locator('.approval').waitFor({ state: 'detached' });
    assert.deepEqual(await answers(page), [[first, true], [second, true]]);
  } finally { await page.context().close(); }

  // No answer ever comes. The window goes, also by itself, and a request that comes next is only shown again by [Reconnect].
  for (const [end, lang] of [['escape', 'en'], ['time', 'zh'], ['time', 'ja']]) {
    page = await start(lang);
    try {
      const first = await ask(page);
      await opened(page, first);
      await page.clock.runFor(1600);
      await allow(page);
      if (end === 'escape') await page.keyboard.press('Escape');
      else {
        await page.clock.runFor(30000);
        assert.equal(await page.locator('.approval').count(), 1, 'an answer may still come');
        await page.clock.runFor(10000);
      }
      await page.locator('.approval').waitFor({ state: 'detached' });
      assert.deepEqual(await texts(page), end === 'time' ? [await unsure(page)] : []);
      await page.clock.runFor(200);
      const second = await ask(page);
      await opened(page, second);
      await reconnect(page);
      await page.locator('.dlg.connect').waitFor();
      await page.clock.runFor(300);
      await opened(page, second);
      assert.deepEqual(await answers(page), [[first, true]], end + ': nobody answered the second one');
    } finally { await page.context().close(); }
  }

  // A refusal that fails does not end the time in which [allow] cannot be pressed by mistake.
  page = await start();
  try {
    const id = await ask(page);
    await opened(page, id);
    await page.clock.runFor(300);
    await page.locator('.approval .btn.ghost').click();
    await page.evaluate(() => { TD.mock.held[0].reject('pipe closed'); });
    await page.waitForFunction(() => document.querySelector('.approval .err-msg').textContent);
    assert.equal(await page.locator('.approval .btn.ghost').isEnabled(), true);
    assert.equal(await page.locator('.approval .btn.primary').isEnabled(), false);
    await page.clock.runFor(1300);
    assert.equal(await page.locator('.approval .btn.primary').isEnabled(), true);
  } finally { await page.context().close(); }

  // The timer of that time can end a moment early, while the refusal is still on its way.
  page = await start();
  try {
    await opened(page, await ask(page));
    await page.clock.runFor(300);
    await page.locator('.approval .btn.ghost').click();
    await page.evaluate(() => { const now = performance.now.bind(performance); performance.now = () => now() - 400; });
    await page.clock.runFor(1300);
    await page.evaluate(() => { TD.mock.held[0].reject('pipe closed'); });
    await page.waitForFunction(() => document.querySelector('.approval .err-msg').textContent);
    await page.clock.runFor(1000);
    assert.equal(await page.locator('.approval .btn.primary').isEnabled(), true);
  } finally { await page.context().close(); }

  // Esc, and the refusal gets lost without a reason. It was over by the time it was sent again: nobody knows how.
  page = await start('en');
  try {
    await opened(page, await ask(page));
    await page.keyboard.press('Escape');
    await page.evaluate(() => { TD.mock.held[0].reject('pipe closed'); });
    await page.locator('.toasts .toast.err .btn', { hasText: await page.evaluate(() => TD.t('다시 시도')) }).click();
    await page.evaluate(() => { TD.mock.held[1].resolve(false); });
    await page.locator('.toasts .toast', { hasText: await unsure(page) }).waitFor();
    assert.equal((await answers(page)).some(([, allow]) => allow), false);
  } finally { await page.context().close(); }
}

// [Reconnect] in a viewer clears the launcher's dialogs. A connection request the user has not answered must survive that.
async function reconnectKeepsApproval(browser) {
  const page = await open(browser);
  try {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.answers = [];
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'respond_approval') TD.mock.answers.push(args.allow);
        return invoke(cmd, args);
      };
    });
    await page.locator('#settings-btn').click();
    await page.locator('.dlg.settings').waitFor();
    const id = await page.evaluate(() => TD.mock.simulateApproval().requestId);
    await page.locator('.approval').waitFor();
    await page.waitForTimeout(1100);
    const seconds = async () => Number((await page.locator('.approval .countdown').innerText()).split(':').pop());
    const before = await seconds();
    await page.evaluate(() => {
      const newValue = JSON.stringify({ peerId: 'rP5m2DCNTRL', sessionId: 'ended', at: Date.now() });
      window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect', newValue }));
    });
    await page.locator('.dlg.connect').waitFor();
    assert.equal(await page.locator('.dlg.settings').count(), 0);
    await page.locator('.approval').waitFor();
    assert.equal(await page.evaluate(() => TD.launcherState().approvalOpen), id, 'the same request is shown again');
    assert(await seconds() <= before, 'its time is not extended');
    assert.deepEqual(await page.evaluate(() => TD.mock.answers), [], 'nobody answered it');
    await page.locator('.approval .btn.primary:not(:disabled)').click();
    await page.locator('.approval').waitFor({ state: 'detached' });
    assert.deepEqual(await page.evaluate(() => TD.mock.answers), [true]);
    assert.equal(await page.locator('.dlg.connect').count(), 1, 'the reconnect dialog is still there');
  } finally { await page.context().close(); }
}

async function approvalClocks(browser) {
  const page = await open(browser);
  try {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'connect_peer') return new Promise(() => {});
        if (cmd === 'respond_approval') { TD.mock.answers.push(args.allow); return Promise.resolve(true); }
        if (cmd === 'get_pending_approvals') return Promise.resolve(TD.mock.snapshot);
        return invoke(cmd, args);
      };
      TD.mock.answers = [];
      TD.mock.snapshot = [];
    });
    await connect(page);
    const stages = await page.evaluate(() => {
      const wall = Date.now();
      let tick = 10000;
      performance.now = () => tick;
      const stage = (stage) => {
        TD.mock.emit(TD.ipc.EVENTS.connectStage, { peerId: 'rP5m2DCNTRL', stage, timeoutSecs: 12 });
        const row = document.querySelector('#list li[data-peer="rP5m2DCNTRL"]');
        return [row.querySelector('.st-t').textContent, row.querySelector('.prog').value];
      };
      const first = stage('approvalRequired');
      tick += 3000;
      Date.now = () => wall + 3600000;
      const second = stage('approvalSent');
      tick += 9000;
      Date.now = () => wall - 3600000;
      const last = stage('approvalSent');
      const req = { peerId: 'pL3x9ACNTRL', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', requestedAtUnix: wall / 1000 };
      const send = item => TD.mock.emit(TD.ipc.EVENTS.approvalRequested, item);
      send({ ...req, requestId: 'expired', remainingMs: 0 });
      Date.now = () => wall + 3600000;
      send({ ...req, requestId: 'first', remainingMs: 6000 });
      const queued = { ...req, requestId: 'queued', remainingMs: 10000 };
      send(queued);
      const initial = document.querySelector('.approval .countdown')?.textContent;
      tick += 4000;
      Date.now = () => wall - 3600000;
      TD.mock.snapshot = [{ ...req, requestId: 'first', remainingMs: 30000 }, { ...queued }];
      window.dispatchEvent(new Event('focus'));
      TD.mock.advance = ms => { tick += ms; };
      return { first, second, last, initial };
    });
    assert.deepEqual(stages.first, ['승인 대기 · 0:12', 1000]);
    assert.deepEqual(stages.second, ['승인 대기 · 0:09', 750]);
    assert.deepEqual(stages.last, ['승인 대기 · 0:00', 0]);
    assert.equal(stages.initial, '0:06');
    await page.waitForFunction(() => document.querySelector('.approval .countdown')?.textContent === '0:02');
    await page.waitForFunction(() => document.querySelector('.approval .primary:enabled'));
    await page.evaluate(() => {
      TD.mock.advance(2000);
      document.querySelector('.approval .primary').click(); // Before the next interval callback.
    });
    await page.waitForFunction(() => TD.launcherState().approvalOpen === 'queued');
    assert.equal(await page.locator('.approval .countdown').innerText(), '0:04');
    await page.evaluate(() => {
      TD.mock.snapshot = [{ ...TD.mock.snapshot[1], remainingMs: 0 }];
      window.dispatchEvent(new Event('focus'));
    });
    await page.locator('.approval').waitFor({ state: 'detached' });
    assert.deepEqual(await page.evaluate(() => TD.mock.answers), []);
    assert.deepEqual(await page.evaluate(() => TD.launcherState().answered), ['expired', 'first', 'queued']);
  } finally { await page.context().close(); }
}

// Shown again shortly before it expires, a request can still be allowed. A click meant for the window before it is ignored.
async function reshownApprovalCanBeAllowed(browser) {
  const page = await open(browser);
  try {
    const result = await page.evaluate(async () => {
      const invoke = TD.mock.invoke, answers = [];
      TD.mock.invoke = (cmd, args) => { if (cmd === 'respond_approval') answers.push(args.allow); return invoke(cmd, args); };
      const wait = async (test) => { while (!test()) await new Promise(requestAnimationFrame); };
      const button = () => document.querySelector('.approval .btn.primary');
      const now = Date.now;
      Date.now = () => now() - 26000; // the request is that old when it arrives
      const { requestId, requestedAtUnix } = TD.mock.simulateApproval();
      Date.now = now;
      await wait(button);
      const shown = performance.now();
      await wait(() => !button().disabled);
      const first = performance.now() - shown;
      const left = () => requestedAtUnix * 1000 + 30000 - Date.now();
      await wait(() => left() <= 1300);
      const old = button();
      const newValue = JSON.stringify({ peerId: 'rP5m2DCNTRL', sessionId: 'ended', at: Date.now() });
      window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect', newValue }));
      await wait(() => button() && button() !== old);
      const again = performance.now(), locked = button().disabled;
      button().click();
      await wait(() => !button() || !button().disabled);
      const second = performance.now() - again, alive = !!button();
      button()?.click();
      await wait(() => !button());
      await new Promise((resolve) => setTimeout(resolve, 100));
      return { first, second, locked, alive, answers, same: TD.mock.lastApproval?.requestId === requestId };
    });
    assert(result.first > 1300, 'the first guard is not shortened: ' + result.first);
    assert.equal(result.locked, true, 'an accidental click right after it reappears does nothing');
    assert.equal(result.alive, true, 'it could be allowed before it expired');
    assert(result.second > 200 && result.second < 900, 'guard when shown again: ' + result.second);
    assert.deepEqual(result.answers, [true]);
  } finally { await page.context().close(); }
}

// A request that has little time left keeps half of it for the answer, when it is shown first and when it is shown again.
async function lateApprovalCanBeAllowed(browser) {
  for (const again of [false, true]) {
    const page = await open(browser);
    try {
      const result = await page.evaluate(async (again) => {
        const invoke = TD.mock.invoke, answers = [];
        let endsAt = 0;
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'respond_approval') answers.push(args.allow);
          if (cmd !== 'get_pending_approvals') return invoke(cmd, args);
          endsAt ||= Date.now() + 1800;
          return [{ requestId: 'late', peerId: 'pL3x9ACNTRL', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', requestedAtUnix: (endsAt - 30000) / 1000 }];
        };
        const wait = async (test) => { while (!test()) await new Promise(requestAnimationFrame); };
        const button = () => document.querySelector('.approval .btn.primary');
        setTimeout(() => window.dispatchEvent(new Event('focus')), 450); // the last read must be 400 ms ago
        await wait(button);
        if (again) {
          const old = button();
          const newValue = JSON.stringify({ peerId: 'rP5m2DCNTRL', sessionId: 'ended', at: Date.now() });
          window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect', newValue }));
          await wait(() => button() && button() !== old);
        }
        const shown = Date.now(), left = endsAt - shown, locked = button().disabled;
        await wait(() => !button() || !button().disabled);
        const guard = Date.now() - shown, alive = !!button();
        button()?.click();
        await wait(() => !button());
        return { left, guard, locked, alive, answers };
      }, again);
      const about = 'shown again: ' + again + ' ' + JSON.stringify(result);
      assert.equal(result.locked, true, about);
      assert.equal(result.alive, true, about);
      assert(result.guard <= result.left / 2 + 150, 'half of the time stays for the answer, ' + about);
      assert.deepEqual(result.answers, [true], about);
    } finally { await page.context().close(); }
  }
}

// An app left open for months sees many requests. Only the recent answers have to be remembered.
async function answeredRequestsAreForgotten(browser) {
  const page = await open(browser);
  try {
    const ids = Array.from({ length: 100 }, (_, i) => 'old-' + i);
    await page.evaluate((ids) => {
      const invoke = TD.mock.invoke;
      // Too old to show, so each one is settled at once.
      const old = ids.map((requestId) => ({ requestId, peerId: 'pL3x9ACNTRL', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', requestedAtUnix: Math.floor(Date.now() / 1000) - 60 }));
      TD.mock.invoke = async (cmd, args) => (cmd === 'get_pending_approvals' ? old : invoke(cmd, args));
      setTimeout(() => window.dispatchEvent(new Event('focus')), 450); // the last read must be 400 ms ago
    }, ids);
    await page.waitForFunction(() => TD.launcherState().answered?.includes('old-99'));
    assert.deepEqual(await page.evaluate(() => TD.launcherState().answered), ids.slice(-64));
    assert.equal(await page.locator('.approval').count(), 0);
  } finally { await page.context().close(); }
}

// Escape cancels the attempt even when the PC has left the tailnet, and so the list, meanwhile.
async function cancelWithoutPeer(browser) {
  const page = await open(browser, '&remember=1');
  try {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.cancelled = [];
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'cancel_connect') TD.mock.cancelled.push(args.peerId);
        if (cmd === 'connect_peer') return new Promise((resolve, reject) => { TD.mock.finish = reject; });
        if (cmd === 'refresh_peers') return invoke('get_app_state').then(app => ({ ...app.tailnet, peers: [] }));
        return invoke(cmd, args);
      };
    });
    await connect(page, false, false, false);
    await page.waitForFunction(() => TD.mock.finish);
    await page.locator('#refresh').click();
    await page.locator('[data-fk^="rP5m2DCNTRL:"]').first().waitFor({ state: 'detached' });
    await page.keyboard.press('Escape');
    const toast = page.locator('.toasts .toast', { hasText: await page.evaluate(() => TD.t('{name} 연결을 취소했습니다', { name: 'PARENTS-PC' })) });
    await toast.waitFor();
    assert.deepEqual(await page.evaluate(() => TD.mock.cancelled), ['rP5m2DCNTRL']);
    assert.equal(await page.evaluate(() => TD.launcherState().rows.find(r => r.id === 'rP5m2DCNTRL').phase), 'idle');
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
      await page.locator('[data-fk="pL3x9ACNTRL:connect"]').click();
      const locked = await lockedChoice(page);
      await locked.hover();
      const tip = page.locator('#td-tip.is-open');
      await tip.waitFor();
      assert.equal(await tip.textContent(), await page.locator('#remember-viewer-hint').innerText());
      assert(await tip.evaluate(el => {
        const r = el.getBoundingClientRect();
        return r.left >= 0 && r.top >= 0 && r.right <= innerWidth && r.bottom <= innerHeight
          && el.scrollWidth <= el.clientWidth + 1 && el.scrollHeight <= el.clientHeight + 1;
      }));
      await audit(page, ['minimum-login-pin', lang, theme].join('-'));
      await page.locator('.connect .dlg-f .ghost').click();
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
    const runs = [hostPolicy, approvalScope, upgradeRecovery, viewerConsent, winlogonConsent, pinRefresh, edgeCases, rememberAnswers, endedWhileOpening, disconnectFails, lateDisconnectAnswer, disconnectWithoutAnswer, approvalDuringResync, declineByEscape, answerWithoutReply, answersStayApart, onlyTheCodeMeansMismatch, fingerprintReasons, reconnectKeepsApproval, reshownApprovalCanBeAllowed, lateApprovalCanBeAllowed, answeredRequestsAreForgotten, cancelWithoutPeer, layout, approvalClocks];
    // TND_CASE=<function name> runs a single case while working on it.
    for (const run of chosen(runs)) await run(browser);
    assert.deepEqual(errors, []);
    console.log('Device access passed: initial choice, PIN, Winlogon enrollment and refresh, approvals, session-only fallback, expiry, revocation, reauthentication, fingerprint, permissions and 40 locale/theme/viewport combinations.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

// Run with node tests/display-privacy.cjs. Exercises the v1.1 UI against the mock backend:
// remote resolution (list, match, 15 s confirm / revert / timeout, restore), host monitor blanking,
// the host's screen-sharing pause, and the launcher's "connected to this PC" strip, in 4 locales.
'use strict';
const assert = require('node:assert/strict');
const { origin, launch, context } = require('./browser-support.cjs');

const errors = [];
const TOOLBAR = ['scale', 'magnet', 'viewOnly', 'keyframe', 'sas']; // keeps both new buttons on the toolbar
let session = 0;

/* ---------- helpers ---------- */
async function toast(p, text) {
  await p.waitForFunction(text => [...document.querySelectorAll('.toasts .toast')].some(el => el.textContent.includes(text)), text);
}
const clearToasts = p => p.evaluate(() => document.querySelectorAll('.toasts .toast').forEach(el => el.remove()));
const state = p => p.evaluate(() => TD.viewerState());
const text = (p, selector) => p.locator(selector).innerText();

async function toolbar(p) {
  // The folded cue only shows near the pointer; its click handler is what opens a click-only toolbar.
  if (await p.locator('#tb').evaluate(el => el.inert)) await p.evaluate(() => TD.$('#handle').click());
  await p.locator('#tb:not([inert]) #b-custom').waitFor();
}
async function viewer(browser, { params = '', language = 'ko', theme = 'dark', width = 1280, height = 800, prefs = {}, screen } = {}) {
  const ctx = await context(browser, errors, { viewport: { width, height }, colorScheme: theme, ...(screen ? { screen } : {}) });
  const p = await ctx.newPage();
  await p.addInitScript(settings => {
    if (!localStorage.getItem('td.mock.prefs')) localStorage.setItem('td.mock.prefs', JSON.stringify(settings));
  }, { toolbarClickOnly: true, toolbarDefaultsV2: true, hiddenToolbarItems: TOOLBAR, theme, language, ...prefs });
  const sid = 'sess-display-' + ++session;
  await p.goto(origin + '/viewer.html?mock=1&sessionId=' + sid + '&lang=' + language + '&monitorId=1&monitors=1' + params);
  await p.waitForFunction(() => window.TD?.viewerState?.().canInput && TD.viewerState().clickOnly && !TD.$('#qa-dock').hidden);
  await toolbar(p);
  await p.evaluate(() => {
    window.inputs = [];
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input' && args.event.kind !== 'releaseAllKeys') inputs.push(args.event.kind);
      return invoke(cmd, args);
    };
  });
  return { p, sid };
}
async function launcher(browser, { query = '', language = 'ko', theme = 'dark', width = 960, height = 640 } = {}) {
  const ctx = await context(browser, errors, { viewport: { width, height }, colorScheme: theme });
  const p = await ctx.newPage();
  await p.addInitScript(settings => {
    if (!localStorage.getItem('td.mock.prefs')) localStorage.setItem('td.mock.prefs', JSON.stringify(settings));
  }, { language, theme });
  await p.goto(origin + '/index.html?mock=1' + query);
  await p.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
  return p;
}
async function hostSettings(p) {
  if (!(await p.locator('#settings-panel').isVisible().catch(() => false))) {
    await p.locator('#settings-btn').click();
    await p.locator('#settings-panel').waitFor();
  }
  await p.locator('#tab-host').click();
  await p.locator('#tab-host[aria-selected="true"]').waitFor();
}
/* Opens the resolution popover and waits for the host's mode list. */
async function openModes(p) {
  await toolbar(p);
  if (await p.locator('#res-pop').isHidden()) await p.click('#b-res');
  await p.locator('#res-pop #res-list .res-mode').first().waitFor();
}
const closeModes = async p => { if (await p.locator('#res-pop').isVisible()) await p.click('#b-res'); };
const pickMode = async (p, key) => { await openModes(p); await p.click('#res-list .res-mode[data-v="' + key + '"]'); };
const currentMode = (p, sid) => p.evaluate(async sid => (await TD.ipc.listRemoteDisplayModes(sid, 1)).current, sid);
const canvasWidth = (p, w) => p.waitForFunction(w => document.querySelector('canvas.rc').width === w, w);
/* Sum of the sampled colour channels: 0 means no remote pixel is left on any pane. */
const pixels = p => p.evaluate(() => {
  let sum = 0;
  for (const cv of document.querySelectorAll('canvas.rc')) {
    const data = cv.getContext('2d').getImageData(0, 0, cv.width, cv.height).data;
    for (let i = 0; i < data.length; i += 4 * 97) sum += data[i] + data[i + 1] + data[i + 2];
  }
  return sum;
});
/* Nothing may spill sideways out of the window or out of one of the new surfaces. */
async function noOverflow(p, label, selectors) {
  const issues = await p.evaluate(selectors => {
    const out = [];
    if (document.documentElement.scrollWidth > innerWidth + 1) out.push('document');
    for (const selector of selectors) {
      for (const el of document.querySelectorAll(selector)) {
        if (!el.checkVisibility()) continue;
        const r = el.getBoundingClientRect();
        if (r.left < -1 || r.right > innerWidth + 1) out.push(selector + ' outside the window');
        if (el.scrollWidth > el.clientWidth + 1) out.push(selector + ' clips its content');
      }
    }
    return out;
  }, selectors);
  assert.deepEqual(issues, [], label);
}

/* ---------- Feature 1: remote resolution ---------- */
async function matchScoring(browser) {
  const { p } = await viewer(browser, { screen: { width: 1920, height: 1080 } });
  try {
    const picks = await p.evaluate(() => {
      const m = (width, height, refreshHz) => ({ width, height, refreshHz });
      const pick = TD.viewerDisplay.pick;
      return [
        // 1) an exact size wins, at 60 Hz when it is offered
        pick([m(1920, 1080, 144), m(1920, 1080, 60), m(1280, 720, 60)], 1920, 1080, m(1920, 1080, 144)),
        //    without 60 Hz the rate closest to the current one
        pick([m(2560, 1440, 144), m(2560, 1440, 120)], 2560, 1440, m(1920, 1080, 120)),
        // 2) otherwise the lowest score: same aspect and not larger than the target beats a closer, larger mode
        pick([m(1920, 1200, 60), m(1680, 1050, 60), m(1440, 900, 60), m(1600, 900, 60)], 1600, 1000, m(1920, 1200, 60)),
        //    a different aspect ratio costs more than a size gap
        pick([m(1600, 900, 60), m(1280, 800, 60)], 1600, 1000, null),
        //    equal scores keep the host's order
        pick([m(1280, 720, 60), m(1280, 720, 75)], 1000, 562, m(1280, 720, 75)),
        pick([], 1920, 1080, null),
        pick([m(0, 0, 60), { width: 'x' }], 1920, 1080, null),
      ];
    });
    assert.deepEqual(picks, [
      { width: 1920, height: 1080, refreshHz: 60 },
      { width: 2560, height: 1440, refreshHz: 120 },
      { width: 1440, height: 900, refreshHz: 60 },
      { width: 1280, height: 800, refreshHz: 60 },
      { width: 1280, height: 720, refreshHz: 60 },
      null,
      null,
    ]);
    // Windowed target: the active pane in physical pixels, never under 640x480 or over this screen.
    assert.deepEqual(await p.evaluate(() => [screen.width, screen.height, TD.viewerDisplay.target()]), [1920, 1080, { width: 1280, height: 800 }]);
    await p.setViewportSize({ width: 500, height: 400 });
    // The emulated screen follows the viewport, so a small window is first capped by the screen...
    assert.deepEqual(await p.evaluate(() => TD.viewerDisplay.target()), { width: 500, height: 400 });
    // ...and on a real, larger monitor never asks for less than 640x480.
    await p.evaluate(() => {
      Object.defineProperty(screen, 'width', { configurable: true, get: () => 1920 });
      Object.defineProperty(screen, 'height', { configurable: true, get: () => 1080 });
    });
    assert.deepEqual(await p.evaluate(() => TD.viewerDisplay.target()), { width: 640, height: 480 });
    // Full screen: this monitor in physical pixels.
    await p.evaluate(() => { Object.defineProperty(document, 'fullscreenElement', { configurable: true, get: () => document.documentElement }); });
    assert.deepEqual(await p.evaluate(() => TD.viewerDisplay.target()), { width: 1920, height: 1080 });
  } finally { await p.context().close(); }
}

async function resolution(browser) {
  const { p, sid } = await viewer(browser);
  try {
    // List: the host's modes, largest first, with the current one marked.
    assert.equal(await p.getAttribute('#b-res', 'data-item'), 'displayMode');
    assert.equal(await p.locator('#b-res .i-sliders').count(), 1);
    assert.equal(await p.getAttribute('#b-res', 'aria-disabled'), null);
    await openModes(p);
    assert.equal(await p.getAttribute('#b-res', 'aria-expanded'), 'true');
    const listed = await p.evaluate(() => TD.$$('#res-list .res-mode').map(b => b.firstElementChild.textContent));
    const modes = (await state(p)).displayMode.modes;
    assert.equal(await p.evaluate(() => TD.mock.modeLists), 1);
    assert.ok(modes.length >= 8 && modes.length <= 64, 'mode count ' + modes.length);
    assert.deepEqual(listed, modes.map(m => m.width + ' × ' + m.height + ' · ' + m.refreshHz + 'Hz'));
    assert.equal(listed[0], '1920 × 1080 · 60Hz');
    assert.deepEqual(modes.map(m => m.width * m.height), modes.map(m => m.width * m.height).sort((a, b) => b - a));
    assert.equal(await text(p, '#res-now'), '1920 × 1080 · 60Hz');
    assert.equal(await p.locator('#res-list .res-mode[aria-current="true"]').count(), 1);
    assert.equal(await p.getAttribute('#res-list .res-mode[aria-current="true"]', 'data-v'), '1920x1080@60');
    assert.equal(await p.locator('#res-restore').count(), 0);
    assert.ok(await p.locator('#res-list').evaluate(el => el.scrollHeight > el.clientHeight && getComputedStyle(el).overflowY === 'auto'), 'mode list scrolls');
    await noOverflow(p, 'resolution popover', ['#res-pop', '#tb']);
    // Arrow keys walk the popover's buttons.
    await p.focus('#res-match');
    await p.keyboard.press('ArrowDown');
    assert.equal(await p.evaluate(() => document.activeElement.dataset.v), '1920x1080@60');

    // Match my screen: 1280x800 window -> the exact 1280x800 mode, then a 15 s confirmation.
    await p.click('#res-match');
    await p.locator('#res-confirm').waitFor();
    assert.deepEqual(await p.evaluate(() => [TD.mock.modeSets.at(-1), TD.viewerStats.lastMatch]), [
      { sessionId: sid, monitorId: 1, width: 1280, height: 800, refreshHz: 60 },
      { target: { width: 1280, height: 800 }, pick: { width: 1280, height: 800, refreshHz: 60 } },
    ]);
    assert.equal(await p.locator('#res-pop').isHidden(), true);
    assert.equal(await text(p, '#res-count'), '15s');
    assert.equal(await text(p, '#res-confirm-title'), '이 해상도를 유지할까요?');
    assert.match(await text(p, '#res-confirm-sub'), /^1280 × 800 · 60Hz · 15초 안에/);
    assert.equal(await text(p, '#res-keep'), '유지');
    assert.equal(await text(p, '#res-revert'), '되돌리기');
    assert.equal((await state(p)).displayMode.pending.secs, 15);
    await canvasWidth(p, 1280);
    await p.waitForFunction(() => TD.$('#res-count').textContent === '14s'); // live countdown
    await noOverflow(p, 'confirm banner', ['#res-confirm']);
    // While it waits, nothing else can be applied; the original can still be restored.
    assert.equal(await p.evaluate(async sid => (await TD.ipc.setRemoteDisplayMode(sid, 1, 1024, 768, 60)).code, sid), 'pendingConfirm');
    await openModes(p);
    assert.equal(await p.locator('#res-list .res-mode:enabled, #res-match:enabled').count(), 0);
    assert.equal(await p.locator('#res-lock').count(), 1);
    assert.equal(await p.isEnabled('#res-restore'), true);
    await closeModes(p);

    // Keep.
    await clearToasts(p);
    await p.click('#res-keep');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '해상도를 유지합니다 · 1280 × 800 · 60Hz');
    assert.equal((await state(p)).displayMode.pending, null);
    assert.deepEqual(await currentMode(p, sid), { width: 1280, height: 800, refreshHz: 60 });
    await new Promise(done => setTimeout(done, 300));
    assert.equal(await p.locator('.toasts .toast').count(), 1, 'the echoed event adds no second toast');

    // Match again: already the best fit, so nothing is sent.
    await openModes(p);
    const sent = await p.evaluate(() => TD.mock.modeSets.length);
    await p.click('#res-match');
    await toast(p, '이미 내 화면에 가장 잘 맞는 해상도입니다');
    assert.equal(await p.evaluate(() => TD.mock.modeSets.length), sent);
    assert.equal(await p.locator('#res-confirm').isHidden(), true);
    assert.equal(await text(p, '#res-list .res-mode[aria-current="true"] .res-tag'), '현재');
    assert.equal(await text(p, '#res-list .res-mode[data-v="1920x1080@60"] .res-tag'), '원본');

    // Manual revert.
    await clearToasts(p);
    await pickMode(p, '1600x900@60');
    await p.locator('#res-confirm').waitFor();
    await canvasWidth(p, 1600);
    await p.click('#res-revert');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '이전 해상도로 되돌렸습니다 · 1280 × 800 · 60Hz');
    assert.deepEqual(await currentMode(p, sid), { width: 1280, height: 800, refreshHz: 60 });
    await canvasWidth(p, 1280);

    // Escape inside the banner reverts as well.
    await clearToasts(p);
    await pickMode(p, '1366x768@60');
    await p.locator('#res-confirm').waitFor();
    await p.focus('#res-keep');
    await p.keyboard.press('Escape');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '이전 해상도로 되돌렸습니다');
    assert.deepEqual(await currentMode(p, sid), { width: 1280, height: 800, refreshHz: 60 });

    // Restore the resolution from before the session.
    await clearToasts(p);
    await openModes(p);
    await p.click('#res-restore');
    await toast(p, '원본 해상도로 복원했습니다 · 1920 × 1080 · 60Hz');
    await p.locator('#res-restore').waitFor({ state: 'detached' });
    assert.equal(await text(p, '#res-now'), '1920 × 1080 · 60Hz');
    assert.deepEqual((await state(p)).displayMode.hasOriginal, { 1: false });
    await canvasWidth(p, 1920);
    await closeModes(p);

    // A host that cannot apply the mode: an error, no banner.
    await clearToasts(p);
    await p.evaluate(() => { TD.mock.modeFail = true; });
    await pickMode(p, '1280x720@60');
    await toast(p, '원격 PC가 해상도를 적용하지 못했습니다');
    assert.equal(await p.locator('#res-confirm').isHidden(), true);
    await p.evaluate(() => { TD.mock.modeFail = false; });
    await closeModes(p);

    // Blocked in view-only.
    await p.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: true }), sid);
    await p.locator('#b-res[aria-disabled="true"]').waitFor();
    assert.match(await p.getAttribute('#b-res', 'data-tip'), /보기 전용에서는 해상도를 바꿀 수 없습니다/);
    await clearToasts(p);
    await p.click('#b-res', { force: true }); // aria-disabled: the click explains instead of opening
    await toast(p, '보기 전용에서는 해상도를 바꿀 수 없습니다');
    assert.equal(await p.locator('#res-pop').isHidden(), true);
    assert.equal(await p.evaluate(async sid => (await TD.ipc.setRemoteDisplayMode(sid, 1, 1280, 720, 60)).code, sid), 'viewOnly');
    await p.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: false }), sid);
    await p.locator('#b-res:not([aria-disabled])').waitFor();

    // Blocked while the host shows a secure (UAC) desktop; an open popover closes.
    await openModes(p);
    await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
    await p.locator('#b-res[aria-disabled="true"]').waitFor();
    assert.equal(await p.locator('#res-pop').isHidden(), true);
    assert.match(await p.getAttribute('#b-res', 'data-tip'), /보안 화면에서는 해상도를 바꿀 수 없습니다/);
    assert.equal(await p.evaluate(async sid => (await TD.ipc.setRemoteDisplayMode(sid, 1, 1280, 720, 60)).code, sid), 'secureDesktop');
    await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
    await p.locator('#b-res:not([aria-disabled])').waitFor();
    assert.equal((await state(p)).displayMode.pending, null);
  } finally { await p.context().close(); }

  // A host without the capability.
  const old = await viewer(browser, { params: '&displayMode=0' });
  try {
    assert.equal(await old.p.getAttribute('#b-res', 'aria-disabled'), 'true');
    assert.match(await old.p.getAttribute('#b-res', 'data-tip'), /상대 PC가 해상도 변경을 지원하지 않습니다/);
    await old.p.click('#b-res', { force: true });
    await toast(old.p, '상대 PC가 해상도 변경을 지원하지 않습니다');
    assert.equal(await old.p.locator('#res-pop').isHidden(), true);
  } finally { await old.p.context().close(); }
}

async function confirmTimeout(browser) {
  const { p, sid } = await viewer(browser, { params: '&confirmMs=600' });
  try {
    assert.equal(await p.evaluate(() => TD.mock.confirmMs), 600);
    await pickMode(p, '1280x720@60');
    await p.locator('#res-confirm').waitFor();
    assert.equal(await text(p, '#res-count'), '1s');
    await canvasWidth(p, 1280);
    // Nobody answers: the host reverts and says so.
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '확인하지 않아 이전 해상도로 되돌렸습니다');
    assert.equal((await state(p)).displayMode.pending, null);
    assert.deepEqual(await currentMode(p, sid), { width: 1920, height: 1080, refreshHz: 60 });
    assert.deepEqual((await state(p)).displayMode.hasOriginal, { 1: false });
    await canvasWidth(p, 1920);
    // The next change is accepted again.
    await openModes(p);
    assert.equal(await p.locator('#res-list .res-mode:enabled').count() > 0, true);
    assert.equal(await p.locator('#res-restore').count(), 0);
  } finally { await p.context().close(); }
}

/* ---------- Feature 2: host monitor blanking ---------- */
async function curtainSetting(browser) {
  const p = await launcher(browser);
  try {
    // Off by default, placed after the UAC row.
    await hostSettings(p);
    assert.equal(await p.getAttribute('#sw-allowHostCurtain', 'aria-checked'), 'false');
    assert.equal(await p.evaluate(() => {
      const card = document.querySelector('[data-row="allowHostCurtain"]').closest('.set-card');
      const rows = Array.from(card.querySelectorAll('.kv')).map(row => row.dataset.row);
      return rows.includes('allowUacControl') && rows.indexOf('allowHostCurtain') > rows.indexOf('allowUacControl');
    }), true, 'allowHostCurtain comes after allowUacControl');
    assert.match(await text(p, '[data-row="allowHostCurtain"] .lbl-sub'), /^기본 꺼짐/);
    assert.equal((await p.evaluate(() => TD.ipc.getAppState())).host.allowHostCurtain, false);

    await p.click('#sw-allowHostCurtain');
    await p.locator('#sw-allowHostCurtain[aria-checked="true"]:not([aria-busy])').waitFor();
    await toast(p, '호스트 화면 가리기 허용 켜짐');
    assert.match(await text(p, '[data-row="allowHostCurtain"] .lbl-sub'), /^켜짐/);
    assert.equal(await p.evaluate(() => JSON.parse(localStorage.getItem('td.mock.prefs')).allowHostCurtain), true);
    assert.equal(await p.getAttribute('#sw-allowUacControl', 'aria-checked'), 'true', 'the UAC switch is untouched');

    // Survives a reload.
    await p.reload();
    await p.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    await hostSettings(p);
    assert.equal(await p.getAttribute('#sw-allowHostCurtain', 'aria-checked'), 'true');
    assert.equal((await p.evaluate(() => TD.ipc.getAppState())).host.allowHostCurtain, true);
    // A later, unrelated settings write keeps it.
    await p.evaluate(async () => { const prefs = await TD.ipc.getUiPreferences(); await TD.ipc.updateUiPreferences({ ...prefs, allowHostCurtain: false, closeToTray: !prefs.closeToTray }); });
    assert.equal(await p.evaluate(() => JSON.parse(localStorage.getItem('td.mock.prefs')).allowHostCurtain), true);

    // A viewer of this PC (loopback mock) is allowed to blank it now.
    const loop = await p.context().newPage();
    await loop.addInitScript(() => {});
    await loop.goto(origin + '/viewer.html?mock=1&sessionId=sess-display-loop&lang=ko&monitorId=1&monitors=1');
    await loop.waitForFunction(() => window.TD?.viewerState?.().canInput);
    assert.deepEqual((await state(loop)).curtain, { active: false, allowed: true, reason: null, busy: false });
    // Turning the setting off reaches the open viewer without reconnecting.
    await p.click('#sw-allowHostCurtain');
    await p.locator('#sw-allowHostCurtain[aria-checked="false"]:not([aria-busy])').waitFor();
    await loop.waitForFunction(() => TD.viewerState().curtain.allowed === false);
    assert.equal((await state(loop)).curtain.reason, 'disabledByHost');
    await loop.close();
  } finally { await p.context().close(); }

  // Needs administrator rights: the switch goes back and the row explains why.
  const denied = await launcher(browser, { query: '&curtainfail=admin' });
  try {
    await hostSettings(denied);
    await denied.click('#sw-allowHostCurtain');
    await denied.locator('[data-row="allowHostCurtain"] + .kv-err[role="alert"]').waitFor();
    assert.equal(await denied.getAttribute('#sw-allowHostCurtain', 'aria-checked'), 'false');
    assert.equal((await denied.evaluate(() => TD.ipc.getAppState())).host.allowHostCurtain, false);
    assert.notEqual(await denied.evaluate(() => JSON.parse(localStorage.getItem('td.mock.prefs')).allowHostCurtain), true);
  } finally { await denied.context().close(); }
}

async function curtain(browser) {
  // The host has not opted in.
  const off = await viewer(browser);
  try {
    assert.equal(await off.p.getAttribute('#b-curtain', 'data-item'), 'hostCurtain');
    assert.equal(await off.p.locator('#b-curtain .i-eye-off').count(), 1);
    assert.equal(await off.p.getAttribute('#b-curtain', 'aria-pressed'), 'false');
    assert.equal(await off.p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    assert.match(await off.p.getAttribute('#b-curtain', 'data-tip'), /호스트가 화면 가리기를 허용하지 않았습니다/);
    await off.p.click('#b-curtain', { force: true });
    await toast(off.p, '호스트가 화면 가리기를 허용하지 않았습니다');
    assert.deepEqual(await off.p.evaluate(() => TD.mock.curtainSets), []);
  } finally { await off.p.context().close(); }

  const { p, sid } = await viewer(browser, { params: '&hostCurtain=1' });
  const pressed = value => p.locator('#b-curtain[aria-pressed="' + value + '"]:not([aria-busy])').waitFor();
  const on = async () => { await toolbar(p); await p.click('#b-curtain'); await pressed(true); await clearToasts(p); };
  try {
    // On and off.
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), null);
    await p.click('#b-curtain');
    await pressed(true);
    await toast(p, '호스트 화면을 가렸습니다');
    assert.deepEqual(await p.evaluate(() => TD.mock.curtainSets), [{ sessionId: sid, enabled: true, active: true }]);
    assert.match(await p.getAttribute('#b-curtain', 'data-tip'), /가리는 중/);
    assert.equal((await state(p)).canInput, true, 'blanking the host monitor keeps remote control');
    await p.click('#b-curtain');
    await pressed(false);
    await toast(p, '호스트 화면 가리기를 해제했습니다');
    assert.deepEqual(await p.evaluate(() => TD.mock.curtainSets.at(-1)), { sessionId: sid, enabled: false, active: false });
    await new Promise(done => setTimeout(done, 600));
    assert.equal(await p.locator('.toasts .toast.warn').count(), 0, 'my own toggle is not reported as a dismissal');

    // The person at the host presses Ctrl+Alt+Shift+Esc.
    await on();
    await p.evaluate(() => TD.mock.simulateHostCurtain(null, false, 'localEscape'));
    await pressed(false);
    await toast(p, '호스트가 PC 앞에서 화면 가리기를 해제했습니다 (Ctrl+Alt+Shift+Esc)');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), null, 'it can be turned on again');

    // A secure desktop opens on the host.
    await on();
    await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
    await pressed(false);
    await toast(p, '보안 화면이 열려 호스트 화면 가리기가 해제되었습니다');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    assert.match(await p.getAttribute('#b-curtain', 'data-tip'), /보안 화면에서는 호스트 화면을 가릴 수 없습니다/);
    assert.equal(await p.evaluate(async sid => (await TD.ipc.setRemoteHostCurtain(sid, true)).reason, sid), 'secureDesktop');
    await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
    await p.locator('#b-curtain:not([aria-disabled])').waitFor();
    assert.equal(await p.getAttribute('#b-curtain', 'aria-pressed'), 'false', 'it does not come back by itself');

    // Switching to view-only lifts it.
    await p.waitForFunction(() => TD.viewerState().canInput);
    await on();
    await p.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: true }), sid);
    await pressed(false);
    await toast(p, '보기 전용으로 바뀌어 호스트 화면 가리기가 해제되었습니다');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    await p.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: false }), sid);
    await p.locator('#b-curtain:not([aria-disabled])').waitFor();

    // The host switches the permission off mid-session.
    await on();
    await p.evaluate(() => TD.mock.simulateHostCurtain(null, false, 'disabledByHost'));
    await pressed(false);
    await toast(p, '호스트가 화면 가리기 허용을 꺼서 해제되었습니다');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    assert.deepEqual((await state(p)).curtain, { active: false, allowed: false, reason: 'disabledByHost', busy: false });
  } finally { await p.context().close(); }

  // A host whose Windows cannot hide the curtain from capture, and one that predates the feature.
  const unsupported = await viewer(browser, { params: '&curtain=unsupported' });
  try {
    assert.equal(await unsupported.p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    assert.match(await unsupported.p.getAttribute('#b-curtain', 'data-tip'), /상대 PC의 Windows 버전에서는 화면 가리기를 지원하지 않습니다/);
  } finally { await unsupported.p.context().close(); }
  const legacy = await viewer(browser, { params: '&curtain=legacy' });
  try {
    assert.match(await legacy.p.getAttribute('#b-curtain', 'data-tip'), /상대 PC가 호스트 화면 가리기를 지원하지 않습니다/);
  } finally { await legacy.p.context().close(); }
}

/* ---------- Feature 3: the host pauses screen sharing ---------- */
async function privacyPause(browser) {
  const { p, sid } = await viewer(browser, { params: '&hostCurtain=1' });
  try {
    // A blanked host monitor and an unconfirmed resolution change are both in flight.
    await p.click('#b-curtain');
    await p.locator('#b-curtain[aria-pressed="true"]:not([aria-busy])').waitFor();
    await pickMode(p, '1280x720@60');
    await p.locator('#res-confirm').waitFor();
    await canvasWidth(p, 1280);
    await p.waitForFunction(() => TD.viewerState().canInput);
    assert.ok(await pixels(p) > 0, 'the remote desktop is drawn before the pause');
    await openModes(p);
    await clearToasts(p);
    await p.evaluate(() => { inputs.length = 0; });

    await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
    await p.locator('#card.privacy').waitFor();
    assert.equal(await text(p, '#card-title'), '호스트가 화면 공유를 일시 중지했습니다');
    assert.equal(await text(p, '#privacy-disc'), '연결 끊기');
    // Pixels are gone, on every pane.
    assert.equal(await pixels(p), 0);
    assert.equal(await p.locator('.pane:not(.waiting)').count(), 0);
    assert.equal(await p.locator('#stage.held').count(), 1);
    // Popover and banner are dismissed; the unconfirmed change was rolled back by the host.
    assert.equal(await p.locator('#res-pop').isHidden(), true);
    assert.equal(await p.locator('#res-confirm').isHidden(), true);
    let s = await state(p);
    assert.equal(s.privacyPaused, true);
    assert.equal(s.canInput, false);
    assert.equal(s.ended, false);
    assert.equal(s.reconnecting, false);
    assert.equal(s.displayMode.pending, null);
    // The host lifts its own curtain first, and says why.
    assert.deepEqual(s.curtain, { active: false, allowed: true, reason: null, busy: false });
    await toast(p, '호스트가 화면 공유를 일시 중지해 호스트 화면 가리기가 해제되었습니다');
    // Resolution and curtain are blocked, in the UI and on the wire.
    for (const id of ['#b-res', '#b-curtain']) {
      assert.equal(await p.getAttribute(id, 'aria-disabled'), 'true', id);
      assert.match(await p.getAttribute(id, 'data-tip'), /호스트가 화면 공유를 일시 중지한 동안에는 사용할 수 없습니다/);
    }
    assert.equal(await p.getAttribute('#b-curtain', 'aria-pressed'), 'false');
    assert.deepEqual(await p.evaluate(async sid => {
      const list = await TD.ipc.listRemoteDisplayModes(sid, 1);
      const set = await TD.ipc.setRemoteDisplayMode(sid, 1, 1280, 720, 60);
      const curtain = await TD.ipc.setRemoteHostCurtain(sid, true);
      const info = await TD.ipc.getSessionInfo(sid, null);
      return [list.ok, list.code, set.code, curtain.active, curtain.reason, info.state, info.privacyPaused, info.hostCurtainActive];
    }, sid), [false, 'privacyPaused', 'privacyPaused', false, 'privacyPaused', 'connected', true, false]);
    // Input never leaves this window, and no frame is drawn.
    const drawn = await p.evaluate(() => TD.viewerStats.framesDrawn);
    await p.mouse.move(640, 500);
    await p.mouse.down();
    await p.mouse.up();
    await p.keyboard.press('KeyA');
    await p.evaluate(() => TD.mock.simulateFrameReady(1));
    await new Promise(done => setTimeout(done, 700));
    assert.deepEqual(await p.evaluate(() => inputs), []);
    assert.equal(await p.evaluate(() => TD.viewerStats.framesDrawn), drawn);
    assert.equal(await pixels(p), 0);
    assert.match(await text(p, '#c-fps'), /일시 중지/);
    await noOverflow(p, 'privacy card', ['#card']);

    // Resume: the card goes away and the live picture and controls come back.
    await clearToasts(p);
    await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
    await p.waitForFunction(() => TD.viewerState().canInput && !TD.viewerState().privacyPaused);
    await toast(p, '호스트가 화면 공유를 다시 시작했습니다');
    await p.locator('#card').waitFor({ state: 'hidden' });
    assert.equal(await p.locator('#stage.held').count(), 0);
    assert.ok(await pixels(p) > 0, 'frames are drawn again');
    assert.ok(await p.evaluate(() => TD.viewerStats.framesDrawn) > drawn);
    await canvasWidth(p, 1920); // the rolled back resolution
    assert.deepEqual(await currentMode(p, sid), { width: 1920, height: 1080, refreshHz: 60 });
    for (const id of ['#b-res', '#b-curtain']) assert.equal(await p.getAttribute(id, 'aria-disabled'), null, id);
    assert.equal(await p.getAttribute('#b-curtain', 'aria-pressed'), 'false', 'the curtain stays lifted');
    await p.locator('canvas.rc').click({ position: { x: 300, y: 300 } });
    await p.waitForFunction(() => inputs.length > 0);

    // The session snapshot alone (a window opened during a pause) is enough.
    await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
    await p.locator('#card.privacy').waitFor();
    const late = await p.context().newPage();
    await late.goto(origin + '/viewer.html?mock=1&sessionId=' + sid + '&lang=ko&monitorId=1&monitors=1&hostCurtain=1');
    await late.locator('#card.privacy').waitFor();
    assert.equal((await state(late)).privacyPaused, true);
    assert.equal(await pixels(late), 0);
    await late.close();

    // [연결 끊기] on the card ends the session.
    await p.click('#privacy-disc');
    await p.waitForFunction(() => TD.viewerState().ended);
    assert.equal(await p.locator('#card.privacy').count(), 0);
    assert.notEqual(await p.evaluate(sid => TD.ipc.getSessionInfo(sid, null).then(info => info && info.state, () => 'gone'), sid), 'connected');
  } finally { await p.context().close(); }
}

/* ---------- Feature 4: launcher "connected to this PC" ---------- */
const rowState = (p, peer) => p.evaluate(peer => document.querySelector('.prow[data-peer="' + peer + '"] .state').textContent.trim(), peer);
const allStates = p => p.evaluate(() => Object.fromEntries(Array.from(document.querySelectorAll('.prow[data-peer]')).map(row => [row.dataset.peer, row.querySelector('.state').textContent.trim()])));
const HOST_PEER = 'rP5m2DCNTRL'; // PARENTS-PC: online, unlocked, no saved sign-in, so its idle 상태 cell is blank

async function hostLive(browser) {
  const p = await launcher(browser);
  try {
    // Idle: no strip, and the 상태 column carries no incoming badge.
    assert.equal(await p.locator('#host-live').isHidden(), true);
    assert.equal(await p.evaluate(() => TD.$('#host-live').parentElement.id + '>' + TD.$('#host-live').nextElementSibling.className), 'main>table');
    assert.equal(await p.getAttribute('#host-live', 'aria-live'), 'polite');
    const idle = await allStates(p);
    assert.ok(Object.keys(idle).length > 2);
    assert.equal(idle[HOST_PEER], '');
    assert.equal(await p.locator('.prow .state.host').count(), 0);

    // A PC connects to this one.
    const sid = await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-live').waitFor();
    await toast(p, 'PARENTS-PC이(가) 내 PC에 연결했습니다');
    assert.equal(await text(p, '#host-live .hl-label'), '내 PC에 연결 중');
    assert.equal(await text(p, '#host-live .hl-name'), 'PARENTS-PC');
    assert.equal(await text(p, '#host-live .hl-ip'), '100.115.60.33');
    assert.equal(await text(p, '#host-live-mode'), '원격 제어');
    assert.equal(await p.locator('#host-live .hl-dot.ok').count(), 1);
    assert.equal(await p.locator('#host-live-badges .bdg').count(), 0);
    assert.equal((await text(p, '#host-privacy-btn')).trim(), '화면 가리기');
    assert.equal(await p.getAttribute('#host-privacy-btn', 'aria-pressed'), 'false');
    assert.equal(await p.locator('#host-privacy-btn .i-eye-off').count(), 1);
    assert.equal((await text(p, '#host-disconnect-btn')).trim(), '연결 끊기');
    assert.equal(await p.locator('#host-disconnect-btn .i-disconnect').count(), 1);
    // The 상태 column: a badge on that PC's row only, and no outgoing session appears.
    assert.equal(await rowState(p, HOST_PEER), '내 PC 제어 중');
    assert.equal(await p.locator('.prow[data-peer="' + HOST_PEER + '"] .state.host.t-ok').count(), 1);
    assert.deepEqual(await allStates(p), { ...idle, [HOST_PEER]: '내 PC 제어 중' });
    let ls = await p.evaluate(() => TD.launcherState());
    assert.equal(ls.hostSession.sessionId, sid);
    assert.equal(ls.hostSession.isHost, true);
    assert.deepEqual(ls.rows.filter(row => row.phase === 'live' || row.sessionId), []);
    await noOverflow(p, 'host strip', ['#host-live', '.table']);

    // Hide my screen, and show it again.
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy])').waitFor();
    await toast(p, '상대에게 내 화면을 가렸습니다');
    assert.equal((await text(p, '#host-privacy-btn')).trim(), '다시 보이기');
    assert.equal(await p.locator('#host-privacy-btn .i-eye').count(), 1);
    assert.equal(await text(p, '#host-live-badges [data-badge="paused"]'), '화면 가림 중');
    assert.equal(await p.locator('#host-live.paused .hl-dot.warn').count(), 1);
    assert.equal(await rowState(p, HOST_PEER), '화면 가림 중');
    assert.equal(await p.locator('.prow[data-peer="' + HOST_PEER + '"] .state.host.t-warn').count(), 1);
    assert.equal((await p.evaluate(() => TD.launcherState())).hostSession.privacyPaused, true);
    assert.equal(await p.evaluate(() => document.activeElement.id), 'host-privacy-btn', 'focus stays on the button');
    await p.keyboard.press('Enter');
    await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();
    await toast(p, '상대에게 내 화면을 다시 보여 줍니다');
    assert.equal(await p.locator('#host-live-badges .bdg').count(), 0);
    assert.equal(await rowState(p, HOST_PEER), '내 PC 제어 중');

    // View-only, the remote curtain over this PC's monitor, and the reconnect grace period.
    await p.evaluate(peer => TD.mock.simulateHost(peer, { viewOnly: true }), HOST_PEER);
    await p.waitForFunction(() => TD.$('#host-live-mode').textContent === '보기 전용');
    assert.equal(await rowState(p, HOST_PEER), '내 PC 보는 중');
    assert.equal(await p.locator('.prow[data-peer="' + HOST_PEER + '"] .state.host.t-vio').count(), 1);
    await p.evaluate(peer => TD.mock.simulateHost(peer, { viewOnly: false }), HOST_PEER);
    await p.evaluate(sid => TD.mock.simulateHostCurtain(sid, true), sid);
    await p.locator('#host-live-badges [data-badge="curtain"]').waitFor();
    assert.equal(await text(p, '#host-live-badges [data-badge="curtain"]'), '내 화면 가려짐');
    // Hiding my screen takes the remote curtain down first, so I can see my own monitor.
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy])').waitFor();
    assert.deepEqual(await p.evaluate(() => TD.$$('#host-live-badges .bdg').map(b => b.dataset.badge)), ['paused']);
    assert.equal((await p.evaluate(() => TD.launcherState())).hostSession.hostCurtainActive, false);
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'reconnecting' }), HOST_PEER);
    await p.locator('#host-live-badges [data-badge="reconnecting"]').waitFor();
    assert.equal(await text(p, '#host-live-badges [data-badge="reconnecting"]'), '재연결 중');
    assert.equal(await rowState(p, HOST_PEER), '재연결 대기');
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'connected' }), HOST_PEER);
    await p.waitForFunction(() => !TD.$('#host-live-badges .bdg'));
    // A backend that does not send isHost yet is still recognised by its session.
    await p.evaluate(peer => TD.mock.simulateHost(peer, { legacy: true, viewOnly: true }), HOST_PEER);
    await p.waitForFunction(() => TD.$('#host-live-mode').textContent === '보기 전용');
    assert.deepEqual((await p.evaluate(() => TD.launcherState())).rows.filter(row => row.phase === 'live'), []);
    await p.evaluate(peer => TD.mock.simulateHost(peer, { viewOnly: false }), HOST_PEER);

    // The command palette offers the same two actions.
    await p.keyboard.press('Control+K');
    await p.keyboard.type('내 화면 가리기');
    await p.keyboard.press('Enter');
    await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy])').waitFor();
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();

    // Disconnect: the strip and the badge go away, other rows never changed.
    await clearToasts(p);
    await p.click('#host-disconnect-btn');
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    await toast(p, 'PARENTS-PC 연결을 끊었습니다');
    assert.equal(await p.evaluate(() => TD.mock.hostDisconnects), 1);
    assert.deepEqual(await allStates(p), idle);
    ls = await p.evaluate(() => TD.launcherState());
    assert.equal(ls.hostSession, null);
    assert.equal((await p.evaluate(() => TD.ipc.getAppState())).hostSession, null);
    assert.equal(await p.locator('.toasts .toast').count(), 1, 'one toast for my own disconnect');

    // The other side ends the session.
    await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-live').waitFor();
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'disconnected' }), HOST_PEER);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    await toast(p, 'PARENTS-PC 연결이 끝났습니다');
    assert.deepEqual(await allStates(p), idle);
    assert.equal(await p.evaluate(() => TD.ipc.disconnectHostSession()), false);
    assert.equal(await p.evaluate(() => TD.ipc.setHostPrivacyPaused(true)), null);

    // An alias is what the strip shows.
    await p.evaluate(async peer => { await TD.ipc.setPeerAlias(peer, '서재 노트북'); }, HOST_PEER).catch(() => {});
    await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-live').waitFor();
    const alias = await p.evaluate(peer => TD.ipc.getUiPreferences().then(prefs => (prefs.peerAliases || {})[peer] || null), HOST_PEER);
    if (alias) await p.waitForFunction(alias => TD.$('#host-live .hl-name').textContent === alias, alias);
  } finally { await p.context().close(); }

  // The service refuses the pause: the button goes back and says so.
  const failing = await launcher(browser, { query: '&privacyfail=1' });
  try {
    await failing.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await failing.click('#host-privacy-btn');
    await toast(failing, '화면 가리기를 바꾸지 못했습니다');
    await failing.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy]):enabled').waitFor();
    assert.equal(await failing.locator('#host-live-badges .bdg').count(), 0);
  } finally { await failing.context().close(); }
}

/* ---------- 4 locales x light / dark ---------- */
async function locales(browser) {
  const expected = {
    ko: ['내 PC에 연결 중', '화면 가리기', '연결 끊기', '원격 해상도', '호스트가 화면 공유를 일시 중지했습니다'],
    en: ['Connected to this PC', 'Hide screen', 'Disconnect', 'Remote resolution', 'The host paused screen sharing'],
    zh: ['正在连接到本机', '隐藏屏幕', '断开连接', '远程分辨率', '主机已暂停屏幕共享'],
    ja: ['このPCに接続中', '画面を隠す', '切断', 'リモート解像度', 'ホストが画面共有を一時停止しました'],
  };
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    for (const theme of ['dark', 'light']) {
      const tag = language + '-' + theme;
      // Launcher: strip in every state, the 상태 badges, and the settings row.
      const p = await launcher(browser, { language, theme });
      try {
        assert.equal(await p.evaluate(() => document.documentElement.dataset.theme), theme, tag);
        const sid = await p.evaluate(() => TD.mock.simulateHost());
        await p.locator('#host-live').waitFor();
        assert.equal(await text(p, '#host-live .hl-label'), expected[language][0], tag);
        assert.equal((await text(p, '#host-privacy-btn')).trim(), expected[language][1], tag);
        assert.equal((await text(p, '#host-disconnect-btn')).trim(), expected[language][2], tag);
        for (const [width, height] of [[960, 640], [640, 520], [480, 480]]) {
          await p.setViewportSize({ width, height });
          await p.evaluate(sid => { TD.mock.simulateHost(null, { viewOnly: false, state: 'connected' }); TD.mock.simulateHostCurtain(sid, true); }, sid);
          await p.locator('#host-live-badges [data-badge="curtain"]').waitFor();
          await noOverflow(p, tag + ' launcher curtain ' + width, ['#host-live', '#host-live .hl-acts', '.table']);
          await p.click('#host-privacy-btn');
          await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy])').waitFor();
          await p.evaluate(() => TD.mock.simulateHost(null, { viewOnly: true, state: 'reconnecting' }));
          await p.locator('#host-live-badges [data-badge="reconnecting"]').waitFor();
          await noOverflow(p, tag + ' launcher paused ' + width, ['#host-live', '#host-live .hl-acts', '.table']);
          assert.ok(await p.evaluate(() => { const a = TD.$('#host-live').getBoundingClientRect(), b = TD.$('#host-disconnect-btn').getBoundingClientRect(); return b.right <= a.right + 1 && b.bottom <= a.bottom + 1 && b.width >= 40; }), tag + ' buttons inside the strip at ' + width);
          await p.evaluate(() => TD.mock.simulateHost(null, { viewOnly: false, state: 'connected' }));
          await p.click('#host-privacy-btn');
          await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();
        }
        await p.setViewportSize({ width: 960, height: 640 });
        await hostSettings(p);
        await p.click('#sw-allowHostCurtain');
        await p.locator('#sw-allowHostCurtain[aria-checked="true"]:not([aria-busy])').waitFor();
        await noOverflow(p, tag + ' settings', ['#settings-panel', '#settings-panel [data-row="allowHostCurtain"]']);
        await p.keyboard.press('Escape');
        await p.click('#host-disconnect-btn');
        await p.locator('#host-live').waitFor({ state: 'hidden' });
        assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], tag + ' launcher');
        assert.equal(await p.evaluate(() => TD.i18n.missing.length), 0, tag + ' launcher');
      } finally { await p.context().close(); }

      // Viewer: popover, banner, curtain notices, privacy card, block reasons.
      const [width, height] = theme === 'dark' ? [1280, 800] : [720, 480];
      const v = await viewer(browser, { language, theme, width, height, params: '&hostCurtain=1' });
      try {
        const q = v.p;
        assert.equal(await q.getAttribute('#b-res', 'aria-label'), expected[language][3], tag);
        await openModes(q);
        await noOverflow(q, tag + ' resolution popover', ['#res-pop', '#tb']);
        assert.ok(await q.evaluate(() => { const r = TD.$('#res-pop').getBoundingClientRect(); return r.top >= 0 && r.bottom <= innerHeight + 1; }), tag + ' popover fits the window');
        await q.click('#res-list .res-mode[data-v="1280x720@60"]');
        await q.locator('#res-confirm').waitFor();
        await noOverflow(q, tag + ' confirm banner', ['#res-confirm', '#res-confirm .rc-acts']);
        await openModes(q);
        await q.click('#res-restore');
        await q.locator('#res-confirm').waitFor({ state: 'hidden' });
        await closeModes(q);
        await toolbar(q);
        await q.click('#b-curtain');
        await q.locator('#b-curtain[aria-pressed="true"]:not([aria-busy])').waitFor();
        for (const reason of ['localEscape', 'secureDesktop', 'privacyPaused', 'unsupportedOs', 'disabledByHost', 'viewOnly', 'applyFailed', null]) {
          await q.evaluate(reason => { TD.mock.simulateHostCurtain(null, true); TD.mock.simulateHostCurtain(null, false, reason); }, reason);
        }
        await q.evaluate(() => TD.mock.simulateHostCurtain(null, false, 'localEscape'));
        await q.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: true }), v.sid);
        await q.locator('#b-res[aria-disabled="true"]').waitFor();
        await q.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: false }), v.sid);
        await q.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
        await q.locator('#b-res[aria-disabled="true"]').waitFor();
        await q.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
        await q.locator('#b-res:not([aria-disabled])').waitFor();
        await q.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
        await q.locator('#card.privacy').waitFor();
        assert.equal(await text(q, '#card-title'), expected[language][4], tag);
        await noOverflow(q, tag + ' privacy card', ['#card', '#card-actions']);
        await q.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
        await q.waitForFunction(() => TD.viewerState().canInput);
        await q.click('#b-custom');
        await q.locator('#cpop .cp-host[data-item="hostCurtain"]').waitFor();
        assert.equal(await q.locator('#cpop .cp-visibility').count(), await q.locator('#tb [data-item]').count(), tag);
        await noOverflow(q, tag + ' toolbar editor', ['#cpop', '#tb']);
        assert.deepEqual(await q.evaluate(() => TD.i18n.missing), [], tag + ' viewer');
        assert.equal(await q.evaluate(() => TD.i18n.missing.length), 0, tag + ' viewer');
      } finally { await v.p.context().close(); }
    }
  }
}

(async () => {
  const browser = await launch();
  try {
    await matchScoring(browser);
    await resolution(browser);
    await confirmTimeout(browser);
    await curtainSetting(browser);
    await curtain(browser);
    await privacyPause(browser);
    await hostLive(browser);
    await locales(browser);
    assert.deepEqual(errors, []);
    console.log('Display and privacy passed: mode list, match viewer, 15 s keep / revert / timeout, restore, blocked states; ' +
      'host curtain setting, toggle and dismissal notices; host pause card with cleared panes and blocked input; ' +
      'launcher host strip, status badges, privacy and disconnect buttons; 4 locales x light / dark with no missing keys or overflow.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

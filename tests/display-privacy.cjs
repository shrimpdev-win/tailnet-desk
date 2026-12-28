// Run with node tests/display-privacy.cjs. Exercises the v1.1 UI against the mock backend:
// remote resolution (one clean "width × height" line per size, match, 15 s confirm / revert / timeout,
// a confirm bar that survives a transient refusal, restore), host monitor blanking, the host's
// screen-sharing pause, the launcher's "connected to this PC" strip, and hiding PCs from the launcher
// list (row menu, bulk-hide offline, undo, the quiet footer, the all-hidden prompt), in 4 locales.
'use strict';
const assert = require('node:assert/strict');
const { origin, launch, context, until, chosen, reconnecting, reconnected, becomes } = require('./browser-support.cjs');

const errors = [];
const TOOLBAR = ['scale', 'magnet', 'viewOnly', 'keyframe', 'sas']; // keeps both new buttons on the toolbar
let session = 0;

/* ---------- helpers ---------- */
async function toast(p, text) {
  await p.waitForFunction(text => [...document.querySelectorAll('.toasts .toast')].some(el => el.textContent.includes(text)), text);
}
const clearToasts = p => p.evaluate(() => document.querySelectorAll('.toasts .toast').forEach(el => el.remove()));
const toasts = p => p.evaluate(() => [...document.querySelectorAll('.toasts .toast .toast-message')].map(el => el.textContent));
/* No refresh rate anywhere a person can read it: text, tooltips and labels of the given surfaces, and every toast. */
async function noHz(p, label, selectors = ['#res-pop', '#res-confirm', '.toasts']) {
  const seen = await p.evaluate(selectors => selectors.flatMap(selector => [...document.querySelectorAll(selector)].flatMap(root =>
    [root, ...root.querySelectorAll('*')].flatMap(el => [el.children.length ? '' : el.textContent, el.dataset.tip || '', el.getAttribute('aria-label') || '']))).join('\n'), selectors);
  assert.doesNotMatch(seen, /\d\s*Hz/i, label);
}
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
async function launcher(browser, { query = '', language = 'ko', theme = 'dark', width = 960, height = 640, clock = false } = {}) {
  const ctx = await context(browser, errors, { viewport: { width, height }, colorScheme: theme });
  const p = await ctx.newPage();
  if (clock) await p.clock.install();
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
    assert.equal(await p.locator('#b-res .i-resolution').count(), 1);
    assert.equal(await p.getAttribute('#b-res', 'aria-disabled'), null);
    await openModes(p);
    assert.equal(await p.getAttribute('#b-res', 'aria-expanded'), 'true');
    const listed = await p.evaluate(() => TD.$$('#res-list .res-mode').map(b => b.firstElementChild.textContent));
    const modes = (await state(p)).displayMode.modes;
    assert.equal(await p.evaluate(() => TD.mock.modeLists), 1);
    assert.ok(modes.length >= 8 && modes.length <= 64, 'mode count ' + modes.length);
    // One clean "width × height" line per size: no refresh rate, no duplicates.
    assert.deepEqual(listed, modes.map(m => m.width + ' × ' + m.height));
    assert.equal(listed[0], '1920 × 1080');
    assert.equal(new Set(listed).size, listed.length, 'every size is listed once');
    assert.deepEqual(modes.map(m => m.width * m.height), modes.map(m => m.width * m.height).sort((a, b) => b - a));
    assert.equal(await text(p, '#res-now'), '1920 × 1080');
    await noHz(p, 'resolution popover');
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
    assert.match(await text(p, '#res-confirm-sub'), /^1280 × 800 · 15초 안에/);
    await noHz(p, 'confirm banner');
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
    // Its tooltip names the original size once the refreshed list has arrived.
    await p.waitForFunction(() => TD.viewerState().displayMode.original && !TD.viewerState().displayMode.loading);
    assert.equal(await p.getAttribute('#res-restore', 'data-tip'), '연결하기 전 해상도로 되돌립니다\n1920 × 1080');
    await noHz(p, 'locked popover');
    await closeModes(p);

    // Keep.
    await clearToasts(p);
    await p.click('#res-keep');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '해상도를 유지합니다 · 1280 × 800');
    assert.deepEqual(await toasts(p), ['해상도를 유지합니다 · 1280 × 800']);
    assert.equal((await state(p)).displayMode.pending, null);
    assert.deepEqual(await currentMode(p, sid), { width: 1280, height: 800, refreshHz: 60 });
    await new Promise(done => setTimeout(done, 300));
    assert.equal(await p.locator('.toasts .toast').count(), 1, 'the echoed event adds no second toast');

    // Match again: already the best fit, so nothing is sent.
    await openModes(p);
    const sent = await p.evaluate(() => TD.mock.modeSets.length);
    await p.click('#res-match');
    await toast(p, '이미 내 화면에 가장 잘 맞는 해상도입니다 · 1280 × 800');
    assert.equal(await p.evaluate(() => TD.mock.modeSets.length), sent);
    assert.equal(await p.locator('#res-confirm').isHidden(), true);
    assert.equal(await text(p, '#res-list .res-mode[aria-current="true"] .res-tag'), '현재');
    assert.equal(await text(p, '#res-list .res-mode[data-v="1920x1080@60"] .res-tag'), '원본');
    // Picking the current size again sends nothing either.
    await clearToasts(p);
    await p.click('#res-list .res-mode[aria-current="true"]');
    await toast(p, '이미 이 해상도입니다 · 1280 × 800');
    assert.equal(await p.evaluate(() => TD.mock.modeSets.length), sent);
    await noHz(p, 'popover after a change');

    // Manual revert.
    await clearToasts(p);
    await pickMode(p, '1600x900@60');
    await p.locator('#res-confirm').waitFor();
    await canvasWidth(p, 1600);
    await p.click('#res-revert');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '이전 해상도로 되돌렸습니다 · 1280 × 800');
    assert.deepEqual(await toasts(p), ['이전 해상도로 되돌렸습니다 · 1280 × 800']);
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
    await toast(p, '원본 해상도로 복원했습니다 · 1920 × 1080');
    assert.deepEqual(await toasts(p), ['원본 해상도로 복원했습니다 · 1920 × 1080']);
    await p.locator('#res-restore').waitFor({ state: 'detached' });
    assert.equal(await text(p, '#res-now'), '1920 × 1080');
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

/* A host that still lists every refresh rate (older builds): the viewer folds the list to one line per size. */
async function uniqueSizes(browser) {
  const { p, sid } = await viewer(browser, { params: '&rawmodes=1' });
  try {
    // The pure rule: the current mode, else the original, else 60 Hz, else the lowest rate above 60, else the highest below.
    assert.deepEqual(await p.evaluate(() => {
      const m = (width, height, refreshHz) => ({ width, height, refreshHz });
      const { unique, text } = TD.viewerDisplay;
      return [
        unique([m(1920, 1080, 300), m(1920, 1080, 240), m(1920, 1080, 60), m(1280, 720, 240), m(1280, 720, 75), m(1280, 720, 120),
          m(1024, 768, 30), m(1024, 768, 50), m(800, 600, 144), { width: 'x' }, m(0, 0, 60)], m(1920, 1080, 240), null),
        unique([m(2560, 1440, 60), m(2560, 1440, 144), m(1920, 1080, 75), m(1920, 1080, 60)], m(1920, 1080, 75), m(2560, 1440, 144)),
        unique(null, null, null),
        text(m(1920, 1080, 300)),
      ];
    }), [
      [{ width: 1920, height: 1080, refreshHz: 240 }, { width: 1280, height: 720, refreshHz: 75 }, { width: 1024, height: 768, refreshHz: 50 }, { width: 800, height: 600, refreshHz: 144 }],
      [{ width: 2560, height: 1440, refreshHz: 144 }, { width: 1920, height: 1080, refreshHz: 75 }],
      [],
      '1920 × 1080',
    ]);

    // The wire list repeats sizes; the popover does not, and never names a rate.
    const wire = await p.evaluate(async sid => (await TD.ipc.listRemoteDisplayModes(sid, 1)).modes, sid);
    const sizes = [...new Set(wire.map(m => m.width + ' × ' + m.height))];
    assert.ok(wire.length > sizes.length + 5, 'the mock host repeats sizes: ' + wire.length + ' modes for ' + sizes.length + ' sizes');
    assert.ok(wire.some(m => m.refreshHz === 144) && wire.some(m => m.refreshHz === 75));
    await openModes(p);
    assert.deepEqual(await p.evaluate(() => TD.$$('#res-list .res-mode').map(b => b.firstElementChild.textContent)), sizes);
    assert.deepEqual((await state(p)).displayMode.modes.map(m => m.refreshHz), sizes.map(() => 60), '60 Hz is chosen for every size');
    await noHz(p, 'folded popover');

    // The rate still travels to the host, out of sight.
    await p.click('#res-list .res-mode[data-v="1280x720@60"]');
    await p.locator('#res-confirm').waitFor();
    assert.deepEqual(await p.evaluate(() => TD.mock.modeSets.at(-1)), { sessionId: sid, monitorId: 1, width: 1280, height: 720, refreshHz: 60 });
    assert.match(await text(p, '#res-confirm-sub'), /^1280 × 720 · 15초 안에/);
    await p.click('#res-keep');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });

    // Same size at another rate (set behind the UI's back): still the one "현재" line, and picking it sends nothing.
    assert.equal(await p.evaluate(async sid => {
      await TD.ipc.revertRemoteDisplayMode(sid, 1, 'none', true);
      const set = await TD.ipc.setRemoteDisplayMode(sid, 1, 1920, 1080, 144);
      return (await TD.ipc.confirmRemoteDisplayMode(sid, 1, set.requestId)).ok;
    }, sid), true);
    assert.deepEqual(await currentMode(p, sid), { width: 1920, height: 1080, refreshHz: 144 });
    await closeModes(p);
    await openModes(p);
    await p.locator('#res-list .res-mode[aria-current="true"][data-v="1920x1080@144"]').waitFor();
    assert.equal(await text(p, '#res-now'), '1920 × 1080');
    assert.equal(await p.locator('#res-list .res-mode[aria-current="true"]').count(), 1);
    assert.equal(await p.locator('#res-list .res-mode[data-v^="1920x1080@"]').count(), 1);
    assert.equal(await text(p, '#res-list .res-mode[aria-current="true"] .res-tag'), '현재');
    const sent = await p.evaluate(() => TD.mock.modeSets.length);
    await clearToasts(p);
    await p.click('#res-list .res-mode[aria-current="true"]');
    await toast(p, '이미 이 해상도입니다 · 1920 × 1080');
    assert.equal(await p.evaluate(() => TD.mock.modeSets.length), sent);
    await p.click('#res-match'); // 1280x800 window: the exact size exists, so this one does change
    await p.locator('#res-confirm').waitFor();
    assert.deepEqual(await p.evaluate(() => TD.mock.modeSets.at(-1)), { sessionId: sid, monitorId: 1, width: 1280, height: 800, refreshHz: 60 });
    assert.equal(await p.evaluate(() => TD.mock.modeSets.length), sent + 1);
    await noHz(p, 'folded popover, confirm banner and toasts');
  } finally { await p.context().close(); }
}

/* [유지] / [되돌리기] refused for a moment: the bar stays so the answer can be given again before the 15 s run out. */
async function confirmRetry(browser) {
  const { p, sid } = await viewer(browser);
  const bar = () => p.evaluate(() => ({
    hidden: TD.$('#res-confirm').hidden, busy: TD.$('#res-confirm').classList.contains('busy'),
    keep: !!TD.$('#res-keep') && !TD.$('#res-keep').disabled, revert: !!TD.$('#res-revert') && !TD.$('#res-revert').disabled,
    focus: document.activeElement.id, request: TD.viewerState().displayMode.pending && TD.viewerState().displayMode.pending.requestId,
  }));
  try {
    await pickMode(p, '1280x720@60');
    await p.locator('#res-confirm').waitFor();
    await canvasWidth(p, 1280);
    const request = (await bar()).request;
    assert.ok(request);

    // [유지] by keyboard while the host refuses with a known reason.
    await clearToasts(p);
    await p.evaluate(() => { TD.mock.confirmFail = 'secureDesktop'; });
    await p.focus('#res-keep');
    await p.keyboard.press('Enter');
    await toast(p, '보안 화면에서는 해상도를 바꿀 수 없습니다');
    assert.deepEqual(await bar(), { hidden: false, busy: false, keep: true, revert: true, focus: 'res-keep', request });
    assert.equal(await p.locator('.toasts .toast.warn').count(), 1);
    assert.deepEqual(await currentMode(p, sid), { width: 1280, height: 720, refreshHz: 60 }, 'the host changed nothing');
    await canvasWidth(p, 1280);
    await new Promise(done => setTimeout(done, 300));
    assert.deepEqual(await bar(), { hidden: false, busy: false, keep: true, revert: true, focus: 'res-keep', request }, 'the echoed event does not close it');
    assert.equal(await p.locator('.toasts .toast').count(), 1, 'and adds no second toast');

    // [되돌리기] (Esc) refused with a code this build does not know.
    await clearToasts(p);
    await p.evaluate(() => { TD.mock.confirmFail = 'hostBusy'; });
    await p.keyboard.press('Escape');
    await toast(p, '해상도를 되돌리지 못했습니다');
    assert.deepEqual(await bar(), { hidden: false, busy: false, keep: true, revert: true, focus: 'res-keep', request });
    assert.deepEqual(await currentMode(p, sid), { width: 1280, height: 720, refreshHz: 60 });
    // The countdown never stopped, and the popover still treats the change as pending.
    const before = Number.parseInt(await text(p, '#res-count'), 10);
    await p.waitForFunction(before => Number.parseInt(TD.$('#res-count').textContent, 10) < before, before);
    await openModes(p);
    assert.equal(await p.locator('#res-lock').count(), 1);
    assert.equal(await p.locator('#res-list .res-mode:enabled, #res-match:enabled').count(), 0);
    await closeModes(p);

    // The retry goes through.
    await clearToasts(p);
    await p.evaluate(() => { TD.mock.confirmFail = null; });
    await p.click('#res-keep');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '해상도를 유지합니다 · 1280 × 720');
    assert.equal((await state(p)).displayMode.pending, null);
    assert.deepEqual(await currentMode(p, sid), { width: 1280, height: 720, refreshHz: 60 });

    // A refused [되돌리기] can be retried the same way.
    await pickMode(p, '1600x900@60');
    await p.locator('#res-confirm').waitFor();
    await canvasWidth(p, 1600);
    await clearToasts(p);
    await p.evaluate(() => { TD.mock.confirmFail = 'secureDesktop'; });
    await p.click('#res-revert');
    await toast(p, '보안 화면에서는 해상도를 바꿀 수 없습니다');
    assert.equal((await bar()).hidden, false);
    assert.equal((await bar()).revert, true);
    await p.evaluate(() => { TD.mock.confirmFail = null; });
    await clearToasts(p);
    await p.click('#res-revert');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });
    await toast(p, '이전 해상도로 되돌렸습니다 · 1280 × 720');
    await canvasWidth(p, 1280);

    // The two final answers still close the bar: the monitor is gone, or the host already rolled back.
    for (const [code, message] of [['unknownMonitor', '원격 PC에서 이 모니터를 찾을 수 없습니다'], ['confirmTimeout', '확인하지 않아 이전 해상도로 되돌렸습니다']]) {
      await pickMode(p, '1366x768@60');
      await p.locator('#res-confirm').waitFor();
      const pending = (await bar()).request;
      await clearToasts(p);
      await p.evaluate(code => { TD.mock.confirmFail = code; }, code);
      await p.click('#res-keep');
      await p.locator('#res-confirm').waitFor({ state: 'hidden' });
      await toast(p, message);
      assert.equal((await state(p)).displayMode.pending, null, code);
      // Put the mock host back where the viewer believes it is.
      await p.evaluate(async ([sid, pending]) => { TD.mock.confirmFail = null; await TD.ipc.revertRemoteDisplayMode(sid, 1, pending, false); }, [sid, pending]);
      await canvasWidth(p, 1280);
    }
    await noHz(p, 'retry toasts');
  } finally { await p.context().close(); }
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

/* [유지] was pressed in time but the answer is slow: the viewer must not say that the old resolution is back. */
async function confirmAnswersLate(browser) {
  const { p, sid } = await viewer(browser);
  const lapsed = '이전 해상도로 되돌렸는지 확인하지 못했습니다 · 원격 해상도 메뉴에서 현재 해상도를 확인하세요', kept = '해상도를 유지합니다 · ';
  try {
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'confirm_remote_display_mode' && window.answer === 'timeout') throw 'Display request timed out';
        const result = await invoke(cmd, args);
        if (cmd === 'set_remote_display_mode') return { ...result, confirmSecs: 1 }; // the host still waits 15 s
        if (cmd === 'confirm_remote_display_mode' && window.answer === 'late') await new Promise(done => { window.release = done; });
        return result;
      };
      window.host = invoke;
      window.answer = 'late';
    });
    await pickMode(p, '1280x720@60');
    await p.locator('#res-confirm').waitFor();
    await clearToasts(p);
    await p.click('#res-keep');
    await p.waitForFunction(() => window.release);
    await p.waitForTimeout(5600); // the last second and the 4 s of grace after it
    assert.deepEqual(await toasts(p), []);
    assert.equal(await p.locator('#res-confirm').isVisible(), true);
    await p.evaluate(() => release());
    await toast(p, kept + '1280 × 720');
    await p.locator('#res-confirm').waitFor({ state: 'hidden' });

    // Even the request gave up. The host's answer still arrives as an event and corrects what was said.
    await p.evaluate(() => { answer = 'timeout'; });
    await clearToasts(p);
    await pickMode(p, '1600x900@60');
    await p.locator('#res-confirm').waitFor();
    const requestId = (await state(p)).displayMode.pending.requestId;
    await p.click('#res-keep');
    await toast(p, lapsed);
    await p.evaluate(([sessionId, requestId]) => host('confirm_remote_display_mode', { sessionId, monitorId: 1, requestId }), [sid, requestId]);
    await toast(p, kept + '1600 × 900');
  } finally { await p.context().close(); }
}

// The host tries to go back when nobody answers. When that fails, or no word of it comes, it is not called done.
async function failedRollbackIsReported(browser) {
  const failed = '이전 해상도로 되돌리지 못했습니다 · 원격 해상도 메뉴에서 [원본 해상도 복원]을 누르세요';
  const unknown = '이전 해상도로 되돌렸는지 확인하지 못했습니다 · 원격 해상도 메뉴에서 현재 해상도를 확인하세요';
  const reverted = '확인하지 않아 이전 해상도로 되돌렸습니다';
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const { p } = await viewer(browser, { language: lang });
    try {
      await p.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          const result = await invoke(cmd, args);
          return cmd === 'set_remote_display_mode' ? { ...result, confirmSecs: 2 } : result; // the mock host still waits 15 s
        };
        // What the host reports by itself, without a request of this window.
        const own = (requestId, restoreOriginal) => invoke('revert_remote_display_mode', { sessionId: TD.params().get('sessionId'), monitorId: 1, requestId, restoreOriginal });
        window.hostFails = (requestId) => { TD.mock.confirmFail = 'applyFailed'; return own(requestId, false); };
        window.hostReverts = (requestId) => { TD.mock.confirmFail = null; return own(requestId, true); };
      });
      const text = (s) => p.evaluate((x) => TD.t(x), s);
      const start = async (mode) => {
        await pickMode(p, mode);
        await p.locator('#res-confirm').waitFor();
        await clearToasts(p);
        return (await state(p)).displayMode.pending.requestId;
      };
      const settle = async (requestId) => {
        await p.locator('#res-confirm').waitFor({ state: 'hidden' });
        await p.evaluate((x) => hostReverts(x), requestId);
        await p.waitForTimeout(100);
      };
      // Just before this window's own clock runs out.
      let id = await start('1280x720@60');
      await p.evaluate((x) => hostFails(x), id);
      await toast(p, await text(failed));
      assert.deepEqual(await toasts(p), [await text(failed)]);
      await settle(id);
      if (lang === 'ko') {
        // After it, with the same content as the refusal the user already got from [되돌리기].
        id = await start('1600x900@60');
        await p.evaluate(() => { TD.mock.confirmFail = 'applyFailed'; });
        await p.click('#res-revert');
        await toast(p, '원격 PC가 해상도를 적용하지 못했습니다');
        await p.waitForFunction(() => document.querySelector('#res-confirm-sub')?.textContent === '이전 해상도로 되돌리는 중…');
        await clearToasts(p);
        await p.evaluate((x) => hostFails(x), id);
        await toast(p, failed);
        await settle(id);
        // No word at all: unknown. What the host says later replaces it.
        id = await start('1280x720@60');
        await toast(p, unknown);
        await p.evaluate((x) => hostFails(x), id);
        await toast(p, failed);
        await settle(id);
        id = await start('1600x900@60');
        await toast(p, unknown);
        await p.evaluate((x) => hostReverts(x), id);
        await toast(p, reverted);
      }
      await text(unknown);
      assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], lang);
    } finally { await p.context().close(); }
  }
}

/* ---------- Feature 2: host monitor blanking ---------- */
async function curtainSetting(browser) {
  const p = await launcher(browser, { query: '&prelogin=1&tsunattended=enabled' });
  try {
    // A console user may edit only this permission on an admin-scoped host.
    await p.evaluate(() => TD.ipc.setAllowHevc(true));
    const checkPermissions = async () => {
      const host = await p.evaluate(async () => (await TD.ipc.getAppState()).host);
      assert.equal(host.settingsScope, 'admin');
      assert.equal(host.preLoginAccessEnabled, true);
      assert.equal(host.unattendedPinConfigured, true);
      assert.equal(host.enabled, true);
      assert.equal(host.allowHevc, true);
      assert.equal(host.allowUacControl, true);
    };
    await checkPermissions();
    // Off by default, placed after the UAC row.
    await hostSettings(p);
    assert.equal(await p.getAttribute('#sw-allowHostCurtain', 'aria-checked'), 'false');
    assert.equal(await p.evaluate(() => {
      const card = document.querySelector('[data-row="allowHostCurtain"]').closest('.set-card');
      const rows = Array.from(card.querySelectorAll('.kv')).map(row => row.dataset.row);
      return rows.includes('allowUacControl') && rows.indexOf('allowHostCurtain') > rows.indexOf('allowUacControl');
    }), true, 'allowHostCurtain comes after allowUacControl');
    assert.equal(await p.locator('[data-row="allowHostCurtain"] .lbl-sub').innerText(), '켜면 연결한 사람이 이 PC의 모니터를 검은 화면으로 가릴 수 있습니다 · 해제: Ctrl+Alt+Shift+Esc');
    assert.match(await p.getAttribute('[data-row="allowHostCurtain"] .lbl-t', 'data-tip'), /Ctrl\+Alt\+Shift\+Esc/);
    const curtainHeightOff = Math.round(await p.locator('[data-row="allowHostCurtain"]').evaluate(el => el.getBoundingClientRect().height));
    assert.equal((await p.evaluate(() => TD.ipc.getAppState())).host.allowHostCurtain, false);

    await p.click('#sw-allowHostCurtain');
    await p.locator('#sw-allowHostCurtain[aria-checked="true"]:not([aria-busy])').waitFor();
    await toast(p, '이 PC 모니터 가리기 허용 켜짐');
    assert.equal(await p.locator('[data-row="allowHostCurtain"] .lbl-sub').innerText(), '켜면 연결한 사람이 이 PC의 모니터를 검은 화면으로 가릴 수 있습니다 · 해제: Ctrl+Alt+Shift+Esc');
    const curtainHeightOn = Math.round(await p.locator('[data-row="allowHostCurtain"]').evaluate(el => el.getBoundingClientRect().height));
    assert.equal(curtainHeightOn, curtainHeightOff, 'allowHostCurtain row height must stay invariant when toggling ON/OFF');
    assert.equal(await p.evaluate(() => JSON.parse(localStorage.getItem('td.mock.prefs')).allowHostCurtain), true);
    assert.equal(await p.getAttribute('#sw-allowUacControl', 'aria-checked'), 'true', 'the UAC switch is untouched');
    await checkPermissions();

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
    await loop.evaluate(() => TD.ipc.setRemoteHostCurtain('sess-display-loop', true));
    await loop.waitForFunction(() => TD.viewerState().curtain.active);
    // Turning the setting off reaches the open viewer without reconnecting.
    await p.click('#sw-allowHostCurtain');
    await p.locator('#sw-allowHostCurtain[aria-checked="false"]:not([aria-busy])').waitFor();
    await loop.waitForFunction(() => TD.viewerState().curtain.allowed === false);
    assert.equal((await state(loop)).curtain.active, false);
    assert.equal((await state(loop)).curtain.reason, 'disabledByHost');
    await checkPermissions();
    await loop.close();
  } finally { await p.context().close(); }

  // The in-app host still saves its own opt-in when no service is installed.
  const local = await launcher(browser, { query: '&noservice=1' });
  try {
    await hostSettings(local);
    await local.click('#tab-system');
    assert.equal(await local.isDisabled('#sw-allowHevc'), true);
    await local.click('#tab-host');
    for (const enabled of [true, false]) {
      await local.click('#sw-allowHostCurtain');
      await local.locator('#sw-allowHostCurtain[aria-checked="' + enabled + '"]:not([aria-busy])').waitFor();
      assert.equal((await local.evaluate(() => TD.ipc.getUiPreferences())).allowHostCurtain, enabled);
      assert.equal((await local.evaluate(() => TD.ipc.getAppState())).host.allowHevc, false);
    }
  } finally { await local.context().close(); }

  // If an older service rejects the change, the switch reverts and explains why.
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
    assert.match(await off.p.getAttribute('#b-curtain', 'data-tip'), /상대 PC에서 모니터 가리기를 허용하지 않았습니다/);
    await off.p.click('#b-curtain', { force: true });
    await toast(off.p, '상대 PC에서 모니터 가리기를 허용하지 않았습니다');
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
    await toast(p, '상대 모니터를 가렸습니다');
    assert.deepEqual(await p.evaluate(() => TD.mock.curtainSets), [{ sessionId: sid, enabled: true, active: true }]);
    assert.match(await p.getAttribute('#b-curtain', 'data-tip'), /가리는 중/);
    assert.equal((await state(p)).canInput, true, 'blanking the host monitor keeps remote control');
    await p.click('#b-curtain');
    await pressed(false);
    await toast(p, '상대 모니터 가리기를 해제했습니다');
    assert.deepEqual(await p.evaluate(() => TD.mock.curtainSets.at(-1)), { sessionId: sid, enabled: false, active: false });
    await new Promise(done => setTimeout(done, 600));
    assert.equal(await p.locator('.toasts .toast.warn').count(), 0, 'my own toggle is not reported as a dismissal');

    // The person at the host presses Ctrl+Alt+Shift+Esc.
    await on();
    await p.evaluate(() => TD.mock.simulateHostCurtain(null, false, 'localEscape'));
    await pressed(false);
    await toast(p, '상대 PC 앞에서 모니터 가리기를 해제했습니다 (Ctrl+Alt+Shift+Esc)');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), null, 'it can be turned on again');

    // A secure desktop opens on the host.
    await on();
    await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
    await pressed(false);
    await toast(p, '보안 화면이 열려 상대 모니터 가리기가 해제되었습니다');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    assert.match(await p.getAttribute('#b-curtain', 'data-tip'), /보안 화면에서는 상대 모니터를 가릴 수 없습니다/);
    assert.equal(await p.evaluate(async sid => (await TD.ipc.setRemoteHostCurtain(sid, true)).reason, sid), 'secureDesktop');
    await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
    await p.locator('#b-curtain:not([aria-disabled])').waitFor();
    assert.equal(await p.getAttribute('#b-curtain', 'aria-pressed'), 'false', 'it does not come back by itself');

    // Switching to view-only lifts it.
    await p.waitForFunction(() => TD.viewerState().canInput);
    await on();
    await p.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: true }), sid);
    await pressed(false);
    await toast(p, '보기 전용으로 바뀌어 상대 모니터 가리기가 해제되었습니다');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    await p.evaluate(sid => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: false }), sid);
    await p.locator('#b-curtain:not([aria-disabled])').waitFor();

    // The host switches the permission off mid-session.
    await on();
    await p.evaluate(() => TD.mock.simulateHostCurtain(null, false, 'disabledByHost'));
    await pressed(false);
    await toast(p, '상대 PC에서 모니터 가리기 허용을 꺼서 해제되었습니다');
    assert.equal(await p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    assert.deepEqual((await state(p)).curtain, { active: false, allowed: false, reason: 'disabledByHost', busy: false });
  } finally { await p.context().close(); }

  // A host whose Windows cannot hide the curtain from capture, and one that predates the feature.
  const unsupported = await viewer(browser, { params: '&curtain=unsupported' });
  try {
    assert.equal(await unsupported.p.getAttribute('#b-curtain', 'aria-disabled'), 'true');
    assert.match(await unsupported.p.getAttribute('#b-curtain', 'data-tip'), /상대 PC의 Windows 버전에서는 모니터 가리기를 지원하지 않습니다/);
  } finally { await unsupported.p.context().close(); }
  const legacy = await viewer(browser, { params: '&curtain=legacy' });
  try {
    assert.match(await legacy.p.getAttribute('#b-curtain', 'data-tip'), /상대 PC가 모니터 가리기를 지원하지 않습니다/);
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
    assert.equal(await text(p, '#card-title'), '상대가 화면 공유를 일시 중지했습니다');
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
    await toast(p, '상대가 화면 공유를 일시 중지해 모니터 가리기가 해제되었습니다');
    // Resolution and curtain are blocked, in the UI and on the wire.
    for (const id of ['#b-res', '#b-curtain']) {
      assert.equal(await p.getAttribute(id, 'aria-disabled'), 'true', id);
      assert.match(await p.getAttribute(id, 'data-tip'), /상대가 화면 공유를 일시 중지한 동안에는 사용할 수 없습니다/);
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
    await toast(p, '상대가 화면 공유를 다시 시작했습니다');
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

/* The host applied the change, but by the time its answer is here the host has paused sharing or the connection is
 * dropping. Nobody can confirm it any more, so it must not be reported as done. */
async function unconfirmedChange(browser) {
  for (const cause of ['pause', 'reconnect', 'applyFailed']) {
    const { p, sid } = await viewer(browser);
    try {
      if (cause === 'applyFailed') await p.evaluate(code => { TD.mock.revertCode = code; }, cause);
      await p.evaluate(() => {
        const invoke = TD.mock.invoke, show = TD.toast;
        window.said = [];
        TD.toast = (message, ...rest) => { if (message.includes('해상도')) said.push(message); return show(message, ...rest); };
        TD.mock.invoke = async (cmd, args) => {
          const result = await invoke(cmd, args);
          if (cmd === 'set_remote_display_mode') await new Promise(done => { window.answer = done; });
          return result;
        };
      });
      await pickMode(p, '1280x720@60');
      await p.waitForFunction(() => window.answer);
      if (cause !== 'reconnect') await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
      else await reconnecting(p);
      if (cause !== 'reconnect') await p.waitForFunction(() => TD.viewerState().privacyPaused);
      await p.evaluate(() => answer());
      await p.waitForFunction(() => said.length);
      assert.deepEqual(await p.evaluate(() => said), ['해상도 변경을 확정하지 못했습니다 · 이전 해상도로 되돌아갈 수 있습니다',
        // The host's own word about it follows, with the real reason. A dropped connection brings none.
        ...(cause === 'pause' ? ['상대가 화면 공유를 일시 중지해 해상도 변경을 되돌렸습니다'] : []),
        ...(cause === 'applyFailed' ? ['이전 해상도로 되돌렸습니다 · 원격 PC가 해상도를 적용하지 못했습니다'] : [])], cause);
      assert.equal(await p.locator('#res-confirm').isHidden(), true, cause);
      if (cause !== 'reconnect') await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
      else await reconnected(p);
      await p.waitForFunction(() => TD.viewerState().canInput);
      assert.deepEqual(await currentMode(p, sid), { width: 1920, height: 1080, refreshHz: 60 }, cause);
      assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], cause);
    } finally { await p.context().close(); }
  }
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
    // The strip sits first in main, above the filter strip and the PC table.
    assert.deepEqual(await p.evaluate(() => Array.from(TD.$('#main').children).slice(0, 3).map(el => el.id || el.className)), ['host-live', 'filter-strip-host', 'table']);
    assert.equal(await p.getAttribute('#host-live', 'aria-live'), 'polite');
    const idle = await allStates(p);
    assert.ok(Object.keys(idle).length > 2);
    assert.equal(idle[HOST_PEER], '');
    assert.equal(await p.locator('.prow .state.host').count(), 0);

    // A PC connects to this one.
    const sid = await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-live').waitFor();
    await toast(p, 'PARENTS-PC에서 내 PC에 연결했습니다');
    assert.equal(await text(p, '#host-live .hl-label'), '내 PC에 연결 중');
    assert.equal(await text(p, '#host-live .hl-name'), 'PARENTS-PC');
    assert.equal(await text(p, '#host-live .hl-ip'), '100.115.60.33');
    assert.equal(await text(p, '#host-live-mode'), '원격 제어');
    assert.equal(await p.locator('#host-live .hl-dot.ok').count(), 1);
    assert.equal(await p.locator('#host-live-badges .bdg').count(), 0);
    assert.equal((await text(p, '#host-privacy-btn')).trim(), '공유 일시 중지');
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
    await toast(p, '상대에게 화면 공유를 일시 중지했습니다');
    assert.equal((await text(p, '#host-privacy-btn')).trim(), '공유 다시 시작');
    assert.equal(await p.locator('#host-privacy-btn .i-play').count(), 1);
    assert.equal(await text(p, '#host-live-badges [data-badge="paused"]'), '공유 일시 중지됨');
    assert.equal(await p.locator('#host-live.paused .hl-dot.warn').count(), 1);
    assert.equal(await rowState(p, HOST_PEER), '공유 일시 중지됨');
    assert.equal(await p.locator('.prow[data-peer="' + HOST_PEER + '"] .state.host.t-warn').count(), 1);
    assert.equal((await p.evaluate(() => TD.launcherState())).hostSession.privacyPaused, true);
    assert.equal(await p.evaluate(() => document.activeElement.id), 'host-privacy-btn', 'focus stays on the button');
    await p.keyboard.press('Enter');
    await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();
    await toast(p, '상대에게 화면 공유를 다시 시작했습니다');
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
    assert.equal(await text(p, '#host-live-badges [data-badge="curtain"]'), '이 PC 모니터 가려짐');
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
    await p.keyboard.type('화면 공유 일시 중지');
    await p.keyboard.press('Enter');
    await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy])').waitFor();
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();

    // The palette stays open while sharing changes elsewhere (tray, shortcut). What it offered decides.
    for (const [offer, paused] of [['화면 공유 일시 중지', true], ['화면 공유 다시 시작', false]]) {
      await p.keyboard.press('Control+K');
      await p.keyboard.type(offer);
      await p.evaluate(paused => TD.ipc.setHostPrivacyPaused(paused, TD.launcherState().hostSession.sessionId), paused);
      await p.locator('#host-privacy-btn[aria-pressed="' + paused + '"]').waitFor();
      await clearToasts(p);
      await p.keyboard.press('Enter');
      await toast(p, paused ? '상대에게 화면 공유를 일시 중지했습니다' : '상대에게 화면 공유를 다시 시작했습니다');
      await p.locator('#host-privacy-btn:not([aria-busy])').waitFor();
      assert.equal((await p.evaluate(() => TD.launcherState())).hostSession.privacyPaused, paused, offer);
    }

    // A pause is sent even when this window has lost sight of the session or is still busy.
    await p.evaluate(() => {
      window.sent = [];
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'set_host_privacy_paused') return invoke(cmd, args);
        sent.push(args.paused);
        if (window.hold) await window.hold;
        return invoke(cmd, args);
      };
    });
    const palettePause = async () => {
      await p.keyboard.press('Control+K');
      await p.keyboard.type('화면 공유 일시 중지');
      await p.locator('.palette .pal-it').first().waitFor();
    };
    await palettePause();
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'disconnected' }), HOST_PEER);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    await p.keyboard.press('Enter');
    await p.waitForFunction(() => sent.length === 1);
    assert.deepEqual(await p.evaluate(() => sent.splice(0)), [true]);
    await p.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
    await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy])').waitFor();
    await p.evaluate(() => { window.hold = new Promise(done => { window.release = done; }); });
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-busy]').waitFor();
    await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
    await palettePause();
    await p.keyboard.press('Enter');
    await p.locator('.dlg.palette').waitFor({ state: 'detached' });
    await p.evaluate(() => { window.hold = null; release(); });
    await p.waitForFunction(() => sent.length === 2);
    assert.deepEqual(await p.evaluate(() => sent), [false, true]);
    await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy])').waitFor();
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();

    // Disconnect: it names the session that the palette showed, and the backend decides.
    // As long as the session may be there, nothing says that it ended.
    await p.evaluate(() => {
      window.ended = [];
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'disconnect_host_session') return invoke(cmd, args);
        ended.push(args.sessionId);
        if (window.refuse) throw '[td:host.notDisconnected] The remote session is still there';
        return invoke(cmd, args);
      };
      window.refuse = true;
    });
    const live = await p.evaluate(() => TD.launcherState().hostSession.sessionId);
    const notEnded = async () => {
      await toast(p, '아직 연결되어 있습니다');
      assert.deepEqual((await toasts(p)).filter(text => /연결을 끊었습니다|연결이 끝났습니다/.test(text)), []);
      assert.deepEqual(await p.evaluate(() => ended.splice(0)), [live]);
    };
    await clearToasts(p);
    await p.click('#host-disconnect-btn');
    await notEnded();
    await p.locator('#host-disconnect-btn:not([aria-busy]):enabled').waitFor();
    assert.equal(await p.locator('#host-live').isVisible(), true, 'the session stays on show');
    await p.keyboard.press('Control+K');
    await p.keyboard.type('내 PC 연결 끊기');
    await p.locator('.palette .pal-it').first().waitFor();
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'disconnected' }), HOST_PEER);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    await clearToasts(p);
    await p.keyboard.press('Enter');
    await notEnded();
    await p.evaluate(() => { window.refuse = false; });
    await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-disconnect-btn:not([aria-busy]):enabled').waitFor();

    // The strip and the badge go away, other rows never changed.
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
    assert.match(await p.evaluate(() => TD.ipc.disconnectHostSession('gone').catch(String)), /host\.sessionOver/);
    assert.equal(await p.evaluate(() => TD.ipc.setHostPrivacyPaused(true)), false);

    // An alias is what the strip shows.
    await p.evaluate(async peer => { await TD.ipc.setPeerAlias(peer, '서재 노트북'); }, HOST_PEER).catch(() => {});
    await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-live').waitFor();
    const alias = await p.evaluate(peer => TD.ipc.getUiPreferences().then(prefs => (prefs.peerAliases || {})[peer] || null), HOST_PEER);
    if (alias) await p.waitForFunction(alias => TD.$('#host-live .hl-name').textContent === alias, alias);
  } finally { await p.context().close(); }

  // The backend says that sharing goes on: that is never shown as a pause.
  const shared = await launcher(browser);
  try {
    await shared.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await shared.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => (cmd === 'set_host_privacy_paused'
        ? Promise.reject('[td:host.notPaused] The screen is still being shared') : invoke(cmd, args));
    });
    await clearToasts(shared);
    await shared.click('#host-privacy-btn');
    await toast(shared, '화면이 아직 공유되고 있습니다');
    assert.equal(await shared.locator('.toasts .toast').count(), 1);
    await shared.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy]):enabled').waitFor();
  } finally { await shared.context().close(); }

  // Sharing was resumed, but nobody could check it: the user learns that the screen may be
  // visible, and neither that nothing has changed nor that the connection has ended.
  const unseen = await launcher(browser);
  try {
    await unseen.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
    await unseen.locator('#host-privacy-btn[aria-pressed="true"]').waitFor();
    await unseen.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.reads = 0;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'get_app_state') window.reads += 1;
        const done = await invoke(cmd, args);
        if (cmd === 'set_host_privacy_paused') { window.reads = 0; throw '[td:host.mayBeShared] The screen may be shared again'; }
        return done;
      };
    });
    await clearToasts(unseen);
    await unseen.click('#host-privacy-btn');
    await toast(unseen, '상대에게 화면이 보일 수 있습니다');
    assert.doesNotMatch((await toasts(unseen)).join(), /바꾸지 못했습니다|연결이 끝났습니다/);
    await unseen.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy]):enabled').waitFor();
    await unseen.waitForFunction(() => reads > 0);
  } finally { await unseen.context().close(); }

  // The palette offered to resume for one PC, and another one is connected by now.
  const replaced = await launcher(browser);
  try {
    await replaced.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
    await replaced.locator('#host-privacy-btn[aria-pressed="true"]').waitFor();
    await replaced.keyboard.press('Control+K');
    await replaced.keyboard.type('화면 공유 다시 시작');
    await replaced.evaluate(([gone, peer]) => {
      TD.mock.simulateHost(gone, { state: 'disconnected' });
      TD.mock.simulateHost(peer, { privacyPaused: true });
    }, [HOST_PEER, 'nT7kQ2CNTRL']);
    await replaced.locator('#host-privacy-btn[aria-pressed="true"]').waitFor();
    await clearToasts(replaced);
    await replaced.keyboard.press('Enter');
    await toast(replaced, '이미 끝난 연결입니다');
    assert.equal((await replaced.evaluate(() => TD.ipc.getAppState())).hostSession.privacyPaused, true, 'the other PC still sees nothing');
    // The button acts on the PC that it shows.
    await replaced.click('#host-privacy-btn');
    await replaced.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy])').waitFor();
  } finally { await replaced.context().close(); }

  // What a button showed when the press began is what the click means.
  const press = await launcher(browser);
  try {
    const OTHER = 'nT7kQ2CNTRL';
    await press.evaluate(peer => {
      const invoke = TD.mock.invoke;
      window.sent = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_host_privacy_paused') sent.push(args.paused ? 'pause' : 'resume');
        if (cmd === 'disconnect_host_session') sent.push('disconnect');
        return invoke(cmd, args);
      };
      TD.mock.simulateHost(peer);
    }, HOST_PEER);
    await press.locator('#host-live').waitFor();
    const hold = async (button, change, release) => {
      await press.locator(button + ':enabled').hover();
      await press.mouse.down();
      await press.evaluate(change, [HOST_PEER, OTHER]);
      await release();
      await press.waitForTimeout(60);
      return press.evaluate(() => sent.splice(0));
    };
    const up = () => press.mouse.up();
    const privacy = '#host-privacy-btn', disconnect = '#host-disconnect-btn';
    const settled = paused => press.locator(privacy + '[aria-pressed="' + paused + '"]:not([aria-busy]):enabled').waitFor();
    assert.deepEqual(await hold(privacy, () => TD.mock.simulateHostPrivacy(null, true), up), ['pause'], 'pressed as pause');
    await settled(true);
    assert.deepEqual(await hold(privacy, () => TD.mock.simulateHostPrivacy(null, false), up), [], 'resumed by itself');
    await press.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
    assert.deepEqual(await hold(privacy, ([gone, peer]) => {
      TD.mock.simulateHost(gone, { state: 'disconnected' });
      TD.mock.simulateHost(peer, { privacyPaused: true });
    }, up), [], 'resume for another PC');
    assert.deepEqual(await hold(disconnect, ([peer, gone]) => {
      TD.mock.simulateHost(gone, { state: 'disconnected' });
      TD.mock.simulateHost(peer);
    }, up), [], 'disconnect for another PC');
    await settled(false);
    assert.deepEqual(await hold(disconnect, () => TD.mock.simulateUnchecked(true), up), [], 'it could hit another PC by now');
    await press.evaluate(() => TD.mock.simulateUnchecked(false));
    // The space bar acts when it is let go.
    await press.locator(privacy).focus();
    await press.keyboard.down('Space');
    await press.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
    await press.keyboard.up('Space');
    await press.waitForFunction(() => sent.length);
    assert.deepEqual(await press.evaluate(() => sent.splice(0)), ['pause']);
    await settled(true);
    // Without a press, such as from a screen reader, a click means what is on show, also if
    // an earlier press was let go elsewhere.
    await press.locator(privacy).hover();
    await press.mouse.down();
    await press.mouse.move(5, 5);
    await press.mouse.up();
    await press.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
    await press.evaluate(() => TD.$('#host-privacy-btn').click());
    await press.waitForFunction(() => sent.length);
    await settled(true);
    await press.evaluate(() => TD.$('#host-privacy-btn').click());
    await settled(false);
    assert.deepEqual(await press.evaluate(() => sent.splice(0)), ['pause', 'resume']);
    assert.equal(await press.evaluate(() => document.activeElement?.id), 'host-privacy-btn', 'the focus stays');
    await press.keyboard.press('Enter');
    await settled(true);
    await press.keyboard.press('Space');
    await settled(false);
    assert.deepEqual(await press.evaluate(() => sent.splice(0)), ['pause', 'resume']);
    // Enter that is held down acts once: its repeats must not resume what it has paused.
    await press.keyboard.down('Enter');
    await settled(true);
    assert.equal(await press.evaluate(() => document.activeElement?.id), 'host-privacy-btn');
    await press.keyboard.down('Enter');
    await press.waitForTimeout(100);
    await press.keyboard.up('Enter');
    assert.deepEqual(await press.evaluate(() => sent.splice(0)), ['pause']);
  } finally { await press.context().close(); }

  // Sharing changed again while the window read the state after the command: no false success.
  const since = await launcher(browser);
  try {
    await since.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'get_app_state' && window.meanwhile) { const change = window.meanwhile; window.meanwhile = null; change(); }
        const done = await invoke(cmd, args);
        if (cmd === 'set_host_privacy_paused') window.meanwhile = window.next;
        return done;
      };
    });
    for (const paused of [false, true]) {
      for (const change of ['toggled', 'another', 'unchecked']) {
        await since.evaluate(([peer, paused]) => {
          TD.mock.simulateUnchecked(false);
          TD.mock.simulateHost(peer, { privacyPaused: paused });
        }, [HOST_PEER, paused]);
        await since.locator('#host-privacy-btn[aria-pressed="' + paused + '"]:not([aria-busy]):enabled').waitFor();
        await since.evaluate(([change, peer, other, paused]) => {
          window.next = {
            toggled: () => TD.mock.simulateHostPrivacy(null, paused),
            another: () => { TD.mock.simulateHost(peer, { state: 'disconnected' }); TD.mock.simulateHost(other, { privacyPaused: false }); },
            unchecked: () => TD.mock.simulateUnchecked(true),
          }[change];
        }, [change, HOST_PEER, 'nT7kQ2CNTRL', paused]);
        await clearToasts(since);
        await since.click('#host-privacy-btn');
        await since.waitForFunction(() => !window.meanwhile && !TD.$('#host-privacy-btn').disabled);
        assert.doesNotMatch((await toasts(since)).join(), /일시 중지했습니다|다시 시작했습니다/, change + ' ' + paused);
        await since.evaluate(other => { window.next = null; TD.mock.simulateHost(other, { state: 'disconnected' }); }, 'nT7kQ2CNTRL');
      }
    }
  } finally { await since.context().close(); }

  // The service refuses the pause: the button goes back and says so.
  const failing = await launcher(browser, { query: '&privacyfail=1' });
  try {
    await failing.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await failing.click('#host-privacy-btn');
    await toast(failing, '화면 공유 일시 중지를 바꾸지 못했습니다');
    await failing.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy]):enabled').waitFor();
    assert.equal(await failing.locator('#host-live-badges .bdg').count(), 0);
  } finally { await failing.context().close(); }
}

/* `pause` is the number of the latest pause of a session, and stays after a resume. The window sends the one it showed. */
async function pauseNumbers(browser) {
  const button = paused => '#host-privacy-btn[aria-pressed="' + paused + '"]:not([aria-busy]):enabled';
  const watch = p => p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'set_host_privacy_paused') sent.push([args.paused, args.pause, args.sessionId]);
      return invoke(cmd, args);
    };
  });
  const sent = p => p.evaluate(() => window.sent.splice(0));
  for (const query of ['', '&hostpause=legacy']) {
    const p = await launcher(browser, { query });
    try {
      await p.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
      await p.locator(button(true)).waitFor();
      await watch(p);
      const { sessionId, pause } = await p.evaluate(() => TD.launcherState().hostSession);
      const first = query ? null : pause;
      assert.equal(typeof first, query ? 'object' : 'number');
      await p.click('#host-privacy-btn');
      await p.locator(button(false)).waitFor();
      await p.click('#host-privacy-btn');
      await p.locator(button(true)).waitFor();
      assert.deepEqual(await sent(p), [[false, first, sessionId], [true, null, null]]);
      const second = query ? null : first + 1;

      // Resumed and paused again elsewhere, during the press and while the palette is open: both mean the pause they showed.
      const again = () => { TD.mock.simulateHostPrivacy(null, false); TD.mock.simulateHostPrivacy(null, true); };
      const stays = async want => {
        await becomes(async () => (await sent(p))[0] || null, [false, want, sessionId], query);
        await p.locator('#host-privacy-btn:not([aria-busy]):enabled').waitFor();
        // Without numbers, the service cannot tell the two pauses apart.
        assert.equal((await p.evaluate(() => TD.ipc.getAppState())).hostSession.privacyPaused, !query);
      };
      await p.locator('#host-privacy-btn').hover();
      await p.mouse.down();
      await p.evaluate(again);
      await p.mouse.up();
      await stays(second);
      await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
      await p.locator(button(true)).waitFor();
      const shown = await p.evaluate(() => TD.launcherState().hostSession.pause ?? null);
      await p.keyboard.press('Control+K');
      await p.keyboard.type('화면 공유 다시 시작');
      await p.locator('.palette .pal-it').first().waitFor();
      await p.evaluate(again);
      await p.keyboard.press('Enter');
      await stays(shown);
    } finally { await p.context().close(); }
  }
}

/* A press alone is not evidence that the host stopped sharing. */
async function pauseMissingAnswer(browser) {
  const warning = '#host-live [data-badge="pause-unconfirmed"]';
  const ready = pressed => '#host-privacy-btn[aria-pressed="' + pressed + '"]:enabled:not([aria-busy])';
  const shots = process.env.TND_PAUSE_SHOTS;
  const words = {
    ko: ['중지 미확인', '상대에게 내 화면이 보이고 있을 수 있습니다'],
    en: ['Pause unconfirmed', 'The remote user may be able to see your screen'],
    zh: ['暂停未确认', '对方可能正在看到您的屏幕'],
    ja: ['一時停止を確認できません', '相手に自分の画面が見えている可能性があります'],
  };
  const layout = async (p, language) => {
    const badge = p.locator(warning);
    const [label, message] = words[language];
    assert.ok((await badge.innerText()).includes(label), language);
    assert.doesNotMatch(await badge.innerText(), /PARENTS-PC|service\.unavailable/);
    const risk = p.locator('#host-live').getByText(message);
    assert.equal(await risk.isVisible(), true, language);
    assert.ok((await text(p, '#host-live')).includes(message), language);
    assert.doesNotMatch(await risk.innerText(), /PARENTS-PC|service\.unavailable/);
    await noOverflow(p, language, ['#host-live', '#host-privacy-btn', '#host-disconnect-btn']);
    const controls = await p.locator('#host-privacy-btn, #host-disconnect-btn').evaluateAll(nodes =>
      nodes.map(el => el.getBoundingClientRect().toJSON()));
    assert.equal(controls.length, 2);
    for (const part of [badge, risk]) {
      // Check actual glyph lines, including wrapped text clipped by a parent.
      const fits = await part.evaluate((el, buttons) => {
        const range = document.createRange();
        range.selectNodeContents(el);
        const lines = [...range.getClientRects()].filter(r => r.width && r.height);
        return lines.length > 0 && lines.every(r => {
          if (r.left < 0 || r.top < 0 || r.right > innerWidth || r.bottom > innerHeight) return false;
          for (let a = el; a; a = a.parentElement) {
            const box = a.getBoundingClientRect(), style = getComputedStyle(a);
            if (style.overflowX !== 'visible' && (r.left < box.left - 1 || r.right > box.right + 1)) return false;
            if (style.overflowY !== 'visible' && (r.top < box.top - 1 || r.bottom > box.bottom + 1)) return false;
          }
          return buttons.every(b => r.right <= b.left || b.right <= r.left || r.bottom <= b.top || b.bottom <= r.top);
        });
      }, controls);
      assert.ok(fits, language + ' warning clipped or overlapping a host button');
    }
    assert.deepEqual(await p.evaluate(() => [...TD.i18n.missing]), []);
    if (shots) await p.screenshot({ path: require('node:path').join(shots, 'pause-unconfirmed-' + language + '.png') });
  };

  for (const [scenario, language = 'ko'] of [
    ['silent', 'ko'], ['success', 'en'], ['reject', 'zh'], ['event', 'ja'],
    ['refresh'], ['replace'], ['retry'], ['fast'], ['fast-error'], ['unread'], ['unknown'], ['old-pause'],
    ['unknown-reverse'], ['unknown-read'], ['ended-number'],
  ]) {
    const p = await launcher(browser, { language, width: 480, height: 480, clock: true });
    try {
      let sid = await p.evaluate(({ scenario, peer }) => {
        const unknown = scenario.startsWith('unknown');
        const id = unknown ? null : TD.mock.simulateHost(peer, { privacyPaused: ['old-pause', 'ended-number'].includes(scenario) });
        if (scenario === 'ended-number') TD.mock.simulateHostPrivacy(id, false);
        if (scenario === 'old-pause' || unknown) TD.mock.simulateUnchecked(true);
        return id;
      }, { scenario, peer: HOST_PEER });
      await p.locator(ready(false)).waitFor();
      await p.evaluate(() => {
        const invoke = TD.mock.invoke;
        window.requests = [];
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'get_app_state' && window.failReads) throw Error('host unavailable');
          if (cmd === 'get_app_state' && window.snapshot) {
            const app = await invoke(cmd, args);
            return { ...app, host: { ...app.host, connectionUnchecked: false }, hostSession: window.snapshot };
          }
          if (cmd === 'get_app_state' && window.holdNextRead) {
            window.holdNextRead = false;
            await new Promise(done => { window.releaseRead = done; });
          }
          if (cmd !== 'set_host_privacy_paused') return invoke(cmd, args);
          return new Promise((resolve, reject) => requests.push({
            paused: args.paused, apply: () => resolve(invoke(cmd, args)), answer: () => resolve(true),
            fail: () => reject('[td:service.unavailable] Service unavailable'),
          }));
        };
      });
      const sent = () => p.evaluate(() => requests.map(r => r.paused));
      const clear = async () => assert.equal(await p.locator(warning).isVisible(), false, scenario);
      const pending = async () => {
        assert.equal(await p.locator(warning).isVisible(), true, scenario);
        assert.equal(await p.getAttribute('#host-privacy-btn', 'aria-pressed'), 'false');
        assert.equal(await p.locator('#host-live [data-badge=paused]').count(), 0);
        assert.equal(await p.locator('#host-disconnect-btn:enabled').isVisible(), true);
      };
      // Advance all page timers together, including normal launcher reconciliation.
      await p.clock.pauseAt(new Date(await p.evaluate(() => Date.now() + 1000)));
      if (scenario === 'ended-number') {
        await p.evaluate(() => TD.mock.emit('tailnet://session-state', { ...TD.launcherState().hostSession, privacyPaused: true }));
        await p.clock.runFor(50);
        assert.equal(await p.locator(ready(false)).isVisible(), true);
      }
      await p.locator(ready(false)).press('Enter');
      assert.deepEqual(await sent(), [true], scenario);
      await clear();
      if (scenario.startsWith('fast')) {
        await p.evaluate(ok => ok ? requests[0].apply() : requests[0].fail(), scenario === 'fast');
        await p.clock.runFor(250);
        assert.equal(await p.locator(ready(scenario === 'fast')).isVisible(), true);
        await clear();
        await p.clock.runFor(4000);
        await clear();
        assert.deepEqual(await sent(), [true]);
        continue;
      }
      if (scenario === 'unknown-read') {
        await p.evaluate(peerId => {
          window.snapshot = { peerId, peerName: 'PARENTS-PC', isHost: true, sessionId: 'host-from-read', state: 'connected', privacyPaused: false };
          requests[0].answer();
        }, HOST_PEER);
        await p.clock.runFor(100);
        assert.equal(await p.evaluate(() => TD.launcherState().hostSession.sessionId), 'host-from-read');
        assert.equal(await p.locator(ready(false)).isVisible(), true);
        await p.clock.runFor(4000);
        await clear();
        continue;
      }
      if (['unknown', 'unknown-reverse', 'old-pause'].includes(scenario)) {
        if (scenario === 'unknown-reverse') {
          await p.evaluate(() => TD.mock.simulateUnchecked(false));
          await p.clock.runFor(25);
        }
        sid = await p.evaluate(({ peer, reverse }) => {
          const id = TD.mock.simulateHost(peer);
          if (!reverse) TD.mock.simulateUnchecked(false);
          return id;
        }, { peer: HOST_PEER, reverse: scenario === 'unknown-reverse' });
        await p.clock.runFor(100);
        assert.equal(await p.locator('#host-privacy-btn[aria-pressed="false"]:disabled').isVisible(), true);
        assert.equal(await p.locator('#host-live [data-badge=paused]').count(), 0);
        await p.clock.runFor(scenario === 'unknown-reverse' ? 3874 : 3899);
      } else if (scenario === 'refresh') {
        await p.clock.runFor(2000);
        await p.evaluate(() => { window.holdNextRead = true; requests[0].answer(); });
        assert.equal(await p.evaluate(() => typeof window.releaseRead), 'function');
        await p.clock.runFor(1999);
      } else await p.clock.runFor(3999);
      await clear();
      await p.clock.runFor(1);
      await pending();
      await p.clock.resume();
      if (['silent', 'success', 'reject', 'event'].includes(scenario)) await layout(p, language);
      await p.clock.runFor(5000);
      await pending();
      assert.deepEqual(await sent(), [true], scenario);

      if (scenario === 'silent') {
        await p.locator('#host-disconnect-btn').press('Enter');
        await p.locator('#host-live').waitFor({ state: 'hidden' });
        assert.equal(await p.evaluate(() => TD.mock.hostDisconnects), 1);
      } else if (scenario === 'replace') {
        const next = await p.evaluate(() => TD.mock.simulateHost());
        assert.notEqual(next, sid);
        await p.waitForFunction(id => TD.launcherState().hostSession?.sessionId === id, next);
        await clear();
        await p.locator(ready(false)).press('Enter');
        await p.clock.runFor(4000);
        await pending();
        // Deliver only the old result. Replaying the command would pause the new host.
        await p.evaluate(() => requests[0].answer());
        await p.clock.runFor(500);
        await pending();
        assert.equal(await p.evaluate(() => TD.launcherState().hostSession.sessionId), next);
        await p.evaluate(() => requests[1].apply());
      } else if (scenario === 'ended-number') {
        await p.evaluate(() => {
          window.snapshot = { ...TD.launcherState().hostSession, privacyPaused: true };
          requests[0].answer();
        });
        await p.clock.runFor(2200);
        await pending();
        await p.evaluate(() => { window.snapshot = null; TD.mock.simulateHostPrivacy(null, true); });
      } else if (scenario === 'unread') {
        await p.evaluate(() => { window.failReads = true; requests[0].answer(); });
        await p.clock.runFor(2200);
        await pending();
        await p.evaluate(() => { window.failReads = false; });
        await p.clock.runFor(2200);
      } else if (scenario === 'retry') {
        await p.clock.pauseAt(new Date(await p.evaluate(() => Date.now() + 1000)));
        await p.locator('#host-privacy-btn:enabled').press('Enter');
        await p.evaluate(() => document.querySelector('#host-privacy-btn').click());
        await p.keyboard.press('Control+K');
        await p.keyboard.type('화면 공유 일시 중지');
        await p.keyboard.press('Enter');
        assert.deepEqual(await sent(), [true, true]);
        await p.clock.runFor(3999);
        await pending();
        assert.equal(await p.locator('#host-privacy-btn').isDisabled(), true);
        await p.clock.runFor(1);
        assert.equal(await p.locator('#host-privacy-btn').isEnabled(), true);
        await p.clock.resume();
        await p.evaluate(() => requests[1].apply());
        await p.locator(ready(true)).waitFor();
        await clear();
        await p.evaluate(() => requests[0].fail());
        await p.clock.runFor(250);
        assert.equal(await p.locator('.toasts .toast.err').count(), 0);
      } else if (scenario === 'event') {
        await p.evaluate(id => TD.mock.simulateHostPrivacy(id, true), sid);
        await p.locator('#host-live [data-badge=paused]').waitFor();
        await clear();
        await p.clock.runFor(4000);
        await clear();
        assert.equal(await p.locator('#host-privacy-btn').isDisabled(), true);
        await p.evaluate(() => requests[0].answer());
      } else if (scenario === 'refresh') await p.evaluate(() => releaseRead());
      else if (scenario === 'reject') await p.evaluate(() => requests[0].fail());
      else await p.evaluate(() => requests[0].apply());

      if (scenario !== 'silent') await p.locator(ready(!['reject', 'refresh', 'unread'].includes(scenario))).waitFor();
      await clear();
      await p.clock.runFor(4000);
      await clear();
      assert.deepEqual(await sent(), ['replace', 'retry'].includes(scenario) ? [true, true] : [true], scenario);
    } finally { await p.context().close(); }
  }
}

/* A refused resume is not a switch that "was not turned on". */
async function resumeRefusedText(browser) {
  const texts = { ko: '그사이 공유 상태가 바뀌어 다시 시작하지 않았습니다', en: 'so sharing was not resumed', zh: '因此未恢复共享', ja: '再開しませんでした' };
  for (const [lang, text] of Object.entries(texts)) {
    const p = await launcher(browser, { language: lang });
    try {
      await p.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
      await p.locator('#host-privacy-btn[aria-pressed="true"]:enabled').waitFor();
      await p.evaluate(() => {
        const invoke = TD.mock.invoke;
        // Another pause comes while the press is on its way.
        TD.mock.invoke = (cmd, args) => { if (cmd === 'set_host_privacy_paused' && !args.paused) { TD.mock.simulateHostPrivacy(null, false); TD.mock.simulateHostPrivacy(null, true); } return invoke(cmd, args); };
      });
      await p.click('#host-privacy-btn');
      const toast = p.locator('.toasts .toast.err');
      await toast.filter({ hasText: text }).waitFor();
      const said = await toast.innerText(), general = await p.evaluate(() => TD.t(TD.i18n.CODES['host.stateChanged']));
      assert.ok(!said.includes(general), said);
      assert.equal(await toast.count(), 1);
      await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy]):enabled').waitFor();
      assert.deepEqual(await p.evaluate(() => [...TD.i18n.missing]), []);
    } finally { await p.context().close(); }
  }
}

/* "Paused" is shown only if that is certain. While a resume or a disconnect is on its way, and until the host was read after
 * its answer, a pause is on offer. The bar, the list of PCs and the palette say the same. */
async function pauseIsOnOffer(browser) {
  const words = { ko: ['공유 다시 시작 중', '연결 끊는 중', '화면 공유 일시 중지'], en: ['Resuming sharing', 'Disconnecting', 'Pause screen sharing'], zh: ['正在恢复共享', '正在断开连接', '暂停屏幕共享'], ja: ['共有を再開中', '切断中', '画面共有を一時停止'] };
  const cases = [['resume', 'fails'], ['resume', 'works'], ['disconnect', 'fails'], ['resume', 'unread'], ['disconnect', 'unread']];
  for (const [n, [kind, end]] of cases.entries()) {
    const language = ['ko', 'en', 'zh', 'ja', 'ko'][n], [resuming, leaving, offer] = words[language], text = kind === 'resume' ? resuming : leaving;
    const label = kind + ' ' + end, p = await launcher(browser, { language });
    try {
      await p.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
      await p.locator('#host-privacy-btn[aria-pressed="true"]:enabled').waitFor();
      const row = p.locator(`#list > .prow[data-peer="${HOST_PEER}"] .state`);
      const pausedText = await p.locator('#host-live-badges [data-badge=paused]').innerText();
      assert.ok((await row.innerText()).includes(pausedText));
      await p.evaluate(() => {
        const invoke = TD.mock.invoke;
        Object.assign(window, { sent: [], lost: 0, reads: 0 });
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'get_app_state') { reads += 1; if (lost) { lost -= 1; throw 'pipe busy'; } }
          if (cmd !== 'disconnect_host_session' && !(cmd === 'set_host_privacy_paused')) return invoke(cmd, args);
          sent.push(cmd === 'disconnect_host_session' ? 'disconnect' : args.paused ? 'pause' : 'resume');
          if (args.paused) return invoke(cmd, args);
          await new Promise(done => { window.answer = done; });
          if (window.end === 'works') return invoke(cmd, args);
          throw '[td:service.unavailable] Service unavailable';
        };
      });
      await p.evaluate(end => { window.end = end; }, end);
      const doubtful = async () => {
        await p.locator('#host-privacy-btn[aria-pressed="false"]:enabled').waitFor();
        assert.equal(await p.locator('#host-live-badges .badge, #host-live-badges [data-badge]').first().innerText(), text, label);
        assert.equal(await p.locator('#host-live-badges [data-badge=paused]').count(), 0, label);
        assert.ok((await row.innerText()).includes(text), label + ': ' + await row.innerText());
        await p.keyboard.press('Control+K');
        await p.locator('.palette input').fill(offer);
        await p.locator('.palette .pal-it').filter({ hasText: offer }).first().waitFor();
        await p.keyboard.press('Escape');
        await p.locator('.palette').waitFor({ state: 'detached' });
      };
      await p.click(kind === 'resume' ? '#host-privacy-btn' : '#host-disconnect-btn');
      await p.waitForFunction(() => window.answer);
      await doubtful();
      // A reading that began before the answer says nothing: the news of an unknown session starts one.
      await p.evaluate(() => { reads = 0; TD.mock.emit('tailnet://session-state', { sessionId: 'elsewhere', peerId: 'pL3x9ACNOFFC', state: 'connected', isHost: false }); });
      await p.waitForFunction(() => reads > 0);
      await p.evaluate(() => TD.ipc.getAppState());
      await p.evaluate(() => new Promise(done => setTimeout(done, 0)));
      await doubtful();
      // The answer alone does not bring "paused" back.
      const reads = await p.evaluate(end => { lost = end === 'unread' ? 2 : 0; const before = reads; answer(); return before; }, end);
      if (end === 'unread') {
        await p.waitForFunction(before => reads > before && !document.querySelector('#host-live [aria-busy]'), reads);
        await doubtful();
      }
      if (end === 'works') {
        await p.waitForFunction(() => !TD.launcherState().hostSession.privacyPaused);
        await p.locator('#host-privacy-btn[aria-pressed="false"]:not([aria-busy]):enabled').waitFor();
        assert.equal(await p.locator('#host-live-badges').innerText(), '', label);
      } else {
        // Read again by itself, also when the first readings fail.
        await p.locator('#host-privacy-btn[aria-pressed="true"]:not([aria-busy]):enabled').waitFor();
        assert.equal(await p.locator('#host-live-badges [data-badge=paused]').innerText(), pausedText, label);
        // The list is drawn once the state has been read, a moment after the strip.
        await row.filter({ hasText: pausedText }).waitFor();
      }
      assert.deepEqual([await p.evaluate(() => sent), await p.evaluate(() => TD.i18n.missing)], [[kind], []], label);
    } finally { await p.context().close(); }
  }
  // Not paused, and a disconnect waits for its answer: the pause goes out at once.
  const p = await launcher(browser);
  try {
    await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-disconnect-btn').waitFor();
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => { if (cmd === 'disconnect_host_session') await new Promise(done => { window.answer = done; }); return invoke(cmd, args); };
    });
    await p.click('#host-disconnect-btn');
    await p.locator('#host-disconnect-btn:disabled').waitFor();
    await p.locator('#host-privacy-btn[aria-pressed="false"]:enabled').click();
    await until(p, async () => (await TD.ipc.getAppState()).hostSession?.privacyPaused === true);
    await p.evaluate(() => answer());
    await p.locator('#host-live').waitFor({ state: 'hidden' });
  } finally { await p.context().close(); }
}

/* A pause goes out at once. What was asked before it no longer counts, in whatever order the answers come. */
async function pauseGoesFirst(browser) {
  const paused = '#host-privacy-btn[aria-pressed="true"]';
  // The answers wait until the test lets them go.
  const start = async (query = '') => {
    const p = await launcher(browser, { query });
    await p.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
    await p.locator(paused).waitFor();
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      Object.assign(window, { sent: [], answer: {}, drawn: [], told: [] });
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_host_privacy_paused') {
          const name = args.paused ? 'pause' : 'resume';
          sent.push(name);
          const reply = await invoke(cmd, args);
          await new Promise(done => { answer[name] = done; });
          return reply;
        }
        return invoke(cmd, args);
      };
      new MutationObserver(() => drawn.push(TD.$('#host-privacy-btn').getAttribute('aria-pressed'))).observe(TD.$('#host-privacy-btn'), { attributes: true, attributeFilter: ['aria-pressed'] });
      const toast = TD.toast;
      TD.toast = (text, ...rest) => { told.push(text); return toast(text, ...rest); };
    });
    // Resumed, and the answer is still on its way: the button offers to pause already.
    await p.click('#host-privacy-btn');
    await p.locator('#host-privacy-btn[aria-pressed="false"][aria-busy]:enabled').waitFor();
    return p;
  };
  const press = async p => {
    await p.click('#host-privacy-btn');
    await p.waitForFunction(() => answer.pause);
    assert.deepEqual(await p.evaluate(() => sent), ['resume', 'pause'], 'the pause does not wait for the resume');
    // The host says "paused" already, but the resume has no answer: not certain yet.
    await p.waitForFunction(() => TD.launcherState().hostSession.privacyPaused);
    await p.locator('#host-privacy-btn[aria-pressed="false"][aria-busy]:disabled').waitFor();
    assert.equal(await p.locator(paused).count(), 0);
  };
  const certain = async p => { await p.locator(paused).waitFor(); await p.evaluate(() => { drawn.length = 0; }); };
  const ends = async (p, label) => {
    await p.locator(paused + ':not([aria-busy]):enabled').waitFor();
    await p.waitForTimeout(100); // nothing else follows
    assert.deepEqual(await p.evaluate(() => [sent, drawn.includes('false')]), [['resume', 'pause'], false], label);
    const told = await p.evaluate(() => window.told);
    assert.equal(told.length, 1, label + ': ' + told);
    assert.match(told[0], /화면 공유를 일시 중지했습니다/, label);
  };
  for (const query of ['', '&hostpause=legacy']) for (const order of [['resume', 'pause'], ['pause', 'resume']]) {
    const p = await start(query);
    try {
      await press(p);
      await p.evaluate(name => answer[name](), order[0]);
      await certain(p);
      if (order[0] === 'pause') await p.locator(paused + ':not([aria-busy])').waitFor();
      else {
        await p.waitForTimeout(100);
        assert.equal(await p.locator('#host-privacy-btn').isDisabled(), true, 'the pause has no answer yet');
      }
      await p.evaluate(name => answer[name](), order[1]);
      await ends(p, order.join(', ') + query);
    } finally { await p.context().close(); }
  }

  // The resume itself is the last one to arrive. It names the pause before, so it ends nothing.
  const slow = await launcher(browser);
  try {
    await slow.evaluate(peer => {
      TD.mock.simulateHost(peer, { privacyPaused: true });
      const invoke = TD.mock.invoke;
      window.sent = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'set_host_privacy_paused') return invoke(cmd, args);
        sent.push([args.paused, args.pause ?? null]);
        if (!args.paused) await new Promise(done => { window.arrive = done; });
        try { return await invoke(cmd, args); } catch (e) { window.refused = String(e); throw e; }
      };
    }, HOST_PEER);
    await slow.locator(paused).waitFor();
    const number = await slow.evaluate(() => TD.launcherState().hostSession.pause);
    await slow.click('#host-privacy-btn');
    await slow.locator('#host-privacy-btn[aria-pressed="false"][aria-busy]:enabled').waitFor();
    await slow.click('#host-privacy-btn');
    await slow.locator(paused + ':not([aria-busy]):enabled').waitFor();
    assert.equal(await slow.evaluate(() => window.refused), undefined, 'the resume is still on its way');
    await slow.evaluate(() => arrive());
    await slow.waitForFunction(() => window.refused);
    assert.match(await slow.evaluate(() => refused), /host\.stateChanged/);
    assert.deepEqual(await slow.evaluate(() => sent), [[false, number], [true, null]]);
    await slow.waitForTimeout(100);
    assert.equal((await slow.evaluate(() => TD.ipc.getAppState())).hostSession.privacyPaused, true);
    assert.equal(await slow.locator(paused).count(), 1);
  } finally { await slow.context().close(); }

  // The news of an older pause that is over comes after the news of this one. That it is over itself still counts.
  const news = await launcher(browser);
  try {
    await news.evaluate(peer => { TD.mock.simulateHost(peer, { privacyPaused: true }); TD.mock.simulateHostPrivacy(null, false); TD.mock.simulateHostPrivacy(null, true); }, HOST_PEER);
    await news.locator(paused).waitFor();
    const over = older => news.evaluate(older => {
      const hs = TD.launcherState().hostSession;
      TD.mock.emit('tailnet://session-state', { ...hs, privacyPaused: false, pause: hs.pause - older });
    }, older);
    await over(1);
    await news.waitForTimeout(100);
    assert.equal(await news.locator(paused).count(), 1);
    await over(0);
    await news.locator('#host-privacy-btn[aria-pressed="false"]').waitFor();
  } finally { await news.context().close(); }

  // The resume waits for the PIN when a pause is pressed: it is not sent any more. With numbers, the PIN is not even checked.
  const p = await launcher(browser, { query: '&pin=1&hostpause=legacy' });
  try {
    await p.evaluate(async peer => {
      TD.mock.simulateHost(peer, { privacyPaused: true });
      const invoke = TD.mock.invoke;
      window.sent = [];
      TD.mock.invoke = async (cmd, args) => {
        const reply = () => invoke(cmd, args);
        if (cmd === 'get_settings_access') return { ...await reply(), weakenGate: { state: 'authenticationRequired', pin: true, totp: false } };
        if (cmd === 'unlock_settings') { sent.push('unlock'); return reply(); }
        if (cmd === 'lock_settings') sent.push('lock');
        if (cmd !== 'set_host_privacy_paused') return reply();
        sent.push(args.paused ? 'pause' : 'resume');
        if (!args.paused) throw '[td:settings.authRequired] Settings authentication required';
        return reply();
      };
    }, HOST_PEER);
    await p.click(paused);
    await p.locator('.sp-gate-dlg #sp-pin-input').waitFor();
    await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false)); // resumed elsewhere: the button offers to pause
    await p.locator('#host-privacy-btn[aria-pressed="false"]').waitFor();
    await p.evaluate(() => TD.$('#host-privacy-btn').click());
    await p.locator(paused + ':not([aria-busy])').waitFor();
    await p.locator('.sp-gate-dlg #sp-pin-input').fill('739154');
    await p.keyboard.press('Enter');
    await p.locator('.sp-gate-dlg').waitFor({ state: 'detached' });
    await p.waitForFunction(() => window.sent.includes('lock') || window.sent.filter(x => x === 'resume').length > 1);
    await p.waitForTimeout(100);
    assert.deepEqual(await p.evaluate(() => sent.filter(x => /pause|resume/.test(x))), ['resume', 'pause']);
    assert.equal((await p.evaluate(() => TD.ipc.getAppState())).hostSession.privacyPaused, true);
  } finally { await p.context().close(); }
}

/* Nobody can tell who is connected: the strip, the list and the palette say so, never claim that
 * the screen is hidden, and offer to pause. No name is given for what may hit another PC by now. */
async function uncheckedConnection(browser) {
  const p = await launcher(browser);
  const mark = on => p.evaluate(on => TD.mock.simulateUnchecked(on), on);
  const palette = async (page = p) => {
    await page.keyboard.press('Control+K');
    await page.keyboard.type('연결');
    await page.locator('.palette .pal-it').first().waitFor();
    const items = (await page.locator('.palette .pal-it').allInnerTexts()).join('\n');
    await page.keyboard.press('Escape');
    await page.locator('.dlg.palette').waitFor({ state: 'detached' });
    return items;
  };
  try {
    await p.evaluate(peer => TD.mock.simulateHost(peer, { privacyPaused: true }), HOST_PEER);
    await p.locator('#host-live-badges [data-badge="paused"]').waitFor();
    await clearToasts(p);
    await mark(true);
    await p.locator('#host-live-badges [data-badge="unchecked"]').waitFor();
    assert.equal(await text(p, '#host-live .hl-label'), '마지막으로 확인된 연결');
    assert.equal(await text(p, '#host-live .hl-name'), 'PARENTS-PC');
    assert.deepEqual(await p.evaluate(() => TD.$$('#host-live-badges .bdg').map(b => b.textContent)), ['연결 상태를 확인할 수 없음']);
    assert.equal(await p.locator('#host-live-mode').isVisible(), false);
    assert.equal(await rowState(p, HOST_PEER), '확인할 수 없음');
    assert.doesNotMatch(await p.getAttribute('.prow[data-peer="' + HOST_PEER + '"] .state.host', 'data-tip'), /보여 주지 않고/);
    assert.equal((await text(p, '#host-privacy-btn')).trim(), '공유 일시 중지');
    assert.deepEqual(await p.evaluate(() => ['#host-privacy-btn', '#host-disconnect-btn'].map(id => TD.$(id).getAttribute('aria-label'))), ['화면 공유 일시 중지', '원격 연결 끊기']);
    const items = await palette();
    assert.match(items, /화면 공유 일시 중지/);
    assert.match(items, /원격 연결 끊기/);
    assert.doesNotMatch(items, /화면 공유 다시 시작|내 PC에 연결 중/);
    assert.deepEqual(await toasts(p), [], 'the mark itself is no message');

    // The connection can be checked again: everything is back as it was.
    await mark(false);
    await p.locator('#host-live-badges [data-badge="paused"]').waitFor();
    assert.equal(await text(p, '#host-live .hl-label'), '내 PC에 연결 중');
    assert.equal(await rowState(p, HOST_PEER), '공유 일시 중지됨');
    assert.deepEqual(await toasts(p), []);

    // Commands that nobody saw the result of: not a success, not a failure and not an end.
    await mark(true);
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.asked = [];
      TD.mock.invoke = async (cmd, args) => {
        if (window.blind && ['set_host_privacy_paused', 'disconnect_host_session'].includes(cmd)) {
          asked.push([cmd, args.paused]);
          throw '[td:host.unchecked] The result could not be checked';
        }
        return invoke(cmd, args);
      };
      window.blind = true;
    });
    for (const button of ['#host-privacy-btn', '#host-disconnect-btn']) {
      await clearToasts(p);
      await p.click(button);
      await toast(p, '요청을 보냈지만 결과를 확인하지 못했습니다');
      assert.doesNotMatch((await toasts(p)).join(), /못했습니다 · 요청|일시 중지했습니다|끊었습니다|끝났습니다|PARENTS/);
      await p.locator(button + ':not([aria-busy]):enabled').waitFor();
      assert.equal(await p.locator('#host-live-badges [data-badge="unchecked"]').isVisible(), true);
    }
    assert.deepEqual(await p.evaluate(() => asked), [['set_host_privacy_paused', true], ['disconnect_host_session', undefined]]);
    // Ended while it was marked: the message does not say whose connection it was.
    await p.evaluate(() => { window.blind = false; });
    await clearToasts(p);
    await p.click('#host-disconnect-btn');
    await toast(p, '원격 연결을 끊었습니다');
    assert.doesNotMatch((await toasts(p)).join(), /PARENTS/);

    // Nobody was connected: a warning only if remote access was on.
    await mark(true);
    await p.locator('#host-live.paused').waitFor();
    assert.equal(await text(p, '#host-live .hl-label'), '연결 상태를 확인할 수 없음');
    assert.equal(await text(p, '#host-live .hl-note'), '누가 연결되어 있을 수 있습니다');
    assert.equal(await p.locator('#host-privacy-btn').isVisible(), true);
    assert.equal(await p.locator('#host-disconnect-btn').isVisible(), false);
    assert.doesNotMatch(await palette(), /원격 연결 끊기/);
    await noOverflow(p, 'maybe strip', ['#host-live', '.table']);
    await p.evaluate(() => TD.mock.simulateHostStop());
    await mark(true);
    await p.locator('#host-live.neutral').waitFor();
    assert.equal(await text(p, '#host-live .hl-label'), '연결 상태를 확인할 수 없음');
    assert.equal(await p.locator('#host-live .hl-note').isVisible(), false);
    assert.equal(await p.locator('#host-live .hl-dot.warn').count(), 0);
    await mark(false);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
  } finally { await p.context().close(); }

  // The answer of a settings command that is older than the mark does not take it away.
  const late = await launcher(browser);
  try {
    await late.evaluate(peer => {
      const invoke = TD.mock.invoke;
      window.held = [];
      TD.mock.invoke = async (cmd, args) => {
        const answer = await invoke(cmd, args);
        if (cmd !== 'set_allow_host_curtain' && cmd !== 'set_host_disarm_at') return answer;
        const old = JSON.parse(JSON.stringify(answer));
        await new Promise(done => held.push(done));
        return old;
      };
      TD.mock.simulateHost(peer, { privacyPaused: true });
    }, HOST_PEER);
    const answered = async (click, done) => {
      await late.evaluate(() => TD.mock.simulateUnchecked(false));
      await click();
      await late.waitForFunction(() => held.length === 1);
      await late.evaluate(() => TD.mock.simulateUnchecked(true));
      await late.evaluate(() => held.pop()());
      await done();
      assert.equal(await late.locator('#host-live-badges .bdg').innerText(), '연결 상태를 확인할 수 없음');
      assert.equal(await rowState(late, HOST_PEER), '확인할 수 없음');
      // What the window knows, whether or not it has been drawn since.
      if (!(await late.locator('#settings-panel').isVisible())) assert.match(await palette(late), /원격 연결 끊기/);
    };
    await hostSettings(late);
    await answered(() => late.click('#sw-allowHostCurtain'), () => late.locator('#sw-allowHostCurtain[aria-checked="true"]:not([aria-busy])').waitFor());
    await late.evaluate(() => TD.settings.close());
    await late.locator('#settings-panel').waitFor({ state: 'detached' });
    await late.evaluate(() => {
      const set = TD.ipc.setHostDisarmAt(Math.floor(Date.now() / 1000) + 3600);
      const wait = setInterval(() => { if (held.length) { clearInterval(wait); held.pop()(); } }, 10);
      return set;
    });
    await late.locator('#disarm-chip').waitFor();
    await clearToasts(late);
    await answered(() => late.click('#disarm-chip'), () => toast(late, '자동 해제 시간을 1시간 연장했습니다'));
  } finally { await late.context().close(); }

  // A session and the mark that arrive while the first state is still on its way are not lost.
  const ctx = await context(browser, errors, { viewport: { width: 960, height: 640 } });
  const early = await ctx.newPage();
  try {
    await early.addInitScript(peer => {
      localStorage.setItem('td.mock.prefs', JSON.stringify({ language: 'ko', theme: 'dark' }));
      localStorage.removeItem('td.theme'); // only the state tells it
      let mock, first = true;
      window.TD = {};
      Object.defineProperty(window.TD, 'mock', {
        get: () => mock,
        set(value) {
          mock = value;
          const invoke = value.invoke;
          value.invoke = async (cmd, args) => {
            const answer = await invoke(cmd, args);
            if (cmd !== 'get_app_state') return answer;
            // The second reading takes a while. Nothing may be drawn from the first one.
            if (!first) {
              if (window.fail === undefined) await new Promise(done => { window.answer = done; });
              if (window.fail) { window.failed = (window.failed || 0) + 1; throw 'The service does not answer'; }
              return answer;
            }
            first = false;
            const old = JSON.parse(JSON.stringify(answer));
            mock.simulateHost(peer);
            mock.simulateUnchecked(true);
            return old;
          };
        },
      });
    }, HOST_PEER);
    await early.goto(origin + '/index.html?mock=1');
    await early.waitForFunction(() => window.answer);
    assert.equal(await early.evaluate(() => document.body.classList.contains('is-loading')), true, 'the old state is not drawn');
    await early.evaluate(() => answer());
    await early.locator('#host-live-badges [data-badge="unchecked"]').waitFor();
    assert.equal(await text(early, '#host-live .hl-name'), 'PARENTS-PC');
    // It cannot be read again: as if the first reading had failed.
    await early.reload();
    await early.waitForFunction(() => window.answer);
    await early.evaluate(() => { window.fail = true; answer(); });
    await early.waitForFunction(() => !document.body.classList.contains('is-loading'));
    assert.match(await early.locator('body').innerText(), /앱 상태를 불러오지 못했습니다/);
    // It is tried again by itself, also when that fails once more.
    await early.waitForFunction(() => window.failed >= 3, null, { timeout: 20000 });
    await early.evaluate(() => { window.fail = false; });
    await early.locator('#notice').waitFor({ state: 'hidden' });
    await early.locator('#list > .prow[data-peer]').first().waitFor();
    assert.equal(await early.evaluate(() => document.documentElement.dataset.theme), 'dark', 'the saved settings as well');

    // Something changes during every reading: what is drawn then may be old, so it is marked.
    const busy = await ctx.newPage();
    await busy.addInitScript(peer => {
      let mock, reads = 0;
      window.TD = {};
      Object.defineProperty(window.TD, 'mock', {
        get: () => mock,
        set(value) {
          mock = value;
          const invoke = value.invoke;
          value.invoke = async (cmd, args) => {
            const answer = await invoke(cmd, args);
            if (cmd !== 'get_app_state') return answer;
            const old = JSON.parse(JSON.stringify(answer));
            reads += 1;
            if (reads === 1) mock.simulateHost(peer, { privacyPaused: true });
            else if (reads <= 4) mock.simulateHostPrivacy(null, reads === 3);
            else if (reads === 5) throw 'pipe busy'; // the reading for what was missed: no event follows it
            else await new Promise(done => { window.answer = done; });
            return old;
          };
        },
      });
    }, HOST_PEER);
    await busy.goto(origin + '/index.html?mock=1');
    await busy.waitForFunction(() => window.answer);
    await busy.locator('#host-live-badges [data-badge="unchecked"]').waitFor();
    assert.equal(await busy.locator('#host-live-badges [data-badge="paused"]').count(), 0);
    await busy.evaluate(() => answer());
    await busy.locator('#host-live-badges [data-badge="unchecked"]').waitFor({ state: 'detached' });
    assert.equal(await busy.locator('#host-privacy-btn').getAttribute('aria-pressed'), 'false');
  } finally { await ctx.close(); }
}

/* ---------- Feature 5: hide PCs from the launcher list ---------- */
const OFFLINE_PEER = 'oN1w4ECNTRL'; // OLD-WIN10-NAS: the one offline PC of the default mock tailnet
const ALL_PEERS = ['nT7kQ2CNTRL', 'pL3x9ACNTRL', 'hT0v8CCNTRL', HOST_PEER, OFFLINE_PEER];
/* A notice of the backend goes to every window. It is shown once, by the viewer of its connection, and never as raw text. */
async function serviceAlerts(browser) {
  const REJECTED = { level: 'warning', code: 'internal', message: 'Remote operation rejected' };
  const NO_SERVICE = { level: 'warning', code: 'serviceUnavailable', message: 'Service unavailable. Showing local desktop status.' };
  const expected = {
    ko: ['상대 PC가 요청을 처리하지 못했습니다', 'TailnetDeskSvc 서비스에 연결할 수 없습니다'],
    en: ['The other PC couldn’t carry out the request', "Can't connect to the TailnetDeskSvc service"],
    zh: ['对方电脑未能处理该请求', '无法连接到 TailnetDeskSvc 服务'],
    ja: ['相手の PC が要求を処理できませんでした', 'TailnetDeskSvc サービスに接続できません'],
  };
  const told = async (p, ...alerts) => {
    await clearToasts(p);
    await p.evaluate(alerts => { for (const alert of alerts) TD.mock.emit('tailnet://service-alert', alert); }, alerts);
    await p.waitForTimeout(100);
    return (await toasts(p)).sort();
  };
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const [rejected, noService] = expected[language];
    const both = [rejected, noService].sort();
    const { p: v, sid } = await viewer(browser, { language });
    assert.deepEqual(await told(v, { ...REJECTED, sessionId: sid }, NO_SERVICE), both, language);
    // Reworded in the backend, the code still tells what it is.
    assert.deepEqual(await told(v, { ...NO_SERVICE, message: 'Reworded.' }), [noService], language);
    // The more exact message wins over a code that says little.
    assert.deepEqual(await told(v, { ...REJECTED, sessionId: sid, message: 'Ctrl+Alt+Del could not be sent' }), [await v.evaluate(() => TD.i18n.err('Ctrl+Alt+Del could not be sent'))], language);
    assert.deepEqual(await told(v, { ...REJECTED, sessionId: 'another' }), [], language + ': the connection of another viewer');
    assert.deepEqual(await v.evaluate(() => TD.i18n.missing), [], language);
    await v.context().close();

    const l = await launcher(browser, { language });
    assert.deepEqual(await told(l, { ...REJECTED, sessionId: 'shown' }, NO_SERVICE), both, language + ': no viewer shows it');
    await l.evaluate(() => {
      const session = { sessionId: 'shown', peerId: 'rP5m2DCNTRL', peerName: 'PARENTS-PC', state: 'connected', monitors: [], openMonitorIds: [1] };
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => { const answer = await invoke(cmd, args); return cmd === 'get_app_state' ? { ...answer, viewerSessions: [session] } : answer; };
      TD.mock.emit('tailnet://session-state', session);
    });
    await l.locator('.prow[data-peer="rP5m2DCNTRL"] .state.live').waitFor();
    assert.deepEqual(await told(l, { ...REJECTED, sessionId: 'shown' }), [], language + ': its viewer shows it');
    assert.deepEqual(await told(l, REJECTED, NO_SERVICE), both, language + ': about no connection');
    assert.deepEqual(await l.evaluate(() => TD.i18n.missing), [], language);
    await l.context().close();
  }
  console.log('Notices of the backend: translated, and shown only by the window they are about.');
}

const ready = p => p.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
const hiddenIds = p => p.evaluate(() => TD.ipc.getUiPreferences().then(prefs => prefs.hiddenPeerIds));
const shownPeers = p => p.evaluate(() => TD.$$('#list > .prow:not(.is-hidden)').map(row => row.dataset.peer));
const tuckedPeers = p => p.evaluate(() => TD.$$('#list > .prow.is-hidden').map(row => row.dataset.peer));
const lastHideCall = p => p.evaluate(() => TD.mock.hiddenCalls.at(-1));
/* The "online PCs only" filter: waits for the saved value, not just the redrawn list. */
const onlineOnlySaved = (p, on) => p.waitForFunction(on => TD.launcherState().filter.onlineOnly === on && TD.ipc.getUiPreferences().then(prefs => prefs.launcherFilter.onlineOnly === on), on);
const setHidden = (p, ids) => p.evaluate(ids => TD.ipc.setHiddenPeers(ids).then(prefs => prefs.hiddenPeerIds), ids);
/* Right-click a row; returns the menu's item labels in order. */
async function rowMenu(p, peer) {
  await p.click('#list > .prow[data-peer="' + peer + '"] .cell-name', { button: 'right' });
  await p.locator('#row-ctx').waitFor();
  return (await p.locator('#row-ctx [role="menuitem"]').allInnerTexts()).map(label => label.trim());
}
const menuItem = (p, label) => p.locator('#row-ctx [role="menuitem"]', { hasText: label });
const closeMenu = async p => { await p.keyboard.press('Escape'); await p.locator('#row-ctx').waitFor({ state: 'detached' }); };
const toastAction = (p, label) => p.locator('.toasts .toast .btn', { hasText: label });
/* What the quiet footer shows right now. */
const footer = p => p.evaluate(() => ({
  hidden: TD.$('#hidden-bar').hidden, toggle: TD.$('#hidden-toggle').textContent, expanded: TD.$('#hidden-toggle').getAttribute('aria-expanded'),
  restoreAll: !TD.$('#hidden-restore-all').hidden, count: TD.$('#count').textContent,
}));
const NO_FOOTER = { hidden: true, toggle: '숨긴 PC 0대 보기', expanded: 'false', restoreAll: false, count: '5 / 5대' };

async function peerHiding(browser) {
  const p = await launcher(browser);
  try {
    // Nothing hidden: the footer takes no room and the list is what it always was.
    assert.deepEqual(await hiddenIds(p), []);
    assert.deepEqual(await footer(p), NO_FOOTER);
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    assert.equal(await p.locator('#list > :not(.prow)').count(), 0);
    assert.equal(await p.locator('#list .prow.is-hidden').count(), 0);
    assert.deepEqual(await p.evaluate(() => [
      TD.$('#hidden-bar').getBoundingClientRect().height,
      Math.round(TD.$('.table').getBoundingClientRect().bottom - TD.$('#list').getBoundingClientRect().bottom),
      getComputedStyle(TD.$('.thead')).gridTemplateColumns.split(' ').length, TD.$$('#list .prow .acts > *').length,
    ]), [0, 0, 5, 10], 'no extra bar, column or row button');
    assert.equal(await p.evaluate(() => TD.$('#hidden-bar').previousElementSibling.id + '<' + TD.$('#hidden-bar').parentElement.className), 'empty<table');

    // Row menu: hide sits after "IP 복사" and the access rules, each behind its own separator. The online-only filter is not in it: it is about the whole list.
    assert.deepEqual(await rowMenu(p, HOST_PEER), ['원격 연결', '보기 전용 연결', '별칭 설정…', 'IP 복사', '수신 규칙\n기본 설정 사용', '목록 맨 위에 고정', '목록에서 숨기기']);
    assert.equal(await menuItem(p, '목록에서 숨기기').locator('.i-eye-off').count(), 1);
    assert.equal(await p.locator('#row-ctx .i-activity').count(), 0);
    assert.equal(await p.evaluate(() => TD.$$('#row-ctx > :is(button, [role=separator])').map(el => (el.getAttribute('role') === 'separator' ? '-' : 'x')).join('')), 'xx-x-x-x-xx-xx');
    await noOverflow(p, 'row menu', ['#row-ctx']);
    await p.keyboard.press('End'); // arrow keys reach the new entries
    await p.keyboard.press('Enter');
    await p.locator('#row-ctx').waitFor({ state: 'detached' });

    // Hidden: gone from the list, a toast with [실행 취소], and the quiet footer.
    await toast(p, 'PARENTS-PC 항목을 목록에서 숨겼습니다');
    assert.deepEqual(await lastHideCall(p), { cmd: 'set_peer_hidden', peerId: HOST_PEER, hidden: true });
    assert.deepEqual(await hiddenIds(p), [HOST_PEER]);
    assert.deepEqual(await shownPeers(p), ALL_PEERS.filter(id => id !== HOST_PEER));
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 1대 보기', expanded: 'false', restoreAll: false, count: '4 / 4대' });
    assert.equal(await p.locator('#list .prow.is-hidden').count(), 0, 'collapsed by default');
    assert.equal(await p.evaluate(() => document.activeElement.dataset.peer), OFFLINE_PEER, 'focus moves to the row that took its place');
    assert.equal(await p.evaluate(() => JSON.parse(localStorage.getItem('td.mock.prefs')).hiddenPeerIds.join()), HOST_PEER);
    assert.equal(await toastAction(p, '실행 취소').count(), 1);
    assert.ok(await p.evaluate(() => TD.$('.toasts .toast').getBoundingClientRect().bottom <= TD.$('#hidden-bar').getBoundingClientRect().top), 'the toast does not cover the footer');
    await noOverflow(p, 'footer', ['#hidden-bar', '.table']);
    // Undo.
    await toastAction(p, '실행 취소').click();
    await toast(p, '실행 취소했습니다');
    assert.deepEqual(await lastHideCall(p), { cmd: 'set_peer_hidden', peerId: HOST_PEER, hidden: false });
    assert.deepEqual(await hiddenIds(p), []);
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    assert.deepEqual(await footer(p), NO_FOOTER);
    assert.equal(await toastAction(p, '실행 취소').count(), 0);

    // A PC with a live session cannot be hidden, and one that was hidden shows up while it is connected.
    await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-live').waitFor();
    assert.deepEqual(await rowMenu(p, HOST_PEER), ['원격 연결', '보기 전용 연결', '별칭 설정…', 'IP 복사', '수신 규칙\n기본 설정 사용', '목록 맨 위에 고정']);
    await closeMenu(p);
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'disconnected' }), HOST_PEER);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    await rowMenu(p, HOST_PEER);
    await menuItem(p, '목록에서 숨기기').click();
    await p.locator('#hidden-bar').waitFor();
    await clearToasts(p);
    await p.evaluate(peer => TD.mock.simulateHost(peer), HOST_PEER);
    await p.locator('#host-live').waitFor();
    assert.equal(await text(p, '#host-live .hl-name'), 'PARENTS-PC', 'the strip never hides');
    assert.equal(await rowState(p, HOST_PEER), '내 PC 제어 중');
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    assert.deepEqual(await footer(p), NO_FOOTER);
    assert.deepEqual(await hiddenIds(p), [HOST_PEER], 'the preference itself is untouched');
    assert.deepEqual(await rowMenu(p, HOST_PEER), ['원격 연결', '보기 전용 연결', '별칭 설정…', 'IP 복사', '수신 규칙\n기본 설정 사용', '목록에 다시 표시']);
    await closeMenu(p);
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'disconnected' }), HOST_PEER);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    assert.deepEqual(await shownPeers(p), ALL_PEERS.filter(id => id !== HOST_PEER), 'hidden again once the session is over');
    await clearToasts(p);

    // Expand: muted rows under a caption, one [다시 표시] each, and [모두 다시 표시] in the footer.
    await p.click('#hidden-toggle');
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 접기', expanded: 'true', restoreAll: true, count: '5 / 5대' });
    assert.equal((await text(p, '#hidden-restore-all')).trim(), '모두 다시 표시');
    assert.deepEqual(await tuckedPeers(p), [HOST_PEER]);
    assert.equal(await text(p, '#hidden-cap'), '숨긴 PC 1대');
    assert.deepEqual(await p.evaluate(peer => {
      const row = TD.$('#list > .prow.is-hidden[data-peer="' + peer + '"]');
      return [TD.$('#hidden-cap').nextElementSibling === row, row.querySelectorAll('.acts > *').length, row.querySelector('.acts .btn').textContent, row.querySelectorAll('.state, .ib').length,
        row.getAttribute('aria-label'), row.querySelector('.acts .btn').getAttribute('aria-label'), Number(getComputedStyle(row.querySelector('.cell-name')).opacity) < 1];
    }, HOST_PEER), [true, 1, '다시 표시', 0, 'PARENTS-PC · 숨김, 온라인 · 중계', 'PARENTS-PC 목록에 다시 표시', true]);
    assert.equal(await p.locator('#list > .prow:not(.is-hidden) .acts .btn').count(), 0, 'visible rows keep their icon buttons only');
    await noOverflow(p, 'expanded hidden rows', ['#hidden-bar', '.table', '#list > .prow.is-hidden', '#list > .prow.is-hidden .acts']);
    // Right-click restore.
    assert.deepEqual(await rowMenu(p, HOST_PEER), ['원격 연결', '보기 전용 연결', '별칭 설정…', 'IP 복사', '수신 규칙\n기본 설정 사용', '목록에 다시 표시']);
    assert.equal(await menuItem(p, '목록에 다시 표시').locator('.i-plus').count(), 1);
    await menuItem(p, '목록에 다시 표시').click();
    await toast(p, 'PARENTS-PC 항목을 목록에 다시 표시합니다');
    assert.deepEqual(await lastHideCall(p), { cmd: 'set_peer_hidden', peerId: HOST_PEER, hidden: false });
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    assert.deepEqual(await footer(p), NO_FOOTER);
    assert.equal(await toastAction(p, '실행 취소').count(), 0);
    assert.equal(await p.evaluate(() => TD.launcherState().hidden.open), false, 'the section closes with its last row');

    // Inline [다시 표시]: one row comes back, the section stays open for the rest.
    assert.deepEqual(await setHidden(p, [HOST_PEER, 'pL3x9ACNTRL']), [HOST_PEER, 'pL3x9ACNTRL']);
    await p.locator('#hidden-bar').waitFor();
    assert.equal((await footer(p)).toggle, '숨긴 PC 2대 보기');
    await p.click('#hidden-toggle');
    assert.deepEqual(await tuckedPeers(p), ['pL3x9ACNTRL', HOST_PEER]); // list order, not the order they were hidden in
    await clearToasts(p);
    await p.click('#list > .prow.is-hidden[data-peer="pL3x9ACNTRL"] .acts .btn');
    await toast(p, 'STUDY-LAPTOP 항목을 목록에 다시 표시합니다');
    assert.deepEqual(await hiddenIds(p), [HOST_PEER]);
    assert.deepEqual(await tuckedPeers(p), [HOST_PEER]);
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 접기', expanded: 'true', restoreAll: true, count: '5 / 5대' });
    assert.equal(await p.evaluate(() => document.activeElement.dataset.fk), HOST_PEER + ':unhide', 'focus goes to the next [다시 표시]');
    // A hidden row still connects on a double click (the dialog opens).
    await p.dblclick('#list > .prow.is-hidden[data-peer="' + HOST_PEER + '"] .cell-name');
    await p.locator('.dlg.connect').waitFor();
    await p.keyboard.press('Escape');
    await p.locator('.dlg.connect').waitFor({ state: 'detached' });
    // Collapse.
    await p.click('#hidden-toggle');
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 1대 보기', expanded: 'false', restoreAll: false, count: '4 / 4대' });
    assert.deepEqual(await tuckedPeers(p), []);

    // Online PCs only, from Ctrl+K: a filter, so the hidden list stays as it is.
    await clearToasts(p);
    await p.keyboard.press('Control+K');
    await p.keyboard.type('온라인 PC만');
    await p.keyboard.press('Enter');
    await onlineOnlySaved(p, true);
    assert.deepEqual(await hiddenIds(p), [HOST_PEER]);
    assert.deepEqual(await shownPeers(p), ['nT7kQ2CNTRL', 'pL3x9ACNTRL', 'hT0v8CCNTRL']);
    assert.equal(await p.locator('#list > .prow.off').count(), 0);
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 1대 보기', expanded: 'false', restoreAll: false, count: '3 / 4대' });
    assert.deepEqual(await p.locator('#filter-strip-host .lf-chip-text').allInnerTexts(), ['온라인만']);
    // Ctrl+K switches the same filter off again.
    await p.keyboard.press('Control+K');
    await p.keyboard.type('온라인 PC만');
    assert.deepEqual(await p.locator('.pal-it strong').allInnerTexts(), ['온라인 PC만 보기']);
    await p.keyboard.press('Enter');
    await onlineOnlySaved(p, false);
    assert.equal(await p.locator('#filter-strip-host .lf-chip').count(), 0);
    assert.deepEqual(await hiddenIds(p), [HOST_PEER]);
    assert.deepEqual(await shownPeers(p), ALL_PEERS.filter(id => id !== HOST_PEER));

    // Search: hidden PCs stay out of the matches; the footer says when some of them match.
    await setHidden(p, [HOST_PEER, OFFLINE_PEER]);
    await p.fill('#q', 'parents');
    assert.deepEqual(await shownPeers(p), []);
    assert.equal(await p.locator('#empty').isVisible(), true);
    assert.equal(await text(p, '#empty-title'), '검색 결과 없음');
    assert.deepEqual(await footer(p), { hidden: false, toggle: '검색어와 일치하는 숨긴 PC 1대 보기', expanded: 'false', restoreAll: false, count: '0 / 3대' });
    await p.click('#hidden-toggle');
    assert.deepEqual(await tuckedPeers(p), [HOST_PEER]);
    assert.equal(await text(p, '#hidden-cap'), '숨긴 PC 1대');
    assert.equal(await p.locator('#empty').isHidden(), true);
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 접기', expanded: 'true', restoreAll: true, count: '1 / 5대' });
    await p.click('#hidden-toggle');
    await p.fill('#q', 'office');
    assert.deepEqual(await shownPeers(p), ['nT7kQ2CNTRL']);
    assert.equal((await footer(p)).toggle, '숨긴 PC 2대 보기', 'no hidden match: the plain total');
    await p.fill('#q', '');
    // Ctrl+K lists a hidden PC only when it is searched for, and says so.
    await p.keyboard.press('Control+K');
    assert.equal(await p.locator('.pal-it', { hasText: 'PARENTS-PC' }).count(), 0);
    await p.keyboard.type('parents');
    assert.match(await p.locator('.pal-it', { hasText: 'PARENTS-PC' }).locator('small').innerText(), /^숨김 · /);
    await p.keyboard.press('Escape');

    // Reload: the hidden list and the collapsed footer come back.
    await p.reload();
    await ready(p);
    assert.deepEqual(await hiddenIds(p), [HOST_PEER, OFFLINE_PEER]);
    assert.deepEqual(await shownPeers(p), ['nT7kQ2CNTRL', 'pL3x9ACNTRL', 'hT0v8CCNTRL']);
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 2대 보기', expanded: 'false', restoreAll: false, count: '3 / 3대' });
    // An unrelated settings write keeps it.
    await p.evaluate(async () => { const prefs = await TD.ipc.getUiPreferences(); await TD.ipc.updateUiPreferences({ ...prefs, closeToTray: !prefs.closeToTray }); });
    assert.deepEqual(await hiddenIds(p), [HOST_PEER, OFFLINE_PEER]);
    assert.deepEqual(await shownPeers(p), ['nT7kQ2CNTRL', 'pL3x9ACNTRL', 'hT0v8CCNTRL']);

    // [모두 다시 표시] from the expanded footer, and its undo.
    await p.click('#hidden-toggle');
    await p.click('#hidden-restore-all');
    await toast(p, '숨긴 PC 2대를 모두 다시 표시합니다');
    assert.deepEqual(await lastHideCall(p), { cmd: 'set_hidden_peers', peerIds: [] });
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    assert.deepEqual(await footer(p), NO_FOOTER);
    await toastAction(p, '실행 취소').click();
    await toast(p, '실행 취소했습니다');
    assert.deepEqual(await hiddenIds(p), [HOST_PEER, OFFLINE_PEER]);
    assert.equal((await footer(p)).toggle, '숨긴 PC 2대 보기');
    await clearToasts(p);

    // Every PC hidden: a prompt inside the list instead of a blank table.
    assert.deepEqual(await setHidden(p, ALL_PEERS), ALL_PEERS);
    await p.locator('#hidden-empty').waitFor();
    assert.deepEqual(await p.evaluate(() => ({
      inList: TD.$('#hidden-empty').parentElement.id, title: TD.$('#hidden-empty .empty-title').textContent,
      buttons: TD.$$('#hidden-empty button').map(b => b.textContent), rows: TD.$$('#list .prow').length,
      list: TD.$('#list').hidden, empty: TD.$('#empty').hidden, head: TD.$('.thead').hidden, footer: TD.$('#hidden-bar').hidden,
    })), { inList: 'list', title: '모든 PC를 숨겼습니다', buttons: ['숨긴 PC 5대 보기', '모두 다시 표시'], rows: 0, list: false, empty: true, head: true, footer: true });
    assert.ok(await p.evaluate(() => { const a = TD.$('#hidden-empty').getBoundingClientRect(), b = TD.$('#list').getBoundingClientRect(); return a.height > 200 && Math.abs((a.top + a.bottom) / 2 - (b.top + b.bottom) / 2) < 12; }), 'the prompt fills the list area');
    await noOverflow(p, 'all-hidden prompt', ['#hidden-empty', '.hidden-empty-acts', '.table']);
    // Survives a reload, so nobody is left with an empty window.
    await p.reload();
    await ready(p);
    await p.locator('#hidden-empty').waitFor();
    // [숨긴 PC 5대 보기] opens the section; collapsing returns to the prompt, with focus on the matching button each time.
    await p.click('#hidden-empty-show');
    assert.deepEqual(await tuckedPeers(p), ['nT7kQ2CNTRL', 'pL3x9ACNTRL', 'hT0v8CCNTRL', HOST_PEER, OFFLINE_PEER]);
    assert.equal(await p.locator('#hidden-empty').count(), 0);
    assert.equal(await p.locator('.thead').isVisible(), true);
    assert.deepEqual(await footer(p), { hidden: false, toggle: '숨긴 PC 접기', expanded: 'true', restoreAll: true, count: '5 / 5대' });
    assert.equal(await p.evaluate(() => document.activeElement.id), 'hidden-toggle');
    await p.keyboard.press('Enter');
    await p.locator('#hidden-empty').waitFor();
    assert.equal(await p.evaluate(() => document.activeElement.id), 'hidden-empty-show');
    // [모두 다시 표시] in the prompt brings the whole table back.
    await p.click('#hidden-empty-restore');
    await toast(p, '숨긴 PC 5대를 모두 다시 표시합니다');
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    assert.equal(await p.locator('#hidden-empty').count(), 0);
    assert.deepEqual(await footer(p), NO_FOOTER);
    assert.deepEqual(await hiddenIds(p), []);
    await clearToasts(p);

    // The stored list is normalised like the native one: trimmed, de-duplicated in order, no blanks, control characters or over-long ids, 256 at most.
    assert.deepEqual(await setHidden(p, ['  ' + HOST_PEER + ' ', HOST_PEER, '', '   ', 'bad\u0007id', 'x'.repeat(129), 'x'.repeat(128), 7, null, OFFLINE_PEER]), [HOST_PEER, 'x'.repeat(128), OFFLINE_PEER]);
    const many = Array.from({ length: 300 }, (_, i) => 'gone-' + i);
    assert.deepEqual(await setHidden(p, many), many.slice(0, 256));
    // Ids of PCs that are not in the list show nothing at all.
    assert.deepEqual(await footer(p), NO_FOOTER);
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    // With the list full, hiding one more is refused in words rather than silently.
    await rowMenu(p, HOST_PEER);
    await menuItem(p, '목록에서 숨기기').click();
    await toast(p, '숨긴 PC가 너무 많아 더 숨길 수 없습니다');
    assert.deepEqual(await shownPeers(p), ALL_PEERS);
    assert.equal((await hiddenIds(p)).length, 256);
    await setHidden(p, []);
  } finally { await p.context().close(); }

  // Many PCs: a long hidden list opens in view, one undo restores exactly that list, and the online-only filter leaves it alone.
  const big = await launcher(browser, { query: '&scenario=stress' });
  try {
    const total = await big.locator('#list > .prow').count();
    const offline = await big.evaluate(() => TD.$$('#list > .prow.off').map(row => row.dataset.peer));
    assert.ok(total > 40 && offline.length >= 3, total + ' PCs, ' + offline.length + ' offline');
    const before = ['nT7kQ2CNTRL', ...offline];
    assert.deepEqual(await setHidden(big, before), before);
    await big.locator('#hidden-bar').waitFor();
    assert.equal(await big.locator('#list > .prow.off').count(), 0);
    const left = total - offline.length - 1;
    assert.deepEqual(await footer(big), { hidden: false, toggle: '숨긴 PC ' + (offline.length + 1) + '대 보기', expanded: 'false', restoreAll: false, count: left + ' / ' + left + '대' });
    await big.click('#hidden-toggle');
    assert.equal(await big.locator('#list > .prow.is-hidden').count(), offline.length + 1);
    assert.ok(await big.evaluate(() => { const row = TD.$$('#list > .prow.is-hidden')[2].getBoundingClientRect(), list = TD.$('#list').getBoundingClientRect(); return row.bottom <= list.bottom + 1 && row.top >= list.top - 1; }), 'the opened section scrolls into view');
    await noOverflow(big, 'long list with hidden rows', ['#hidden-bar', '.table', '#list > .prow.is-hidden .acts']);
    await big.click('#hidden-restore-all');
    await toast(big, '숨긴 PC ' + before.length + '대를 모두 다시 표시합니다');
    assert.deepEqual(await hiddenIds(big), []);
    assert.equal(await big.locator('#list > .prow').count(), total);
    await toastAction(big, '실행 취소').click();
    await toast(big, '실행 취소했습니다');
    assert.deepEqual(await lastHideCall(big), { cmd: 'set_hidden_peers', peerIds: before });
    assert.deepEqual(await hiddenIds(big), before);
    // Online PCs only, from Ctrl+K.
    assert.deepEqual(await setHidden(big, ['nT7kQ2CNTRL']), ['nT7kQ2CNTRL']);
    await big.waitForFunction(n => TD.$$('#list > .prow.off').length === n, offline.length);
    await big.keyboard.press('Control+K');
    await big.keyboard.type('온라인 PC만');
    await big.keyboard.press('Enter');
    await onlineOnlySaved(big, true);
    assert.equal(await big.locator('#list > .prow.off').count(), 0);
    assert.deepEqual(await hiddenIds(big), ['nT7kQ2CNTRL']);
    assert.deepEqual(await footer(big), { hidden: false, toggle: '숨긴 PC 1대 보기', expanded: 'false', restoreAll: false, count: left + ' / ' + (total - 1) + '대' });
    // Do not offer an empty drawer when all hidden PCs are outside the active filter.
    await big.click('#hidden-toggle');
    await setHidden(big, [offline[0]]);
    await big.locator('#hidden-bar').waitFor({ state: 'hidden' });
    assert.deepEqual(await tuckedPeers(big), []);
    assert.equal((await footer(big)).expanded, 'false');
    assert.deepEqual(await hiddenIds(big), [offline[0]]);
  } finally { await big.context().close(); }

  // A save that fails says so and changes nothing.
  const failing = await launcher(browser, { query: '&preffail=1' });
  try {
    await rowMenu(failing, HOST_PEER);
    await menuItem(failing, '목록에서 숨기기').click();
    await toast(failing, '설정을 저장하지 못했습니다');
    assert.deepEqual(await shownPeers(failing), ALL_PEERS);
    assert.equal(await failing.locator('#hidden-bar').isHidden(), true);
  } finally { await failing.context().close(); }
}

/* ---------- 4 locales x light / dark ---------- */
const UNCHECKED = {
  ko: ['연결 상태를 확인할 수 없음', '누가 연결되어 있을 수 있습니다'],
  en: ['Connection can’t be checked', 'Someone may be connected'],
  zh: ['无法确认连接状态', '可能有人已连接'],
  ja: ['接続状態を確認できません', '誰かが接続している可能性があります'],
};
async function locales(browser) {
  const expected = {
    ko: ['내 PC에 연결 중', '공유 일시 중지', '연결 끊기', '원격 해상도', '상대가 화면 공유를 일시 중지했습니다'],
    en: ['Connected to this PC', 'Pause sharing', 'Disconnect', 'Remote resolution', 'The remote user paused screen sharing'],
    zh: ['正在连接到本机', '暂停共享', '断开连接', '远程分辨率', '对方已暂停屏幕共享'],
    ja: ['このPCに接続中', '共有を一時停止', '切断', 'リモート解像度', '相手が画面共有を一時停止しました'],
  };
  // Hiding: [row menu hide, online-only filter, footer collapsed (2), footer expanded, restore all, inline restore, search match (1), all-hidden title, undo]
  const hiding = {
    ko: ['목록에서 숨기기', '온라인 PC만 보기', '숨긴 PC 2대 보기', '숨긴 PC 접기', '모두 다시 표시', '다시 표시', '검색어와 일치하는 숨긴 PC 1대 보기', '모든 PC를 숨겼습니다', '실행 취소'],
    en: ['Hide from list', 'Show online PCs only', 'Show hidden PCs (2)', 'Collapse hidden PCs', 'Show all again', 'Unhide', 'Show hidden PCs matching your search (1)', 'All PCs are hidden', 'Undo'],
    zh: ['从列表中隐藏', '仅显示在线电脑', '查看已隐藏的电脑(2 台)', '收起已隐藏的电脑', '全部重新显示', '重新显示', '查看与搜索匹配的已隐藏电脑(1 台)', '所有电脑均已隐藏', '撤销'],
    ja: ['一覧から非表示', 'オンラインPCのみ表示', '非表示のPCを表示(2 台)', '非表示のPCを折りたたむ', 'すべて再表示', '再表示', '検索に一致する非表示のPCを表示(1 台)', 'すべてのPCが非表示です', '元に戻す'],
  };
  /* Walks every hiding surface once in the page's language, at three window widths. */
  async function hidingTour(p, language, tag) {
    const words = hiding[language];
    const widths = [[960, 640], [640, 520], [480, 480]];
    assert.equal(await p.locator('#hidden-bar').isHidden(), true, tag);
    // Row menu.
    assert.equal((await rowMenu(p, HOST_PEER)).at(-1), words[0], tag);
    await noOverflow(p, tag + ' row menu', ['#row-ctx']);
    await menuItem(p, words[0]).click();
    await p.locator('#hidden-bar').waitFor();
    assert.equal((await toastAction(p, words[8]).innerText()).trim(), words[8], tag);
    await noOverflow(p, tag + ' hide toast', ['.toasts .toast', '#hidden-bar']);
    // The online-only filter from Ctrl+K: on, then off again.
    for (const on of [true, false]) {
      await p.keyboard.press('Control+K');
      await p.keyboard.type(words[1]);
      assert.deepEqual(await p.locator('.pal-it strong').allInnerTexts(), [words[1]], tag);
      await noOverflow(p, tag + ' palette', ['.dlg.palette']);
      await p.keyboard.press('Enter');
      await onlineOnlySaved(p, on);
      if (on) await noOverflow(p, tag + ' filter strip', ['#filter-strip-host', '.table', '#hidden-bar']);
    }
    // A second hidden PC, for the counts below.
    await rowMenu(p, OFFLINE_PEER);
    await menuItem(p, words[0]).click();
    await p.waitForFunction(peer => TD.launcherState().hidden.ids.includes(peer), OFFLINE_PEER);
    await noOverflow(p, tag + ' second hide toast', ['.toasts .toast', '#hidden-bar']);
    await clearToasts(p);
    assert.equal(await text(p, '#hidden-toggle'), words[2], tag);
    for (const [width, height] of widths) {
      await p.setViewportSize({ width, height });
      // Collapsed, a search that matches a hidden PC, then expanded.
      await noOverflow(p, tag + ' footer ' + width, ['#hidden-bar', '.table']);
      await p.fill('#q', 'parents');
      assert.equal(await text(p, '#hidden-toggle'), words[6], tag);
      await noOverflow(p, tag + ' footer search ' + width, ['#hidden-bar', '.table']);
      await p.fill('#q', '');
      await p.click('#hidden-toggle');
      assert.equal(await text(p, '#hidden-toggle'), words[3], tag);
      assert.equal(await text(p, '#hidden-restore-all'), words[4], tag);
      // Rows use content-visibility: auto, so innerText is '' until the frame that first draws them.
      const restore = p.locator('#list > .prow.is-hidden .acts .btn');
      assert.deepEqual(await restore.allTextContents(), [words[5], words[5]], tag);
      for (const button of await restore.elementHandles()) {
        await button.evaluate(el => el.scrollIntoView({ block: 'nearest' }));
        await p.waitForFunction(([el, label]) => el.innerText === label, [button, words[5]], { timeout: 5000 });
      }
      await noOverflow(p, tag + ' hidden rows ' + width, ['#hidden-bar', '.table', '#list > .prow.is-hidden', '#list > .prow.is-hidden .acts', '#hidden-cap']);
      assert.ok(await p.evaluate(() => TD.$$('#list > .prow.is-hidden').every(row => { const a = row.getBoundingClientRect(), b = row.querySelector('.acts .btn').getBoundingClientRect(); return b.left >= a.left && b.right <= a.right + 1 && b.height <= a.height; })), tag + ' [restore] stays inside its row at ' + width);
      await rowMenu(p, HOST_PEER);
      await noOverflow(p, tag + ' hidden row menu ' + width, ['#row-ctx']);
      await closeMenu(p);
      await p.click('#hidden-toggle');
    }
    // Inline restore and the row-menu restore, each with its toast; then everything hidden.
    await p.setViewportSize({ width: 960, height: 640 });
    await p.click('#hidden-toggle');
    await p.click('#list > .prow.is-hidden[data-peer="' + OFFLINE_PEER + '"] .acts .btn');
    await p.waitForFunction(peer => !TD.launcherState().hidden.ids.includes(peer), OFFLINE_PEER);
    await rowMenu(p, HOST_PEER);
    await p.locator('#row-ctx [role="menuitem"]:has(.i-plus)').last().click();
    await p.locator('#hidden-bar').waitFor({ state: 'hidden' });
    await setHidden(p, ALL_PEERS);
    await p.locator('#hidden-empty').waitFor();
    assert.equal(await text(p, '#hidden-empty .empty-title'), words[7], tag);
    assert.deepEqual(await p.locator('#hidden-empty button').allInnerTexts(), [words[2].replace('2', '5'), words[4]], tag);
    for (const [width, height] of widths) {
      await p.setViewportSize({ width, height });
      await noOverflow(p, tag + ' all hidden ' + width, ['#hidden-empty', '.hidden-empty-acts', '.table']);
      assert.ok(await p.evaluate(() => TD.$$('#hidden-empty button').every(b => { const r = b.getBoundingClientRect(); return r.left >= 0 && r.right <= innerWidth && r.width > 40; })), tag + ' prompt buttons fit at ' + width);
    }
    await p.setViewportSize({ width: 960, height: 640 });
    await clearToasts(p);
    await p.click('#hidden-empty-restore');
    await p.locator('#hidden-empty').waitFor({ state: 'detached' });
    await noOverflow(p, tag + ' restore-all toast', ['.toasts .toast']);
    // The "too many" notice, for its wording in this language.
    await setHidden(p, Array.from({ length: 256 }, (_, i) => 'gone-' + i));
    await rowMenu(p, HOST_PEER);
    await menuItem(p, words[0]).click();
    await p.locator('.toasts .toast.warn').waitFor();
    await noOverflow(p, tag + ' full toast', ['.toasts .toast']);
    await setHidden(p, []);
    await clearToasts(p);
    assert.equal(await p.locator('#hidden-bar').isHidden(), true, tag);
  }
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    for (const theme of ['dark', 'light']) {
      const tag = language + '-' + theme;
      // Launcher: strip in every state, the 상태 badges, and the settings row.
      const p = await launcher(browser, { language, theme });
      try {
        assert.equal(await p.evaluate(() => document.documentElement.dataset.theme), theme, tag);
        await hidingTour(p, language, tag);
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
          // The mark is a text in every language, fits, and does not depend on its colour.
          const strip = ['#host-live', '#host-live .hl-main', '#host-live .hl-acts', '.table'];
          await p.evaluate(() => TD.mock.simulateUnchecked(true));
          await p.locator('#host-live-badges [data-badge="unchecked"]').waitFor();
          assert.equal(await text(p, '#host-live-badges .bdg'), UNCHECKED[language][0], tag);
          await noOverflow(p, tag + ' launcher unchecked ' + width, strip);
          await p.evaluate(() => TD.mock.simulateUnchecked(false));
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
        await p.evaluate(() => TD.mock.simulateUnchecked(true));
        for (const width of [960, 720, 480]) {
          await p.setViewportSize({ width, height: 520 });
          assert.deepEqual([await text(p, '#host-live .hl-label'), await text(p, '#host-live .hl-note')], UNCHECKED[language], tag);
          await noOverflow(p, tag + ' nobody known ' + width, ['#host-live', '#host-live .hl-main', '#host-live .hl-acts', '.table']);
        }
        await p.evaluate(() => TD.mock.simulateUnchecked(false));
        assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], tag + ' launcher');
        assert.equal(await p.evaluate(() => TD.i18n.missing.length), 0, tag + ' launcher');
      } finally { await p.context().close(); }

      // Viewer: popover, banner, curtain notices, privacy card, block reasons.
      const [width, height] = theme === 'dark' ? [1280, 800] : [720, 480];
      const v = await viewer(browser, { language, theme, width, height, params: '&hostCurtain=1' });
      try {
        const q = v.p;
        assert.equal(await q.getAttribute('#b-res', 'aria-label'), expected[language][3], tag);
        assert.equal(await q.locator('#b-disc .disc-t').textContent(), { ko: '끊기', en: 'Disconnect', zh: '断开', ja: '切断' }[language], tag);
        await openModes(q);
        await noOverflow(q, tag + ' resolution popover', ['#res-pop', '#tb']);
        // The size comes from the selected screen, not from the window: with a split view these differ.
        assert.match(await q.getAttribute('#res-match', 'data-tip'), {
          ko: /^선택한 패널\(전체화면이면 내 모니터\)/, en: /closest to the selected panel \(or your monitor/, zh: /所选面板\(全屏时/, ja: /^選択したパネル\(全画面なら/,
        }[language], tag);
        assert.ok(await q.evaluate(() => { const r = TD.$('#res-pop').getBoundingClientRect(); return r.top >= 0 && r.bottom <= innerHeight + 1; }), tag + ' popover fits the window');
        await noHz(q, tag + ' resolution popover');
        await q.click('#res-list .res-mode[data-v="1280x720@60"]');
        await q.locator('#res-confirm').waitFor();
        await noOverflow(q, tag + ' confirm banner', ['#res-confirm', '#res-confirm .rc-acts']);
        await noHz(q, tag + ' confirm banner');
        // A refused [유지] keeps the banner; its notice is translated too.
        await q.evaluate(() => { TD.mock.confirmFail = 'hostBusy'; });
        await q.click('#res-keep');
        await q.locator('.toasts .toast.warn').waitFor();
        await q.locator('#res-confirm #res-keep:enabled').waitFor();
        await noOverflow(q, tag + ' confirm banner after a refusal', ['#res-confirm', '#res-confirm .rc-acts']);
        await q.evaluate(() => { TD.mock.confirmFail = null; });
        await clearToasts(q);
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
    const runs = [matchScoring, resolution, uniqueSizes, confirmRetry, confirmTimeout, confirmAnswersLate, failedRollbackIsReported, curtainSetting, curtain, privacyPause, pauseNumbers, pauseMissingAnswer, resumeRefusedText, pauseIsOnOffer, pauseGoesFirst, unconfirmedChange, hostLive, uncheckedConnection, serviceAlerts, peerHiding, locales];
    // TND_CASE=<function name> runs a single case while working on it.
    for (const run of chosen(runs)) await run(browser);
    assert.deepEqual(errors, []);
    console.log('Display and privacy passed: clean width × height mode list (one line per size, no Hz), match viewer, 15 s keep / revert / timeout, ' +
      'confirm bar kept on a transient refusal, restore, blocked states; ' +
      'host curtain setting, toggle and dismissal notices; host pause card with cleared panes and blocked input; ' +
      'launcher host strip, status badges, privacy and disconnect buttons; ' +
      'hide from list with undo, online-only filter (row menu and Ctrl+K), quiet hidden footer, inline and bulk restore, all-hidden prompt, reload persistence; ' +
      '4 locales x light / dark with no missing keys or overflow.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

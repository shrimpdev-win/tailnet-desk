// The real viewer runs in an isolated browser against mock IPC. No remote
// desktop, installed application, network service, or user profile is accessed.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { origin, launch, context } = require('./browser-support.cjs');
const shots = process.env.TND_WORKSPACE_SHOTS;
if (shots) fs.mkdirSync(shots, { recursive: true });
const errors = [];
const hotkey = 'F8';
const panel = '.move-panel[aria-busy="false"]';
const target = id => '.move-screen[data-id="' + id + '"]';
const pane = id => '.pane[data-mon="' + id + '"]';
const badge = id => pane(id) + ' .ptag';
const menu = id => '.monitor-menu [data-op="' + id + '"]';
const state = page => page.evaluate(() => TD.viewerState());
const moves = page => page.evaluate(() => TD.mock.windowMoves);
const shot = async (page, name) => {
  if (shots) await page.screenshot({ path: path.join(shots, name + '.png') });
};
const ready = async page => {
  await page.waitForFunction(() => window.TD?.viewerState?.()?.winIds.length && !document.querySelector('.pane.waiting'));
  await page.waitForFunction(() => document.querySelector('#b-move').getAttribute('aria-label').includes(' · '));
};
const untilOrder = (page, expected) => page.waitForFunction(order => TD.viewerState().winIds.join(',') === order, expected.join(','));
const toolbar = async page => {
  const key = await page.getAttribute('#handle', 'aria-keyshortcuts');
  if (await page.locator('#tb').evaluate(e => e.inert)) {
    await page.keyboard.press(key);
  }
  try {
    await page.locator('#tb:not([inert]) #b-collapse').hover({ timeout: 2500 });
  } catch {
    if (await page.locator('#tb').evaluate(e => e.inert)) await page.keyboard.press(key);
    await page.locator('#tb:not([inert]) #b-collapse').hover();
  }
};

let seq = 0;
async function viewer(ctx, params = '', lang = 'ko', theme) {
  const p = await ctx.newPage();
  if (theme) {
    await p.emulateMedia({ colorScheme: theme });
    await p.addInitScript(({ language, theme }) => {
      localStorage.setItem('td.mock.prefs', JSON.stringify({ language, theme }));
    }, { language: lang, theme });
  }
  const sid = 'sess-workspace-' + ++seq;
  await p.goto(origin + '/viewer.html?mock=1&lang=' + lang + '&sessionId=' + sid + '&monitorId=1&' + params + '&monitors=4');
  if (params.includes('monitors=0')) await p.waitForFunction(() => window.TD?.viewerState?.().display === 'waitingDisplay');
  else await ready(p);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.trace = { input: [], operations: [], monitors: [], frames: [], files: [] };
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'window_move') trace.operations.push(args.operation.kind);
      if (cmd === 'send_session_input') trace.input.push(args.event);
      if (['set_window_monitors','set_session_monitors','open_viewer_window'].includes(cmd)) trace.monitors.push(cmd);
      if (cmd === 'poll_viewer_frame' && !trace.frames.includes(args.monitorId)) trace.frames.push(args.monitorId);
      if (cmd.includes('send_file')) trace.files.push(cmd);
      return invoke(cmd, args);
    };
  });
  return p;
}

async function select(p) {
  await p.keyboard.press(hotkey);
  await p.locator(panel).waitFor();
}

async function inside(p, mid) {
  const result = await p.evaluate(id => {
    const a = document.querySelector('.pane[data-mon="' + id + '"]').getBoundingClientRect();
    const b = document.querySelector('.move-panel').getBoundingClientRect();
    return b.left >= a.left && b.top >= a.top && b.right <= a.right && b.bottom <= a.bottom;
  }, mid);
  assert(result, 'picker escaped source pane ' + mid);
}

async function moving(ctx) {
  const p = await viewer(ctx);
  await p.mouse.click(420, 190);
  await p.mouse.move(915, 521);
  await p.evaluate(() => { trace.input = []; });
  await select(p);
  await inside(p, 1);
  await shot(p, 'move-1-to-3');
  assert.equal(await p.locator('.move-screen.chosen').count(), 0);
  assert.equal(await p.locator('.move-screen').count(), 4);
  assert.deepEqual(await moves(p), []);
  await p.click(target(3));
  await p.locator('.toast.ok .btn').nth(1).waitFor();
  assert.deepEqual(await moves(p), [{ sourceId: 1, destinationId: 3 }]);
  const before = await state(p);
  assert.deepEqual(before.winIds, [1]);
  assert.equal(before.activeMid, 1);
  assert.deepEqual(before.openIds, [1]);
  const trace = await p.evaluate(() => window.trace);
  assert.deepEqual(trace.operations, ['inspect','move']);
  assert.deepEqual(trace.monitors, []);
  assert(!trace.frames.some(mid => mid != null && mid !== 1));
  assert(!trace.input.some(e => e.kind === 'key' || e.kind === 'mouseButton'));
  assert.equal(await p.locator('.pane canvas').count(), 1);
  await p.locator('.toast.ok .btn').nth(1).click();
  await p.waitForFunction(() => TD.mock.windowMoves.length === 2);
  assert.equal((await moves(p))[1].undo, 1);
  await p.keyboard.down(hotkey);
  await p.keyboard.down(hotkey);
  await p.locator(panel).waitFor();
  await p.hover(target(3));
  await p.locator(target(3) + '.chosen').waitFor();
  await p.keyboard.up(hotkey);
  assert.equal((await moves(p)).length, 2);
  await p.click(target(3));
  await p.waitForFunction(() => TD.mock.windowMoves.length === 3);
  assert.deepEqual(await p.evaluate(() => window.trace.operations), ['inspect','move','undo','inspect','move']);
  await p.locator('.toast.ok .btn').first().click();
  await untilOrder(p, [3]);
  await ready(p);
  await select(p);
  await p.keyboard.press('ArrowLeft');
  await p.keyboard.press('Enter');
  await p.waitForFunction(() => TD.mock.windowMoves.length === 4);
  assert.deepEqual((await moves(p)).at(-1), { sourceId: 3, destinationId: 2 });
  await select(p);
  await p.keyboard.press('1');
  await p.waitForFunction(() => TD.mock.windowMoves.length === 5);
  assert.deepEqual((await moves(p)).at(-1), { sourceId: 3, destinationId: 1 });
  await p.close();
  console.log('Move: tap, hold, repeat, click, two keyboard paths, undo, view and hidden-stream isolation passed.');
}

async function foreground(ctx) {
  const p = await viewer(ctx, 'foreground=3');
  await select(p);
  await inside(p, 1);
  assert.equal(await p.getAttribute(target(3), 'aria-current'), 'true');
  assert.equal(await p.getAttribute(target(1), 'aria-current'), 'false');
  assert.equal(await p.locator('.move-screen.chosen').getAttribute('data-id'), '1');
  await shot(p, 'bring-active-window');
  await p.keyboard.press('Enter');
  await p.waitForFunction(() => TD.mock.windowMoves.length === 1);
  assert.deepEqual(await moves(p), [{ sourceId: 3, destinationId: 1 }]);
  await p.locator('.toast.ok .btn').nth(1).click();
  await p.waitForFunction(() => TD.mock.windowMoves.length === 2);
  assert.deepEqual((await moves(p))[1], { undo: 3 });
  await select(p);
  await p.click(target(4));
  await p.waitForFunction(() => TD.mock.windowMoves.length === 3);
  assert.deepEqual((await moves(p))[2], { sourceId: 3, destinationId: 4 });
  // The initial frame can precede the trace hook. Give the idle fallback one poll.
  await p.waitForFunction(() => trace.frames.length > 0);
  assert.deepEqual(await p.evaluate(() => [trace.monitors, trace.frames, TD.viewerState().winIds]), [[], [1], [1]]);
  await p.close();
  const old = await viewer(ctx, 'windowMove=legacy');
  await select(old);
  await old.click(target(2));
  await old.waitForFunction(() => TD.mock.windowMoves.length === 1);
  assert.deepEqual(await moves(old), [{ sourceId: 1, destinationId: 2 }]);
  await old.close();
  const legacy = await viewer(ctx, 'windowMove=legacy&foreground=3');
  await legacy.keyboard.press(hotkey);
  await legacy.locator('.toast.warn').filter({ hasText: '업데이트' }).waitFor();
  assert.deepEqual(await moves(legacy), []);
  await legacy.close();
  console.log('Foreground: off-screen move here, move elsewhere, undo, unchanged streams and legacy fallback passed.');
}

async function guard(ctx) {
  const p = await viewer(ctx);
  for (const y of [100, 156, 239, 380]) {
    await p.mouse.move(130, y);
    await p.mouse.down();
    await p.mouse.move(834, y + 50, { steps: 6 });
    if (y === 156) await p.keyboard.press(hotkey);
    await p.mouse.up();
  }
  await p.waitForFunction(() => trace.input.filter(e => e.kind === 'mouseButton').length === 8);
  assert.deepEqual(await p.evaluate(() => trace.operations), []);
  assert.deepEqual(await p.evaluate(() => trace.input.filter(e => e.kind === 'mouseButton').map(e => e.pressed)),
    [true,false,true,false,true,false,true,false]);
  await p.evaluate(() => { trace.input = []; });
  await select(p);
  await p.keyboard.press('Escape');
  await select(p);
  await p.click(target(1));
  await select(p);
  const current = await p.locator(target(1)).boundingBox();
  await p.mouse.move(current.x + current.width/2, current.y + current.height/2);
  await p.mouse.down();
  await p.mouse.move(4, 340);
  await p.mouse.up();
  assert.equal(await p.locator('.move-panel').count(), 0);
  await select(p);
  await p.mouse.click(4, 322);
  await select(p);
  await p.evaluate(() => window.dispatchEvent(new Event('blur')));
  assert.equal(await p.locator('.move-panel').count(), 0);
  assert.deepEqual(await moves(p), []);
  await p.keyboard.press('Control+Alt+Space');
  await p.locator('#qpal').waitFor();
  await p.keyboard.press('Escape');
  await p.locator('#qpal').waitFor({ state: 'detached' });
  await p.keyboard.press('Control+Alt+Space');
  await p.locator('#qpal').waitFor();
  await p.keyboard.press('Enter');
  await p.waitForFunction(() => TD.mock.runs.length === 1);
  assert.equal(await p.locator('.move-panel').count(), 0);
  await select(p);
  await p.keyboard.press('Escape');
  assert(!await p.evaluate(() => trace.input.some(e => e.kind === 'key' || e.kind === 'mouseButton')));
  await p.evaluate(() => { trace.input = []; });
  await p.keyboard.down('ControlLeft');
  await p.keyboard.down('AltRight');
  await p.keyboard.press('g');
  await p.keyboard.up('AltRight');
  await p.keyboard.up('ControlLeft');
  await p.waitForFunction(() => trace.input.some(e => e.kind === 'key' && !e.pressed));
  assert.equal(await p.locator('.move-panel').count(), 0);
  await select(p);
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
  await p.locator('.move-panel').waitFor({ state: 'detached' });
  assert.deepEqual(await moves(p), []);
  await p.close();

  for (const flag of ['viewOnly=1', 'windowMove=0', 'monitors=1']) {
    const restricted = await viewer(ctx, flag);
    await restricted.keyboard.press(hotkey);
    await restricted.waitForTimeout(120);
    assert.deepEqual(await restricted.evaluate(() => trace.operations), [], flag);
    assert.equal(await restricted.locator('#b-move').getAttribute('aria-disabled'), 'true', flag);
    await restricted.close();
  }
  console.log('Input: ordinary drags, guarded activation, menu keys, cancellation, focus loss, secure desktop and unsupported peers passed.');
}

async function splitEditor(ctx) {
  const p = await viewer(ctx, 'monitors=3', 'ko', 'dark');
  const open = async () => {
    await toolbar(p);
    await p.click('#b-split');
    await p.waitForSelector('#split-pop [data-v="done"]');
  };
  const verify = async () => {
    const controls = p.locator('#split-pop .split-footer button');
    assert.deepEqual(await controls.evaluateAll(els => els.map(el => el.dataset.v)), ['end', 'done']);
    assert.deepEqual(await p.locator('.split-order button').evaluateAll(els => els.map(el => el.dataset.v)), ['layout-reset', 'rotate']);
    const [end, done, reset, rotate] = await Promise.all(['end', 'done', 'layout-reset', 'rotate'].map(
      id => p.locator('#split-pop button[data-v="' + id + '"]').boundingBox()));
    assert.ok(end.x + end.width < done.x && Math.abs(end.y - done.y) < 1);
    assert.ok(rotate.y + rotate.height < done.y && reset.x + reset.width < rotate.x);
    assert.ok(await p.locator('#split-pop').evaluate(el => el.scrollWidth === el.clientWidth));
    assert.equal(await p.getAttribute('.split-footer [data-v=done]', 'aria-keyshortcuts'), 'Enter');
    assert.equal(await p.locator('.split-footer .btn.primary, .split-footer .btn.danger').count(), 0);
  };
  await open();
  await untilOrder(p, [1,2,3]);
  await verify();
  await shot(p, 'split-editor');
  await p.click('#split-pop [data-v=rotate]');
  await untilOrder(p, [2,3,1]);
  await p.evaluate(() => { trace.input = []; trace.monitors = []; });
  await p.keyboard.press('Enter');
  await p.waitForSelector('#split-pop', { state: 'hidden' });
  assert.deepEqual((await state(p)).winIds, [2,3,1]);
  for (const selector of ['.split-footer [data-v=done]', '.split-heading .ib']) {
    await open();
    await p.click(selector);
    assert.equal(await p.isVisible('#split-pop'), false);
    assert.deepEqual((await state(p)).winIds, [2,3,1]);
  }
  assert.deepEqual(await p.evaluate(() => trace.monitors), []);
  assert.deepEqual(await p.evaluate(() => trace.input.filter(e => e.kind === 'key')), []);
  await p.setViewportSize({ width: 480, height: 480 });
  await open();
  await verify();
  await shot(p, 'split-editor-small');
  await p.click('#split-pop [data-v=layout-reset]');
  await untilOrder(p, [1,2,3]);
  const active = (await state(p)).activeMid;
  await p.click('.split-footer [data-v=end]');
  await untilOrder(p, [active]);
  await p.waitForSelector('#split-pop', { state: 'hidden' });
  assert.equal((await state(p)).ended, false);
  await p.close();
  console.log('Split editor: placement, Enter, Done, Close, reset, rotate and explicit exit passed.');
}

async function arrange(ctx) {
  const p = await viewer(ctx);
  await toolbar(p);
  await p.click('#b-split');
  await untilOrder(p, [1,2,3,4]);
  await p.click('#b-split');
  await ready(p);
  const sizes = () => p.locator('.ptag').evaluateAll(tags => tags.map(n => {
    const { width, height } = n.getBoundingClientRect();
    return [width, height];
  }));
  const original = await sizes();
  await p.locator(badge(2)).press('Enter');
  assert.deepEqual(await sizes(), original);
  await p.evaluate(() => {
    window.oldNodes = new Map([...document.querySelectorAll('.pane')].map(el => [el.dataset.mon, el.querySelector('canvas')]));
    window.oldSash = document.querySelector('.split-sash');
    trace.monitors = [];
  });
  for (const [x, y, expected] of [[.08,.5,[1,4,2,3]],[.92,.5,[1,2,4,3]],[.5,.5,[1,4,3,2]],[.5,.1,[1,4,2,3]],[.5,.9,[1,2,4,3]]]) {
    const source = await p.locator(badge(4)).boundingBox();
    const dest = await p.locator(pane(2)).boundingBox();
    await p.mouse.move(source.x + 20, source.y + 12);
    await p.mouse.down();
    await p.mouse.move(dest.x + x * dest.width, dest.y + y * dest.height, { steps: 7 });
    await p.locator(pane(2) + '.drop-target').waitFor();
    if (x === .08) await shot(p, 'reorder-before');
    await p.mouse.up();
    await untilOrder(p, expected);
    assert(await p.evaluate(() => [...document.querySelectorAll('.pane')].every(el =>
      oldNodes.get(el.dataset.mon) === el.querySelector('canvas')) && oldSash === document.querySelector('.split-sash')));
    await p.locator('.toast.ok .btn').first().click();
    await untilOrder(p, [1,2,3,4]);
  }
  assert.deepEqual(await p.evaluate(() => trace.monitors), []);
  await p.click(badge(4), { button: 'right' });
  await p.click(menu('before'));
  await untilOrder(p, [1,2,4,3]);
  await p.click(pane(4) + ' .ptag-more');
  await p.click(menu('move'));
  await p.locator(panel).waitFor();
  await inside(p,4);
  await p.locator(target(4)).dragTo(p.locator(target(3)));
  await p.waitForFunction(() => TD.mock.windowMoves.length === 1);
  assert.deepEqual(await moves(p), [{ sourceId: 4, destinationId: 3 }]);
  await p.evaluate(() => document.querySelectorAll('.toast .ib').forEach(b => b.click()));
  await p.evaluate(() => { window.restoreOpen = window.open; window.open = () => null; });
  await p.click(pane(4) + ' .ptag-more');
  await p.click(menu('detach'));
  await p.locator('.toast.err').waitFor();
  assert.deepEqual((await state(p)).winIds,[1,2,4,3]);
  await p.evaluate(() => { window.open = window.restoreOpen; });
  const nextPage = p.waitForEvent('popup');
  await p.click(pane(4) + ' .ptag-more');
  await p.click(menu('detach'));
  const other = await nextPage;
  await ready(other);
  await untilOrder(other, [4]);
  await untilOrder(p, [1,2,3]);
  await other.keyboard.press('Control+Alt+Space');
  await other.locator('#qpal-edit').waitFor();
  assert.equal(await other.locator('#qpal [data-command="moveWindow"]').count(), 0);
  await other.keyboard.press('Escape');
  await toolbar(other);
  await other.click('#b-move');
  await other.locator(panel).waitFor();
  await inside(other, 4);
  await other.click(target(3));
  await other.waitForFunction(() => TD.mock.windowMoves.length === 1);
  assert.deepEqual(await moves(other), [{sourceId:4,destinationId:3}]);
  await other.locator('.toast.ok .btn').first().click();
  await other.waitForFunction(() => TD.mock.lastOpen?.created === false);
  await p.bringToFront();
  await toolbar(p);
  await p.click('#b-pop');
  await p.click('#popout-pop [data-v="join-4"]');
  await untilOrder(p,[1,2,4,3]);
  await ready(p);
  await toolbar(p);
  await p.click('#b-split');
  await p.click('[data-v="hero-right-4"]');
  await p.click('[data-v="film-4"]');
  await p.click('[data-v="layout-reset"]');
  await untilOrder(p, [1,2,3,4]);
  assert.deepEqual((await state(p)).openIds.slice().sort(), [1,2,3,4]);
  await p.close();
  console.log('Layout: badge dimensions, five zones, undo, reusable video, menu, failure rollback, separate window, rejoin and layout reset passed.');
}

async function tools(ctx) {
  const p = await viewer(ctx);
  await toolbar(p);
  await p.click('#b-pin');
  await p.mouse.click(310, 185);
  await p.waitForTimeout(480);
  assert.equal(await p.locator('#handle').getAttribute('aria-expanded'), 'true');
  await p.evaluate(() => window.dispatchEvent(new Event('blur')));
  assert.equal(await p.locator('#b-pin').getAttribute('aria-pressed'), 'true');
  const drag = async (sel, x, y) => {
    const a = await p.locator(sel).boundingBox();
    await p.mouse.move(a.x + a.width/2, a.y + a.height/2);
    await p.mouse.down();
    await p.mouse.move(x, y, { steps: 5 });
    await p.keyboard.press(hotkey);
    assert.equal(await p.locator('.move-panel').count(), 0);
    await p.mouse.up();
  };
  for (const x of [1,1079]) {
    await drag('#chip', x, 320);
    const a = await p.locator('#tb').boundingBox();
    for (let i = 0; i < 20; i++) {
      assert.equal(await p.locator('#handle').isVisible(), !!(i % 2));
      await p.click(i % 2 ? '#handle' : '#b-collapse');
      if (i % 2) assert.deepEqual(await p.locator('#tb').boundingBox(), a);
      assert.equal(await p.locator('#handle').getAttribute('aria-expanded'), String(i % 2 === 1), 'cycle ' + i);
    }
  }
  await p.click('#b-perf');
  assert.equal(await p.locator('#c-ms').count(), 1);
  await p.locator('#perf-panel #c-ms').waitFor();
  await drag('#perf-panel', 500, 511);
  await p.setViewportSize({width: 720, height: 440});
  await p.waitForTimeout(140);
  const panelBox = await p.locator('#perf-panel').boundingBox();
  assert(panelBox.x >= 0 && panelBox.y >= 0 && panelBox.x + panelBox.width <= 720 && panelBox.y + panelBox.height <= 440);
  await shot(p, 'pinned-detached');
  await p.hover('#perf-panel');
  await p.click('#perf-close');
  assert.equal(await p.locator('#chip #c-fps').count(), 1);
  assert.equal(await p.locator('#perf-panel #c-ms').count(), 0);
  await p.setViewportSize({ width: 1080, height: 700 });
  await p.click('#b-custom');
  await p.click('#custom-click-only');
  await p.locator('#custom-click-only[aria-checked="true"][aria-busy="false"]').waitFor();
  await p.click('#custom-reset-position');
  assert.equal(await p.locator('#b-pin').getAttribute('aria-pressed'), 'true');
  assert.equal((await state(p)).clickOnly, true);
  const base = await p.locator('#tb').boundingBox();
  assert(Math.abs(base.x + base.width/2 - 540) <= 1 && base.y < 10);
  await p.keyboard.press('Control+Alt+Home');
  if (await p.locator('#handle').getAttribute('aria-expanded') !== 'false') await p.keyboard.press('Control+Alt+Home');
  await p.mouse.move(391, 352);
  await p.mouse.move(531, 5);
  await p.waitForTimeout(170);
  assert.equal(await p.locator('#handle').getAttribute('aria-expanded'), 'false');
  // Move to the transient cue before clicking it, even if the initial hint timed out.
  await p.mouse.move(540, 18);
  await p.click('#handle');
  await p.click('#b-pin');
  assert.equal((await state(p)).clickOnly, true);
  assert.equal(await p.locator('#b-pin').getAttribute('aria-pressed'), 'false');
  await p.close();
  console.log('Tools: exact toggle geometry x40, pin, click-only, drag guard, performance detach, resize, rejoin and independent reset passed.');
}

async function limits(ctx) {
  const p = await viewer(ctx, 'monitors=5');
  await select(p);
  assert.equal(await p.locator('.move-screen').count(), 5);
  await p.keyboard.press('Escape');
  const pop = p.waitForEvent('popup');
  assert.equal(await p.locator('.pane-badge:visible').count(), 0);
  await toolbar(p);
  await p.click('#mseg [data-mid="1"]');
  await p.click(menu('detach'));
  const other = await pop;
  await ready(other);
  await untilOrder(p, [2]);
  await untilOrder(other, [1]);
  await p.bringToFront();
  await toolbar(p);
  await p.click('#b-pop');
  await p.click('#popout-pop [data-v="join-1"]');
  await untilOrder(p, [1,2]);
  await toolbar(p);
  await p.click('#mseg [data-mid="3"]');
  await untilOrder(p,[1,2,3]);
  await p.click('#mseg [data-mid="4"]');
  await untilOrder(p,[1,2,3,4]);
  await ready(p);
  await p.click('#b-move');
  await p.locator(panel).waitFor();
  await p.click(target(5));
  await p.locator('.toast.ok .btn').first().waitFor();
  assert.deepEqual((await state(p)).winIds,[1,2,3,4]);
  await p.locator('.toast.ok .btn').first().click();
  await p.locator('.monitor-choices').waitFor();
  await p.click('.monitor-choices [data-v="3"]');
  await untilOrder(p, [1,2,5,4]);
  await ready(p);
  assert.equal(await p.locator('canvas.rc').count(),4);
  assert.deepEqual((await state(p)).openIds.slice().sort(),[1,2,4,5]);
  const lastIds = () => p.evaluate(() => Object.values(JSON.parse(localStorage.getItem(TD.layout.LAST_KEY)))[0].ids);
  assert.deepEqual(await lastIds(), [1,2,5,4]);
  const opening = p.waitForEvent('popup');
  await p.click(pane(1) + ' .ptag-more');
  await p.click(menu('detach'));
  const separate = await opening;
  await ready(separate);
  await untilOrder(p, [2,5,4]);
  await select(separate);
  await separate.click(target(3));
  await separate.locator('.toast.ok .btn').first().click();
  await separate.click('.monitor-choices [data-v="2"]');
  await untilOrder(p, [3,5,4]);
  await ready(p);
  assert.deepEqual(await lastIds(), [1,3,5,4]);
  await separate.close();
  await p.close();
  console.log('Limits: detach, rejoin, five destinations, four streams, local and cross-window replacement order passed.');
}

async function delivery(ctx) {
  const p = await viewer(ctx);
  await p.waitForFunction(() => TD.viewerState().canInput);
  const motion = await p.evaluate(async () => {
    TD.mock.waitFrame = true;
    const canvas = TD.$('canvas.rc'), measure = canvas.getBoundingClientRect.bind(canvas);
    let reads = 0;
    canvas.getBoundingClientRect = () => { ++reads; return measure(); };
    const move = () => canvas.dispatchEvent(new PointerEvent('pointermove', { clientX: 500, clientY: 320 }));
    move();
    reads = 0;
    move(); move();
    const cached = reads;
    window.dispatchEvent(new Event('resize'));
    move();
    const wheel = (x, y) => canvas.dispatchEvent(new WheelEvent('wheel', { clientX: x, clientY: 320, deltaY: y }));
    const old = TD.viewerStats.wheelsMerged;
    wheel(500, 10); wheel(501, 20); wheel(502, 10); wheel(502, -10); wheel(508, -10);
    return [cached, reads, TD.viewerStats.wheelsMerged - old];
  });
  assert.deepEqual(motion, [0, 1, 2]);
  const frames = await p.evaluate(async () => {
    const signal = () => TD.mock.simulateFrameReady(1);
    // Wait for the previous render and any input-triggered reads to finish.
    await new Promise(resolve => {
      TD.ipc.pollViewerFrame = async () => { resolve(); return new ArrayBuffer(0); };
      signal();
    });
    await new Promise(resolve => setTimeout(resolve, 0));
    const buffer = new ArrayBuffer(62), view = new DataView(buffer);
    for (const k of [8, 12, 16, 30, 42, 46]) view.setUint32(k, 1);
    view.setUint8(28, 1); view.setUint8(29, 1); view.setUint32(54, 4);
    let reads = 0;
    const drawn = TD.viewerStats.framesDrawn;
    TD.ipc.pollViewerFrame = async () => ++reads <= 9 ? buffer : new ArrayBuffer(0);
    const nextTask = () => new Promise(resolve => setTimeout(resolve, 0));
    signal();
    await nextTask();
    const drained = [reads, TD.viewerStats.framesDrawn - drawn];
    signal(); signal(); signal(); signal();
    await nextTask();
    await nextTask();
    const emptyReads = reads;
    // Simulate a new frame arriving after the native poll has found no frame
    // but before that empty IPC result reaches the WebView.
    let complete;
    TD.ipc.pollViewerFrame = () => new Promise(resolve => { complete = resolve; });
    signal();
    await Promise.resolve();
    signal();
    let ready = true;
    TD.ipc.pollViewerFrame = async () => {
      if (!ready) return new ArrayBuffer(0);
      ready = false;
      return buffer;
    };
    complete(new ArrayBuffer(0));
    await nextTask();
    await nextTask();
    const late = TD.viewerStats.framesDrawn - drawn;
    // A new delta can refill the queue while its first head is being decoded.
    let burst = 0;
    TD.ipc.pollViewerFrame = async () => {
      if (++burst === 1) signal();
      return burst <= 10 ? buffer : new ArrayBuffer(0);
    };
    signal();
    await nextTask();
    await nextTask();
    return [...drained, emptyReads, late, TD.viewerStats.framesDrawn - drawn - late];
  });
  assert.deepEqual(frames, [9, 9, 10, 10, 10]);
  await p.close();
  console.log('Delivery: cached coordinates, wheel direction and drift, nine queued frames and stale signals passed.');
}

async function interruptions(ctx) {
  const p = await viewer(ctx);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.rejectMove = 'reject';
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'send_session_input' && args.event.kind === 'mouseMove' && window.rejectMove) {
        if (window.rejectMove === 'reject') throw Error('Wrong monitor');
        return false;
      }
      return invoke(cmd, args);
    };
  });
  for (const rejection of ['reject', 'false']) {
    await p.evaluate(mode => { window.rejectMove = mode; }, rejection);
    await p.mouse.click(450,320);
    await p.mouse.wheel(0,120);
    await p.waitForTimeout(70);
  }
  const buttons = () => p.evaluate(() => trace.input.filter(e => e.kind === 'mouseButton' || e.kind === 'mouseWheel'));
  assert.deepEqual(await buttons(), []);
  await p.evaluate(() => { window.rejectMove = null; trace.input = []; });
  await p.mouse.wheel(0,-120);
  await p.waitForFunction(() => trace.input.some(e => e.kind === 'mouseWheel'));
  const wheel = await p.evaluate(() => trace.input.slice(-2));
  assert.deepEqual(wheel.map(e => e.kind), ['mouseMove', 'mouseWheel']);
  assert.equal(wheel[0].monitorId, 1);
  await p.evaluate(() => { trace.input = []; });
  await p.mouse.down();
  await p.waitForFunction(() => trace.input.some(e => e.kind === 'mouseButton' && e.pressed));
  await p.locator('canvas.rc').dispatchEvent('pointercancel', { pointerId: 1 });
  await p.waitForFunction(() => trace.input.some(e => e.kind === 'releaseAllKeys'));
  await p.mouse.up();
  await select(p);
  await p.keyboard.press('Escape');
  await p.evaluate(() => { trace.input = []; });
  await toolbar(p);
  await p.click('#b-pop');
  await p.mouse.click(550,540);
  await p.locator('#popout-pop').waitFor({ state: 'hidden' });
  assert.deepEqual(await buttons(), []);
  await p.evaluate(() => {
    TD.mock.waitFrame = true;
    TD.mock.simulateReconnect(null, { okAt: 2, ms: 450 });
  });
  await p.waitForFunction(() => TD.viewerState().reconnecting);
  await p.waitForFunction(() => !TD.viewerState().reconnecting);
  assert.equal((await state(p)).canInput, false);
  await p.mouse.click(220,320);
  await p.mouse.wheel(0,120);
  await p.keyboard.press(hotkey);
  assert.deepEqual(await buttons(), []);
  assert.equal(await p.locator('.move-panel').count(), 0);
  await p.evaluate(() => { TD.mock.waitFrame = false; TD.mock.simulateDesktop(null, 'ready'); });
  await ready(p);
  await p.waitForFunction(() => TD.viewerState().canInput);
  await toolbar(p);
  await p.click('#b-split');
  await untilOrder(p, [1,2,3,4]);
  await p.click('#b-split');
  await ready(p);
  await p.click(pane(4) + ' .ptag-more');
  await p.focus(menu('before'));
  await p.keyboard.down('Enter');
  await untilOrder(p, [1,2,4,3]);
  await p.keyboard.down('Enter');
  await p.keyboard.up('Enter');
  assert.deepEqual(await p.evaluate(() => trace.input.filter(e => e.kind === 'key')), []);
  await p.close();
  console.log('Interruptions: rejected coordinates, wheel, lost capture, dismissal, reconnect before keyframe and repeated menu key passed.');
}

async function reconciliation(ctx) {
  // Advance the host immediately after the first read. Neither desktop nor
  // session events have listeners in this interval.
  for (const transition of ['desktopHeld', 'disconnected']) {
    const page = await ctx.newPage();
    await page.route('**/scripts/viewer.js*', route => {
      const source = fs.readFileSync(path.resolve(__dirname, '../ui/scripts/viewer.js'), 'utf8');
      const intercept = '(' + function arm(transition) {
        const invoke = TD.mock.invoke;
        let reads = 0;
        TD.mock.invoke = async (cmd, args) => {
          const result = await invoke(cmd, args);
          if (cmd === 'get_session_info') {
            if (++reads === 1) {
              if (transition === 'desktopHeld') TD.mock.simulateDesktop(null, transition);
            } else if (transition === 'disconnected') return null;
          }
          return result;
        };
      }.toString() + ')(' + JSON.stringify(transition) + ');\n';
      return route.fulfill({ body: intercept + source, contentType: 'text/javascript' });
    });
    await page.goto(origin + '/viewer.html?mock=1&sessionId=sess-sync-' + ++seq + '&monitors=2&monitorId=1');
    await page.waitForFunction(transition => {
      const s = window.TD?.viewerState?.();
      return s && (transition === 'disconnected' ? s.ended : s.display === 'desktopHeld');
    }, transition);
    assert.equal((await state(page)).canInput, false);
    if (transition === 'desktopHeld') {
      await page.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
      await ready(page);
      await page.waitForFunction(() => TD.viewerState().canInput);
    }
    await page.close();
  }
  const p = await viewer(ctx, 'monitors=2');
  await toolbar(p);
  await p.click('#b-split');
  await untilOrder(p, [1,2]);
  await p.click('#b-split');
  await ready(p);
  await p.waitForFunction(() => TD.viewerState().canInput);
  await p.locator(pane(2) + ' canvas').click();
  assert.equal((await state(p)).activeMid, 2);
  await p.evaluate(() => {
    const sid = new URLSearchParams(location.search).get('sessionId');
    TD.mock.simulateReconnect(null, { okAt: 2, ms: 800 });
    const sessions = JSON.parse(localStorage.getItem('td.mock.sessions'));
    const windows = JSON.parse(localStorage.getItem('td.mock.wins'));
    const swap = id => id === 1 ? 2 : 1;
    for (const monitor of sessions[sid].monitors) monitor.id = swap(monitor.id);
    for (const [label, ids] of Object.entries(windows[sid].wins)) windows[sid].wins[label] = ids.map(swap);
    localStorage.setItem('td.mock.sessions', JSON.stringify(sessions));
    localStorage.setItem('td.mock.wins', JSON.stringify(windows));
  });
  await untilOrder(p, [2,1]);
  await p.waitForFunction(() => TD.viewerState().canInput);
  assert.equal((await state(p)).activeMid, 1);
  await select(p);
  await inside(p, 1);
  await p.click(target(2));
  await p.locator('.toast.ok .btn').nth(1).waitFor();
  assert.deepEqual(await moves(p), [{ sourceId: 1, destinationId: 2 }]);
  await p.close();
  console.log('Snapshots: startup desktop hold and disconnect, restored active pane after monitor IDs swap passed.');
}

async function delays(ctx) {
  const p = await viewer(ctx);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.holdOperation = 'inspect';
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'window_move' && args.operation.kind === holdOperation) {
        const result = await invoke(cmd, args);
        await new Promise(done => { window.reply = done; });
        window.reply = null;
        return result;
      }
      return invoke(cmd, args);
    };
  });
  await p.keyboard.press(hotkey);
  await p.waitForFunction(() => !!window.reply);
  await p.keyboard.press('Escape');
  await p.evaluate(() => { holdOperation = 'move'; window.reply(); });
  await p.waitForFunction(() => !window.reply);
  assert.equal(await p.locator('.move-panel').count(), 0);
  await select(p);
  await p.click(target(2));
  await p.waitForFunction(() => !!window.reply);
  await p.keyboard.press(hotkey);
  await p.waitForFunction(() => document.querySelector('.toast.info'));
  assert.deepEqual(await p.evaluate(() => trace.operations), ['inspect', 'inspect', 'move']);
  assert.deepEqual(await moves(p), [{ sourceId: 1, destinationId: 2 }]);
  await p.evaluate(() => { TD.mock.simulateDesktop(null, 'desktopHeld'); window.reply(); });
  await p.waitForFunction(() => !window.reply && TD.viewerState().display === 'desktopHeld');
  assert.equal(await p.locator('.toast.ok .btn').count(), 0);
  assert.equal(await p.locator('.move-panel').count(), 0);
  await p.close();
  console.log('Delays: late inspection after cancel, repeat while busy and stale success after permission loss passed.');
}

async function editor(ctx) {
  const p = await viewer(ctx);
  await p.keyboard.press('Control+Alt+Space');
  await p.click('#qpal-edit');
  await p.waitForSelector('#qa-ed .qa-entry');
  assert.equal(await p.locator('#qa-ed .qa-entry[data-command="moveWindow"]').count(), 0);
  await p.evaluate(() => {
    const transfer = new DataTransfer();
    transfer.items.add(new File(['not an icon'], 'ignored.png', { type: 'image/png' }));
    for (const type of ['dragenter','dragover','drop']) {
      document.querySelector('#qa-ed').dispatchEvent(new DragEvent(type, { dataTransfer: transfer, bubbles: true, cancelable: true }));
    }
  });
  assert.deepEqual(await p.evaluate(() => [trace.files, TD.viewerState().files, TD.mock.picks]), [[],0,0]);
  await p.click('#qa-cancel');
  await p.locator('#qa-ed').waitFor({ state:'detached' });
  await toolbar(p);
  await p.click('#b-custom');
  await p.click('.cp-help');
  await p.click('#hpop [data-shortcut="move"]');
  await p.keyboard.press('Control+Alt+Shift+g');
  await p.click('#sk-save');
  await p.waitForSelector('#hpop', { state: 'hidden' });
  await p.waitForFunction(() => document.querySelector('#b-move').getAttribute('aria-label').includes('Shift'));
  await p.keyboard.press('Control+Alt+Shift+g');
  await p.locator(panel).waitFor();
  await p.keyboard.press('Escape');
  assert.deepEqual(await p.evaluate(() => trace.input.filter(e => e.kind === 'key')), []);
  await p.keyboard.press(hotkey);
  await p.waitForFunction(() => trace.input.some(e => e.kind === 'key'));
  assert.equal(await p.locator('.move-panel').count(), 0);
  await p.close();
  console.log('Actions: editor ignores dropped files, custom Shift shortcut is local, previous chord is released.');
}

async function launchLayouts(ctx) {
  for (const legacy of [false, true]) {
    const p = await ctx.newPage();
    await p.addInitScript(() => { localStorage.clear(); });
    await p.goto(origin + '/index.html?mock=1&qaconnect=1&monitors=4&lang=ko');
    const peer = 'nT7kQ2CNTRL';
    await p.waitForSelector('#list .prow[data-peer]');
    await p.evaluate(({ peer, legacy }) => {
      const key = TD.layout.LAST_KEY;
      TD.savePeerSetting(key, peer, { mode: 'allWindows', ids: [1,3] });
      const invoke = TD.mock.invoke;
      window.opened = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'open_viewer_window') {
          window.opened.push(args.monitorId);
          TD.mock.pendingWindow?.close();
          return;
        }
        const result = await invoke(cmd, args);
        if (cmd === 'connect_peer' && !legacy) {
          // Simulate a previous inventory. Its IDs 1 and 3 now refer to different screens.
          const old = result.monitors.map((m, i) => ({ ...m, id: [4, 3, 2, 1][i] }));
          TD.savePeerSetting(key, peer, { mode: 'allWindows', ...TD.layout.snapshot(old, [1,3]) });
        }
        return result;
      };
    }, { peer, legacy });
    await p.click('[data-fk="' + peer + ':connect"]');
    await p.click('.conn-layout [data-v="last"]');
    if (await p.locator('.conn-pin input').isVisible()) await p.click('.conn-mode .switch');
    await p.click('.connect .dlg-f .primary');
    await p.waitForFunction(() => window.opened.length === 2);
    assert.deepEqual(await p.evaluate(() => window.opened), legacy ? [1,2] : [4,2]);
    await p.close();
  }
  console.log('Launcher: restored matching screens across reassigned IDs, legacy mode and count only passed.');
}

async function fallback(ctx) {
  const peer = 'nT7kQ2CNTRL';
  for (const situation of ['removed', 'added', 'race', 'waiting']) {
    const p = await ctx.newPage();
    await p.addInitScript(() => { if (location.pathname === '/index.html') localStorage.clear(); });
    const count = situation === 'waiting' ? 0 : 3;
    await p.goto(origin + '/index.html?mock=1&qaconnect=1&monitors=' + count + '&lang=ko');
    await p.waitForSelector('#list .prow[data-peer]');
    await p.evaluate(({ peer, situation }) => {
      const invoke = TD.mock.invoke;
      window.layoutLog = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'open_viewer_window') {
          layoutLog.push([args.monitorId, args.monitorIds]);
          if (situation === 'race' && args.monitorIds) throw 'Invalid or unsupported monitor selection';
        }
        if (cmd === 'disconnect_session') layoutLog.push('disconnect');
        const result = await invoke(cmd, args);
        if (cmd === 'connect_peer') {
          const previous = result.monitors.slice();
          if (situation === 'removed' || situation === 'waiting') {
            previous.push({ id: 9, name: 'Old', isPrimary: false, width: 1920, height: 1080, originX: -1920, originY: 0, dpiScalePercent: 100 });
          }
          if (situation === 'added') previous.pop();
          const ids = previous.slice(-2).map(m => m.id);
          TD.layout.remember(peer, previous, ids, ids);
        }
        return result;
      };
    }, { peer, situation });
    await p.click('[data-fk="' + peer + ':connect"]');
    await p.click('.conn-layout [data-v="last"]');
    if (await p.locator('.conn-pin input').isVisible()) await p.click('.conn-mode .switch');
    const popup = p.waitForEvent('popup');
    await p.click('.connect .dlg-f .primary');
    const v = await popup;
    const notice = v.locator('.toast').filter({ hasText: '기본 배치로 열었습니다' });
    await notice.waitFor();
    if (situation !== 'race') assert.match(await notice.innerText(), /모니터 구성이 달라져/);
    if (situation === 'removed') await shot(v, 'layout-fallback');
    if (count) await untilOrder(v, [1]);
    else await v.waitForFunction(() => TD.viewerState().display === 'waitingDisplay');
    const log = await p.evaluate(() => layoutLog);
    assert.deepEqual(log.at(-1), [null, null]);
    assert.equal(log.length, situation === 'race' ? 2 : 1);
    assert.equal(await v.evaluate(() => TD.viewerState().ended), false);
    assert.equal(await p.evaluate(peer => TD.peerSetting('td.layoutNotice', peer), peer), null);
    await v.close();
    await p.close();
  }
  console.log('Last layout: changed inventory, stale split and no monitors open a default viewer with a one-time notice.');
}

async function matrix(ctx) {
  const empty = await viewer(ctx, 'monitors=0');
  await empty.keyboard.press(hotkey);
  assert.deepEqual((await state(empty)).winIds, []);
  assert.equal((await state(empty)).canInput, false);
  assert.equal(await empty.locator('.move-panel').count(), 0);
  await shot(empty, 'no-monitor');
  await empty.close();
  let cases = 0;
  for (const lang of ['ko', 'en', 'ja', 'zh']) for (const theme of ['light', 'dark']) {
    const p = await viewer(ctx, '', lang, theme);
    await toolbar(p);
    await p.click('#b-split');
    await untilOrder(p, [1,2,3,4]);
    await p.click('#b-split');
    await ready(p);
    for (const [width, height] of [[640,400],[720,440],[960,640],[1360,800]]) {
      await p.setViewportSize({ width, height });
      await p.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
      const sizes = () => p.locator('.ptag').evaluateAll(tags => tags.map(el => {
        const rect = el.getBoundingClientRect();
        return [rect.width, rect.height];
      }));
      const initial = await sizes();
      await p.locator(badge(4)).press('Enter');
      assert.deepEqual(await sizes(), initial);
      await select(p);
      await inside(p, 4);
      const label = [lang,theme,width].join('-');
      const audit = await p.evaluate(() => {
        const box = document.querySelector('.move-panel').getBoundingClientRect();
        const items = [...document.querySelectorAll('.move-screen')];
        return {
          lang: TD.i18n.lang, theme: document.documentElement.dataset.theme, missing: TD.i18n.missing,
          count: items.length, inView: box.left >= 0 && box.top >= 0 && box.right <= innerWidth && box.bottom <= innerHeight,
          reachable: items.every(el => {
            el.scrollIntoView({ block: 'nearest' });
            const r = el.getBoundingClientRect();
            return r.width >= 24 && r.height >= 24 && el.contains(document.elementFromPoint(r.left + r.width/2, r.top + r.height/2));
          }),
        };
      });
      assert.deepEqual(audit, { lang, theme, missing: [], count: 4, inView: true, reachable: true }, label + ' ' + JSON.stringify(audit));
      if (width === 640 || width === 1360) await shot(p, 'picker-' + label);
      await p.keyboard.press('Escape');
      await p.locator(badge(1)).press('Enter');
      await p.click(pane(1) + ' .ptag-more');
      const menuBounds = await p.locator('.monitor-menu').boundingBox();
      assert(menuBounds.x >= 0 && menuBounds.y >= 0 && menuBounds.x + menuBounds.width <= width && menuBounds.y + menuBounds.height <= height, label);
      await p.keyboard.press('Escape');
      assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], label);
      cases++;
    }
    assert.deepEqual(await moves(p), []);
    await p.close();
  }
  console.log('Visuals: no-display state and ' + cases + ' language, theme and size combinations passed.');
}

async function h264AndSession(ctx) {
  // 1) Unit checks for H264Sink & h264CodecFor + detectH264 in real browser environment
  const page = await ctx.newPage();
  await page.route('**/scripts/viewer.js*', route => {
    const source = fs.readFileSync(path.resolve(__dirname, '../ui/scripts/viewer.js'), 'utf8');
    const hook = `(() => {
      window.__evHooks = {};
      const origListen = TD.ipc.listen;
      TD.ipc.listen = (ev, cb) => {
        (window.__evHooks[ev] ||= []).push(cb);
        return origListen(ev, cb);
      };
    })();\n`;
    return route.fulfill({ body: hook + source, contentType: 'text/javascript' });
  });
  const sid = 'sess-h264-' + ++seq;
  await page.goto(origin + '/viewer.html?mock=1&lang=ko&sessionId=' + sid + '&monitorId=1&monitors=2');
  await ready(page);

  const unit = await page.evaluate(async () => {
    const { H264Sink, h264CodecFor, MAX_DECODE_QUEUE } = TD.frame;
    const levels = {
      p720: h264CodecFor(1280, 720),
      p1080: h264CodecFor(1920, 1080),
      p1440: h264CodecFor(2560, 1440),
      p4k: h264CodecFor(3840, 2160),
      p8k: h264CodecFor(7680, 4320),
    };
    const origVD = window.VideoDecoder, origChunk = window.EncodedVideoChunk;
    const configs = [], instances = [];
    let failMode = 'hw-throw', forcedQueue = 0, errorsSeen = 0, framesOut = 0;
    class FakeChunk { constructor(init) { Object.assign(this, init); } }
    class FakeVD {
      constructor(init) {
        this._init = init;
        this.state = 'unconfigured';
        this.decodeQueueSize = 0;
        this.closed = false;
        this.decoded = [];
        instances.push(this);
      }
      configure(cfg) {
        configs.push(cfg);
        if (failMode === 'hw-throw' && cfg.hardwareAcceleration === 'prefer-hardware') {
          throw new Error('HW configure rejected');
        }
        this.state = 'configured';
      }
      decode(chunk) {
        if (this.state !== 'configured') throw new Error('not configured');
        this.decoded.push(chunk);
        this.decodeQueueSize = forcedQueue;
      }
      close() {
        this.closed = true;
        this.state = 'closed';
      }
    }
    window.VideoDecoder = FakeVD;
    window.EncodedVideoChunk = FakeChunk;
    try {
      const sink = new H264Sink(() => { framesOut++; }, () => { errorsSeen++; });
      // Empty payload guard
      const emptyRes = sink.feed({ width: 1920, height: 1080, timestampMs: 1, isKeyframe: true, payload: new Uint8Array(0) });
      // HW configure() throws -> must close failed unconfigured decoder and fall back to prefer-software
      const deltaBeforeKey = sink.feed({ width: 1920, height: 1080, timestampMs: 2, isKeyframe: false, payload: new Uint8Array([0, 0, 0, 1, 0x41]) });
      const firstKey = sink.feed({ width: 1920, height: 1080, timestampMs: 3, isKeyframe: true, payload: new Uint8Array([0, 0, 0, 1, 0x65]) });
      const firstAccel = sink.activeAccel;
      const hwClosed = instances[0].closed;
      // Backpressure: queue >= MAX_DECODE_QUEUE drops delta, sets waitKey = true, returns false
      forcedQueue = MAX_DECODE_QUEUE;
      sink.decoder.decodeQueueSize = MAX_DECODE_QUEUE;
      const bpDelta = sink.feed({ width: 1920, height: 1080, timestampMs: 4, isKeyframe: false, payload: new Uint8Array([0, 0, 0, 1, 0x41]) });
      const bpWaitKey = sink.waitKey;
      forcedQueue = 0;
      sink.decoder.decodeQueueSize = 0;
      const recoverKey = sink.feed({ width: 1920, height: 1080, timestampMs: 5, isKeyframe: true, payload: new Uint8Array([0, 0, 0, 1, 0x65]) });
      // Repeated async errors on prefer-software -> auto fallback to no-preference
      failMode = 'none';
      sink.decoder._init.error(new Error('err1'));
      sink.feed({ width: 1920, height: 1080, timestampMs: 6, isKeyframe: true, payload: new Uint8Array([0, 0, 0, 1, 0x65]) });
      sink.decoder._init.error(new Error('err2'));
      sink.feed({ width: 1920, height: 1080, timestampMs: 7, isKeyframe: true, payload: new Uint8Array([0, 0, 0, 1, 0x65]) });
      const fallbackAccel = sink.activeAccel;
      // Output callback closes VideoFrame and resets error streak
      let frameClosed = false;
      sink.decoder._init.output({ displayWidth: 1920, displayHeight: 1080, close() { frameClosed = true; } });
      sink.close();
      return {
        levels, emptyRes, deltaBeforeKey, firstKey, firstAccel, hwClosed,
        bpDelta, bpWaitKey, recoverKey, errorsSeen, fallbackAccel, framesOut, frameClosed,
        codecsUsed: configs.map(c => c.codec),
      };
    } finally {
      window.VideoDecoder = origVD;
      window.EncodedVideoChunk = origChunk;
    }
  });
  assert.deepEqual(unit.levels, {
    p720: 'avc1.42E01F', p1080: 'avc1.42E028', p1440: 'avc1.42E033', p4k: 'avc1.42E033', p8k: 'avc1.42E03C',
  });
  assert.equal(unit.emptyRes, false);
  assert.equal(unit.deltaBeforeKey, false);
  assert.equal(unit.firstKey, true);
  assert.equal(unit.firstAccel, 'prefer-software');
  assert.equal(unit.hwClosed, true);
  assert.equal(unit.bpDelta, false);
  assert.equal(unit.bpWaitKey, true);
  assert.equal(unit.recoverKey, true);
  assert.equal(unit.errorsSeen, 2);
  assert.equal(unit.fallbackAccel, 'no-preference');
  assert.equal(unit.framesOut, 1);
  assert.equal(unit.frameClosed, true);
  assert.ok(unit.codecsUsed.every(c => c === 'avc1.42E028'));

  // 2) Integrated viewer.js test: split panes per-monitor keyAsked, feed()===false recovery, onError force requestKey,
  //    codec switch H264->RAW VideoDecoder.close(), pagehide cleanup, and sessionState controllable forwarding.
  await toolbar(page);
  await page.click('#b-split');
  await untilOrder(page, [1, 2]);
  await page.click('#b-split');
  await ready(page);

  const integration = await page.evaluate(async (sessionId) => {
    TD.mock.waitFrame = true;
    const keyRequests = [];
    const origCtl = TD.ipc.sendSessionControl;
    TD.ipc.sendSessionControl = async (sid, cmd) => {
      if (cmd?.kind === 'requestKeyframe') keyRequests.push(performance.now());
      return origCtl(sid, cmd);
    };
    const origVD = window.VideoDecoder, origChunk = window.EncodedVideoChunk;
    const decoders = [];
    class FakeChunk { constructor(init) { Object.assign(this, init); } }
    class FakeVD {
      constructor(init) {
        this._init = init;
        this.state = 'unconfigured';
        this.decodeQueueSize = 0;
        this.closed = false;
        decoders.push(this);
      }
      configure(cfg) { this.cfg = cfg; this.state = 'configured'; }
      decode() { this.decodeQueueSize++; }
      close() { this.closed = true; this.state = 'closed'; }
    }
    window.VideoDecoder = FakeVD;
    window.EncodedVideoChunk = FakeChunk;

    function makeH264Frame(mid, isKey, w = 1920, h = 1080) {
      const payload = new Uint8Array([0, 0, 0, 1, isKey ? 0x65 : 0x41]);
      const buf = new ArrayBuffer(34 + payload.length), dv = new DataView(buf);
      dv.setBigUint64(0, 1n);
      dv.setUint32(8, mid);
      dv.setUint32(12, w);
      dv.setUint32(16, h);
      dv.setBigUint64(20, 100n);
      dv.setUint8(28, 3); // H264
      dv.setUint8(29, isKey ? 1 : 0);
      dv.setUint32(30, 0);
      new Uint8Array(buf, 34).set(payload);
      return buf;
    }
    function makeRawFrame(mid) {
      const buf = new ArrayBuffer(62), dv = new DataView(buf);
      for (const k of [12, 16, 30, 42, 46]) dv.setUint32(k, 1);
      dv.setUint32(8, mid);
      dv.setUint8(28, 1); // RAW
      dv.setUint8(29, 1);
      dv.setUint32(54, 4);
      return buf;
    }
    const queue = new Map([[1, []], [2, []]]);
    const origPoll = TD.ipc.pollViewerFrame;
    TD.ipc.pollViewerFrame = async (_sid, mid) => {
      const list = queue.get(mid);
      return list && list.length ? list.shift() : new ArrayBuffer(0);
    };
    const waitTick = () => new Promise(r => setTimeout(r, 20));
    try {
      // Drain any pending pulls
      await waitTick();
      keyRequests.length = 0;
      // Pane 1 receives H264 delta before keyframe -> feed() returns false -> must request keyframe
      queue.get(1).push(makeH264Frame(1, false));
      TD.mock.simulateFrameReady(1);
      await waitTick();
      const afterPane1Delta = keyRequests.length;
      // Pane 2 also gets an H264 delta. Its recovery is independent of pane 1.
      queue.get(2).push(makeH264Frame(2, false));
      TD.mock.simulateFrameReady(2);
      await waitTick();
      const afterPane2Delta = keyRequests.length;
      // A decoder error just after the keyframe must force a fresh request.
      queue.get(1).push(makeH264Frame(1, true));
      TD.mock.simulateFrameReady(1);
      await waitTick();
      const pane1Dec = decoders[0];
      pane1Dec._init.error(new Error('decode error'));
      await waitTick();
      const afterPane1Error = keyRequests.length;
      queue.get(2).push(makeH264Frame(2, true));
      TD.mock.simulateFrameReady(2);
      await waitTick();
      // Simulate a slow decoder. A whole FIFO must fit, and losing a reference
      // afterwards must recover even if a different request just went out.
      const recovery = [], originalNow = performance.now;
      let clock = performance.now();
      performance.now = () => clock;
      try {
        const burst = async (count, key) => {
          for (let i = 0; i < count; ++i) queue.get(1).push(makeH264Frame(1, key && i === 0));
          TD.mock.simulateFrameReady(1);
          await waitTick();
        };
        const baseline = keyRequests.length;
        await burst(9, true);
        const full = decoders.at(-1);
        recovery.push(full.decodeQueueSize, keyRequests.length - baseline);
        await burst(3, false);
        recovery.push(keyRequests.length - baseline);
        clock += 210;
        await burst(2, false);
        recovery.push(keyRequests.length - baseline);
        await burst(1, true);
        recovery.push(full.closed, decoders.at(-1).decodeQueueSize);
      } finally { performance.now = originalNow; }
      // Switching to RAW closes the recovered H264 VideoDecoder.
      queue.get(1).push(makeH264Frame(1, true));
      TD.mock.simulateFrameReady(1);
      await waitTick();
      const activeBeforeRaw = decoders.at(-1);
      queue.get(1).push(makeRawFrame(1));
      TD.mock.simulateFrameReady(1);
      await waitTick();
      const closedOnRawSwitch = activeBeforeRaw.closed;

      // sessionState controllable forwarding check (viewer.js:2343)
      const emitSession = (ev) => (window.__evHooks['tailnet://session-state'] || []).forEach(fn => fn(ev));
      const canBefore = TD.viewerState().canInput;
      emitSession({ sessionId, state: 'connected', displayState: 'ready', controllable: false });
      const canFalse = TD.viewerState().canInput;
      emitSession({ sessionId, state: 'connected', displayState: 'ready', controllable: true });
      const canRestored = TD.viewerState().canInput;

      // pagehide must close all active H264 VideoDecoders
      queue.get(2).push(makeH264Frame(2, true));
      TD.mock.simulateFrameReady(2);
      await waitTick();
      const openBeforeHide = decoders.filter(d => !d.closed).length;
      window.dispatchEvent(new Event('pagehide'));
      const openAfterHide = decoders.filter(d => !d.closed).length;

      return {
        afterPane1Delta, afterPane2Delta, afterPane1Error, recovery, closedOnRawSwitch,
        canBefore, canFalse, canRestored, openBeforeHide, openAfterHide,
      };
    } finally {
      TD.ipc.sendSessionControl = origCtl;
      TD.ipc.pollViewerFrame = origPoll;
      window.VideoDecoder = origVD;
      window.EncodedVideoChunk = origChunk;
    }
  }, sid);

  assert.equal(integration.afterPane1Delta, 1, 'feed()===false must trigger requestKeyframe');
  assert.equal(integration.afterPane2Delta, 2, 'split pane 2 must not be throttled by pane 1 keyAsked');
  assert.equal(integration.afterPane1Error, 3, 'H264Sink onError must force requestKeyframe');
  assert.deepEqual(integration.recovery, [9, 0, 1, 2, true, 1], 'IDR recovery must be prompt and bounded');
  assert.equal(integration.closedOnRawSwitch, true, 'codec switch to RAW must close VideoDecoder');
  assert.equal(integration.canBefore, true);
  assert.equal(integration.canFalse, false, 'sessionState controllable:false must disable input');
  assert.equal(integration.canRestored, true, 'sessionState controllable:true must restore input');
  assert.ok(integration.openBeforeHide >= 1);
  assert.equal(integration.openAfterHide, 0, 'pagehide must close all H264 VideoDecoders');
  await page.close();

  // 3) ipc.detectH264() probes 1080p Level 4.0 and falls back prefer-hardware -> prefer-software -> no-preference
  const p2 = await ctx.newPage();
  await p2.addInitScript(() => {
    window.__h264Probes = [];
    function FakeVD() {}
    FakeVD.isConfigSupported = async (cfg) => {
      window.__h264Probes.push([cfg.codec, cfg.codedWidth, cfg.codedHeight, cfg.hardwareAcceleration]);
      return { supported: cfg.hardwareAcceleration === 'prefer-software' };
    };
    window.VideoDecoder = FakeVD;
  });
  await p2.goto(origin + '/index.html?mock=1&lang=ko');
  const probed = await p2.evaluate(async () => ({ ok: await TD.ipc.detectH264(), calls: window.__h264Probes }));
  assert.equal(probed.ok, true);
  assert.deepEqual(probed.calls, [
    ['avc1.42E028', 1920, 1080, 'prefer-hardware'],
    ['avc1.42E028', 1920, 1080, 'prefer-software'],
  ]);
  await p2.close();
  console.log('H264 & Session: codec levels, configure fallback, queue backpressure, per-pane keyAsked, codec switch/pagehide cleanup, detectH264 and controllable passed.');
}

async function frontendPerfRegressions(ctx) {
  // 1) Viewer: chorded mouse buttons (e.buttons bitmask sync), norm() 0x0 guard, setActive chip tooltip, GPU CSS
  const p = await viewer(ctx, 'monitors=2');
  await toolbar(p);
  await p.click('#b-split');
  await untilOrder(p, [1, 2]);
  await p.click('#b-split');
  await ready(p);

  const cssAudit = await p.evaluate(() => {
    const inactivePane = document.querySelector('.pane:not(.active)');
    const inactiveCanvas = inactivePane?.querySelector('.rc');
    const ghost = document.querySelector('#pane-drag-ghost');
    return {
      canvasFilter: inactiveCanvas ? getComputedStyle(inactiveCanvas).filter : null,
      scrimPointer: inactivePane ? getComputedStyle(inactivePane, '::after').pointerEvents : null,
      scrimBg: inactivePane ? getComputedStyle(inactivePane, '::after').backgroundColor : null,
      ghostBlur: ghost ? getComputedStyle(ghost).backdropFilter : null,
    };
  });
  assert.equal(cssAudit.canvasFilter, 'none', 'inactive pane canvas must not run CSS filter');
  assert.equal(cssAudit.scrimPointer, 'none');
  assert.match(cssAudit.scrimBg, /rgba\(0, 0, 0, 0\.06\)/);
  assert.equal(cssAudit.ghostBlur, 'none');

  // setActive updates #chip tooltip
  await p.locator(pane(2) + ' canvas').click();
  assert.equal((await state(p)).activeMid, 2);
  const chipTip2 = await p.locator('#chip').getAttribute('data-tip');
  assert.ok(chipTip2 && chipTip2.includes('2'), 'setActive must refresh #chip tooltip: ' + chipTip2);

  // Chorded mouse buttons:
  // Seq A: hold left -> press right -> release right -> release left (no stuck buttons, no releaseAllKeys)
  // Seq B: hold left -> press right -> release left first -> release right (reverse order, no lostpointercapture releaseAll)
  await p.evaluate(() => { trace.input = []; });
  const box = await p.locator(pane(2) + ' canvas').boundingBox();
  const cx = Math.round(box.x + box.width / 2), cy = Math.round(box.y + box.height / 2);
  await p.mouse.move(cx, cy);
  await p.mouse.down({ button: 'left' });
  await p.mouse.down({ button: 'right' });
  await p.mouse.up({ button: 'right' });
  await p.mouse.up({ button: 'left' });
  await p.waitForFunction(() => trace.input.filter(e => e.kind === 'mouseButton').length === 4);
  const seqA = await p.evaluate(() => ({
    btns: trace.input.filter(e => e.kind === 'mouseButton').map(e => [e.button, e.pressed]),
    releases: trace.input.filter(e => e.kind === 'releaseAllKeys').length,
  }));
  assert.deepEqual(seqA, {
    btns: [['left', true], ['right', true], ['right', false], ['left', false]],
    releases: 0,
  });

  await p.evaluate(() => { trace.input = []; });
  await p.mouse.down({ button: 'left' });
  await p.mouse.down({ button: 'right' });
  await p.mouse.up({ button: 'left' });
  await p.mouse.up({ button: 'right' });
  await p.waitForFunction(() => trace.input.filter(e => e.kind === 'mouseButton').length === 4);
  const seqB = await p.evaluate(() => ({
    btns: trace.input.filter(e => e.kind === 'mouseButton').map(e => [e.button, e.pressed]),
    releases: trace.input.filter(e => e.kind === 'releaseAllKeys').length,
  }));
  assert.deepEqual(seqB, {
    btns: [['left', true], ['right', true], ['left', false], ['right', false]],
    releases: 0,
  });

  // Bitmask sync for middle/x1/x2 (4:middle, 8:x1, 16:x2) while real left pointer (pointerId=1) is held + 0x0 canvas NaN guard
  await p.evaluate(() => { trace.input = []; });
  await p.mouse.down({ button: 'left' });
  await p.waitForFunction(() => trace.input.some(e => e.kind === 'mouseButton' && e.button === 'left' && e.pressed));
  await p.evaluate(({ cx, cy }) => {
    const cv = document.querySelector('.pane[data-mon="2"] canvas');
    cv.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, button: 1, buttons: 1 | 4 | 8 | 16, clientX: cx + 2, clientY: cy + 2, bubbles: true }));
    cv.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, button: 1, buttons: 1, clientX: cx + 4, clientY: cy + 4, bubbles: true }));
  }, { cx, cy });
  await p.mouse.up({ button: 'left' });
  await p.waitForFunction(() => trace.input.filter(e => e.kind === 'mouseButton').length === 8);
  const extraInput = await p.evaluate(async () => {
    const maskBtns = trace.input.filter(e => e.kind === 'mouseButton').map(e => [e.button, e.pressed]);
    const cv = document.querySelector('.pane[data-mon="2"] canvas');
    // 0x0 canvas must never emit NaN coordinates
    const origRect = cv.getBoundingClientRect.bind(cv);
    cv.getBoundingClientRect = () => ({ left: 0, top: 0, width: 0, height: 0, right: 0, bottom: 0 });
    window.dispatchEvent(new Event('resize'));
    trace.input = [];
    cv.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, buttons: 0, clientX: 10, clientY: 10, bubbles: true }));
    await new Promise(r => setTimeout(r, 30));
    cv.getBoundingClientRect = origRect;
    window.dispatchEvent(new Event('resize'));
    const hasNaN = trace.input.some(e => Number.isNaN(e.normX) || Number.isNaN(e.normY));
    return { maskBtns, hasNaN };
  });
  assert.deepEqual(extraInput.maskBtns, [
    ['left', true], ['middle', true], ['x1', true], ['x2', true],
    ['middle', false], ['x1', false], ['x2', false], ['left', false],
  ]);
  assert.equal(extraInput.hasNaN, false);
  await p.close();

  // 2) Launcher: savePrefs serialization + partial rollback + refreshSystem + RX cleanup + refreshSeq + adoptViewerSessions + IME guard + CSS
  const lp = await ctx.newPage();
  await lp.route('**/scripts/launcher.js*', route => {
    const source = fs.readFileSync(path.resolve(__dirname, '../ui/scripts/launcher.js'), 'utf8');
    const hook = `(() => {
      window.__evHooks = {};
      const origListen = TD.ipc.listen;
      TD.ipc.listen = (ev, cb) => {
        (window.__evHooks[ev] ||= []).push(cb);
        return origListen(ev, cb);
      };
    })();\n`;
    return route.fulfill({ body: hook + source, contentType: 'text/javascript' });
  });
  await lp.addInitScript(() => { localStorage.clear(); });
  await lp.goto(origin + '/index.html?mock=1&lang=ko');
  await lp.waitForSelector('#list .prow[data-peer]');

  // CSS compositor check on launcher opaque surfaces
  await lp.click('#settings-btn');
  await lp.waitForSelector('.dlg.settings');
  const launcherBlur = await lp.evaluate(() => ({
    title: getComputedStyle(document.querySelector('.td-title')).backdropFilter,
    dlg: getComputedStyle(document.querySelector('.dlg.settings')).backdropFilter,
    tip: getComputedStyle(document.querySelector('#td-tip')).backdropFilter,
  }));
  assert.deepEqual(launcherBlur, { title: 'none', dlg: 'none', tip: 'none' });

  // savePrefs serialization, busy segment disabling, and partial-field rollback
  await lp.click('#tab-display');
  await lp.waitForSelector('[data-row="theme"] .seg');
  await lp.evaluate(() => {
    const orig = TD.ipc.updateUiPreferences;
    window.__prefQueue = [];
    window.__inFlight = 0;
    window.__maxConcurrent = 0;
    window.__sentPayloads = [];
    TD.ipc.updateUiPreferences = (prefs) => {
      window.__inFlight++;
      window.__maxConcurrent = Math.max(window.__maxConcurrent, window.__inFlight);
      window.__sentPayloads.push({ theme: prefs.theme, defaultQuality: prefs.defaultQuality, clipboardAutoSync: prefs.clipboardAutoSync });
      return new Promise((resolve, reject) => {
        window.__prefQueue.push({
          ok: () => { window.__inFlight--; orig(prefs).then(resolve, reject); },
          fail: (msg) => { window.__inFlight--; reject(new Error(msg)); },
        });
      });
    };
  });
  // Trigger 3 rapid pref edits while first IPC is held open
  await lp.click('[data-row="theme"] .seg [data-v="dark"]');
  // Theme segment must be disabled and aria-busy while in-flight
  const themeBusy = await lp.evaluate(() => ({
    busy: document.querySelector('[data-row="theme"] .seg')?.getAttribute('aria-busy'),
    disabled: [...document.querySelectorAll('[data-row="theme"] .seg button')].every(b => b.disabled),
  }));
  assert.deepEqual(themeBusy, { busy: 'true', disabled: true });
  await lp.click('[data-row="quality"] .seg [data-v="balanced"]');
  await lp.click('#sw-clipAuto');
  // Strict serialization: only 1 IPC in-flight at a time!
  assert.equal(await lp.evaluate(() => [window.__inFlight, window.__maxConcurrent, window.__prefQueue.length]).then(a => JSON.stringify(a)), JSON.stringify([1, 1, 1]));
  // Resolve #1 (theme=dark) -> #2 (quality=balanced) starts -> fail #2 -> #3 (clipAuto=false) starts -> resolve #3
  await lp.evaluate(() => window.__prefQueue.shift().ok());
  await lp.waitForFunction(() => window.__prefQueue.length === 1);
  await lp.evaluate(() => window.__prefQueue.shift().fail('disk full'));
  await lp.waitForFunction(() => window.__prefQueue.length === 1);
  await lp.evaluate(() => window.__prefQueue.shift().ok());
  await lp.waitForFunction(() => window.__inFlight === 0 && !document.querySelector('[data-row="theme"] .seg[aria-busy="true"]'));
  const prefResult = await lp.evaluate(() => ({
    maxConcurrent: window.__maxConcurrent,
    sent: window.__sentPayloads,
    themeDark: document.querySelector('[data-row="theme"] .seg [data-v="dark"]')?.getAttribute('aria-pressed'),
    qualityAuto: document.querySelector('[data-row="quality"] .seg [data-v="auto"]')?.getAttribute('aria-pressed'),
    clipAuto: document.querySelector('#sw-clipAuto')?.getAttribute('aria-checked'),
    themeErr: !!document.querySelector('[data-row="theme"] + .kv-err'),
    qualityErr: !!document.querySelector('[data-row="quality"] + .kv-err'),
  }));
  assert.equal(prefResult.maxConcurrent, 1, 'savePrefs must serialize concurrent calls');
  assert.equal(prefResult.sent.length, 3);
  assert.equal(prefResult.sent[2].theme, 'dark', '3rd save must keep 1st committed theme=dark');
  assert.equal(prefResult.sent[2].defaultQuality, 'auto', '3rd save must NOT include failed 2nd patch');
  assert.equal(prefResult.themeDark, 'true', 'committed theme=dark must not be rolled back by quality failure');
  assert.equal(prefResult.qualityAuto, 'true', 'only failed quality field must roll back');
  assert.equal(prefResult.clipAuto, 'false', '3rd patch clipAuto=false must commit cleanly');
  assert.equal(prefResult.themeErr, false);
  assert.equal(prefResult.qualityErr, true);

  // refreshSystem transient failure must NOT overwrite app.service=null with an ok toast
  await lp.click('#tab-system');
  await lp.waitForSelector('[aria-label="시스템 상태 다시 확인"]');
  const svcBadge = lp.locator('.set-pane .set-group').first().locator('.kv').first().locator('.bdg-t').first();
  const svcBefore = await svcBadge.innerText();
  await lp.evaluate(() => {
    window.__origSvc = TD.ipc.getServiceStatus;
    TD.ipc.getServiceStatus = () => Promise.reject(new Error('pipe busy'));
  });
  await lp.click('[aria-label="시스템 상태 다시 확인"]');
  await lp.waitForSelector('.toast.err');
  const svcAfter = await svcBadge.innerText();
  assert.equal(svcAfter, svcBefore, 'transient getServiceStatus error must preserve existing service status');
  await lp.evaluate(() => { TD.ipc.getServiceStatus = window.__origSvc; });
  await lp.keyboard.press('Escape');
  await lp.waitForSelector('.dlg.settings', { state: 'detached' });

  // RX cleanup: fmtSize(0) -> '0 B', stale active cannot revert terminal done, RX.delete + bounded dismissed (<=64)
  const rxAudit = await lp.evaluate(() => {
    const emit = (payload) => (window.__evHooks['tailnet://file-progress'] || []).forEach(fn => fn({ isHost: true, ...payload }));
    emit({ transferId: 'rx-zero', direction: 'receive', fileName: 'empty.txt', totalBytes: 0, bytesSent: 0, bytesPerSec: 0, state: 'transferring' });
    const zeroTip = document.querySelector('.rxchip .rx-name')?.dataset.tip || '';
    emit({ transferId: 'rx-zero', direction: 'receive', fileName: 'empty.txt', savedName: 'empty.txt', totalBytes: 0, bytesSent: 0, state: 'done' });
    emit({ transferId: 'rx-zero', direction: 'receive', fileName: 'empty.txt', totalBytes: 0, bytesSent: 0, state: 'transferring' });
    const staysDone = document.querySelector('.rxchip')?.classList.contains('done');
    document.querySelector('.rxchip .ib')?.click(); // dismiss rx-zero
    // Emit and dismiss 70 transfers -> RX map must stay empty and RX_DISMISSED capped at 64
    for (let i = 1; i <= 70; i++) {
      const id = 'rx-leak-' + i;
      emit({ transferId: id, direction: 'receive', fileName: `f${i}.bin`, totalBytes: 1024, bytesSent: 1024, state: 'done' });
      document.querySelector('.rxchip .ib')?.click();
    }
    const afterCleanup = TD.launcherState();
    // Stale event for recent dismissed id (rx-leak-70) must be ignored
    emit({ transferId: 'rx-leak-70', direction: 'receive', fileName: 'f70.bin', totalBytes: 1024, bytesSent: 512, state: 'transferring' });
    const afterStale = TD.launcherState();
    return { zeroTip, staysDone, afterCleanup, afterStale };
  });
  assert.match(rxAudit.zeroTip, /0 B/, 'fmtSize(0) must display 0 B');
  assert.equal(rxAudit.staysDone, true, 'stale active event must not revert terminal done state');
  assert.equal(rxAudit.afterCleanup.rxActive, 0, 'dismissed RX entries must be deleted from RX Map');
  assert.equal(rxAudit.afterCleanup.rxDismissed, 64, 'dismissed Set must be bounded to 64');
  assert.equal(rxAudit.afterStale.rxActive, 0, 'dismissed transfer must ignore stale progress');

  const failedRx = await lp.evaluate(() => {
    const notify = (id, values = {}) => (window.__evHooks['tailnet://file-progress'] || []).forEach(fn => fn({
      transferId: id, sessionId: 'host-session', isHost: true, direction: 'receive', fileName: 'report.txt',
      state: 'failed', error: 'user-unavailable', ...values,
    }));
    notify('viewer-selection', { isHost: false, fileName: '' });
    notify('viewer-download', { isHost: false });
    notify('unknown-role', { isHost: undefined });
    notify('sent', { direction: 'send' });
    notify('unnamed', { fileName: '   ' });
    const unrelated = TD.launcherState().rxActive;
    for (let i = 0; i < 3; i++) notify('try-' + i);
    const repeated = TD.launcherState().rxActive;
    notify('other-session', { sessionId: 'another-host-session' });
    return { unrelated, repeated, distinct: document.querySelectorAll('.rxchip.failed').length };
  });
  assert.deepEqual(failedRx, { unrelated: 0, repeated: 1, distinct: 2 });

  // refreshSeq: slow failing refreshPeers must not clobber newer peersUpdated or show stale error banner
  const refreshAudit = await lp.evaluate(async () => {
    const orig = TD.ipc.refreshPeers;
    let failSlow;
    TD.ipc.refreshPeers = () => new Promise((_, reject) => { failSlow = reject; });
    document.querySelector('#refresh').click();
    await new Promise(r => setTimeout(r, 10));
    const emitPeers = (tn) => (window.__evHooks['tailnet://peers-updated'] || []).forEach(fn => fn(tn));
    emitPeers({
      installed: true, running: true, selfIp: '100.64.0.1', selfHostName: 'Me', tailnetName: 't.ts.net',
      peers: [{ peerId: 'fresh-peer', hostName: 'Fresh-Box', tailscaleIp: '100.64.0.99', dnsName: 'fresh.ts.net', os: 'windows', online: true, connectionKind: 'direct', latencyMs: 5 }],
    });
    failSlow(new Error('stale timeout'));
    await new Promise(r => setTimeout(r, 20));
    TD.ipc.refreshPeers = orig;
    return {
      noticeHidden: document.querySelector('#notice').hidden,
      hasFreshPeer: !!document.querySelector('#list [data-peer="fresh-peer"]'),
    };
  });
  assert.deepEqual(refreshAudit, { noticeHidden: true, hasFreshPeer: true });

  // adoptViewerSessions: stale 'live' rows absent from backend viewerSessions must reset back to 'idle'
  const adoptAudit = await lp.evaluate(async () => {
    const origGet = TD.ipc.getAppState;
    const emitSession = (info) => (window.__evHooks['tailnet://session-state'] || []).forEach(fn => fn(info));
    const base = await origGet();
    const peerId = base.tailnet.peers[0].peerId;
    TD.ipc.getAppState = async () => ({ ...base, viewerSessions: [{ sessionId: 'sess-stale-1', peerId, peerName: 'P', state: 'connected', openMonitorIds: [1] }] });
    emitSession({ sessionId: 'sess-stale-1', peerId, state: 'connected' });
    await new Promise(r => setTimeout(r, 20));
    const liveRow = TD.launcherState().rows.find(r => r.id === peerId)?.phase;
    // Now backend reports zero viewerSessions; trigger syncSessions via another sessionState
    TD.ipc.getAppState = async () => ({ ...base, viewerSessions: [] });
    emitSession({ sessionId: 'sess-other-2', peerId, state: 'connected' });
    await new Promise(r => setTimeout(r, 20));
    const afterReset = TD.launcherState().rows.find(r => r.id === peerId)?.phase;
    TD.ipc.getAppState = origGet;
    return { liveRow, afterReset };
  });
  assert.deepEqual(adoptAudit, { liveRow: 'live', afterReset: 'idle' });

  // IME isComposing Enter guard in palette
  await lp.keyboard.press('Control+k');
  await lp.waitForSelector('.dlg.palette input');
  const imeBlocked = await lp.evaluate(() => {
    const input = document.querySelector('.dlg.palette input');
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', isComposing: true, bubbles: true, cancelable: true }));
    return !!document.querySelector('.dlg.palette');
  });
  assert.equal(imeBlocked, true, 'IME composing Enter must not execute/close palette');
  await lp.keyboard.press('Escape');

  await lp.waitForFunction(() => TD.launcherState().rxActive === 0, null, { timeout: 12000 });
  assert.equal(await lp.locator('.rxchip').count(), 0, 'failed transfer notices must expire');
  await lp.close();
  console.log('Frontend perf regressions: chorded mouse buttons, 0x0 norm, GPU CSS, savePrefs serialization, refreshSystem, RX cleanup, refreshSeq, and IME guard passed.');
}

// A viewer whose frames, key requests, pings and session teardown are scripted by the test.
async function scripted(ctx, params = '') {
  const p = await viewer(ctx, params);
  await p.waitForFunction(() => TD.viewerState().canInput);
  await p.evaluate(() => {
    const q = window.q = { mode: 'empty', polls: 0, keys: 0, pings: 0, disconnects: 0, closes: 0, frames: [], hung: null };
    q.frame = ({ codec = 1, key = true } = {}) => {
      const buf = new ArrayBuffer(62), view = new DataView(buf);
      for (const k of [8, 12, 16, 30, 42, 46]) view.setUint32(k, 1);
      view.setUint8(28, codec); view.setUint8(29, key ? 1 : 0); view.setUint32(54, 4);
      return buf;
    };
    TD.ipc.pollViewerFrame = async () => {
      q.polls++;
      if (q.mode === 'fail') throw Error('poll failed');
      if (q.mode === 'hang') { q.mode = 'empty'; return new Promise(resolve => { q.hung = resolve; }); }
      if (q.mode === 'array') return Array.from(new Uint8Array(q.frame()));
      return q.frames.shift() || new ArrayBuffer(0);
    };
    TD.ipc.sendSessionControl = async (_id, c) => { if (c.kind === 'requestKeyframe') q.keys++; };
    TD.ipc.pingPeer = async () => { q.pings++; return { connectionKind: 'direct', latencyMs: 1 }; };
    TD.ipc.disconnectSession = async () => { q.disconnects++; };
    TD.ipc.closeViewerWindow = async () => { q.closes++; };
    q.signal = () => TD.mock.simulateFrameReady(1);
    q.wait = ms => new Promise(r => setTimeout(r, ms));
  });
  return p;
}

async function recovery(ctx) {
  let p = await scripted(ctx);
  // Half a second of failures at 60Hz must not end the session.
  const burst = await p.evaluate(async () => {
    q.mode = 'fail';
    q.polls = 0;
    for (let i = 0; i < 40; i++) { q.signal(); await q.wait(16); }
    const polls = q.polls, ended = TD.viewerState().ended, drawn = TD.viewerStats.framesDrawn;
    q.mode = 'empty';
    q.frames.push(q.frame());
    await q.wait(1500);
    return { polls, ended, drawn: TD.viewerStats.framesDrawn - drawn };
  });
  assert.equal(burst.ended, false);
  assert(burst.polls >= 1 && burst.polls < 15, 'failures must back off: ' + burst.polls);
  assert.equal(burst.drawn, 1);

  // Ten seconds without one good reply ends the view, then closes this window only.
  await p.evaluate(async () => {
    const real = performance.now.bind(performance);
    let skew = 0;
    performance.now = () => real() + skew;
    q.mode = 'fail';
    await q.wait(700);
    skew = 11000;
  });
  await p.waitForFunction(() => TD.viewerState().ended);
  assert.equal(await p.locator('#card-actions button').count(), 2);
  assert.equal(await p.evaluate(() => q.closes), 0, 'the card stays readable first');
  await p.waitForFunction(() => q.closes === 1, null, { timeout: 15000 });
  assert.equal(await p.evaluate(() => q.disconnects), 0, 'the backend decides whether the session ends');
  await p.close();

  // A reply that never arrives times out; the stream restarts from a keyframe.
  p = await scripted(ctx);
  await p.evaluate(() => { q.keys = 0; q.mode = 'hang'; q.signal(); });
  await p.waitForFunction(() => q.hung && q.keys > 0, null, { timeout: 8000 });
  const hung = await p.evaluate(async () => {
    const drawn = () => TD.viewerStats.framesDrawn;
    const start = drawn();
    q.hung(q.frame());
    await q.wait(50);
    const late = drawn() - start;
    q.frames.push(q.frame({ key: false }));
    await q.wait(400);
    const delta = drawn() - start;
    q.frames.push(q.frame());
    await q.wait(400);
    return { late, delta, key: drawn() - start, ended: TD.viewerState().ended };
  });
  assert.deepEqual(hung, { late: 0, delta: 0, key: 1, ended: false });

  // A broken tile frame blocks deltas until a full keyframe is applied.
  const baseline = await p.evaluate(async () => {
    const drawn = () => TD.viewerStats.framesDrawn;
    const feed = async frame => { q.frames.push(frame); q.signal(); await q.wait(100); };
    const start = drawn();
    await feed(q.frame({ codec: 2 })); // Not a zlib stream.
    await q.wait(500);
    q.keys = 0;
    await q.wait(1500);
    const asked = q.keys > 0;
    await feed(q.frame({ key: false }));
    const delta = drawn() - start;
    await feed(q.frame());
    await feed(q.frame({ key: false }));
    return { asked, delta, after: drawn() - start };
  });
  assert.deepEqual(baseline, { asked: true, delta: 0, after: 2 });

  // The H.264 sink tracks its own keyframe wait, so it takes over from the tile baseline.
  const takeover = await p.evaluate(async () => {
    const frame = TD.frame;
    TD.frame = { ...frame, H264Sink: class { waitKey = false; held() { return false; } feed() { return true; } close() {} } };
    const feed = async buf => { q.frames.push(buf); q.signal(); await q.wait(100); };
    await feed(q.frame({ codec: 2 }));
    await feed(q.frame({ codec: 3 }));
    q.keys = 0;
    await q.wait(1500);
    const keys = q.keys;
    TD.frame = frame;
    await feed(q.frame());
    return keys;
  });
  assert.equal(takeover, 0, 'a healthy H.264 pane must stop asking for keyframes');

  // A decoder in error backoff drops keyframes, so the viewer must not keep asking for them.
  const cooling = await p.evaluate(async () => {
    const frame = TD.frame;
    let held = true;
    TD.frame = { ...frame, H264Sink: class { waitKey = true; held() { return held; } feed() { return false; } close() {} } };
    const feed = async () => { q.frames.push(q.frame({ codec: 3 })); q.signal(); await q.wait(100); };
    await feed();
    q.keys = 0;
    await feed();
    await q.wait(700);
    const during = q.keys;
    held = false;
    await q.wait(700);
    const after = q.keys > during;
    TD.frame = frame;
    await feed(); // Parsed by the real module again; the tile keyframe below replaces the sink.
    q.frames.push(q.frame());
    q.signal();
    await q.wait(100);
    return { during, after };
  });
  assert.deepEqual(cooling, { during: 0, after: true });

  // Hidden windows neither poll nor ping; showing them again asks for one keyframe per pane.
  await p.evaluate(() => {
    q.hidden = false;
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => q.hidden });
    q.hidden = true;
    document.dispatchEvent(new Event('visibilitychange'));
  });
  const quiet = await p.evaluate(async () => {
    await q.wait(100);
    q.polls = q.pings = q.keys = 0;
    q.signal();
    await q.wait(5400);
    const hidden = [q.polls, q.pings, q.keys];
    q.hidden = false;
    document.dispatchEvent(new Event('visibilitychange'));
    // Read now: the 5s ping interval may tick again during the wait.
    const keys = q.keys, pings = q.pings;
    await q.wait(100);
    return { hidden, keys, resumed: q.polls > 0 && pings === 1 };
  });
  assert.deepEqual(quiet, { hidden: [0, 0, 0], keys: 1, resumed: true });

  // The number-array IPC fallback reloads the window once, then shows the error card.
  await Promise.all([p.waitForEvent('load'), p.evaluate(() => { setTimeout(() => { q.mode = 'array'; q.signal(); }, 0); })]);
  await ready(p);
  assert.equal(await p.evaluate(() => sessionStorage.getItem('td.ipcFallbackReload')), '1');
  await p.evaluate(async () => {
    // Let startup reads finish, so only the fallback reply is counted below.
    TD.ipc.pollViewerFrame = async () => new ArrayBuffer(0);
    await new Promise(r => setTimeout(r, 300));
    window.polls = 0;
    window.drawn = TD.viewerStats.framesDrawn;
    TD.ipc.pollViewerFrame = async () => { polls++; return [0, 0, 0]; };
    TD.mock.simulateFrameReady(1);
  });
  await p.waitForFunction(() => TD.viewerState().ended);
  await p.waitForTimeout(600);
  assert.deepEqual(await p.evaluate(() => [polls, TD.viewerStats.framesDrawn - drawn]), [1, 0]);
  await p.close();

  // A removed pane hands its canvas memory back; a remaining pane keeps its own.
  p = await viewer(ctx, 'monitors=2');
  await toolbar(p);
  await p.click('#b-split');
  await untilOrder(p, [1, 2]);
  await ready(p);
  await p.evaluate(() => { window.canvases = [1, 2].map(id => document.querySelector('.pane[data-mon="' + id + '"] canvas')); });
  await toolbar(p);
  await p.keyboard.press('Escape');
  await toolbar(p);
  await p.click('#mseg button[data-mid="2"]');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 1);
  const sizes = await p.evaluate(() => canvases.map(c => [c.isConnected, c.width > 0 && c.height > 0]));
  assert.deepEqual(sizes.sort(), [[false, false], [true, true]]);
  await p.close();
  console.log('Recovery: timed failure limit, window cleanup, poll timeout, IPC fallback, tile baseline, decoder backoff, hidden pause and canvas release passed.');
}

async function run() {
  const browser = await launch();
  try {
    const scenarios = [moving, foreground, guard, splitEditor, arrange, tools, limits, delivery, interruptions, reconciliation, delays, editor, launchLayouts, fallback, h264AndSession, frontendPerfRegressions, recovery, matrix];
    assert(!process.env.TND_CASE || scenarios.some(s => s.name === process.env.TND_CASE), 'Unknown TND_CASE');
    for (const scenario of scenarios) {
      if (process.env.TND_CASE && scenario.name !== process.env.TND_CASE) continue;
      const ctx = await context(browser, errors);
      try { await scenario(ctx); }
      catch (e) {
        for (const page of ctx.pages()) {
          await shot(page, 'failure-' + scenario.name).catch(() => {});
          console.error(scenario.name, await state(page).catch(() => 'No viewer'));
        }
        throw e;
      } finally { await ctx.close(); }
    }
    assert.deepEqual(errors, []);
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
}

run().catch(e => { console.error(e); process.exitCode = 1; });

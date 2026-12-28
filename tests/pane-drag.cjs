// Exercise native browser pointer capture against mock video and IPC only.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { origin, launch, context, reconnecting, reconnected } = require('./browser-support.cjs');
const shots = process.env.TND_WORKSPACE_SHOTS;
if (shots) fs.mkdirSync(shots, { recursive: true });
const errors = [];
const pane = id => '.pane[data-mon="' + id + '"]';
const badge = id => pane(id) + ' .ptag';
const center = box => [box.x + box.width / 2, box.y + box.height / 2];
const shot = async (p, name) => {
  if (shots) await p.screenshot({ path: path.join(shots, 'after-' + name + '.png'), animations: 'disabled' });
};
const ordered = (p, layout, ids) => p.waitForFunction(({ layout, ids }) =>
  document.querySelector('#panes')?.dataset.layout === layout &&
  TD.viewerState().winIds.join(',') === ids && !document.querySelector('.pane.waiting'), { layout, ids: ids.join(',') });
const undo = p => p.locator('.toast.ok .btn').first().click();

async function openSplit(p, count, language, session) {
  await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-' + session + '&monitorId=1&monitors=' + count + '&lang=' + language);
  await p.waitForFunction(() => window.TD?.viewerState?.()?.winIds.length && !document.querySelector('.pane.waiting'));
  await p.mouse.move(p.viewportSize().width / 2, 3);
  if (await p.locator('#tb').evaluate(el => el.inert)) await p.keyboard.press('Control+Alt+Home');
  await p.click('#b-split');
  await p.waitForFunction(n => TD.viewerState().winIds.length === n, count);
  if (count === 4) await p.click('#split-pop [data-v="hero-top-4"]');
  await p.click('#b-split');
  await p.waitForFunction(() => !document.querySelector('.pane.waiting'));
}

async function split(p, count, language, theme) {
  await p.addInitScript(prefs => localStorage.setItem('td.mock.prefs', JSON.stringify(prefs)), { language, theme });
  await openSplit(p, count, language, 'arrange');
  if (count === 3) {
    // Match a large primary and two stacked views, with monitor 3 already second.
    await p.click(badge(3), { button: 'right' });
    await p.click('.monitor-menu [data-op="before"]');
    await ordered(p, 'hero-left-3', [1,3,2]);
    await p.evaluate(() => document.querySelectorAll('.toast .ib').forEach(b => b.click()));
    const [x] = center(await p.locator('.split-sash[data-axis=x]').boundingBox());
    await p.mouse.move(x, 120);
    await p.mouse.down();
    await p.mouse.move(p.viewportSize().width * .85, 120);
    await p.mouse.up();
  }
  await p.evaluate(() => {
    window.original = new Map(Array.from(document.querySelectorAll('.pane'), el => [el.dataset.mon, el.querySelector('canvas')]));
    window.remote = [];
    const call = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input') remote.push(args.event.kind);
      if (['set_window_monitors', 'set_session_monitors', 'open_viewer_window'].includes(cmd)) remote.push(cmd);
      return call(cmd, args);
    };
  });
}

async function start(p, id) {
  const source = await p.locator(badge(id)).boundingBox();
  await p.mouse.move(source.x + 10, source.y + 12);
  await p.mouse.down();
  await p.evaluate(() => { remote.length = 0; });
}

async function preview(p, layout, ids, from, orientation) {
  const result = await p.evaluate(() => {
    const g = document.querySelector('#pane-drag-ghost');
    const mini = g.querySelector('.split-mini');
    const guide = document.querySelector('.pane-drop-guide');
    const b = g.getBoundingClientRect(), line = guide.getBoundingClientRect();
    return {
      layout: mini.dataset.layout, ids: Array.from(mini.children, el => Number(el.textContent)),
      source: Number(mini.querySelector('.inserted').textContent),
      inside: b.left >= 0 && b.right <= innerWidth && b.top >= 0 && b.bottom <= innerHeight,
      clipped: Array.from(g.querySelectorAll('span')).some(el => el.scrollWidth > el.clientWidth + 1 || el.scrollHeight > el.clientHeight + 1),
      plain: guide.hidden || getComputedStyle(guide).boxShadow === 'rgba(255, 255, 255, 0.92) 0px 0px 0px 1px, rgba(0, 0, 0, 0.6) 0px 0px 0px 2px',
      orientation: guide.hidden ? 'none' : line.width <= 4 ? 'vertical' : line.height <= 4 ? 'horizontal' : 'swap',
      missing: TD.i18n.missing, overflow: document.documentElement.scrollWidth - innerWidth,
      still: Array.from(document.querySelectorAll('.pane')).every(el => original.get(el.dataset.mon) === el.querySelector('canvas')),
      remote,
    };
  });
  assert.deepEqual(result, { layout, ids, source: from, inside: true, clipped: false, plain: true, orientation, missing: [], overflow: 0, still: true, remote: [] });
}

async function insert(p, full, language, theme) {
  const original = await p.locator(pane(1)).boundingBox();
  const x = original.width + 2, y = original.height / 2;
  await start(p, 3);
  if (full) {
    await p.mouse.move(original.width / 2, y);
    await preview(p, 'hero-left-3', [3,1,2], 3, 'swap');
    await shot(p, 'swap');
    await p.mouse.move(original.width - 15, y);
    await preview(p, 'cols-3', [1,3,2], 3, 'vertical');
    await p.keyboard.press('Escape');
    await p.mouse.up();
    await ordered(p, 'hero-left-3', [1,3,2]);
    assert.equal(await p.locator('#pane-drag-ghost:visible,.pane-drop-guide:visible,.drop-target').count(), 0);
    await start(p, 3);
  }
  // Release at the exact T junction. The primary slot has the same neighbor
  // in the new row, so the order by itself would previously have been a no-op.
  await p.mouse.move(x, y);
  assert.equal(await p.evaluate(([x,y]) => document.elementFromPoint(x,y).dataset.axis, [x,y]), 'x');
  await preview(p, 'cols-3', [1,3,2], 3, 'vertical');
  await shot(p, 'between-' + language + '-' + theme + '-' + p.viewportSize().width);
  await p.mouse.up();
  await ordered(p, 'cols-3', [1,3,2]);
  const middle = await p.locator(pane(3)).boundingBox();
  assert(middle.x > 0 && middle.x + middle.width < p.viewportSize().width && middle.height === original.height);
  if (!full) return;
  await shot(p, 'inserted');
  await undo(p);
  await ordered(p, 'hero-left-3', [1,3,2]);
  assert.deepEqual(await p.locator(pane(1)).boundingBox(), original, 'undo restores divider ratios');
  await p.locator(badge(3)).press('Shift+F10');
  await p.keyboard.press('End');
  await p.locator('.monitor-menu [data-op="between"]:focus').waitFor();
  await p.keyboard.press('Enter');
  await ordered(p, 'cols-3', [1,3,2]);
  const last = await p.locator(pane(2)).boundingBox();
  await start(p, 3);
  await p.mouse.move(last.x + last.width / 2, last.height * .12);
  await preview(p, 'hero-left-3', [1,3,2], 3, 'horizontal');
  await p.mouse.up();
  await ordered(p, 'hero-left-3', [1,3,2]);
  await undo(p);
  await ordered(p, 'cols-3', [1,3,2]);
  const [gap] = center(await p.locator('.split-sash[data-axis=x1]').boundingBox());
  await start(p, 3);
  await p.mouse.move(gap, y);
  await preview(p, 'cols-3', [1,3,2], 3, 'none');
  await p.mouse.up();
  await start(p, 2);
  await p.mouse.move(gap, y);
  await preview(p, 'cols-3', [1,2,3], 2, 'vertical');
  await p.mouse.up();
  await ordered(p, 'cols-3', [1,2,3]);
  await undo(p);
  await ordered(p, 'cols-3', [1,3,2]);
  // The mock closes the viewer on pagehide. Reopen split on the same peer.
  await openSplit(p, 3, language, 'restore');
  await ordered(p, 'cols-3', [1,3,2]);
}

async function rows(p) {
  const [,gap] = center(await p.locator('.split-sash[data-axis=y]').boundingBox());
  await start(p, 4);
  await p.mouse.move(p.viewportSize().width / 2, gap);
  await preview(p, 'rows-4', [1,4,2,3], 4, 'horizontal');
  await shot(p, 'rows');
  await p.mouse.up();
  await ordered(p, 'rows-4', [1,4,2,3]);
  assert.equal(await p.locator('.split-sash[aria-orientation=horizontal]').count(), 3);
  await undo(p);
  await ordered(p, 'hero-top-4', [1,2,3,4]);
}

async function detachedRecovery(browser) {
  const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 } });
  const ready = page => page.waitForFunction(() =>
    window.TD?.viewerState?.().canInput && !document.querySelector('.pane.waiting'));
  const lost = page => page.locator('.toast.warn .toast-message', { hasText: '이 모니터가 원격 PC에서 분리되었습니다' });
  try {
    const p = await ctx.newPage();
    await openSplit(p, 3, 'ko', 'recovery');
    const popup = ctx.waitForEvent('page');
    await p.click(pane(3) + ' .ptag-more');
    await p.click('.monitor-menu [data-op="detach"]');
    const other = await popup;
    await ready(other);
    await p.bringToFront();
    await p.waitForFunction(() => TD.viewerState().winIds.join() === '1,2');
    await ready(p);
    await p.locator(pane(2) + ' canvas').click();
    await p.keyboard.press('Control+Alt+z');
    await p.locator(pane(2) + '.is-zen').waitFor();
    for (const page of [p, other]) await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.input = [];
      TD.mock.invoke = async (cmd, args) => {
        const result = await invoke(cmd, args);
        if (cmd === 'send_session_input' && result) input.push(args.event);
        return result;
      };
    });

    // Disconnect during a captured drag. The host assigns A's old ID to B
    // and B's old ID to A; a stale zoom would display A instead of B.
    await p.mouse.move(640, 400);
    await p.mouse.down();
    await p.waitForFunction(() => input.some(e => e.kind === 'mouseButton' && e.pressed));
    const restore = async remove => {
      await reconnecting(p);
      await other.waitForFunction(() => TD.viewerState().reconnecting);
      await p.evaluate(remove => {
        const id = TD.params().get('sessionId');
        const sessions = JSON.parse(localStorage.getItem('td.mock.sessions'));
        const windows = JSON.parse(localStorage.getItem('td.mock.wins'));
        const remap = remove ? [null, 1, null, 2] : [null, 2, 1, 3];
        const change = mid => remap[mid];
        const host = sessions[id];
        host.monitors = host.monitors.filter(m => change(m.id) != null).map(m => ({
          ...m, id: change(m.id), isPrimary: remove ? m.id === 1 : m.isPrimary,
          originX: m.originX - (remove ? 1920 : 0), originY: m.originY + (remove ? 180 : 0),
        })).reverse();
        host.activeMonitorId = host.monitors.find(m => m.isPrimary).id;
        for (const [label, ids] of Object.entries(windows[id].wins)) {
          windows[id].wins[label] = ids.map(change).filter(mid => mid != null);
        }
        localStorage.setItem('td.mock.wins', JSON.stringify(windows));
        localStorage.setItem('td.mock.sessions', JSON.stringify(sessions));
        input.length = 0;
        TD.mock.waitFrame = true;
      }, remove);
      await reconnected(p);
      if (remove) await lost(p).waitFor();
      else await p.waitForFunction(() => !TD.viewerState().reconnecting && TD.viewerState().activeMid === 1);
      assert.equal(await p.evaluate(() => TD.viewerState().canInput), false);
      if (!remove) await p.mouse.up();
      await p.evaluate(() => {
        TD.mock.waitFrame = false;
        for (const id of TD.viewerState().winIds) TD.mock.simulateFrameReady(id);
      });
      await ready(p);
      assert.deepEqual(await p.evaluate(() => input.filter(e => e.kind === 'mouseButton')), []);
    };
    const click = async (page, id) => {
      await page.bringToFront();
      await ready(page);
      await page.evaluate(() => { input.length = 0; });
      await page.locator(pane(id) + ' canvas').click();
      await page.waitForFunction(() => input.some(e => e.kind === 'mouseButton' && !e.pressed));
      assert.deepEqual(await page.evaluate(() => input.filter(e => e.kind === 'mouseButton').map(e => e.pressed)), [true, false]);
      assert.deepEqual(await page.evaluate(() => [...new Set(input.filter(e => e.kind === 'mouseMove').map(e => e.monitorId))]), [id]);
    };
    await restore(false);
    assert.equal(await p.evaluate(() => TD.viewerState().zenMid), 1);
    assert.equal(await lost(p).count(), 0);
    await click(p, 1);
    await click(other, 3);

    // Remove A while B is enlarged. C stays detached but now uses A's ID.
    await p.bringToFront();
    await restore(true);
    assert.deepEqual(await p.evaluate(() => TD.viewerState().winIds), [1]);
    assert.equal(await p.evaluate(() => TD.viewerState().zenMid), null);
    await click(p, 1);
    await click(other, 2);
    assert.deepEqual(await other.evaluate(() => TD.viewerState().winIds), [2]);
    assert.deepEqual(errors, []);
  } finally { await ctx.close(); }
}

async function run() {
  const browser = await launch();
  const checks = [[1280,800,'ko','dark',3], [960,640,'en','light',4]];
  if (shots) checks.push([2560,1370,'ko','dark',3,1.5], [960,640,'zh','dark',3], [1280,800,'ja','light',3],
    [1600,920,'en','dark',3], [1600,920,'ko','light',3]);
  try {
    for (const [width,height,lang,theme,count,deviceScaleFactor = 1] of checks) {
      const ctx = await context(browser, errors, { viewport: { width, height }, deviceScaleFactor, colorScheme: theme });
      const p = await ctx.newPage();
      try {
        await split(p, count, lang, theme);
        if (count === 3) await insert(p, width === 1280 && lang === 'ko', lang, theme);
        else await rows(p);
        assert.deepEqual(errors, []);
      } catch (e) {
        console.error({width,height,lang,theme,count,errors});
        await shot(p, 'failure');
        throw e;
      } finally { await ctx.close(); }
    }
    await detachedRecovery(browser);
    console.log('Pane insertion, keyboard, cancel, undo, video reuse and detached reconnect passed.');
  } finally { await browser.close(); }
}

run().catch(e => { console.error(e); process.exitCode = 1; });

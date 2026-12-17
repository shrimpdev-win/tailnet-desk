// Exercise native browser pointer capture against mock video and IPC only.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { origin, launch, context } = require('./browser-support.cjs');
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
      orientation: guide.hidden ? 'none' : line.width <= 4 ? 'vertical' : line.height <= 4 ? 'horizontal' : 'swap',
      missing: TD.i18n.missing, overflow: document.documentElement.scrollWidth - innerWidth,
      still: Array.from(document.querySelectorAll('.pane')).every(el => original.get(el.dataset.mon) === el.querySelector('canvas')),
      remote,
    };
  });
  assert.deepEqual(result, { layout, ids, source: from, inside: true, clipped: false, orientation, missing: [], overflow: 0, still: true, remote: [] });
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
    console.log('Pane insertion, keyboard, cancel, undo, restore and video reuse passed in ' + checks.length + ' configurations.');
  } finally { await browser.close(); }
}

run().catch(e => { console.error(e); process.exitCode = 1; });

// Isolated viewer controls. Uses the app markup and CSP with in-memory viewer callbacks.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch } = require('./browser-support.cjs');

const ui = path.resolve('ui');
const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const viewer = fs.readFileSync(path.join(ui, 'viewer.html'), 'utf8');
const dictionaries = [...viewer.matchAll(/src="scripts\/(i18n\/[^"]+)\.js"/g)].map(m => m[1]);
const fixture = '<!doctype html><meta charset="utf-8">' +
  ['tokens', 'base', 'icons', 'viewer', 'viewer-tools'].map(file => '<link rel="stylesheet" href="styles/' + file + '.css">').join('') +
  [...new Set(['i18n', ...dictionaries, 'i18n/tools', 'dom', 'tooltip', 'viewer-tools'])]
    .map(file => '<script defer src="scripts/' + file + '.js"></script>').join('') +
  '<body class="viewer">' + viewer.slice(viewer.indexOf('<div id="ov"'), viewer.indexOf('<aside id="qa-dock"'));
const origin = 'https://tools.test';
const shots = process.env.TND_TOOL_SHOTS;
if (shots) fs.mkdirSync(shots, { recursive: true });
const errors = [];

async function setup(context, peer, lang = 'ko') {
  const page = await context.newPage();
  page.on('pageerror', e => errors.push(e.stack || String(e)));
  page.on('console', e => { if (e.type() === 'error') errors.push(e.text()); });
  await page.goto(origin + '/?lang=' + lang);
  await page.evaluate(peer => {
    const { $, $$, h, t } = TD;
    TD.i18n.apply();
    document.documentElement.dataset.theme = 'dark';
    const ov = $('#ov'), tb = $('#tb'), menu = $('#cpop');
    const state = window.state = { open: true, allow: true, prepares: 0 };
    $('#b-vadd').hidden = false;
    $('#b-file').setAttribute('aria-label', t('파일 관리'));
    $('#c-name').textContent = 'Studio-Workstation-2026';
    $('#c-dot').classList.add('ok');
    $('#c-ms').textContent = '8ms';
    $('#c-fps').textContent = '7fps';
    $('#c-codec').textContent = 'H.264';
    for (const id of ['1', '2', 'VDD 3', '4']) $('#mseg').append(h('button', { type: 'button', text: id }));
    const mode = TD.switchBtn(false, t('클릭으로만 툴바 열기'), enabled => {
      mode.setAttribute('aria-checked', String(enabled));
      ov.classList.toggle('click-only', enabled);
      tools.refresh();
    }, { id: 'custom-click-only' });
    menu.append(
      h('div', { class: 'pp-h' }, [h('strong', { text: t('툴바 편집') })]),
      h('div', { class: 'cp-body' }, [
        h('div', { class: 'cp-settings' }, [
          h('div', { class: 'cp-mode' }, [h('div', {}, [
            h('strong', { text: t('클릭으로만 툴바 열기') }), h('p', { id: 'click-only-desc' }),
          ]), mode]),
        ]),
        h('div', { class: 'cp-items' }, [
          h('div', { class: 'cp-list' }, $$('button[data-item]', tb).map(button =>
            h('button', { class: 'cp-it' }, [h('span', { class: 'ell', text: button.getAttribute('aria-label') })]))),
        ]),
      ]),
    );
    function closePop() { menu.hidden = true; }
    function setOpen(on) {
      state.open = on;
      ov.classList.toggle('idle', !on);
      tb.inert = !on;
      if (!on) closePop();
      tools.refresh();
    }
    window.tools = TD.viewerTools.create({
      toggle: () => setOpen(!state.open), open: () => state.open, reveal: () => setOpen(true),
      closePop, focus: () => $('.rc')?.focus(), canDrag: () => state.allow, prepare: () => { state.prepares++; },
    });
    $('#b-custom').addEventListener('click', () => {
      menu.hidden = !menu.hidden;
      if (!menu.hidden) tools.settings(menu);
      tools.refresh();
    });
    window.addEventListener('keydown', e => {
      if (e.code === 'Home' && e.ctrlKey && e.altKey) { e.preventDefault(); setOpen(!state.open); }
    });
    setOpen(true);
    tools.connect(peer);
  }, peer);
  return page;
}

/* The handle hides itself 1 s after the last movement near it. */
async function showHandle(page) {
  const { x, y } = await rect(page, '#handle');
  await page.mouse.move(x + 2, y);
  await page.mouse.move(x, y);
}

async function rect(page, selector) {
  return page.locator(selector).evaluate(el => {
    const { left, top, width, height, right, bottom } = el.getBoundingClientRect();
    return { left, top, width, height, right, bottom, x: left + width / 2, y: top + height / 2 };
  });
}

async function drag(page, selector, x, y, interrupt) {
  const from = await rect(page, selector);
  await page.mouse.move(from.x, from.y);
  await page.mouse.down();
  await page.mouse.move(x, y, { steps: 4 });
  if (interrupt) await interrupt();
  await page.mouse.up();
  assert.equal(await page.evaluate(() => tools.dragging()), false);
}

async function geometry(page) {
  const issues = await page.evaluate(() => {
    const result = [];
    const elements = TD.$$('#handle, #tb, #perf-panel, #perf-details, #ov > .pop, #tb > *, #custom-reset-position');
    for (const el of elements) {
      if (el.closest('[hidden]') || getComputedStyle(el).visibility === 'hidden') continue;
      const r = el.getBoundingClientRect();
      if (!r.width || !r.height || r.left < -.1 || r.top < -.1 || r.right > innerWidth + .1 || r.bottom > innerHeight + .1)
        result.push([el.id || el.className, r.toJSON()]);
      if (el.scrollWidth > el.clientWidth + 2 && !el.matches('.tsep, #perf-panel'))
        result.push([el.id, 'clipped', el.scrollWidth, el.clientWidth]);
    }
    // Chromium can create an empty style attribute when a native range is initialized.
    for (const el of TD.$$('[style]')) {
      if (!el.matches('#custom-transparency[type="range"][style=""]')) result.push('Unexpected inline style on ' + el.id);
    }
    return result;
  });
  if (issues.length) errors.push({ viewport: page.viewportSize(), issues });
}
async function shot(page, name) {
  if (shots) await page.screenshot({ path: path.join(shots, name + '.png'), scale: 'css' });
}

async function interactions(context) {
  const page = await setup(context, 'Studio-A');
  assert.equal(await page.evaluate(() => tools.pinned()), false);
  assert.equal((await rect(page, '#tb')).top, 8);
  const before = await rect(page, '#b-custom');
  await page.evaluate(() => {
    TD.$('#c-ms').textContent = '9999ms';
    TD.$('#c-fps').textContent = '144fps';
    tools.refresh();
  });
  assert.deepEqual(await rect(page, '#b-custom'), before);
  await page.click('#b-pin');
  assert.equal(await page.evaluate(() => tools.pinned()), true);
  await page.click('#b-custom');
  await page.click('#custom-click-only');
  await page.click('#b-custom');
  for (const [x, y] of [[0, 200], [1279, 799]]) {
    await drag(page, '#chip', x, y);
    assert.equal(await page.evaluate(() => state.open), true);
    const body = await rect(page, '#tb');
    assert.ok(body.top > 8);
    if (x === 0) assert.equal(body.left, 0);
    else assert.equal(body.right, 1280);
    for (let i = 0; i < 20; i++) {
      if (i % 2) await showHandle(page);
      assert.equal(await page.isVisible('#handle'), !!(i % 2));
      await page.click(i % 2 ? '#handle' : '#b-collapse');
      assert.equal(await page.evaluate(() => state.open), !!(i % 2));
      if (i % 2) assert.deepEqual(await rect(page, '#tb'), body);
      else {
        const thumb = await rect(page, '#handle');
        if (x === 0) assert.equal(thumb.left, body.left);
        else assert.equal(thumb.right, body.right);
      }
    }
    await page.click('#b-custom');
    await geometry(page);
    assert.deepEqual(await rect(page, '#tb'), body);
    await page.click('#b-custom');
  }
  const position = await rect(page, '#tb');
  await drag(page, '#chip', 450, 260, () => page.keyboard.press('Escape'));
  assert.deepEqual(await rect(page, '#tb'), position);
  await drag(page, '#chip', 480, 300, () => page.evaluate(() => window.dispatchEvent(new Event('blur'))));
  assert.deepEqual(await rect(page, '#tb'), position);
  const chip = await rect(page, '#chip');
  await drag(page, '#chip', chip.x - 80, chip.y - 30);
  assert.equal((await rect(page, '#chip')).x, chip.x - 80);
  assert.equal((await rect(page, '#tb')).y, position.y - 30);
  assert.equal(await page.evaluate(() => state.open), true);
  const expanded = await rect(page, '#tb');
  await page.keyboard.press('Control+Alt+Home');
  assert.equal(await page.evaluate(() => state.open), false);
  const folded = await rect(page, '#handle');
  assert.ok(Math.abs(folded.x - expanded.x) <= .5 && Math.abs(folded.y - expanded.y) <= .5,
    'a floating toolbar must collapse onto its actual center');
  await drag(page, '#handle', 1000, 150, async () => {
    const stable = await page.evaluate(() => {
      const handle = TD.$('#handle');
      const box = () => JSON.stringify(handle.getBoundingClientRect());
      const before = box();
      tools.setTransfer(1, 25);
      const during = box();
      tools.setTransfer(0, null);
      return tools.dragging() && before === during && before === box();
    });
    assert.ok(stable, 'file progress must not change grip travel during drag');
  });
  assert.equal(await page.evaluate(() => state.open), false);
  await page.keyboard.press('Control+Alt+Home');
  assert.equal(await page.evaluate(() => tools.pinned()), true);
  await page.click('#b-perf');
  assert.equal(await page.locator('#chip #c-name, #chip #c-dot').count(), 2);
  assert.equal(await page.locator('#perf-panel #c-ms, #perf-panel #c-fps').count(), 2);
  assert.equal(await page.locator('#perf-grip').count(), 0);
  await drag(page, '#perf-panel #c-ms', 1279, 200);
  assert.equal(await page.isVisible('#perf-details'), false);
  assert.equal((await rect(page, '.perf-values')).right, 1280);
  await page.hover('.perf-values');
  assert((await rect(page, '#perf-close')).right <= (await rect(page, '.perf-values')).left);
  await drag(page, '#perf-panel #c-fps', 0, 798);
  const placed = await rect(page, '#perf-panel');
  assert.equal(placed.left, 0);
  assert.deepEqual(await rect(page, '.perf-values'), placed);
  await drag(page, '.perf-values', 590, 260, () => page.keyboard.press('Escape'));
  assert.equal(await page.isVisible('#perf-details'), false);
  assert.deepEqual(await rect(page, '#perf-panel'), placed);
  await page.click('.perf-values');
  assert.equal(await page.evaluate(() => document.activeElement.matches('.perf-values')), true);
  await page.keyboard.press('ArrowRight');
  assert.equal(await page.isVisible('#perf-details'), true);
  assert.equal((await rect(page, '#perf-panel')).left, placed.left + 8);
  await geometry(page);
  await shot(page, 'detached');
  const detached = await rect(page, '#perf-panel');
  await page.setViewportSize({ width: 720, height: 440 });
  await page.waitForFunction(() => TD.$('#perf-panel').getBoundingClientRect().bottom <= innerHeight);
  await geometry(page);
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.waitForFunction(left => TD.$('#perf-panel').getBoundingClientRect().left === left, detached.left);
  assert.deepEqual(await rect(page, '#perf-panel'), detached);
  await page.close();

  const other = await setup(context, 'Studio-B');
  assert.deepEqual(await other.evaluate(() => [tools.pinned(), TD.$('#tb').getBoundingClientRect().top, TD.$('#perf-panel').hidden]), [false, 8, true]);
  await other.close();
  const reload = await setup(context, 'Studio-A');
  assert.deepEqual(await rect(reload, '#perf-panel'), detached);
  assert.equal(await reload.evaluate(() => tools.pinned()), true);
  await reload.hover('.perf-values');
  await reload.click('#perf-close');
  assert.equal(await reload.locator('#chip #c-ms, #chip #c-fps').count(), 2);
  await reload.click('#b-custom');
  await reload.click('#custom-perf');
  await reload.click('#custom-reset-position');
  assert.equal((await rect(reload, '#tb')).top, 8);
  assert.equal(await reload.isVisible('#perf-panel'), true);
  assert.equal(await reload.evaluate(() => tools.pinned()), true);
  await reload.click('#custom-perf');
  assert.equal(await reload.locator('#c-ms, #c-fps').count(), 2);
  assert.equal(await reload.locator('#chip #c-ms, #chip #c-fps').count(), 2);
  await reload.evaluate(() => {
    TD.i18n.setPref('en', { user: true });
    tools.settings(TD.$('#cpop'));
  });
  assert.equal(await reload.locator('#custom-perf').count(), 1);
  assert.equal(await reload.getAttribute('#b-pin', 'aria-label'), 'Unpin toolbar');
  assert.equal(await reload.textContent('#custom-reset-position'), 'Reset all bars and performance readout');
  await reload.close();
}

async function foldedDrag(context) {
  const page = await setup(context, 'Grip');
  const frame = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => resolve())));
  const at = (grip, x, y) => {
    assert.ok(Math.abs(grip.x - x) <= .5 && Math.abs(grip.y - y) <= .5,
      `expected folded grip at ${x},${y}, got ${grip.x},${grip.y}`);
  };
  await page.keyboard.press('Control+Alt+Home');
  const initial = await rect(page, '#handle');
  assert.equal(initial.top, 0);
  assert.ok(Math.abs(initial.x - 640) <= .5);
  for (const [width, height] of [[1280, 800], [480, 360]]) {
    await page.setViewportSize({ width, height });
    for (const [x, y] of [[0, 0], [1, 0], [0, 1], [1, 1]]) {
      await page.mouse.move(width / 2, height / 2);
      await page.evaluate(bar => {
        TD.savePeerSetting('td.viewerTools', 'Grip', { bar });
        tools.connect('Grip');
      }, { x, y });
      const checkCorner = box => {
        assert.equal(x ? box.right : box.left, x * width);
        assert.equal(y ? box.bottom : box.top, y * height);
      };
      checkCorner(await rect(page, '#tb'));
      checkCorner(await rect(page, '#handle'));
      await showHandle(page);
      await frame();
      const from = await rect(page, '#handle');
      checkCorner(from);
      await page.mouse.move(from.x, from.y);
      await page.mouse.down();
      // Cross both former 1% dock thresholds in small steps. The grip must
      // follow the pointer even while the wider toolbar is pinned to a side.
      for (const d of [4, 8, 16, 24]) {
        const px = from.x + (x ? -d : d), py = from.y + (y ? -d : d);
        await page.mouse.move(px, py);
        await frame();
        at(await rect(page, '#handle'), px, py);
      }
      await page.mouse.up();
      await page.mouse.move(width / 2, height / 2);
      await frame();
      const dropped = await rect(page, '#handle');
      at(dropped, from.x + (x ? -24 : 24), from.y + (y ? -24 : 24));
      await page.evaluate(() => tools.connect('Grip'));
      assert.deepEqual(await rect(page, '#handle'), dropped);
      await page.keyboard.press('Control+Alt+Home');
      const bar = await rect(page, '#tb');
      assert.equal(x ? bar.right : bar.left, x * width);
      await page.keyboard.press('Control+Alt+Home');
      assert.deepEqual(await rect(page, '#handle'), dropped);
    }
    await showHandle(page);
    await drag(page, '#handle', width / 2, height / 2);
    const centered = await rect(page, '#handle');
    await page.keyboard.press('Control+Alt+Home');
    const bar = await rect(page, '#tb');
    at(centered, bar.x, bar.y);
    await page.keyboard.press('Control+Alt+Home');
  }
  await page.close();
}

async function performanceDetails(context) {
  const dto = { rttMs: 0, queueP50Us: 2400, queueP95Us: 12600, effectiveQuality: 'sharpText',
    effectiveFps: 9, powerSaving: true, videoFpsTenths: 83, videoBitsPerSecond: 1234567 };
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const page = await setup(context, 'metrics-' + lang, lang);
    await page.keyboard.press('Control+Alt+Home');
    const read = () => page.locator('#perf-details dd').allTextContents();
    for (const width of [420, 720]) {
      await page.setViewportSize({ width, height: 440 });
      for (const [x, y] of [[0, 0], [1, 0], [0, 1], [1, 1]]) {
        await page.evaluate(({ x, y, dto }) => {
          TD.savePeerSetting('td.viewerTools', 'metrics', { detached: true, perf: { x, y } });
          tools.connect('metrics');
          tools.updateMetrics(dto);
        }, { x, y, dto });
        assert.equal(await page.isVisible('#perf-details'), false);
        const before = await rect(page, '#perf-panel');
        const latency = await rect(page, '#c-ms');
        await page.mouse.click(latency.x, latency.y);
        const box = await rect(page, '#perf-details');
        assert.ok(box.width && box.left >= 0 && box.right <= width && box.top >= 0 && box.bottom <= 440);
        assert.ok(y ? box.bottom <= before.top : box.top >= before.bottom);
        assert.deepEqual(await rect(page, '#perf-panel'), before);
        assert.deepEqual((await read()).slice(0, 3), ['0 ms', '2.4 ms', '12.6 ms']);
        if (lang === 'en') assert.deepEqual((await read()).slice(3, 5), ['Sharp text', '9 fps · Power saving']);
        assert.deepEqual((await read()).slice(5), ['8.3 fps', '1.23 Mbit/s']);
        assert.equal(await page.textContent('.perf-values #c-fps'), '7fps');
        if (width === 720 && !x && !y) {
          assert.ok(await page.locator('#perf-details').evaluate(el =>
            el.scrollWidth <= el.clientWidth && el.scrollHeight <= el.clientHeight), lang);
          await shot(page, 'metrics-' + lang + '-720');
        }
        await page.click('.perf-values');
        assert.equal(await page.isVisible('#perf-details'), false);
      }
    }
    await page.evaluate(() => {
      state.shortcuts = [];
      window.addEventListener('keydown', e => {
        if (e.key === 'Escape' && (e.ctrlKey || e.shiftKey || e.altKey || e.metaKey)) state.shortcuts.push(e.defaultPrevented);
        else if (['Enter', ' ', 'Escape'].includes(e.key)) state.leak = true;
      });
    });
    await page.keyboard.press('Enter');
    assert.equal(await page.isVisible('#perf-details'), true);
    await page.evaluate(dto => tools.updateMetrics({ ...dto, rttMs: null, queueP50Us: null, queueP95Us: null,
      effectiveQuality: 'balanced', powerSaving: false, videoFpsTenths: null, videoBitsPerSecond: null }), dto);
    assert.deepEqual(await read(), ['—', '—', '—', await page.evaluate(() => TD.t('균형')), '9 fps', '—', '—']);
    for (const [bits, expected] of [[1, '1 bit/s'], [12500, '12.5 kbit/s'], [999999, '1 Mbit/s'],
      [2500000000, '2.5 Gbit/s']]) {
      await page.evaluate(({ dto, bits }) => tools.updateMetrics({ ...dto, videoFpsTenths: 80,
        videoBitsPerSecond: bits }), { dto, bits });
      assert.deepEqual((await read()).slice(5), ['8 fps', expected]);
    }
    for (const [tenths, bits] of [[undefined, undefined], [null, 100], [10, null], [-1, 100],
      [10, -1], [10.5, 100], [10, 1.2], [2 ** 32, 1], [10, 2 ** 53], ['10', 100], [10, Infinity], [NaN, 1]]) {
      await page.evaluate(({ dto, tenths, bits }) => tools.updateMetrics({ ...dto, videoFpsTenths: tenths,
        videoBitsPerSecond: bits }), { dto, tenths, bits });
      assert.deepEqual((await read()).slice(5), ['—', '—']);
    }
    // The viewer clears the previous monitor before delivering a new sample.
    await page.evaluate(dto => tools.updateMetrics(dto), dto);
    await page.evaluate(() => tools.updateMetrics(null));
    assert.deepEqual(await read(), Array(7).fill('—'));
    await page.evaluate(dto => tools.updateMetrics({ ...dto, videoFpsTenths: 1, videoBitsPerSecond: 12 }), dto);
    assert.deepEqual((await read()).slice(5), ['0.1 fps', '12 bit/s']);
    for (const shortcut of ['Control+Shift+Escape', 'Alt+Escape', 'Shift+Escape', 'Meta+Escape']) {
      await page.keyboard.press(shortcut);
      assert.equal(await page.isVisible('#perf-details'), true);
    }
    assert.deepEqual(await page.evaluate(() => state.shortcuts), [false, false, false, false]);
    await page.keyboard.press('Escape');
    assert.equal(await page.isVisible('#perf-details'), false);
    assert.ok(await page.evaluate(() => document.activeElement.matches('.perf-values')));
    await page.keyboard.press('Space');
    assert.ok(await page.evaluate(() => !state.leak && !TD.$('#perf-details').hidden));
    await page.evaluate(dto => {
      tools.updateMetrics(dto);
      document.addEventListener('pointerdown', e => {
        state.outside = TD.$('#perf-details').hidden && !e.defaultPrevented;
      }, { once: true });
      const outside = document.createElement('input');
      outside.type = 'checkbox';
      outside.id = 'outside-action';
      document.body.prepend(outside);
    }, dto);
    await page.click('#outside-action');
    assert.ok(await page.evaluate(() => state.outside && TD.$('#outside-action').checked));
    await page.evaluate(() => {
      const canvas = document.createElement('canvas');
      canvas.className = 'rc';
      canvas.tabIndex = 0;
      canvas.height = 300;
      TD.$('#outside-action').replaceWith(canvas);
      state.remote = [];
      for (const type of ['pointerdown', 'wheel']) canvas.addEventListener(type, () => state.remote.push(type));
    });
    for (const type of ['pointerdown', 'wheel']) {
      await page.click('.perf-values');
      assert.equal(await page.isVisible('#perf-details'), true);
      await page.mouse.move(80, 220);
      assert.ok(await page.evaluate(() => document.elementFromPoint(80, 220).matches('canvas.rc')));
      if (type === 'pointerdown') await page.mouse.click(80, 220);
      else await page.mouse.wheel(0, 100);
      await page.waitForSelector('#perf-details', { state: 'hidden' });
      assert.ok(await page.evaluate(() => document.activeElement.matches('canvas.rc')));
      assert.deepEqual(await page.evaluate(() => state.remote), []);
    }
    await page.mouse.click(80, 220);
    await page.mouse.wheel(0, 100);
    await page.waitForFunction(() => state.remote.length >= 2);
    assert.deepEqual(await page.evaluate(() => state.remote), ['pointerdown', 'wheel']);

    await page.setViewportSize({ width: 320, height: 200 });
    for (const y of [0.5, 0.55]) {
      await page.evaluate(({ y, dto }) => {
        TD.savePeerSetting('td.viewerTools', 'metrics', { detached: true, perf: { x: 0.5, y } });
        tools.connect('metrics');
        tools.updateMetrics({ ...dto, queueP95Us: 123456789012345 });
      }, { y, dto });
      await page.click('.perf-values');
      const toggle = await rect(page, '.perf-values');
      const box = await rect(page, '#perf-details');
      assert.ok(box.left >= 0 && box.right <= 320 && box.top >= 0 && box.bottom <= 200, lang);
      assert.ok(y > 0.5 ? box.bottom <= toggle.top : box.top >= toggle.bottom, lang);
      assert.equal(await page.locator('#perf-details').evaluate(el => el.scrollTop), 0, lang);
      assert.ok(await page.locator('#perf-details').evaluate(el => {
        el.scrollTop = el.scrollHeight;
        return el.scrollTop > 0 && el.scrollWidth <= el.clientWidth &&
          el.querySelector('#perf-video-rate').getBoundingClientRect().top >= el.getBoundingClientRect().top &&
          el.lastElementChild.getBoundingClientRect().bottom <= el.getBoundingClientRect().bottom;
      }), lang);
      assert.deepEqual((await read()).slice(5), ['8.3 fps', '1.23 Mbit/s']);
      if (y === 0.5) await shot(page, 'metrics-' + lang + '-320');
      await page.click('.perf-values');
      assert.equal(await page.isVisible('#perf-details'), false);
    }
    await page.evaluate(() => tools.connect('metrics'));
    await page.click('.perf-values');
    assert.deepEqual(await read(), Array(7).fill('—'));
    await page.click('#perf-close');
    assert.equal(await page.isVisible('#perf-panel'), false);
    assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    await page.close();
  }
}

async function foldedStatus(page) {
  await page.keyboard.press('Control+Alt+Home');
  await page.evaluate(() => {
    const handle = TD.$('#handle'), file = TD.$('#folded-transfer');
    const check = (ok, why) => { if (!ok) throw new Error(why); };
    const bounds = () => JSON.stringify(handle.getBoundingClientRect());
    document.documentElement.dispatchEvent(new Event('pointerleave'));
    const base = handle.ariaLabel, focus = document.activeElement;
    for (const [x, y] of [[0.5, 0], [0.5, 1], [0, 0.5], [1, 0.5]]) {
      TD.savePeerSetting('td.viewerTools', 'status', { bar: { x, y } });
      tools.connect('status');
      const before = bounds();
      const bar = TD.$('#tb').getBoundingClientRect(), grip = handle.getBoundingClientRect();
      check(x === .5 ? Math.abs(grip.left + grip.width / 2 - bar.left - bar.width / 2) <= .5
        : x ? grip.right === bar.right : grip.left === bar.left, 'horizontal dock alignment');
      check(y === .5 ? Math.abs(grip.top + grip.height / 2 - bar.top - bar.height / 2) <= .5
        : y ? grip.bottom === bar.bottom : grip.top === bar.top, 'vertical dock alignment');
      tools.setTransfer(2, 50);
      check(!file.hidden && file.textContent.includes('50%') && handle.ariaLabel.includes('50%'), 'transfer progress');
      const r = file.getBoundingClientRect(), b = handle.getBoundingClientRect();
      check(bounds() === before && r.width > b.width && r.height > 0, 'status resized the grip');
      check(r.left >= 0 && r.top >= 0 && r.right <= innerWidth && r.bottom <= innerHeight, 'status off screen');
      const edge = r.left < b.left - 2 ? r.left + 1 : r.right - 1;
      check(!handle.contains(document.elementFromPoint(edge, r.top + r.height / 2)), 'status intercepted remote input');
      tools.setTransfer(0, null);
      check(file.hidden && handle.ariaLabel === base && !state.open && document.activeElement === focus, 'transfer finished');
    }
  });
}

async function layout(context) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const page = await setup(context, 'QA-' + lang, lang);
    // Long state texts, virtual monitors and three-digit delays shorten the name of the PC, not the row.
    const fill = (segments, state) => page.evaluate(([segments, state]) => {
      TD.$('#mseg').replaceChildren(...segments.map(text => TD.h('button', { type: 'button', text })));
      TD.$('#c-ms').textContent = state ? '128ms' : '8ms';
      TD.$('#c-fps').textContent = state ? TD.t(state) : '7fps';
    }, [segments, state]);
    for (const [segments, state] of [[['VDD 1', 'VDD 2', '3', '4'], 'UAC 제어'], [['VDD 1', 'VDD 2', 'VDD 3', 'VDD 4'], '보안 화면']]) {
      await fill(segments, state);
      for (let width = 831; width <= 1131; width += 20) {
        await page.setViewportSize({ width, height: 600 });
        await page.evaluate(() => tools.refresh());
        await geometry(page);
        assert.deepEqual(await page.evaluate(() => { const chip = TD.$('#chip'); return [TD.$('#tb').offsetHeight, chip.scrollWidth <= chip.clientWidth + 1]; }), [40, true], lang + ' ' + state + ' at ' + width);
      }
    }
    // More buttons or monitors than that need a second row; none of them may leave the window.
    for (const extra of ['buttons', 'monitors']) {
      await fill(['VDD 1', 'VDD 2', 'VDD 3', 'VDD 4', ...(extra === 'monitors' ? ['VDD 5', 'VDD 6', 'VDD 7', 'VDD 8'] : [])], '보안 화면');
      await page.evaluate(more => { window.added = more ? TD.$$('#tb [data-item][hidden]') : []; for (const button of added) button.hidden = false; }, extra === 'buttons');
      for (const width of [831, 981, 1131]) {
        await page.setViewportSize({ width, height: 600 });
        await page.evaluate(() => tools.refresh());
        await geometry(page);
      }
      await page.evaluate(() => { for (const button of added) button.hidden = true; });
    }
    await fill(['1', '2', 'VDD 3', '4']);
    for (const [width, height, theme] of [[1280, 800, 'dark'], [1041, 640, 'light'], [1010, 640, 'dark'], [981, 640, 'light'], [912, 600, 'dark'], [840, 540, 'light'], [720, 440, 'dark'], [679, 440, 'light'], [640, 420, 'light'], [480, 360, 'light']]) {
      await page.setViewportSize({ width, height });
      await page.evaluate(theme => { document.documentElement.dataset.theme = theme; tools.refresh(); }, theme);
      await page.click('#b-custom');
      await geometry(page);
      const leaveRow = async () => assert.equal(await page.evaluate(() => TD.$('#b-disc').getBoundingClientRect().top - TD.$('#tb').getBoundingClientRect().top), 6, lang + ' disconnect stays on the first row at ' + width);
      await leaveRow();
      if (width >= 640) assert.equal((await rect(page, '#tb')).height, 40, lang + ' toolbar at ' + width);
      assert.equal(await page.locator('#c-codec').isVisible(), width > 1040, lang + ' codec at ' + width);
      // Disconnect says what it does, is red before it is touched, and stands apart from the button next to it.
      const leave = await page.evaluate(() => {
        const button = TD.$('#b-disc'), text = TD.$('.disc-t', button), probe = document.body.appendChild(TD.h('i', { class: 'bdg t-err' }));
        const red = getComputedStyle(probe).color;
        probe.remove();
        const a = TD.$('#b-custom').getBoundingClientRect(), b = button.getBoundingClientRect(), inner = text?.getBoundingClientRect();
        return { text: text?.textContent, shown: inner?.width > 0, whole: !!inner && inner.left >= b.left && inner.right <= b.right || inner?.width === 0, red: getComputedStyle(button).color === red, apart: b.top >= a.bottom || b.bottom <= a.top || b.left - a.right >= 8 };
      });
      assert.deepEqual(leave, { text: { ko: '끊기', en: 'Disconnect', zh: '断开', ja: '切断' }[lang], shown: width > 980, whole: true, red: true, apart: true }, lang + ' disconnect at ' + width);
      await shot(page, lang + '-' + width);
      await page.click('#b-custom');
      await page.evaluate(() => {
        for (const b of TD.$$('#tb [data-item]')) b.hidden = false;
        tools.refresh();
      });
      await geometry(page);
      if (width < 680) await leaveRow(); // a small window wraps with every tool on
      await page.evaluate(() => {
        for (const b of TD.$$('#tb [data-item]')) b.hidden = TD.DEFAULT_HIDDEN.includes(b.dataset.item);
        tools.refresh();
      });
    }
    await foldedStatus(page);
    assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    await page.close();
  }
}

(async () => {
  const browser = await launch();
  try {
    const context = await browser.newContext({ viewport: { width: 1280, height: 800 }, reducedMotion: 'reduce', deviceScaleFactor: 1.5 });
    context.setDefaultTimeout(6000);
    await context.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) { errors.push(url.origin); return route.abort(); }
      if (url.pathname === '/') return route.fulfill({ contentType: 'text/html', headers: { 'content-security-policy': csp }, body: fixture });
      const file = path.resolve(ui, '.' + url.pathname);
      if (!file.startsWith(ui + path.sep) || !fs.existsSync(file)) { errors.push(url.pathname); return route.abort(); }
      return route.fulfill({ path: file });
    });
    await interactions(context);
    await foldedDrag(context);
    await performanceDetails(context);
    await layout(context);
    assert.deepEqual(errors, []);
    console.log('Viewer tools passed: 40 edge toggles, drag cancellation, pin, detach, reattach, restore, 4 languages x 4 sizes at 150%.');
  } catch (e) {
    if (errors.length) console.error(JSON.stringify(errors));
    throw e;
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

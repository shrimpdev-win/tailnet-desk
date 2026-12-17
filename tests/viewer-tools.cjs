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
      closePop, focus: () => {}, canDrag: () => state.allow, prepare: () => { state.prepares++; },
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
    const elements = TD.$$('#handle, #tb, #perf-panel, #ov > .pop, #tb > *, #custom-reset-position');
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
  await page.keyboard.press('Control+Alt+Home');
  assert.equal(await page.evaluate(() => state.open), false);
  await drag(page, '#handle', 1000, 150);
  assert.equal(await page.evaluate(() => state.open), false);
  await page.keyboard.press('Control+Alt+Home');
  assert.equal(await page.evaluate(() => tools.pinned()), true);
  await page.click('#b-perf');
  assert.equal(await page.locator('#chip #c-name, #chip #c-dot').count(), 2);
  assert.equal(await page.locator('#perf-panel #c-ms, #perf-panel #c-fps').count(), 2);
  assert.equal(await page.locator('#perf-grip').count(), 0);
  await drag(page, '#perf-panel #c-ms', 1279, 200);
  assert.equal((await rect(page, '.perf-values')).right, 1280);
  await page.hover('.perf-values');
  assert((await rect(page, '#perf-close')).right <= (await rect(page, '.perf-values')).left);
  await drag(page, '#perf-panel #c-fps', 0, 798);
  const placed = await rect(page, '#perf-panel');
  assert.equal(placed.left, 0);
  assert.deepEqual(await rect(page, '.perf-values'), placed);
  await drag(page, '.perf-values', 590, 260, () => page.keyboard.press('Escape'));
  assert.deepEqual(await rect(page, '#perf-panel'), placed);
  await page.click('.perf-values');
  assert.equal(await page.evaluate(() => document.activeElement.matches('.perf-values')), true);
  await page.keyboard.press('ArrowRight');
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
  assert.equal(await reload.textContent('#custom-reset-position'), 'Reset toolbar and performance positions');
  await reload.close();
}

async function layout(context) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const page = await setup(context, 'QA-' + lang, lang);
    for (const [width, height, theme] of [[1280, 800, 'dark'], [840, 540, 'light'], [720, 440, 'dark'], [480, 360, 'light']]) {
      await page.setViewportSize({ width, height });
      await page.evaluate(theme => { document.documentElement.dataset.theme = theme; tools.refresh(); }, theme);
      await page.click('#b-custom');
      await geometry(page);
      if (width >= 720) assert.equal((await rect(page, '#tb')).height, 40, lang + ' toolbar at ' + width);
      await shot(page, lang + '-' + width);
      await page.click('#b-custom');
      await page.evaluate(() => {
        for (const b of TD.$$('#tb [data-item]')) b.hidden = false;
        tools.refresh();
      });
      await geometry(page);
      await page.evaluate(() => {
        for (const b of TD.$$('#tb [data-item]')) b.hidden = TD.DEFAULT_HIDDEN.includes(b.dataset.item);
        tools.refresh();
      });
    }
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

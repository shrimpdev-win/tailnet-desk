// Browser regression test. Uses the product dock, styles, CSP and mock storage only.
// Run from the workspace root with Playwright and Chrome installed.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch } = require('./browser-support.cjs');

const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve('ui');
const dock = fs.readFileSync(path.join(ui, 'viewer.html'), 'utf8').match(/<aside id="qa-dock"[\s\S]+?<\/aside>/)[0];
const fixture = '<!doctype html><meta charset="utf-8">' +
  ['tokens', 'base', 'icons', 'viewer', 'quick-actions'].map(file => '<link rel="stylesheet" href="styles/' + file + '.css">').join('') +
  ['i18n', 'i18n/ko', 'i18n/en', 'i18n/zh', 'i18n/ja', 'i18n/actions', 'dom', 'tooltip', 'mock',
    'ipc', 'scancodes', 'action-icons', 'quick-actions'].map(file => '<script defer src="scripts/' + file + '.js"></script>').join('') +
  '<body class="viewer">' + dock;
const origin = 'https://actions.test';
const errors = [];
const shots = process.env.TND_ACTION_SHOTS;
if (shots) fs.mkdirSync(shots, { recursive: true });

async function open(context, peer, lang = 'ko', legacy = false) {
  const page = await context.newPage();
  page.on('pageerror', e => errors.push(e.stack || String(e)));
  page.on('console', e => { if (e.type() === 'error') errors.push(e.text()); });
  await page.goto(origin + '/?mock=1&lang=' + lang);
  await page.evaluate(async ({ peer, legacy }) => {
    if (legacy) {
      const config = TD.quick.defaults();
      delete config.moveWindow;
      for (let i = config.actions.length; i < 16; i++) config.actions.push({
        ...config.actions[0], id: i === 6 ? 'moveWindow' : 'A' + i, label: 'Item ' + i, localShortcut: null,
      });
      localStorage.setItem('td.mock.actions.' + peer, JSON.stringify(config));
    }
    window.saved = () => JSON.parse(localStorage.getItem('td.mock.actions.' + peer));
    window.state = { moves: 0, remote: [], remoteBlock: '', moveBlock: '' };
    window.quick = TD.quick.create({
      peerName: () => peer, blocked: () => state.remoteBlock, moveBlock: () => state.moveBlock,
      focusCanvas: () => {}, closeTop: () => {},
      onMoveShortcut: value => { state.display = value; },
      moveWindow: () => { state.moves++; },
      run: (id, current) => { if (!current()) throw Error('Stale command'); state.remote.push(id); return true; },
    });
    await quick.connect(peer);
    window.press = async (code, flags) => {
      const action = quick.shortcut(new KeyboardEvent('keydown', { code, ctrlKey: true, altKey: true, ...flags }));
      if (action) await action();
      return !!action;
    };
    document.documentElement.dataset.theme = 'dark';
  }, { peer, legacy });
  return page;
}

async function edit(page) {
  await page.evaluate(() => quick.openPalette());
  await page.click('#qpal-edit');
  await page.waitForSelector('#qa-ed');
}
async function save(page) {
  await page.click('#qa-save');
  await page.waitForSelector('#qa-ed', { state: 'detached' });
}
async function pick(page, file) {
  const [chooser] = await Promise.all([page.waitForEvent('filechooser'), page.click('#qa-icon-pick')]);
  assert.equal(chooser.isMultiple(), false);
  await chooser.setFiles(file);
  await page.waitForSelector('#qa-icon-pick:enabled');
}
async function sample(page, color, type = 'png') {
  const bytes = await page.evaluate(({ color, type }) => {
    const source = document.createElement('canvas');
    source.width = 96; source.height = 48;
    const ctx = source.getContext('2d');
    ctx.fillStyle = color;
    ctx.fillRect(0, 0, source.width, source.height);
    return source.toDataURL('image/' + type).split(',')[1];
  }, { color, type });
  return { name: 'Private-' + type + '.' + type, mimeType: 'image/' + type, buffer: Buffer.from(bytes, 'base64') };
}

async function images(page) {
  const png = await sample(page, '#ff0000');
  // A slow preview may finish after the user picked a built-in icon.
  await page.evaluate(() => {
    const thumbnail = TD.actionIcons.thumbnail;
    TD.actionIcons.thumbnail = file => new Promise(resolve => {
      window.finishThumbnail = async () => {
        TD.actionIcons.thumbnail = thumbnail;
        resolve(await thumbnail(file));
      };
    });
  });
  await page.setInputFiles('#qa-icon-file', png);
  assert.equal(await page.isDisabled('#qa-save'), true);
  const star = '.qa-icons [data-icon="star"]';
  await page.click(star);
  assert.equal(await page.isEnabled('#qa-save'), true, 'built-in selection must cancel the pending preview');
  await page.evaluate(() => window.finishThumbnail());
  assert.equal(await page.getAttribute(star, 'aria-pressed'), 'true');
  assert.equal(await page.locator('.qa-preview img').count(), 0);
  assert.equal(await page.isEnabled('#qa-save'), true);
  const header = Buffer.alloc(22);
  header.writeUInt16LE(1, 2); header.writeUInt16LE(1, 4);
  header[6] = 96; header[7] = 48;
  header.writeUInt16LE(1, 10); header.writeUInt16LE(32, 12);
  header.writeUInt32LE(png.buffer.length, 14); header.writeUInt32LE(22, 18);
  const ico = { name: 'Private.ico', mimeType: 'image/x-icon', buffer: Buffer.concat([header, png.buffer]) };
  for (const file of [ico, await sample(page, '#00ff00', 'jpeg'), await sample(page, '#0000ff', 'webp'), png]) {
    await pick(page, file);
    assert.equal(await page.textContent('.qa-error'), '', file.name);
    const pixels = await page.evaluate(async () => {
      const img = TD.$('.qa-preview img');
      await img.decode();
      const ctx = document.createElement('canvas').getContext('2d');
      ctx.drawImage(img, 0, 0);
      return [img.naturalWidth, img.naturalHeight, ...[0, 15, 16, 47, 48].map(y => ctx.getImageData(30, y, 1, 1).data[3])];
    });
    assert.deepEqual(pixels, [64, 64, 0, 0, 255, 255, 0], file.name);
  }
  const copy = () => page.getAttribute('.qa-preview img', 'src');
  const before = await copy();
  await pick(page, []);
  assert.equal(await copy(), before);
  const large = Buffer.from(png.buffer);
  large.writeUInt32BE(4097, 16);
  const damaged = Buffer.from(png.buffer);
  damaged[damaged.length - 1] ^= 1;
  for (const bad of [damaged, large, Buffer.alloc(5242881), Buffer.from('<svg width="64" height="64"/>'), png.buffer.subarray(0, 40)]) {
    await pick(page, { ...png, buffer: bad });
    assert.ok(await page.textContent('.qa-error'));
    assert.equal(await copy(), before);
  }
  await pick(page, png);
  assert.equal(await page.textContent('.qa-error'), '');
  assert.equal(await page.evaluate(() => !!saved().moveWindow || !!TD.mock.picks), false);
}

async function config(context) {
  const a = await open(context, 'Studio-A', 'ko', true);
  const stale = await open(context, 'Studio-A');
  const b = await open(context, 'Studio-B');
  assert.equal(await a.evaluate(() => quick.moveShortcut()), 'Ctrl+Alt+G');
  await a.evaluate(() => press('KeyG'));
  assert.deepEqual(await a.evaluate(() => [state.moves, state.remote]), [1, []]);
  await a.evaluate(() => { state.moveBlock = 'blocked'; quick.sync(); });
  await a.evaluate(() => press('KeyG'));
  assert.equal(await a.evaluate(() => state.moves), 1);
  await a.evaluate(() => { state.moveBlock = ''; quick.sync(); });
  await edit(stale);
  await edit(a);
  assert.equal(await a.textContent('.qa-device'), 'Studio-A');
  assert.equal(await a.locator('.qa-entry').count(), 17);
  assert.equal(await a.isDisabled('#qa-add'), true);
  assert.equal(await a.isDisabled('#qa-delete'), true);
  assert.equal(await a.locator('#qa-key').count(), 0);
  await a.fill('#qa-name', 'Move to screen');
  await a.click('#qa-down');
  await a.click('#qa-shortcut');
  await a.keyboard.press('Control+Alt+1');
  assert.match(await a.textContent('.qa-error'), /바탕화면/);
  assert.equal(await a.isDisabled('#qa-save'), true);
  await a.click('#qa-shortcut');
  await a.keyboard.press('Control+Alt+Shift+2');
  assert.equal(await a.isDisabled('#qa-save'), true);
  await a.click('#qa-shortcut');
  await a.keyboard.press('Control+Alt+F9');
  assert.equal(await a.isEnabled('#qa-save'), true);
  await images(a);
  for (const value of ['pinned', 'left', '2']) await a.click('.qa-controls [data-v="' + value + '"]');
  await save(a);
  const snapshot = await a.evaluate(() => saved());
  assert.equal(snapshot.moveWindow.position, 1);
  assert.equal(snapshot.moveWindow.localShortcut, 'Ctrl+Alt+F9');
  assert.equal(snapshot.moveWindow.label, 'Move to screen');
  assert.match(snapshot.moveWindow.iconPng, /^iVBOR/);
  assert.doesNotMatch(JSON.stringify(snapshot), /Private|blob:|fakepath|data:image/);
  assert.equal(snapshot.actions.length, 16);
  assert.equal(snapshot.actions[6].id, 'moveWindow');
  assert.equal(snapshot.mode + snapshot.side + snapshot.columns, 'pinnedleft2');
  await stale.waitForSelector('#qa-save:disabled');
  assert.match(await stale.textContent('.qa-error'), /다른 창/);
  assert.equal(await stale.evaluate(() => state.display), 'Ctrl+Alt+F9');
  await stale.click('#qa-cancel');
  await stale.click('#rail [data-command="moveWindow"]');
  assert.deepEqual(await stale.evaluate(() => [state.moves, state.remote]), [1, []]);
  await stale.close();
  await a.close();

  await edit(b);
  await pick(b, await sample(b, '#00cc00'));
  await b.click('#qa-clear');
  await b.evaluate(() => {
    const invoke = TD.mock.invoke;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'save_quick_actions') { TD.mock.invoke = invoke; throw Error('Disk unavailable'); }
      return invoke(cmd, args);
    };
  });
  await b.click('#qa-save');
  await b.waitForSelector('#qa-save:enabled');
  assert.equal(await b.evaluate(() => saved()), null);
  assert.equal(await b.evaluate(() => quick.moveShortcut()), 'Ctrl+Alt+G');
  assert.match(await b.textContent('.qa-error'), /저장/);
  await save(b);
  assert.equal(await b.evaluate(() => press('KeyG')), false);
  assert.equal(await b.evaluate(() => state.display), '');
  const other = await b.evaluate(() => saved());
  assert.notEqual(other.moveWindow.iconPng, snapshot.moveWindow.iconPng);
  await b.close();

  const reload = await open(context, 'Studio-A');
  assert.deepEqual(await reload.evaluate(() => saved()), snapshot);
  assert.equal(await reload.evaluate(() => press('KeyG')), false);
  assert.equal(await reload.evaluate(() => press('F9')), true);
  assert.equal(await reload.evaluate(() => press('F9', { isComposing: true })), false);
  await reload.evaluate(() => press('Digit1'));
  await reload.evaluate(() => press('Digit6'));
  assert.deepEqual(await reload.evaluate(() => [state.moves, state.remote]), [1, ['desktop']]);
  await reload.evaluate(() => press('Digit6'));
  assert.deepEqual(await reload.evaluate(() => state.remote), ['desktop', 'window-close']);
  await edit(reload);
  await reload.click('#qa-reset');
  assert.match(await reload.textContent('.dlg.sm .lede'), /Studio-A/);
  await reload.click('#qa-reset-confirm');
  await reload.click('#qa-cancel');
  assert.deepEqual(await reload.evaluate(() => saved()), snapshot);
  await edit(reload);
  await reload.click('#qa-reset');
  await reload.click('#qa-reset-confirm');
  await save(reload);
  assert.deepEqual(await reload.evaluate(() => [state.display, saved().actions.length]), ['Ctrl+Alt+G', 6]);
  await reload.close();
  const checkB = await open(context, 'Studio-B');
  assert.deepEqual(await checkB.evaluate(() => saved()), other);
  assert.equal(await checkB.evaluate(() => press('KeyG')), false);
  await edit(checkB);
  await checkB.click('#qa-shortcut');
  await checkB.keyboard.press('Control+Alt+g');
  await save(checkB);
  assert.equal(await checkB.evaluate(() => saved().moveWindow.localShortcut), 'Ctrl+Alt+KeyG');
  await checkB.close();
  const restored = await open(context, 'Studio-B');
  await restored.evaluate(() => press('KeyG'));
  assert.deepEqual(await restored.evaluate(() => [state.display, state.moves, state.remote]), ['Ctrl+Alt+G', 1, []]);
  await restored.close();
}

async function layout(context) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const page = await open(context, 'Studio-' + lang, lang);
    await edit(page);
    for (const [width, height, theme] of [[1280, 800, 'dark'], [840, 540, 'light'], [720, 440, 'dark'], [480, 600, 'light']]) {
      await page.setViewportSize({ width, height });
      await page.evaluate(theme => { document.documentElement.dataset.theme = theme; }, theme);
      for (const item of ['[data-command="moveWindow"]', '[data-aid="desktop"]']) {
        await page.click('.qa-entry' + item);
        const clips = await page.evaluate(() => Array.from(document.querySelectorAll('#qa-ed, #qa-ed *'))
          .filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 2 && !el.matches('.ell, input'))
          .map(el => [el.id || el.className, el.scrollWidth, el.clientWidth]));
        if (clips.length) errors.push({ lang, width, item, clips });
        if (shots) await page.screenshot({ path: path.join(shots, lang + '-' + width + (item.includes('desktop') ? '-keys' : '-move') + '.png') });
      }
    }
    await page.click('#qa-add');
    await page.fill('#qa-name', 'One more');
    await page.click('#qa-presets');
    await page.click('.qa-presets button:last-child');
    assert.equal(await page.textContent('#qa-key'), 'Win+R');
    await page.click('#qa-key');
    await page.keyboard.press('Control+Shift+C');
    assert.equal(await page.textContent('#qa-key'), 'Ctrl+Shift+C');
    await page.click('#qa-confirm');
    await page.click('#qa-shortcut');
    await page.keyboard.press('Control+Alt+g');
    assert.equal(await page.isDisabled('#qa-save'), true);
    await page.click('#qa-clear');
    await page.click('#qa-up');
    await page.click('#qa-delete');
    await page.click('#qa-reset');
    await page.click('#qa-reset-cancel');
    await page.click('#qa-cancel');
    assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    await page.close();
  }
}

(async () => {
  const browser = await launch();
  try {
    const context = await browser.newContext({ reducedMotion: 'reduce', viewport: { width: 1280, height: 800 } });
    context.setDefaultTimeout(6000);
    await context.route('**/*', route => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) { errors.push(url.origin); return route.abort(); }
      if (url.pathname === '/') return route.fulfill({ contentType: 'text/html', headers: { 'content-security-policy': csp }, body: fixture });
      const file = path.resolve(ui, '.' + url.pathname);
      if (!file.startsWith(ui + path.sep) || !fs.existsSync(file)) { errors.push(url.pathname); return route.abort(); }
      return route.fulfill({ path: file });
    });
    await config(context);
    await layout(context);
    assert.deepEqual(errors, []);
    console.log('Quick actions passed: 2 PCs, stale window, v1 x16, key recording, 4 image types, 4 languages x 4 viewports.');
  } catch (e) {
    if (errors.length) console.error(errors);
    throw e;
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

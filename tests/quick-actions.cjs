// Browser regression test. Uses the product dock, styles, CSP and mock storage only.
// Run from the workspace root with Playwright and Chrome installed.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch } = require('./browser-support.cjs');

const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve('ui');
const viewer = fs.readFileSync(path.join(ui, 'viewer.html'), 'utf8');
const dock = viewer.match(/<aside id="qa-dock"[\s\S]+?<\/aside>/)[0];
const launcher = viewer.match(/<button [^>]*id="b-actions"[\s\S]+?<\/button>/)?.[0]
  || '<button id="b-actions" class="ib" type="button" aria-label="빠른 액션" aria-controls="rail"></button>';
const fixture = '<!doctype html><meta charset="utf-8">' +
  ['tokens', 'base', 'icons', 'viewer', 'quick-actions'].map(file => '<link rel="stylesheet" href="styles/' + file + '.css">').join('') +
  ['i18n', 'i18n/ko', 'i18n/en', 'i18n/zh', 'i18n/ja', 'i18n/actions', 'dom', 'tooltip', 'mock',
    'ipc', 'scancodes', 'action-icons', 'quick-actions'].map(file => '<script defer src="scripts/' + file + '.js"></script>').join('') +
  '<body class="viewer">' + launcher + '<canvas class="rc" tabindex="0"></canvas>' + dock;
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
    window.saved = () => JSON.parse(localStorage.getItem('td.mock.clientActions'))?.peers[peer] || null;
    window.shared = () => JSON.parse(localStorage.getItem('td.mock.clientActions'))?.shortcuts;
    window.state = { moves: 0, remote: [], remoteBlock: '', moveBlock: '', clicks: 0, dragging: false };
    TD.$('canvas.rc').addEventListener('pointerdown', () => state.clicks++);
    window.quick = TD.quick.create({
      clickOnly: () => !!state.clickOnly,
      peerName: () => peer, blocked: () => state.remoteBlock, moveBlock: () => state.moveBlock,
      focusCanvas: () => TD.$('canvas.rc').focus(), closeTop: () => {}, canReveal: () => !state.dragging,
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
    window.single = code => press(code, { ctrlKey: false, altKey: false });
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
  assert.equal(await page.evaluate(() => !!saved()?.moveWindow || !!TD.mock.picks), false);
}

async function drawer(context) {
  const page = await open(context, 'Dock');
  const tab = '#rail-tab', top = '#b-actions', pop = '#rail-pop';
  const check = async (open, mode = 'drawer') => {
    const state = await page.evaluate(() => {
      const dock = TD.$('#qa-dock'), rail = TD.$('#rail');
      return [dock.dataset.mode, dock.classList.contains('open'), !rail.inert,
        TD.$('#rail-tab').getAttribute('aria-expanded'), TD.$('#b-actions').getAttribute('aria-expanded'),
        TD.$('#b-actions').getAttribute('aria-controls'), !TD.$('#rail-tab').hidden];
    });
    assert.deepEqual(state, [mode, open, open, String(open), String(open), 'rail', mode === 'drawer']);
    assert.equal(await page.getAttribute(top, 'aria-label'), open ? '빠른 액션 닫기' : '빠른 액션 열기');
  };
  const set = async value => {
    if (!await page.isVisible(pop)) await page.click('#rail-settings');
    await page.click('#rail-pop [data-v="' + value + '"]');
  };
  await check(false);
  assert.equal(await page.isVisible('#rail'), false);
  const bounds = await page.locator(tab).boundingBox();
  assert.ok(bounds.width === 14 && bounds.height === 42 && bounds.x + bounds.width === page.viewportSize().width,
    JSON.stringify(bounds));
  assert.equal(await page.evaluate(() => getComputedStyle(TD.$('#rail-tab'), '::after').backgroundImage), 'none');
  assert.equal(await page.evaluate(() => getComputedStyle(TD.$('#rail')).transitionDuration), '0s');
  await page.evaluate(() => { state.dragging = true; });
  const approach = async () => {
    const r = await page.locator(tab).boundingBox();
    await page.mouse.move(r.x ? r.x - 12 : r.width + 12, r.y + r.height / 2);
  };
  const cueStyle = () => page.locator(tab).evaluate(el => [getComputedStyle(el).opacity, getComputedStyle(el).pointerEvents]);
  assert.deepEqual(await cueStyle(), ['0', 'none']);
  await page.mouse.move(bounds.x + 10, bounds.y + 10);
  await page.waitForTimeout(250);
  assert.deepEqual(await cueStyle(), ['0', 'none']);
  await check(false);
  await page.mouse.move(600, 400);
  await page.evaluate(() => { state.dragging = false; });
  // Crossing the nearby edge must not open the drawer outside its visible tab.
  await page.mouse.move(bounds.x + bounds.width - 3, bounds.y - 9);
  await page.waitForTimeout(150);
  await check(false);
  await approach();
  assert.deepEqual(await cueStyle(), ['1', 'auto']);
  // The cue is replaced by the rail on entry, before a locator hover can finish.
  await page.mouse.move(bounds.x + bounds.width / 2, bounds.y + bounds.height / 2);
  await page.waitForSelector('#qa-dock.open #rail');
  assert.equal(await page.isVisible(tab), false);
  assert.deepEqual(await cueStyle(), ['0', 'none']);
  await page.mouse.move(600, 400);
  await page.waitForTimeout(190);
  await check(true);
  await page.waitForSelector('#rail', { state: 'hidden' });
  await check(false);
  assert.deepEqual(await cueStyle(), ['0', 'none']);
  await page.evaluate(() => { state.clickOnly = true; });
  await approach();
  await page.hover(tab);
  await page.waitForTimeout(250);
  await check(false);
  await page.click(tab);
  await page.mouse.move(600, 400);
  await page.waitForTimeout(450);
  await check(true);
  assert.equal(await page.isVisible(tab), false);
  await page.click('#rail-collapse');
  await check(false);
  assert.equal((await page.locator(tab).boundingBox()).x, bounds.x);
  await page.focus(tab);
  await page.keyboard.press('Enter');
  await check(true);
  assert.equal(await page.evaluate(() => document.activeElement.dataset.aid), 'desktop');
  assert.deepEqual(await page.locator('#rail .qa-action').evaluateAll(items => items.map(b => b.dataset.aid)),
    ['desktop', 'switch', 'activity', 'history', 'capture', 'window-close']);
  await page.keyboard.press('End');
  await page.keyboard.press('Enter');
  await page.waitForSelector(pop);
  await page.keyboard.press('Escape');
  assert.equal(await page.isVisible(pop), false);
  assert.equal(await page.evaluate(() => document.activeElement.id), 'rail-settings');
  await page.keyboard.press('Escape');
  await check(false);

  await page.click(top);
  await check(true);
  await page.click('#rail-settings');
  await page.click('canvas.rc');
  assert.equal(await page.evaluate(() => state.clicks), 0, 'settings dismissal leaked a remote click');
  await check(false);
  await page.click('canvas.rc');
  assert.equal(await page.evaluate(() => state.clicks), 1);
  await page.click(top);
  await set('left');
  await set('2');
  await check(true);
  assert.equal(await page.locator(tab).evaluate(el => el.getBoundingClientRect().x), 0);
  await set('pinned');
  await check(true, 'pinned');
  await page.keyboard.press('Escape');
  await page.keyboard.press('Escape');
  await check(true, 'pinned');
  await page.evaluate(() => quick.toggle());
  await check(false, 'hidden');
  await page.evaluate(() => quick.toggle());
  await check(true, 'pinned');
  await page.click(top);
  await check(false);
  await approach();
  await page.click(tab);
  await set('hidden');
  await check(false, 'hidden');
  const other = await open(context, 'Dock');
  assert.equal(await other.isVisible(tab), false);
  await page.bringToFront();
  await page.click(top);
  await check(true);
  await other.waitForFunction(() => TD.$('#qa-dock').dataset.mode === 'drawer' && !TD.$('#rail-tab').hidden);
  assert.equal(await other.isVisible(tab), false, 'Restoring the drawer must keep the idle cue hidden');
  assert.equal(await other.getAttribute('#qa-dock', 'data-side'), 'left');
  assert.equal(await other.getAttribute('#qa-dock', 'data-columns'), '2');
  await other.close();
  await page.click(top);
  await check(false);
  await page.evaluate(() => quick.toggle());
  await page.waitForTimeout(300);
  await page.keyboard.press('Control+Shift+Escape');
  await check(true);
  await page.keyboard.press('Escape');
  await check(false);
  await page.emulateMedia({ reducedMotion: 'no-preference' });
  await page.click(top);
  await page.waitForFunction(() => getComputedStyle(TD.$('#rail')).opacity === '1');
  assert.equal(await page.evaluate(() => {
    const style = getComputedStyle(TD.$('#rail'));
    const tabStyle = getComputedStyle(TD.$('#rail-tab'));
    const btn = TD.$('#rail .qa-action');
    const btnBox = btn ? btn.getBoundingClientRect() : { width: 34, height: 34 };
    return style.transitionDuration.split(',').some(time => parseFloat(time) > 0)
      && style.backdropFilter === 'none'
      && tabStyle.backdropFilter === 'none'
      && tabStyle.backgroundColor === 'rgba(17, 19, 24, 0.88)'
      && style.backgroundColor === 'rgba(17, 19, 24, 0.92)'
      && Math.round(btnBox.width) === 34 && Math.round(btnBox.height) === 34;
  }), true);
  await page.click(top);
  await page.waitForSelector('#rail', { state: 'hidden' });
  await check(false);
  await page.close();
}

async function migration(context) {
  const page = await open(context, 'Migration');
  const checks = await page.evaluate(() => {
    const { defaults, fromStored, normalize } = TD.quick;
    const old = defaults();
    old.mode = 'hidden';
    old.columns = 2;
    old.moveWindow.position = 2;
    old.moveWindow.label = 'To monitor';
    old.moveWindow.localShortcut = 'Ctrl+Alt+KeyG';
    const migrated = fromStored(old);
    const oldKey = old.moveWindow.localShortcut;
    const explicit = fromStored({ version: 3, ...old });
    old.moveWindow.localShortcut = 'Ctrl+Alt+G';
    const alias = fromStored({ version: 2, ...old });
    old.moveWindow.localShortcut = null;
    old.actions[0].localShortcut = 'Ctrl+Alt+KeyG';
    const cleared = fromStored(old);
    old.moveWindow.localShortcut = 'Ctrl+Shift+F11';
    const custom = fromStored(old);
    const rejects = ['F0', 'F01', '+F8', 'Ctrl+', 'Ctrl++KeyM', 'Ctrl+Ctrl', 'Alt+Alt+KeyX',
      'KeyA+KeyB', 'ControlLeft', 'Keya', 'Unidentified', 'Process', 'KeyA\n', 'A'.repeat(65),
      'Ctrl+Alt+KeyQ', 'Alt+Ctrl+M'].map(key => {
      const input = defaults();
      input.moveWindow.localShortcut = key;
      try { normalize(input); return false; } catch { return true; }
    });
    return [migrated.moveWindow, migrated.mode, migrated.columns, oldKey, explicit.moveWindow.localShortcut,
      alias.moveWindow.localShortcut, cleared.moveWindow.localShortcut, cleared.actions[0].localShortcut,
      custom.moveWindow.localShortcut, rejects.every(Boolean)];
  });
  assert.deepEqual(checks, [
    { position: 2, label: 'To monitor', icon: 'window', localShortcut: 'F8' }, 'hidden', 2,
    'Ctrl+Alt+KeyG', 'Ctrl+Alt+KeyG', 'F8', null, 'Ctrl+Alt+KeyG', 'Ctrl+Shift+F11', true,
  ]);
  await edit(page);
  assert.equal(await page.inputValue('#qa-name'), '바탕화면');
  assert.equal(await page.locator('[data-command="moveWindow"]').count(), 0);
  for (const [key, display] of [['g', 'G'], ['Shift+ArrowDown', 'Shift+ArrowDown'], ['Alt+Enter', 'Alt+Enter'],
    ['Numpad2', 'Numpad2'], ['Control+Semicolon', 'Ctrl+;'], ['Tab', 'Tab'], ['Escape', 'Escape'],
    ['Meta+x', 'Win+X'], ['Control', 'Ctrl'], ['Alt+Shift', 'Alt+Shift']]) {
    await page.click('#qa-shortcut');
    await page.keyboard.press(key);
    assert.equal(await page.textContent('#qa-shortcut'), display);
    assert.equal(await page.isEnabled('#qa-save'), true);
  }
  await page.selectOption('#qa-function', 'F24');
  assert.equal(await page.inputValue('#qa-function'), 'F24');
  for (const key of ['F1', 'F5', 'F11', 'F12']) {
    await page.click('#qa-shortcut');
    await page.keyboard.press(key);
    assert.equal(await page.inputValue('#qa-function'), key);
  }
  await page.selectOption('#qa-function', 'F8');
  assert.equal(await page.isDisabled('#qa-save'), true);
  assert.match(await page.textContent('.qa-error'), /창 옮기기/);
  await page.selectOption('#qa-function', 'F6');
  await save(page);
  assert.equal(await page.evaluate(() => quick.moveShortcut()), 'F8');
  await page.evaluate(async () => { await single('F6'); await single('F8'); });
  assert.deepEqual(await page.evaluate(() => [state.moves, state.remote]), [1, ['desktop']]);
  await page.close();
}

async function toolbarOnly(context) {
  // Old clients kept position, label and icon for the local command even
  // when all remote actions were deleted. It must not surface in any list.
  const page = await open(context, 'ToolbarOnly');
  await page.evaluate(async () => {
    const cfg = TD.quick.defaults();
    cfg.actions = [];
    cfg.mode = 'pinned';
    cfg.moveWindow = { ...cfg.moveWindow, label: 'Old local command', localShortcut: 'Ctrl+Alt+Digit1' };
    cfg.viewerShortcuts.cycle = 'KeyJ';
    localStorage.setItem('td.mock.actions.ToolbarOnly', JSON.stringify({ version: 4, ...cfg }));
    await quick.reload();
  });
  assert.equal(await page.locator('#rail .qa-action').count(), 0);
  assert.equal(await page.isVisible('#rail-edit'), true);
  await page.evaluate(() => quick.openPalette());
  assert.equal(await page.locator('#qpal .qa-action').count(), 0);
  await page.click('#qpal-edit');
  assert.equal(await page.locator('.qa-entry').count(), 0);
  assert.equal(await page.isVisible('.qa-empty'), true);
  assert.equal(await page.isDisabled('#qa-delete'), true);
  await page.click('#qa-add');
  await page.fill('#qa-name', 'Last item');
  await page.click('#qa-delete');
  assert.equal(await page.isVisible('.qa-empty'), true);
  assert.equal(await page.evaluate(() => document.activeElement.id), 'qa-add');
  await save(page);
  assert.equal(await page.evaluate(() => saved().actions.length), 0);
  await edit(page);
  await page.click('#qa-reset');
  await page.click('#qa-reset-confirm');
  await save(page);
  const next = await page.evaluate(() => saved());
  assert.equal(next.actions.length, 6);
  assert.equal(next.actions[0].localShortcut, 'Ctrl+Alt+Digit1');
  assert.equal(await page.evaluate(() => shared().moveKey), 'Ctrl+Alt+Digit1');
  assert.equal(await page.evaluate(() => shared().viewer.cycle), 'KeyJ');
  await edit(page);
  assert.match(await page.innerText('#qa-shadowed'), /창 옮기기/);
  await page.click('#qa-cancel');
  assert.equal(await page.evaluate(() => press('Digit1')), true);
  assert.deepEqual(await page.evaluate(() => [state.moves, state.remote]), [1, []]);
  await page.close();
}

async function config(context) {
  const a = await open(context, 'Studio-A', 'ko', true);
  const stale = await open(context, 'Studio-A');
  const b = await open(context, 'Studio-B');
  assert.equal(await a.evaluate(() => quick.moveShortcut()), 'F8');
  assert.equal(await a.evaluate(() => press('KeyG')), false);
  assert.equal(await a.evaluate(() => press('F8')), false);
  await a.evaluate(() => single('F8'));
  assert.deepEqual(await a.evaluate(() => [state.moves, state.remote]), [1, []]);
  await a.evaluate(() => { state.moveBlock = 'blocked'; quick.sync(); });
  await a.evaluate(() => single('F8'));
  assert.equal(await a.evaluate(() => state.moves), 1);
  await a.evaluate(() => { state.moveBlock = ''; quick.sync(); });
  await edit(stale);
  await edit(a);
  assert.equal(await a.textContent('.qa-device'), 'Studio-A');
  assert.equal(await a.locator('.qa-entry').count(), 16);
  assert.equal(await a.isDisabled('#qa-add'), true);
  assert.equal(await a.isDisabled('#qa-delete'), false);
  assert.equal(await a.locator('#qa-key').count(), 1);
  await a.fill('#qa-name', 'Desk');
  await a.click('#qa-down');
  await a.click('#qa-shortcut');
  await a.keyboard.press('Control+Alt+2');
  assert.match(await a.textContent('.qa-error'), /창 전환/);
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
  assert.equal(snapshot.moveWindow, undefined);
  assert.equal(snapshot.viewerShortcuts, undefined);
  assert.equal(await a.evaluate(() => shared().moveKey), 'F8');
  assert.equal(snapshot.actions[1].id, 'desktop');
  assert.equal(snapshot.actions[1].localShortcut, 'Ctrl+Alt+F9');
  assert.equal(snapshot.actions[1].label, 'Desk');
  assert.match(snapshot.actions[1].iconPng, /^iVBOR/);
  assert.doesNotMatch(JSON.stringify(snapshot), /Private|blob:|fakepath|data:image/);
  assert.equal(snapshot.actions.length, 16);
  assert.equal(snapshot.actions[6].id, 'moveWindow');
  assert.equal(snapshot.mode + snapshot.side + snapshot.columns, 'pinnedleft2');
  await stale.waitForSelector('#qa-save:disabled');
  assert.match(await stale.textContent('.qa-error'), /다른 창/);
  assert.equal(await stale.evaluate(() => state.display), 'F8');
  await stale.click('#qa-cancel');
  assert.equal(await stale.locator('#rail [data-command="moveWindow"]').count(), 0);
  // A custom remote action named moveWindow is not the local toolbar command.
  await stale.click('#rail [data-aid="moveWindow"]');
  assert.deepEqual(await stale.evaluate(() => [state.moves, state.remote]), [0, ['moveWindow']]);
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
  assert.equal(await b.evaluate(() => quick.moveShortcut()), 'F8');
  assert.match(await b.textContent('.qa-error'), /저장/);
  await save(b);
  assert.equal(await b.evaluate(() => single('F8')), true);
  assert.equal(await b.evaluate(() => press('KeyG')), false);
  assert.equal(await b.evaluate(() => state.display), 'F8');
  const other = await b.evaluate(() => saved());
  assert.equal(other.actions[0].localShortcut, null);
  assert.notEqual(other.actions[0].iconPng, snapshot.actions[1].iconPng);
  await b.close();

  const reload = await open(context, 'Studio-A');
  assert.deepEqual(await reload.evaluate(() => saved()), snapshot);
  assert.equal(await reload.evaluate(() => press('KeyG')), false);
  assert.equal(await reload.evaluate(() => press('F9')), true);
  assert.equal(await reload.evaluate(() => press('F9', { isComposing: true })), true);
  assert.equal(await reload.evaluate(() => press('Digit1')), false);
  await reload.evaluate(() => press('Digit6'));
  assert.deepEqual(await reload.evaluate(() => [state.moves, state.remote]), [0, ['desktop', 'desktop']]);
  await reload.evaluate(() => press('Digit6'));
  assert.deepEqual(await reload.evaluate(() => state.remote), ['desktop', 'desktop', 'window-close']);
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
  assert.deepEqual(await reload.evaluate(() => [state.display, saved().actions.length]), ['F8', 6]);
  await reload.close();
  const checkB = await open(context, 'Studio-B');
  assert.deepEqual(await checkB.evaluate(() => saved()), other);
  assert.equal(await checkB.evaluate(() => press('KeyG')), false);
  await checkB.evaluate(() => {
    const keys = quick.shortcuts();
    return keys.save({ ...keys.bindings, move: 'Ctrl+Alt+KeyG' });
  });
  assert.equal(await checkB.evaluate(() => shared().moveKey), 'Ctrl+Alt+KeyG');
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
      for (const item of ['[data-aid="switch"]', '[data-aid="desktop"]']) {
        await page.click('.qa-entry' + item);
        const clips = await page.evaluate(() => Array.from(document.querySelectorAll('#qa-ed, #qa-ed *'))
          .filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 2 && !el.matches('.ell, input'))
          .map(el => [el.id || el.className, el.scrollWidth, el.clientWidth]));
        if (clips.length) errors.push({ lang, width, item, clips });
        if (shots) await page.screenshot({ path: path.join(shots, lang + '-' + width + (item.includes('desktop') ? '-keys' : '-switch') + '.png') });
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
    await page.keyboard.press('F8');
    assert.equal(await page.isDisabled('#qa-save'), true);
    await page.selectOption('#qa-function', 'F12');
    assert.equal(await page.inputValue('#qa-function'), 'F12');
    assert.equal(await page.isDisabled('#qa-save'), false);
    await page.selectOption('#qa-function', 'F8');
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
    for (const run of [drawer, migration, toolbarOnly, config, layout]) {
      const context = await browser.newContext({ reducedMotion: 'reduce', viewport: { width: 1280, height: 800 } });
      context.setDefaultTimeout(8000);
      await context.route('**/*', route => {
        const url = new URL(route.request().url());
        if (url.origin !== origin) { errors.push(url.origin); return route.abort(); }
        if (url.pathname === '/') return route.fulfill({ contentType: 'text/html', headers: { 'content-security-policy': csp }, body: fixture });
        const file = path.resolve(ui, '.' + url.pathname);
        if (!file.startsWith(ui + path.sep) || !fs.existsSync(file)) { errors.push(url.pathname); return route.abort(); }
        return route.fulfill({ path: file });
      });
      await run(context);
      await context.close();
    }
    assert.deepEqual(errors, []);
    console.log('Quick actions passed: drawer, pinned, hidden, click guard, keyboard, motion, v1-v3, 2 PCs, stale window, 4 image types, 4 languages x 4 viewports.');
  } catch (e) {
    if (errors.length) console.error(errors);
    throw e;
  } finally {
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

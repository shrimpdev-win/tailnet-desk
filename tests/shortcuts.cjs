// Exercise client key routing and its interaction with per-peer quick actions.
'use strict';
const assert = require('node:assert/strict');
const path = require('node:path');
const { origin, launch, context, chosen } = require('./browser-support.cjs');

const errors = [];
const shots = process.env.TND_SHORTCUT_SHOTS;
const row = id => '#hpop [data-shortcut="' + id + '"]';
const saved = () => JSON.parse(localStorage.getItem('td.mock.clientActions'));
const ready = p => p.waitForFunction(() => window.TD?.viewerState?.().canInput && TD.viewerState().clickOnly &&
  !TD.$('#qa-dock').hidden && TD.$('#b-actions').hasAttribute('aria-keyshortcuts'));
const capture = async (p, id, key) => { await p.click(row(id)); await p.keyboard.press(key); };
const clear = async (p, id) => {
  await p.hover(row(id));
  await p.click('#hpop [data-clear-shortcut="' + id + '"]');
};
const shot = async (p, name) => {
  if (shots) await p.screenshot({ path: path.join(shots, 'after-shortcuts-' + name + '.png'), animations: 'disabled' });
};
let seq = 0;
async function viewer(ctx, peer = 'nT7kQ2CNTRL', lang = 'ko', theme = 'dark') {
  const p = await ctx.newPage();
  await p.addInitScript(prefs => localStorage.setItem('td.mock.prefs', JSON.stringify(prefs)),
    { theme, language: lang, toolbarClickOnly: true, toolbarDefaultsV2: true });
  await p.goto(origin + '/viewer.html?mock=1&peer=' + peer + '&lang=' + lang +
    '&sessionId=sess-shortcuts-' + ++seq + '&monitorId=1&monitors=4');
  await ready(p);
  await p.evaluate(() => {
    window.events = [];
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input' && args.event.kind === 'key') events.push(args.event);
      return invoke(cmd, args);
    };
  });
  return p;
}

async function open(p) {
  // Focus an open toolbar while Playwright waits for actionability.
  if (await p.evaluate(() => {
    if (!TD.$('#tb').inert) TD.$('#chip').focus();
    return TD.$('#tb').inert;
  })) {
    await p.keyboard.press(await p.getAttribute('#handle', 'aria-keyshortcuts'));
  }
  await p.hover('#tb:not([inert]) #chip');
  await p.click('#b-custom');
  await p.click('.cp-help');
  await p.waitForSelector(row('toolbar'));
}
async function save(p) {
  await p.click('#sk-save');
  await p.waitForSelector('#hpop', { state: 'hidden' });
}

async function changes(browser) {
  const ctx = await context(browser, errors);
  const earlier = await viewer(ctx);
  await open(earlier);
  await capture(earlier, 'toolbar', 'F11');
  const p = await viewer(ctx);
  await open(p);
  assert.equal(await p.innerText('#hpop .pp-h'), '단축키 편집');
  assert.match(await p.innerText('#sk-note'), /모든 원격 PC/);
  // v3 had a separate move shortcut and no viewer command map.
  assert.deepEqual(await p.evaluate(() => {
    const data = TD.quick.defaults();
    delete data.viewerShortcuts;
    data.moveWindow.localShortcut = 'Ctrl+Alt+KeyG';
    const upgraded = TD.quick.fromStored({ version: 3, ...data });
    return [upgraded.moveWindow.localShortcut, upgraded.viewerShortcuts.toolbar, upgraded.viewerShortcuts.detach];
  }), ['Ctrl+Alt+KeyG', 'Ctrl+Alt+Home', 'Alt']);
  await p.focus(row('toolbar'));
  await p.keyboard.press('Enter');
  assert.equal(await p.getAttribute(row('toolbar'), 'aria-pressed'), 'true');
  await p.keyboard.press('Tab');
  assert.equal(await p.getAttribute(row('toolbar'), 'aria-pressed'), 'false');
  assert.equal(await p.innerText(row('toolbar') + ' kbd'), 'Tab');
  await p.keyboard.press('Tab');
  assert.equal(await p.evaluate(() => document.activeElement.dataset.clearShortcut), 'toolbar');
  await p.click(row('move'));
  await p.keyboard.down('Control');
  await p.keyboard.down('F10');
  await p.click('#sk-cancel');
  await p.focus('.pane.active canvas');
  await p.keyboard.up('F10');
  await p.keyboard.up('Control');
  assert.deepEqual(await p.evaluate(() => events), []);
  await open(p);
  await capture(p, 'move', 'Control+Alt+1');
  assert.match(await p.innerText('#sk-note'), /바탕화면/);
  assert(await p.isEnabled('#sk-save'));
  await p.click(row('move'));
  await p.keyboard.press('Control+Alt+q');
  assert.match(await p.innerText('#sk-note'), /독 표시 전환/);
  assert(await p.isDisabled('#sk-save'));
  assert.deepEqual(await p.evaluate(() => TD.mock.runs), []);
  await p.keyboard.press('x');
  assert.equal(await p.innerText(row('move') + ' kbd'), 'X');
  await p.click(row('move'));
  await p.click(row('move'));
  assert.equal(await p.innerText(row('move') + ' kbd'), 'X');
  await p.click('#sk-reset');
  assert.equal(await p.innerText(row('move') + ' kbd'), 'F8');
  assert(await p.isDisabled('#sk-save'));
  await capture(p, 'move', 'F7');
  await capture(p, 'cycle', 'F7');
  assert.match(await p.innerText('#sk-note'), /창 옮기기/);
  await p.keyboard.press('F6');
  await capture(p, 'toolbar', 'F2');
  await capture(p, 'dock', 'Control+Alt+k');
  await capture(p, 'search', 'F3');
  await p.click('.sk-monitors summary');
  await clear(p, 'monitor1');
  await capture(p, 'monitor2', 'F9');
  await capture(p, 'monitor3', 'Control+Shift+F9');
  await capture(p, 'monitor4', 'Alt+F6');
  await p.selectOption('#sk-detach', 'Ctrl');
  await shot(p, 'custom');
  await save(p);
  const store = await p.evaluate(saved);
  assert.equal(store.version, 5);
  assert.equal(store.shortcuts.moveKey, 'F7');
  assert.deepEqual(store.shortcuts.viewer, {
    toolbar: 'F2', cycle: 'F6', dock: 'Ctrl+Alt+KeyK', search: 'F3',
    monitor1: null, monitor2: 'F9', monitor3: 'Ctrl+Shift+F9', monitor4: 'Alt+F6', detach: 'Ctrl',
  });
  assert.equal(await p.getAttribute('#handle', 'aria-keyshortcuts'), 'F2');
  assert.equal(await p.getAttribute('#b-actions', 'aria-keyshortcuts'), 'Control+Alt+K');
  assert.match(await p.getAttribute('#b-snap', 'data-tip'), /Ctrl/);
  await earlier.waitForSelector('#sk-reload');
  assert.equal(await earlier.isVisible('#sk-save'), false);
  await earlier.click('#sk-reload');
  assert.equal(await earlier.innerText(row('toolbar') + ' kbd'), 'F2');
  await earlier.close();
  assert.deepEqual(await p.evaluate(() => events), []);

  await p.keyboard.press('F2');
  assert(await p.locator('#tb').evaluate(el => el.inert));
  await p.mouse.click(400, 220);
  await p.keyboard.press('Control+Alt+k');
  await p.waitForSelector('#qa-dock.open');
  await p.keyboard.press('Control+Alt+k');
  await p.waitForSelector('#qa-dock:not(.open)');
  await p.keyboard.press('F3');
  assert.equal(await p.locator('#qpal [data-command="moveWindow"]').count(), 0);
  await p.click('#qpal-edit');
  assert.equal(await p.locator('#qa-ed .qa-entry').count(), 6);
  await p.click('#qa-shortcut');
  await p.keyboard.press('F7');
  assert.match(await p.innerText('.qa-error'), /창 옮기기/);
  assert(await p.isDisabled('#qa-save'));
  await p.click('#qa-shortcut');
  await p.keyboard.press('F2');
  assert.match(await p.innerText('.qa-error'), /툴바/);
  assert(await p.isDisabled('#qa-save'));
  await p.click('#qa-cancel');
  await p.keyboard.press('F7');
  await p.waitForSelector('.move-panel');
  await p.keyboard.press('Escape');
  for (const [key, mid] of [['F6', 2], ['Control+Shift+F9', 3], ['Alt+F6', 4], ['F9', 2]]) {
    await p.keyboard.press(key);
    await p.waitForFunction(id => TD.viewerState().activeMid === id && TD.viewerState().canInput, mid);
  }
  assert.deepEqual(await p.evaluate(() => events), []);
  await p.focus('.pane.active canvas');
  await p.keyboard.press('F8');
  await p.keyboard.press('Control+Alt+Shift+1');
  await p.waitForFunction(() => events.length === 10);
  assert.deepEqual(await p.evaluate(() => events.map(e => e.scancode * (e.pressed ? 1 : -1))),
    [66, -66, 29, 56, 42, 2, -2, -42, -56, -29]);
  await p.reload();
  await ready(p);
  assert.equal(await p.getAttribute('#b-move', 'aria-keyshortcuts'), 'F7');
  const other = await viewer(ctx, 'rP5m2DCNTRL');
  assert.equal(await other.getAttribute('#b-move', 'aria-keyshortcuts'), 'F7');
  assert.equal(await other.getAttribute('#handle', 'aria-keyshortcuts'), 'F2');
  assert.match(await other.getAttribute('#b-snap', 'data-tip'), /Ctrl/);
  await other.close();
  await open(p);
  await p.click('#sk-reset');
  await p.click('#sk-cancel');
  assert.deepEqual(await p.evaluate(saved), store);
  await open(p);
  await p.click('#sk-reset');
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'save_quick_actions') { TD.mock.invoke = invoke; throw Error('Disk unavailable'); }
      return invoke(cmd, args);
    };
  });
  await p.click('#sk-save');
  await p.waitForSelector('#sk-note.error');
  assert.deepEqual(await p.evaluate(saved), store);
  await save(p);
  assert.equal((await p.evaluate(saved)).shortcuts.moveKey, 'F8');
  await open(p);
  await clear(p, 'move');
  await save(p);
  assert.equal((await p.evaluate(saved)).shortcuts.moveKey, null);
  assert.equal(await p.getAttribute('#b-move', 'aria-keyshortcuts'), null);
  await open(p);
  assert(await p.locator(row('move')).evaluate(el => el.classList.contains('empty')));
  await p.keyboard.press('Escape');
  assert.equal(await p.isVisible('#hpop'), false);
  await ctx.close();
  console.log('Shortcuts: editable commands, collision checks, local capture, remote release, shared persistence, stale saves and retry passed.');
}

async function freeKeys(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  const issues = await p.evaluate(() => {
    const cfg = TD.quick.defaults();
    cfg.actions = [];
    for (const id of Object.keys(cfg.viewerShortcuts)) if (id !== 'detach') cfg.viewerShortcuts[id] = null;
    const codes = [...Object.keys(TD.scancodes.table), ...Array.from({ length: 12 }, (_, i) => 'F' + (i + 13)),
      'BrowserBack', 'NumpadEqual', 'LaunchApp2', 'FnLock', 'MediaSelect'];
    const mismatches = [];
    for (const code of codes) {
      if (/^(Control|Shift|Alt|Meta)(Right|Left)$/.test(code)) continue;
      for (let bits = 0; bits < 16; ++bits) {
        const e = new KeyboardEvent('keydown', {
          code, key: 'Process', isComposing: true,
          ctrlKey: !!(bits & 1), altKey: !!(bits & 2), shiftKey: !!(bits & 4), metaKey: !!(bits & 8),
        });
        const expected = [...['Ctrl', 'Alt', 'Shift', 'Win'].filter((_, i) => bits & (1 << i)), code].join('+');
        cfg.moveWindow.localShortcut = TD.quick.keys.shortcutOf(e);
        if (TD.quick.normalize(cfg).moveWindow.localShortcut !== expected) mismatches.push(expected);
      }
    }
    return mismatches;
  });
  assert.deepEqual(issues, []);
  await open(p);
  for (const [key, text] of [['Space', 'Space'], ['Control+ArrowRight', 'Ctrl+ArrowRight'], ['Alt+Slash', 'Alt+/'],
    ['Backspace', 'Backspace'], ['Delete', 'Delete'], ['Escape', 'Escape'], ['Enter', 'Enter'], ['Shift', 'Shift'],
    ['Meta+Shift+x', 'Shift+Win+X'], ['Alt+Shift', 'Alt+Shift'], ['Control+Shift+Numpad4', 'Ctrl+Shift+Numpad4']]) {
    await capture(p, 'move', key);
    assert.equal(await p.innerText(row('move') + ' kbd'), text);
  }
  await capture(p, 'move', 'g');
  await capture(p, 'dock', 'Tab');
  await capture(p, 'cycle', 'Shift+ArrowRight');
  await capture(p, 'search', 'Control+Semicolon');
  await p.click('.sk-monitors summary');
  await capture(p, 'monitor1', 'Numpad1');
  await capture(p, 'monitor2', 'Delete');
  await capture(p, 'monitor3', 'Backspace');
  await capture(p, 'monitor4', 'Control+Alt+Meta+Shift+NumpadEnter');
  await shot(p, 'physical');
  await save(p);
  const data = await p.evaluate(saved);
  assert.equal(data.shortcuts.moveKey, 'KeyG');
  assert.deepEqual(data.shortcuts.viewer, {
    toolbar: 'Ctrl+Alt+Home', dock: 'Tab', cycle: 'Shift+ArrowRight', search: 'Ctrl+Semicolon',
    monitor1: 'Numpad1', monitor2: 'Delete', monitor3: 'Backspace',
    monitor4: 'Ctrl+Alt+Shift+Win+NumpadEnter', detach: 'Alt',
  });
  assert.deepEqual(await p.evaluate(() => events), []);
  await p.focus('.pane.active canvas');
  await p.keyboard.press('Tab');
  await p.waitForSelector('#qa-dock.open');
  await p.keyboard.press('Tab');
  await p.waitForSelector('#qa-dock:not(.open)');
  await p.evaluate(() => {
    for (const type of ['keydown', 'keyup']) document.activeElement.dispatchEvent(new KeyboardEvent(type, {
      bubbles: true, cancelable: true, code: 'KeyG', key: 'Process', isComposing: true,
    }));
  });
  await p.waitForSelector('.move-panel');
  await p.keyboard.press('Escape');
  for (const [key, mid] of [['Shift+ArrowRight', 2], ['Backspace', 3], ['Delete', 2], ['Numpad1', 1]]) {
    await p.focus('.pane.active canvas');
    await p.keyboard.press(key);
    await p.waitForFunction(id => TD.viewerState().activeMid === id && TD.viewerState().canInput, mid);
  }
  assert.deepEqual(await p.evaluate(() => events), []);
  await p.reload();
  await ready(p);
  await open(p);
  assert.equal(await p.innerText(row('move') + ' kbd'), 'G');
  assert.equal(await p.innerText(row('search') + ' kbd'), 'Ctrl+;');
  await p.keyboard.press('Escape');
  await ctx.close();
  console.log('Shortcuts: physical keys including IME, punctuation, numpad, editing keys and all 16 modifier combinations passed.');
}

async function heldModifiers(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  const scan = {
    ControlLeft: [29, false], ControlRight: [29, true], AltLeft: [56, false], AltRight: [56, true],
    ShiftLeft: [42, false], ShiftRight: [54, false],
    MetaLeft: [91, true], MetaRight: [92, true],
  };
  const take = () => p.evaluate(() => events.splice(0).map(e => [e.scancode * (e.pressed ? 1 : -1), e.extended]));
  await p.focus('.pane.active canvas');
  // An unbound modifier must reach the host before another key or its own keyup.
  await p.keyboard.down('MetaLeft');
  assert.deepEqual(await take(), [[91, true]]);
  await p.keyboard.up('MetaLeft');
  assert.deepEqual(await take(), [[-91, true]]);
  await p.keyboard.press('ShiftRight+Control+Alt+1');
  assert.deepEqual(await take(), [], 'Shift first in a default monitor shortcut');
  for (const [chord, trigger, cases] of [
    ['Control+F5', 'F5', [['ControlLeft'], ['ControlRight']]],
    ['Alt+F5', 'F5', [['AltLeft'], ['AltRight']]],
    ['Meta+F5', 'F5', [['MetaLeft'], ['MetaRight']]],
    ['Alt+Shift+f', 'KeyF', [['ShiftLeft', 'AltRight'], ['AltLeft', 'ShiftRight']]],
    ['Control+Shift+F5', 'F5', [['ShiftRight', 'ControlLeft'], ['ControlRight', 'ShiftLeft']]],
  ]) {
    await open(p);
    await capture(p, 'dock', chord);
    await save(p);
    await p.focus('.pane.active canvas');
    for (const keys of cases) {
      for (const code of keys) await p.keyboard.down(code);
      await p.keyboard.press(trigger);
      await p.waitForSelector('#qa-dock.open');
      await p.keyboard.press(trigger);
      await p.waitForSelector('#qa-dock:not(.open)');
      assert.deepEqual(await p.evaluate(() => events), [], keys.join('+') + ' leaked to the remote');
      await p.keyboard.press('KeyX');
      for (const code of [...keys].reverse()) await p.keyboard.up(code);
      const down = [...keys.map(code => scan[code]), [45, false]];
      const up = [...down].reverse().map(([n, ext]) => [-n, ext]);
      assert.deepEqual(await take(), [...down, ...up], keys.join('+') + ' then X');
    }
  }
  await p.keyboard.down('ControlRight');
  await p.keyboard.press('ShiftRight+F5');
  await p.keyboard.press('KeyX');
  await p.keyboard.up('ControlRight');
  assert.deepEqual(await take(), [[29, true], [45, false], [-45, false], [-29, true]]);

  // A missing Control keyup and a Shift keyup without a location must not leave either key stuck.
  await p.evaluate(() => {
    const key = (type, code, key, flags) => document.activeElement.dispatchEvent(new KeyboardEvent(type,
      { bubbles: true, cancelable: true, code, key, ...flags }));
    key('keydown', 'ShiftRight', 'Shift', { shiftKey: true });
    key('keydown', 'ControlLeft', 'Control', { shiftKey: true, ctrlKey: true });
    key('keydown', 'F5', 'F5', { shiftKey: true, ctrlKey: true });
    key('keyup', 'F5', 'F5', { shiftKey: true, ctrlKey: true });
    key('keydown', 'KeyX', 'X', { shiftKey: true });
    key('keyup', 'KeyX', 'X', { shiftKey: true });
    key('keyup', '', 'Shift');
  });
  await p.keyboard.press('KeyX');
  assert.deepEqual(await take(), [[54, false], [45, false], [-45, false], [-54, false], [45, false], [-45, false]]);
  await ctx.close();
  console.log('Shortcuts: repeated local commands stay local and held left/right modifiers reach the next remote key exactly once.');
}

async function imeAndWheel(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await p.focus('.pane.active canvas');
  for (const [code, key, scan, vk] of [
    ['Lang1', 'HangulMode', 114, 21], ['AltRight', 'HangulMode', 114, 21],
    ['ControlRight', 'HanjaMode', 113, 25], ['', 'HanjaMode', 113, 25],
  ]) {
    await p.evaluate(([code, key]) => {
      events.length = 0;
      const emit = (type, code, key, isComposing = false) => document.activeElement.dispatchEvent(
        new KeyboardEvent(type, { bubbles: true, cancelable: true, code, key, isComposing }));
      emit('keydown', code, key, true);
      emit('keydown', 'KeyX', 'x');
      emit('keyup', 'KeyX', 'x');
      emit('keyup', code, key);
    }, [code, key]);
    await p.waitForFunction(() => events.length >= 4);
    assert.deepEqual(await p.evaluate(() => events.map(e => [e.scancode * (e.pressed ? 1 : -1), e.virtualKey ?? null])),
      [[scan, vk], [-scan, vk], [45, null], [-45, null]]);
  }
  await open(p);
  await capture(p, 'dock', 'Control+F5');
  await save(p);
  await p.focus('.pane.active canvas');
  await p.evaluate(() => {
    window.wheelTrace = [];
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input') {
        for (const e of [args.event, args.follow]) {
          if (e && e.kind !== 'mouseMove') wheelTrace.push([e.kind, e.scancode || 0, !!e.pressed, e.deltaY || 0]);
        }
      }
      return invoke(cmd, args);
    };
  });
  for (const viaShortcut of [false, true]) {
    await p.keyboard.down('ControlLeft');
    if (viaShortcut) {
      await p.keyboard.press('F5');
      await p.waitForSelector('#qa-dock.open');
      await p.keyboard.press('F5');
      await p.waitForSelector('#qa-dock:not(.open)');
    }
    await p.evaluate(() => {
      const cv = document.querySelector('.pane.active canvas'), box = cv.getBoundingClientRect();
      cv.dispatchEvent(new WheelEvent('wheel', { bubbles: true, cancelable: true,
        clientX: box.x + box.width / 2, clientY: box.y + box.height / 2, ctrlKey: true, deltaY: 40 }));
    });
    await p.keyboard.up('ControlLeft');
    await p.waitForFunction(() => wheelTrace.length >= 3);
    assert.deepEqual(await p.evaluate(() => wheelTrace.splice(0)), [
      ['key', 29, true, 0], ['mouseWheel', 0, false, -48], ['key', 29, false, 0],
    ]);
  }
  await ctx.close();
  console.log('IME key aliases and Ctrl+wheel after a shortcut release exactly once.');
}

// Pause and Num Lock share scan code 0x45, so Pause also carries its virtual key.
async function pauseIsNotNumLock(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await p.focus('.pane.active canvas');
  await p.keyboard.press('Pause');
  await p.keyboard.press('NumLock');
  await p.waitForFunction(() => events.length === 4);
  assert.deepEqual(await p.evaluate(() => events.map(e => [e.scancode * (e.pressed ? 1 : -1), e.extended, e.virtualKey ?? null])),
    [[69, false, 19], [-69, false, 19], [69, false, null], [-69, false, null]]);
  // No two keys may reach the host as the same key.
  assert.deepEqual(await p.evaluate(() => {
    const seen = new Map();
    for (const [code, k] of Object.entries(TD.scancodes.table)) {
      const id = [k.scancode, k.extended, k.virtualKey].join('/');
      seen.set(id, [...(seen.get(id) || []), code]);
    }
    return [...seen.values()].filter(codes => codes.length > 1);
  }), []);
  await ctx.close();
  console.log('Pause and Num Lock are sent as different keys.');
}

async function modifierTaps(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await open(p);
  await capture(p, 'dock', 'Control');
  await capture(p, 'cycle', 'Control+Shift');
  await capture(p, 'move', 'Shift+g');
  await save(p);
  assert.equal((await p.evaluate(saved)).shortcuts.viewer.dock, 'Ctrl');
  await p.focus('.pane.active canvas');
  await p.keyboard.down('ControlLeft');
  assert.equal(await p.isVisible('#rail'), false);
  await p.keyboard.up('ControlLeft');
  await p.waitForSelector('#qa-dock.open');
  await p.keyboard.press('ControlRight');
  await p.waitForSelector('#qa-dock:not(.open)');
  await p.keyboard.press('Shift+Control');
  await p.waitForFunction(() => TD.viewerState().activeMid === 2 && TD.viewerState().canInput);
  await p.focus('.pane.active canvas');
  assert.deepEqual(await p.evaluate(() => events), []);
  await p.keyboard.press('Control+x');
  assert.equal(await p.isVisible('#rail'), false);
  assert.deepEqual(await p.evaluate(() => events.splice(0).map(e => e.scancode * (e.pressed ? 1 : -1))), [29, 45, -45, -29]);
  await p.evaluate(() => {
    const trigger = (type, code, key, shiftKey) => document.activeElement.dispatchEvent(new KeyboardEvent(type, {
      bubbles: true, cancelable: true, code, key, isComposing: true, shiftKey,
    }));
    trigger('keydown', 'ShiftLeft', 'Shift', true);
    trigger('keydown', 'KeyG', 'Process', true);
    trigger('keyup', 'KeyG', 'Process', true);
    trigger('keyup', 'ShiftLeft', 'Shift', false);
  });
  await p.waitForSelector('.move-panel');
  assert.deepEqual(await p.evaluate(() => events), []);
  await ctx.close();
  console.log('Shortcuts: modifier taps, modifier combinations and IME shortcut isolation passed.');
}

async function sharedBindings(browser) {
  const ctx = await context(browser, errors);
  const a = await viewer(ctx);
  const b = await viewer(ctx, 'rP5m2DCNTRL');
  await open(b);
  await capture(b, 'move', 'F12');
  await open(a);
  await capture(a, 'move', 'Control+Alt+1');
  await capture(a, 'cycle', 'Shift+ArrowRight');
  await a.selectOption('#sk-detach', 'Shift');
  await save(a);
  // A different peer's open draft becomes stale too.
  await b.waitForSelector('#sk-reload');
  await b.click('#sk-reload');
  assert.equal(await b.innerText(row('move') + ' kbd'), 'Ctrl+Alt+1');
  assert.equal(await b.innerText(row('cycle') + ' kbd'), 'Shift+ArrowRight');
  assert.equal(await b.inputValue('#sk-detach'), 'Shift');
  await b.click('#sk-cancel');
  await b.focus('.pane.active canvas');
  await b.keyboard.press('Control+Alt+1');
  await b.waitForSelector('.move-panel');
  assert.deepEqual(await b.evaluate(() => [TD.mock.runs, events]), [[], []]);
  await b.keyboard.press('Escape');
  await b.keyboard.press('Control+Alt+Space');
  await b.click('#qpal-edit');
  assert.match(await b.innerText('#qa-shadowed'), /창 옮기기/);
  await b.fill('#qa-name', 'Peer B only');
  await b.click('#qa-save');
  await b.waitForSelector('#qa-ed', { state: 'detached' });
  await b.keyboard.press('Control+Alt+Space');
  await b.click('#qpal [data-aid="desktop"]');
  await b.waitForFunction(() => TD.mock.runs.length === 1);
  await open(a);
  await capture(a, 'move', 'F7');
  await save(a);
  await b.waitForFunction(() => TD.$('#b-move').ariaLabel.includes('F7'));
  await b.focus('.pane.active canvas');
  await b.keyboard.press('Control+Alt+1');
  await b.waitForFunction(() => TD.mock.runs.length === 2);
  const book = await a.evaluate(saved);
  assert.equal(book.shortcuts.moveKey, 'F7');
  assert.equal(book.peers.nT7kQ2CNTRL.actions[0].label, '바탕화면');
  assert.equal(book.peers.rP5m2DCNTRL.actions[0].label, 'Peer B only');
  assert.equal(book.peers.rP5m2DCNTRL.actions[0].localShortcut, 'Ctrl+Alt+Digit1');
  await b.reload();
  await ready(b);
  assert.equal(await b.getAttribute('#b-move', 'aria-keyshortcuts'), 'F7');
  assert.match(await b.getAttribute('#b-snap', 'data-tip'), /Shift/);
  await ctx.close();
  console.log('Shortcuts: two peers share commands, retain separate actions and recover shadowed shortcuts after reassignment.');
}

/* Split view uses Ctrl+Alt+Z to enlarge a monitor before any other command sees it, so neither editor may hand it out. */
async function monitorZoomKey(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const ctx = await context(browser, errors);
    const p = await viewer(ctx, 'nT7kQ2CNTRL', lang);
    const taken = await p.evaluate(() => TD.t('‘{name}’에서 이미 사용하는 단축키입니다.', { name: TD.t('모니터 확대') }));
    await open(p);
    for (const id of ['move', 'cycle']) {
      const before = await p.innerText(row(id) + ' kbd');
      await capture(p, id, 'Control+Alt+z');
      assert.equal(await p.innerText('#sk-note'), taken, lang);
      await p.click(row(id));
      assert.equal(await p.innerText(row(id) + ' kbd'), before);
    }
    await p.click('#sk-cancel');
    await p.focus('.pane.active canvas');
    await p.keyboard.press('Control+Alt+Space');
    await p.click('#qpal-edit');
    await p.click('#qa-shortcut');
    await p.keyboard.press('Control+Alt+z');
    assert.equal(await p.textContent('.qa-error'), taken, lang);
    assert.equal(await p.isDisabled('#qa-save'), true);
    // Close neighbours are still free.
    await p.click('#qa-shortcut');
    await p.keyboard.press('Control+Alt+Shift+z');
    assert.equal(await p.isEnabled('#qa-save'), true);
    await p.click('#qa-save');
    await p.waitForSelector('#qa-ed', { state: 'detached' });
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], lang);
    // A binding saved by an earlier version still loads.
    assert.equal(await p.evaluate(() => {
      const data = TD.quick.defaults();
      data.actions[0].localShortcut = 'Ctrl+Alt+KeyZ';
      return TD.quick.normalize(data).actions[0].localShortcut;
    }), 'Ctrl+Alt+KeyZ');
    await ctx.close();
  }
  console.log('Shortcuts: the monitor zoom key of split view cannot be assigned again.');
}

/* The disconnect key has no default, is checked like the others and does what the disconnect button does, once. */
async function disconnectKey(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const ctx = await context(browser, errors);
    const p = await viewer(ctx, 'nT7kQ2CNTRL', lang);
    const other = await viewer(ctx, 'rP5m2DCNTRL', lang);
    for (const page of [p, other]) await page.evaluate(() => {
      window.ended = [];
      window.close = () => {};
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'close_viewer_window') return true;
        if (cmd === 'disconnect_session') {
          ended.push(args.sessionId);
          if (window.refuse) throw 'State unavailable';
        }
        return invoke(cmd, args);
      };
    });
    const names = await p.evaluate(() => [TD.t('연결 끊기'), TD.t('독 표시 전환'), TD.t('지정 안 함')]);
    assert.equal(await p.getAttribute('#b-disc', 'aria-keyshortcuts'), null, 'no default');
    await open(p);
    assert.deepEqual((await p.innerText(row('disconnect'))).split('\n').map(s => s.trim()).filter(Boolean), [names[0], names[2]], lang);
    await capture(p, 'disconnect', 'Control+Alt+q');
    assert((await p.innerText('#sk-note')).includes(names[1]), lang);
    assert(await p.isDisabled('#sk-save'));
    await p.keyboard.press('Control+Alt+End');
    await capture(p, 'dock', 'Control+Alt+End');
    assert((await p.innerText('#sk-note')).includes(names[0]), lang);
    await p.click(row('dock'));
    await save(p);
    assert.equal((await p.evaluate(saved)).shortcuts.viewer.disconnect, 'Ctrl+Alt+End');
    assert.deepEqual(await p.evaluate(() => ended), [], 'choosing the key does not press it');
    for (const page of [p, other]) await page.waitForFunction(() => TD.$('#b-disc').getAttribute('aria-keyshortcuts') === 'Control+Alt+End');
    // A failure is shown like for the button, and the connection stays.
    await p.evaluate(() => { window.refuse = true; });
    await p.focus('.pane.active canvas');
    await p.keyboard.down('Control');
    await p.keyboard.down('Alt');
    await p.keyboard.down('End');
    await p.keyboard.down('End');
    for (const key of ['End', 'Alt', 'Control']) await p.keyboard.up(key);
    await p.waitForSelector('.toast.err');
    assert.deepEqual(await p.evaluate(() => [ended.length, TD.viewerState().ended, events]), [1, false, []], 'held down it counts once and nothing reaches the remote PC');
    await p.evaluate(() => { refuse = false; });
    await p.keyboard.press('Control+Alt+End');
    await p.waitForFunction(() => TD.viewerState().ended);
    assert.equal(await p.innerText('#card-title'), await p.evaluate(() => TD.t('연결을 끊었습니다')), lang);
    assert.deepEqual(await other.evaluate(() => [ended, TD.viewerState().ended]), [[], false], 'only this connection ends');
    // Cleared again it is not stored, and the key goes to the remote PC.
    await open(other);
    await clear(other, 'disconnect');
    await save(other);
    assert.equal(Object.hasOwn((await other.evaluate(saved)).shortcuts.viewer, 'disconnect'), false);
    assert.equal(await other.getAttribute('#b-disc', 'aria-keyshortcuts'), null);
    await other.focus('.pane.active canvas');
    await other.keyboard.press('Control+Alt+End');
    await other.waitForFunction(() => events.length === 6);
    assert.deepEqual(await other.evaluate(() => ended), []);
    for (const page of [p, other]) assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    await ctx.close();
  }
  console.log('Shortcuts: the disconnect key is optional, unique, shared and does what the button does.');
}

/* Ctrl, Alt, Shift and Win alone never end the connection: not from the editor and not from a stored setting. */
async function disconnectNeedsAKey(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const ctx = await context(browser, errors);
    const p = await viewer(ctx, 'nT7kQ2CNTRL', lang);
    await open(p);
    const refused = await p.evaluate(() => TD.t('연결 끊기는 Ctrl · Alt · Shift · Win만으로 지정할 수 없습니다. 다른 키와 함께 누르세요.'));
    if (lang !== 'ko') assert.doesNotMatch(refused, /[가-힣]/);
    await p.click(row('disconnect'));
    for (const key of ['Alt', 'Control', 'Control+Alt', 'Control+Alt+Shift+Meta']) {
      await p.keyboard.press(key);
      assert.equal(await p.innerText('#sk-note'), refused, lang + ' ' + key);
      assert(await p.isDisabled('#sk-save'), key);
      assert.equal(await p.getAttribute(row('disconnect'), 'aria-pressed'), 'true', 'another key can be pressed right away');
    }
    if (lang === 'ko' || lang === 'en') await shot(p, 'disconnect-refused-' + lang);
    await p.keyboard.press('Control+Alt+End');
    assert.equal(await p.innerText(row('disconnect') + ' kbd'), 'Ctrl+Alt+End');
    // The other commands may still use them.
    await capture(p, 'dock', 'Control');
    assert.equal(await p.innerText(row('dock') + ' kbd'), 'Ctrl');
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], lang);
    await ctx.close();
  }
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  assert.deepEqual(await p.evaluate(() => ['Alt', 'Ctrl', 'Ctrl+Alt', 'Alt+Ctrl', 'Shift+Win', 'Alt+F4'].map(key => {
    const data = TD.quick.defaults();
    data.viewerShortcuts.disconnect = key;
    data.viewerShortcuts.dock = 'Ctrl+Shift';
    const { disconnect, dock } = TD.quick.normalize(data).viewerShortcuts;
    return [disconnect, dock];
  })), [...Array(5).fill([null, 'Ctrl+Shift']), ['Alt+F4', 'Ctrl+Shift']]);
  // One that an earlier version stored is not used, and everything else in that record still is.
  await open(p);
  await capture(p, 'toolbar', 'F2');
  await capture(p, 'disconnect', 'Control+Alt+End');
  await save(p);
  await p.evaluate(() => {
    const data = JSON.parse(localStorage.getItem('td.mock.clientActions'));
    data.shortcuts.viewer.disconnect = 'Alt';
    localStorage.setItem('td.mock.clientActions', JSON.stringify(data));
  });
  await p.reload();
  await ready(p);
  assert.deepEqual(await p.evaluate(() => ['#b-disc', '#handle'].map(s => TD.$(s).getAttribute('aria-keyshortcuts'))), [null, 'F2']);
  await p.focus('.pane.active canvas');
  await p.keyboard.press('Alt');
  await p.evaluate(() => new Promise(resolve => setTimeout(resolve, 100)));
  assert.equal(await p.evaluate(() => TD.viewerState().ended), false);
  await ctx.close();
  console.log('Shortcuts: the disconnect key needs a key besides Ctrl, Alt, Shift and Win.');
}

/* The disconnect key works whatever the viewer shows. */
async function disconnectStates(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await open(p);
  await capture(p, 'disconnect', 'Control+Alt+End');
  await save(p);
  await p.evaluate(() => {
    window.asked = 0;
    const invoke = TD.mock.invoke;
    // The refusal keeps the window, so that one page can show every state.
    TD.mock.invoke = async (cmd, args) => {
      if (cmd !== 'disconnect_session') return invoke(cmd, args);
      asked++;
      throw 'State unavailable';
    };
    window.sid = TD.params().get('sessionId');
  });
  let count = 0;
  const works = async state => {
    await p.evaluate(() => TD.$$('.toast .ib').forEach(close => close.click()));
    await p.waitForFunction(() => !document.querySelector('.toast.err'));
    await p.keyboard.press('Control+Alt+End');
    await p.waitForSelector('.toast.err');
    assert.equal(await p.evaluate(() => asked), ++count, state);
  };
  await p.focus('.pane.active canvas');
  await works('connected');
  await p.evaluate(() => TD.$('#chip').focus());
  await works('focus in the toolbar');
  await p.focus('.pane.active canvas');
  for (const [state, on, off, shown] of [
    ['view only', () => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: true }), () => TD.ipc.sendSessionControl(sid, { kind: 'setViewOnly', viewOnly: false }), () => TD.$('#stage').classList.contains('view-only')],
    ['paused', () => TD.mock.simulateHostPrivacy(null, true), () => TD.mock.simulateHostPrivacy(null, false), () => TD.viewerState().privacyPaused],
    ['screen held', () => TD.mock.simulateDesktop(null, 'desktopHeld'), () => TD.mock.simulateDesktop(null, 'ready'), () => TD.viewerState().display === 'desktopHeld'],
    ['sign-in screen', () => TD.mock.simulateDesktop(null, 'ready', { desktop: 'winlogon' }), () => TD.mock.simulateDesktop(null, 'ready'), () => TD.viewerState().canInput],
    ['no monitor', () => TD.mock.simulateDesktop(null, 'waitingDisplay'), () => TD.mock.simulateDesktop(null, 'ready'), () => TD.viewerState().display === 'waitingDisplay'],
    ['reconnecting', () => TD.mock.simulateReconnect(null, { fail: true, ms: 60000 }), null, () => TD.viewerState().reconnecting],
  ]) {
    await p.evaluate(on);
    await p.waitForFunction(shown);
    await works(state);
    if (off) {
      await p.evaluate(off);
      await p.waitForFunction(() => TD.viewerState().canInput);
    }
  }
  assert.deepEqual(await p.evaluate(() => events), []);
  await ctx.close();
  console.log('Shortcuts: the disconnect key works while viewing only, paused, on the secure screen, without a monitor, while reconnecting and from the toolbar.');
}

/* The keys of a local shortcut stay local until they are let go, in any order, also when the command is slow or fails. */
async function shortcutKeysStayLocal(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await open(p);
  await capture(p, 'disconnect', 'Control+Alt+End');
  await save(p);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'send_session_input' && args.event.kind === 'key') sent.push(args.event.scancode * (args.event.pressed ? 1 : -1));
      if (cmd === 'send_session_input' && args.event.kind === 'releaseAllKeys') sent.push('release');
      if (cmd !== 'disconnect_session') return invoke(cmd, args);
      await new Promise(resolve => { window.answer = resolve; });
      throw 'State unavailable';
    };
  });
  const settle = () => p.evaluate(() => new Promise(resolve => setTimeout(resolve, 60)));
  const take = async () => { await settle(); return p.evaluate(() => sent.splice(0)); };
  const fail = async () => {
    await p.waitForFunction(() => window.answer);
    await p.evaluate(() => { answer(); window.answer = null; });
    await p.waitForFunction(() => TD.viewerState().canInput);
  };
  const keys = ['Control', 'Alt', 'End'];
  await p.focus('.pane.active canvas');
  for (const order of [['Alt', 'End', 'Control'], ['End', 'Alt', 'Control'], ['Control', 'Alt', 'End'], ['End', 'Control', 'Alt'], ['Alt', 'Control', 'End'], ['Control', 'End', 'Alt']]) {
    // Windows repeats only the last key, and that may not have begun when the first one is let go.
    for (const failAt of [0, 1, 2, 3]) for (const early of [true, false]) {
      const held = new Set(keys);
      const repeat = async () => { for (const key of held) await p.keyboard.down(key); };
      for (const key of keys) await p.keyboard.down(key);
      for (const [i, key] of order.entries()) {
        if (failAt === i) await fail();
        if (i || early) await repeat();
        held.delete(key);
        await p.keyboard.up(key);
      }
      if (failAt === 3) await fail();
      assert.deepEqual(await take(), ['release'], order.join(', ') + ', answer after ' + failAt);
    }
  }
  // A key pressed again while the answer is awaited, and one the remote PC already had: it is told to let go once and gets nothing new.
  await p.keyboard.down('x');
  for (const key of keys) await p.keyboard.down(key);
  await p.keyboard.up('Alt');
  await p.keyboard.down('Alt');
  await p.keyboard.down('Alt');
  await fail();
  for (const key of ['x', 'Alt', 'Control']) await p.keyboard.down(key);
  for (const key of ['Control', 'x', 'End', 'Alt']) await p.keyboard.up(key);
  assert.deepEqual(await take(), [45, 29, 56, 'release']);
  // Holding on to a modifier and pressing another key afterwards works like after every shortcut.
  for (const key of keys) await p.keyboard.down(key);
  await fail();
  await p.keyboard.up('End');
  await p.keyboard.up('Alt');
  await p.keyboard.press('x');
  await p.keyboard.up('Control');
  assert.deepEqual(await take(), ['release', 29, 45, -45, -29]);
  // Switching the monitor releases the keys on the remote PC in the same way.
  for (const order of [['Control', 'Alt', 'm'], ['m', 'Alt', 'Control']]) {
    const before = await p.evaluate(() => TD.viewerState().activeMid);
    const held = new Set(['Control', 'Alt', 'm']);
    for (const key of held) await p.keyboard.down(key);
    await p.waitForFunction(before => TD.viewerState().activeMid !== before && TD.viewerState().canInput, before);
    for (const key of order) {
      for (const other of held) await p.keyboard.down(other);
      held.delete(key);
      await p.keyboard.up(key);
    }
    assert.deepEqual((await take()).filter(event => event !== 'release'), [], 'monitor switch, ' + order.join(', '));
  }
  // After the focus was elsewhere nothing is held back.
  for (const key of keys) await p.keyboard.down(key);
  await fail();
  await p.evaluate(() => window.dispatchEvent(new Event('blur')));
  await take();
  for (const key of keys) await p.keyboard.up(key);
  await take();
  await p.keyboard.press('End');
  assert.deepEqual(await take(), [79, -79]);
  await ctx.close();
  console.log('Shortcuts: held keys of a shortcut never reach the remote PC, whatever the order and however long the command takes.');
}

/* The modifiers of a shortcut stay local too when they were pressed in the toolbar or while input was blocked,
   and so does a normal key that was down when the shortcut switched the monitor. */
async function shortcutKeysFromElsewhere(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await open(p);
  await capture(p, 'disconnect', 'Control+Alt+End');
  await save(p);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'send_session_input' && args.event.kind === 'key') sent.push(args.event.scancode * (args.event.pressed ? 1 : -1));
      if (cmd !== 'disconnect_session') return invoke(cmd, args);
      await new Promise(resolve => { window.answer = resolve; });
      throw 'State unavailable';
    };
  });
  const take = () => p.evaluate(() => new Promise(resolve => setTimeout(() => resolve(sent.splice(0)), 60)));
  const fail = async () => {
    await p.waitForFunction(() => window.answer);
    await p.evaluate(() => { answer(); window.answer = null; });
    await p.waitForFunction(() => TD.viewerState().canInput);
  };
  const letGo = async (...keys) => {
    for (const key of keys) { await p.keyboard.down(key); await p.keyboard.down(key); await p.keyboard.up(key); }
  };
  const press = async keys => { for (const key of keys) await p.keyboard.down(key); };
  const active = () => p.evaluate(() => document.activeElement.classList.contains('rc') || document.activeElement === document.body);
  // The toolbar has the focus. Closing it brings the focus back to the picture.
  for (const order of [['Alt', 'Control'], ['Control', 'Alt']]) {
    if (await p.evaluate(() => TD.$('#tb').inert)) await p.keyboard.press('Control+Alt+Home');
    await p.evaluate(() => TD.$('#chip').focus());
    await take();
    await press(['Control', 'Alt', 'Home']);
    await p.waitForFunction(() => document.activeElement.classList.contains('rc'));
    await p.keyboard.up('Home');
    await letGo(...order);
    assert.deepEqual(await take(), [], 'from the toolbar, ' + order);
  }
  // Input is blocked while the shortcut is pressed and allowed again before the keys are let go.
  for (const order of [['End', 'Alt', 'Control'], ['Control', 'Alt', 'End']]) {
    await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
    await p.waitForFunction(() => TD.viewerState().privacyPaused);
    await press(['Control', 'Alt', 'End']);
    await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
    await fail();
    await letGo(...order);
    assert.deepEqual(await take(), [], 'while paused, ' + order);
  }
  // Another key was down already. The remote PC is told to let go, and the new monitor gets nothing of it.
  const before = await p.evaluate(() => TD.viewerState().activeMid);
  await p.keyboard.down('x');
  await press(['Control', 'Alt', 'm']);
  await p.waitForFunction(before => TD.viewerState().activeMid !== before && TD.viewerState().canInput, before);
  await take();
  for (const key of ['m', 'Alt', 'Control']) await p.keyboard.up(key);
  await letGo('x');
  assert.deepEqual(await take(), [], 'a key held during the switch');
  await p.keyboard.press('x');
  assert.deepEqual(await take(), [45, -45]);
  // A shortcut that leaves the remote keys alone leaves this one alone too.
  await p.keyboard.down('x');
  await p.keyboard.press('Control+Alt+Home');
  await p.keyboard.press('Control+Alt+Home');
  await p.keyboard.down('x');
  await p.keyboard.up('x');
  const kept = await take();
  assert.equal(kept.at(-1), -45, 'the key is let go on the remote PC: ' + kept);
  // While the answer is awaited, no key moves the focus or reaches the page, and a click does not forget the modifiers.
  await p.evaluate(() => { window.passed = []; window.addEventListener('keydown', e => { if (!e.defaultPrevented) passed.push(e.key); }); });
  await press(['Control', 'Alt', 'End']);
  await p.waitForFunction(() => window.answer);
  await p.locator('.pane.active canvas').click();
  await p.keyboard.up('End'); await p.keyboard.up('Alt');
  await fail();
  await p.keyboard.press('x');
  await p.keyboard.up('Control');
  assert.deepEqual(await take(), [29, 45, -45, -29], 'the modifier that is still held goes with the next key');
  await p.keyboard.press('Control+Alt+End');
  await p.waitForFunction(() => window.answer);
  for (const key of ['Tab', 'F5', 'Control+r', 'Control+p']) await p.keyboard.press(key);
  assert.equal(await active(), true, 'the picture keeps the focus');
  assert.deepEqual(await p.evaluate(() => passed), []);
  await fail();
  assert.deepEqual(await take(), []);
  await ctx.close();
  console.log('Shortcuts: keys pressed in the toolbar, while input is blocked or during a monitor switch stay local, and disconnecting keeps the focus.');
}

/* The rules of modifier-keys.js one by one. Steps, with the flags of the keys that are really down:
   +K press on the remote screen · -K let go · ~K let go without an event · =K repeat · tK press in the toolbar
   # a local shortcut · x a remote key · p the pointer moves · blur. Shift is sent at once, the others are held back first. */
function modifierRules() {
  const { create, family } = require('../ui/scripts/modifier-keys.js');
  const name = { S: 'ShiftLeft', s: 'ShiftRight', C: 'ControlLeft', A: 'AltLeft', G: 'AltRight', W: 'MetaLeft' };
  function run(steps) {
    const out = [], down = new Set();
    const short = code => Object.keys(name).find(k => name[k] === code) || code;
    const keys = create((code, pressed) => out.push((pressed ? '+' : '-') + short(code)));
    let graph = false; // a layout with AltGr
    const event = (code, more) => {
      const on = Object.fromEntries(['Shift', 'Control', 'Alt', 'Meta'].map(f => [f, [...down].some(k => family(k) === f)]));
      const char = graph && !code && on.Control && on.Alt;
      const key = graph && code === 'AltRight' ? 'AltGraph' : family(code || '');
      return { code, key, location: 1, repeat: false, shiftKey: on.Shift, ctrlKey: on.Control && !char, altKey: on.Alt && !char, metaKey: on.Meta,
        getModifierState: k => k === 'AltGraph' && char, ...more };
    };
    for (const step of steps.split(' ')) {
      const code = name[step[1]];
      if (step === 'graph') graph = true;
      else if (step === '#') keys.down(event('Digit1'));
      else if (step === '-#') keys.up(event('Digit1'));
      else if (step === 'x') { const e = event(''); keys.down(e); keys.flush(e); out.push('x'); }
      else if (/^(?:p|p1|click|wheel)$/.test(step)) keys.pointer(event(undefined, { metaKey: false, buttons: step === 'p1' ? 1 : 0, type: { click: 'pointerdown', wheel: 'wheel' }[step] || 'pointermove' }));
      else if (step === 'touch') keys.touch();
      else if (step === 'blur') keys.reset();
      else if (step === 'forget') keys.forget();
      else if (step === '-hangul') { down.delete('AltRight'); keys.up(event('AltRight', { key: 'HangulMode' })); }
      else if (step[0] === '~') down.delete(code);
      else if (step[0] === '-') { down.delete(code); const e = event(code), { was, alone, lone } = keys.up(e); if (was === 'held') out.push(alone ? 'alone' : 'more'); if (lone) keys.tap(code, e); }
      else {
        down.add(code);
        const e = event(code, { repeat: step[0] === '=' });
        keys.down(e);
        if (step[0] === '+') { if (family(code) === 'Shift') keys.press(code, e); else keys.hold(code); }
        if (step[0] === '*') keys.hold(code);
      }
    }
    return out.join(' ');
  }
  for (const [steps, expected, why] of [
    ['+C x -C', '+C x -C', 'held back until a remote key'],
    ['+C -C', 'alone +C -C', 'a tap'],
    ['+C +A -A -C', 'alone +C +A -A -C', 'a tap with another key held back'],
    ['+C +A # -A -C', '', 'used by a shortcut'],
    ['+C +A # -A x -C', '+C x -C', 'used by a shortcut, then with a remote key'],
    ['+C +A # -A +A -A -C', 'more', 'nothing goes out next to a used one'],
    ['+C -# -C', '', 'another key was let go'],
    ['+C click -C', '', 'a click'],
    ['+C wheel -C', '', 'the wheel'],
    ['+C p p -C', 'alone +C -C', 'moving the mouse is nothing'],
    ['+C p1 -C', '', 'a second button comes as a move'],
    ['p1 blur +C p -C', 'alone +C -C', 'a button that was let go elsewhere'],
    ['+C touch -C', '', 'anything else'],
    ['+C touch x -C', '+C x -C', 'anything else, and then a remote key'],
    ['*C *S click -S -C', '', 'Ctrl+Shift+click'],
    ['*C *S -S -C', 'alone +C +S -S -C', 'Ctrl+Shift for the input language'],
    ['*C *S -S click -C', 'alone +C +S -S -C', 'sent before'],
    ['+C touch +S -S -C', '+S -S', 'a used one does not go along with another modifier'],
    ['+C touch +A -C -A', '', 'let go after a used one'],
    ['+S +s ~S x -s', '+S +s x -s -S', 'both Shift keys, the first key-up lost'],
    ['+S +s -s x -S', '+S +s -s x -S', 'both Shift keys, the second let go first'],
    ['tS ts ~S # -s ts x -s', '+s x -s', 'only the Shift that is down goes to the remote PC'],
    ['tS ts x -s x -S', '+s x -s +S x -S', 'the other Shift counts once it is the only one'],
    ['graph +C +G x -C -G', '+C +G x -C -G', 'AltGr writes a character'],
    ['graph tC tG # =G -C -G', '', 'AltGr used by a shortcut in the toolbar'],
    ['+G x -hangul x', '+G x -G x', 'the layout changed to Korean while AltRight was down'],
    ['tG # -hangul tA x -A', '+A x -A', 'the same with a key that was used'],
    ['=C =A =A -A -C', '', 'down before the window had the focus'],
    ['=C x -C', '+C x -C', 'down before, and proven by a remote key'],
    ['+C x blur =C -C', '+C x', 'the caller released everything'],
    ['+C x forget =C -C', '+C x', 'released for a new monitor'],
    ['+C x ~C x', '+C x -C x', 'a lost key-up'],
    ['+C x ~C p', '+C x -C', 'a lost key-up and a pointer event'],
    ['+W x p -W', '+W x -W', 'a pointer event does not know the Win key'],
  ]) assert.equal(run(steps), expected, steps + ' · ' + why);
  console.log('Shortcuts: the state of each modifier key follows the rules, also when Windows loses a key-up.');
}

/* The orders from the reviews in the real viewer, then random typing: nothing stays down on the remote PC and no letter is lost. */
async function modifierOrders(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await open(p);
  await capture(p, 'dock', 'Alt');
  await save(p);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'send_session_input' && args.event.kind === 'key') sent.push(args.event.scancode * (args.event.extended ? 1000 : 1) * (args.event.pressed ? 1 : -1));
      if (cmd === 'send_session_input' && args.event.kind === 'unicodeChar') sent.push(args.event.ch);
      if (cmd === 'send_session_input' && args.event.kind === 'releaseAllKeys') sent.push('release');
      return invoke(cmd, args);
    };
    const down = new Set();
    window.down = down;
    window.graph = false;
    // type: down, up, lost (let go without an event) · the flags follow the keys that are really down
    window.fire = (type, code, more = {}) => {
      const repeat = type === 'down' && down.has(code);
      if (type === 'down') down.add(code); else down.delete(code);
      if (type === 'lost') return;
      const on = f => [...down].some(k => k.startsWith(f));
      const family = /^(Shift|Control|Alt|Meta)/.exec(code)?.[1];
      const char = graph && code.startsWith('Key') && on('Control') && on('Alt');
      const key = family ? (graph && code === 'AltRight' ? 'AltGraph' : family) : code.replace(/^Key|^Digit/, '').toLowerCase();
      (document.activeElement || document.body).dispatchEvent(new KeyboardEvent('key' + type, { bubbles: true, cancelable: true, code, key, repeat,
        location: /Right$/.test(code) ? 2 : family ? 1 : 0, shiftKey: on('Shift'), ctrlKey: on('Control') && !char, altKey: on('Alt') && !char, metaKey: on('Meta'),
        modifierAltGraph: char, ...more }));
    };
    window.keys = (list) => { for (const k of list.split(' ')) { const [, sign, code] = /^([+~-])(.+)$/.exec(k); fire(sign === '+' ? 'down' : sign === '-' ? 'up' : 'lost', code); } };
  });
  const take = () => p.evaluate(() => new Promise(resolve => setTimeout(() => resolve(sent.splice(0)), 60)));
  const canvas = () => p.focus('.pane.active canvas');
  await canvas();
  await take();
  // Both Shift keys: Windows does not report that the first one was let go.
  await p.evaluate(() => keys('+ShiftLeft +ShiftRight ~ShiftLeft -ShiftRight'));
  assert.deepEqual(await take(), [54, -54]);
  // The remote PC has the first one already.
  await p.evaluate(() => keys('+ShiftLeft +KeyA -KeyA +ShiftRight ~ShiftLeft -ShiftRight'));
  assert.deepEqual(await take(), [42, 30, -30, 54, -54, -42]);
  await p.evaluate(() => keys('+ControlLeft +AltLeft +ShiftRight +Digit1 -Digit1 -ControlLeft -AltLeft -ShiftRight'));
  await take();
  await p.evaluate(() => keys('+ShiftRight +KeyA -KeyA -ShiftRight'));
  assert.deepEqual(await take(), [54, 30, -30, -54]);
  // AltGr: used to close the toolbar, let go after the picture has the focus.
  await p.evaluate(() => { graph = true; });
  if (await p.evaluate(() => TD.$('#tb').inert)) await p.keyboard.press('Control+Alt+Home');
  await p.evaluate(() => TD.$('#chip').focus());
  await take();
  await p.evaluate(() => keys('+ControlLeft +AltRight +Home'));
  await p.waitForFunction(() => document.activeElement.classList.contains('rc'));
  await p.evaluate(() => keys('-Home +AltRight +AltRight -ControlLeft -AltRight'));
  assert.deepEqual(await take(), []);
  assert.equal(await p.locator('#qa-dock.open').count(), 0);
  await p.evaluate(() => { keys('+ControlLeft +AltRight +KeyQ -KeyQ -ControlLeft -AltRight'); graph = false; });
  assert.deepEqual(await take(), [29, 56000, 16, -16, -29, -56000]);
  // Korean and English switched while AltRight is down: the key-up names another key.
  await p.evaluate(() => { keys('+AltRight +KeyA -KeyA'); fire('up', 'AltRight', { key: 'HangulMode' }); keys('+KeyA -KeyA'); });
  assert.deepEqual(await take(), [56000, 30, -30, -56000, 30, -30]);
  // The other window took the focus while the keys of its shortcut were down. Here they only repeat.
  await p.evaluate(() => {
    for (const code of ['ControlLeft', 'AltLeft', 'ShiftLeft', 'Digit2']) down.add(code);
    keys('+Digit2 +AltLeft -Digit2 +ShiftLeft -ShiftLeft +AltLeft -AltLeft +ControlLeft -ControlLeft');
  });
  assert.deepEqual(await take(), []);
  assert.equal(await p.locator('#qa-dock.open').count(), 0);

  const failure = await p.evaluate(async () => {
    HTMLElement.prototype.setPointerCapture = () => {}; // these pointers are not real
    const pointer = (el, type, more = {}) => {
      const r = el.getBoundingClientRect(), on = f => [...down].some(k => k.startsWith(f));
      el.dispatchEvent(new (type === 'wheel' ? WheelEvent : PointerEvent)(type, { bubbles: true, cancelable: true, pointerId: 1, isPrimary: true, button: 0,
        clientX: r.left + r.width / 2, clientY: r.top + r.height / 2, shiftKey: on('Shift'), ctrlKey: on('Control'), altKey: on('Alt'), metaKey: on('Meta'), ...more }));
    };
    const local = document.body.appendChild(TD.h('button', { text: 'local' })); // the toolbar can be closed and take no focus
    const click = el => { pointer(el, 'pointerdown', { buttons: 1 }); pointer(el, 'pointerup', { buttons: 0 }); };
    const names = { 42: 'ShiftLeft', 54: 'ShiftRight', 29: 'ControlLeft', 29000: 'ControlRight', 56: 'AltLeft', 56000: 'AltRight', 91000: 'MetaLeft' };
    const mods = Object.values(names), letters = ['KeyA', 'KeyF', 'KeyX'], scan = { KeyA: 30, KeyF: 33, KeyX: 45 };
    let seed = 20261224;
    const random = n => { seed = (Math.imul(seed, 1103515245) + 12345) >>> 0; return (seed >>> 8) % n; };
    const settle = () => new Promise(resolve => setTimeout(resolve, 0));
    const remote = new Set();
    const follow = () => { for (const s of sent.splice(0)) { if (s === 'release') remote.clear(); else if (s > 0) remote.add(s); else remote.delete(-s); } };
    // Which modifier is still the last thing that happened, apart from the press of others.
    const clean = new Set();
    const alone = async (log, allowed) => {
      for (let n = 0; n < 4; n++) await settle();
      for (const s of sent) if (s > 0 && names[s] && !(allowed && (clean.has(names[s]) || allowed === names[s]))) return names[s] + ' went out alone: ' + log;
      follow();
      return '';
    };
    for (let round = 0; round < 160; round++) {
      const log = [];
      clean.clear();
      const canvas = document.querySelector('.pane.active canvas');
      canvas.focus();
      graph = random(4) === 0;
      for (let i = 0; i < 14; i++) {
        const held = [...down], what = random(16);
        let step = null;
        if (what < 5) step = '+' + mods[random(mods.length)];
        else if (what < 8 && held.length) {
          const code = held.at(-1 - random(Math.min(held.length, 2))), other = code.endsWith('Left') ? code.replace('Left', 'Right') : code.replace('Right', 'Left');
          step = (code.startsWith('Shift') && down.has(other) || random(12) === 0 && !code.startsWith('Key') ? '~' : '-') + code;
        } else if (what === 8) { window.dispatchEvent(new Event('blur')); log.push('blur'); clean.clear(); await settle(); follow(); }
        else if (what < 13) {
          await settle(); follow();
          const act = ['focus', 'click', 'wheel', 'dialog'][what - 9], remote = act === 'click' && random(2) === 0;
          log.push(act + (remote ? ' remote' : ''));
          if (act === 'focus') (document.activeElement === local ? canvas : local).focus();
          else if (act === 'dialog') { TD.dialog({ title: 'x', body: TD.h('div', { class: 'dlg-b' }), foot: TD.h('div', { class: 'dlg-f' }) }).close('x'); canvas.focus(); }
          else if (act === 'wheel') pointer(local, 'wheel', { deltaY: 100 });
          else click(remote ? canvas : local);
          if (!remote) { const wrong = await alone(log); if (wrong) return wrong; }
          else { for (let n = 0; n < 4; n++) await settle(); follow(); }
          clean.clear();
        } else {
          const code = letters[random(letters.length)];
          const fresh = !down.has(code) && document.activeElement === canvas && TD.viewerState().canInput;
          await settle(); follow();
          keys('+' + code); log.push('+' + code);
          for (let n = 0; n < 4; n++) await settle();
          if (fresh && !sent.includes(scan[code])) return 'lost ' + code + ': ' + log;
          follow();
          clean.clear();
          for (const s of remote) if (names[s] && ![...down].some(k => k.slice(0, 3) === names[s].slice(0, 3))) return names[s] + ' is not down: ' + log;
        }
        if (step) {
          const code = step.slice(1), press = step[0] === '+', fresh = press && !down.has(code);
          await settle(); follow();
          keys(step); log.push(step);
          const wrong = await alone(log, press ? code : 'release');
          if (wrong) return wrong;
          if (fresh) clean.add(code);
          else if (step[0] === '-') clean.clear();
        }
      }
      for (const code of [...down]) { keys('-' + code); log.push('-' + code); }
      for (let n = 0; n < 6; n++) await settle();
      follow();
      if (remote.size) return 'still down: ' + [...remote].map(s => names[s] || s) + ' after ' + log;
      if (document.querySelector('#qa-dock.open')) { keys('+AltLeft -AltLeft'); await settle(); follow(); }
    }
    return '';
  });
  assert.equal(failure, '');
  await ctx.close();
  console.log('Shortcuts: both Shift keys, AltGr, a changed layout, another window and random typing leave no key down on the remote PC.');
}

async function matrix(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const theme of ['light', 'dark']) {
    const ctx = await context(browser, errors, { colorScheme: theme });
    const p = await viewer(ctx, 'nT7kQ2CNTRL', lang, theme);
    await open(p);
    for (const [width, height] of [[360, 480], [480, 360], [960, 640], [1280, 800], [1600, 920]]) {
      await p.setViewportSize({ width, height });
      await p.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
      if (width === 960) await shot(p, lang + '-' + theme);
      for (const expanded of [true, false]) {
        await p.click('.sk-monitors summary');
        const audit = await p.evaluate(() => {
          const h = TD.$('#hpop'), r = h.getBoundingClientRect();
          return { expanded: TD.$('.sk-monitors').open, missing: TD.i18n.missing,
            visible: r.left >= 0 && r.top >= 0 && r.bottom <= innerHeight && r.right <= innerWidth,
            intact: document.documentElement.scrollWidth <= innerWidth &&
              [h, ...h.querySelectorAll('.sk-list, .sk-row, .sk-footer')].filter(e => e.offsetWidth)
                .every(e => e.scrollWidth <= e.clientWidth + 1 && e.offsetHeight > 0) };
        });
        assert.deepEqual(audit, { expanded, missing: [], visible: true, intact: true }, [lang, theme, width].join('-'));
        // The names start in one line and the keys end in one, also in the rows that cannot be cleared. Only the group's own rows are indented.
        const lines = await p.evaluate(() => {
          const of = (row) => [row.firstElementChild.getBoundingClientRect().left, row.lastElementChild.getBoundingClientRect().right].map(Math.round);
          const top = [...TD.$('#hpop').querySelectorAll('.sk-list > .sk-row, .sk-list > .sk-entry > .sk-row, .sk-monitors > .sk-row')].filter(row => row.lastElementChild.offsetWidth).map(of);
          return { top, inside: [...TD.$('.sk-monitors').querySelectorAll('.sk-entry > .sk-row')].map(of) };
        });
        assert.equal(lines.top.length, expanded ? 7 : 8);
        assert.deepEqual(lines.top, lines.top.map(() => lines.top[0]), [lang, theme, width, expanded].join('-') + ': names and keys in one line');
        if (expanded) assert.deepEqual(lines.inside, Array.from({ length: 4 }, () => [lines.top[0][0] + 13, lines.top[0][1]]));
      }
    }
    await ctx.close();
  }
  console.log('Shortcut editor: four languages × two themes × five viewports, folded and expanded monitor groups passed.');
}

/* A modifier key goes to the remote PC on its own only if nothing else happened while it was down. The default shortcuts hold them all back. */
async function loneModifiers(browser) {
  const ctx = await context(browser, errors);
  const p = await viewer(ctx);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    window.pings = 0;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'send_pointer_ping') pings++;
      const e = cmd === 'send_session_input' && args.event;
      if (e && e.kind === 'key') sent.push(e.scancode * (e.pressed ? 1 : -1));
      if (e && ((e.kind === 'mouseButton' && e.pressed) || e.kind === 'mouseWheel')) sent.push(e.kind);
      if (e && e.kind === 'unicodeChar' && e.pressed) sent.push(e.ch);
      return invoke(cmd, args);
    };
  });
  const take = () => p.evaluate(() => new Promise(resolve => setTimeout(() => resolve(sent.splice(0)), 80)));
  const picture = () => p.focus('.pane.active canvas');
  const box = await p.locator('.pane.active canvas').boundingBox();
  await p.mouse.move(box.x + box.width / 2, box.y + box.height * .6);
  const during = async (keys, act) => {
    await picture();
    await take();
    for (const key of keys) await p.keyboard.down(key);
    await act();
    for (const key of [...keys].reverse()) await p.keyboard.up(key);
    return take();
  };
  assert.deepEqual(await during(['Control'], async () => {}), [29, -29], 'nothing else happened');
  assert.deepEqual(await during(['Control'], async () => { await p.mouse.move(box.x + box.width / 2 + 9, box.y + box.height * .6); }), [29, -29], 'the mouse only moved');
  assert.deepEqual(await during(['Alt', 'Shift'], async () => {}), [56, 42, -42, -56], 'the input language of the remote PC');
  assert.deepEqual(await during(['Control'], () => p.mouse.down().then(() => p.mouse.up())), [29, 'mouseButton', -29], 'a click on the picture');
  assert.deepEqual(await during(['Control'], () => p.mouse.wheel(0, 100)), [29, 'mouseWheel', -29], 'the wheel on the picture');
  // A drag on its way there: the key changes what the drop does, so it goes at once and stays down over the drop.
  for (const [key, code] of [['Control', 29], ['Shift', 42], ['Alt', 56]]) {
    await picture();
    await take();
    await p.mouse.down();
    await p.keyboard.down(key);
    await p.mouse.move(box.x + box.width / 2 + 30, box.y + box.height * .6, { steps: 3 });
    assert.deepEqual(await take(), ['mouseButton', code], key + ' is down before the drop');
    await p.mouse.up();
    assert.deepEqual(await take(), [], key + ' stays down over the drop');
    await p.keyboard.up(key);
    assert.deepEqual(await take(), [-code], key + ' is up after it');
  }
  // A button that is down on a control of this app is not a drag there.
  const chip = await p.locator('#chip').boundingBox();
  await p.mouse.move(chip.x + 8, chip.y + chip.height / 2);
  await p.mouse.down();
  await picture();
  await p.keyboard.down('Control');
  assert.deepEqual(await take(), [], 'a button on a control of this app');
  await p.mouse.up();
  await p.keyboard.up('Control');
  assert.deepEqual(await take(), []);
  if (await p.locator('#ov > .pop:visible').count()) await p.keyboard.press('Escape');
  await p.mouse.move(box.x + box.width / 2, box.y + box.height * .6);
  await picture();
  await take();
  // Pointing something out.
  assert.deepEqual(await during(['Control', 'Shift'], () => p.mouse.down().then(() => p.mouse.up())), [], 'Ctrl+Shift+click');
  assert.equal(await p.evaluate(() => pings), 1);
  // Everything of this app: with the mouse, from the page itself, and what is closed again before the key is let go.
  if (await p.evaluate(() => TD.$('#tb').inert)) await p.keyboard.press('Control+Alt+Home');
  const click = async selector => { const b = await p.locator(selector).boundingBox(); await p.mouse.click(b.x + b.width / 2, b.y + b.height / 2); };
  for (const [name, act] of [
    ['the actions', () => click('#b-actions')],
    ['the actions again', () => click('#b-actions')],
    ['the status', () => click('#chip')],
    ['a menu', () => click('#b-q')],
    ['a menu and back', async () => { await click('#b-q'); await click('#b-q'); await picture(); }],
    ['the focus', () => p.evaluate(() => { TD.$('#b-q').focus(); TD.$('.pane.active canvas').focus(); })],
    ['a window', () => p.evaluate(() => { window.box = TD.dialog({ title: 'x', body: TD.h('div', { class: 'dlg-b' }), foot: TD.h('div', { class: 'dlg-f' }) }); })],
    ['a window that closed', () => p.evaluate(() => { TD.dialog({ title: 'x', body: TD.h('div', { class: 'dlg-b' }), foot: TD.h('div', { class: 'dlg-f' }) }).close('x'); TD.$('.pane.active canvas').focus(); })],
    ['blocked input', () => p.evaluate(() => { TD.mock.simulateHostPrivacy(null, true); return new Promise(resolve => setTimeout(resolve, 60)); })],
    ['input that came back', () => p.evaluate(() => { TD.mock.simulateHostPrivacy(null, true); TD.mock.simulateHostPrivacy(null, false); return new Promise(resolve => setTimeout(resolve, 60)); })],
  ]) for (const keys of [['Control'], ['Shift'], ['Control', 'Shift']]) {
    assert.deepEqual(await during(keys, act), [], name + ' · ' + keys);
    await p.evaluate(() => { window.box?.close('x'); window.box = null; TD.mock.simulateHostPrivacy(null, false); });
    await p.waitForFunction(() => TD.viewerState().canInput && !document.querySelector('.pane.waiting'));
    if (await p.locator('#ov > .pop:visible').count()) await p.keyboard.press('Escape');
    if (await p.evaluate(() => TD.$('#tb').inert)) await p.keyboard.press('Control+Alt+Home');
  }
  // A character without a scan code repeats like any other, unless its first press went elsewhere.
  await picture();
  await take();
  const key = (type, more) => p.evaluate(([type, more]) => { document.activeElement.dispatchEvent(new KeyboardEvent(type, { bubbles: true, cancelable: true, code: 'NumpadComma', key: ',', ...more })); }, [type, more]);
  await key('keydown'); await key('keydown', { repeat: true }); await key('keydown', { repeat: true }); await key('keyup');
  assert.deepEqual(await take(), [',', ',', ',']);
  await key('keydown', { repeat: true });
  assert.deepEqual(await take(), []);
  await ctx.close();
  console.log('Shortcuts: a modifier key goes out alone only if nothing else happened while it was down, and a character without a scan code repeats.');
}

/* A screen that goes away while a key is down: the key was not meant for the next one. Chromium 159 tells that a focused canvas is gone.
 * With the focus on the page itself nothing tells it, and the keys go to the remote PC then as well. */
async function screenGoesAway(browser) {
  // gone: the monitor is no longer there. moved: another window shows it now. last: it was the only one here.
  for (const how of ['gone', 'moved', 'last']) for (const focus of ['page', 'canvas']) for (const [key, code] of how === 'gone' ? [['Alt', 56], ['Control', 29], ['Shift', 42]] : [['Alt', 56]]) {
    const label = [how, focus, key].join(' ');
    const ctx = await context(browser, errors);
    const p = await viewer(ctx);
    if (how !== 'last') {
      await p.evaluate(async () => {
        const sessionId = new URLSearchParams(location.search).get('sessionId'), { winIds, monitors } = TD.viewerState();
        await TD.ipc.setWindowMonitors(sessionId, [...winIds, monitors.find(id => !winIds.includes(id))], winIds);
        TD.mock.emit('tailnet://session-state', await TD.ipc.getSessionInfo(sessionId, null));
      });
      await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && TD.viewerState().canInput && !document.querySelector('.pane.waiting'));
    }
    await p.focus('.pane.active canvas');
    if (focus === 'page') await p.evaluate(() => document.activeElement.blur());
    const before = await p.evaluate(() => { events.length = 0; window.lost = []; for (const name of ['focusout', 'blur']) window.addEventListener(name, () => lost.push(name), true); return TD.viewerState().activeMid; });
    // Without the change the key goes out alone.
    await p.keyboard.press(key);
    assert.deepEqual(await p.evaluate(() => events.map(e => e.scancode * (e.pressed ? 1 : -1))), [code, -code], label);
    await p.evaluate(() => { events.length = 0; });
    await p.keyboard.down(key);
    await p.evaluate(async how => {
      const { activeMid, winIds, monitors } = TD.viewerState();
      const invoke = TD.mock.invoke;
      const left = winIds.length > 1 ? winIds.filter(id => id !== activeMid) : monitors.filter(id => id !== activeMid).slice(0, 1);
      const change = info => ({ ...info, windowMonitors: left, ...(how !== 'moved' && { monitors: info.monitors.filter(m => m.id !== activeMid) }) });
      const sessionId = new URLSearchParams(location.search).get('sessionId');
      await invoke('set_window_monitors', { sessionId, monitorIds: left, expected: winIds });
      const info = await invoke('get_session_info', { sessionId, monitorId: null });
      TD.mock.invoke = async (cmd, args) => { const answer = await invoke(cmd, args); return cmd === 'get_session_info' ? change(answer) : answer; };
      TD.mock.emit('tailnet://session-state', change(info));
    }, how);
    await p.waitForFunction(mid => TD.viewerState().activeMid !== mid && TD.viewerState().canInput && !document.querySelector('.pane.waiting'), before);
    assert.equal(await p.evaluate(() => document.activeElement === document.body), true, label);
    if (focus === 'page') assert.deepEqual(await p.evaluate(() => lost), [], label);
    await p.keyboard.up(key);
    await p.waitForTimeout(80);
    assert.deepEqual(await p.evaluate(() => events), [], label);
    await ctx.close();
  }
  console.log('Shortcuts: a modifier key that is down while its screen goes away is not sent to another one.');
}

(async () => {
  const browser = await launch();
  try {
    // TND_CASE=<function name> runs a single case while working on it.
    for (const run of chosen([modifierRules, heldModifiers, imeAndWheel, pauseIsNotNumLock, modifierTaps, changes, freeKeys, sharedBindings, monitorZoomKey, disconnectKey, disconnectNeedsAKey, disconnectStates, shortcutKeysStayLocal, shortcutKeysFromElsewhere, modifierOrders, loneModifiers, screenGoesAway, matrix])) await run(browser);
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });

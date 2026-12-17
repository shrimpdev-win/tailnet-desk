// Exercise client key routing and its interaction with per-peer quick actions.
'use strict';
const assert = require('node:assert/strict');
const path = require('node:path');
const { origin, launch, context } = require('./browser-support.cjs');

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

async function matrix(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const theme of ['light', 'dark']) {
    const ctx = await context(browser, errors, { colorScheme: theme });
    const p = await viewer(ctx, 'nT7kQ2CNTRL', lang, theme);
    await open(p);
    for (const [width, height] of [[480, 360], [960, 640], [1280, 800], [1600, 920]]) {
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
      }
    }
    await ctx.close();
  }
  console.log('Shortcut editor: four languages × two themes × four viewports, folded and expanded monitor groups passed.');
}

(async () => {
  const browser = await launch();
  try {
    await heldModifiers(browser);
    await imeAndWheel(browser);
    await modifierTaps(browser);
    await changes(browser);
    await freeKeys(browser);
    await sharedBindings(browser);
    await matrix(browser);
    assert.deepEqual(errors, []);
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });

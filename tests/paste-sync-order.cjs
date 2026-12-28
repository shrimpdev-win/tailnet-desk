// Verifies FIFO ordering of remote input around delayed clipboard_sync_for_paste (P1-2):
// Ctrl+V -> immediate release + KeyA + Enter must NOT overtake paste sync or become Ctrl+A,
// and blur/releaseAll during sync must immediately abort and discard queued post-paste keys.
'use strict';
const assert = require('node:assert/strict');
const { origin, launch, context } = require('./browser-support.cjs');

const errors = [];

(async () => {
  const browser = await launch();
  try {
    const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 }, colorScheme: 'dark', reducedMotion: 'reduce' });
    const p = await ctx.newPage();
    await p.addInitScript(() => {
      localStorage.setItem('td.mock.prefs', JSON.stringify({
        toolbarClickOnly: true,
        toolbarDefaultsV2: true,
        theme: 'dark',
        language: 'ko',
        clipboardAutoSync: true,
      }));
    });
    await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-paste-fifo&lang=ko&monitorId=1&monitors=1');
    await p.waitForFunction(() => window.TD?.viewerState?.().canInput);

    // 1. Delayed clipboard_sync_for_paste (120ms): Ctrl+V followed immediately by V up, Ctrl up, A, Enter.
    const log1 = await p.evaluate(async () => {
      const events = [];
      const orig = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'clipboard_sync_for_paste') {
          events.push('paste_sync:start');
          await new Promise((r) => setTimeout(r, 120));
          events.push('paste_sync:done');
          return true;
        }
        if (cmd === 'send_session_input') {
          const ev = args.event;
          if (ev.kind === 'key') events.push(`key:${ev.scancode}:${ev.pressed ? 'down' : 'up'}`);
          else if (ev.kind === 'releaseAllKeys') events.push('releaseAll');
          else if (ev.kind === 'mouseButton') events.push(`mouse:${ev.button}:${ev.pressed ? 'down' : 'up'}`);
          return true;
        }
        return orig(cmd, args);
      };
      const canvas = document.querySelector('#remote-canvas');
      canvas.focus();
      const fire = (type, init) => window.dispatchEvent(new KeyboardEvent(type, { bubbles: true, cancelable: true, ...init }));
      fire('keydown', { code: 'ControlLeft', key: 'Control', ctrlKey: true });
      fire('keydown', { code: 'KeyV', key: 'v', ctrlKey: true });
      fire('keyup', { code: 'KeyV', key: 'v', ctrlKey: true });
      fire('keyup', { code: 'ControlLeft', key: 'Control', ctrlKey: false });
      fire('keydown', { code: 'KeyA', key: 'a', ctrlKey: false });
      fire('keyup', { code: 'KeyA', key: 'a', ctrlKey: false });
      fire('keydown', { code: 'Enter', key: 'Enter', ctrlKey: false });
      fire('keyup', { code: 'Enter', key: 'Enter', ctrlKey: false });
      await new Promise((r) => setTimeout(r, 260));
      TD.mock.invoke = orig;
      return events;
    });

    // Scancodes: ControlLeft=0x1d(29), KeyV=0x2f(47), KeyA=0x1e(30), Enter=0x1c(28)
    assert.deepEqual(log1, [
      'key:29:down',
      'paste_sync:start',
      'paste_sync:done',
      'key:47:down',
      'key:47:up',
      'key:29:up',
      'key:30:down',
      'key:30:up',
      'key:28:down',
      'key:28:up',
    ], 'FIFO order must keep paste sync before KeyV and ControlLeft up before KeyA');

    // 2. Blur / releaseAll while paste sync is pending must abort immediately and discard queued KeyV/KeyA.
    const log2 = await p.evaluate(async () => {
      const events = [];
      const orig = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'clipboard_sync_for_paste') {
          events.push('paste_sync:start');
          await new Promise((r) => setTimeout(r, 800));
          events.push('paste_sync:late_done');
          return true;
        }
        if (cmd === 'send_session_input') {
          const ev = args.event;
          if (ev.kind === 'key') events.push(`key:${ev.scancode}:${ev.pressed ? 'down' : 'up'}`);
          else if (ev.kind === 'releaseAllKeys') events.push('releaseAll');
          return true;
        }
        return orig(cmd, args);
      };
      const canvas = document.querySelector('#remote-canvas');
      canvas.focus();
      const fire = (type, init) => window.dispatchEvent(new KeyboardEvent(type, { bubbles: true, cancelable: true, ...init }));
      fire('keydown', { code: 'ControlLeft', key: 'Control', ctrlKey: true });
      fire('keydown', { code: 'KeyV', key: 'v', ctrlKey: true });
      fire('keydown', { code: 'KeyA', key: 'a', ctrlKey: true });
      await new Promise((r) => setTimeout(r, 30));
      window.dispatchEvent(new Event('blur'));
      await new Promise((r) => setTimeout(r, 150));
      TD.mock.invoke = orig;
      return events;
    });

    assert.deepEqual(log2, [
      'key:29:down',
      'paste_sync:start',
      'releaseAll',
    ], 'blur/releaseAll must abort paste wait immediately and discard queued KeyV/KeyA');

    // 3. An upload slower than the old 1.5 s limit (a large screenshot) still precedes KeyV.
    // 4. A paste right after a remote copy means that copy, so the local item is not uploaded over it.
    const log3 = await p.evaluate(async () => {
      const events = [];
      const orig = TD.mock.invoke;
      let delay = 1900;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'clipboard_sync_for_paste') {
          events.push('paste_sync:start');
          await new Promise((r) => setTimeout(r, delay));
          events.push('paste_sync:done');
          return true;
        }
        if (cmd === 'send_session_input') {
          if (args.event.kind === 'key') events.push(`key:${args.event.scancode}:${args.event.pressed ? 'down' : 'up'}`);
          return true;
        }
        return orig(cmd, args);
      };
      const canvas = document.querySelector('#remote-canvas');
      const fire = (type, code, key, ctrlKey) => window.dispatchEvent(new KeyboardEvent(type, { bubbles: true, cancelable: true, code, key, ctrlKey }));
      const chord = (code, key) => {
        fire('keydown', 'ControlLeft', 'Control', true);
        fire('keydown', code, key, true);
        fire('keyup', code, key, true);
        fire('keyup', 'ControlLeft', 'Control', false);
      };
      const settle = async (n) => { while (events.length < n) await new Promise((r) => setTimeout(r, 20)); return events.splice(0); };
      window.dispatchEvent(new Event('focus'));
      canvas.focus();
      chord('KeyV', 'v');
      const slow = await settle(6);
      delay = 10;
      chord('KeyC', 'c');
      chord('KeyV', 'v');
      const afterCopy = await settle(8);
      // Leaving the viewer ends that exception: the user may have taken a screenshot meanwhile.
      window.dispatchEvent(new Event('blur'));
      window.dispatchEvent(new Event('focus'));
      canvas.focus();
      chord('KeyV', 'v');
      const afterSwitch = await settle(6);
      TD.mock.invoke = orig;
      return { slow, afterCopy, afterSwitch };
    });
    const paste = ['key:29:down', 'paste_sync:start', 'paste_sync:done', 'key:47:down', 'key:47:up', 'key:29:up'];
    assert.deepEqual(log3.slow, paste, 'a 1.9 s upload must finish before KeyV');
    assert.deepEqual(log3.afterCopy, ['key:29:down', 'key:46:down', 'key:46:up', 'key:29:up', 'key:29:down', 'key:47:down', 'key:47:up', 'key:29:up'],
      'a paste right after a remote copy must not upload the older local item');
    assert.deepEqual(log3.afterSwitch, paste, 'paste sync resumes once the viewer lost focus');

    // 5. When the clipboard did not reach the remote PC, the paste key would paste something older: it is not sent.
    //    'false' also means "nothing to send" (the item came from the remote PC), so that still pastes.
    const log5 = await p.evaluate(async () => {
      const events = [];
      const orig = TD.mock.invoke;
      let answer = null;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'clipboard_sync_for_paste') return answer();
        if (cmd === 'send_session_input') {
          if (args.event.kind === 'key') events.push(`key:${args.event.scancode}:${args.event.pressed ? 'down' : 'up'}`);
          return true;
        }
        return orig(cmd, args);
      };
      const canvas = document.querySelector('#remote-canvas');
      canvas.focus();
      const fire = (type, code, key, init) => window.dispatchEvent(new KeyboardEvent(type, { bubbles: true, cancelable: true, code, key, ...init }));
      const toasts = () => [...document.querySelectorAll('.toasts .toast.err')].map((n) => n.querySelector('.toast-message').textContent);
      const run = async (reply, code = 'KeyV') => {
        answer = reply;
        document.querySelectorAll('.toasts .toast .ib').forEach((b) => b.click());
        const mod = code === 'KeyV' ? ['ControlLeft', 'Control', { ctrlKey: true }] : ['ShiftLeft', 'Shift', { shiftKey: true }];
        fire('keydown', mod[0], mod[1], mod[2]);
        fire('keydown', code, code === 'KeyV' ? 'v' : 'Insert', mod[2]);
        fire('keydown', code, code === 'KeyV' ? 'v' : 'Insert', { ...mod[2], repeat: true });
        fire('keyup', code, code === 'KeyV' ? 'v' : 'Insert', mod[2]);
        fire('keyup', mod[0], mod[1], {});
        fire('keydown', 'KeyA', 'a', {});
        fire('keyup', 'KeyA', 'a', {});
        while (events.at(-1) !== 'key:30:up') await new Promise((r) => setTimeout(r, 20));
        return [events.splice(0), toasts()];
      };
      const result = {
        slow: await run(() => new Promise((r) => setTimeout(r, 3600, true))),
        refused: await run(async () => { throw new Error('gone'); }),
        insert: await run(async () => { throw new Error('gone'); }, 'Insert'),
        nothing: await run(async () => false),
        again: await run(async () => true),
        missing: TD.i18n.missing,
      };
      TD.mock.invoke = orig;
      return result;
    });
    const skipped = [['key:29:down', 'key:29:up', 'key:30:down', 'key:30:up'], ['클립보드를 원격 PC에 전달하지 못해 붙여넣지 않았습니다 · 잠시 후 다시 붙여넣으세요']];
    assert.deepEqual(log5.slow, skipped, 'too slow: no paste key, and a message');
    assert.deepEqual(log5.refused, skipped, 'failed: no paste key, and a message');
    assert.deepEqual(log5.insert, [['key:42:down', 'key:42:up', 'key:30:down', 'key:30:up'], skipped[1]], 'Shift+Insert is a paste too');
    const pasted = [['key:29:down', 'key:47:down', 'key:47:down', 'key:47:up', 'key:29:up', 'key:30:down', 'key:30:up'], []];
    assert.deepEqual(log5.nothing, pasted, 'nothing to send is not a failure');
    assert.deepEqual(log5.again, pasted, 'the next paste works');
    assert.deepEqual(log5.missing, []);

    assert.deepEqual(errors, []);
    console.log('paste-sync-order.cjs OK');
  } finally {
    await browser.close();
  }
})().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});

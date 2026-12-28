/* Which modifier keys are down, and which of them the remote PC was told about. No DOM, so tests can drive it.
 * One state for each of the eight keys, by its place on the keyboard (AltGr is AltRight):
 *   up    · not down
 *   held  · pressed on the remote screen and held back, because it can still become a shortcut of this app.
 *           Nothing but the press of other held keys has happened since.
 *   sent  · down on the remote PC
 *   local · down, but not on the remote PC: something else happened since, or it was pressed elsewhere or before the screen had the focus
 * Rules:
 * 1. down(), up() or pointer() sees each event before anything else does. A flag that is off means that both sides are up.
 *    A letter typed with AltGr has the Ctrl and Alt flags off and AltGraph on. A pointer event does not reliably carry the Win flag.
 * 2. A flag does not say which side is down, and Windows drops the key-up of the first Shift while the other is down.
 *    So one flag brings at most one side to the remote PC: the one with the latest event. When a key-up leaves
 *    the flag on, the other side is the one that is down.
 * 3. A repeat without a first press seen here belongs to something else: local until it is let go.
 * 4. Only a key that the event proves to be down is pressed on the remote PC. What was sent is released by its key-up,
 *    by rule 1, or all at once by the caller, who then calls forget() (still down here) or reset() (focus lost).
 * 5. A key is only pressed on its own if it is still held when it is let go. Every other event ends that for all held keys:
 *    down(), up() and pointer() see to it for keys, buttons and the wheel, and the caller calls touch() for the rest.
 *    Nobody has to say that a key was used. An event that goes to the remote PC calls flush(), which still brings the keys along. */
(function (root) {
  'use strict';
  const NAME = /^(Shift|Control|Alt|Meta)(?:Left|Right)$/;
  const FAMILIES = ['Shift', 'Control', 'Alt', 'Meta'];
  const family = code => NAME.exec(code)?.[1];
  const other = code => (code.endsWith('Left') ? code.replace('Left', 'Right') : code.replace('Right', 'Left'));
  function codeOf(e) {
    if (family(e.code)) return e.code;
    if (e.key === 'AltGraph') return 'AltRight';
    return FAMILIES.includes(e.key) ? e.key + (e.location === 2 ? 'Right' : 'Left') : null;
  }
  function flags(e) {
    const graph = !!e.getModifierState?.('AltGraph');
    return { Shift: e.shiftKey, Control: e.ctrlKey || graph, Alt: e.altKey || graph, Meta: e.metaKey };
  }

  function create(send) {
    const keys = new Map(); // code → state, the latest event last. A key that is up is not in it.
    const set = (code, state) => { keys.delete(code); keys.set(code, state); };
    const sent = () => [...keys.keys()].filter(code => keys.get(code) === 'sent');
    function lift(code) {
      const was = keys.get(code) || 'up';
      keys.delete(code);
      if (was === 'sent') send(code, false);
      return was;
    }
    function settle(on) { for (const code of [...keys.keys()]) if (!on[family(code)]) lift(code); }
    function give(code) { set(code, 'sent'); send(code, true); }
    const mark = (from, to) => { for (const [code, state] of keys) if (from.includes(state)) keys.set(code, to); };
    const touch = () => mark(['held'], 'local');
    let buttons = 0;
    return {
      state: code => keys.get(code) || 'up',
      sent,
      down(e) {
        // The Korean and Hanja keys share the place of the right Alt and Ctrl, but they are not modifiers.
        const code = /^Han(?:gul|ja)Mode$/.test(e.key) ? null : codeOf(e);
        settle({ ...flags(e), ...(code && { [family(code)]: true }) });
        if (code) set(code, keys.get(code) === 'sent' || (e.repeat && keys.has(code)) ? keys.get(code) : 'local');
        else touch();
      },
      /* What the key was until now. alone: it can be a shortcut, because the others that are down are held too and none is its other side.
       * lone: nothing else happened, so it may go to the remote PC with tap(), together with the others that are held. */
      up(e) {
        let code = codeOf(e);
        if (code && !e.location && !keys.has(code) && keys.has(other(code))) code = other(code);
        const was = code ? lift(code) : 'up';
        settle(flags(e));
        const rest = [...keys];
        touch();
        return { code, was, alone: rest.every(([key, state]) => state === 'held' && family(key) !== family(code)),
          lone: was === 'held' && rest.every(([, state]) => state !== 'local') };
      },
      /* A second button only changes the buttons of a move. */
      pointer(e) {
        settle({ ...flags(e), Meta: true });
        if (e.type !== 'pointermove' || e.buttons !== buttons) touch();
        buttons = e.buttons;
      },
      hold(code) { set(code, 'held'); },
      /* The key of this event, after the ones that were held back. */
      press(code, e) {
        const again = keys.get(code) === 'sent';
        this.flush(e, ['held']); // not one that was used here
        if (again || keys.get(code) !== 'sent') give(code);
      },
      /* Something goes to the remote PC: the modifiers that this event proves go first. */
      flush(e, from = ['held', 'local']) {
        const on = flags(e), last = new Map([...keys.keys()].map(code => [family(code), code]));
        const busy = sent().map(family);
        for (const code of [...keys.keys()]) {
          if (on[family(code)] && last.get(family(code)) === code && from.includes(keys.get(code)) && !busy.includes(family(code))) give(code);
        }
      },
      /* One press on the remote PC, only for a key that up() called lone. */
      tap(code, e) { this.flush(e); send(code, true); send(code, false); },
      touch,
      forget: () => mark(['held', 'sent'], 'local'),
      reset: () => { keys.clear(); buttons = 0; },
    };
  }

  const api = { create, family };
  root.TD = root.TD || {};
  root.TD.modifierKeys = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof window !== 'undefined' ? window : globalThis);

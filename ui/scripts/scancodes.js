/* KeyboardEvent.code → Windows 하드웨어 스캔코드(Set 1) + extended 플래그.
 * 레이아웃과 무관한 물리 키 기준이라 원격 PC의 한글/영문 IME가 그대로 처리합니다.
 * - Lang1(한/영)  → VK_HANGUL 0x15 (scancode 0x72) · Lang2(한자) → VK_HANJA 0x19 (scancode 0x71)
 * - Pause         → VK_PAUSE 0x13 (scancode 0x45는 Num Lock과 같음)
 * - AltRight      → E0 38 (원격 한국어 레이아웃에서는 OS가 한/영으로 해석)
 * - ControlRight  → E0 1D (원격 레이아웃에서 한자 키로 해석될 수 있음) */
(function (root) {
  'use strict';
  const T = Object.create(null);
  const add = (code, sc, ext, vk) => { T[code] = { scancode: sc, extended: !!ext, virtualKey: vk == null ? null : vk }; };

  add('Escape', 0x01);
  ['Digit1', 'Digit2', 'Digit3', 'Digit4', 'Digit5', 'Digit6', 'Digit7', 'Digit8', 'Digit9', 'Digit0'].forEach((c, i) => add(c, 0x02 + i));
  add('Minus', 0x0c); add('Equal', 0x0d); add('Backspace', 0x0e); add('Tab', 0x0f);
  'QWERTYUIOP'.split('').forEach((k, i) => add('Key' + k, 0x10 + i));
  add('BracketLeft', 0x1a); add('BracketRight', 0x1b); add('Enter', 0x1c); add('ControlLeft', 0x1d);
  'ASDFGHJKL'.split('').forEach((k, i) => add('Key' + k, 0x1e + i));
  add('Semicolon', 0x27); add('Quote', 0x28); add('Backquote', 0x29); add('ShiftLeft', 0x2a); add('Backslash', 0x2b);
  'ZXCVBNM'.split('').forEach((k, i) => add('Key' + k, 0x2c + i));
  add('Comma', 0x33); add('Period', 0x34); add('Slash', 0x35); add('ShiftRight', 0x36);
  add('NumpadMultiply', 0x37); add('AltLeft', 0x38); add('Space', 0x39); add('CapsLock', 0x3a);
  for (let i = 1; i <= 10; i++) add('F' + i, 0x3a + i);
  add('NumLock', 0x45); add('ScrollLock', 0x46);
  add('Numpad7', 0x47); add('Numpad8', 0x48); add('Numpad9', 0x49); add('NumpadSubtract', 0x4a);
  add('Numpad4', 0x4b); add('Numpad5', 0x4c); add('Numpad6', 0x4d); add('NumpadAdd', 0x4e);
  add('Numpad1', 0x4f); add('Numpad2', 0x50); add('Numpad3', 0x51); add('Numpad0', 0x52); add('NumpadDecimal', 0x53);
  add('IntlBackslash', 0x56); add('F11', 0x57); add('F12', 0x58);
  add('IntlRo', 0x73); add('IntlYen', 0x7d);
  add('Lang1', 0x72, false, 0x15); // 한/영 (VK_HANGUL)
  add('Lang2', 0x71, false, 0x19); // 한자 (VK_HANJA)
  add('KanaMode', 0x70); add('Convert', 0x79); add('NonConvert', 0x7b);
  // Extended (E0 접두)
  add('NumpadEnter', 0x1c, true); add('ControlRight', 0x1d, true); add('NumpadDivide', 0x35, true);
  add('PrintScreen', 0x37, true); add('AltRight', 0x38, true);
  add('Pause', 0x45, false, 0x13); // Num Lock도 0x45라서 VK_PAUSE로 구분한다
  add('Home', 0x47, true); add('ArrowUp', 0x48, true); add('PageUp', 0x49, true);
  add('ArrowLeft', 0x4b, true); add('ArrowRight', 0x4d, true); add('End', 0x4f, true);
  add('ArrowDown', 0x50, true); add('PageDown', 0x51, true); add('Insert', 0x52, true); add('Delete', 0x53, true);
  add('MetaLeft', 0x5b, true); add('MetaRight', 0x5c, true); add('ContextMenu', 0x5d, true);
  add('AudioVolumeMute', 0x20, true); add('AudioVolumeDown', 0x2e, true); add('AudioVolumeUp', 0x30, true);
  add('MediaPlayPause', 0x22, true); add('MediaStop', 0x24, true); add('MediaTrackPrevious', 0x10, true); add('MediaTrackNext', 0x19, true);

  /** @returns {{scancode:number, extended:boolean, virtualKey:number|null} | null} */
  function fromCode(code) { return T[code] || null; }

  const api = { fromCode, table: T };
  root.TD = root.TD || {};
  root.TD.scancodes = api;
  if (typeof module !== 'undefined' && module.exports) module.exports = api;
})(typeof window !== 'undefined' ? window : globalThis);

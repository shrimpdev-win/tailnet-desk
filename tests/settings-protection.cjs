'use strict';
const test = require('./parts.cjs').parted(require('node:test'));
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const ROOT = path.resolve(__dirname, '..');

function readUi(rel) {
  return fs.readFileSync(path.join(ROOT, 'ui', rel), 'utf8');
}

function makeMockDom() {
  class Node {
    constructor(tag) {
      this.tagName = tag ? tag.toUpperCase() : '#text';
      this.childNodes = [];
      this.attributes = {};
      this.dataset = {};
      this.listeners = {};
      this.className = '';
      this.id = '';
      this.type = '';
      this.value = '';
      this.textContent = '';
      this.disabled = false;
      this.checked = false;
      this.hidden = false;
      this.parentNode = null;
    }
    appendChild(child) {
      child.parentNode = this;
      this.childNodes.push(child);
      return child;
    }
    replaceChildren(...items) {
      this.childNodes = [];
      for (const item of items) {
        if (item) this.appendChild(item);
      }
    }
    setAttribute(k, v) { this.attributes[k] = String(v); }
    getAttribute(k) { return this.attributes[k] ?? null; }
    addEventListener(ev, fn) {
      (this.listeners[ev] = this.listeners[ev] || []).push(fn);
    }
    dispatchEvent(ev) {
      for (const fn of this.listeners[ev.type] || []) fn(ev);
    }
    click() {
      if (this.disabled) return;
      this.dispatchEvent({ type: 'click', preventDefault() {} });
    }
    focus() {}
    select() {}
    querySelectorAll(pred) {
      const out = [];
      const walk = (n) => {
        for (const c of n.childNodes || []) {
          if (pred(c)) out.push(c);
          walk(c);
        }
      };
      walk(this);
      return out;
    }
  }

  return {
    Node,
    document: {
      createElement: (tag) => new Node(tag),
      createTextNode: (txt) => {
        const n = new Node(null);
        n.textContent = String(txt);
        return n;
      },
    },
  };
}

test('settings-access.js satisfies strict CSP hygiene (zero innerHTML, inline style, emoji)', () => {
  const src = readUi('scripts/settings-access.js');
  assert.equal(/\b(innerHTML|outerHTML|insertAdjacentHTML|document\.write)\b/.test(src), false);
  assert.equal(/\.style\b|setAttribute\(\s*['"]style['"]/.test(src), false);
  assert.equal(/[\u{1F300}-\u{1FAFF}\u{2600}-\u{27BF}]/u.test(src), false);
});

/* The v1.3 dictionaries by language, as ui/scripts/i18n/v13.js registers them. */
function loadDicts(files = ['v13.js']) {
  const ctx = { window: {}, globalThis: {} };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  const dicts = { ko: {}, en: {}, zh: {}, ja: {} };
  ctx.TD = {
    i18n: {
      LANGS: ['ko', 'en', 'zh', 'ja'],
      add(lang, map) {
        Object.assign(dicts[lang], map);
      },
    },
  };
  for (const file of files) vm.runInNewContext(readUi('scripts/i18n/' + file), ctx);
  return dicts;
}

test('the switch for remote access has one name in the Chinese texts about it', () => {
  const { zh } = loadDicts(fs.readdirSync(path.join(__dirname, '../ui/scripts/i18n')));
  const about = Object.entries(zh).filter(([ko]) => ko.includes('원격 허용'));
  assert.ok(about.length > 20, String(about.length));
  assert.deepEqual(about.filter(([, text]) => text.includes('远程访问')), []);
});

test('no text uses the old names of the settings lock', () => {
  // "Allow all" and "Auth method" also exist for sign-ins from other PCs: the page test below reads those of the lock.
  const old = /로컬 설정|로컬 인증|원격 중 (설정|잠금)|신뢰 기기만|신뢰 \+ OTP|설정 접근 보호|local (settings )?(auth|lock)|local settings|remote settings access|lock while remote|本地设置|远程.{0,3}设置访问|ローカル設定|ローカル認証/i;
  for (const [lang, dict] of Object.entries(loadDicts(fs.readdirSync(path.join(__dirname, '../ui/scripts/i18n'))))) {
    assert.deepEqual(Object.entries(dict).filter(([ko, text]) => old.test(text) || old.test(ko)), [], lang);
  }
});

test('all new settings protection i18n keys exist across ko, en, zh, ja', () => {
  const dicts = loadDicts();
  const requiredKeys = [
    '설정 잠금',
    '잠금 해제 방법',
    '원격 연결 중 설정 변경',
    '모든 PC',
    '신뢰한 PC만',
    '신뢰한 PC + OTP',
    '허용 안 함',
    '설정 잠금 해제',
    '관리자 권한으로 복구',
    '화면 일시정지 후 설정 열기',
    '설정 접근 권한이 변경되어 설정창을 닫았습니다',
    '설정 보호 관리자 복구',
    '설정을 지금 열 수 없음',
    '설정을 열어도 되는 상태인지 확인하지 못했습니다.',
    '안전을 위해 확인될 때까지 설정을 열지 않습니다. 잠시 후 다시 시도해 주세요.',
    '아직 확인하지 못했습니다 · 잠시 후 다시 시도하세요',
    '설정 보호 복구',
    '호스트 중지 후 초기화',
    '호스트를 중지하고 설정 보호를 초기화했습니다',
  ];
  for (const key of requiredKeys) {
    for (const lang of ['ko', 'en', 'zh', 'ja']) {
      assert.ok(dicts[lang][key], `missing i18n key "${key}" for lang=${lang}`);
    }
  }
});

test('renderProtectionControls enforces service-only local auth and OTP prerequisites', () => {
  const { Node, document } = makeMockDom();
  const ctx = { window: {}, globalThis: {}, document };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(readUi('scripts/settings-access.js'), ctx);

  const container = new Node('div');
  const changes = [];

  // In-app mode (localAuthSupported=false): local switch must be disabled, remote segment works.
  ctx.TD.settingsAccess.renderProtectionControls({
    container,
    state: {
      pinConfigured: true,
      totpConfigured: false,
      settingsAccess: {
        support: 'supported',
        localAuthSupported: false,
        policy: { revision: 2, remote: 'allowAll', local: 'off' },
        gate: { state: 'allowed' },
      },
    },
    actions: { onChangeProtection: (p) => changes.push(p) },
  });
  const localSwitch = container.querySelectorAll((n) => n.getAttribute('role') === 'switch')[0];
  assert.equal(localSwitch.disabled, true);
  assert.equal(localSwitch.className, 'switch', 'toggle must use standard .switch class');
  assert.equal(localSwitch.childNodes.length, 1, 'toggle must include .trk span');
  assert.equal(localSwitch.childNodes[0].className, 'trk', 'toggle child must be .trk');

  const otpRemoteBtn = container.querySelectorAll((n) => n.dataset.remoteSettingsAccess === 'trustedWithOtp')[0];
  assert.equal(otpRemoteBtn.disabled, true, 'TrustedWithOtp must be disabled when OTP is not configured');

  const trustedOnlyBtn = container.querySelectorAll((n) => n.dataset.remoteSettingsAccess === 'trustedOnly')[0];
  assert.equal(trustedOnlyBtn.disabled, false);
  trustedOnlyBtn.click();
  assert.equal(changes.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(changes[0])), {
    expectedRevision: 2,
    remote: 'trustedOnly',
    local: 'off',
    strengthensLocal: false,
    fromService: false,
  });

  // Service mode with PIN+OTP: toggling local auth ON requests strengthening proof.
  ctx.TD.settingsAccess.renderProtectionControls({
    container,
    state: {
      pinConfigured: true,
      totpConfigured: true,
      settingsAccess: {
        support: 'supported',
        localAuthSupported: true,
        policy: { revision: 3, remote: 'trustedWithOtp', local: 'off' },
        gate: { state: 'allowed' },
      },
    },
    actions: { onChangeProtection: (p) => changes.push(p) },
  });
  const svcSwitch = container.querySelectorAll((n) => n.getAttribute('role') === 'switch')[0];
  assert.equal(svcSwitch.disabled, false);
  svcSwitch.click();
  assert.equal(changes.length, 2);
  assert.deepEqual(JSON.parse(JSON.stringify(changes[1])), {
    expectedRevision: 3,
    remote: 'trustedWithOtp',
    local: 'pinAndTotp',
    strengthensLocal: true,
    turnsOn: true,
    fromService: true,
  });

  // Unsupported old service: hides controls completely (no fake UI gate).
  ctx.TD.settingsAccess.renderProtectionControls({
    container,
    state: {
      pinConfigured: true,
      totpConfigured: true,
      settingsAccess: { support: 'unsupported', gate: { state: 'unsupported' } },
    },
    actions: {},
  });
  assert.equal(container.childNodes.length, 0);
});

test('local auth cannot be turned on or strengthened while this PC is remotely controlled', () => {
  const { Node, document } = makeMockDom();
  const ctx = { document };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(readUi('scripts/settings-access.js'), ctx);
  const REASON = '원격 연결 중에는 켤 수 없습니다 · 이 PC에서 직접 켜세요';
  for (const lang of ['ko', 'en', 'zh', 'ja']) assert.ok(loadDicts()[lang][REASON], lang);
  const render = (local, remoteControlled) => {
    const container = new Node('div');
    const changes = [];
    ctx.TD.settingsAccess.renderProtectionControls({
      container,
      state: {
        pinConfigured: true,
        totpConfigured: true,
        remoteControlled,
        settingsAccess: { support: 'supported', localAuthSupported: true, policy: { revision: 1, remote: 'allowAll', local } },
      },
      actions: { onChangeProtection: (p) => changes.push(p) },
    });
    const find = (pred) => container.querySelectorAll(pred);
    return {
      changes,
      toggle: find((n) => n.getAttribute?.('role') === 'switch')[0],
      mode: (m) => find((n) => n.dataset?.localAuthMode === m)[0],
      explains: find((n) => n.textContent === REASON).length > 0,
    };
  };

  const off = render('off', true);
  off.toggle.click();
  assert.equal(off.toggle.disabled, true);
  assert.equal(off.changes.length, 0, 'no PIN, OTP or UAC may be asked for in vain');
  assert.equal(off.explains, true);
  assert.equal(render('off', false).toggle.disabled, false);
  assert.equal(render('off', false).explains, false);

  // Turning it off or keeping the same factors stays with the service's own gate.
  const on = render('pinOnly', true);
  assert.equal(on.toggle.disabled, false);
  assert.equal(on.mode('pinAndTotp').disabled, true);
  assert.equal(on.mode('pinAndTotp').getAttribute('data-tip'), REASON);
  assert.equal(render('pinAndTotp', true).mode('pinOnly').disabled, false);
});

/* Loads settings-access.js with a fake TD.dialog that records whether the dialog is still open. */
function loadGate() {
  const { document } = makeMockDom();
  const dialogs = [];
  const toasts = [];
  const ctx = {
    document,
    TD: {
      toast: (text, kind) => toasts.push({ text, kind }),
      dialog(opts) {
        const dlg = {
          opts,
          open: true,
          close(reason) {
            if (!dlg.open) return;
            dlg.open = false;
            opts.onClose?.(reason);
          },
          error: () => opts.body.querySelectorAll((n) => n.className === 'err-msg')[0],
          primary: () => opts.foot.querySelectorAll((n) => n.className.includes('primary'))[0],
        };
        dialogs.push(dlg);
        return dlg;
      },
    },
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(readUi('scripts/settings-access.js'), ctx);
  return { open: ctx.TD.settingsAccess.openGateDialog, dialogs, toasts };
}
const settle = () => new Promise((r) => setImmediate(r));

test('a failed pause keeps the gate dialog open with the reason, and a retry can succeed', async () => {
  const { open, dialogs } = loadGate();
  let fail = true;
  let opened = 0;
  open({
    access: { gate: { state: 'blockedByRemote', canPause: true } },
    onPause: async () => { if (fail) throw new Error('service unavailable'); },
    onPaused: async () => { opened += 1; },
  });
  const dlg = dialogs[0];
  dlg.primary().click();
  await settle();
  assert.equal(dlg.open, true, 'a failure must not close the dialog');
  assert.equal(dlg.error().hidden, false);
  assert.match(dlg.error().textContent, /service unavailable/);
  assert.equal(dlg.primary().disabled, false, 'the button must be usable again');
  assert.equal(opened, 0);

  fail = false;
  dlg.primary().click();
  await settle();
  assert.equal(dlg.open, false);
  assert.equal(opened, 1);
});

test('closing the gate dialog while the pause is pending never opens settings', async () => {
  for (const outcome of ['resolve', 'reject']) {
    const { open, dialogs, toasts } = loadGate();
    let finish;
    let opened = 0;
    open({
      access: { gate: { state: 'blockedByRemote', canPause: true } },
      onPause: () => new Promise((resolve, reject) => {
        finish = () => (outcome === 'resolve' ? resolve() : reject(new Error('late failure')));
      }),
      onPaused: async () => { opened += 1; },
    });
    dialogs[0].primary().click();
    dialogs[0].close('close');
    finish();
    await settle();
    assert.equal(opened, 0, outcome);
    assert.equal(toasts.length, outcome === 'reject' ? 1 : 0, 'a late failure is still reported');
  }
});

test('an unavailable or unknown gate explains itself and retries instead of failing silently', async () => {
  const { open, dialogs } = loadGate();
  let next = { gate: { state: 'unavailable' } };
  const received = [];
  open({
    access: { gate: { state: 'unavailable' } },
    onRetry: async () => next,
    onAccess: (access) => received.push(access.gate.state),
  });
  const dlg = dialogs[0];
  assert.ok(dlg, 'unavailable must show a dialog');
  dlg.primary().click();
  await settle();
  assert.equal(dlg.open, true, 'still unavailable: stay open');
  assert.equal(dlg.error().hidden, false);
  assert.deepEqual(received, []);

  next = { gate: { state: 'allowed' } };
  dlg.primary().click();
  await settle();
  assert.equal(dlg.open, false);
  assert.deepEqual(received, ['allowed']);

  // No answer at all and an unknown answer are not "open" either, and a retry that still gets one stays closed.
  for (const access of [null, undefined, {}, { gate: null }, { gate: {} }, { gate: { state: 'someFutureState' } }]) {
    const label = JSON.stringify(access);
    assert.ok(open({ access, onRetry: async () => access, onAccess: () => received.push(label) }), label);
    const last = dialogs.at(-1);
    last.primary().click();
    await settle();
    assert.equal(last.open, true, label);
    assert.equal(last.error().hidden, false, label);
  }
  assert.deepEqual(received, ['allowed']);
  assert.equal(open({ access: { gate: { state: 'allowed' } } }), null);
  assert.equal(open({ access: { gate: { state: 'unsupported' } } }), null);
});

test('openGateDialog renders blocked-by-remote pause flow and clears unlock inputs on close', async () => {
  const { document } = makeMockDom();
  let lastDialogOpts = null;
  const ctx = {
    window: {},
    globalThis: {},
    document,
    TD: {
      dialog(opts) {
        lastDialogOpts = opts;
        return {
          close() {
            if (typeof opts.onClose === 'function') opts.onClose();
          },
        };
      },
    },
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(readUi('scripts/settings-access.js'), ctx);

  let paused = false;
  ctx.TD.settingsAccess.openGateDialog({
    access: { gate: { state: 'blockedByRemote', canPause: true } },
    onPause: async () => { paused = true; },
  });
  const pauseBtn = lastDialogOpts.foot.querySelectorAll((n) => n.tagName === 'BUTTON' && n.className.includes('primary'))[0];
  assert.ok(pauseBtn);
  pauseBtn.click();
  await Promise.resolve();
  assert.equal(paused, true);

  // Verify PIN/OTP inputs are wiped on dialog close.
  const dlg = ctx.TD.settingsAccess.openGateDialog({
    access: {
      hostUnix: 1700000000,
      gate: { state: 'authenticationRequired', pin: true, totp: true, remoteSession: false },
    },
    onUnlock: async () => {},
    onRecover: async () => {},
  });
  const pinInput = lastDialogOpts.body.querySelectorAll((n) => n.id === 'sp-pin-input')[0];
  const otpInput = lastDialogOpts.body.querySelectorAll((n) => n.id === 'sp-otp-input')[0];
  assert.ok(lastDialogOpts.body.className.split(/\s+/).includes('dlg-b'), 'modal body must include .dlg-b padding class');
  assert.ok(pinInput.className.split(/\s+/).includes('auth-inp'), 'PIN input must use .auth-inp');
  assert.ok(otpInput.className.split(/\s+/).includes('auth-inp'), 'OTP input must use .auth-inp');
  assert.ok(otpInput.className.split(/\s+/).includes('auth-otp-inp'), 'OTP input must use .auth-otp-inp');
  pinInput.value = '849271';
  otpInput.value = '123456';
  dlg.close();
  assert.equal(pinInput.value, '');
  assert.equal(otpInput.value, '');
});

test('OTP error hint displays live host clock via fetchHostUnix or monotonic fallback without 1s polling', async () => {
  const { document } = makeMockDom();
  let lastDialogOpts = null;
  let fakeNowMs = 10_000;
  const ctx = {
    window: {},
    globalThis: {},
    document,
    performance: { now: () => fakeNowMs },
    TD: {
      dialog(opts) {
        lastDialogOpts = opts;
        return { close() {} };
      },
    },
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(readUi('scripts/settings-access.js'), ctx);

  // Case 1: monotonic fallback advances the captured hostUnix even without fetchHostUnix.
  const baseUnix = 1_700_000_000;
  ctx.TD.settingsAccess.openVerifyDialog({
    requirePin: false,
    requireTotp: true,
    hostUnix: baseUnix,
    onSubmit: async () => { throw new Error('invalid otp'); },
  });
  const otp1 = lastDialogOpts.body.querySelectorAll((n) => n.id === 'sp-otp-input')[0];
  const btn1 = lastDialogOpts.foot.querySelectorAll((n) => n.className.includes('primary'))[0];
  const clock1 = lastDialogOpts.body.querySelectorAll((n) => n.className === 'sp-clock-hint')[0];
  fakeNowMs += 125_000; // +125s later while dialog stayed open
  otp1.value = '123456';
  btn1.click();
  await new Promise((r) => setImmediate(r));
  const dExpected1 = new Date((baseUnix + 125) * 1000);
  const hhmmss1 = [dExpected1.getHours(), dExpected1.getMinutes(), dExpected1.getSeconds()]
    .map((v) => String(v).padStart(2, '0')).join(':');
  assert.equal(clock1.hidden, false);
  assert.ok(clock1.textContent.includes(hhmmss1), `expected monotonic clock ${hhmmss1}, got: ${clock1.textContent}`);

  // Case 2: fetchHostUnix refreshes authoritative host clock on OTP failure (even if initial snapshot was 10min stale).
  const freshUnix = baseUnix + 600;
  let fetchCalls = 0;
  ctx.TD.settingsAccess.openVerifyDialog({
    requirePin: false,
    requireTotp: true,
    hostUnix: baseUnix,
    fetchHostUnix: async () => { fetchCalls += 1; return freshUnix; },
    onSubmit: async () => { throw new Error('invalid otp'); },
  });
  const otp2 = lastDialogOpts.body.querySelectorAll((n) => n.id === 'sp-otp-input')[0];
  const btn2 = lastDialogOpts.foot.querySelectorAll((n) => n.className.includes('primary'))[0];
  const clock2 = lastDialogOpts.body.querySelectorAll((n) => n.className === 'sp-clock-hint')[0];
  otp2.value = '654321';
  btn2.click();
  await new Promise((r) => setImmediate(r));
  const dExpected2 = new Date(freshUnix * 1000);
  const hhmmss2 = [dExpected2.getHours(), dExpected2.getMinutes(), dExpected2.getSeconds()]
    .map((v) => String(v).padStart(2, '0')).join(':');
  assert.equal(fetchCalls, 1);
  assert.equal(clock2.hidden, false);
  assert.ok(clock2.textContent.includes(hhmmss2), `expected fresh clock ${hhmmss2}, got: ${clock2.textContent}`);
});

/* ---------- Recovery wording: service (elevated helper) vs in-app (no elevation) ---------- */

// Claims that only hold for the service: elevation and pre-login access.
const SERVICE_ONLY = {
  ko: /UAC|관리자|로그인 전|로그인하지 않은/,
  en: /UAC|Admin|elevat|pre-?login|before (anyone )?sign/i,
  zh: /UAC|管理员|登录前|无人登录/,
  ja: /UAC|管理者|(ログイン|サインイン)前|サインインしていな/,
};
const HOST_STOPS = { ko: /호스트.*중지/, en: /host.*stop|stop.*host/i, zh: /停止主机|主机将停止/, ja: /ホスト.*停止/ };

const textsOf = (opts) => [opts.title, ...[opts.body, opts.foot].flatMap((root) => root
  .querySelectorAll((n) => n.textContent || n.getAttribute?.('data-tip'))
  .flatMap((n) => [n.textContent, n.getAttribute('data-tip')]))].filter(Boolean);

test('recovery dialog describes elevation only in service mode, in all four languages', () => {
  const dicts = loadDicts();
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const t = (key) => {
      if (key === '취소') return key; // shared word, translated in another dictionary file
      assert.ok(dicts[lang][key], `missing i18n key "${key}" for lang=${lang}`);
      return dicts[lang][key];
    };
    const render = (localAuthSupported) => {
      const { open, dialogs } = loadGate();
      open({ access: { localAuthSupported, gate: { state: 'recoveryRequired' } }, t, onRecover: async () => {} });
      return textsOf(dialogs[0].opts);
    };

    const service = render(true);
    for (const key of [
      '설정 보호 관리자 복구',
      'Windows 관리자 권한(UAC)으로 설정 보호를 기본값(설정 잠금 꺼짐 · 원격 연결 중 설정 변경은 모든 PC)으로 되돌립니다.',
      '안전하게 초기화하기 위해 원격 허용과 로그인 전 접속이 함께 꺼지며, 일반 화면·언어 설정은 그대로 유지됩니다. 원격 세션이 모두 종료된 상태에서만 실행할 수 있습니다.',
      '관리자 권한으로 복구',
    ]) assert.ok(service.includes(dicts[lang][key]), `${lang}: service wording must stay: ${key}`);

    // The in-app backend may send false or leave the field out.
    for (const flag of [false, undefined]) {
      const inApp = render(flag);
      assert.ok(inApp.includes(dicts[lang]['호스트 중지 후 초기화']), lang);
      assert.match(inApp.join('\n'), HOST_STOPS[lang], lang);
      for (const text of inApp) assert.doesNotMatch(text, SERVICE_ONLY[lang], `${lang}: in-app recovery must not claim this`);
    }
  }
});

test('recovery is blocked with the reason while a remote PC is connected, before anything is asked', () => {
  for (const [localAuthSupported, reason] of [
    [true, '원격 연결을 모두 끊은 뒤 관리자 권한으로 복구할 수 있습니다'],
    [false, '원격 연결을 모두 끊은 뒤 설정 보호를 복구할 수 있습니다'],
  ]) {
    let remote = true;
    let asked = 0;
    const openWith = () => {
      const { open, dialogs } = loadGate();
      open({
        access: { localAuthSupported, gate: { state: 'recoveryRequired' } },
        remoteConnected: () => remote,
        onRecover: async () => { asked += 1; },
      });
      const confirm = dialogs[0].opts.foot.querySelectorAll((n) => n.className?.includes('danger'))[0];
      return { confirm, error: dialogs[0].error() };
    };
    const connected = openWith();
    assert.equal(connected.confirm.disabled, true);
    assert.equal(connected.error.hidden, false);
    assert.equal(connected.error.textContent, reason);
    connected.confirm.click();

    // A PC that connects while the dialog is open is caught on the click.
    remote = false;
    const late = openWith();
    assert.equal(late.confirm.disabled, false);
    assert.equal(late.error.hidden, true);
    remote = true;
    late.confirm.click();
    assert.equal(late.confirm.disabled, true);
    assert.equal(late.error.textContent, reason);
    assert.equal(asked, 0);

    remote = false;
    openWith().confirm.click();
    assert.equal(asked, 1);
  }
});

test('the unlock dialog labels its recovery button for the mode that will run it', () => {
  const recoveryButton = (localAuthSupported, remoteSession) => {
    const { open, dialogs } = loadGate();
    open({
      access: { localAuthSupported, gate: { state: 'authenticationRequired', pin: true, remoteSession } },
      onUnlock: async () => {},
      onRecover: async () => {},
    });
    const btn = dialogs[0].opts.foot.querySelectorAll((n) => n.tagName === 'BUTTON' && n.className.includes('ghost sm'))[0];
    return { btn, dialogs };
  };
  const service = recoveryButton(true, false);
  assert.equal(service.btn.textContent, '관리자 복구');
  assert.match(service.btn.getAttribute('data-tip'), /관리자 권한\(UAC\)/);

  for (const remote of [false, true]) {
    const { btn } = recoveryButton(false, remote);
    assert.equal(btn.textContent, '설정 보호 복구');
    assert.equal(btn.disabled, remote);
    assert.doesNotMatch(btn.getAttribute('data-tip'), SERVICE_ONLY.ko);
  }

  // The button leads to the dialog of the same mode.
  const inApp = recoveryButton(false, false);
  inApp.btn.click();
  assert.equal(inApp.dialogs.at(-1).opts.title, '설정 보호 복구');
});

/* ---------- Real launcher in Chromium, on the mock backend ---------- */

const { until, becomes } = require('./browser-support.cjs');
/* One browser for all cases: its start takes longer than the page. Each case has a context of its own, so nothing is shared. */
let shared = null;
require('node:test').after(() => shared?.close());
async function withLauncher(params, run, lang = 'ko', init = null, clock = false) {
  const { origin, launch, context } = require('./browser-support.cjs');
  if (!shared?.isConnected()) shared = await launch();
  const errors = [];
  const ctx = await context(shared, errors);
  try {
    const page = await ctx.newPage();
    if (init) await page.addInitScript(init);
    if (clock) await page.clock.install();
    await page.goto(origin + '/index.html?mock=1&lang=' + lang + params);
    await page.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    await run(page);
    assert.deepEqual(errors, []);
  } finally { await ctx.close(); }
}

const setPolicy = (page, remote) => page.evaluate(async (r) => TD.mock.invoke('set_settings_protection',
  { fromService: (await TD.mock.invoke('get_settings_access')).localAuthSupported === true, expectedRevision: 0, remote: r, local: 'off' }), remote);

test('the completion toast mentions administrator rights only when the service ran the recovery', async () => {
  const SERVICE = '관리자 권한으로 설정 보호를 초기화했습니다';
  const IN_APP = '호스트를 중지하고 설정 보호를 초기화했습니다';
  for (const [params, confirm, expected, stopped] of [
    ['', '관리자 권한으로 복구', SERVICE],
    ['&noservice=1', '호스트 중지 후 초기화', IN_APP],
    // The service ran when the window opened and is gone at the confirmation, so the app itself does it.
    ['', '관리자 권한으로 복구', IN_APP, true],
  ]) {
    await withLauncher(params, async (page) => {
      await setPolicy(page, 'trustedOnly');
      await page.evaluate((stopped) => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          const res = await invoke(cmd, args);
          if (stopped && cmd === 'recover_settings_protection') delete res.access.localAuthSupported; // the backend leaves out what is false
          return cmd === 'get_settings_access' ? { ...res, gate: { state: 'recoveryRequired' } } : res;
        };
      }, stopped);
      // The preview leaves it out as well.
      const access = await page.evaluate(async () => { const { access } = await TD.ipc.getSettingsProtection(); return ['localAuthSupported', 'leaseActive'].filter((key) => key in access); });
      assert.deepEqual(access, params ? [] : ['localAuthSupported']);
      await page.locator('#settings-btn').click();
      await page.locator('.sp-gate-dlg').getByRole('button', { name: confirm, exact: true }).click();
      await page.locator('#settings-panel').waitFor();
      const toasts = await page.locator('.toasts .toast-message').allTextContents();
      assert.ok(toasts.includes(expected), `expected "${expected}", got: ${toasts.join(' | ')}`);
      assert.ok(!toasts.includes(expected === SERVICE ? IN_APP : SERVICE), toasts.join(' | '));
    });
  }
});

/* The recovery is done, but the service could read the PIN again and kept it. That is no failure, and the way to delete it is there. */
test('a recovery that kept the working PIN says so until it is closed, and can delete the PIN', async () => {
  const notice = (page) => page.locator('.sp-gate-dlg', { has: page.locator('.sp-gate-msg', { hasText: 'PIN' }) }).filter({ hasNot: page.locator('#sp-recover-clear') });
  const recovery = (page) => page.locator('.sp-gate-dlg', { has: page.locator('#sp-recover-clear') });
  const state = (page) => page.evaluate(async () => { const { host } = await TD.ipc.getAppState(); return [host.unattendedPinConfigured, host.enabled, TD.mock.recovered.join()]; });
  for (const lang of LANGUAGES) await withLauncher('&pin=1&recoverpin=works', async (page) => {
    const say = (text) => page.evaluate((text) => TD.t(text), text);
    await setPolicy(page, 'trustedOnly');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      let locked = true;
      TD.mock.recovered = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'recover_settings_protection') { TD.mock.recovered.push(args.clearCredentials); if (window.refuse) throw '[td:settings.activeSession] x'; locked = false; }
        const res = await invoke(cmd, args);
        return cmd === 'get_settings_access' && locked ? { ...res, gate: { state: 'recoveryRequired' } } : res;
      };
    });
    await page.locator('#settings-btn').click();
    await recovery(page).waitFor();
    assert.equal(await page.locator('#sp-recover-clear').isChecked(), false, 'opened in the normal way nothing is ticked');
    await page.locator('#sp-recover-clear').check();
    await recovery(page).locator('.btn.danger').click();
    await notice(page).waitFor();
    await recovery(page).waitFor({ state: 'detached' });
    assert.equal(await notice(page).locator('.sp-gate-msg').innerText(), await page.evaluate(() => TD.t(TD.i18n.CODES['settings.recoveryPinWorks'])));
    if (lang !== 'ko') assert.doesNotMatch(await notice(page).innerText(), /[가-힣]/);
    // No error look, and what the settings show is what the recovery left.
    assert.deepEqual(await page.locator('.err-msg:visible, .toasts .toast.err').evaluateAll((all) => all.map((el) => el.outerHTML)), []);
    assert.equal(await page.locator('#settings-panel').count(), 1);
    assert.deepEqual(await state(page), [true, false, 'true']);
    assert.equal(await page.evaluate(async () => (await TD.ipc.getSettingsAccess()).gate.state), 'allowed');
    for (const [width, height] of [[720, 440], [360, 560]]) {
      await page.setViewportSize({ width, height });
      assert.deepEqual(await page.evaluate(() => [...document.querySelectorAll('.sp-gate-dlg, .sp-gate-dlg *')].filter((el) => el.checkVisibility() && (el.scrollWidth > el.clientWidth + 1 && el.clientWidth || el.getBoundingClientRect().right > innerWidth)).map((el) => el.className)), [], lang + width);
      if (process.env.TND_REC_SHOTS) await page.screenshot({ path: process.env.TND_REC_SHOTS + '-' + lang + '-' + width + '.png' });
    }
    await page.setViewportSize({ width: 960, height: 640 });
    // The button only opens the window, with the tick set. Cancelled or refused, nothing is deleted and the notice stays.
    const remove = notice(page).getByRole('button', { name: await say('PIN과 OTP 삭제…'), exact: true });
    await remove.click();
    await recovery(page).waitFor();
    assert.equal(await page.locator('#sp-recover-clear').isChecked(), true);
    await recovery(page).locator('.btn.ghost').click();
    await recovery(page).waitFor({ state: 'detached' });
    assert.equal(await notice(page).isVisible(), true);
    assert.deepEqual(await state(page), [true, false, 'true']);
    await remove.click();
    await page.evaluate(() => { window.refuse = true; });
    await recovery(page).locator('.btn.danger').click();
    await recovery(page).locator('.err-msg:not([hidden])').waitFor();
    await recovery(page).locator('.btn.ghost').click();
    assert.equal(await notice(page).isVisible(), true);
    await page.evaluate(() => { window.refuse = false; });
    // Confirmed, it goes through as every other recovery.
    await remove.click();
    await recovery(page).locator('.btn.danger').click();
    await page.locator('.toasts .toast.ok .toast-message', { hasText: await say('관리자 권한으로 설정 보호를 초기화했습니다') }).waitFor();
    await page.waitForFunction(() => !document.querySelector('.sp-gate-dlg'));
    assert.equal(await page.locator('#settings-panel').count(), 1);
    assert.deepEqual(await state(page), [false, false, 'true,true,true']);
    assert.deepEqual(await missingText(page), [], lang);
  }, lang);
  // The window was closed while the recovery ran: its result is told all the same. The notice goes only when it is closed.
  await withLauncher('&pin=1&recoverpin=works', async (page) => {
    await setPolicy(page, 'trustedOnly');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      let locked = true;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'recover_settings_protection') { await new Promise((done) => { window.go = done; }); locked = false; }
        const res = await invoke(cmd, args);
        return cmd === 'get_settings_access' && locked ? { ...res, gate: { state: 'recoveryRequired' } } : res;
      };
    });
    await page.locator('#settings-btn').click();
    await page.locator('#sp-recover-clear').check();
    await recovery(page).locator('.btn.danger').click();
    await page.waitForFunction(() => window.go);
    await recovery(page).locator('.btn.ghost').click();
    await recovery(page).waitFor({ state: 'detached' });
    await page.evaluate(() => go());
    await notice(page).waitFor();
    assert.equal(await page.locator('#settings-panel').count(), 0);
    await notice(page).getByRole('button', { name: '닫기', exact: true }).last().click();
    await notice(page).waitFor({ state: 'detached' });
  }, 'ko');
});

test('the recovery window speaks of a PIN that cannot be read, and fits in every language', async () => {
  for (const params of ['', '&noservice=1']) for (const lang of LANGUAGES) await withLauncher(params, async (page) => {
    await setPolicy(page, 'trustedOnly');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        const res = await invoke(cmd, args);
        return cmd === 'get_settings_access' ? { ...res, gate: { state: 'recoveryRequired' } } : res;
      };
    });
    await page.locator('#settings-btn').click();
    const box = page.locator('.sp-gate-dlg #sp-recover-clear');
    await box.waitFor();
    assert.equal(await box.isChecked(), false);
    assert.equal(await page.locator('#sp-recover-unreadable').count(), params ? 0 : 1, `${lang} ${params}`);
    if (!params) assert.ok((await page.locator('#sp-recover-unreadable').innerText()).includes('PIN'));
    for (const [width, height] of [[720, 440], [360, 640]]) {
      await page.setViewportSize({ width, height });
      const outside = await page.evaluate(() => {
        const win = document.querySelector('.sp-gate-dlg'), r = win.getBoundingClientRect(), bad = [];
        if (r.left < 0 || r.top < 0 || r.right > innerWidth || r.bottom > innerHeight) bad.push('window');
        for (const el of win.querySelectorAll('.sp-recover-check, .sp-recover-check span, .sp-note, .dlg-f button')) {
          const b = el.getBoundingClientRect();
          if (b.left < r.left || b.right > r.right || el.scrollWidth > el.clientWidth + 1 && el.clientWidth) bad.push(el.className || el.textContent);
        }
        const foot = win.querySelector('.dlg-f').getBoundingClientRect(), body = win.querySelector('.dlg-b');
        if (foot.bottom > r.bottom + 1 || body.scrollHeight > body.clientHeight + 1 && !/auto|scroll/.test(getComputedStyle(body).overflowY)) bad.push('height');
        return bad;
      });
      assert.deepEqual(outside, [], `${lang} ${params} ${width}`);
    }
    assert.deepEqual(await missingText(page), []);
  }, lang);
});

/* P2-1: host-state-changed and the command response describe the same change and may arrive in either order.
   A response without settingsAccess (an older backend) must not remove the settings protection rows. */
test('turning remote access off or changing the PIN keeps .sp-remote-seg in either event/response order', async () => {
  const actions = {
    set_host_enabled: (page) => page.locator('#sw-host').click(),
    set_unattended_pin: async (page) => {
      await page.getByRole('button', { name: '무인 PIN 변경' }).click();
      const pins = page.locator('.field.pin');
      await pins.nth(0).fill('849271');
      await pins.nth(1).fill('849271');
      await page.getByRole('button', { name: '저장', exact: true }).click();
    },
  };
  for (const [command, act] of Object.entries(actions)) {
    for (const eventFirst of [true, false]) {
      for (const withAccess of [true, false]) {
        const label = `${command}, ${eventFirst ? 'event' : 'response'} first, settingsAccess ${withAccess ? 'in' : 'missing from'} the response`;
        await withLauncher('&noservice=1&pin=1', async (page) => {
          await setPolicy(page, 'trustedOnly');
          await page.locator('#settings-btn').click();
          await page.locator('#tab-host').click();
          await page.locator('.sp-remote-seg').waitFor();
          await page.evaluate(([cmd, access]) => {
            const invoke = TD.mock.invoke;
            // lock_settings with local auth off changes nothing and emits the full host state.
            window.emitHostState = () => invoke('lock_settings');
            window.held = null;
            TD.mock.invoke = async (name, args) => {
              const res = await invoke(name, args);
              if (name !== cmd) return res;
              if (!access) delete res.settingsAccess;
              await new Promise((resolve) => { window.held = resolve; });
              return res;
            };
          }, [command, withAccess]);

          const settled = async (step) => {
            await page.waitForTimeout(80);
            const seg = page.locator('.sp-remote-seg');
            assert.equal(await seg.count(), 1, `${label}: the segment is gone after the ${step}`);
            assert.equal(await seg.locator('[aria-pressed="true"]').getAttribute('data-remote-settings-access'),
              'trustedOnly', `${label}: wrong policy after the ${step}`);
          };
          const event = async () => { await page.evaluate(() => emitHostState()); await settled('event'); };
          const response = async () => { await page.evaluate(() => held()); await settled('response'); };

          await act(page);
          await page.waitForFunction(() => held);
          if (eventFirst) { await event(); await response(); } else { await response(); await event(); }
          if (command === 'set_host_enabled') {
            assert.equal(await page.locator('#sw-host').getAttribute('aria-checked'), 'false', label);
          }
        });
      }
    }
  }
});

test('.sp-remote-seg grows when its options wrap instead of clipping at the 28px track', async () => {
  await withLauncher('&noservice=1', async (page) => {
    await page.locator('#settings-btn').click();
    await page.locator('#tab-host').click();
    const seg = page.locator('.sp-remote-seg');
    await seg.waitFor();
    const measure = () => seg.evaluate((el) => {
      const box = el.getBoundingClientRect();
      const rows = [...el.children].map((b) => b.getBoundingClientRect());
      return { minHeight: getComputedStyle(el).minHeight, height: box.height,
        lines: new Set(rows.map((r) => Math.round(r.top))).size,
        contained: rows.every((r) => r.top >= box.top && r.bottom <= box.bottom) };
    });
    const wide = await measure();
    assert.equal(wide.minHeight, '28px');
    assert.ok(wide.height >= 28);
    await seg.evaluate((el) => { el.parentElement.style.width = '170px'; el.style.width = '170px'; });
    const narrow = await measure();
    assert.ok(narrow.lines > 1, 'the options must wrap for this check to mean anything');
    assert.ok(narrow.height > 40 && narrow.contained, JSON.stringify(narrow));
  });
});

/* P2-1: only an omitted field from the same backend keeps the known value. */
test('keepSettingsAccess keeps the old value only for an omitted field from the same backend', async () => {
  await withLauncher('', async (page) => {
    const result = await page.evaluate(() => {
      const keep = TD.settings.keepSettingsAccess;
      const access = (localAuthSupported, state = 'allowed') => ({ settingsAccess: { localAuthSupported, gate: { state } } });
      const system = { runningAsSystem: true }, user = { runningAsSystem: false };
      const kept = (next, prev, service) => keep(next, prev, service).settingsAccess === prev.settingsAccess;
      const fresh = access(true);
      return {
        sameService: kept({ enabled: false }, access(true), system),
        sameInApp: [kept({}, access(false), user), kept({}, access(undefined), null), kept({ settingsAccess: undefined }, access(false), null)],
        oldService: kept({}, access(false, 'unsupported'), system),
        // Pre-login access is an option of the service, not another backend.
        preLoginToggled: kept({ preLoginAccessEnabled: true }, { ...access(true), preLoginAccessEnabled: false }, system),
        serviceToInApp: [keep({}, access(true), user).settingsAccess, keep({}, access(true), null).settingsAccess],
        inAppToService: keep({}, access(false), system).settingsAccess,
        // The state says who answered, also when the status could not be read.
        appToServiceWithoutStatus: keep({ state: 's7' }, access(false), user).settingsAccess,
        explicitNull: [keep({ settingsAccess: null }, access(true), system).settingsAccess, keep({ settingsAccess: null }, access(false), null).settingsAccess],
        freshWins: keep(fresh, access(true), system) === fresh,
      };
    });
    assert.deepEqual(result, {
      sameService: true, sameInApp: [true, true, true], oldService: true, preLoginToggled: true,
      serviceToInApp: [null, null], inAppToService: null, appToServiceWithoutStatus: null, explicitNull: [null, null], freshWins: true,
    });
  });
});

test('a service that stops while settings open drops its settingsAccess, and reopening asks the new backend', async () => {
  await withLauncher('', async (page) => {
    await setPolicy(page, 'trustedOnly');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.asked = 0;
      TD.mock.invoke = async (cmd, args) => {
        const res = await invoke(cmd, args);
        if (cmd === 'get_settings_access') window.asked += 1;
        if (cmd === 'get_service_status') return { ...res, runningAsSystem: false, serviceRuns: false };
        if (cmd === 'get_app_state') {
          const { settingsAccess, ...host } = res.host;
          return { ...res, host: { ...host, state: 'a1' }, service: { ...res.service, runningAsSystem: false, serviceRuns: false } };
        }
        return res;
      };
    });
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
    await page.locator('#tab-host').click();
    await page.waitForFunction(() => !document.querySelector('.sp-remote-seg [aria-pressed="true"][data-remote-settings-access="trustedOnly"]'));
    const before = await page.evaluate(() => asked);
    await page.evaluate(() => TD.settings.close());
    await page.locator('#settings-panel').waitFor({ state: 'detached' });
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
    assert.equal(await page.evaluate(() => asked), before + 1, 'an unknown gate must be read before the sheet opens');
  });
});

test('consecutive responses without settingsAccess after a backend switch keep null, and reopening asks the new backend', async () => {
  await withLauncher('&pin=1', async (page) => {
    await setPolicy(page, 'trustedOnly');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.asked = 0;
      window.omitted = 0;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_host_enabled') args = { ...args, state: (await invoke('get_app_state')).host.state }; // the name that the preview has for it
        const res = await invoke(cmd, args);
        if (cmd === 'get_settings_access') window.asked += 1;
        if (cmd === 'get_service_status') return { ...res, runningAsSystem: false, serviceRuns: false };
        if (cmd === 'get_app_state') {
          const { settingsAccess, ...host } = res.host;
          return { ...res, host: { ...host, state: 'a1' }, service: { ...res.service, runningAsSystem: false, serviceRuns: false } };
        }
        if (cmd === 'set_host_enabled') { delete res.settingsAccess; window.omitted += 1; }
        return res;
      };
      // The first omitted response clears the value; the following ones must keep it null.
      const keep = TD.settings.keepSettingsAccess;
      const chain = [keep({}, { settingsAccess: { localAuthSupported: true, gate: { state: 'allowed' } } }, null)];
      chain.push(keep({ enabled: false }, chain[0], null), keep({ settingsAccess: undefined }, chain[0], null));
      window.chain = chain.map((host) => host.settingsAccess);
      window.neverKnown = 'settingsAccess' in keep({}, {}, null);
    });
    assert.deepEqual(await page.evaluate(() => chain), [null, null, null]);
    assert.equal(await page.evaluate(() => neverKnown), false, 'a host that never had the field must not gain it');

    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
    await page.locator('#tab-host').click();
    await page.waitForFunction(() => !document.querySelector('.sp-remote-seg [aria-pressed="true"][data-remote-settings-access="trustedOnly"]'));
    for (const [count, checked] of [[1, 'false'], [2, 'true']]) {
      await page.locator('#sw-host').click();
      await page.waitForFunction(([n, on]) => omitted === n
        && document.querySelector('#sw-host')?.getAttribute('aria-checked') === on, [count, checked]);
    }
    const before = await page.evaluate(() => asked);
    await page.evaluate(() => TD.settings.close());
    await page.locator('#settings-panel').waitFor({ state: 'detached' });
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
    assert.equal(await page.evaluate(() => asked), before + 1, 'the unknown gate must survive repeated omitted responses');
  });
});

/* P2-6: both modes share these error codes, so the text must hold without elevation. */
test('in-app recovery errors never mention administrator rights, in all four languages', async () => {
  const dicts = loadDicts();
  const ERRORS = {
    'settings.activeSession': '원격 연결을 모두 끊은 뒤 설정 보호를 복구하세요',
    'settings.recoveryRequired': '설정 보호 저장소를 읽을 수 없습니다 · 설정 보호를 복구하세요',
    'owner.cancelled': '본인 확인을 취소했습니다',
    'owner.failed': '본인 확인에 실패했습니다 · 다시 시도하세요',
    'owner.locked': 'Windows 계정이 잠겨 본인 확인을 할 수 없습니다 · 잠시 후 다시 시도하세요',
    'owner.unavailable': '본인 확인 창을 열지 못했습니다 · 다시 시도하세요',
  };
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    await withLauncher('&noservice=1', async (page) => {
      await setPolicy(page, 'trustedOnly');
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'recover_settings_protection') window.ownerMessage = args.ownerMessage;
          if (cmd === 'recover_settings_protection') throw '[td:' + window.failWith + '] recovery refused';
          const res = await invoke(cmd, args);
          return cmd === 'get_settings_access' ? { ...res, gate: { state: 'recoveryRequired' } } : res;
        };
      });
      await page.locator('#settings-btn').click();
      const dialog = page.locator('.sp-gate-dlg');
      for (const [code, key] of Object.entries(ERRORS)) {
        await page.evaluate((c) => { window.failWith = c; }, code);
        await dialog.locator('.btn.danger').click();
        const message = dialog.locator('.err-msg:not([hidden])');
        await message.waitFor();
        const text = await message.textContent();
        assert.equal(text, dicts[lang][key], lang + ' ' + code);
        assert.equal(await page.evaluate(() => window.ownerMessage),
          dicts[lang]['설정 보호를 초기화하려면 본인 확인이 필요합니다.'], lang + ' identity check wording');
        assert.doesNotMatch(text, SERVICE_ONLY[lang], lang + ' ' + code);
      }
      assert.doesNotMatch(await dialog.innerText(), SERVICE_ONLY[lang], lang);
    }, lang);
  }
});

/* Asking for settings again while the lock is being checked, or while its dialog is up, must not stack another dialog. */
test('opening settings repeatedly shows one unlock dialog', async () => {
  await withLauncher('', async (page) => {
    await setPolicy(page, 'trustedOnly');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.locked = true;
      window.asked = 0;
      TD.mock.invoke = async (cmd, args) => {
        const res = await invoke(cmd, args);
        if (cmd !== 'get_settings_access') return res;
        window.asked += 1;
        await new Promise((resolve) => setTimeout(resolve, 60));
        return window.locked ? { ...res, gate: { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false } } : res;
      };
    });
    const dialog = page.locator('.sp-gate-dlg');
    await page.evaluate(() => { for (let i = 0; i < 3; i += 1) document.querySelector('#settings-btn').click(); });
    await page.keyboard.press('Control+,');
    await dialog.first().waitFor();
    await page.waitForTimeout(250);
    assert.equal(await dialog.count(), 1);
    assert.equal(await page.evaluate(() => asked), 1);
    // A notice's own "Settings" button is still clickable above the dialog.
    await page.evaluate(() => { document.activeElement.blur(); TD.settings.open('host'); });
    await page.waitForTimeout(250);
    assert.equal(await dialog.count(), 1);
    assert.equal(await page.evaluate(() => document.activeElement.id), 'sp-pin-input');
    // One Escape closes it, and the button works again.
    await page.keyboard.press('Escape');
    assert.equal(await dialog.count(), 0);
    await page.evaluate(() => { window.locked = false; });
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
  });
});

/* The first read of the app state can fail. Trying again must bring back this PC's status and settings, not only the PC list. */
test('retrying after a failed first load restores the whole app', async () => {
  const failFirstRead = () => {
    window.TD = {};
    let mock;
    window.broken = true;
    Object.defineProperty(window.TD, 'mock', {
      configurable: true,
      get: () => mock,
      set: (value) => {
        mock = value;
        const invoke = mock.invoke;
        mock.invoke = (cmd, args) => {
          if (cmd === 'refresh_peers') window.listed = window.state;
          if (cmd === 'get_app_state' && !window.broken) window.state = true;
          if (cmd !== 'get_app_state' || !window.broken) return invoke(cmd, args);
          return Promise.reject('app state unavailable');
        };
      },
    });
  };
  for (const button of ['#notice .btn', '#refresh']) {
    await withLauncher('', async (page) => {
      const notice = page.locator('#notice');
      await notice.waitFor();
      assert.match(await notice.innerText(), /앱 상태를 불러오지 못했습니다/);
      // A PC list that arrives on its own does not repair the rest, so the way out must stay.
      if (button === '#refresh') {
        await page.evaluate(async () => TD.mock.emit(TD.ipc.EVENTS.peersUpdated, await TD.mock.invoke('refresh_peers')));
        await page.locator('#list > .prow[data-peer]').first().waitFor();
        assert.equal(await notice.isVisible(), true);
      }
      // It answers from the press on, so that the reading that comes by itself is not what repairs it.
      await page.evaluate(() => addEventListener('pointerdown', () => { broken = false; }, true));
      await page.locator(button).click();
      await page.waitForFunction(() => window.listed); // only the button reads the state and then the list as well
      await page.waitForFunction(() => document.querySelector('#self-ip').textContent === '100.94.7.12');
      await notice.waitFor({ state: 'hidden' });
      assert.equal(await page.locator('#self-dot.ok').count(), 1, button);
      await page.locator('#settings-btn').click();
      await page.locator('#tab-host').click();
      await page.locator('#sw-host[aria-checked=true]').waitFor();
    }, 'ko', failFirstRead);
  }
});

/* ---------- One-time codes and the security log ---------- */

/* window.hold[cmd] = true keeps the next replies of that command pending: release(cmd) lets the oldest one go,
   release(cmd, message) makes it fail. window.fail[cmd] = message refuses the command at once. */
const holdReplies = (page) => page.evaluate(() => {
  const invoke = TD.mock.invoke;
  window.hold = {}; window.fail = {}; window.waiting = {}; window.sent = [];
  TD.mock.invoke = async (cmd, args) => {
    sent.push(cmd);
    if (fail[cmd]) throw fail[cmd];
    if (!hold[cmd]) return invoke(cmd, args);
    const reply = invoke(cmd, args); // the answer is the state at the time of the request
    reply.catch(() => {}); // a held refusal is passed on below
    const error = await new Promise((resolve) => { (waiting[cmd] ||= []).push(resolve); });
    if (error) throw error;
    return reply;
  };
  window.release = (cmd, error) => waiting[cmd].shift()(error);
});
const settingsTab = async (page, tab) => {
  await page.locator('#settings-btn').click();
  await page.locator('#tab-' + tab).click();
  await page.locator('#tab-' + tab + '[aria-selected=true]').waitFor();
};
const LANGUAGES = ['ko', 'en', 'zh', 'ja'];
const toastTexts = (page) => page.locator('.toasts .toast-message').allTextContents();
const missingText = (page) => page.evaluate(() => TD.i18n.missing);

/* The code is shown once. A failed copy must be said next to the code while it can still be copied by hand. */
test('a one-time code that could not be copied is not announced as copied', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('', async (page) => {
      await settingsTab(page, 'host');
      await page.evaluate(() => {
        window.clipboardBusy = true;
        window.copied = [];
        // The browser reports success although Windows refused the text, so it must not be asked.
        Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: async () => {} } });
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          if (cmd !== 'copy_text') return invoke(cmd, args);
          await window.clipboardWait;
          if (clipboardBusy) throw '[td:clipboard.busy] Clipboard is busy or changed';
          copied.push(args.text);
        };
      });
      const text = (key) => page.evaluate((k) => TD.t(k), key);
      const FAILED = await text('코드를 복사하지 못했습니다 · 위의 코드를 직접 선택해 복사하세요');
      const ISSUED = await text('1회용 접속 코드를 복사하고 발급했습니다');
      const dialog = page.locator('.auth-otc-modal');
      const problem = dialog.locator('.err-msg');
      await page.locator('[data-action=otc-issue]').click();
      await page.locator('[data-action=otc-submit]').click();
      await page.locator('[data-action=otc-done]').waitFor();
      await page.waitForFunction(() => !!document.querySelector('.auth-otc-modal .err-msg').textContent);
      assert.equal(await problem.innerText(), FAILED, lang);
      assert.ok(!(await toastTexts(page)).includes(ISSUED), lang);
      const code = await dialog.locator('.auth-big-val').innerText();
      assert.match(code, /^[2-9A-Z]{4}-[2-9A-Z]{4}$/);
      // The copy button reports the same failure, and clears it once copying works.
      await page.locator('[data-action=otc-copy]').click();
      assert.equal(await problem.innerText(), FAILED, lang);
      await page.evaluate(() => { clipboardBusy = false; });
      await page.locator('[data-action=otc-copy]').click();
      await page.waitForFunction(() => copied.length === 1 && !document.querySelector('.auth-otc-modal .err-msg').textContent);
      assert.deepEqual(await page.evaluate(() => copied), [code]);
      await page.locator('[data-action=otc-done]').click();
      // Copying that works is still announced, but not before Windows has the code.
      await page.evaluate(() => { window.clipboardWait = new Promise((resolve) => { window.clipboardFree = resolve; }); });
      await page.locator('[data-action=otc-issue]').click();
      await page.locator('[data-action=otc-submit]').click();
      await page.locator('[data-action=otc-done]').waitFor();
      await page.waitForTimeout(150);
      assert.ok(!(await toastTexts(page)).includes(ISSUED), lang);
      await page.evaluate(() => clipboardFree());
      await page.locator('.toasts .toast.ok', { hasText: ISSUED }).waitFor();
      assert.equal(await problem.innerText(), '');
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

test('every other copy button says when nothing was copied', async () => {
  await withLauncher('&pin=1', async (page) => {
    await page.evaluate(() => {
      window.copied = [];
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText: async () => {} } });
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'copy_text') return invoke(cmd, args);
        copied.push(args.text);
        if (copied.length % 2) throw '[td:clipboard.busy] Clipboard is busy or changed';
      };
    });
    const FAILED = '클립보드에 쓸 수 없습니다';
    const presses = async (press, done, value) => { // refused first, then copied
      await press();
      await page.locator('.toasts .toast.err', { hasText: FAILED }).waitFor();
      assert.ok(!(await toastTexts(page)).includes(done), done);
      await press();
      await page.locator('.toasts .toast.ok', { hasText: done }).waitFor();
      const texts = await page.evaluate(() => copied.splice(0));
      assert.equal(texts.length, 2, done);
      assert.equal(texts[0], texts[1], done);
      assert.match(texts[0], value, done);
      await page.evaluate(() => document.querySelectorAll('.toasts .toast').forEach((toast) => toast.remove()));
    };
    await presses(async () => {
      await page.locator('.prow').first().click({ button: 'right' });
      await page.getByRole('menuitem', { name: 'IP 복사' }).click();
    }, 'IP를 복사했습니다', /^100\./);
    await settingsTab(page, 'host');
    await presses(() => page.locator('[aria-label="보안 지문 복사"]').click(), '지문 복사', /^[0-9A-Fa-f:]{64,}$/);
    await page.locator('[data-action=totp-setup]').click();
    await presses(() => page.locator('[aria-label="Base32 키 복사"]').click(), 'Base32 키를 복사했습니다', /^[A-Z2-7]{16,}$/);
  });
});

/* A new key must not start asking for an OTP where only the PIN is used, nor stop asking where it is used. */
test('registering the OTP again keeps the sign-in method', async () => {
  const enrol = async (page) => {
    await page.locator('[data-action=totp-setup]').click();
    await page.locator('.auth-totp-modal .auth-otp-inp').fill('123456');
    await page.locator('.auth-totp-modal .btn.primary').click();
    await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
    return page.evaluate(async () => (await TD.ipc.getTotpStatus()).mode);
  };
  for (const mode of ['pinOnly', 'totpOnly', 'pinAndTotp']) {
    await withLauncher('&pin=1&totp=1&authMode=' + mode, async (page) => {
      await settingsTab(page, 'host');
      assert.equal(await enrol(page), mode);
      if (mode !== 'pinOnly') return;
      // A mode that became stricter while the window was open is kept as well.
      await page.locator('[data-action=totp-setup]').click();
      await page.locator('.auth-totp-modal').waitFor();
      await page.evaluate(() => TD.mock.invoke('set_unattended_auth_mode', { mode: 'pinAndTotp' }));
      await page.locator('.auth-totp-modal .auth-otp-inp').fill('123456');
      await page.locator('.auth-totp-modal .btn.primary').click();
      await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
      assert.equal(await page.evaluate(async () => (await TD.ipc.getTotpStatus()).mode), 'pinAndTotp');
    });
  }
  // The first registration still turns it on.
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    assert.equal(await enrol(page), 'pinAndTotp');
  });
  // Without a PIN there is only the OTP to ask for. That choice is shown as selected, and a PIN set later does not change it.
  await withLauncher('', async (page) => {
    await settingsTab(page, 'host');
    assert.equal(await enrol(page), 'totpOnly');
    const selected = () => page.locator('[data-row="unattendedMode"] .auth-mode-seg [aria-pressed=true]').evaluateAll(list => list.map(el => el.dataset.mode));
    await page.locator('.auth-mode-seg [data-mode=TotpOnly][aria-pressed=true]').waitFor();
    assert.deepEqual(await selected(), ['TotpOnly']);
    await page.evaluate(() => TD.mock.invoke('set_unattended_pin', { pin: '482915' }));
    assert.equal(await enrol(page), 'totpOnly');
  });
  // A mode that was chosen elsewhere while the window for the first key was open is kept.
  await withLauncher('', async (page) => {
    await settingsTab(page, 'host');
    await page.locator('[data-action=totp-setup]').click();
    await page.locator('.auth-totp-modal').waitFor();
    await page.evaluate(() => TD.mock.invoke('confirm_totp_setup', { secretBase32: 'A'.repeat(32), code: '123456', mode: 'pinAndTotp' }));
    await page.locator('.auth-totp-modal .auth-otp-inp').fill('123456');
    await page.locator('.auth-totp-modal .btn.primary').click();
    await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
    assert.equal(await page.evaluate(async () => (await TD.ipc.getTotpStatus()).mode), 'pinAndTotp');
  });
});

/* A sign-in method this app does not know can be stronger than the PIN. It is named as unknown and never sent as another one. */
test('an unknown sign-in method is neither shown nor saved as PIN only', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('&pin=1&totp=1', async (page) => {
      const refused = await page.evaluate(async () => {
        const invoke = TD.mock.invoke;
        window.sentModes = [];
        TD.mock.invoke = async (cmd, args) => {
          if (args && 'mode' in args) sentModes.push([cmd, args.mode]);
          const res = await invoke(cmd, args);
          return cmd === 'get_totp_status' ? { ...res, mode: 'passkey' } : res;
        };
        const texts = [];
        for (const mode of ['passkey', '', undefined, null]) {
          for (const send of [() => TD.ipc.setUnattendedAuthMode(mode), () => TD.ipc.confirmTotpSetup('A'.repeat(32), '123456', mode)]) {
            texts.push(await send().then(() => 'accepted', e => TD.ipc.errText(e)));
          }
        }
        return { texts: [...new Set(texts)], sent: sentModes.length };
      });
      const text = (key) => page.evaluate((k) => TD.t(k), key);
      assert.deepEqual(refused, { texts: [await text('모르는 인증 방식이라 바꾸지 않았습니다 · 인증 방식을 다시 고르거나 앱을 업데이트하세요')], sent: 0 });
      await settingsTab(page, 'host');
      const row = page.locator('[data-row="unattendedMode"]');
      await row.getByText(await text('이 앱이 모르는 인증 방식입니다 · 인증 방식을 다시 고르거나 앱을 업데이트하세요')).waitFor();
      assert.equal(await row.locator('[aria-pressed=true]').count(), 0, 'no method is shown as the current one');
      // A new key cannot keep a method that is unknown, so it asks for both.
      await page.locator('[data-action=totp-setup]').click();
      await page.locator('.auth-totp-modal .auth-otp-inp').fill('123456');
      await page.locator('.auth-totp-modal .btn.primary').click();
      await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
      assert.deepEqual(await page.evaluate(() => sentModes), [['confirm_totp_setup', 'pinAndTotp']]);
      // The known names still work, also the alias with a plus sign.
      assert.deepEqual(await page.evaluate(async () => {
        sentModes = [];
        for (const mode of ['PinOnly', 'TotpOnly', 'pin+otp']) await TD.ipc.setUnattendedAuthMode(mode);
        return sentModes.map(([, mode]) => mode);
      }), ['pinOnly', 'totpOnly', 'pinAndTotp']);
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* A lost revision used to be sent as 0, and the answer was that another window had changed the settings. */
test('settings protection is not saved without the revision it was read with', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('', async (page) => {
      const result = await page.evaluate(async () => {
        const invoke = TD.mock.invoke;
        window.sentRevisions = [];
        TD.mock.invoke = (cmd, args) => {
          if (cmd === 'set_settings_protection') sentRevisions.push(args.expectedRevision);
          return invoke(cmd, args);
        };
        const texts = [];
        for (const revision of [undefined, null, NaN, '0', -1, 1.5]) {
          texts.push(await TD.ipc.setSettingsProtection(revision, 'trustedOnly', 'off', true).then(() => 'accepted', e => TD.ipc.errText(e)));
        }
        const refused = sentRevisions.length;
        await TD.ipc.setSettingsProtection(0, 'trustedOnly', 'off', true);
        return { texts: [...new Set(texts)], refused, sent: sentRevisions };
      });
      assert.deepEqual(result, {
        texts: [await page.evaluate(() => TD.t('설정 보호 상태를 확인하지 못해 바꾸지 않았습니다 · 설정을 닫았다가 다시 여세요'))],
        refused: 0, sent: [0],
      }, lang);
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

test('two settings windows keep the winning policy until the other user reopens and retries', async () => {
  await withLauncher('&pin=1', async (first) => {
    const opening = first.waitForEvent('popup');
    await first.evaluate(() => { window.open(location.href); });
    const second = await opening;
    await second.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    // Share one backing store, not the controls or their snapshots. Delay only
    // delivery of the second window's first write, never its result.
    await second.evaluate(() => {
      const invoke = TD.mock.invoke;
      let hold = true;
      TD.mock.invoke = async (cmd, args) => {
        if (!['get_app_state', 'get_settings_access', 'get_settings_protection', 'set_settings_protection'].includes(cmd)) return invoke(cmd, args);
        if (cmd === 'set_settings_protection' && hold) {
          hold = false;
          await new Promise((resolve) => { window.sendSave = resolve; });
        }
        return window.opener.TD.mock.invoke(cmd, args);
      };
    });
    const option = (page, remote) => page.locator(`[data-remote-settings-access="${remote}"]`);
    const selected = (page, remote) => page.locator(`[data-remote-settings-access="${remote}"][aria-pressed=true]`).waitFor();
    const saved = () => first.evaluate(async () => {
      const { revision, remote, local } = (await TD.ipc.getSettingsAccess()).policy;
      return [revision, remote, local];
    });
    await settingsTab(first, 'host');
    await settingsTab(second, 'host');
    await option(second, 'trustedOnly').click();
    await second.waitForFunction(() => window.sendSave);
    await option(first, 'pausedOrLocalOnly').click();
    await selected(first, 'pausedOrLocalOnly');
    await second.evaluate(() => sendSave());
    await second.locator('.toasts .toast-message', { hasText: '다른 창에서 설정이 바뀌었습니다' }).waitFor();
    assert.deepEqual(await saved(), [1, 'pausedOrLocalOnly', 'off']);
    await second.keyboard.press('Escape');
    await second.locator('#tab-host').waitFor({ state: 'detached' });
    await settingsTab(second, 'host');
    await selected(second, 'pausedOrLocalOnly');
    // Commit the retry now, but keep its successful reply in the closed sheet's request.
    await holdReplies(second);
    await second.evaluate(() => { hold.set_settings_protection = true; });
    await option(second, 'trustedOnly').click();
    await second.waitForFunction(() => waiting.set_settings_protection?.length === 1);
    await selected(first, 'trustedOnly');
    assert.deepEqual(await saved(), [2, 'trustedOnly', 'off']);
    await second.keyboard.press('Escape');
    await second.locator('#tab-host').waitFor({ state: 'detached' });
    await option(first, 'allowAll').click();
    await selected(first, 'allowAll');
    await settingsTab(second, 'host');
    await selected(second, 'allowAll');

    await second.evaluate(async () => {
      hold.set_settings_protection = false;
      release('set_settings_protection');
      await new Promise(requestAnimationFrame);
    });
    assert.equal(await second.locator('.toasts .toast.ok', { hasText: '설정 보호를 저장했습니다' }).count(), 0);
    assert.equal(await option(second, 'allowAll').getAttribute('aria-pressed'), 'true');
    assert.deepEqual(await saved(), [3, 'allowAll', 'off']);
    // A fresh click must use revision 3, even if the displayed choice survived.
    await option(second, 'trustedOnly').click();
    await selected(second, 'trustedOnly');
    assert.deepEqual(await saved(), [4, 'trustedOnly', 'off']);
  });
});

test('a conflict delivered to a closed sheet cannot reopen a stale unrestricted policy', async () => {
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_settings_protection') {
          await new Promise(resolve => { window.finishConflict = resolve; });
          throw '[td:settings.revisionConflict] Settings changed concurrently';
        }
        // Only the access endpoint can reach the new policy while the snapshot is unavailable.
        if (window.lockedElsewhere && cmd === 'get_app_state') {
          window.refreshAttempted = true;
          throw 'pipe busy';
        }
        const res = await invoke(cmd, args);
        if (window.lockedElsewhere && cmd === 'get_settings_access') {
          res.policy = { ...res.policy, local: 'pinOnly', revision: 1 };
          res.gate = { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false };
        }
        return res;
      };
    });
    await page.locator('[data-remote-settings-access=trustedOnly]').click();
    await page.waitForFunction(() => window.finishConflict);
    await page.keyboard.press('Escape');
    await page.locator('#tab-host').waitFor({ state: 'detached' });
    await page.evaluate(() => { window.lockedElsewhere = true; finishConflict(); });
    await page.waitForFunction(() => window.refreshAttempted);
    await page.locator('#settings-btn').click();
    await page.locator('#sp-pin-input').waitFor();
    assert.equal(await page.locator('#settings-panel').count(), 0);
    assert.equal(await page.locator('.toasts .toast.err').count(), 0);
  });
});

test('a superseded success on the open sheet does not announce or undo the winning change', async () => {
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await holdReplies(page);
    await page.evaluate(() => { hold.set_settings_protection = true; });
    const option = (remote) => page.locator(`[data-remote-settings-access="${remote}"]`);
    await option('trustedOnly').click();
    await page.waitForFunction(() => waiting.set_settings_protection?.length === 1);
    await page.evaluate(async () => {
      hold.set_settings_protection = false;
      await TD.mock.invoke('set_settings_protection', {
        fromService: true, expectedRevision: 1, remote: 'pausedOrLocalOnly', local: 'off',
      });
    });
    await page.locator('[data-remote-settings-access=pausedOrLocalOnly][aria-pressed=true]').waitFor();
    await page.evaluate(() => release('set_settings_protection'));
    await page.locator('[data-remote-settings-access=trustedOnly]:enabled').waitFor();
    assert.equal(await option('pausedOrLocalOnly').getAttribute('aria-pressed'), 'true');
    assert.equal(await page.locator('.toasts .toast.ok', { hasText: '설정 보호를 저장했습니다' }).count(), 0);
    await option('trustedOnly').click();
    await page.locator('.toasts .toast.ok', { hasText: '설정 보호를 저장했습니다' }).waitFor();
    assert.equal(await page.evaluate(async () => (await TD.ipc.getSettingsAccess()).policy.revision), 3);
  });
});

/* The first state and the answers of this page carry no lock until window.answer is 'real'. */
const withoutLock = () => {
  let mock;
  window.TD = {};
  window.answer = null;
  Object.defineProperty(window.TD, 'mock', { configurable: true, get: () => mock, set: (value) => {
    mock = value;
    const invoke = mock.invoke;
    mock.invoke = async (cmd, args) => {
      const res = await invoke(cmd, args);
      if (cmd === 'get_app_state') delete res.host.settingsAccess;
      return cmd === 'get_settings_access' && window.answer !== 'real' ? window.answer : res;
    };
  } });
};

/* An answer without a lock state used to count as "not locked". */
test('settings stay closed while their lock is unknown, and a retry opens them', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('', async (page) => {
      const notice = page.locator('.sp-gate-dlg');
      for (const answer of [null, {}, { gate: { state: 'someFutureState' } }]) {
        await page.evaluate((a) => { window.answer = a; }, answer);
        await page.locator('#settings-btn').click();
        await notice.locator('.btn.primary').click();
        await notice.locator('.err-msg:not([hidden])').waitFor();
        assert.equal(await page.locator('#settings-panel').count(), 0, JSON.stringify(answer));
        await page.keyboard.press('Escape');
        await notice.waitFor({ state: 'detached' });
      }
      await page.locator('#settings-btn').click();
      await notice.waitFor();
      await page.evaluate(() => { window.answer = 'real'; });
      await notice.locator('.btn.primary').click();
      await page.locator('#settings-panel').waitFor();
      assert.deepEqual(await missingText(page), [], lang);
    }, lang, withoutLock);
  }
});

/* A state that does not say who repairs the lock does not choose the text after the repair. */
test('the text after a recovery follows who did it, not an answer that does not say it', async () => {
  for (const service of [true, false]) await withLauncher(service ? '' : '&noservice=1', async (page) => {
    await page.evaluate((service) => {
      const invoke = TD.mock.invoke, toast = TD.toast;
      window.told = [];
      TD.toast = (...args) => { told.push(args[0]); return toast(...args); };
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'get_settings_access') return { ...(service && { localAuthSupported: true }), gate: { state: 'unavailable' } }; // the service always says it, the app leaves it out
        const reply = await invoke(cmd, args);
        return cmd === 'recover_settings_protection' ? { policy: reply.policy } : reply;
      };
    }, service);
    const notice = page.locator('.sp-gate-dlg');
    await page.locator('#settings-btn').click();
    await notice.locator('.btn.primary').click();
    await notice.getByRole('button', { name: service ? '관리자 복구' : '설정 보호 복구' }).click();
    await notice.getByText(service ? '관리자 권한으로 복구' : '호스트 중지 후 초기화', { exact: true }).click();
    const said = () => page.evaluate(() => [true, false].filter((by) => told.includes(TD.t(TD.settingsAccess.recoveryText({ localAuthSupported: by }).done))));
    for (let n = 0; n < 100 && !(await said()).length; n++) await page.waitForTimeout(50);
    assert.deepEqual(await said(), [service]);
  }, 'ko', withoutLock);
});

/* The state cannot be read again and again: the notice names what is left to do, and still opens nothing by itself. */
test('a lock that can never be read says what the owner can do', async () => {
  for (const lang of LANGUAGES) for (const service of [true, false]) {
    await withLauncher(service ? '' : '&noservice=1', async (page) => {
      const text = (key) => page.evaluate((k) => TD.t(k), key);
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => { if (cmd === 'get_settings_access') throw 'pipe busy'; return invoke(cmd, args); };
      });
      const notice = page.locator('.sp-gate-dlg');
      const help = notice.getByText(await text(service
        ? '계속 확인되지 않으면 Windows 서비스 앱에서 TailnetDeskSvc가 실행 중인지 확인하세요. 실행 중인데도 같으면 이 PC의 관리자가 설정 보호를 복구할 수 있습니다.'
        : '계속 확인되지 않으면 앱을 다시 시작하세요. 그래도 같으면 이 PC에서 설정 보호를 복구할 수 있습니다.'));
      const recover = notice.getByRole('button', { name: await text(service ? '관리자 복구' : '설정 보호 복구') });
      await page.locator('#settings-btn').click();
      await notice.locator('.err-msg:not([hidden])').waitFor();
      assert.equal(await help.isVisible(), false);
      assert.equal(await recover.isVisible(), false);
      await notice.locator('.btn.primary').click();
      await help.waitFor();
      assert.equal(await page.locator('#settings-panel').count(), 0);
      await recover.click();
      const confirm = notice.getByText(await text(service ? '관리자 권한으로 복구' : '호스트 중지 후 초기화'), { exact: true });
      await confirm.waitFor();
      assert.equal(await page.locator('#settings-panel').count(), 0);
      // The recovery worked, but its answer does not say that the settings are open: they are asked for again.
      if (lang === 'ko') {
        await page.evaluate(() => {
          const invoke = TD.mock.invoke;
          TD.mock.invoke = async (cmd, args) => { const reply = await invoke(cmd, args); return cmd === 'recover_settings_protection' ? { policy: reply.policy } : reply; };
          window.told = [];
          const toast = TD.toast;
          TD.toast = (...args) => { told.push(args[0]); return toast(...args); };
        });
        await confirm.click();
        const done = await page.evaluate((service) => TD.t(TD.settingsAccess.recoveryText({ localAuthSupported: service }).done), service);
        await page.waitForFunction((done) => told.includes(done), done, { timeout: 5000 });
        await notice.locator('.err-msg:not([hidden])').waitFor();
        assert.equal(await page.locator('#settings-panel').count(), 0);
      }
      assert.deepEqual(await missingText(page), [], lang);
    }, lang, withoutLock);
  }
});

/* Takes a module of the launcher away. While window.moduleBroken is true, loading its file again brings nothing. */
const loseModule = async (page, name, file) => {
  await page.evaluate((n) => { window.moduleBroken = true; delete TD[n]; }, name);
  await page.route('**/' + file, async (route) => {
    if (await page.evaluate(() => moduleBroken)) return route.fulfill({ contentType: 'text/javascript', body: '' });
    return route.fallback();
  });
};
const LOAD_FAILED = '앱 화면의 일부를 불러오지 못했습니다 · 다시 시도하거나 앱을 다시 시작하세요';

test('a lock whose window could not be loaded is not skipped, and loading it again is offered', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('&pin=1', async (page) => {
      const failed = await page.evaluate((k) => TD.t(k), LOAD_FAILED);
      await page.evaluate(async () => {
        await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
        await TD.mock.invoke('lock_settings');
      });
      await loseModule(page, 'settingsAccess', 'settings-access.js');
      await page.locator('#settings-btn').click();
      const notice = page.locator('.sp-gate-dlg');
      await notice.locator('.btn.primary').click();
      await notice.getByText(failed).waitFor();
      assert.equal(await page.locator('#settings-panel').count(), 0);
      await page.evaluate(() => { moduleBroken = false; });
      await notice.locator('.btn.primary').click();
      await page.locator('#sp-pin-input').waitFor();
      assert.equal(await page.locator('#settings-panel').count(), 0);
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* Without that window the lock used to be turned on with no PIN asked, so a mistyped PIN could lock the owner out. */
test('the local lock is not turned on when the PIN cannot be asked for', async () => {
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    const toggle = page.locator('[data-row="local-settings-auth"] .switch');
    await toggle.waitFor();
    await loseModule(page, 'settingsAccess', 'settings-access.js');
    await toggle.click();
    await page.locator('.auth-host-wrap').getByText(LOAD_FAILED).waitFor();
    const saved = () => page.evaluate(() => sent.filter((c) => c === 'set_settings_protection').length);
    assert.equal(await saved(), 0);
    // The row that could not be drawn says so and brings the module back.
    await page.evaluate(() => { moduleBroken = false; });
    await page.locator('[data-action=protection-retry]').click();
    await toggle.click();
    await page.locator('#sp-pin-input').fill('482915');
    assert.equal(await saved(), 0);
    await page.locator('.sp-gate-dlg .btn.primary').click();
    await page.waitForFunction(() => sent.includes('set_settings_protection'));
    assert.equal(await saved(), 1);
    // From now on the settings ask for the PIN.
    await until(page, async () => { const { policy, gate } = (await TD.mock.invoke('get_app_state')).host.settingsAccess; return policy.local === 'pinOnly' && gate.pin; });
  });
});

async function holdPeerAuth(page) {
  await page.evaluate(async () => {
    const module = await TD.needModule('authModals');
    const load = TD.needModule;
    TD.authModals = null;
    const pending = new Promise((resolve, reject) => {
      window.finishAuth = (fail) => {
        TD.needModule = load;
        if (fail) reject(new Error('module unavailable'));
        else { TD.authModals = module; resolve(module); }
      };
    });
    TD.needModule = name => name === 'authModals' ? pending : load(name);
    window.open = () => null;
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => cmd === 'connect_peer'
      ? new Promise((_, reject) => { window.refusePeer = reject; })
      : invoke(cmd, args);
  });
}

test('peer auth loading keeps the foreground selection over a background reply', async () => {
  await withLauncher('', async page => {
    await holdPeerAuth(page);
    await page.locator('[data-fk="rP5m2DCNTRL:connect"]').click();
    await page.locator('.connect .dlg-f .primary').click();
    await page.waitForFunction(() => !!window.refusePeer);
    await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
    await page.locator('#conn-alt-auth').click();
    await page.evaluate(() => refusePeer('[td:auth.modeUnavailable] unavailable'));
    await page.locator('.toast.warn').filter({ hasText: 'PARENTS-PC' }).waitFor();
    await page.evaluate(() => finishAuth(false));
    await page.locator('.auth-client-modal').filter({ hasText: 'OFFICE-DESKTOP' }).waitFor();
    assert.equal(await page.locator('.toast.warn').count(), 1);
  });
});

test('peer auth loading accepts the new answer after a fresh attempt on the same PC', async () => {
  for (const code of ['otp_required', 'totp_only_required', 'auth.modeUnavailable']) await withLauncher('', async page => {
    await holdPeerAuth(page);
    const parents = page.locator('[data-fk="rP5m2DCNTRL:connect"]');
    await parents.click();
    await page.locator('#conn-alt-auth').click();
    await parents.click();
    if (code !== 'auth.modeUnavailable') {
      const byPin = page.locator('.connect .switch');
      if (await byPin.getAttribute('aria-checked') !== 'true') await byPin.click();
      await page.locator('.connect .conn-pin input[type=password]').fill('739154');
    }
    await page.locator('.connect .dlg-f .primary').click();
    await page.waitForFunction(() => !!window.refusePeer);
    await page.evaluate(code => refusePeer('[td:' + code + '] required'), code);
    await parents.waitFor();
    await page.evaluate(() => finishAuth(false));
    await page.locator('.auth-client-modal').filter({ hasText: 'PARENTS-PC' }).waitFor();
    assert.equal(await page.locator('.auth-client-modal').count(), 1);
    assert.equal(await page.locator('.auth-client-modal .auth-pin-kept').isVisible(), code === 'otp_required');
    assert.equal(await page.locator('.toast.warn, .toast.err').count(), 0);
  });
});

test('peer auth loading ignores a background reply superseded by a new connection', async () => {
  await withLauncher('', async page => {
    await holdPeerAuth(page);
    const parents = page.locator('[data-fk="rP5m2DCNTRL:connect"]');
    await parents.click();
    await page.locator('.connect .dlg-f .primary').click();
    await page.waitForFunction(() => !!window.refusePeer);
    await page.evaluate(() => refusePeer('[td:auth.modeUnavailable] unavailable'));
    await parents.click();
    await page.locator('.connect .dlg-f .primary').click();
    const connecting = page.locator('[data-fk="rP5m2DCNTRL:cancel"]');
    await connecting.waitFor();
    await page.evaluate(() => finishAuth(false));
    assert.equal(await page.locator('.auth-client-modal, .toasts .toast').count(), 0);
    assert.equal(await connecting.isVisible(), true);
  });
});

test('peer auth loading keeps the first PC retry when the other PC is cancelled', async () => {
  await withLauncher('', async page => {
    await holdPeerAuth(page);
    const parents = page.locator('[data-fk="rP5m2DCNTRL:connect"]');
    await parents.click();
    await page.locator('.connect .dlg-f .primary').click();
    await page.waitForFunction(() => !!window.refusePeer);
    await page.evaluate(() => refusePeer('[td:auth.modeUnavailable] unavailable'));
    await parents.waitFor();
    const office = page.locator('[data-fk="nT7kQ2CNTRL:connect"]');
    await office.click();
    await page.locator('#conn-alt-auth').click();
    await office.click();
    await page.locator('.connect .conn-pin input[type=password]').fill('739154');
    await page.locator('.connect .dlg-f .primary').click();
    await page.locator('[data-fk="nT7kQ2CNTRL:cancel"]').click();
    await page.evaluate(() => finishAuth(false));
    const retry = page.locator('.toast.warn').filter({ hasText: 'PARENTS-PC' });
    await retry.waitFor();
    assert.equal(await page.locator('.auth-client-modal').count(), 0);
    await retry.locator('.btn').click();
    await page.locator('.auth-client-modal').filter({ hasText: 'PARENTS-PC' }).waitFor();
    assert.equal(await page.locator('.auth-client-modal').count(), 1);
  });
});

test('peer auth loading reports only the latest failure and opens on one retry', async () => {
  await withLauncher('', async page => {
    await holdPeerAuth(page);
    for (const id of ['rP5m2DCNTRL', 'nT7kQ2CNTRL']) {
      await page.locator('[data-fk="' + id + ':connect"]').click();
      await page.locator('#conn-alt-auth').click();
    }
    await page.evaluate(() => finishAuth(true));
    assert.equal(await page.locator('.toast.err').count(), 1);
    assert.equal(await page.locator('.toast.warn').count(), 0);
    await page.locator('.toast.err .btn').click();
    await page.locator('.auth-client-modal').filter({ hasText: 'OFFICE-DESKTOP' }).waitFor();
  });
});

test('peer auth loading ignores a cancelled attempt even after another choice', async () => {
  for (const replaced of [false, true]) await withLauncher('', async page => {
    await holdPeerAuth(page);
    const parents = page.locator('[data-fk="rP5m2DCNTRL:connect"]');
    await parents.click();
    await page.locator('#conn-alt-auth').click();
    if (replaced) {
      await page.locator('[data-fk="nT7kQ2CNTRL:connect"]').click();
      await page.locator('#conn-alt-auth').click();
    }
    await parents.click();
    await page.locator('.connect .dlg-f .primary').click();
    await page.locator('[data-fk="rP5m2DCNTRL:cancel"]').click();
    await page.evaluate(fail => finishAuth(fail), !replaced);
    assert.equal(await page.locator('.toast.err, .toast.warn').count(), 0);
    if (replaced) await page.locator('.auth-client-modal').filter({ hasText: 'OFFICE-DESKTOP' }).waitFor();
    else assert.equal(await page.locator('.auth-client-modal').count(), 0);
  });
});

test('a part of the settings that could not be loaded says so and can be loaded again', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('', async (page) => {
      await loseModule(page, 'authModals', 'auth-modals.js');
      await loseModule(page, 'securityRecords', 'security-records.js');
      for (const [tab, name, content] of [['host', 'authModals', '.auth-host-wrap'], ['security', 'securityRecords', '#security-records-mount .sr-card']]) {
        await page.evaluate(() => { moduleBroken = true; });
        await settingsTab(page, tab);
        const missing = page.locator(`[data-module=${name}]`);
        assert.ok((await missing.innerText()).includes(await page.evaluate((k) => TD.t(k), LOAD_FAILED)), lang);
        await missing.locator('button').click();
        await page.waitForFunction((n) => !document.querySelector(`[data-module=${n}] button`).disabled, name);
        assert.ok((await missing.innerText()).includes(await page.evaluate(() => TD.t('다시 시도했지만 불러오지 못했습니다 · 앱을 다시 시작하세요'))), lang + ': the failed retry is told apart');
        await page.evaluate(() => { moduleBroken = false; });
        await missing.locator('button').click();
        await page.locator(content).waitFor();
        await page.keyboard.press('Escape');
      }
      // The same module draws the window for the OTP and the one-time code of another PC.
      await loseModule(page, 'authModals', 'auth-modals.js');
      await page.locator('#list > .prow[data-peer]:has(.dot.ok)').first().dblclick();
      await page.locator('#conn-alt-auth').click();
      const failure = page.locator('.toast.err');
      await failure.waitFor();
      await page.evaluate(() => { moduleBroken = false; });
      await failure.locator('.btn').click();
      await page.locator('.auth-client-modal').waitFor();
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* A policy that is missing or not understood was drawn as "allow all, lock off", with switches that worked. */
test('an unknown settings protection is not shown as off', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('&pin=1', async (page) => {
      await settingsTab(page, 'host');
      const unknown = page.locator('[data-row="settings-protection-unknown"]');
      const controls = page.locator('.sp-remote-seg, [data-row="local-settings-auth"]');
      const retry = page.locator('[data-action=protection-retry]');
      const asked = () => page.evaluate(() => asked);
      for (const policy of [null, {}, { revision: 1, remote: 'someFutureRule', local: 'off' },
        { revision: 1, remote: 'allowAll', local: 'passkey' }, { remote: 'allowAll', local: 'off' }]) {
        const before = await asked();
        await page.evaluate((p) => { window.policy = p; }, policy);
        await retry.click();
        await page.waitForFunction((n) => window.asked > n && document.querySelector('[data-action=protection-retry]:enabled'), before);
        assert.equal(await unknown.count(), 1, JSON.stringify(policy));
        assert.equal(await controls.count(), 0, JSON.stringify(policy));
      }
      await page.evaluate(() => { window.policy = 'real'; });
      await retry.click();
      await page.locator('.sp-remote-seg [data-remote-settings-access=allowAll][aria-pressed=true]').waitFor();
      assert.equal(await unknown.count(), 0);
      assert.deepEqual(await missingText(page), [], lang);
    }, lang, () => {
      let mock;
      window.TD = {};
      window.policy = null;
      window.asked = 0;
      Object.defineProperty(window.TD, 'mock', { configurable: true, get: () => mock, set: (value) => {
        mock = value;
        const invoke = mock.invoke;
        mock.invoke = async (cmd, args) => {
          const res = await invoke(cmd, args);
          if (cmd === 'get_settings_access') window.asked += 1;
          if (policy === 'real') return res;
          if (cmd === 'get_settings_access') res.policy = policy;
          if (cmd === 'get_app_state') res.host.settingsAccess.policy = policy;
          return res;
        };
      } });
    });
  }
});

/* Without a key from the backend the window made one of its own, which the backend does not know. */
test('an OTP setup without a valid key is reported and can be tried again', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('&pin=1', async (page) => {
      await settingsTab(page, 'host');
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => (cmd === 'start_totp_setup' && window.answer !== undefined ? answer : invoke(cmd, args));
      });
      const button = page.locator('[data-action=totp-setup]');
      const text = await page.evaluate(() => TD.t('OTP 키를 받지 못했습니다 · 다시 시도하세요'));
      if (lang !== 'ko') assert.doesNotMatch(text, /[가-힣]/);
      for (const answer of [null, {}, { secretBase32: '', otpauthUri: 'otpauth://totp/a' }, { secretBase32: 'SECRET1890', otpauthUri: 'otpauth://totp/a?secret=SECRET1890' }]) {
        await page.evaluate((value) => { window.answer = value; document.querySelectorAll('.toast .ib').forEach((close) => close.click()); }, answer);
        await page.waitForFunction(() => !document.querySelector('.toast.err'));
        await button.click();
        await page.locator('.toast.err').waitFor();
        assert.equal(await page.locator('.toast.err .toast-message').innerText(), text, JSON.stringify(answer));
        await page.locator('.auth-host-wrap > .auth-err-line').getByText(text).waitFor();
        assert.equal(await page.locator('.auth-totp-modal').count(), 0);
        assert.doesNotMatch(await page.locator('body').innerText(), /SECRET1890/);
      }
      await page.evaluate(() => { delete window.answer; });
      await button.click();
      await page.locator('.auth-totp-modal .auth-secret-pill').waitFor();
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* The picture comes from the backend, because our own encoder cut long addresses. Without one there is nothing to scan. */
test('the OTP window shows the QR code of the backend, or only the key', async () => {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    await withLauncher('&pin=1', async (page) => {
      await settingsTab(page, 'host');
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          const reply = await invoke(cmd, args);
          if (cmd !== 'start_totp_setup') return reply;
          return window.setup = window.change ? { ...reply, ...change } : reply;
        };
      });
      const text = (key) => page.evaluate((key) => TD.t(key), key);
      const open = async (change) => {
        await page.evaluate((value) => { window.change = value; window.ran = 0; }, change);
        await page.locator('[data-action=totp-setup]').click();
        await page.locator('.auth-totp-modal .auth-secret-pill').waitFor();
      };
      const close = async () => {
        await page.keyboard.press('Escape');
        await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
      };
      await open(null);
      const image = page.locator('.auth-qr-frame > img');
      await page.waitForFunction(() => document.querySelector('.auth-qr-frame > img')?.naturalWidth > 0);
      assert.equal(await image.evaluate((img) => atob(img.src.replace('data:image/svg+xml;base64,', '')) === setup.qrSvg), true, lang);
      assert.equal(await page.locator('.auth-qr-title').innerText(), await text('인증 앱으로 QR 스캔'));
      await close();
      // A picture with a script in it stays a picture.
      await open({ qrSvg: '<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9" onload="parent.ran = 1"><script>parent.ran = 1</script></svg>' });
      await page.waitForFunction(() => document.querySelector('.auth-qr-frame > img')?.naturalWidth > 0);
      assert.deepEqual(await page.evaluate(() => [window.ran, document.querySelectorAll('.auth-totp-modal script').length]), [0, 0]);
      await close();
      for (const change of [{ qrSvg: '' }, { qrSvg: null }, { qrSvg: undefined, otpauthUri: '' }, { qrSvg: 7 }, { qrSvg: '<b>no picture</b>' }, { qrSvg: '<svg broken' }, { qrSvg: '<svg xmlns="http://www.w3.org/2000/svg"><text>한글</text>' }]) {
        await open(change);
        await page.locator('.auth-qr-frame').waitFor({ state: 'detached' });
        assert.equal(await page.locator('.auth-qr-title').innerText(), await text('인증 앱에 이 키를 직접 입력하세요'), JSON.stringify(change));
        assert.equal((await page.locator('.auth-secret-pill').innerText()).replace(/\s/g, ''), await page.evaluate(() => setup.secretBase32));
        await close();
      }
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* List 3-51: our own encoder dropped everything after 134 bytes and still drew a code. */
test('an OTP address too long for a small QR code is never drawn cut off', async () => {
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      const label = encodeURIComponent('아주 긴 이름의 PC '.repeat(8));
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        if (cmd !== 'start_totp_setup') return reply;
        const otpauthUri = reply.otpauthUri.replace('TailnetDesk:', 'TailnetDesk:' + label);
        return window.setup = { ...reply, otpauthUri, qrSvg: window.withPicture ? reply.qrSvg : null };
      };
    });
    for (const picture of [true, false]) {
      await page.evaluate((on) => { window.withPicture = on; }, picture);
      await page.locator('[data-action=totp-setup]').click();
      await page.locator('.auth-totp-modal .auth-secret-pill').waitFor();
      assert(await page.evaluate(() => setup.otpauthUri.length) > 134);
      const drawn = page.locator('.auth-qr-box').locator('.auth-qr-frame, canvas, img, svg:not(button svg)');
      if (picture) {
        await page.waitForFunction(() => document.querySelector('.auth-qr-frame > img')?.naturalWidth > 0);
        assert.equal(await page.locator('.auth-qr-frame > *').count(), 1);
        assert.equal(await page.locator('.auth-qr-frame > img').evaluate((img) => atob(img.src.split(',')[1]) === setup.qrSvg), true, 'the picture is the one of the backend');
      } else {
        assert.equal(await drawn.count(), 0, 'without a picture of the backend nothing is drawn');
        assert.equal(await page.locator('.auth-qr-title').innerText(), await page.evaluate(() => TD.t('인증 앱에 이 키를 직접 입력하세요')));
      }
      assert.equal((await page.locator('.auth-secret-pill').innerText()).replace(/\s/g, ''), await page.evaluate(() => setup.secretBase32));
      await page.keyboard.press('Escape');
      await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
    }
  });
});

/* Sharing is paused for a PC that is not trusted: the settings are open, but changes that lower the protection are refused. */
const refuseUntilProved = (page, need, more = []) => page.evaluate(([gate, more]) => {
  const invoke = TD.mock.invoke;
  window.calls = [];
  window.unlocked = false;
  window.need = gate;
  window.holdUnlock = null;
  const access = (sa) => ({ ...sa, leaseActive: false, weakenGate: unlocked ? { state: 'allowed' } : need });
  TD.mock.invoke = async (cmd, args) => {
    if (cmd === 'lock_settings') { calls.push(cmd); unlocked = false; return access(await invoke('get_settings_access')); }
    if (['set_unattended_pin', 'disable_totp', 'set_unattended_auth_mode', 'start_totp_setup', 'confirm_totp_setup', 'set_auto_lock_on_disconnect', ...more].includes(cmd)) {
      calls.push(cmd);
      if (!unlocked) throw '[td:settings.authRequired] Settings authentication required';
    }
    if (cmd === 'unlock_settings') {
      calls.push([cmd, args.pin, args.otp]);
      if (holdUnlock) await new Promise((resolve) => { holdUnlock = resolve; });
      const sa = await invoke(cmd, args);
      unlocked = true;
      return access(sa);
    }
    const reply = await invoke(cmd, args);
    return cmd === 'get_settings_access' ? access(reply) : reply;
  };
}, [need, more]);

/* The window says what is done, that the PIN or OTP exists already, and names only what is asked for. */
test('the settings lock says what it does and what to enter', async () => {
  const shots = process.env.TND_LOCK_SHOTS;
  const PIN = '등록해 둔 무인 PIN을', OTP = '등록해 둔 OTP를', BOTH = '등록해 둔 무인 PIN과 OTP를';
  const OPEN = '{what} 입력하면 설정이 열립니다.', SAVE = '{what} 입력하면 변경이 저장됩니다.';
  const LOCKED = '이 PC의 설정이 잠겨 있습니다.', REMOTE = '원격 연결이 있어 한 번 더 확인합니다.';
  for (const lang of LANGUAGES) for (const [theme, width, height] of [['light', 1000, 760], ['dark', 360, 740]]) {
    await withLauncher('&pin=1&totp=1', async (page) => {
      const t = (list) => page.evaluate((list) => list.map((text) => TD.t(text)), list);
      const shot = async (name) => { if (shots) { await page.evaluate(() => TD.$('.toasts').replaceChildren()); await page.waitForTimeout(350); await page.screenshot({ path: path.join(shots, ['ui-4-lock', name, lang, theme].join('-') + '.png') }); } };
      const whole = async (scope) => assert.deepEqual(await page.locator(scope).evaluateAll((all) => all.flatMap((box) => [box, ...box.querySelectorAll('*')])
        .filter((el) => el.offsetWidth && (el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).display !== 'inline' || el.getBoundingClientRect().right > innerWidth + 1)).map((el) => el.className + ': ' + el.textContent)), [], [lang, width, scope].join(' '));
      await page.emulateMedia({ colorScheme: theme });
      await page.setViewportSize({ width, height });
      await settingsTab(page, 'host');
      const lock = page.locator('[data-row="local-settings-auth"]'), remote = page.locator('[data-row="remote-settings-access"]');
      const window_ = page.locator('.sp-gate-dlg');
      const says = async (title, reason, what, result) => {
        await window_.waitFor();
        assert.equal(await window_.locator('h2').innerText(), (await t([title]))[0]);
        assert.equal(await window_.locator('.sp-gate-msg').innerText(), await page.evaluate(([reason, what, result]) => TD.t(reason) + '\n' + TD.t(result, { what: TD.t(what) }), [reason, what, result]));
        assert.deepEqual([await window_.locator('#sp-pin-input').count(), await window_.locator('#sp-otp-input').count()], [what === OTP ? 0 : 1, what === PIN ? 0 : 1]);
        assert.equal((await window_.innerText()).includes((await t(['인증 앱에 지금 보이는 6자리 코드입니다 · 방금 쓴 코드는 다시 쓸 수 없으니 다음 코드를 입력하세요']))[0]), what !== PIN);
        await whole('.sp-gate-dlg');
      };
      assert.deepEqual((await lock.innerText()).trim().split(/\n+/), await t(['설정 잠금', '이 PC의 설정을 열거나 바꿀 때 PIN이나 OTP를 묻습니다']));
      const [name, line, options] = [await t(['원격 연결 중 설정 변경']), await t(['원격으로 연결한 동안 이 PC의 설정을 바꿀 수 있는 PC를 정합니다']), await t(['모든 PC', '신뢰한 PC만', '신뢰한 PC + OTP', '허용 안 함'])];
      assert.equal(await remote.locator('.auth-kv-t').innerText(), name[0]);
      assert.equal(await remote.locator('.sp-note').first().innerText(), line[0]);
      assert.deepEqual(await remote.locator('button').allInnerTexts(), options);
      await remote.locator('[data-remote-settings-access="pausedOrLocalOnly"]').click();
      // "Not allowed" is not for ever: the line below names the way.
      const [pause] = await t(['원격 연결 중에는 설정을 열 수 없습니다 · 화면 공유를 일시 중지하거나 연결을 끊은 뒤 바꾸세요']);
      await remote.getByText(pause).waitFor();
      await lock.locator('.switch').click();
      await says('설정 잠금 켜기', '잠근 뒤에 풀 수 있는지 먼저 확인합니다.', BOTH, '{what} 입력하면 설정 잠금이 켜집니다. Windows가 관리자 권한(UAC)을 물으면 승인하세요.');
      await shot('on');
      const enter = async () => {
        await window_.locator('#sp-pin-input').fill('739154');
        await window_.locator('#sp-otp-input').fill('123456');
        await window_.locator('.btn.primary').click();
        await window_.waitFor({ state: 'detached' });
      };
      await enter();
      // The lock works at once.
      await page.locator('#settings-panel').waitFor({ state: 'detached' });
      await page.locator('#settings-btn').click();
      await says('설정 잠금 해제', LOCKED, BOTH, OPEN);
      await shot('unlock');
      await enter();
      await page.locator('#tab-host').click();
      const ways = page.locator('[data-row="local-settings-auth-mode"]');
      await ways.waitFor();
      assert.deepEqual((await ways.innerText()).trim().split(/\s*\n+\s*/), await t(['잠금 해제 방법', 'PIN', 'OTP', 'PIN + OTP']));
      await remote.evaluate((el) => el.scrollIntoView({ block: 'end' }));
      await whole('[data-row="local-settings-auth"], [data-row="local-settings-auth-mode"], [data-row="remote-settings-access"]');
      await shot('page');
      for (const [mode, what] of [['pinOnly', PIN], ['totpOnly', OTP]]) {
        await page.evaluate((mode) => {
          const gate = { state: 'authenticationRequired', pin: mode !== 'totpOnly', totp: mode !== 'pinOnly' };
          TD.settingsAccess.openGateDialog({ access: { localAuthSupported: true, policy: { revision: 1, remote: 'allowAll', local: mode }, gate, weakenGate: gate }, t: TD.t, onUnlock: async () => {}, onRecover: async () => {} });
        }, mode);
        await says('설정 잠금 해제', LOCKED, what, OPEN);
        await page.keyboard.press('Escape');
        await window_.waitFor({ state: 'detached' });
      }
      // With the settings open, only a remote connection makes the app ask again.
      await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false });
      await page.locator('[data-action=totp-disable]').click();
      await says('변경 확인', REMOTE, PIN, SAVE);
      await shot('change');
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

test('an administrator refusal asks for Windows confirmation at the affected row, not an app restart', async () => {
  const shots = process.env.TND_LOCK_SHOTS;
  const confirmation = '이 작업에는 Windows 관리자 확인(UAC)이 필요합니다. 다시 시도한 뒤 확인 창에서 허용하세요.';
  for (const lang of LANGUAGES) for (const [width, height] of [[1000, 680], [720, 480]]) {
    await withLauncher('&pin=1', async (page) => {
      const label = [lang, width].join(' ');
      await page.setViewportSize({ width, height });
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        window.refused = ['set_allow_uac_control'];
        TD.mock.invoke = async (cmd, args) => { if (refused.includes(cmd)) throw '[td:host.adminRequired] Administrator access required'; return invoke(cmd, args); };
      });
      await settingsTab(page, 'host');
      await page.locator('#sw-host').click();
      await page.locator('#sw-host[aria-checked=false]:not([aria-busy])').waitFor();
      await page.evaluate(() => { refused.push('set_host_enabled'); });
      await page.locator('#sw-host').click();
      const line = page.locator('[data-row=host] + .kv-err[role=alert]');
      await line.waitFor();
      const general = await page.evaluate(text => TD.t(text), confirmation);
      assert.equal(await line.locator('.grow').innerText(), general, label);
      assert.match(general, /UAC/, label);
      assert.doesNotMatch(general, /TailnetDesk/, label);
      assert.equal(await page.locator('#sw-host').getAttribute('aria-checked'), 'false', label);
      // Whole and on top at once, without scrolling.
      assert.equal(await line.locator('.grow').evaluate((el) => {
        const r = el.getBoundingClientRect(), pane = el.closest('.set-pane').getBoundingClientRect();
        const seen = (x, y) => el.contains(document.elementFromPoint(x, y));
        return el.scrollWidth <= el.clientWidth + 1 && r.top >= pane.top && r.bottom <= pane.bottom && seen(r.left + 3, r.top + 3) && seen(r.left + 3, r.bottom - 3);
      }), true, label);
      if (shots) await page.screenshot({ path: path.join(shots, ['ui-4-admin', lang, width].join('-') + '.png') });
      // The same instruction works for retrying, changing another option or turning hosting off.
      await page.evaluate(() => { refused.length = 1; });
      await line.locator('button').click();
      await page.locator('#sw-host[aria-checked=true]:not([aria-busy])').waitFor();
      await page.evaluate(() => { refused.push('set_host_enabled'); });
      await page.locator('#sw-allowUacControl').click();
      assert.equal(await page.locator('[data-row=allowUacControl] + .kv-err .grow').innerText(), general, label);
      await page.locator('#sw-host').click();
      assert.equal(await line.locator('.grow').innerText(), general, label);
      assert.deepEqual(await missingText(page), [], label);
    }, lang);
  }
});

// What the service asks for before it opens the settings (`evaluate_settings_gate` in crates/protocol/src/settings_gate.rs).
const askedFor = (local, remote, session, proved = {}) => {
  const need = { pin: ['pinOnly', 'pinAndTotp'].includes(local), totp: ['totpOnly', 'pinAndTotp'].includes(local) || (session && remote === 'trustedWithOtp') };
  const pin = need.pin && !proved.pin, totp = need.totp && !proved.totp;
  return session && remote === 'pausedOrLocalOnly' ? { state: 'blockedByRemote', canPause: true }
    : pin || totp ? { state: 'authenticationRequired', pin, totp, remoteSession: session } : { state: 'allowed' };
};
test('the window that asks for the PIN or OTP names what really asks', async () => {
  const LOCALS = ['off', 'pinOnly', 'totpOnly', 'pinAndTotp'], REMOTES = ['allowAll', 'trustedOnly', 'trustedWithOtp', 'pausedOrLocalOnly'];
  const table = LOCALS.flatMap((local) => REMOTES.flatMap((remote) => [false, true].map((session) => [local, remote, session, {}])));
  // The PIN of the lock was entered already: only the choice for remote connections is left.
  table.push(['pinOnly', 'trustedWithOtp', true, { pin: true }], ['pinAndTotp', 'allowAll', true, { pin: true }]);
  await withLauncher('&pin=1&totp=1', async (page) => {
    for (const [local, remote, session, proved] of table) {
      const gate = askedFor(local, remote, session, proved), asks = gate.state === 'authenticationRequired';
      const access = { support: 'supported', localAuthSupported: true, policy: { revision: 1, remote, local }, gate, mutateGate: gate, weakenGate: gate };
      const lock = asks && local !== 'off' && !(remote === 'trustedWithOtp' && proved.pin);
      const label = [local, remote, session, JSON.stringify(proved)].join(' ');
      assert.equal(await page.evaluate((access) => TD.settingsAccess.lockAsks(access), access), lock, label);
    }
    // Not known is not off.
    const gate = askedFor('off', 'trustedWithOtp', true);
    for (const policy of [undefined, {}, { local: 'later' }]) assert.equal(await page.evaluate((access) => TD.settingsAccess.lockAsks(access), { gate, policy }), true);
  });
  for (const lang of LANGUAGES) for (const [local, remote, lock] of [['off', 'trustedWithOtp', false], ['pinOnly', 'allowAll', true], ['pinOnly', 'trustedWithOtp', true]]) {
    await withLauncher('&pin=1&totp=1', async (page) => {
      const gate = askedFor(local, remote, true), label = [lang, local, remote].join(' ');
      await page.setViewportSize({ width: 360, height: 740 });
      await page.evaluate(async ([policy, gate]) => {
        const invoke = TD.mock.invoke;
        await invoke('set_settings_protection', { fromService: true, expectedRevision: 0, ...policy });
        TD.mock.invoke = async (cmd, args) => {
          const reply = await invoke(cmd, args);
          return cmd === 'get_settings_access' ? { ...reply, gate, mutateGate: gate, weakenGate: gate } : reply;
        };
      }, [{ local, remote }, gate]);
      const words = () => page.locator('.sp-gate-dlg').evaluate((dlg) => [dlg.querySelector('h2').innerText, dlg.querySelector('.sp-gate-msg').innerText.split('\n')[0], dlg.querySelector('.btn.primary').innerText]);
      const t = (list) => page.evaluate((list) => list.map((text) => TD.t(text)), list);
      const LOCK = '이 PC의 설정이 잠겨 있습니다.';
      // The settings are opened.
      await page.locator('#settings-btn').click();
      await page.locator('.sp-gate-dlg').waitFor();
      assert.deepEqual(await words(), await t(lock ? ['설정 잠금 해제', LOCK, '잠금 해제'] : ['설정 열기 전 확인', '원격 연결 중에 이 PC의 설정을 열려면 확인이 필요합니다.', '확인 후 열기']), label);
      assert.equal(await page.locator('.sp-gate-dlg').evaluate((dlg) => [...dlg.querySelectorAll('*')].filter((el) => el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).display !== 'inline').length), 0, label);
      await page.keyboard.press('Escape');
      await page.locator('.sp-gate-dlg').waitFor({ state: 'detached' });
      // The protection is changed in the launcher, without the settings.
      await page.evaluate(() => { void TD.settings.withProof(async () => { throw '[td:settings.authRequired] Settings authentication required'; }).catch(() => {}); });
      await page.locator('.sp-gate-dlg').waitFor();
      assert.deepEqual(await words(), await t(lock ? ['설정 잠금 해제', LOCK, '확인 후 적용'] : ['변경 확인', '원격 연결이 있어 한 번 더 확인합니다.', '확인 후 적용']), label);
      assert.deepEqual(await missingText(page), [], label);
    }, lang);
  }
});

test('a refused change asks for the PIN or OTP and is sent again', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('&pin=1&totp=1', async (page) => {
      await settingsTab(page, 'host');
      await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: true, remoteSession: false });
      const verify = page.locator('.sp-gate-dlg');
      await page.locator('[data-action=totp-disable]').click();
      await verify.waitFor();
      assert.equal(await verify.locator('h2').innerText(), await page.evaluate(() => TD.t('변경 확인')));
      // A wrong PIN is reported in the dialog and changes nothing.
      await verify.locator('#sp-pin-input').fill('000000');
      await verify.locator('#sp-otp-input').fill('123456');
      await verify.locator('.btn.primary').click();
      await verify.locator('.err-msg:not([hidden])').waitFor();
      assert.equal(await page.evaluate(async () => (await TD.ipc.getTotpStatus()).configured), true);
      await verify.locator('#sp-pin-input').fill('739154');
      await verify.locator('#sp-otp-input').fill('123456');
      await verify.locator('.btn.primary').click();
      await verify.waitFor({ state: 'detached' });
      await until(page, async () => !(await TD.ipc.getTotpStatus()).configured);
      assert.deepEqual(await page.evaluate(() => calls.splice(0)), ['disable_totp', ['unlock_settings', '000000', '123456'], ['unlock_settings', '739154', '123456'], 'disable_totp']);
      // The proof ends with the settings window.
      await page.keyboard.press('Escape');
      await page.waitForFunction(() => calls.includes('lock_settings'));
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* Every setting that can lower the protection has the same way through a refusal. */
test('access rules, the default policy and saved preferences ask for the proof too', async () => {
  await withLauncher('&pin=1&tsunattended=disabled', async (page) => {
    const peer = 'pL3x9ACNTRL';
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false });
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      const guarded = ['set_default_inbound_policy', 'set_peer_inbound_policy', 'set_peer_view_only', 'enable_tailscale_unattended', 'set_host_option', 'update_ui_preferences'];
      TD.mock.invoke = async (cmd, args) => {
        if (guarded.includes(cmd)) {
          calls.push(cmd);
          if (!unlocked) throw '[td:settings.authRequired] Settings authentication required';
        }
        return invoke(cmd, args);
      };
    });
    const verify = page.locator('.sp-gate-dlg');
    const changes = [
      ['host', 'enable_tailscale_unattended', () => page.locator('#btn-enable-ts-unattended').click(),
        async () => (await TD.ipc.getAppState()).host.tailscaleUnattended === 'enabled'],
      ['devices', 'set_default_inbound_policy', () => page.locator('#default-inbound-policy [data-v=alwaysApprove]').click(),
        async () => (await TD.ipc.getAppState()).deviceAccess.host.defaultInboundPolicy === 'alwaysApprove'],
      ['devices', 'set_peer_inbound_policy', () => page.locator('#peer-policy-' + peer).selectOption('trusted'),
        async (id) => ((await TD.ipc.getAppState()).deviceAccess.host.peerRules || []).some((x) => x.peerId === id && x.policy === 'trusted')],
      ['devices', 'set_peer_view_only', () => page.locator('#peer-viewonly-' + peer).click(),
        async (id) => ((await TD.ipc.getAppState()).deviceAccess.host.peerRules || []).some((x) => x.peerId === id && x.viewOnlyOnly)],
      ['system', 'set_host_option', () => page.locator('#sw-vddRemote').click(),
        async () => (await TD.ipc.getAppState()).host.allowRemoteVddControl === true],
      ['display', 'update_ui_preferences', () => page.locator('#sw-tray').click(),
        async () => (await TD.ipc.getUiPreferences()).closeToTray === false],
    ];
    for (const [tab, cmd, change, done] of changes) {
      await page.evaluate(() => { unlocked = false; calls.length = 0; });
      await settingsTab(page, tab);
      await change();
      await verify.locator('#sp-pin-input').waitFor();
      assert.equal(await page.evaluate(done, peer), false, cmd + ': nothing changed yet');
      // Another window saves something else while the PIN is typed.
      await page.evaluate(() => TD.mock.invoke('update_viewer_toolbar', { hiddenToolbarItems: ['help'] }));
      await verify.locator('#sp-pin-input').fill('739154');
      await page.keyboard.press('Enter');
      await verify.waitFor({ state: 'detached' });
      await page.waitForFunction(done, peer);
      assert.deepEqual(await page.evaluate(() => calls), [cmd, ['unlock_settings', '739154', null], cmd]);
      assert.equal(await page.locator('.kv-err').count(), 0, cmd);
      assert.deepEqual(await page.evaluate(async () => (await TD.ipc.getUiPreferences()).hiddenToolbarItems), ['help'], cmd + ': the other change stays');
      await page.evaluate(() => TD.mock.invoke('update_viewer_toolbar', { hiddenToolbarItems: [] }));
      await page.keyboard.press('Escape');
    }
    // Cancelled: the switch goes back, and trying again asks again.
    await page.evaluate(() => { unlocked = false; calls.length = 0; });
    await settingsTab(page, 'system');
    await page.locator('#sw-vddRemote').click();
    await verify.locator('#sp-pin-input').waitFor();
    await page.keyboard.press('Escape');
    await page.locator('[data-row=vddRemote] + .kv-err button').waitFor();
    assert.equal(await page.locator('#sw-vddRemote').getAttribute('aria-checked'), 'true', 'as it was saved');
    await page.locator('[data-row=vddRemote] + .kv-err button').click();
    await verify.locator('#sp-pin-input').waitFor();
  });
});

test('applying and removing a tag restriction both wait for proof and keep the old scope on cancel', async () => {
  const cmd = 'set_peer_tag_policy', office = 'nT7kQ2CNTRL';
  const off = { network: '', dnsSuffix: '', tags: [], blockedTags: [], disabled: false };
  const on = { network: 'shrimp-home.ts.net', dnsSuffix: 'shrimp-home.ts.net', tags: ['tag:office'], blockedTags: [], disabled: false };
  const inactive = { ...on, inactiveTags: ['tag:office'] }, suspended = { ...on, disabled: true };
  const row = '.peer-tag-row[data-tag="tag:office"] ';
  const changes = [
    [off, on, '#add-peer-tag'],
    [on, inactive, row + '.peer-tag-enabled'],
    [inactive, on, row + '.peer-tag-enabled'],
    [on, suspended, '#peer-tag-toggle'],
    [suspended, on, '#peer-tag-toggle'],
    [on, off, row + '.peer-tag-del'],
  ];
  for (const paused of [false, true]) await withLauncher(paused ? '&pin=1&totp=1' : '&pin=1', async (page) => {
    const saved = () => page.evaluate(async () => (await TD.ipc.getAppState()).deviceAccess.host.peerTagPolicy);
    const verify = page.locator('.sp-gate-dlg'), pin = verify.locator('#sp-pin-input');
    if (paused) {
      // Untrusted control is paused. Opening is allowed but weakening needs both configured factors.
      await setPolicy(page, 'trustedOnly');
      await page.evaluate(id => TD.mock.simulateHost(id, { privacyPaused: true }), office);
      await page.locator('#host-privacy-btn[aria-pressed=true]').waitFor();
    } else {
      await page.evaluate(() => TD.mock.invoke('set_settings_protection',
        { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' }));
      await page.locator('#settings-btn').click();
      await pin.fill('739154');
      await page.keyboard.press('Enter');
      await page.locator('#tab-devices').click();
    }
    await holdReplies(page);
    const sent = () => page.evaluate(cmd => window.sent.filter(c => c === cmd || c === 'unlock_settings'), cmd);
    for (const [before, after, control] of changes) {
      if (paused) await settingsTab(page, 'devices');
      if (before === off) await page.locator('#peer-tag-allow').fill('tag:office');
      const preview = await page.locator('#peer-tag-preview').innerText();
      const request = async () => {
        await page.evaluate(() => { window.sent.length = 0; });
        await page.locator(control).click();
      };
      await request();
      if (paused) {
        await pin.waitFor();
        // This refusal precedes the write. Do not hide the PCs or reread the app before asking for proof.
        const attempts = await page.evaluate(cmd => window.sent.slice(window.sent.indexOf(cmd)), cmd);
        assert(!attempts.includes('get_app_state'), 'an authentication challenge is not an uncertain save');
        assert.equal(await page.locator('#list > .prow[data-peer]').count(), before === on ? 1 : 5);
        assert.equal(await page.locator('#peer-tag-preview').innerText(), preview, 'a pending proof does not change the preview');
        assert.deepEqual(await saved(), before);
        await page.keyboard.press('Escape');
        await verify.waitFor({ state: 'detached' });
        await page.locator('#peer-tag-access .kv-err').waitFor();
        assert.deepEqual(await saved(), before, 'cancelling did not change access');
        assert.deepEqual(await sent(), [cmd]);
        await request();
        await pin.fill('739154');
        await verify.locator('#sp-otp-input').fill('123456');
        await page.keyboard.press('Enter');
        await verify.waitFor({ state: 'detached' });
      }
      await page.waitForFunction(n => document.querySelectorAll('#list > .prow[data-peer]').length === n, after === on ? 1 : 5);
      await page.locator('#peer-tag-allow:enabled').waitFor();
      assert.deepEqual(await saved(), after);
      if (after !== off) {
        assert.equal(await page.locator(row + '.peer-tag-enabled').getAttribute('aria-checked'), String(after !== inactive));
        assert.equal(await page.locator('#peer-tag-toggle').getAttribute('aria-checked'), String(after !== suspended));
      }
      assert.deepEqual(await sent(), paused ? [cmd, 'unlock_settings', cmd] : [cmd]);
      assert.deepEqual((await toastTexts(page)).filter(text => text.includes('태그')), []);
      assert.equal(await page.evaluate(async () => TD.settings.isOpen() && (await TD.ipc.getSettingsAccess()).leaseActive), true,
        'saving preserves the local unlock and keeps the sheet open');
      if (paused || after === off) {
        await page.keyboard.press('Escape');
        await page.waitForFunction(async () => !TD.settings.isOpen() && !(await TD.ipc.getSettingsAccess()).leaseActive);
      }
    }
    assert.deepEqual(await page.evaluate(() => TD.mock.accessCalls.map(c => c.policy)), changes.map(([, after]) => after));
    if (!paused) {
      // An unlock issued to a connected viewer, unlike the local one, must end at the save.
      const access = await page.evaluate(async ([id, policy]) => {
        TD.mock.simulateHost(id);
        await TD.mock.invoke('unlock_settings', { fromService: true, pin: '739154' });
        await TD.ipc.setPeerTagPolicy(policy);
        return TD.ipc.getSettingsAccess();
      }, [office, on]);
      assert.equal(access.gate.state, 'authenticationRequired');
      assert(!access.leaseActive);
    }
  });
});

test('without a proof the refused change stays refused and nothing is left unlocked', async () => {
  const pinSet = (page) => page.evaluate(async () => (await TD.ipc.getAppState()).host.unattendedPinConfigured);
  const removePin = (page) => page.locator('button[aria-label="무인 PIN 해제"]').click();
  const refused = (page) => page.locator('.toasts .toast.err', { hasText: '등록해 둔 PIN이나 OTP를 입력해야 합니다' }).waitFor();
  const onlyPin = { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false };
  // Cancelled.
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await refuseUntilProved(page, onlyPin);
    await removePin(page);
    await page.locator('.sp-gate-dlg #sp-pin-input').waitFor();
    assert.equal(await page.locator('.sp-gate-dlg #sp-otp-input').count(), 0);
    await page.keyboard.press('Escape');
    await refused(page);
    assert.deepEqual(await page.evaluate(() => calls), ['set_unattended_pin']);
    assert.equal(await pinSet(page), true);
  });
  // Cancelled while the PIN was being checked: it may still succeed, so it is locked again.
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await refuseUntilProved(page, onlyPin);
    await page.evaluate(() => { holdUnlock = true; });
    await removePin(page);
    await page.locator('.sp-gate-dlg #sp-pin-input').fill('739154');
    await page.keyboard.press('Enter');
    await page.waitForFunction(() => typeof holdUnlock === 'function');
    await page.keyboard.press('Escape');
    await refused(page);
    await page.evaluate(() => holdUnlock());
    await page.waitForFunction(() => calls.includes('lock_settings'));
    assert.deepEqual(await page.evaluate(() => [calls, unlocked]), [['set_unattended_pin', ['unlock_settings', '739154', null], 'lock_settings'], false]);
    assert.equal(await pinSet(page), true);
  });
  // A gate that a PIN cannot open, or none at all, is only reported.
  for (const need of [undefined, { state: 'unavailable' }, { state: 'blockedByRemote', canPause: true }, { state: 'authenticationRequired', pin: false, totp: false }]) {
    await withLauncher('&pin=1', async (page) => {
      await settingsTab(page, 'host');
      await refuseUntilProved(page, need);
      await removePin(page);
      await refused(page);
      assert.equal(await page.locator('.sp-gate-dlg').count(), 0);
      assert.deepEqual(await page.evaluate(() => calls), ['set_unattended_pin']);
    });
  }
});

/* The window that asked for the change was closed first: the user gave the change up, so no PIN is asked for it. */
test('closing the PIN or OTP window ends the proof it had started', async () => {
  const both = { state: 'authenticationRequired', pin: true, totp: true, remoteSession: false };
  const start = async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
  };
  const openPin = async (page) => {
    await page.locator('button[aria-label="무인 PIN 변경"]').click();
    for (const input of await page.locator('.dlg .field.pin').all()) await input.fill('739154');
    await page.keyboard.press('Enter');
  };
  // The registration was allowed, its confirmation is refused.
  const openTotp = async (page) => {
    await page.evaluate(() => { unlocked = true; });
    await page.locator('[data-action=totp-setup]').first().click();
    await page.locator('.auth-totp-modal').waitFor();
    await page.evaluate(() => { unlocked = false; calls.length = 0; });
    await page.locator('.auth-totp-modal input[inputmode=numeric]').fill('123456');
    await page.keyboard.press('Enter');
  };
  const windows = (page) => page.evaluate(() => document.querySelectorAll('.dlg-back > .dlg').length);
  for (const [cmd, open] of [['set_unattended_pin', openPin], ['confirm_totp_setup', openTotp]]) {
    // Closed while the first answer is on its way.
    await withLauncher('&pin=1&totp=1', async (page) => {
      await refuseUntilProved(page, both);
      await start(page);
      await page.evaluate((c) => { hold[c] = true; }, cmd);
      await open(page);
      await page.waitForFunction((c) => waiting[c]?.length === 1, cmd);
      await page.keyboard.press('Escape');
      await page.evaluate((c) => release(c), cmd);
      await page.waitForTimeout(200);
      assert.equal(await page.locator('.sp-gate-dlg').count(), 0, cmd);
      assert.equal(await windows(page), 1, 'only the settings are open');
      assert.deepEqual(await page.evaluate(() => calls), [cmd]);
    });
    // Closed while the reason is being read.
    await withLauncher('&pin=1&totp=1', async (page) => {
      await refuseUntilProved(page, both);
      await start(page);
      await page.evaluate(() => { hold.get_settings_access = true; });
      await open(page);
      await page.waitForFunction(() => waiting.get_settings_access?.length === 1);
      await page.keyboard.press('Escape');
      await page.evaluate(() => release('get_settings_access'));
      await page.waitForTimeout(200);
      assert.equal(await page.locator('.sp-gate-dlg').count(), 0, cmd);
      assert.deepEqual(await page.evaluate(() => calls), [cmd]);
    });
    // Closed behind the proof while it was being checked: locked again, and the change is not sent.
    await withLauncher('&pin=1&totp=1', async (page) => {
      await refuseUntilProved(page, both);
      await start(page);
      await page.evaluate(() => { holdUnlock = true; });
      await open(page);
      await page.locator('.sp-gate-dlg #sp-pin-input').fill('739154');
      await page.locator('.sp-gate-dlg #sp-otp-input').fill('123456');
      await page.keyboard.press('Enter');
      await page.waitForFunction(() => typeof holdUnlock === 'function');
      await page.evaluate(() => [...document.querySelectorAll('.dlg-back')].at(-2).querySelector('.dlg-x').click());
      await page.evaluate(() => holdUnlock());
      await page.waitForFunction(() => calls.includes('lock_settings'));
      await page.waitForTimeout(200);
      assert.deepEqual(await page.evaluate(() => [calls, unlocked]), [[cmd, ['unlock_settings', '739154', '123456'], 'lock_settings'], false]);
      assert.equal(await windows(page), 1);
    });
  }
});

test('blocking a PC from the security records asks for the proof too', async () => {
  const peer = 'pL3x9ACNTRL';
  const policy = (page) => page.evaluate(async (id) => (await TD.ipc.getAppState()).deviceAccess.host.peerRules?.find((x) => x.peerId === id)?.policy || 'default', peer);
  await withLauncher('&pin=1', async (page) => {
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['set_peer_inbound_policy']);
    await settingsTab(page, 'security');
    await page.locator('.sr-panel button[data-tab=alerts]').click();
    await page.locator('.sr-row', { hasText: 'STUDY-LAPTOP' }).locator('.sr-row-hit').click();
    // Block it, then allow it again.
    for (const [from, to] of [['default', 'blocked'], ['blocked', 'default']]) {
      await page.evaluate(() => { unlocked = false; calls.length = 0; });
      await page.locator('.sr-modal-block').click();
      if (to === 'blocked') await page.locator('.sr-confirm-ok').click();
      await page.locator('.sp-gate-dlg #sp-pin-input').waitFor();
      assert.equal(await policy(page), from, 'nothing changed yet');
      await page.locator('.sp-gate-dlg #sp-pin-input').fill('739154');
      await page.keyboard.press('Enter');
      await page.waitForFunction(() => calls.length === 3);
      assert.deepEqual(await page.evaluate(() => calls), ['set_peer_inbound_policy', ['unlock_settings', '739154', null], 'set_peer_inbound_policy']);
      assert.equal(await policy(page), to);
      await page.locator('.sp-gate-dlg').waitFor({ state: 'detached' });
    }
  });
});

/* Any redraw of the list closes the menu, so it is opened again until the item could be clicked. */
const pickInMenu = async (page, peer, id) => {
  do await page.locator('#list > .prow[data-peer="' + peer + '"] .cell-name').click({ button: 'right' });
  while (!await page.evaluate((item) => { const el = document.getElementById(item); el?.click(); return !!el; }, id));
};

test('hiding and showing PCs from the launcher wait for proof and do nothing on cancel', async () => {
  await withLauncher('&pin=1', async (page) => {
    const id = 'rP5m2DCNTRL';
    const row = page.locator('#list > .prow[data-peer="' + id + '"]');
    const verify = page.locator('.sp-gate-dlg'), pin = verify.locator('#sp-pin-input');
    const hidden = () => page.evaluate(async () => (await TD.ipc.getUiPreferences()).hiddenPeerIds);
    await page.evaluate(() => TD.mock.invoke('set_settings_protection',
      { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' }).then(() => TD.mock.invoke('lock_settings')));
    const mutations = () => page.evaluate(() => TD.mock.hiddenCalls.map(c => c.cmd));
    const tryChange = async (cmd, action, accept) => {
      const before = await hidden(), saved = await mutations();
      await action();
      await pin.waitFor();
      assert.deepEqual(await hidden(), before);
      assert.deepEqual(await mutations(), saved);
      if (accept) {
        await pin.fill('739154');
        await page.keyboard.press('Enter');
        await page.waitForFunction(count => TD.mock.hiddenCalls.length > count, saved.length);
        assert.deepEqual(await mutations(), [...saved, cmd]);
      } else {
        await page.keyboard.press('Escape');
        await page.locator('.toasts .toast.err', { hasText: '등록해 둔 PIN이나 OTP를 입력해야 합니다' }).waitFor();
        assert.deepEqual(await mutations(), saved);
        assert.deepEqual(await hidden(), before);
      }
      await verify.waitFor({ state: 'detached' });
      await page.waitForFunction(async () => (await TD.ipc.getSettingsAccess()).gate.state === 'authenticationRequired');
    };
    const hide = async () => {
      await row.locator('.cell-name').click({ button: 'right' });
      await page.locator('#row-ctx').getByRole('menuitem', { name: '목록에서 숨기기' }).click();
    };
    await tryChange('set_peer_hidden', hide, false);
    await tryChange('set_peer_hidden', hide, true);
    assert.deepEqual(await hidden(), [id]);
    await page.locator('#hidden-toggle').click();
    await tryChange('set_peer_hidden', () => row.locator('[data-fk="' + id + ':unhide"]').click(), false);
    const showAll = () => page.locator('#hidden-restore-all').click();
    await tryChange('set_hidden_peers', showAll, false);
    await tryChange('set_hidden_peers', showAll, true);
    assert.deepEqual(await hidden(), []);
    assert.equal(await row.locator('[data-fk="' + id + ':connect"]').isVisible(), true);
  });
});

/* The menu of the PC list changes the same rules without the settings. What it unlocks is locked again at once. */
test('the menu of a PC asks for the proof and leaves nothing unlocked', async () => {
  const peer = 'pL3x9ACNTRL';
  const onlyPin = { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false };
  const guarded = ['set_peer_inbound_policy', 'set_peer_view_only'];
  const proof = ['unlock_settings', '739154', null];
  const rule = (page) => page.evaluate(async (id) => {
    const found = (await TD.ipc.getAppState()).deviceAccess.host.peerRules?.find((x) => x.peerId === id);
    return [found?.policy || 'default', !!found?.viewOnlyOnly];
  }, peer);
  const pick = (page, id) => pickInMenu(page, peer, id);
  const pin = page => page.locator('.sp-gate-dlg #sp-pin-input');
  const refused = (page) => page.locator('.toasts .toast.err', { hasText: '등록해 둔 PIN이나 OTP를 입력해야 합니다' }).waitFor();
  for (const locked of [false, true]) {
    await withLauncher('&pin=1', async (page) => {
      // Also with the settings themselves locked by the PIN.
      if (locked) await page.evaluate(() => TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' }).then(() => TD.mock.invoke('lock_settings')));
      await refuseUntilProved(page, onlyPin, guarded);
      for (const [id, cmd, want] of [['ctx-trust', guarded[0], ['trusted', false]], ['ctx-viewonly', guarded[1], ['trusted', true]]]) {
        const before = await rule(page);
        await page.evaluate(() => { calls.length = 0; });
        await pick(page, id);
        await pin(page).waitFor();
        assert.deepEqual(await rule(page), before, 'nothing changed yet');
        await pin(page).fill('739154');
        await page.keyboard.press('Enter');
        await page.waitForFunction(() => calls.includes('lock_settings'));
        assert.deepEqual(await page.evaluate(() => [calls, unlocked]), [[cmd, proof, cmd, 'lock_settings'], false], id);
        assert.deepEqual(await rule(page), want);
        await page.locator('.sp-gate-dlg').waitFor({ state: 'detached' });
        assert.equal(await page.evaluate(() => TD.settings.isOpen()), false);
      }
      // Cancelled.
      await page.evaluate(() => { calls.length = 0; });
      await pick(page, 'ctx-block');
      await pin(page).waitFor();
      await page.keyboard.press('Escape');
      await refused(page);
      assert.deepEqual(await page.evaluate(() => calls), [guarded[0]]);
      assert.deepEqual(await rule(page), ['trusted', true]);
    });
  }
  // The change fails after the unlock: locked again all the same.
  await withLauncher('&pin=1', async (page) => {
    await refuseUntilProved(page, onlyPin, guarded);
    await pick(page, 'ctx-block');
    await pin(page).fill('739154');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => { if (cmd === 'set_peer_inbound_policy') throw '[td:peer.policyUnavailable] Access rule could not be saved'; return invoke(cmd, args); };
    });
    await page.keyboard.press('Enter');
    await page.waitForFunction(() => calls.includes('lock_settings'));
    assert.equal(await page.evaluate(() => unlocked), false);
    await page.locator('.toasts .toast.err').waitFor();
    assert.deepEqual(await rule(page), ['default', false]);
  });
  // A gate that a PIN cannot open is only reported. So is a change whose answer arrives when the settings are open.
  await withLauncher('&pin=1', async (page) => {
    await refuseUntilProved(page, { state: 'blockedByRemote', canPause: true }, guarded);
    await pick(page, 'ctx-block');
    await refused(page);
    assert.equal(await page.locator('.sp-gate-dlg').count(), 0);
  });
  await withLauncher('&pin=1', async (page) => {
    await refuseUntilProved(page, onlyPin, guarded);
    await holdReplies(page);
    await page.evaluate(() => { hold.set_peer_inbound_policy = true; });
    await pick(page, 'ctx-block');
    await page.waitForFunction(() => waiting.set_peer_inbound_policy?.length === 1);
    await settingsTab(page, 'devices');
    await page.evaluate(() => release('set_peer_inbound_policy'));
    await refused(page);
    assert.equal(await page.locator('.sp-gate-dlg').count(), 0);
    assert.deepEqual(await page.evaluate(() => calls), [guarded[0]]);
  });
});

/* The PIN or OTP was asked for while the page showed a pause. If that is over, the service checks nothing: it was no wrong PIN. */
test('an unlock names the pause that was on show, and one that is over is not a wrong PIN', async () => {
  const peer = 'pL3x9ACNTRL';
  const MOVED = '그사이 연결 상태가 바뀌어 PIN이나 OTP를 확인하지 않았습니다';
  const WRONG = /맞지 않|틀리|켜지 않았습니다/;
  const lock = '[data-row=local-settings-auth] .switch';
  const verify = (page) => page.locator('.sp-gate-dlg #sp-pin-input');
  const enter = async (page) => { await verify(page).fill('739154'); await page.keyboard.press('Enter'); };
  const need = { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false };
  // Where it is asked for, and how to tell that it went through.
  const places = {
    gate: {
      before: (page) => page.evaluate(async () => {
        await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
        await TD.mock.invoke('lock_settings');
      }),
      ask: (page) => page.locator('#settings-btn').click(),
      done: (page) => page.waitForFunction(() => TD.settings.isOpen()),
      // What is needed now: the settings are still locked, and the window is a new one.
      moved: async (page) => { await verify(page).waitFor(); assert.equal(await verify(page).inputValue(), ''); assert.equal(await page.evaluate(() => TD.settings.isOpen()), false); },
      again: () => {},
    },
    change: {
      before: async (page) => { await refuseUntilProved(page, need, ['set_auto_lock_on_disconnect']); await settingsTab(page, 'host'); },
      ask: (page) => page.locator('#sw-autoLockOnDisconnect').click(),
      done: (page) => page.waitForFunction(() => calls.length === 3 && !document.querySelector('#sw-autoLockOnDisconnect[aria-busy]')),
      moved: async (page) => {
        await page.locator('[data-row=autoLockOnDisconnect] + .kv-err', { hasText: MOVED }).waitFor();
        assert.equal(await page.evaluate(() => calls.length), 2, 'the change is not sent again');
      },
      again: async (page) => { await page.evaluate(() => { calls.length = 0; }); await page.locator('[data-row=autoLockOnDisconnect] + .kv-err button').click(); },
    },
    lock: {
      before: (page) => settingsTab(page, 'host'),
      ask: (page) => page.locator(lock).click(),
      done: (page) => page.locator('.toasts .toast-message', { hasText: '설정 보호를 저장했습니다' }).waitFor(),
      // The PC controls this one again, and then the lock cannot be turned on at all.
      moved: async (page) => { await page.locator(lock + '[aria-checked=false]:disabled').waitFor(); },
    },
  };
  for (const [name, { before, ask, done, moved, again }] of Object.entries(places)) for (const how of ['paused', 'legacy', 'resumed', 'unknown', 'over']) {
    if ((how === 'resumed' && !again) || (how === 'unknown' && name !== 'gate')) continue;
    await withLauncher('&pin=1' + (how === 'legacy' ? '&hostpause=legacy' : ''), async (page) => {
      const label = name + ' ' + how;
      await page.evaluate((peer) => TD.mock.simulateHost(peer, { privacyPaused: true }), peer);
      if (how === 'resumed') await page.evaluate(() => TD.mock.simulateHostPrivacy(null, false)); // its number stays
      await page.locator(`#host-privacy-btn[aria-pressed="${how !== 'resumed'}"]`).waitFor();
      const number = await page.evaluate(() => TD.launcherState().hostSession.pause ?? null);
      assert.equal(number !== null, how !== 'legacy');
      await before(page);
      if (how === 'unknown') { // the service does not answer: the page does not say that sharing is paused
        await page.evaluate(() => TD.mock.simulateUnchecked(true));
        await page.locator('#host-privacy-btn[aria-pressed="false"]').waitFor();
      }
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        window.pauses = [];
        TD.mock.invoke = (cmd, args) => { if (cmd === 'unlock_settings') pauses.push(args.pause); return invoke(cmd, args); };
      });
      const pauses = () => page.evaluate(() => window.pauses);
      await ask(page);
      await verify(page).waitFor();
      if (how !== 'over') {
        await enter(page);
        await done(page);
        assert.deepEqual(await pauses(), [how === 'paused' ? number : null], label);
        return;
      }
      await page.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
      await enter(page);
      const told = page.locator('.toasts .toast-message, .kv-err', { hasText: MOVED });
      await told.first().waitFor();
      await moved(page);
      assert.deepEqual(await pauses(), [number], label);
      assert.doesNotMatch(await page.evaluate(() => document.body.innerText), WRONG, label);
      assert.equal(await page.evaluate(() => TD.launcherState().hostSession.privacyPaused), false, label);
      if (!again) return;
      // The next attempt belongs to what is on show now.
      await again(page);
      await enter(page);
      await done(page);
      assert.deepEqual(await pauses(), [number, null], label);
      assert.deepEqual(await missingText(page), []);
    });
  }
});

test('only UAC control prompts on an administrator host; clipboard sharing and VDD still check the shown state', async () => {
  const TIP = '바꾸려면 Windows 관리자 확인(UAC)이 필요합니다';
  const options = [['display', 'clipShare', 'shareClipboardToViewer'], ['system', 'vddAuto', 'autoCreateVddOnHeadless'], ['system', 'vddRemote', 'allowRemoteVddControl'],
    ['system', 'vddCleanup', 'cleanupTempVddOnDisconnect'], ['host', 'allowUacControl', 'allowUacControl']];
  const others = { host: ['host', 'allowHostCurtain', 'autoLockOnDisconnect', 'allowGhostPointer', 'preLoginAccess', 'firewall'], system: ['allowHevc'], display: ['tray'] };
  const row = (page, id) => page.locator(`.set-pane .kv[data-row="${id}"]`);
  const goTo = async (page, tab) => { if (await page.evaluate(() => TD.settings.isOpen())) await page.locator('#tab-' + tab).click(); else await settingsTab(page, tab); };
  const shields = (page, id) => row(page, id).locator('.needs-admin .i-shield').count();
  const checked = (page, id) => page.locator('#sw-' + id).getAttribute('aria-checked');
  // As today without the field, and when it is false.
  for (const field of [undefined, false]) await withLauncher('', async (page) => {
    if (field === false) await page.evaluate(() => { const invoke = TD.mock.invoke; TD.mock.invoke = async (cmd, args) => { const reply = await invoke(cmd, args); if (cmd === 'get_app_state') reply.host.optionsNeedConfirmation = false; return reply; }; });
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.sent = [];
      TD.mock.invoke = (cmd, args) => { if (/^set_(host_option|allow_uac_control)$/.test(cmd)) sent.push([args.option || 'allowUacControl', args.enabled, 'state' in args]); return invoke(cmd, args); };
    });
    for (const [tab, id, option] of options) {
      await goTo(page, tab);
      assert.deepEqual([await shields(page, id), await page.locator('#sw-' + id).getAttribute('data-tip')], [0, null], id);
      const was = await checked(page, id) === 'true';
      await page.locator('#sw-' + id).click();
      await page.locator(`#sw-${id}[aria-checked=${!was}]:not([aria-busy])`).waitFor();
      assert.deepEqual(await page.evaluate(() => sent.splice(0)), [[option, !was, false]], 'no state is sent');
    }
    assert.equal(await page.evaluate(() => TD.mock.uacAsked || 0), 0);
  });
  await withLauncher('&adminhost=1', async (page) => {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.sent = [];
      window.reads = 0;
      TD.mock.uacMs = 0;
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'get_app_state') reads += 1;
        if (/^set_(host_option|allow_uac_control)$/.test(cmd)) sent.push([args.option || 'allowUacControl', args.enabled, args.state]);
        return invoke(cmd, args);
      };
    });
    const state = (option) => page.evaluate(async (option) => (await TD.ipc.getAppState()).host[option], option);
    const error = (id) => page.locator(`.kv[data-row="${id}"] + .kv-err`);
    for (const [tab, id, option] of options) {
      await goTo(page, tab);
      const sw = page.locator('#sw-' + id);
      for (const other of others[tab]) assert.equal(await shields(page, other), 0, other + ' needs no administrator');
      const was = await state(option), before = await checked(page, id);
      assert.equal(String(was), before);
      if (id !== 'allowUacControl') {
        assert.deepEqual([await shields(page, id), await sw.getAttribute('data-tip')], [0, null], id);
        for (const enabled of [!was, was]) {
          const shown = await state('state');
          assert.ok(shown, id);
          await sw.click();
          await page.locator(`#sw-${id}[aria-checked=${enabled}]:not([aria-busy])`).waitFor();
          assert.deepEqual(await page.evaluate(() => sent.splice(0)), [[option, enabled, shown]], id);
          assert.equal(await state(option), enabled, id);
          assert.equal(await page.evaluate(() => TD.mock.uacAsked || 0), 0, id);
        }
        continue;
      }
      assert.equal(await shields(page, id), 1, id);
      const colours = await row(page, id).locator('.needs-admin').evaluate((el) => {
        const probe = document.createElement('i');
        const as = (name) => { probe.style.color = `var(${name})`; return getComputedStyle(probe).color; };
        el.parentElement.append(probe);
        // The row has the same quiet colour, so give it another one: the shield needs its own.
        el.parentElement.style.color = 'var(--fg)';
        const got = [getComputedStyle(el).color, as('--fg2'), as('--fg')];
        probe.remove();
        el.parentElement.style.color = '';
        return got;
      });
      assert.equal(colours[0], colours[1], 'the quieter text colour');
      assert.notEqual(colours[1], colours[2]);
      assert.equal(await sw.getAttribute('data-tip'), TIP);
      assert.ok(!(await sw.getAttribute('aria-label')).includes(TIP), 'the name stays');
      const shown = await state('state');
      const preLogin = await row(page, 'preLoginAccess').innerText();
      // The prompt is open: nothing says yet that it is done, and a second press sends nothing.
      const press = async (answer) => {
        await page.evaluate(() => { sent.length = 0; reads = 0; TD.mock.uacAsked = 0; TD.mock.uac = new Promise((done) => { window.answer = done; }); });
        await sw.click();
        await page.locator(`#sw-${id}[aria-busy=true]:disabled`).waitFor();
        await page.waitForFunction(() => TD.mock.uacAsked === 1);
        await page.evaluate((id) => document.getElementById('sw-' + id).click(), id);
        assert.equal(await page.evaluate(() => sent.length), 1, id);
        assert.equal(await page.locator('.toasts .toast.ok').count(), 0, id);
        assert.equal(await state(option), was, id);
        await page.evaluate((answer) => { reads = 0; window.answer(answer); }, answer);
        await page.locator(`#sw-${id}:not([aria-busy])`).waitFor();
      };
      await press('no');
      await error(id).filter({ hasText: '관리자 권한 확인(UAC)을 취소했습니다' }).waitFor();
      assert.deepEqual([await checked(page, id), await state(option)], [before, was], id);
      assert.deepEqual(await page.evaluate(() => sent), [[option, !was, shown]], 'it names the state that was on show');
      await page.waitForFunction(() => reads > 0);
      // Another try is a click of its own.
      assert.equal(await error(id).getByRole('button').count(), 1);
      await press('unclear');
      await error(id).filter({ hasText: '설정이 바뀌었는지 확인하지 못했습니다' }).waitFor();
      assert.equal(await error(id).getByRole('button').count(), 0);
      await page.waitForFunction(() => reads > 0);
      assert.equal(await checked(page, id), before, id);
      assert.equal(await row(page, 'preLoginAccess').innerText(), preLogin);
      // It was changed after all: the reading shows it.
      await press('lost');
      await page.locator(`#sw-${id}[aria-checked=${!was}]:not([aria-busy])`).waitFor();
      assert.equal(await state(option), !was);
      await page.evaluate(() => { TD.mock.uac = 'yes'; });
      await sw.click();
      await page.locator(`#sw-${id}[aria-checked=${was}]:not([aria-busy])`).waitFor();
      assert.equal(await error(id).count(), 0, id);
      // Something else was changed while the prompt was open.
      await page.evaluate(() => { sent.length = 0; TD.mock.uacAsked = 0; TD.mock.uac = new Promise((done) => { window.answer = done; }); });
      await sw.click();
      await page.waitForFunction(() => TD.mock.uacAsked === 1);
      await page.evaluate(async () => { await TD.mock.invoke('set_auto_lock_on_disconnect', { enabled: !(await TD.ipc.getAppState()).host.autoLockOnDisconnect }); answer('yes'); });
      await error(id).filter({ hasText: '그사이 설정이 바뀌어 적용하지 않았습니다' }).waitFor();
      assert.equal(await error(id).getByRole('button').count(), 0);
      assert.deepEqual([await checked(page, id), await state(option)], [before, was], id);
    }
    assert.deepEqual(await missingText(page), []);
  });
});

test('rapid administrator display and clipboard changes advance only through their own confirmed saves', async () => {
  await withLauncher('&adminhost=1', async (page) => {
    await settingsTab(page, 'system');
    const options = [
      ['vddAuto', 'autoCreateVddOnHeadless'], ['vddRemote', 'allowRemoteVddControl'],
      ['vddCleanup', 'cleanupTempVddOnDisconnect'], ['clipShare', 'shareClipboardToViewer'],
    ];
    const before = await page.evaluate(async () => {
      const invoke = TD.mock.invoke;
      window.presses = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'set_host_option') return invoke(cmd, args);
        const press = { ...args };
        presses.push(press);
        if (presses.length === 1) await new Promise(resolve => { window.sendFirst = resolve; });
        const host = await invoke(cmd, args);
        press.after = host.state;
        return host;
      };
      return (await TD.ipc.getAppState()).host;
    });
    for (const [id] of options) {
      if (id === 'clipShare') await page.locator('#tab-display').click();
      await page.locator('#sw-' + id).click();
      await page.locator(`#sw-${id}[aria-busy=true]:disabled`).waitFor();
    }
    assert.equal(await page.evaluate(() => presses.length), 1);
    await page.evaluate(() => sendFirst());
    await page.locator('#sw-clipShare:not([aria-busy])').waitFor();
    const { host, uiPreferences } = await page.evaluate(() => TD.ipc.getAppState());
    const sent = await page.evaluate(() => presses);
    assert.deepEqual(sent.map(p => p.option), options.map(([, field]) => field));
    for (const [i, [id, field]] of options.entries()) {
      assert.equal(sent[i].state, i ? sent[i - 1].after : before.state, field);
      assert.equal(host[field], !before[field], field);
      assert.equal(uiPreferences[field], host[field], field);
      if (id !== 'clipShare') await page.locator('#tab-system').click();
      else await page.locator('#tab-display').click();
      assert.equal(await page.locator('#sw-' + id).getAttribute('aria-checked'), String(host[field]));
      assert.equal(await page.locator(`[data-row=${id}] + .kv-err`).count(), 0);
    }
    assert.equal(await page.evaluate(() => TD.mock.uacAsked || 0), 0);
  });
});

test('queued display changes never adopt a host setting changed elsewhere during the first save', async () => {
  await withLauncher('&adminhost=1', async (page) => {
    await settingsTab(page, 'system');
    const before = await page.evaluate(async () => {
      const invoke = TD.mock.invoke;
      window.presses = [];
      const host = (await TD.ipc.getAppState()).host;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'set_host_option') return invoke(cmd, args);
        presses.push(args.option);
        if (presses.length !== 1) return invoke(cmd, args);
        await new Promise(resolve => { window.sendFirst = resolve; });
        await invoke(cmd, args);
        // The readback includes an unrelated change made before the first answer.
        return invoke('set_allow_ghost_pointer', { enabled: !host.allowGhostPointer });
      };
      return host;
    });
    await page.locator('#sw-vddAuto').click();
    await page.locator('#sw-vddRemote').click();
    await page.evaluate(() => sendFirst());
    const error = page.locator('[data-row=vddRemote] + .kv-err');
    await error.filter({ hasText: '그사이 설정이 바뀌어 적용하지 않았습니다' }).waitFor();
    assert.equal(await error.getByRole('button').count(), 0);
    const host = await page.evaluate(async () => (await TD.ipc.getAppState()).host);
    assert.equal(host.autoCreateVddOnHeadless, !before.autoCreateVddOnHeadless);
    assert.equal(host.allowGhostPointer, !before.allowGhostPointer);
    assert.equal(host.allowRemoteVddControl, before.allowRemoteVddControl);
    assert.deepEqual(await page.evaluate(() => presses), ['autoCreateVddOnHeadless']);
    assert.equal(await page.evaluate(() => TD.mock.uacAsked || 0), 0);
    await page.locator('#sw-vddRemote').click();
    await page.locator(`#sw-vddRemote[aria-checked=${!before.allowRemoteVddControl}]:not([aria-busy])`).waitFor();
    assert.equal(await error.count(), 0);
  });
});

test('a clipboard change keeps the original administrator state through PIN verification and rejects stale writes without UAC', async () => {
  await withLauncher('&adminhost=1&pin=1', async (page) => {
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['set_host_option']);
    await settingsTab(page, 'display');
    const before = await page.evaluate(async () => {
      const invoke = TD.mock.invoke;
      window.presses = [];
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'set_host_option') presses.push(args.state);
        return invoke(cmd, args);
      };
      return (await TD.ipc.getAppState()).host;
    });
    await page.locator('#sw-clipShare').click();
    const pin = page.locator('.sp-gate-dlg #sp-pin-input');
    await pin.waitFor();
    await page.evaluate(enabled => TD.mock.invoke('set_allow_ghost_pointer', { enabled }), !before.allowGhostPointer);
    await pin.fill('739154');
    await page.keyboard.press('Enter');
    const error = page.locator('[data-row=clipShare] + .kv-err');
    await error.filter({ hasText: '그사이 설정이 바뀌어 적용하지 않았습니다' }).waitFor();
    assert.equal(await error.getByRole('button').count(), 0);
    assert.deepEqual(await page.evaluate(() => presses), [before.state, before.state]);
    assert.equal(await page.evaluate(() => TD.mock.uacAsked || 0), 0);
    assert.equal(await page.evaluate(async () => (await TD.ipc.getAppState()).host.shareClipboardToViewer), before.shareClipboardToViewer);
    assert.equal(await page.locator('#sw-clipShare').getAttribute('aria-checked'), String(before.shareClipboardToViewer));
  });
});

/* Nobody knows what came of the prompt, and the one reading after it cannot be used. No event follows. */
test('after an unclear answer the host is read until it is known', async () => {
  for (const how of ['fails', 'is overtaken']) await withLauncher('&adminhost=1', async (page) => {
    await settingsTab(page, 'host');
    const sw = page.locator('#sw-allowUacControl'), before = await sw.getAttribute('aria-checked');
    await page.evaluate((how) => {
      const invoke = TD.mock.invoke;
      window.reads = 0;
      TD.mock.uacMs = 0;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_allow_uac_control') { // changed, but no event tells it
          window.changed = true;
          throw '[td:prelogin.unclear] The option may have changed; check again';
        }
        const reply = await invoke(cmd, args);
        if (cmd !== 'get_app_state' || !window.changed) return reply;
        reads += 1;
        if (reads === 1 && how === 'fails') throw 'pipe busy';
        if (reads === 1) TD.mock.emit('tailnet://host-state-changed', JSON.parse(JSON.stringify(reply.host))); // older news comes during the reading
        reply.host.allowUacControl = !reply.host.allowUacControl;
        return reply;
      };
    }, how);
    await sw.click();
    await page.locator('.kv[data-row="allowUacControl"] + .kv-err').filter({ hasText: '설정이 바뀌었는지 확인하지 못했습니다' }).waitFor();
    await page.locator(`#sw-allowUacControl[aria-checked=${before !== 'true'}]`).waitFor();
    const reads = await page.evaluate(() => window.reads);
    assert.ok(reads > 1, how);
    await page.waitForTimeout(2500);
    assert.equal(await page.evaluate(() => window.reads), reads, 'it is known now');
  });
});

/* With the settings locked by a PIN, the other access changes of the launcher window are refused as well. */
test('access changes in the launcher window ask for the PIN that locks the settings', async () => {
  const peer = 'pL3x9ACNTRL';
  const guarded = ['set_peer_locked', 'revoke_remembered_device', 'set_host_disarm_at', 'set_host_privacy_paused'];
  const menu = (id) => (page) => pickInMenu(page, peer, id);
  const grant = { host: { enabled: true, devices: [{ id: 'g1', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', viewOnly: false, expiresAtUnix: Math.floor(Date.now() / 1000) + 3600 }] }, remembered: [] };
  await withLauncher('&pin=1', async (page) => {
    await page.evaluate(async ([id, grant]) => {
      localStorage.setItem('td.mock.devices', JSON.stringify(grant));
      await TD.mock.invoke('set_host_disarm_at', { disarmAtUnix: Math.floor(Date.now() / 1000) + 600 });
      TD.mock.simulateHost(id, { auth: 'pin' });
      await TD.mock.invoke('set_host_privacy_paused', { paused: true });
      await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
      await TD.mock.invoke('lock_settings');
    }, [peer, grant]);
    await page.locator('#refresh').click();
    await page.waitForFunction(() => TD.launcherState && document.querySelector('#disarm-chip:not([hidden])') && document.querySelector('#host-live:not([hidden])'));
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, guarded);
    const state = () => page.evaluate(async (id) => {
      const app = await TD.ipc.getAppState();
      return { set_peer_locked: app.uiPreferences.lockedPeerIds.includes(id), revoke_remembered_device: app.deviceAccess.host.devices.length, set_host_disarm_at: app.host.hostDisarmAtUnix, set_host_privacy_paused: app.hostSession.privacyPaused };
    }, peer);
    const verify = page.locator('.sp-gate-dlg');
    for (const [cmd, change] of [
      ['set_peer_locked', menu('ctx-lock')],
      ['revoke_remembered_device', menu('ctx-revoke-grant')],
      ['set_host_disarm_at', () => page.locator('#disarm-chip').click()],
      ['set_host_privacy_paused', () => page.locator('#host-live button', { hasText: '다시' }).click()],
    ]) {
      const before = (await state())[cmd];
      await page.evaluate(() => { calls.length = 0; });
      await change(page);
      await verify.locator('#sp-pin-input').waitFor();
      assert.deepEqual((await state())[cmd], before, cmd + ': nothing changed yet');
      await verify.locator('#sp-pin-input').fill('739154');
      await page.keyboard.press('Enter');
      await page.waitForFunction(() => calls.includes('lock_settings'));
      assert.deepEqual(await page.evaluate(() => [calls, unlocked]), [[cmd, ['unlock_settings', '739154', null], cmd, 'lock_settings'], false]);
      assert.notDeepEqual((await state())[cmd], before, cmd);
      await verify.waitFor({ state: 'detached' });
    }
    // Pausing is a safety step and never asks.
    await page.evaluate(() => { calls.length = 0; unlocked = true; });
    await page.locator('#host-live button', { hasText: '일시 중지' }).click();
    await page.waitForFunction(() => calls.length === 1);
    assert.equal(await verify.count(), 0);
  });
});

/* The settings were closed and opened again before the refusal arrived: the new window did not ask for that change. */
test('a refusal does not ask for the PIN in settings that were opened later', async () => {
  const peer = 'pL3x9ACNTRL';
  const pick = (page) => page.locator('#peer-policy-' + peer).selectOption('trusted');
  for (const [tab, cmd, changes, count] of [
    ['devices', 'set_peer_inbound_policy', [pick], 1],
    ['system', 'set_host_option', [(page) => page.locator('#sw-vddRemote').click()], 1],
    ['display', 'update_ui_preferences', [(page) => page.locator('#sw-tray').click()], 1],
    // The second change waits for the first one and is sent only after the new window is open.
    ['display', 'update_ui_preferences', [(page) => page.locator('#sw-tray').click(), (page) => page.locator('#sw-clipAuto').click()], 2],
  ]) {
    await withLauncher('&pin=1', async (page) => {
      await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['set_peer_inbound_policy', 'set_host_option', 'update_ui_preferences']);
      await holdReplies(page);
      await settingsTab(page, tab);
      await page.evaluate((c) => { hold[c] = true; }, cmd);
      for (const change of changes) await change(page);
      await page.waitForFunction((c) => waiting[c]?.length === 1, cmd);
      await page.keyboard.press('Escape');
      await page.waitForFunction(() => !TD.settings.isOpen());
      await settingsTab(page, tab);
      await page.evaluate((c) => { hold[c] = false; release(c); }, cmd);
      await page.waitForFunction((n) => calls.length === n, count);
      await page.waitForTimeout(300);
      const about = cmd + ' x' + count;
      assert.equal(await page.locator('.sp-gate-dlg').count(), 0, about);
      assert.deepEqual(await page.evaluate(() => calls), Array(count).fill(cmd), about);
      // A change made in the new window asks as before.
      await changes[0](page);
      await page.locator('.sp-gate-dlg #sp-pin-input').waitFor();
    });
  }
});

/* Cancel while the PIN is being checked: the answer may still be yes, but nothing may follow from it. */
test('cancelling the unlock, protection and recovery windows stops what they had started', async () => {
  const lockedStart = async (page) => {
    await page.evaluate(async () => {
      await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
      await TD.mock.invoke('lock_settings');
    });
    await holdReplies(page);
    await page.locator('#settings-btn').click();
    await page.locator('#sp-pin-input').waitFor();
  };
  const gate = (page) => page.evaluate(async () => (await TD.mock.invoke('get_settings_access')).gate.state);
  const cancelDuring = async (page, cmd, submit, error) => {
    await page.evaluate((c) => { hold[c] = true; }, cmd);
    await submit();
    await page.waitForFunction((c) => waiting[c]?.length === 1, cmd);
    await page.keyboard.press('Escape');
    await page.locator('.sp-gate-dlg').waitFor({ state: 'detached' });
    await page.evaluate(([c, e]) => release(c, e), [cmd, error]);
  };
  const unlock = async (page, pin = '739154') => {
    await page.locator('#sp-pin-input').fill(pin);
    await page.keyboard.press('Enter');
  };
  const settle = (page) => page.waitForTimeout(200);
  const windows = (page) => page.evaluate(() => [TD.settings.isOpen(), document.querySelectorAll('.dlg-back > .dlg').length]);

  // Unlocking the settings.
  await withLauncher('&pin=1', async (page) => {
    await lockedStart(page);
    await cancelDuring(page, 'unlock_settings', () => unlock(page));
    await page.waitForFunction(() => sent.includes('lock_settings'));
    await settle(page);
    assert.deepEqual(await windows(page), [false, 0]);
    assert.equal(await gate(page), 'authenticationRequired');
    // A late refusal has nothing left to say, and opening again asks again.
    await page.evaluate(() => { hold = {}; sent.length = 0; });
    await page.locator('#settings-btn').click();
    await page.locator('#sp-pin-input').waitFor();
    await cancelDuring(page, 'unlock_settings', () => unlock(page, '000000'));
    await settle(page);
    assert.deepEqual(await windows(page), [false, 0]);
    assert.equal(await page.locator('.toasts .toast.err').count(), 0);
    // Without a cancel it opens as before.
    await page.evaluate(() => { hold = {}; sent.length = 0; });
    await page.locator('#settings-btn').click();
    await unlock(page);
    await page.waitForFunction(() => TD.settings.isOpen());
    assert.equal(await page.evaluate(() => sent.includes('lock_settings')), false);
  });

  // Turning the protection on.
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    await page.locator('[data-row=local-settings-auth] .switch').click();
    await page.locator('#sp-pin-input').waitFor();
    await cancelDuring(page, 'unlock_settings', () => unlock(page));
    await page.waitForFunction(() => sent.includes('lock_settings'));
    await settle(page);
    assert.equal(await page.evaluate(() => sent.includes('set_settings_protection')), false);
    assert.equal(await page.locator('[data-row=local-settings-auth] .switch').getAttribute('aria-checked'), 'false');
  });

  // The recovery itself cannot be taken back, so its result is reported. The settings stay closed.
  for (const error of [undefined, '[td:settings.activeSession] Disconnect first']) {
    await withLauncher('&pin=1', async (page) => {
      await lockedStart(page);
      await page.locator('.sp-gate-foot-l .btn').click();
      await page.locator('.sp-gate-dlg .btn.danger').waitFor();
      await cancelDuring(page, 'recover_settings_protection', () => page.locator('.sp-gate-dlg .btn.danger').click(), error);
      await page.locator('.toasts .toast.' + (error ? 'err' : 'ok')).waitFor();
      await settle(page);
      assert.deepEqual(await windows(page), [false, 0]);
    });
  }
});

/* The service forgets the unlock when it is told to lock, also while sharing is paused. */
test('closing the settings locks them again while sharing is paused', async () => {
  const STUDY = 'pL3x9ACNTRL';
  for (const [name, session, locks] of [
    ['nobody connected', null, true],
    ['paused', { state: 'connected', privacyPaused: true }, true],
    ['just ended', { state: 'disconnected' }, true],
    ['remote control', { state: 'connected' }, false], // that unlock belongs to the remote session and ends with it
  ]) {
    await withLauncher('&pin=1', async (page) => {
      await page.evaluate(async () => {
        await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
        await TD.mock.invoke('lock_settings');
        const invoke = TD.mock.invoke;
        window.locks = 0;
        TD.mock.invoke = (cmd, args) => { if (cmd === 'lock_settings') locks += 1; return invoke(cmd, args); };
      });
      if (session) {
        await page.evaluate(([peer, opts]) => TD.mock.simulateHost(peer, opts), [STUDY, session]);
        if (session.state === 'connected') await page.waitForFunction((paused) => TD.launcherState().hostSession?.privacyPaused === paused, !!session.privacyPaused);
      }
      await page.locator('#settings-btn').click();
      await page.locator('#sp-pin-input').fill('739154');
      await page.keyboard.press('Enter');
      await page.locator('#settings-panel').waitFor();
      await page.keyboard.press('Escape');
      await page.locator('#settings-panel').waitFor({ state: 'detached' });
      await page.waitForTimeout(100);
      assert.equal(await page.evaluate(() => locks), locks ? 1 : 0, name);
    });
  }
});

/* The backend checks what a change that lowers the protection needs, which can be more than the gate itself names. */
test('the unlock windows ask for everything the backend will check', async () => {
  const needs = (pin, totp) => ({ state: 'authenticationRequired', pin, totp, remoteSession: false });
  for (const [weakenGate, otp] of [[needs(true, true), '123456'], [needs(false, true), '123456'], [{ state: 'allowed' }, null], [undefined, null]]) {
    await withLauncher('&pin=1&totp=1', async (page) => {
      await page.evaluate(([gate, weakenGate]) => {
        const invoke = TD.mock.invoke;
        window.locked = true;
        window.unlocks = [];
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'unlock_settings') { unlocks.push([args.pin, args.otp]); locked = false; }
          const reply = await invoke(cmd, args);
          return cmd === 'get_settings_access' && locked ? { ...reply, gate, weakenGate } : reply;
        };
      }, [needs(true, false), weakenGate]);
      await setPolicy(page, 'trustedOnly');
      await page.locator('#settings-btn').click();
      await page.locator('#sp-pin-input').fill('739154');
      assert.equal(await page.locator('#sp-otp-input').count(), otp ? 1 : 0, JSON.stringify(weakenGate));
      if (otp) await page.locator('#sp-otp-input').fill(otp);
      await page.keyboard.press('Enter');
      await page.locator('#settings-panel').waitFor();
      assert.deepEqual(await page.evaluate(() => unlocks), [['739154', otp]]);
    });
  }
  // Turning the local protection on proves the same way.
  await withLauncher('&pin=1', async (page) => {
    await refuseUntilProved(page, needs(true, true));
    await setPolicy(page, 'trustedOnly');
    await settingsTab(page, 'host');
    await page.locator('[data-row=local-settings-auth] .switch').click();
    await page.locator('#sp-pin-input').waitFor();
    assert.equal(await page.locator('#sp-otp-input').count(), 1);
  });
});

/* The PC list keeps arriving while the settings are open. */
test('the PC list of the settings follows the tailnet and keeps what is being typed', async () => {
  const catchPeers = () => {
    let mock;
    window.TD = {};
    Object.defineProperty(window.TD, 'mock', { configurable: true, get: () => mock, set: (value) => {
      mock = value;
      const listen = mock.listen;
      mock.listen = (event, cb) => { if (event === 'tailnet://peers-updated') window.sendPeers = cb; return listen(event, cb); };
    } });
  };
  await withLauncher('', async (page) => {
    // Each time the launcher gets a list of its own, as from the backend.
    const change = (fn) => page.evaluate(async ([body, first]) => {
      window.tailnet ||= (await TD.mock.invoke('get_app_state')).tailnet;
      const { peers } = window.tailnet;
      if (body === 'add') window.tailnet.peers = peers.concat([1, 2, 3].map((n) => ({ ...peers[1], peerId: 'new' + n, hostName: 'NEW-PC-' + n, tailscaleIp: '100.99.0.' + n, online: true })));
      if (body === 'offline') peers.find((p) => p.peerId === first).online = false;
      if (body === 'delay') peers.forEach((p) => { p.latencyMs = 77; });
      if (body === 'remove') window.tailnet.peers = peers.filter((p) => p.peerId !== first);
      sendPeers(structuredClone(window.tailnet));
    }, fn);
    await settingsTab(page, 'devices');
    assert.equal(await page.locator('[data-row="peer-new1"]').count(), 0);
    await change(['add']);
    await page.locator('[data-row="peer-new1"]').waitFor();

    // A search being typed keeps its text, caret and focus.
    await page.locator('#peer-search').fill('NEW-PC');
    await page.keyboard.press('ArrowLeft');
    await change(['offline', 'new2']);
    await page.waitForFunction(() => document.querySelector('[data-row="peer-new2"]')?.textContent.includes('오프라인'));
    assert.deepEqual(await page.evaluate(() => {
      const el = document.activeElement;
      return [el.id, el.value, el.selectionStart, document.querySelectorAll('#peer-list .peer-row').length];
    }), ['peer-search', 'NEW-PC', 5, 3]);

    // Only a new delay is no reason to draw the list again.
    await page.evaluate(() => { window.kept = document.querySelector('[data-row="peer-new1"]'); });
    await change(['delay']);
    assert.equal(await page.evaluate(() => kept.isConnected), true);
    await change(['remove', 'new1']);
    await page.locator('[data-row="peer-new1"]').waitFor({ state: 'detached' });

    // Other pages do not show the PC list.
    await page.locator('#tab-host').click();
    await page.evaluate(() => { window.kept = document.querySelector('#sw-host'); });
    await change(['remove', 'new2']);
    assert.equal(await page.evaluate(() => kept.isConnected), true);
  }, 'ko', catchPeers);
});

/* Only a change the user did not make here needs a warning, and no notice may hide the row that was just changed. */
test('turning remote access off in the settings does not also warn about it', async () => {
  await withLauncher('', async (page) => {
    await page.evaluate(() => {
      document.documentElement.dataset.shell = 'tauri'; // shows the window buttons
      const invoke = TD.mock.invoke, toast = TD.toast;
      // The notice stays until it has been measured, however slow this PC is.
      window.told = [];
      TD.toast = (text, tone, opts) => { told.push(text); return toast(text, tone, { ...opts, ms: 600000 }); };
      // The backend reports the new state before it answers.
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        if (cmd === 'set_host_enabled') await invoke('lock_settings');
        return reply;
      };
    });
    const warning = '원격 허용이 꺼졌습니다 · 설정 › 원격 수신 보안에서 다시 켜세요';
    await settingsTab(page, 'host');
    await page.locator('#sw-host').click();
    // The event came before the answer, so its warning would be here by now.
    await page.locator('.toast.ok').waitFor();
    assert.deepEqual(await page.evaluate(() => told), ['원격 허용 꺼짐']);
    for (const [width, height] of [[840, 540], [720, 440], [1280, 800]]) {
      await page.setViewportSize({ width, height });
      const hit = await page.evaluate(() => {
        const box = (s) => document.querySelector(s).getBoundingClientRect();
        const toast = box('.toast');
        const over = (b) => toast.left < b.right && toast.right > b.left && toast.top < b.bottom && toast.bottom > b.top;
        return { settings: over(box('.dlg.settings')), buttons: over(box('.td-win')), visible: toast.top >= 0 && toast.bottom <= innerHeight };
      });
      assert.deepEqual(hit, { settings: false, buttons: false, visible: true }, width + 'x' + height);
    }

    // Someone else turning it off still warns. While the change is on its way, the switch already reads as on.
    await page.locator('#sw-host').click();
    await page.locator('#sw-host[aria-checked=true]:not([aria-busy])').waitFor();
    await page.evaluate(() => TD.mock.simulateHostStop());
    await page.waitForFunction((warning) => told.includes(warning), warning);
  });
});

/* When a remote session starts, the settings close. The key and the code on top of them must not stay on the shared screen. */
test('losing access to the settings also closes the windows that show a key or a code', async () => {
  // The backend reports a locked gate in its state event.
  const revoke = (page) => page.evaluate(async () => {
    await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
    await TD.mock.invoke('lock_settings');
  });
  const allClosed = async (page) => {
    await page.locator('.toasts .toast.warn', { hasText: '설정창을 닫았습니다' }).waitFor();
    assert.deepEqual(await page.evaluate(() => [TD.settings.isOpen(), document.querySelectorAll('.dlg-back > .dlg').length]), [false, 0]);
  };
  // OTP registration: the QR code and the key.
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await page.locator('[data-action=totp-setup]').click();
    await page.locator('.auth-totp-modal .auth-secret-pill').waitFor();
    await revoke(page);
    await allClosed(page);
    assert.equal(await page.locator('.auth-secret-pill, .auth-qr-frame').count(), 0);
  });
  // A key that is still on its way.
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    await page.evaluate(() => { hold.start_totp_setup = true; });
    await page.locator('[data-action=totp-setup]').click();
    await page.waitForFunction(() => waiting.start_totp_setup?.length === 1);
    await revoke(page);
    await allClosed(page);
    await page.evaluate(() => release('start_totp_setup'));
    await page.waitForTimeout(200);
    await allClosed(page);
  });
  // A one-time code on the screen, and one that is still being issued.
  for (const pending of [false, true]) {
    await withLauncher('', async (page) => {
      await page.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          const reply = await invoke(cmd, args);
          if (cmd === 'issue_one_time_code') window.issuedCode = reply.code;
          return reply;
        };
      });
      await holdReplies(page);
      await settingsTab(page, 'host');
      await page.locator('[data-action=otc-issue]').click();
      if (pending) await page.evaluate(() => { hold.issue_one_time_code = true; });
      await page.locator('[data-action=otc-submit]').click();
      if (pending) await page.waitForFunction(() => waiting.issue_one_time_code?.length === 1);
      else await page.locator('[data-action=otc-done]').waitFor();
      await revoke(page);
      await allClosed(page);
      if (pending) await page.evaluate(() => release('issue_one_time_code'));
      await page.waitForTimeout(200);
      await allClosed(page);
      assert.deepEqual(await page.evaluate(() => [issuedCode.length > 7, document.documentElement.outerHTML.includes(issuedCode)]), [true, false]);
    });
  }
  // A connection request on top is not the settings' own window: it is neither closed nor refused.
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await page.locator('[data-action=totp-setup]').click();
    await page.locator('.auth-totp-modal').waitFor();
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.answers = [];
      TD.mock.invoke = (cmd, args) => { if (cmd === 'respond_approval') answers.push(args); return invoke(cmd, args); };
      TD.mock.simulateApproval();
    });
    await page.locator('.dlg.approval').waitFor();
    await revoke(page);
    await page.waitForFunction(() => !TD.settings.isOpen());
    assert.deepEqual(await page.evaluate(() => [...document.querySelectorAll('.dlg-back > .dlg')].map((el) => el.className)), ['dlg sm approval']);
    assert.deepEqual(await page.evaluate(() => answers), []);
  });
});

/* A blocked entry without the id of its PC still has a button, and a click on it says what to unblock. */
test('unblock works on a security entry without a peer ID', async () => {
  for (const lang of LANGUAGES) await withLauncher('', async (page) => {
    await page.evaluate(() => {
      window.toggled = [];
      const box = TD.h('dialog', { id: 'records' });
      document.body.append(box);
      TD.securityRecords.renderPanel({ container: box, t: TD.t,
        state: { tab: 'alerts', alerts: [{ id: 7, tsUnix: 1700000100, peer: 'OLD-PC', event: 'authFailed', blocked: true }] },
        actions: { onToggleBlock: (entry, next) => toggled.push([entry.id, next]) } });
      box.showModal();
    });
    await page.locator('#records').getByRole('button', { name: await page.evaluate(() => TD.t('{peer} 수신 차단 해제', { peer: 'OLD-PC' })) }).click();
    assert.deepEqual(await page.evaluate(() => toggled), [[7, false]], lang);
  }, lang);
});

/* The backend keeps a code that was being issued, so its only display cannot be closed before it arrives. */
test('the one-time code dialog stays open until the requested code is shown', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('', async (page) => {
      await holdReplies(page);
      await settingsTab(page, 'host');
      await page.locator('[data-action=otc-issue]').click();
      const dialog = page.locator('.auth-otc-modal');
      await page.evaluate(() => { hold.issue_one_time_code = true; });
      await page.locator('[data-action=otc-submit]').click();
      await page.waitForFunction(() => waiting.issue_one_time_code?.length === 1);
      assert.equal(await page.locator('[data-action=otc-cancel]').isDisabled(), true);
      await page.keyboard.press('Escape');
      await dialog.locator('.dlg-x').click();
      await page.mouse.click(3, 300);
      assert.equal(await dialog.count(), 1, lang);
      // [Reconnect] in a viewer closes the open dialogs. This one says no, and the launcher must not wait for it.
      await page.evaluate(() => {
        const { peerId } = TD.launcherState().rows[0];
        const newValue = JSON.stringify({ peerId: peerId || TD.launcherState().rows[0].id, sessionId: 'ended', at: Date.now() });
        setTimeout(() => window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect', newValue })), 0);
      });
      const busy = await page.evaluate(() => TD.t('열려 있는 창의 작업이 끝난 뒤 다시 연결하세요'));
      await page.locator('.toasts .toast.warn', { hasText: busy }).waitFor();
      assert.equal(await dialog.count(), 1, lang);
      await page.evaluate(() => { hold = {}; release('issue_one_time_code'); });
      await page.locator('[data-action=otc-done]').waitFor();
      assert.match(await dialog.locator('.auth-big-val').innerText(), /^[2-9A-Z]{4}-[2-9A-Z]{4}$/);
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'detached' });
      // A refused request leaves nothing behind, so the dialog can be closed again.
      await page.locator('[data-action=otc-issue]').click();
      await page.evaluate(() => { fail.issue_one_time_code = 'refused'; });
      await page.locator('[data-action=otc-submit]').click();
      await page.waitForFunction(() => !!document.querySelector('.auth-otc-modal .err-msg').textContent);
      await page.locator('[data-action=otc-cancel]').click();
      await dialog.waitFor({ state: 'detached' });
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* "No active codes" is a security statement. It may only be shown for a list that was read. */
test('a one-time code list that could not be read is not shown as empty', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('', async (page) => {
      await holdReplies(page);
      const text = (key) => page.evaluate((k) => TD.t(k), key);
      const NONE = await text('발급된 활성 1회용 코드가 없습니다');
      const FAILED = await text('1회용 접속 코드 목록을 불러오지 못했습니다');
      const list = page.locator('.auth-otc-list');
      const retry = page.locator('[data-action=otc-retry]');
      await page.evaluate(async () => {
        await TD.mock.invoke('issue_one_time_code', { ttlSecs: 7200, viewOnly: true });
        fail.list_one_time_codes = 'pipe busy';
      });
      await settingsTab(page, 'host');
      await retry.waitFor();
      assert.ok((await list.innerText()).includes(FAILED), lang);
      assert.ok(!(await list.innerText()).includes(NONE), lang);
      // A failed retry says so again. A code issued meanwhile is listed, but the rest is still unknown.
      await retry.click();
      await page.waitForFunction(() => sent.filter((c) => c === 'list_one_time_codes').length >= 2
        && document.querySelector('[data-action=otc-retry]:enabled'));
      await page.locator('[data-action=otc-issue]').click();
      await page.locator('[data-action=otc-submit]').click();
      await page.locator('[data-action=otc-done]').click();
      assert.equal(await list.locator('.auth-otc-row').count(), 1);
      assert.ok((await list.innerText()).includes(FAILED), lang);
      await page.evaluate(() => { fail = {}; });
      await retry.click();
      await retry.waitFor({ state: 'detached' });
      let left = await page.evaluate(async () => (await TD.mock.invoke('list_one_time_codes')).codes.length);
      assert.equal(await list.locator('.auth-otc-row').count(), left);
      // Once the list is read, an empty one is really empty.
      while (left--) {
        await list.locator('[data-revoke-otc]').first().click();
        await page.waitForFunction((n) => document.querySelectorAll('.auth-otc-row').length === n, left);
      }
      await list.getByText(NONE).waitFor();
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* The host state of a backend that could not read its OTP state: totpStatus is null. */
const forgetTotp = (page) => page.evaluate(async () => {
  const stringify = JSON.stringify;
  JSON.stringify = (value, ...rest) => stringify(value?.totpStatus ? { ...value, totpStatus: null } : value, ...rest);
  try { await TD.mock.invoke('lock_settings'); } finally { JSON.stringify = stringify; } // emits the full host state
});

/* An OTP state that could not be read used to look switched off, or like the last known one. */
test('an OTP state that could not be read is unknown, never off or an old value', async () => {
  for (const lang of LANGUAGES) {
    // null: the app has no value at all. The others: it has an old one that says on or off.
    for (const [query, stored] of [['&pin=1', 'old'], ['&pin=1&totp=1', 'old'], ['&pin=1&totp=1', 'none']]) {
      await withLauncher(query, async (page) => {
        const label = lang + query + ' ' + stored;
        const text = (key) => page.evaluate((k) => TD.t(k), key);
        await holdReplies(page);
        if (stored === 'none') await forgetTotp(page);
        await page.evaluate(() => { fail.get_totp_status = 'pipe busy'; });
        const row = page.locator('[data-row=totp]');
        const modes = page.locator('[data-row=unattendedMode] [data-mode]');
        const retry = page.locator('[data-action=totp-retry]');
        const pressed = () => modes.evaluateAll((all) => all.filter((b) => b.getAttribute('aria-pressed') === 'true').map((b) => b.dataset.mode));
        const unknown = async () => {
          assert.equal((await row.locator('.auth-kv-r > .bdg').innerText()).trim(), await text('확인할 수 없음'), label);
          assert.deepEqual(await pressed(), [], label);
          assert.equal(await modes.evaluateAll((all) => all.every((b) => b.disabled)), true, label);
          assert.equal(await page.locator('[data-action=totp-disable]').count(), 0, label);
          assert.equal(await page.locator('[data-action=totp-setup]').isDisabled(), true, label);
          assert.equal(await page.locator('[data-remote-settings-access=trustedWithOtp]').isDisabled(), true, label);
          assert.equal(await page.locator('[data-row=local-settings-auth] .switch').isDisabled(), true, label);
        };
        await settingsTab(page, 'host');
        await retry.waitFor();
        await unknown();
        // A retry that fails, and an answer that makes no sense, change nothing.
        await retry.click();
        await page.waitForFunction(() => sent.filter((c) => c === 'get_totp_status').length >= 2
          && document.querySelector('[data-action=totp-retry]:enabled'));
        await unknown();
        await page.evaluate(() => {
          const invoke = TD.mock.invoke;
          fail = {}; window.answers = [null, {}, { configured: 'yes', mode: 'pinOnly' }];
          TD.mock.invoke = async (cmd, args) => (cmd === 'get_totp_status' && answers.length ? answers.shift() : invoke(cmd, args));
        });
        for (let left = 2; left >= 0; left--) {
          await retry.click();
          await page.waitForFunction((n) => answers.length === n && document.querySelector('[data-action=totp-retry]:enabled'), left);
          await unknown();
        }
        await retry.click();
        await retry.waitFor({ state: 'detached' });
        const on = query.includes('totp=1');
        assert.equal((await row.locator('.auth-kv-r > .bdg').innerText()).trim(), await text(on ? '사용 중' : '꺼짐'), label);
        assert.deepEqual(await pressed(), [on ? 'PinAndTotp' : 'PinOnly'], label);
        assert.deepEqual(await missingText(page), [], label);
      }, lang);
    }
  }
});

/* While the answers are on their way, nothing is known yet either. */
test('the OTP state and the codes are shown as being checked until they are read', async () => {
  await withLauncher('&pin=1&totp=1', async (page) => {
    await holdReplies(page);
    await forgetTotp(page);
    await page.evaluate(() => { hold.list_one_time_codes = hold.get_totp_status = true; });
    await settingsTab(page, 'host');
    await page.waitForFunction(() => waiting.get_totp_status?.length && waiting.list_one_time_codes?.length);
    assert.equal((await page.locator('[data-row=totp] .bdg').innerText()).trim(), '확인 중');
    assert.equal(await page.locator('.auth-otc-empty').innerText(), '확인 중');
    assert.equal(await page.locator('[data-mode=PinOnly]').isDisabled(), true);
    await page.evaluate(() => { hold = {}; release('get_totp_status'); release('list_one_time_codes'); });
    await page.locator('[data-mode=PinAndTotp][aria-pressed=true]').waitFor();
    assert.doesNotMatch(await page.locator('.auth-otc-list').innerText(), /확인 중/);
  }, 'ko');
});

/* Registering a key replaces the one in use. With the OTP alone and no PIN that would lock everybody out who signs in unattended. */
test('an OTP-only PC keeps its key and method while its state is unknown', async () => {
  await withLauncher('&totp=1&authMode=totpOnly', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      fail.get_totp_status = 'pipe busy';
      window.changes = [];
      TD.mock.invoke = async (cmd, args) => { if (/totp_setup|disable_totp|set_unattended_auth_mode/.test(cmd)) changes.push([cmd, args?.mode]); return invoke(cmd, args); };
    });
    await settingsTab(page, 'host');
    const retry = page.locator('[data-action=totp-retry]');
    const setup = page.locator('[data-action=totp-setup]');
    await retry.waitFor();
    await page.evaluate(() => document.querySelectorAll('.host-auth-mount [data-action^=totp-], .host-auth-mount [data-mode]').forEach((b) => b.dataset.action !== 'totp-retry' && b.click()));
    assert.equal(await setup.isDisabled(), true);
    assert.equal(await setup.getAttribute('data-tip'), '상태를 확인하지 못했습니다 · 확인될 때까지 바꿀 수 없습니다');
    assert.deepEqual(await page.evaluate(() => changes), []);
    // Once the state is known, registering again keeps the method.
    await page.evaluate(() => { fail = {}; });
    await retry.click();
    await page.locator('[data-mode=TotpOnly][aria-pressed=true]').waitFor();
    await setup.click();
    await page.locator('.auth-totp-modal .auth-otp-inp').fill('123456');
    await page.locator('.auth-totp-modal .btn.primary').click();
    await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
    assert.deepEqual(await page.evaluate(() => changes), [['start_totp_setup', undefined], ['confirm_totp_setup', 'totpOnly']]);
    assert.equal(await page.locator('[data-mode=TotpOnly]').getAttribute('aria-pressed'), 'true');
  }, 'ko');
});

/* An answer to a question from before a change is old, whether it worked or not. */
test('a late read never replaces the result of a newer change', async () => {
  const register = async (page) => {
    await page.locator('[data-action=totp-setup]').click();
    await page.locator('.auth-totp-modal .auth-otp-inp').fill('123456');
    await page.locator('.auth-totp-modal .btn.primary').click();
    await page.locator('.auth-totp-modal').waitFor({ state: 'detached' });
  };
  for (const [query, act, mode] of [
    ['&pin=1', register, 'PinAndTotp'],
    ['&pin=1&totp=1', (page) => page.locator('[data-action=totp-disable]').click(), 'PinOnly'],
    ['&pin=1&totp=1', (page) => page.locator('[data-mode=TotpOnly]').click(), 'TotpOnly'],
  ]) for (const error of [undefined, 'pipe busy']) {
    await withLauncher(query, async (page) => {
      const label = mode + ' ' + error;
      await holdReplies(page);
      await page.evaluate(() => { hold.get_totp_status = true; });
      await settingsTab(page, 'host');
      await page.waitForFunction(() => waiting.get_totp_status?.length === 1);
      await act(page);
      const pressed = page.locator(`[data-mode=${mode}][aria-pressed=true]`);
      await pressed.waitFor();
      await page.evaluate((e) => { hold = {}; release('get_totp_status', e); }, error);
      await page.waitForTimeout(80);
      assert.equal(await pressed.count(), 1, label);
      assert.equal(await page.locator('[data-action=totp-retry]').count(), 0, label);
      assert.equal(await page.locator('[data-action=totp-disable]').count(), mode === 'PinOnly' ? 0 : 1, label);
    }, 'ko');
  }
  for (const error of [undefined, 'pipe busy']) {
    await withLauncher('&pin=1', async (page) => {
      await holdReplies(page);
      await page.evaluate(() => { hold.list_one_time_codes = true; });
      await settingsTab(page, 'host');
      await page.waitForFunction(() => waiting.list_one_time_codes?.length === 1);
      await page.evaluate(() => { hold = {}; });
      await page.locator('[data-action=otc-issue]').click();
      await page.locator('[data-action=otc-submit]').click();
      await page.locator('[data-action=otc-done]').click();
      const codes = page.locator('.auth-otc-row');
      const count = await codes.count();
      assert.equal(count, await page.evaluate(async () => (await TD.mock.invoke('list_one_time_codes')).codes.length));
      await page.evaluate((e) => release('list_one_time_codes', e), error);
      await page.waitForTimeout(80);
      assert.equal(await codes.count(), count, String(error));
      assert.equal(await page.locator('[data-action=otc-retry]').count(), 0, String(error));
    }, 'ko');
  }
});

/* The answer to a change says enough, even when it brings no list or comes after the settings are closed. */
test('a change ends the read before it, and one that comes too late is asked for again', async () => {
  // The read before the change never answers. The next one is not kept waiting for it.
  await withLauncher('&pin=1&totp=1', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => { hold.get_totp_status = true; });
    await settingsTab(page, 'host');
    await page.waitForFunction(() => waiting.get_totp_status?.length === 1);
    await page.locator('[data-mode=TotpOnly]').click();
    await page.locator('[data-mode=TotpOnly][aria-pressed=true]').waitFor();
    await forgetTotp(page);
    await page.locator('#tab-about').click();
    await page.locator('#tab-host').click();
    await page.waitForFunction(() => waiting.get_totp_status?.length === 2);
  }, 'ko');
  // The answer to a revoked code has no list, and the list from before is still on its way.
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => { const reply = await invoke(cmd, args); return cmd === 'revoke_one_time_code' ? { revoked: true } : reply; };
      fail.list_one_time_codes = 'pipe busy';
    });
    await settingsTab(page, 'host');
    await page.locator('[data-action=otc-issue]').click();
    await page.locator('[data-action=otc-submit]').click();
    await page.locator('[data-action=otc-done]').click();
    const codes = page.locator('.auth-otc-row');
    await codes.first().waitFor();
    await page.evaluate(() => { fail = {}; hold.list_one_time_codes = true; });
    await page.locator('[data-action=otc-retry]').click();
    await page.waitForFunction(() => waiting.list_one_time_codes?.length === 1);
    await codes.first().locator('button').click();
    await codes.waitFor({ state: 'detached' });
    await page.evaluate(() => { hold = {}; release('list_one_time_codes'); });
    await page.waitForTimeout(80);
    assert.equal(await codes.count(), 0, 'the revoked code does not come back');
  }, 'ko');
  // The settings close while the list after a new code is on its way: the next sheet reads for itself.
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    await page.locator('.auth-otc-row').first().waitFor();
    await page.locator('[data-action=otc-issue]').click();
    await page.evaluate(() => { hold.list_one_time_codes = true; });
    await page.locator('[data-action=otc-submit]').click();
    await page.waitForFunction(() => waiting.list_one_time_codes?.length === 1);
    await page.evaluate(async () => {
      await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
      await TD.mock.invoke('lock_settings');
    });
    await page.waitForFunction(() => !TD.settings.isOpen());
    await page.evaluate(async () => { hold = {}; release('list_one_time_codes'); await TD.mock.invoke('recover_settings_protection', { fromService: true, clearCredentials: false }); });
    await page.waitForTimeout(80);
    const asked = await page.evaluate(() => sent.filter((cmd) => cmd === 'list_one_time_codes').length);
    await settingsTab(page, 'host');
    await page.waitForFunction((n) => sent.filter((cmd) => cmd === 'list_one_time_codes').length > n, asked, { timeout: 5000 });
  }, 'ko');
  // The same for the OTP state after a new sign-in method.
  await withLauncher('&pin=1&totp=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    await page.locator('[data-mode=PinAndTotp][aria-pressed=true]').waitFor();
    await page.evaluate(() => { hold.set_unattended_auth_mode = true; });
    await page.locator('[data-mode=TotpOnly]').click();
    await page.waitForFunction(() => waiting.set_unattended_auth_mode?.length === 1);
    await page.evaluate(async () => {
      await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
      await TD.mock.invoke('lock_settings');
    });
    await page.waitForFunction(() => !TD.settings.isOpen());
    await page.evaluate(async () => { hold = {}; release('set_unattended_auth_mode'); await TD.mock.invoke('recover_settings_protection', { fromService: true, clearCredentials: false }); });
    await page.waitForTimeout(80);
    const asked = await page.evaluate(() => sent.filter((cmd) => cmd === 'get_totp_status').length);
    await settingsTab(page, 'host');
    await page.waitForFunction((n) => sent.filter((cmd) => cmd === 'get_totp_status').length > n, asked, { timeout: 5000 });
  }, 'ko');
});

/* Access to the settings ends while a code is being issued, so nobody ever sees that code. It must not stay valid. */
test('a one-time code that arrives after its window was closed is revoked', async () => {
  const REVOKED = '창이 닫혀 보여 주지 못한 1회용 코드를 폐기했습니다';
  const STILL_VALID = '창이 닫혀 보여 주지 못한 1회용 코드가 아직 유효합니다. 코드 목록에서 폐기하세요. {error}';
  for (const lang of LANGUAGES) for (const late of ['issue_one_time_code', 'list_one_time_codes']) {
    await withLauncher('&pin=1', async (page) => {
      const label = lang + ' ' + late;
      const codes = () => page.evaluate(async () => (await TD.mock.invoke('list_one_time_codes')).codes.map((c) => c.id));
      const before = await codes();
      await holdReplies(page);
      const issueAndLose = async () => {
        await settingsTab(page, 'host');
        await page.locator('.auth-otc-row').first().waitFor();
        await page.locator('[data-action=otc-issue]').click();
        await page.evaluate((cmd) => { hold[cmd] = true; }, late);
        await page.locator('[data-action=otc-submit]').click();
        await page.waitForFunction((cmd) => waiting[cmd]?.length === 1, late);
        await page.evaluate(async () => {
          const { revision } = (await TD.mock.invoke('get_settings_access')).policy;
          await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: revision, remote: 'allowAll', local: 'pinOnly' });
          await TD.mock.invoke('lock_settings');
        });
        await page.waitForFunction(() => !TD.settings.isOpen());
        await page.evaluate(async (cmd) => {
          hold = {};
          await TD.mock.invoke('recover_settings_protection', { fromService: true, clearCredentials: false });
          release(cmd);
        }, late);
      };
      await issueAndLose();
      const text = (key, vars) => page.evaluate(([k, v]) => TD.t(k, v), [key, vars]);
      await page.locator('.toasts .toast', { hasText: await text(REVOKED) }).waitFor();
      // At once: a list that never comes must not keep the code valid.
      if (late === 'issue_one_time_code') assert.deepEqual(await page.evaluate(() => {
        const after = sent.slice(sent.lastIndexOf('issue_one_time_code') + 1);
        return after.filter((cmd) => /_one_time_code/.test(cmd));
      }), ['revoke_one_time_code'], label);
      assert.deepEqual(await codes(), before, label);
      // It could not be revoked: say so, and lead to the list where it can be done by hand.
      await page.evaluate(() => { fail.revoke_one_time_code = 'pipe busy'; });
      await issueAndLose();
      const toast = page.locator('.toasts .toast.err', { hasText: await text(STILL_VALID, { error: '' }) });
      await toast.waitFor();
      assert.equal((await codes()).length, before.length + 1, label);
      assert.doesNotMatch(await toast.innerText(), /[2-9A-Z]{4}-[2-9A-Z]{4}/, 'the code itself is not told');
      await page.evaluate(() => { fail = {}; });
      await toast.getByRole('button', { name: await text('코드 목록 열기') }).click();
      await page.waitForFunction((n) => document.querySelectorAll('.auth-otc-row').length === n, before.length + 1);
      assert.deepEqual(await missingText(page), [], label);
    }, lang);
  }
  // The settings stay locked, so the app refuses to revoke it. Unlocked and opened while the answer is still out, the list
  // is read once more when it comes.
  for (const [locked, listLate] of [[true], [false], [false, true]]) await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    await page.locator('.auth-otc-row').first().waitFor();
    const before = await page.locator('.auth-otc-row').count();
    await page.locator('[data-action=otc-issue]').click();
    await page.evaluate(() => { hold.issue_one_time_code = true; });
    await page.locator('[data-action=otc-submit]').click();
    await page.waitForFunction(() => waiting.issue_one_time_code?.length === 1);
    await page.evaluate(async () => {
      const { revision } = (await TD.mock.invoke('get_settings_access')).policy;
      await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: revision, remote: 'allowAll', local: 'pinOnly' });
      await TD.mock.invoke('lock_settings');
    });
    await page.waitForFunction(() => !TD.settings.isOpen());
    if (locked) {
      await page.evaluate(() => { hold = {}; release('issue_one_time_code'); });
      const toast = page.locator('.toasts .toast.err', { hasText: STILL_VALID.split('{')[0] });
      await toast.waitFor();
      assert.equal((await toastTexts(page)).some((text) => text.includes(REVOKED)), false);
      await page.evaluate(() => TD.mock.invoke('unlock_settings', { fromService: true, pin: '482913' }));
      assert.equal(await page.evaluate(async () => (await TD.mock.invoke('list_one_time_codes')).codes.length), before + 1);
      return;
    }
    await page.evaluate(async () => {
      await TD.mock.invoke('recover_settings_protection', { fromService: true, clearCredentials: false });
      hold = { revoke_one_time_code: true };
      release('issue_one_time_code');
    });
    await page.waitForFunction(() => waiting.revoke_one_time_code?.length === 1);
    // The preview has revoked it already. The list that the opened settings read is still the one from before.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.lists = 0;
      TD.mock.invoke = async (cmd, args) => {
        const first = cmd === 'list_one_time_codes' && !lists++;
        const reply = await invoke(cmd, args);
        if (first) reply.codes.push({ ...reply.codes[0], id: 'otc-unseen', hint: 'ZZZZ' });
        return reply;
      };
    });
    // Either answer can come first.
    if (listLate) await page.evaluate(() => { hold.list_one_time_codes = true; });
    await settingsTab(page, 'host');
    if (listLate) {
      await page.waitForFunction(() => waiting.list_one_time_codes?.length === 1);
      await page.evaluate(() => { hold = {}; release('revoke_one_time_code'); });
      await page.locator('.toasts .toast', { hasText: REVOKED }).waitFor();
      await page.waitForTimeout(100);
      await page.evaluate(() => release('list_one_time_codes'));
      await page.waitForTimeout(100);
    } else {
      await page.waitForFunction((n) => document.querySelectorAll('.auth-otc-row').length === n, before + 1);
      await page.evaluate(() => { hold = {}; release('revoke_one_time_code'); });
    }
    await page.waitForFunction((n) => document.querySelectorAll('.auth-otc-row').length === n, before);
  }, 'ko');
});

/* The rule can also be there without anybody recognizing it, on a renamed adapter for example. The switch is off then and could only add one. */
test('remote access that is on but receives nothing says why and what to do, and stops saying it by itself', async () => {
  const AGAIN = '원격 허용을 껐다가 다시 켜거나 PC를 다시 시작하세요.';
  const SAYS = {
    tailscale: ['Tailscale이 꺼져 있거나 응답하지 않습니다.', 'Tailscale 앱에서 연결을 켜 주세요.'],
    identity: ['이 PC를 증명하는 보안 키를 읽을 수 없습니다.', 'PC를 다시 시작하세요.'],
    port: ['다른 프로그램이 포트를 쓰고 있거나 Windows가 막아 연결을 받을 수 없습니다.', AGAIN],
    worker: ['연결을 받는 프로그램을 시작할 수 없습니다.', AGAIN],
    other: ['연결을 받지 못하는 이유를 알 수 없습니다.', AGAIN],
  };
  const LONG = '원격 허용은 켜져 있지만 지금은 다른 PC가 연결할 수 없습니다', SHORT = '연결을 받지 못함';
  const look = (page) => page.evaluate(() => {
    const at = (sel) => document.querySelector(sel), row = at('[data-row=host]'), pill = at('#self-off');
    const address = [...document.querySelectorAll('.set-pane .kv')].find((el) => el.querySelector('.lbl-t')?.textContent.startsWith(TD.t('수신 주소')));
    return { pill: pill.hidden ? null : pill.textContent, dot: at('#self-dot').className, tip: at('#self').dataset.tip, name: at('#self').getAttribute('aria-label'),
      gear: at('#settings-btn').dataset.tip, badge: row.querySelector('.bdg')?.textContent ?? null, sub: row.querySelector('.lbl-sub')?.textContent ?? '', on: at('#sw-host').getAttribute('aria-checked'),
      switchName: at('#sw-host').getAttribute('aria-label'), address: address.querySelector('.val').textContent };
  });
  const tell = (page, why) => page.evaluate((why) => TD.mock.simulateNotReceiving(why), why);
  for (const lang of ['ko', 'en', 'zh', 'ja']) await withLauncher('', async (page) => {
    await settingsTab(page, 'host');
    const t = (keys) => page.evaluate((keys) => keys.map((key) => TD.t(key)), keys);
    const [long, short] = await t([LONG, SHORT]);
    const well = await look(page);
    assert.deepEqual([well.pill, well.dot, well.badge, well.on], [null, 'dot ok', null, 'true']);
    assert.match(well.address, /^100\.94\.7\.12:\d+$/);
    const size = page.viewportSize();
    for (const why of [...Object.keys(SAYS), 'fromTheFuture', 'constructor', 7]) {
      await tell(page, why);
      const [reason, advice] = await t(SAYS[Object.hasOwn(SAYS, why) ? why : 'other']);
      await page.waitForFunction((text) => document.querySelector('[data-row=host] .lbl-sub')?.textContent === text, reason + '\n' + advice);
      const now = await look(page);
      assert.deepEqual([now.pill, now.dot, now.badge, now.on, now.address], [short, 'dot warn', short, 'true', short], lang + ' ' + why);
      assert(now.tip.includes([long, reason, advice].join('\n')) && now.name.includes(', ' + [long, reason, advice].join(' · ')) && now.gear.includes(long) && now.switchName.endsWith(' · ' + short), lang + ' ' + why);
      assert(!now.tip.includes('100.94.7.12:'), 'it does not say that it listens');
      assert.doesNotMatch(now.tip + now.name + now.sub + now.gear, /fromTheFuture|constructor|\btd:/);
      for (const width of [360, 720]) {
        await page.setViewportSize({ width, height: size.height });
        assert.deepEqual(await page.evaluate(() => [...document.querySelectorAll('[data-row=host], [data-row=host] *')].filter((el) => el.checkVisibility() && !el.closest('.switch') && el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).display !== 'inline').map((el) => el.className)), [], [lang, why, width].join(' '));
      }
      await page.setViewportSize(size);
    }
    await tell(page, null);
    await page.waitForFunction(() => document.querySelector('#self-off').hidden);
    assert.deepEqual(await look(page), well, 'gone without a click');
    assert.deepEqual(await missingText(page), [], lang);
  }, lang);
  await withLauncher('', async (page) => {
    await settingsTab(page, 'host');
    // Switched off: there is nothing to receive, whatever the field says.
    const emit = (patch) => page.evaluate(async (patch) => TD.mock.emit('tailnet://host-state-changed', { ...JSON.parse(JSON.stringify((await TD.ipc.getAppState()).host)), ...patch }), patch);
    await emit({ enabled: false, notReceiving: 'port' });
    await page.locator('#sw-host[aria-checked=false]').waitFor();
    const off = await look(page);
    assert.equal(off.pill, '원격 허용 꺼짐');
    assert(!JSON.stringify(off).includes('연결을 받지') && !JSON.stringify(off).includes('포트를 쓰고'));
    // Not known whether it is on: that comes first.
    await emit({ enabled: true, notReceiving: 'port', connectionUnchecked: true });
    await page.locator('#self-off', { hasText: '확인할 수 없음' }).waitFor();
    assert(!(await page.locator('#settings-panel').innerText()).includes('포트를 쓰고'));
    await emit({ enabled: false });
    // Turned on, but it receives nothing: no success is told.
    await page.evaluate(() => { document.querySelectorAll('.toasts .toast').forEach((el) => el.remove()); TD.mock.simulateNotReceiving('worker'); });
    await emit({ enabled: false });
    await page.locator('#sw-host[aria-checked=false]').click();
    await page.locator('[data-row=host] .lbl-sub', { hasText: '프로그램을 시작할 수 없습니다' }).waitFor();
    assert.equal(await page.locator('.toasts .toast-message', { hasText: '원격 허용 켜짐' }).count(), 0);
  });
  // The list says already that Tailscale is off. The start screen says it once.
  await withLauncher('', async (page) => {
    await page.evaluate(async () => {
      const tn = JSON.parse(JSON.stringify((await TD.ipc.getAppState()).tailnet));
      TD.mock.simulateNotReceiving('tailscale');
      TD.mock.emit('tailnet://peers-updated', { ...tn, running: false });
    });
    await page.locator('#notice').waitFor();
    const [tip, name] = await page.evaluate(() => [document.querySelector('#self').dataset.tip, document.querySelector('#self').getAttribute('aria-label')]);
    for (const text of [tip, name]) assert(text.includes(LONG) && !text.includes(SAYS.tailscale[0]) && !text.includes(SAYS.tailscale[1]), text);
    assert.equal(await page.locator('#self-dot').getAttribute('class'), 'dot err');
    // Any other reason is news.
    await tell(page, 'port');
    await page.waitForFunction((text) => document.querySelector('#self').dataset.tip.includes(text), SAYS.port[0]);
  });
});

test('a firewall rule that cannot be read is said to be there and can be removed', async () => {
  const NOTE = '규칙이 있지만 연결을 허용하는지 확인되지 않았습니다', REMOVED = '방화벽 규칙 제거';
  const row = (page) => page.evaluate((note) => {
    const row = document.querySelector('[data-row=firewall]'), sw = row.querySelector('#sw-firewall'), rm = row.querySelector('#rm-firewall');
    return { note: row.innerText.includes(TD.t(note) + ' · ' + TD.t('다른 PC가 연결하지 못할 수 있습니다')), on: sw?.getAttribute('aria-checked'), sw: sw && !sw.disabled, rm: rm && !rm.disabled };
  }, NOTE);
  const told = (page, text) => page.locator('.toasts .toast-message', { hasText: text });
  // It may let others in although nobody knows, so no other place says that it is off.
  const elsewhere = (page) => page.evaluate(() => {
    const tips = [document.querySelector('#settings-btn').dataset.tip, document.querySelector('#self').dataset.tip];
    const tab = document.querySelector('#tab-host'), sw = document.querySelector('#sw-firewall').getAttribute('aria-label');
    const says = (...keys) => [tips[0].includes(TD.t(keys[0])), tips[1].includes(TD.t(keys[1]))];
    return { unread: says('방화벽 규칙이 연결을 허용하는지 확인되지 않았습니다', '방화벽 규칙 확인 안 됨'), off: says('방화벽 규칙이 꺼져 있습니다', '방화벽 규칙 꺼짐'),
      tab: tab.outerHTML.includes(TD.t('방화벽 규칙이 꺼져 있습니다')), named: sw === TD.t('방화벽 규칙') + ' · ' + TD.t('규칙이 있지만 연결을 허용하는지 확인되지 않았습니다') };
  });
  const calls = (page) => page.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'set_host_firewall') { sent.push(args.enabled); if (window.hold) await hold; }
      return invoke(cmd, args);
    };
  });
  for (const lang of ['ko', 'en', 'zh', 'ja']) await withLauncher('&fwrule=unread', async (page) => {
    await settingsTab(page, 'host');
    await calls(page);
    assert.deepEqual(await row(page), { note: true, on: 'false', sw: true, rm: true });
    assert.equal(await page.locator('#rm-firewall').innerText(), await page.evaluate(() => TD.t('규칙 제거')));
    assert.deepEqual(await elsewhere(page), { unread: [true, true], off: [false, false], tab: false, named: true });
    // The note is long. Nothing of it is cut off.
    const size = page.viewportSize();
    for (const width of [360, 720, size.width]) {
      await page.setViewportSize({ width, height: size.height });
      assert.deepEqual(await page.evaluate(() => [...document.querySelectorAll('[data-row=firewall] .lbl *')].filter((el) => el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).overflow !== 'visible').map((el) => el.className)), [], lang + ' ' + width);
    }
    // Neither button can be pressed while the removal is under way.
    await page.evaluate(() => { window.hold = new Promise((done) => { window.go = done; }); });
    await page.locator('#rm-firewall').click();
    await page.locator('#rm-firewall[aria-busy=true]').waitFor();
    assert.deepEqual(await row(page), { note: true, on: 'false', sw: false, rm: false });
    await page.evaluate(() => { document.querySelector('#rm-firewall').click(); document.querySelector('#sw-firewall').click(); go(); window.hold = null; });
    await page.locator('#rm-firewall').waitFor({ state: 'detached' });
    assert.deepEqual(await page.evaluate(() => sent), [false]);
    assert.deepEqual(await row(page), { note: false, on: 'false', sw: true, rm: null });
    const after = await elsewhere(page);
    assert.deepEqual([after.unread, after.off, after.named], [[false, false], [true, true], false], 'now there is none, and that is said');
    await told(page, await page.evaluate((key) => TD.t(key), REMOVED)).waitFor();
    assert.deepEqual(await missingText(page), [], lang);
  }, lang);
  // The switch still adds a rule, and locks the button meanwhile.
  await withLauncher('&fwrule=unread', async (page) => {
    await settingsTab(page, 'host');
    await calls(page);
    await page.evaluate(() => { window.hold = new Promise((done) => { window.go = done; }); });
    await page.locator('#sw-firewall').click();
    await page.locator('#sw-firewall[aria-busy=true]').waitFor();
    assert.equal((await row(page)).rm, false);
    await page.evaluate(() => go());
    await page.locator('#sw-firewall[aria-checked=true]:not([aria-busy])').waitFor();
    assert.deepEqual([await page.evaluate(() => sent), await row(page)], [[true], { note: false, on: 'true', sw: true, rm: null }]);
  }, 'ko');
  // Refused: the reason stands there, and the rule still counts as there.
  await withLauncher('&fwrule=unread&fwfail=changed', async (page) => {
    await settingsTab(page, 'host');
    await page.locator('#rm-firewall').click();
    await page.locator('[data-row=firewall] + .kv-err', { hasText: 'Windows 방화벽에서 이 규칙을 지운 뒤' }).waitFor();
    assert.deepEqual(await row(page), { note: true, on: 'false', sw: true, rm: true });
    assert.equal(await told(page, REMOVED).count(), 0);
  }, 'ko');
  // The app agrees, but the rule may still be there: nothing says that it is gone.
  await withLauncher('&fwrule=unread&fwfail=stays', async (page) => {
    await settingsTab(page, 'host');
    await page.locator('#rm-firewall').click();
    await page.locator('#rm-firewall[aria-busy=true]').waitFor();
    await page.locator('#rm-firewall:not([aria-busy])').waitFor();
    assert.deepEqual(await row(page), { note: true, on: 'false', sw: true, rm: true });
    assert.equal(await told(page, REMOVED).count(), 0);
  }, 'ko');
  // Not in any other case: the rule is recognized, there is none, remote access is off, or the app does not tell it.
  for (const [enabled, active, exists, state] of [[true, true, true], [true, false, false], [false, false, true], [false, true, true], [true, false, undefined], [true, false, false, 'a1'], [true, false, true, 'a1']]) await withLauncher('', async (page) => {
    await page.evaluate(([enabled, active, exists, state]) => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        return cmd === 'get_app_state' ? { ...reply, host: { ...reply.host, enabled, firewallRuleActive: active, firewallRuleExists: exists, ...(state && { state }) } } : reply;
      };
    }, [enabled, active, exists, state]);
    await page.evaluate(() => TD.settings.open('system'));
    await page.getByRole('button', { name: '시스템 상태 다시 확인' }).click();
    await page.locator('.toasts .toast.ok').waitFor();
    await page.locator('#tab-host').click();
    // A row without a text has no empty line under it, and nothing is said about a host that was not read yet.
    const [said, explained] = await page.evaluate(() => { const el = document.querySelector('[data-row=firewall]'); return [!!el.querySelector('.lbl-sub'), el.classList.contains('explain')]; });
    assert.deepEqual([said, explained], enabled && !active && !state ? [true, true] : [false, false], [enabled, active, exists, state].join());
    if (state) return;
    const seen = await row(page);
    assert.deepEqual([seen.on, seen.note, seen.rm], [String(active), false, null], [enabled, active, exists].join());
  }, 'ko');
});

/* News that came before the request was sent does not make its answer old: not after [try again] and not while a PIN is typed. */
test('a good answer is taken over although the panel was drawn before other news', async () => {
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    const news = (enabled) => page.evaluate((enabled) => TD.mock.invoke('set_allow_ghost_pointer', { enabled }), enabled);
    await page.evaluate(() => { fail.set_host_firewall = 'pipe busy'; });
    await page.locator('#sw-firewall').click();
    const again = page.locator('[data-row=firewall] + .kv-err button');
    await again.waitFor();
    await news(false);
    await page.locator('#sw-allowGhostPointer[aria-checked=false]').waitFor();
    // Reading the state again would hide the mistake.
    await page.evaluate(() => { fail = { get_app_state: 'pipe busy' }; });
    await again.click();
    await page.locator('#sw-firewall[aria-checked=false]:not([aria-busy])').waitFor();
    // The PIN is typed while the news comes.
    await page.evaluate(() => { fail = {}; });
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['set_host_firewall']);
    await page.locator('#sw-firewall').click();
    await page.locator('.sp-gate-dlg #sp-pin-input').waitFor();
    await news(true);
    await page.evaluate(() => { fail = { get_app_state: 'pipe busy' }; });
    await page.locator('.sp-gate-dlg #sp-pin-input').fill('739154');
    await page.keyboard.press('Enter');
    await page.locator('#sw-firewall[aria-checked=true]:not([aria-busy])').waitFor();
  });
});

/* Two switches, or a switch and news from the tray: the late answer of the first one tells an older state. */
test('a late answer of a switch does not bring back an older state', async () => {
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'host');
    const state = (id) => page.locator('#sw-' + id).getAttribute('aria-checked');
    const settled = (id) => page.waitForFunction((id) => { const el = document.getElementById('sw-' + id); return el && !el.hasAttribute('aria-busy'); }, id);
    const app = () => page.evaluate(async () => { const { host } = await TD.ipc.getAppState(); return [host.allowHostCurtain, host.autoLockOnDisconnect, host.enabled].map(String); });
    const shown = async () => [await state('allowHostCurtain'), await state('autoLockOnDisconnect'), await state('host')];
    assert.deepEqual(await shown(), ['false', 'false', 'true']);
    // The other switch is pressed and answered first.
    await page.evaluate(() => { hold.set_allow_host_curtain = true; });
    await page.locator('#sw-allowHostCurtain').click();
    await page.waitForFunction(() => waiting.set_allow_host_curtain?.length === 1);
    await page.locator('#sw-autoLockOnDisconnect').click();
    await settled('autoLockOnDisconnect');
    await page.evaluate(() => { hold = {}; release('set_allow_host_curtain'); });
    await settled('allowHostCurtain');
    await page.waitForFunction(() => TD.$('#sw-allowHostCurtain').getAttribute('aria-checked') === 'true');
    assert.deepEqual(await shown(), ['true', 'true', 'true']);
    // Remote access is turned off elsewhere while the answer is out.
    await page.evaluate(() => { hold.set_allow_host_curtain = true; });
    await page.locator('#sw-allowHostCurtain').click();
    await page.waitForFunction(() => waiting.set_allow_host_curtain?.length === 1);
    await page.evaluate(() => TD.mock.simulateHostStop());
    await page.waitForFunction(() => TD.$('#sw-host').getAttribute('aria-checked') === 'false');
    await page.evaluate(() => { hold = {}; release('set_allow_host_curtain'); });
    await settled('allowHostCurtain');
    await page.waitForTimeout(100);
    assert.deepEqual(await shown(), ['false', 'true', 'false']);
    assert.deepEqual(await app(), await shown());
    // The app may not have told everything. `untold` is something only a reading shows.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        if (cmd === 'get_app_state' && window.untold) Object.assign(reply.host, untold);
        return reply;
      };
    });
    const late = async () => {
      await page.evaluate(() => { hold.set_allow_host_curtain = true; });
      await page.locator('#sw-allowHostCurtain').click();
      await page.waitForFunction(() => waiting.set_allow_host_curtain?.length === 1);
      await page.locator('#sw-autoLockOnDisconnect').click();
      await settled('autoLockOnDisconnect');
      await page.evaluate(() => { window.untold = { allowGhostPointer: false }; hold = {}; release('set_allow_host_curtain'); });
      await settled('allowHostCurtain');
    };
    assert.equal(await state('allowGhostPointer'), 'true');
    await late();
    await page.waitForFunction(() => TD.$('#sw-allowGhostPointer').getAttribute('aria-checked') === 'false');
    await page.evaluate(() => { window.untold = null; TD.mock.simulateUnchecked(false); });
    await page.waitForFunction(() => TD.$('#sw-allowGhostPointer').getAttribute('aria-checked') === 'true');
    // The state cannot be read: what came last stays, and the next opening reads it.
    const before = await state('autoLockOnDisconnect');
    await page.evaluate(() => { fail.get_app_state = 'pipe busy'; });
    await late();
    await page.waitForTimeout(100);
    assert.deepEqual([await state('autoLockOnDisconnect') === before, await state('allowGhostPointer')], [false, 'true']);
    await page.evaluate(() => { fail = {}; });
    await page.keyboard.press('Escape');
    await page.waitForFunction(() => !TD.settings.isOpen());
    await settingsTab(page, 'host');
    await page.waitForFunction(() => TD.$('#sw-allowGhostPointer').getAttribute('aria-checked') === 'false');
    assert.deepEqual(await app(), await shown());
  }, 'ko');
});

/* Settings with a command of their own answer with the whole file too. They wait in the same queue as the others. */
test('the switches with their own command do not bring back older settings', async () => {
  for (const [id, cmd, field] of [['clipFilePath', 'set_auto_copy_sent_file_path', 'autoCopySentFilePath'], ['autoStart', 'set_auto_start', 'autoStartWithWindows']]) await withLauncher('', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'display');
    const checked = (id) => page.locator('#sw-' + id).getAttribute('aria-checked');
    const quiet = () => page.waitForFunction((ids) => ids.every((id) => !document.getElementById('sw-' + id).hasAttribute('aria-busy')), [id, 'tray']);
    const [was, tray] = [await checked(id), await checked('tray')];
    const other = (value) => (value === 'true' ? 'false' : 'true');
    await page.evaluate((cmd) => { hold[cmd] = true; }, cmd);
    await page.locator('#sw-' + id).click();
    await page.waitForFunction((cmd) => waiting[cmd]?.length === 1, cmd);
    await page.locator('#sw-tray').click();
    await becomes(async () => [await checked(id), await checked('tray')], [other(was), other(tray)]);
    await page.evaluate((cmd) => { hold = {}; release(cmd); }, cmd);
    await quiet();
    assert.deepEqual([await checked(id), await checked('tray')], [other(was), other(tray)], id);
    const saved = await page.evaluate(() => TD.ipc.getUiPreferences());
    assert.deepEqual([String(saved[field]), String(saved.closeToTray)], [other(was), other(tray)], id);
    // A refusal is told in a notice and puts back only this one.
    await page.evaluate((cmd) => { fail[cmd] = 'pipe busy'; }, cmd);
    await page.locator('#sw-' + id).click();
    await page.locator('.toasts .toast.err').waitFor();
    await quiet();
    assert.deepEqual([await checked(id), await checked('tray')], [other(was), other(tray)], id);
    assert.equal(await page.locator('#settings-panel .kv-err').count(), 0);
    // Another window changes something while the answer is on its way: the answer is older than that.
    await page.evaluate((cmd) => { fail = {}; hold[cmd] = true; }, cmd);
    await page.locator('#sw-' + id).click();
    await page.waitForFunction((cmd) => waiting[cmd]?.length === 1, cmd);
    const large = page.locator('.set-pane [data-row="loupeSize"] [data-v="lg"]');
    assert.equal(await large.getAttribute('aria-pressed'), 'false');
    await page.evaluate(async () => TD.ipc.updateUiPreferences({ ...await TD.ipc.getUiPreferences(), loupeSize: 'lg' }));
    await page.evaluate((cmd) => { hold = {}; release(cmd); }, cmd);
    await quiet();
    assert.deepEqual([await checked(id), await large.getAttribute('aria-pressed')], [was, 'true'], id);
  }, 'ko');
});

/* The settings were closed before the refusal came. It is told once and is not waiting there at the next opening. */
test('a failure after the settings were closed is not shown as an error of the next opening', async () => {
  for (const [tab, id, cmd] of [['host', 'autoLockOnDisconnect', 'set_auto_lock_on_disconnect'], ['display', 'tray', 'update_ui_preferences']]) await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, tab);
    await page.evaluate((cmd) => { hold[cmd] = true; }, cmd);
    await page.locator('#sw-' + id).click();
    await page.waitForFunction((cmd) => waiting[cmd]?.length === 1, cmd);
    await page.keyboard.press('Escape');
    await page.waitForFunction(() => !TD.settings.isOpen());
    await page.evaluate((cmd) => { hold = {}; release(cmd, 'pipe busy'); }, cmd);
    await page.locator('.toasts .toast.err').waitFor();
    await settingsTab(page, tab);
    assert.equal(await page.locator('#settings-panel .kv-err').count(), 0, id);
    assert.equal(await page.locator('#sw-' + id).isEnabled(), true);
  }, 'ko');
});

/* With the settings locked, a filter is refused. Nothing that was not saved stays on screen. */
test('a filter that the locked settings refuse goes back to the saved one', async () => {
  for (const lang of LANGUAGES) await withLauncher('&pin=1', async (page) => {
    const shown = () => page.evaluate(() => ({ online: TD.launcherState().filter.onlineOnly, strip: document.querySelector('#lf-strip').hidden,
      button: document.querySelector('#lf-btn').className, label: document.querySelector('#lf-btn').textContent, pcs: document.querySelectorAll('#list > .prow').length }));
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['update_ui_preferences']);
    await holdReplies(page);
    const before = await shown();
    await page.evaluate(() => { hold.update_ui_preferences = true; });
    await page.locator('#lf-btn').click();
    const toggle = page.locator('#lf-anchor [role=switch]').first();
    await toggle.click();
    await page.waitForFunction(() => waiting.update_ui_preferences?.length === 1);
    assert.equal((await shown()).online, true, 'it is shown while it is being saved');
    await page.evaluate(() => { hold = {}; release('update_ui_preferences'); });
    const refused = await page.evaluate(() => TD.ipc.errText('[td:settings.authRequired] Settings authentication required'));
    await page.locator('.toasts .toast.err', { hasText: refused }).waitFor();
    assert.equal(await toggle.getAttribute('aria-checked'), 'false', lang);
    await page.keyboard.press('Escape');
    assert.deepEqual(await shown(), before, lang);
    assert.deepEqual(await missingText(page), [], lang);
  }, lang);
});

test('a lens shape or size that was not saved goes back and says why', async () => {
  for (const [row, value] of [['loupeShape', 'circle'], ['loupeSize', 'lg']]) for (const locked of [false, true]) {
    await withLauncher('&pin=1' + (locked ? '' : '&preffail=1'), async (page) => {
      const label = row + ' ' + locked;
      await settingsTab(page, 'display');
      // The unlocking of the settings ran out while they were open: the service refuses every change then, also this one.
      if (locked) {
        await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['update_ui_preferences']);
        await page.evaluate(() => {
          const invoke = TD.mock.invoke;
          TD.mock.invoke = async (cmd, args) => {
            const reply = await invoke(cmd, args);
            return cmd === 'get_settings_access' && !unlocked ? { ...reply, gate: need, mutateGate: need } : reply;
          };
        });
      }
      const chosen = () => page.locator(`[data-row=${row}] [aria-pressed=true]`).getAttribute('data-v');
      const before = await chosen();
      assert.notEqual(before, value);
      await page.locator(`[data-row=${row}] [data-v=${value}]`).click();
      if (locked) { // the settings close and say so; opened again they show what is saved
        await page.locator('.toasts .toast.warn').waitFor();
        await page.waitForFunction(() => !TD.settings.isOpen());
        assert.equal(await page.locator('.sp-gate-dlg').count(), 0, label);
        await page.evaluate(() => { unlocked = true; });
        await settingsTab(page, 'display');
      } else await page.locator(`[data-row=${row}] + .kv-err`).waitFor();
      assert.equal(await chosen(), before, label);
      assert.equal(await page.evaluate(async (field) => (await TD.mock.invoke('get_ui_preferences'))[field], row), before, label);
    });
  }
  // What lowers the protection of this PC asks for the PIN. Given up, the switch goes back too.
  await withLauncher('&pin=1', async (page) => {
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['set_host_option']);
    await settingsTab(page, 'system');
    const sw = page.locator('#sw-vddRemote');
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
    await sw.click();
    await page.locator('.sp-gate-dlg #sp-pin-input').waitFor();
    await page.keyboard.press('Escape');
    await page.locator('[data-row=vddRemote] + .kv-err').waitFor();
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
    assert.equal(await page.evaluate(async () => (await TD.mock.invoke('get_app_state')).host.allowRemoteVddControl), false);
  });
});

/* Hosting never starts with options that were not on show: the press names what was shown, and the service compares. */
test('switching on is refused when the settings are not the ones on show', async () => {
  const texts = { ko: /그사이 설정이 바뀌어 켜지 않았습니다/, en: /so nothing was turned on/, zh: /因此未开启/, ja: /オンにしませんでした/ };
  const shows = (page, id, on) => page.waitForFunction(([id, on]) => { const el = document.getElementById('sw-' + id); return el && !el.hasAttribute('aria-busy') && el.getAttribute('aria-checked') === String(on); }, [id, on]);
  // Another change is stored while the press is on its way.
  const overtaken = (page, cmd) => page.evaluate((cmd) => {
    const invoke = TD.mock.invoke;
    window.presses = [];
    TD.mock.invoke = async (name, args) => {
      if (name === cmd) {
        presses.push(args.state);
        if (presses.length === 1) await invoke('set_host_option', { option: 'allowRemoteVddControl', enabled: true });
      }
      return invoke(name, args);
    };
  }, cmd);
  const cases = [['host', 'set_host_enabled', '&scenario=empty&pin=1'], ['preLoginAccess', 'set_pre_login_access', '&pin=1']];
  for (const [lang, text] of Object.entries(texts)) for (const [id, cmd, params] of cases) {
    if (lang !== 'ko' && id !== 'host') continue;
    await withLauncher(params, async (page) => {
      const label = lang + ' ' + id;
      await settingsTab(page, 'host');
      await shows(page, id, false);
      const shown = await page.evaluate(async () => (await TD.ipc.getAppState()).host.state);
      await overtaken(page, cmd);
      await page.locator('#sw-' + id).click();
      const error = page.locator('[data-row=' + id + '] + .kv-err');
      await error.waitFor();
      assert.match(await error.innerText(), text, label);
      assert.equal(await error.locator('button').count(), 0, label + ': the user looks first');
      await shows(page, id, false);
      assert.deepEqual(await page.evaluate(() => presses), [shown], label + ': sent once');
      await page.locator('#tab-system').click();
      await shows(page, 'vddRemote', true);
      await page.locator('#tab-host').click();
      await page.locator('#sw-' + id).click();
      await shows(page, id, true);
      assert.equal(await error.count(), 0, label);
      const now = await page.evaluate(() => presses);
      assert.equal(now.length, 2, label);
      assert.notEqual(now[1], now[0], label);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], label);
    }, lang);
  }
  // The refusal came without news about the host: the values are read again.
  await withLauncher('&scenario=empty&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_host_enabled') { window.changed = true; throw '[td:host.stateChanged] changed'; }
        const reply = await invoke(cmd, args);
        if (cmd === 'get_app_state' && window.changed) reply.host = { ...reply.host, autoLockOnDisconnect: true, state: 'new' };
        return reply;
      };
    });
    await page.locator('#sw-host').click();
    await shows(page, 'autoLockOnDisconnect', true);
  });
  // While the PIN is typed the settings change. The change is sent again as it was pressed, and refused.
  await withLauncher('&scenario=empty&pin=1', async (page) => {
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false, remoteSession: false }, ['set_host_enabled']);
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.presses = [];
      TD.mock.invoke = (cmd, args) => { if (cmd === 'set_host_enabled') presses.push(args.state); return invoke(cmd, args); };
    });
    await settingsTab(page, 'host');
    await page.locator('#sw-host').click();
    await page.locator('.sp-gate-dlg #sp-pin-input').waitFor();
    await page.evaluate(() => TD.mock.invoke('set_allow_ghost_pointer', { enabled: false }));
    await page.locator('.sp-gate-dlg #sp-pin-input').fill('739154');
    await page.keyboard.press('Enter');
    const error = page.locator('[data-row=host] + .kv-err');
    await error.waitFor();
    assert.match(await error.innerText(), texts.ko);
    const [first, second] = await page.evaluate(() => presses);
    assert.ok(first && first === second, 'the name from the press');
    await shows(page, 'host', false);
    await shows(page, 'allowGhostPointer', false);
  });
});

/* The four options are shown as the host has them. The file of the app may say something else. */
test('the options of remote access come from the host and are changed one at a time', async () => {
  const options = [['system', 'vddAuto', 'autoCreateVddOnHeadless'], ['system', 'vddRemote', 'allowRemoteVddControl'], ['system', 'vddCleanup', 'cleanupTempVddOnDisconnect'], ['display', 'clipShare', 'shareClipboardToViewer']];
  await withLauncher('&pin=1', async (page) => {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.changes = [];
      TD.mock.invoke = (cmd, args) => {
        if (/^(set_host_option|update_ui_preferences)$/.test(cmd)) changes.push([cmd, args.option, args.enabled]);
        return invoke(cmd, args);
      };
    });
    await page.locator('#settings-btn').click();
    for (const [tab, id, option] of options) {
      await page.locator('#tab-' + tab).click();
      const sw = page.locator('#sw-' + id);
      // The file says the opposite of the host.
      await page.evaluate(async (option) => {
        const { host, uiPreferences } = await TD.ipc.getAppState();
        TD.mock.emit('tailnet://ui-preferences-changed', { ...uiPreferences, [option]: !host[option] });
      }, option);
      const before = await sw.getAttribute('aria-checked') === 'true';
      assert.equal(before, await page.evaluate(async (o) => (await TD.ipc.getAppState()).host[o], option), option);
      await page.evaluate(() => { changes.length = 0; });
      await sw.click();
      await page.waitForFunction(([id, on]) => { const el = document.getElementById('sw-' + id); return !el.hasAttribute('aria-busy') && el.getAttribute('aria-checked') === String(on); }, [id, !before]);
      assert.deepEqual(await page.evaluate(() => changes), [['set_host_option', option, !before]], option);
    }
  });
});

/* Each preference that goes to a window has a number. A lower one is older, as an event or as an answer. */
test('a late answer of a switch does not bring back an older preference', async () => {
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => { if (cmd === 'update_ui_preferences') window.saved = args.prefs; return invoke(cmd, args); };
    });
    for (const [tab, key, cmd] of [['host', 'allowHostCurtain', 'set_allow_host_curtain'], ['system', 'allowHevc', 'set_allow_hevc']]) {
      await settingsTab(page, tab);
      const toggle = page.locator('#sw-' + key);
      const before = await toggle.getAttribute('aria-checked'), pressed = String(before !== 'true');
      await page.evaluate((cmd) => { hold[cmd] = true; }, cmd);
      await toggle.click();
      await page.waitForFunction((cmd) => waiting[cmd]?.length === 1, cmd);
      // Changed back elsewhere before the answer arrives.
      await page.evaluate(([cmd, enabled]) => { hold = {}; return TD.mock.invoke(cmd, { enabled }); }, [cmd, before === 'true']);
      await page.evaluate((cmd) => release(cmd), cmd);
      await page.waitForFunction((key) => !TD.$('#sw-' + key).hasAttribute('aria-busy'), key);
      await page.waitForFunction(([key, before]) => TD.$('#sw-' + key).getAttribute('aria-checked') === before, [key, before]);
      // The next setting that is saved carries what is there now.
      await page.locator('#tab-display').click();
      await page.locator('#sw-tray').click();
      await page.waitForFunction(() => window.saved && !TD.$('#sw-tray').hasAttribute('aria-busy'));
      assert.equal(String(await page.evaluate((key) => { const value = saved[key]; window.saved = null; return value; }, key)), before, key + ' was ' + pressed + ' only for a moment');
      await page.keyboard.press('Escape');
      await page.waitForFunction(() => !TD.settings.isOpen());
    }
  }, 'ko');
});

test('hosting is not started while an option is still on its way', async () => {
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => TD.ipc.setAllowHostCurtain(true));
    await settingsTab(page, 'host');
    const sw = (id) => page.locator('#sw-' + id);
    const settled = (id, on) => page.locator('#sw-' + id + '[aria-checked="' + on + '"]:not([aria-busy])').waitFor();
    const enabled = async () => [await sw('host').isEnabled(), await sw('preLoginAccess').isEnabled()];
    const starts = () => page.evaluate(() => sent.filter((cmd) => cmd === 'set_host_enabled').length);
    await settled('allowHostCurtain', true);
    // A start that failed offers to try again.
    await sw('host').click();
    await settled('host', false);
    await page.evaluate(() => { fail.set_host_enabled = 'pipe busy'; });
    await sw('host').click();
    const again = page.locator('[data-row=host] + .kv-err button');
    await again.waitFor();
    await page.evaluate(() => { fail = {}; });
    assert.deepEqual([await enabled(), await again.isEnabled()], [[true, true], true]);
    // The option already looks switched off, but the app still has it on.
    const before = await starts();
    // Requests that never reach the app.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.lost = null;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== lost) return invoke(cmd, args);
        await new Promise((resolve) => { window.giveUp = resolve; });
        throw 'pipe busy';
      };
    });
    const curtain = () => sw('allowHostCurtain').getAttribute('aria-checked');
    const timer = () => page.locator('#host-disarm-seg [aria-pressed=true]').getAttribute('data-v');
    for (const [cmd, press] of [['set_allow_host_curtain', () => sw('allowHostCurtain').click()], ['set_host_disarm_at', () => page.locator('#host-disarm-seg [data-v="1h"]').click()]]) {
      await page.evaluate((cmd) => { window.lost = cmd; window.giveUp = null; window.old = TD.$('#sw-host'); }, cmd);
      await press();
      await page.waitForFunction(() => window.giveUp);
      assert.deepEqual([await enabled(), await again.isEnabled()], [[false, false], false], cmd);
      // A press on the switch as it was drawn before.
      await page.evaluate(() => old.click());
      assert.equal(await starts(), before, cmd);
      // The request fails, so the option is as it was, and that is on show when hosting can be started again.
      await page.evaluate(() => { window.lost = null; giveUp(); });
      await page.waitForFunction(() => !TD.$('#sw-host').disabled);
      assert.deepEqual([await enabled(), await again.isEnabled(), await curtain(), await timer()], [[true, true], true, 'true', 'always'], cmd);
    }
    assert.equal(await starts(), before);
    await again.click();
    await settled('host', true);
    // Switching off never waits.
    await page.evaluate(() => { hold = { set_allow_host_curtain: true }; });
    await sw('allowHostCurtain').click();
    await page.waitForFunction(() => waiting.set_allow_host_curtain?.length === 1);
    assert.deepEqual(await enabled(), [true, false]);
    await page.evaluate(() => { fail.set_host_enabled = 'pipe busy'; });
    await sw('host').click();
    await again.waitFor();
    await page.evaluate(() => { fail = {}; });
    assert.equal(await again.isEnabled(), true);
    await again.click();
    await settled('host', false);
    await page.evaluate(() => { hold = {}; release('set_allow_host_curtain'); });
    await page.waitForFunction(() => !TD.$('#sw-host').disabled);
  }, 'ko');
});

test('options of the host are shown as the host has them when only the status of the service fails', async () => {
  await withLauncher('&prelogin=1&uac=1', async (page) => {
    await page.evaluate(async () => {
      await TD.ipc.setAllowHevc(true);
      const invoke = TD.mock.invoke;
      window.down = true;
      // What the app falls back to: its own status.
      const own = (service) => (down ? { ...service, runningAsSystem: false, serviceRuns: null } : service);
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        if (cmd === 'get_service_status') return own(reply);
        return cmd === 'get_app_state' ? { ...reply, service: own(reply.service) } : reply;
      };
    });
    await settingsTab(page, 'system');
    await page.locator('[data-row=service] .bdg:not([data-tip])', { hasText: '실행 중' }).waitFor(); // the status did fail: no version is known
    const sw = (id) => page.locator('#sw-' + id).evaluate((el) => [el.getAttribute('aria-checked'), el.disabled]);
    assert.deepEqual(await sw('allowHevc'), ['true', false]);
    assert.equal(await page.locator('[data-row=uacControl] .bdg-t').innerText(), '활성');
    await page.locator('#tab-host').click();
    assert.deepEqual([await sw('allowUacControl'), await sw('preLoginAccess')], [['true', false], ['true', false]]);
    assert.equal(await page.locator('.prelogin-val .bdg-t').innerText(), '준비됨');
    // What is on can be switched off.
    await page.locator('#sw-allowUacControl').click();
    await page.locator('#sw-allowUacControl[aria-checked=false]:not([aria-busy])').waitFor();
    assert.equal(await page.evaluate(async () => (await TD.ipc.getAppState()).host.allowUacControl), false);
  }, 'ko');
});

/* The virtual monitors also change elsewhere: through a viewer, at the end of a connection, in Windows. `screens` are the
 * numbers that the driver has now, `hold` keeps the answer of a reading back. */
async function withScreens(run) {
  await withLauncher('&vdd=ready', async (page) => {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      Object.assign(window, { screens: [3], asked: 0, now: 0, most: 0, removed: [], fail: false, hold: null });
      // The reading that comes every 5 seconds only comes when the test says so: see regular().
      const later = window.setTimeout, stop = window.clearTimeout;
      let last = 0;
      window.due = new Map();
      window.setTimeout = (run, ms, ...args) => { if (ms !== 5000) return later(run, ms, ...args); due.set(--last, run); return last; };
      window.clearTimeout = (id) => { if (!due.delete(id)) stop(id); };
      window.fiveSeconds = () => { const runs = [...due.values()]; due.clear(); for (const run of runs) run(); };
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'remove_virtual_monitor') { removed.push(args.monitorId); screens = screens.filter((id) => id !== args.monitorId); return true; }
        if (cmd === 'add_virtual_monitor') { screens = screens.concat(Math.max(0, ...screens) + 1); return true; }
        if (cmd !== 'get_virtual_display_status') return invoke(cmd, args);
        asked += 1; now += 1; most = Math.max(most, now);
        try {
          const reply = { ...await invoke(cmd, args), managedMonitorIds: [...screens], virtualCount: screens.length, canAdd: screens.length < 4, canRemove: true };
          if (hold) await hold;
          if (fail === 'enum') return { ...reply, driverState: 'enumerationError', managedMonitorIds: [] };
          if (fail) throw 'driver busy';
          return reply;
        } finally { now -= 1; }
      };
    });
    await run(page);
  }, 'ko');
}
const shownScreens = (page) => page.evaluate(() => [...document.querySelectorAll('[data-row^=vddRm]')].map((row) => Number(row.dataset.row.slice(5))));
const waitScreens = (page, ids) => page.waitForFunction((ids) => [...document.querySelectorAll('[data-row^=vddRm]')].map((row) => row.dataset.row.slice(5)).join() === ids.join(), ids);
// Everything that does not follow this is shown at once, however slow the PC is.
const regular = async (page) => { await page.waitForFunction(() => due.size); await page.evaluate(() => fiveSeconds()); };

test('virtual monitors that were changed elsewhere are shown while their tab is open, and are not asked for otherwise', async () => {
  await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await page.evaluate(() => { screens = [3, 4, 5, 6]; }); // from a viewer
    await regular(page);
    await waitScreens(page, [3, 4, 5, 6]);
    assert.equal(await page.locator('#vdd-add').isDisabled(), true);
    // Another tab: no reading. Back again: at once.
    await page.locator('#tab-display').click();
    await page.waitForTimeout(200);
    const before = await page.evaluate(() => { screens = [5]; fiveSeconds(); return asked; });
    await page.waitForTimeout(200);
    assert.equal(await page.evaluate(() => asked), before);
    await page.locator('#tab-system').click();
    await waitScreens(page, [5]);
    // Closed: no reading. Opened again on this tab: at once.
    await page.evaluate(() => TD.settings.close());
    const closed = await page.evaluate(() => { screens = [5, 7]; fiveSeconds(); return asked; });
    await page.waitForTimeout(200);
    assert.equal(await page.evaluate(() => asked), closed);
    await page.locator('#settings-btn').click();
    await waitScreens(page, [5, 7]);
    // A connection to this PC begins, and ends.
    await page.evaluate(() => { screens = [5]; TD.mock.simulateHost(null, { state: 'connected' }); });
    await waitScreens(page, [5]);
    await page.evaluate(() => { screens = [5, 9]; TD.mock.simulateHost(null, { state: 'disconnected' }); });
    await waitScreens(page, [5, 9]);
    assert.equal(await page.evaluate(() => most), 1);
  });
});

test('the old list of virtual monitors offers nothing until it has been read again', async () => {
  const slow = (page) => page.evaluate(() => { hold = new Promise((done) => { window.go = done; }); });
  const go = (page) => page.evaluate(() => { hold = null; go(); });
  const usable = (page) => page.evaluate(() => [...document.querySelectorAll('#vdd-add, [data-row^=vddRm] button')].map((button) => !button.disabled));
  await withScreens(async (page) => {
    await page.setViewportSize({ width: 900, height: 420 }); // the page can be scrolled
    // Never opened before. Four monitors were added elsewhere since the app started.
    await slow(page);
    await page.evaluate(() => { screens = [3, 4, 5, 6]; });
    await settingsTab(page, 'system');
    const before = await usable(page);
    assert.ok(before.length > 0);
    assert.ok(before.every((on) => !on), 'nothing can be pressed: ' + before);
    assert.match(await page.locator('[data-row=vddState]').innerText(), /확인 중/);
    const at = await page.evaluate(() => { const pane = TD.$('.set-pane'); pane.scrollTop = 60; TD.$('#tab-system').focus(); return pane.scrollTop; });
    assert.ok(at > 0);
    await go(page);
    await waitScreens(page, [3, 4, 5, 6]);
    assert.deepEqual(await usable(page), [false, true, true, true, true]);
    assert.doesNotMatch(await page.locator('[data-row=vddState]').innerText(), /확인 중/);
    assert.deepEqual(await page.evaluate(() => [TD.$('.set-pane').scrollTop, document.activeElement.id]), [at, 'tab-system']);
    // Later readings take nothing away. Another tab and back, and closed and opened again, do; also when nothing has changed.
    await slow(page);
    await regular(page);
    await page.waitForFunction(() => now === 1);
    assert.deepEqual(await usable(page), [false, true, true, true, true]);
    await page.locator('#tab-display').click();
    await page.evaluate(() => { screens = [5]; });
    await page.locator('#tab-system').click(); // the reading that is under way does not know this yet
    assert.ok((await usable(page)).every((on) => !on));
    await page.evaluate(() => {
      window.offered = [];
      new MutationObserver(() => offered.push([...document.querySelectorAll('[data-row^=vddRm] button:enabled')].length)).observe(TD.$('.set-pane'), { childList: true });
    });
    await go(page);
    await waitScreens(page, [5]);
    assert.deepEqual(await usable(page), [true, true]);
    assert.ok((await page.evaluate(() => offered)).every((n) => n <= 1), 'the older answer was offered in between');
    await page.evaluate(() => TD.settings.close());
    await slow(page);
    await page.locator('#settings-btn').click();
    await page.locator('#vdd-add').waitFor();
    assert.deepEqual(await usable(page), [false, false]);
    await go(page);
    await page.waitForFunction(() => !TD.$('#vdd-add').disabled);
    assert.deepEqual(await usable(page), [true, true]);
    // It cannot be read: still nothing, and the reason.
    await page.locator('#tab-display').click();
    await page.evaluate(() => { fail = true; });
    await page.locator('#tab-system').click();
    await page.locator('[data-row=vddState]', { hasText: '모니터 목록을 읽지 못했습니다' }).waitFor();
    assert.deepEqual(await usable(page), [false, false]);
    assert.equal(await page.evaluate(() => most), 1);
    assert.deepEqual(await missingText(page), []);
  });
});

test('an answer that was asked for before the tab came back does not offer the old list', async () => {
  const checking = (page) => page.locator('[data-row=vddState]', { hasText: '확인 중' });
  // The button for the whole tab, the reading after a change here, and the one before a removal, which finds another list.
  for (const [name, press, first, during] of [
    ['check again', '[aria-label="시스템 상태 다시 확인"]', [3], [3]], ['add', '#vdd-add', [3], [3, 4]], ['remove', '[data-row=vddRm3] button', [3, 8], [3, 8]],
  ]) await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await page.waitForFunction(() => now === 0 && !TD.$('#vdd-add').disabled);
    await page.evaluate((first) => { screens = first; hold = new Promise((done) => { window.go = done; }); }, first);
    await page.locator(press).click();
    await page.waitForFunction(() => now === 1);
    assert.deepEqual(await page.evaluate(() => screens), during, name);
    await page.locator('#tab-display').click();
    await page.evaluate(() => { screens = [7]; });
    await page.locator('#tab-system').click();
    assert.equal(await checking(page).count(), 1, name);
    await page.evaluate(() => {
      window.offered = new Set();
      new MutationObserver(() => { for (const row of document.querySelectorAll('[data-row^=vddRm]')) if (row.querySelector('button:enabled')) offered.add(row.dataset.row); }).observe(TD.$('.set-pane'), { childList: true });
      hold = null; go();
    });
    await waitScreens(page, [7]);
    await page.waitForFunction(() => !TD.$('#vdd-add').disabled);
    assert.deepEqual([await page.evaluate(() => [...offered]), await page.evaluate(() => removed), await checking(page).count()], [['vddRm7'], [], 0], name);
  });
});

test('the driver is not left at checking when its installation ends without a list', async () => {
  const DRIVER = '[data-row=vddState]';
  for (const [name, end] of [['cancelled', "Promise.reject('cancelled')"], ['no answer', 'null'], ['too late', "Promise.reject('[td:vdd.installTimeout] timeout')"]]) await withScreens(async (page) => {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'install_virtual_display') { await new Promise((done) => { window.installed = done; }); return eval(window.end); }
        const reply = await invoke(cmd, args);
        return cmd === 'get_virtual_display_status' ? { ...reply, driverState: 'notInstalled', detected: false, managedMonitorIds: [] } : reply;
      };
    });
    await page.evaluate((end) => { window.end = end; }, end);
    await settingsTab(page, 'system');
    const back = async () => { await page.locator('#tab-display').click(); await page.locator('#tab-system').click(); };
    const settled = () => page.waitForFunction((row) => TD.$(row).textContent.includes('미설치'), DRIVER);
    await settled();
    await page.locator('#vdd-install').click();
    await back();
    assert.match(await page.locator(DRIVER).innerText(), /확인 중/, name);
    await page.evaluate(() => installed());
    await settled();
    if (name !== 'too late') return;
    // Its place takes the button that reads the state again. That reading fails.
    await page.evaluate(() => { fail = true; hold = new Promise((done) => { window.go = done; }); });
    await page.locator('#vdd-refresh').click();
    await page.waitForFunction(() => now === 1);
    await back();
    await page.evaluate(() => { const stop = go; hold = null; stop(); });
    await page.locator(DRIVER, { hasText: '모니터 목록을 읽지 못했습니다' }).waitFor();
    assert.doesNotMatch(await page.locator(DRIVER).innerText(), /확인 중/);
  });
});

test('a window that comes back does not offer the list from before', async () => {
  await withScreens(async (page) => {
    const show = (on) => page.evaluate((on) => {
      Object.defineProperty(document, 'hidden', { configurable: true, value: !on });
      document.dispatchEvent(new Event('visibilitychange'));
    }, on);
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await page.waitForFunction(() => now === 0 && !TD.$('#vdd-add').disabled);
    await show(false);
    await page.evaluate(() => { screens = [5, 6]; hold = new Promise((done) => { window.go = done; }); });
    await show(true);
    assert.equal(await page.locator('#vdd-add:enabled, [data-row^=vddRm] button:enabled').count(), 0);
    await page.evaluate(() => { hold = null; go(); });
    await waitScreens(page, [5, 6]);
    assert.equal(await page.locator('[data-row^=vddRm] button:enabled').count(), 2);
    // Another tab: nothing is read.
    await page.locator('#tab-display').click();
    const before = await page.evaluate(() => asked);
    await show(false); await show(true);
    await page.waitForTimeout(300);
    assert.equal(await page.evaluate(() => asked), before);
  });
});

test('a virtual monitor is only removed from the list that the user saw', async () => {
  await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await page.evaluate(() => { screens = [3, 4]; });
    await regular(page);
    await waitScreens(page, [3, 4]);
    await page.evaluate(() => { screens = [4, 7]; }); // changed between showing and pressing
    await page.locator('[data-row=vddRm4] button').click();
    await page.locator('.toasts .toast-message', { hasText: '가상 모니터 목록이 바뀌어 제거하지 않았습니다' }).waitFor();
    assert.deepEqual(await page.evaluate(() => removed), []);
    assert.deepEqual(await shownScreens(page), [4, 7]);
    await page.locator('[data-row=vddRm4] button').click();
    await waitScreens(page, [7]);
    assert.deepEqual(await page.evaluate(() => removed), [4]);
    // Nobody knows the list: nothing is removed.
    await page.evaluate(() => { fail = true; });
    await page.locator('[data-row=vddRm7] button').click();
    const failed = page.locator('[data-row=vddRm7] + .kv-err', { hasText: '모니터 목록을 읽지 못했습니다' });
    await failed.waitFor();
    assert.deepEqual(await page.evaluate(() => removed), [4]);
    // Nothing to try again meanwhile. The error goes when the list can be read again.
    assert.equal(await failed.getByRole('button', { name: '다시 시도' }).isDisabled(), true);
    await page.evaluate(() => { fail = false; });
    await regular(page);
    await failed.waitFor({ state: 'detached' });
    assert.equal(await page.locator('[data-row=vddRm7] button').isEnabled(), true);
    assert.deepEqual(await missingText(page), []);
  });
});

test('a reading of the virtual monitors that fails keeps them, but nothing can be pressed', async () => {
  for (const fail of [true, 'enum']) await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    assert.equal(await page.locator('[data-row=vddRm3] button').isEnabled(), true);
    await page.evaluate((how) => { fail = how; }, fail);
    await regular(page);
    await page.waitForFunction(() => TD.$('#vdd-add')?.disabled);
    assert.deepEqual(await shownScreens(page), [3]);
    assert.equal(await page.locator('[data-row=vddRm3] button').isDisabled(), true);
    assert.match(await page.locator('[data-row=vddState]').innerText(), /모니터 목록을 읽지 못했습니다/);
    if (fail === 'enum') {
      await regular(page);
      await page.locator('#vdd-install').waitFor(); // it stays so
    }
    await page.evaluate(() => { fail = false; });
    await regular(page);
    await page.waitForFunction(() => TD.$('#vdd-add') && !TD.$('#vdd-add').disabled);
  });
});

test('a slow reading of the virtual monitors does not replace a newer one', async () => {
  const slow = (page) => page.evaluate(() => { hold = new Promise((done) => { window.go = done; }); });
  await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await slow(page);
    await page.evaluate(() => { screens = [8]; });
    await regular(page);
    await page.waitForFunction(() => now === 1); // under way with [8]
    await page.locator('#vdd-add').click(); // the change is over before that reading
    await page.waitForFunction(() => screens.length === 2);
    await page.evaluate(() => {
      window.seen = new Set();
      new MutationObserver(() => seen.add([...document.querySelectorAll('[data-row^=vddRm]')].map((row) => row.dataset.row.slice(5)).join())).observe(TD.$('.set-pane'), { childList: true });
      hold = null; go();
    });
    await waitScreens(page, [8, 9]);
    assert.equal(await page.evaluate(() => [...seen].at(-1)), '8,9');
    assert.equal(await page.evaluate(() => seen.has('8')), false, 'the older answer was not shown in between');
    // The button for the whole tab, and a removal, while a reading is under way.
    await slow(page);
    await page.getByRole('button', { name: '시스템 상태 다시 확인' }).click();
    await page.locator('[data-row=vddRm9] button').click();
    await page.evaluate(() => { hold = null; go(); });
    await waitScreens(page, [8]);
    await page.waitForTimeout(500);
    assert.deepEqual([await shownScreens(page), await page.evaluate(() => most)], [[8], 1]);
  });
});

test('the button that checks the system again shows the newest list', async () => {
  const again = (page) => page.getByRole('button', { name: '시스템 상태 다시 확인' }).click();
  const told = (page) => page.locator('.toasts .toast-message', { hasText: '상태 갱신' }).waitFor();
  const wait = (page) => page.evaluate(() => { hold = new Promise((done) => { window.go = done; }); });
  // A reading of the page is on its way with another list when the button is pressed.
  await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await wait(page);
    await page.evaluate(() => { screens = [3, 5]; });
    await regular(page);
    await page.waitForFunction(() => now === 1);
    await page.evaluate(() => { screens = [3, 6]; });
    await again(page);
    await page.evaluate(() => { hold = null; go(); });
    await told(page);
    assert.deepEqual(await shownScreens(page), [3, 6]);
    assert.equal(await page.evaluate(() => most), 1);
  });
  // The rest of the answers of the button is late, and the list is newer since its reading: by a change here, or elsewhere.
  for (const here of [true, false]) await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await page.evaluate(() => {
      const invoke = TD.mock.invoke, late = new Promise((done) => { window.go = done; });
      TD.mock.invoke = async (cmd, args) => { const reply = await invoke(cmd, args); if (cmd === 'get_service_status') await late; return reply; };
    });
    const before = await page.evaluate(() => asked);
    await again(page);
    await page.waitForFunction((n) => asked === n + 1 && now === 0, before);
    if (here) await page.locator('#vdd-add').click();
    else {
      await page.evaluate(() => { screens = [3, 4]; });
      await page.locator('#tab-display').click();
      await page.locator('#tab-system').click();
    }
    await waitScreens(page, [3, 4]);
    await page.evaluate(() => go());
    await told(page);
    assert.deepEqual(await shownScreens(page), [3, 4]);
  });
});

test('an older answer of the button is not shown when a newer reading found nothing new', async () => {
  for (const fail of [false, true]) await withScreens(async (page) => {
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await page.evaluate((how) => {
      const invoke = TD.mock.invoke, late = new Promise((done) => { window.go = done; });
      TD.mock.invoke = async (cmd, args) => { const reply = await invoke(cmd, args); if (cmd === 'get_service_status') await late; return reply; };
      screens = [3, 5]; fail = how; // only for a moment
    }, fail);
    const before = await page.evaluate(() => asked);
    await page.getByRole('button', { name: '시스템 상태 다시 확인' }).click();
    await page.waitForFunction((n) => asked === n + 1 && now === 0, before);
    await page.evaluate(() => { screens = [3]; fail = false; });
    await page.locator('#tab-display').click();
    await page.locator('#tab-system').click();
    await page.waitForFunction((n) => asked === n + 2 && now === 0, before);
    await page.evaluate(() => go());
    await page.locator('.toasts .toast.' + (fail ? 'err' : 'ok')).waitFor();
    assert.deepEqual(await shownScreens(page), [3]);
    assert.equal(await page.locator('#vdd-add').isEnabled(), true);
  });
});

test('the virtual monitors are not read once more after the settings are closed', async () => {
  await withScreens(async (page) => {
    await page.evaluate(() => { hold = new Promise((done) => { window.go = done; }); });
    await settingsTab(page, 'system');
    await page.waitForFunction(() => now === 1);
    // Opened again while the first reading is on its way: one more is wanted. Then closed for good.
    await page.evaluate(() => TD.settings.close());
    await page.locator('#settings-btn').click();
    await page.locator('#tab-system[aria-selected=true]').waitFor();
    await page.evaluate(() => TD.settings.close());
    const before = await page.evaluate(() => { hold = null; go(); return asked; });
    await page.waitForTimeout(500);
    assert.equal(await page.evaluate(() => asked), before);
  });
});

test('a reading of the virtual monitors that never ends does not block the page', async () => {
  await withScreens(async (page) => {
    await page.evaluate(() => {
      const wait = window.setTimeout;
      window.setTimeout = (run, ms, ...rest) => wait(run, ms === 15000 ? 1200 : ms, ...rest);
    });
    await settingsTab(page, 'system');
    await waitScreens(page, [3]);
    await page.evaluate(() => { hold = new Promise((done) => { window.go = done; }); });
    await regular(page);
    await page.waitForFunction(() => now === 1);
    const asked = await page.evaluate(() => window.asked);
    await page.locator('[data-row=vddRm3] button').click(); // waits for that reading
    await page.locator('[data-row=vddRm3] + .kv-err', { hasText: '모니터 목록을 읽지 못했습니다' }).waitFor({ timeout: 4000 });
    assert.equal(await page.locator('#vdd-add').isDisabled(), true);
    await page.getByRole('button', { name: '시스템 상태 다시 확인' }).click();
    await page.locator('.toasts .toast-message', { hasText: '모니터 목록을 읽지 못했습니다' }).waitFor({ timeout: 4000 });
    assert.deepEqual(await page.evaluate(() => [window.asked, most, removed]), [asked, 1, []], 'the driver is not asked a second time meanwhile');
    // It answers after all: from then on everything works again.
    await page.evaluate(() => { screens = [3, 5]; hold = null; go(); });
    await regular(page);
    await waitScreens(page, [3, 5]);
    assert.equal(await page.evaluate(() => window.asked), asked + 1, 'those who gave up are not read for');
    await page.locator('[data-row=vddRm3] button').click();
    await waitScreens(page, [5]);
    assert.deepEqual(await page.evaluate(() => [most, removed]), [1, [3]]);
  });
});

/* What the row of the service says, what the gear warns of, and what the title bar and the row for UAC say at that moment. */
test('the settings say whether the service runs, is stopped, does not answer or is not known', async () => {
  const runs = { runningAsSystem: true, serviceRuns: true }, silent = { runningAsSystem: false, serviceRuns: true }, stopped = { runningAsSystem: false, serviceRuns: false };
  const nobodyKnows = { runningAsSystem: false }; // Windows does not say
  const read = { state: 's7' }, unread = { state: 'a1' }, unchecked = { state: 'a1', connectionUnchecked: true };
  const states = [ // two with the same text never follow each other
    [runs, read, '실행 중', 't-ok', '', ''],
    [stopped, unread, '실행 중 아님', 't-warn', /멈췄거나 설치되지 않았습니다/, 'TailnetDeskSvc가 실행되고 있지 않습니다'],
    [silent, unread, '확인 중', '', '', ''], // it is only starting
    [silent, unchecked, '응답하지 않음', 't-warn', /다시 시작하세요/, 'TailnetDeskSvc가 응답하지 않습니다'],
    [silent, read, '실행 중', 't-ok', '', ''], // only the status failed
    [nobodyKnows, unread, '확인 중', '', '', ''],
    [nobodyKnows, unchecked, '확인할 수 없음', 't-warn', '', ''],
    [nobodyKnows, read, '실행 중', 't-ok', '', ''],
  ];
  for (const lang of LANGUAGES) await withLauncher('', async (page) => {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      const own = (service) => { if (!window.says) return service; const { runningAsSystem, serviceRuns, ...rest } = service; return { ...rest, ...says[0] }; };
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        if (cmd === 'get_service_status') return own(reply);
        return cmd === 'get_app_state' ? { ...reply, service: own(reply.service), host: { ...reply.host, connectionUnchecked: false, ...window.says?.[1] } } : reply;
      };
    });
    const say = (text) => page.evaluate((text) => text && TD.t(text), text);
    for (const [service, host, text, tone, sub, warning] of states) {
      const name = lang + ' ' + JSON.stringify([service, host]);
      await page.evaluate(async (says) => { window.says = says; TD.mock.emit('tailnet://host-state-changed', (await TD.ipc.getAppState()).host); }, [service, host]);
      await settingsTab(page, 'system');
      const row = page.locator('[data-row="service"]');
      await page.waitForFunction((want) => TD.$('[data-row="service"] .bdg-t')?.textContent === want, await say(text)).catch(() => {});
      assert.equal(await row.locator('.bdg-t').textContent(), await say(text), name);
      assert.equal((await row.locator('.bdg').getAttribute('class')).replace('bdg', '').trim(), tone, name);
      const told = await page.evaluate(() => [TD.$('[data-row="service"] .lbl-sub')?.textContent || '', TD.$('#tab-system .nav-warn').hidden, TD.$('#tab-system').dataset.tip || '', TD.$('#settings-btn').classList.contains('warn'), TD.$('#settings-btn').dataset.tip]);
      if (lang === 'ko') assert.match(told[0], sub || /^$/, name);
      assert.equal(await row.evaluate((el) => [...el.querySelectorAll('.lbl-sub')].every((sub) => sub.scrollWidth <= sub.clientWidth + 1)), true, 'what to do can be read in full');
      const tip = await say(warning);
      assert.deepEqual(told.slice(1), [!warning, tip, !!warning, warning ? await say('설정') + ' · ' + tip : await say('설정 · Ctrl+,')], name);
      const checking = text === '확인 중';
      assert.equal(await page.evaluate((text) => TD.$('#self').getAttribute('aria-label').includes(text), await say('확인 중')), checking, name + ': title bar');
      assert.equal(await page.locator('[data-row="uacControl"] .bdg-t').textContent() === await say('확인 중'), checking, name + ': UAC');
      assert.deepEqual(await missingText(page), []);
      await page.evaluate(() => TD.settings.close());
      await page.locator('#settings-panel').waitFor({ state: 'detached' });
    }
  }, lang);
});

/* An app that has not read the service yet names its own options ("a"), although the service may host with access before
 * sign-in. As long as that is possible there is a way to turn it off. */
test('access before sign-in can be turned off whenever the service may be hosting', async () => {
  const UNKNOWN = ['확인할 수 없음', 'turn off'], ON = ['준비됨', 'on'], CHECKING = ['확인 중', 'turn off'], NEEDS_SERVICE = ['서비스 필요', 'disabled'];
  for (const [state, status, unchecked, expected, runs = null] of [ // `runs`: what Windows says, null if nobody knows
    ['s', true, false, ON], ['s', false, false, ON], ['s', true, true, UNKNOWN], ['s', false, true, UNKNOWN],
    ['a', true, false, CHECKING], ['a', false, false, CHECKING], ['a', false, false, NEEDS_SERVICE, false], ['a', false, false, CHECKING, true], ['a', true, true, UNKNOWN], ['a', false, true, UNKNOWN],
  ]) await withLauncher('&prelogin=1&uac=1', async (page) => {
    const row = [state, status, unchecked, runs].join();
    await page.evaluate(async ([state, status, unchecked, runs]) => {
      const invoke = TD.mock.invoke;
      window.turnedOff = 0;
      const own = { allowUacControl: false, uacControlReady: false, preLoginAccessEnabled: false, state: 'a1' };
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_pre_login_access') { if (!args.enabled) turnedOff += 1; throw 'pipe busy'; }
        const reply = await invoke(cmd, args);
        if (cmd === 'get_service_status') return { ...reply, runningAsSystem: status, serviceRuns: runs };
        if (cmd !== 'get_app_state') return reply;
        return { ...reply, service: { ...reply.service, runningAsSystem: status, serviceRuns: runs },
          host: { ...reply.host, ...(state === 'a' ? own : {}), connectionUnchecked: unchecked } };
      };
      TD.mock.emit('tailnet://host-state-changed', (await TD.ipc.getAppState()).host);
    }, [state, status, unchecked, runs]);
    await settingsTab(page, 'host');
    const shown = () => page.evaluate(() => {
      const sw = TD.$('#sw-preLoginAccess');
      return [TD.$('.prelogin-val .bdg-t').textContent, sw.getAttribute('role') !== 'switch' ? 'turn off' : sw.disabled ? 'disabled' : sw.getAttribute('aria-checked') === 'true' ? 'on' : 'off'];
    });
    await page.waitForFunction((text) => TD.$('.prelogin-val .bdg-t').textContent === text, expected[0], { timeout: 3000 }).catch(() => {});
    assert.deepEqual(await shown(), expected, row);
    if (expected !== NEEDS_SERVICE) {
      await page.locator('#sw-preLoginAccess').click();
      await page.waitForFunction(() => turnedOff === 1);
    }
  }, 'ko');
});

/* What Rust tells: `state` begins with "s" once the service was read ("s" alone from an older one), and with "a" while it
 * was not, or when none runs. `readings` are the answers of the app one after the other, the last one for good. */
const READ = { state: 's7' }, OLD = { state: 's' }, UNREAD = { state: 'a1', own: true }, STOPPED = { state: 'a1', own: true, running: false };
const UNCHECKED = { ...UNREAD, unchecked: true }, UNREAD_AGAIN = { ...UNREAD, state: 'a2' }; // stopped, started again
async function withReadings(first, run) {
  await withLauncher('&prelogin=1&uac=1&pin=1', async (page) => {
    await run(page, async (next) => page.evaluate(async (next) => {
      window.reading = next;
      TD.mock.emit('tailnet://host-state-changed', (await TD.ipc.getAppState()).host);
    }, next));
  }, 'ko', `window.reading = ${JSON.stringify(first)}; window.seen = [];
    document.addEventListener('DOMContentLoaded', () => new MutationObserver(() => {
      // The virtual monitors are read each time their tab is chosen, with or without the service.
      for (const el of document.querySelectorAll('.set-pane .bdg-t, .set-pane .lbl-sub, .set-pane .auth-kv')) if (!el.closest('[data-row=vddState]')) seen.push(el.textContent);
    }).observe(document.body, { subtree: true, childList: true, characterData: true }));
    ` + beforeStart((mock) => {
    const invoke = mock.invoke;
    const values = { enabled: false, allowUacControl: false, uacControlReady: false, preLoginAccessEnabled: false, unattendedPinConfigured: false, authModes: ['hostApprovalPopup'] };
    mock.invoke = async (cmd, args) => {
      if (cmd === 'get_service_status') await window.holdStatus;
      const reply = await invoke(cmd, args), { state, own, running = true, runs = running, unchecked = false, ...rest } = window.reading;
      if (cmd === 'get_service_status') return { ...reply, runningAsSystem: running, serviceRuns: runs };
      if (cmd !== 'get_app_state') return reply;
      return { ...reply, service: { ...reply.service, runningAsSystem: running, serviceRuns: runs },
        host: { ...reply.host, ...(own && values), ...rest, state, connectionUnchecked: unchecked, maybeConnected: unchecked } };
    };
  }));
}
const SERVICE_ROWS = {
  host: ['host', 'allowGhostPointer', 'allowUacControl', 'allowHostCurtain', 'autoLockOnDisconnect', 'preLoginAccess', 'firewall'],
  system: ['uacControl', 'allowHevc', 'vddAuto', 'vddRemote', 'vddCleanup'], display: ['clipShare'],
};
// Every row of the service: its text, and whether something in it can be pressed.
async function serviceRows(page) {
  const all = {};
  for (const [tab, rows] of Object.entries(SERVICE_ROWS)) {
    await page.locator('#tab-' + tab).click();
    Object.assign(all, await page.evaluate((rows) => Object.fromEntries(rows.map((row) => {
      const val = document.querySelector(`.set-pane [data-row="${row}"] .val`);
      return [row, [val.textContent, [...val.querySelectorAll('button')].map((b) => (b.getAttribute('role') === 'switch' ? 'switch ' + b.getAttribute('aria-checked') : 'button') + (b.disabled ? ' disabled' : '')).join()]];
    })), rows));
  }
  await page.locator('#tab-host').click();
  return all;
}
const allRows = (text) => Object.fromEntries(Object.values(SERVICE_ROWS).flat().map((row) => [row, ['host', 'preLoginAccess'].includes(row) ? [text + '꺼 두기', 'button'] : [text, '']]));
const sawChecking = (page) => page.evaluate(() => seen.some((text) => text.includes('확인 중')));

test('options of a service that was not read yet are not told from the values of the app', async () => {
  await withReadings(UNREAD, async (page, read) => {
    await settingsTab(page, 'host');
    assert.deepEqual(await serviceRows(page), allRows('확인 중'), 'one failed reading');
    assert.equal(await page.locator('#host-disarm-seg button:not(:disabled), #btn-disarm-extend:not(:disabled)').count(), 0);
    assert.match(await page.locator('[data-row="disarmAt"]').innerText(), /확인 중/);
    assert.match(await page.locator('.auth-kv[data-row="totp"]').innerText(), /확인 중/);
    assert.equal(await page.locator('body.has-host').count(), 0, 'nobody is said to be connected');
    assert.equal(await page.locator('#self-off').innerText(), '원격 허용 · 확인 중');
    assert.doesNotMatch(await page.evaluate(() => TD.$('#self').dataset.tip + TD.$('#self').getAttribute('aria-label')), /꺼짐/);
    assert.doesNotMatch(await page.locator('.lbl-t', { hasText: '연결 승인 팝업' }).getAttribute('data-tip'), /승인 팝업만/);
    assert.deepEqual(await missingText(page), []);
    await read(READ); // and then a good one
    await page.waitForFunction(() => TD.$('#sw-allowUacControl')?.getAttribute('aria-checked') === 'true');
    const rows = await serviceRows(page);
    assert.deepEqual([rows.preLoginAccess, rows.uacControl], [['준비됨', 'switch true'], ['활성', '']]);
    assert.ok(!JSON.stringify(rows).includes('확인 중'), JSON.stringify(rows));
    // A change that failed is not sent again from its row while nobody knows what is there.
    await page.evaluate(() => { const invoke = TD.mock.invoke; TD.mock.invoke = async (cmd, args) => { if (cmd === 'set_allow_host_curtain') throw 'pipe busy'; return invoke(cmd, args); }; });
    await page.locator('#sw-allowHostCurtain').click();
    const again = page.locator('[data-row="allowHostCurtain"] + .kv-err button');
    assert.equal(await again.isEnabled(), true);
    await read(UNREAD_AGAIN);
    await page.waitForFunction(() => !TD.$('#sw-allowHostCurtain'));
    assert.equal(await again.isDisabled(), true);
  });
  await withReadings({ ...UNREAD, running: false, runs: null }, async (page) => {
    await settingsTab(page, 'host');
    assert.deepEqual(await serviceRows(page), allRows('확인 중'), 'Windows does not say whether the service runs');
  });
  await withReadings(UNCHECKED, async (page) => {
    await settingsTab(page, 'host');
    assert.deepEqual(await serviceRows(page), allRows('확인할 수 없음'), 'three failed readings');
    assert.equal(await page.locator('#self-off').innerText(), '원격 허용 · 확인할 수 없음');
    await page.waitForFunction(() => TD.ipc && !TD.$('.auth-kv[data-row="totp"] [aria-busy="true"]'));
    assert.match(await page.locator('.auth-kv[data-row="totp"]').innerText(), /확인할 수 없음/, 'the OTP itself could be read');
  });
});

test('remote access that may be on can always be turned off', async () => {
  for (const [name, told] of [['the event comes', true], ['only the answer comes', false]]) await withReadings({ ...READ, enabled: false }, async (page) => {
    await settingsTab(page, 'host');
    await page.evaluate((told) => {
      const invoke = TD.mock.invoke;
      window.sent = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'get_app_state' && window.sent.length && !told) await new Promise(() => {});
        if (cmd !== 'set_host_enabled') return invoke(cmd, args);
        sent.push(args.enabled);
        if (!args.enabled) throw 'pipe busy';
        if (told) {
          reading = { ...reading, unchecked: true };
          TD.mock.emit('tailnet://host-state-changed', (await invoke('get_app_state')).host);
        }
        throw '[td:host.unchecked] The result could not be checked';
      };
    }, told);
    await page.locator('#sw-host').click();
    await page.locator('[data-row="host"] + .kv-err').waitFor();
    assert.equal(await page.locator('[data-row="host"] .val').innerText().then((text) => text.replace(/\s+/g, ' ')), '확인할 수 없음 꺼 두기', name);
    await page.locator('#sw-host').click();
    await page.waitForFunction(() => sent.length === 2);
    assert.deepEqual(await page.evaluate(() => sent), [true, false], name);
  });
});

test('nothing of the settings protection is sent while the service was not read yet', async () => {
  const gate = { state: 'allowed' }, policy = (local) => ({ revision: 3, remote: 'allowAll', local });
  const theirs = { ...READ, settingsAccess: { support: 'supported', localAuthSupported: true, gate, mutateGate: gate, weakenGate: gate, policy: policy('pinOnly') } };
  const ours = { ...UNREAD, settingsAccess: { support: 'supported', localAuthSupported: false, gate, mutateGate: gate, weakenGate: gate, policy: policy('off') } };
  const watch = (page, hold = false) => page.evaluate((hold) => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'get_settings_access') return { ...reading.settingsAccess };
      if (!['set_settings_protection', 'unlock_settings'].includes(cmd)) return invoke(cmd, args);
      sent.push(cmd); window.from = args.fromService;
      if (hold && cmd === 'set_settings_protection' && sent.length === 1) throw '[td:settings.authRequired] Settings authentication required';
      return cmd === 'unlock_settings' ? reading.settingsAccess : { policy: reading.settingsAccess.policy, access: reading.settingsAccess };
    };
  }, hold);
  const sent = (page) => page.evaluate(() => sent);
  await withReadings(theirs, async (page, read) => {
    await watch(page);
    await settingsTab(page, 'host');
    await page.locator('[data-remote-settings-access="trustedOnly"]').click();
    await page.waitForFunction(() => sent.length === 1 && !TD.$('.sp-controls-mount [aria-busy="true"]'));
    assert.equal(await page.evaluate(() => from), true, 'the app is told whose policy was on show');
    await page.evaluate(() => { sent.length = 0; window.old = TD.$('[data-remote-settings-access="trustedOnly"]'); });
    await read(ours);
    await page.locator('[data-row="settings-protection-unknown"]').waitFor();
    assert.match(await page.locator('[data-row="settings-protection-unknown"]').innerText(), /확인 중/);
    assert.equal(await page.locator('.sp-controls-mount button').count(), 0);
    await page.evaluate(() => old.click()); // a press on the way to the old button
    await page.locator('.toasts .toast-message', { hasText: '아직 확인하지 못했습니다' }).waitFor();
    assert.deepEqual(await sent(page), []);
    await read({ ...ours, unchecked: true });
    await page.waitForFunction(() => TD.$('[data-row="settings-protection-unknown"]').textContent.includes('확인할 수 없음'));
  });
  // The window for the PIN was open before.
  await withReadings({ ...theirs, settingsAccess: { ...theirs.settingsAccess, policy: policy('off') } }, async (page, read) => {
    await watch(page);
    await settingsTab(page, 'host');
    await page.getByRole('switch', { name: '설정 잠금' }).click();
    await page.locator('#sp-pin-input').fill('739154');
    await read(ours);
    await page.locator('#sp-pin-input').press('Enter');
    await page.locator('.sp-gate-dlg .err-msg, .auth-modal .err-msg').filter({ hasText: '아직 확인하지 못했습니다' }).waitFor();
    assert.deepEqual(await sent(page), []);
  });
  // The change was made in the app alone, and the service was started and read before it is sent again.
  const locked = { state: 'authenticationRequired', pin: true, totp: false };
  await withReadings({ ...ours, running: false, settingsAccess: { ...ours.settingsAccess, weakenGate: locked } }, async (page, read) => {
    await watch(page, true);
    await settingsTab(page, 'host');
    await page.locator('[data-remote-settings-access="trustedOnly"]').click();
    await page.locator('#sp-pin-input').fill('739154');
    await read(theirs);
    await page.locator('#sp-pin-input').press('Enter');
    await page.locator('.auth-modal .err-msg').filter({ hasText: '아직 확인하지 못했습니다' }).waitFor();
    assert.deepEqual(await sent(page), ['set_settings_protection'], 'neither the PIN nor the change goes to the service');
    assert.equal(await page.evaluate(() => from), false);
  });
  // The host changes between the reading and the press, and the page did not hear of it: the app decides.
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    await page.evaluate(() => TD.mock.stopService());
    await page.locator('[data-remote-settings-access="trustedOnly"]').click();
    await page.locator('.toasts .toast-message', { hasText: '다른 창에서 설정이 바뀌었습니다' }).waitFor();
    assert.equal(await page.evaluate(async () => (await TD.mock.invoke('get_settings_access')).policy.remote), 'allowAll');
  });
});

test('a PIN is not taken by another host than the one its window was opened for', async () => {
  const told = (page) => page.locator('.auth-modal .err-msg').filter({ hasText: '다른 창에서 설정이 바뀌었습니다' });
  const lease = (page) => page.evaluate(async () => !!(await TD.mock.invoke('get_settings_access')).leaseActive);
  const enter = async (page) => { await page.locator('#sp-pin-input').fill('739154'); await page.locator('#sp-pin-input').press('Enter'); };
  await withLauncher('&pin=1', async (page) => { // to lock the settings of this PC
    await settingsTab(page, 'host');
    await page.getByRole('switch', { name: '설정 잠금' }).click();
    await page.locator('#sp-pin-input').waitFor();
    await page.evaluate(() => TD.mock.stopService());
    await enter(page);
    await told(page).waitFor();
    assert.equal(await lease(page), false);
  });
  await withLauncher('&pin=1', async (page) => { // to open the locked settings
    await page.evaluate(async () => {
      await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
      await TD.mock.invoke('lock_settings');
    });
    await page.locator('#settings-btn').click();
    await page.locator('.sp-gate-dlg input').first().waitFor();
    await page.evaluate(() => TD.mock.stopService());
    await page.locator('.sp-gate-dlg input').first().fill('739154');
    await page.locator('.sp-gate-dlg input').first().press('Enter');
    await told(page).waitFor();
    assert.equal(await page.locator('#settings-panel').count(), 0);
  });
  await withLauncher('&pin=1', async (page) => { // to confirm a change
    await refuseUntilProved(page, { state: 'authenticationRequired', pin: true, totp: false });
    await settingsTab(page, 'host');
    await page.locator('#sw-autoLockOnDisconnect').click();
    await page.locator('#sp-pin-input').waitFor();
    await page.evaluate(() => TD.mock.stopService());
    await enter(page);
    await told(page).waitFor();
    assert.equal(await page.evaluate(() => unlocked), false);
  });
});

test('a recovery goes to the host its window was opened for, and nowhere if that is not known', async () => {
  const lock = (page) => page.evaluate(async () => {
    await TD.mock.invoke('set_settings_protection', { fromService: true, expectedRevision: 0, remote: 'allowAll', local: 'pinOnly' });
    await TD.mock.invoke('lock_settings');
  });
  const watch = (page, extra) => page.evaluate((extra) => {
    const invoke = TD.mock.invoke;
    window.sent = [];
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'recover_settings_protection') sent.push(args.fromService);
      if (extra && cmd === 'get_settings_access') throw '[td:service.unavailable] no answer';
      return invoke(cmd, args);
    };
  }, extra);
  await withLauncher('&pin=1', async (page) => {
    await lock(page);
    await watch(page);
    await page.locator('#settings-btn').click();
    await page.locator('.sp-gate-foot-l button').click();
    await page.evaluate(() => TD.mock.stopService());
    await page.locator('.sp-gate-dlg .btn.danger').last().click();
    await page.locator('.sp-gate-dlg .err-msg').filter({ hasText: '다른 창에서 설정이 바뀌었습니다' }).waitFor();
    assert.deepEqual(await page.evaluate(() => sent), [true]);
  });
  // No answer, and whether a service runs is not known either.
  for (const [runs, want] of [[null, []], [true, [true]], [false, [false]]]) await withReadings({ ...UNREAD, running: false, runs, settingsAccess: null }, async (page) => {
    await watch(page, true);
    await page.locator('#settings-btn').click();
    await page.locator('.sp-gate-dlg .btn.primary').click(); // try again: the way to recover appears
    await page.locator('.sp-gate-dlg .btn.ghost', { hasText: '복구' }).click();
    await page.locator('.sp-gate-dlg .btn.danger').click();
    if (runs === null) await page.locator('.sp-gate-dlg .err-msg').filter({ hasText: '아직 확인하지 못했습니다' }).waitFor();
    else await page.waitForFunction(() => sent.length === 1);
    assert.deepEqual(await page.evaluate(() => sent), want, String(runs));
  });
});

test('the side that a retry tells is taken over by the window, and a known one is kept', async () => {
  await withReadings({ ...UNREAD, running: false, runs: null, settingsAccess: null }, async (page) => {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      const unavailable = (localAuthSupported) => ({ support: 'supported', localAuthSupported, gate: { state: 'unavailable' } });
      window.answers = [null, unavailable(true), unavailable(false)];
      window.sent = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'recover_settings_protection') { sent.push(args.fromService); throw '[td:service.unavailable] no answer'; }
        if (cmd !== 'get_settings_access') return invoke(cmd, args);
        const answer = answers.shift();
        if (!answer) throw '[td:service.unavailable] no answer';
        return answer;
      };
    });
    const again = page.locator('.sp-gate-dlg .btn.primary');
    await page.locator('#settings-btn').click();
    await again.waitFor();
    for (const left of [1, 0]) {
      await again.click();
      await page.waitForFunction((left) => answers.length === left && !TD.$('.sp-gate-dlg .btn.primary').disabled, left);
      assert.match(await page.locator('.sp-gate-dlg .err-msg').innerText(), /아직 확인하지 못했습니다/);
      assert.equal(await page.locator('.sp-gate-dlg').count(), 1);
    }
    await page.locator('.sp-gate-dlg .btn.ghost', { hasText: '관리자 복구' }).click();
    await page.locator('.sp-gate-dlg .btn.danger').click();
    await page.waitForFunction(() => sent.length === 1);
    assert.deepEqual(await page.evaluate(() => sent), [true]);
    assert.equal(await page.locator('#settings-panel').count(), 0);
  });
});

test('after some looks in vain the page says that it cannot tell, and looks less often', async () => {
  await withReadings({ ...UNREAD, running: false, runs: null }, async (page) => {
    await page.evaluate(() => { const invoke = TD.mock.invoke; window.looks = 0; TD.mock.invoke = (cmd, args) => { if (cmd === 'get_app_state') looks += 1; return invoke(cmd, args); }; });
    await settingsTab(page, 'host');
    assert.deepEqual(await serviceRows(page), allRows('확인 중'));
    await page.waitForFunction(() => TD.$('#self-off').textContent === '원격 허용 · 확인할 수 없음' && TD.$('[data-row="host"] .bdg-t').textContent === '확인할 수 없음', null, { timeout: 16000 });
    assert.deepEqual(await serviceRows(page), allRows('확인할 수 없음')); // with the way to turn it off
    const before = await page.evaluate(() => looks);
    await page.waitForTimeout(5000);
    assert.equal(await page.evaluate(() => looks), before);
  });
});

test('one more hour from the title bar waits for the service also after the PIN was asked', async () => {
  const at = Math.floor(Date.now() / 1000) + 1800;
  await withReadings({ ...READ, enabled: true, hostDisarmAtUnix: at }, async (page, read) => {
    await page.evaluate(() => {
      const invoke = TD.mock.invoke, gate = { state: 'allowed' };
      const access = { support: 'supported', localAuthSupported: true, gate, mutateGate: gate, weakenGate: { state: 'authenticationRequired', pin: true, totp: false }, policy: { revision: 1, remote: 'allowAll', local: 'off' } };
      window.tries = 0;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_host_disarm_at') { tries += 1; throw '[td:settings.authRequired] Settings authentication required'; }
        return ['get_settings_access', 'unlock_settings', 'lock_settings'].includes(cmd) ? access : invoke(cmd, args);
      };
    });
    await page.locator('#disarm-chip').click();
    await page.locator('#sp-pin-input').fill('739154');
    await read(UNREAD);
    await page.locator('#sp-pin-input').press('Enter');
    await page.locator('.toasts .toast-message', { hasText: '아직 확인하지 못했습니다' }).waitFor();
    assert.equal(await page.evaluate(() => tries), 1);
  });
});

test('a failed change of the timer is not sent again while the service was not read yet', async () => {
  await withReadings(READ, async (page, read) => {
    await settingsTab(page, 'host');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.tries = 0;
      TD.mock.invoke = async (cmd, args) => { if (cmd === 'set_host_disarm_at') { tries += 1; throw 'pipe busy'; } return invoke(cmd, args); };
    });
    await page.locator('#host-disarm-seg [data-v="1h"]').click();
    const again = page.locator('[data-row="disarmAt"] ~ .kv-err button').first();
    assert.equal(await again.isEnabled(), true);
    await page.evaluate(() => { window.old = TD.$('[data-row="disarmAt"] ~ .kv-err button'); });
    await read(UNREAD);
    await page.waitForFunction(() => TD.$('#host-disarm-seg button').disabled);
    assert.equal(await again.isDisabled(), true);
    await page.evaluate(() => old.click()); // a press on the way to the old button
    assert.equal(await page.evaluate(() => tries), 1);
  });
});

test('a change of the timer waits for the service also after the PIN was asked', async () => {
  await withReadings(READ, async (page, read) => {
    await settingsTab(page, 'host');
    await page.evaluate(() => {
      const invoke = TD.mock.invoke, gate = { state: 'allowed' };
      const access = { support: 'supported', localAuthSupported: true, gate, mutateGate: gate, weakenGate: { state: 'authenticationRequired', pin: true, totp: false }, policy: { revision: 1, remote: 'allowAll', local: 'off' } };
      window.tries = 0;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_host_disarm_at') { tries += 1; throw '[td:settings.authRequired] Settings authentication required'; }
        return ['get_settings_access', 'unlock_settings'].includes(cmd) ? access : invoke(cmd, args);
      };
    });
    await page.locator('#host-disarm-seg [data-v="1h"]').click();
    await page.locator('#sp-pin-input').fill('739154');
    await read(UNREAD);
    await page.locator('#sp-pin-input').press('Enter');
    await page.locator('[data-row="disarmAt"] ~ .kv-err', { hasText: '아직 확인하지 못했습니다' }).waitFor();
    assert.equal(await page.evaluate(() => tries), 1);
  });
});

test('the settings do not open with the access of the app while the service was not read', async () => {
  const gate = (state) => ({ state, pin: true, totp: false });
  const access = (state, local) => ({ support: 'supported', localAuthSupported: true, gate: gate(state), mutateGate: gate(state), weakenGate: gate(state), policy: { revision: 3, remote: 'allowAll', local } });
  const answer = (page, value) => page.evaluate((value) => {
    const invoke = TD.mock.invoke;
    window.asked = 0;
    TD.mock.invoke = async (cmd, args) => { if (cmd !== 'get_settings_access') return invoke(cmd, args); asked += 1; if (value === 'fails') throw '[td:service.unavailable] no answer'; return value; };
  }, value);
  const open = (page) => page.locator('#settings-btn').click();
  await withReadings(UNREAD, async (page) => { // the service has a lock
    await answer(page, access('authenticationRequired', 'pinOnly'));
    await open(page);
    await page.locator('.sp-gate-dlg').waitFor();
    assert.equal(await page.locator('#settings-panel').count(), 0);
  });
  for (const none of ['fails', null]) await withReadings(UNREAD, async (page, read) => {
    await answer(page, none);
    await open(page);
    await page.locator('#settings-panel').waitFor(); // to turn remote access off
    assert.equal(await page.evaluate(() => asked), 1);
    await read({ ...READ, settingsAccess: access('authenticationRequired', 'pinOnly') });
    await page.locator('#settings-panel').waitFor({ state: 'detached' });
  });
  await withReadings(STOPPED, async (page) => { // nothing to ask
    await answer(page, 'fails');
    await open(page);
    await page.locator('#settings-panel').waitFor();
    assert.equal(await page.evaluate(() => asked), 0);
  });
});

test('remote access is not said to be on while the connection to the service is not checked', async () => {
  const header = (page) => page.evaluate(() => [TD.$('#self-dot').className.includes('ok'), TD.$('#self').getAttribute('aria-label').includes('원격 허용 켜짐'), /수신 대기/.test(TD.$('#self').dataset.tip), TD.$('#self-off').hidden ? '' : TD.$('#self-off').textContent]);
  const bound = (page) => page.locator('.kv', { has: page.locator('.lbl-t', { hasText: '수신 주소' }) }).locator('.val').innerText();
  await withReadings({ ...READ, enabled: true }, async (page, read) => {
    await settingsTab(page, 'host');
    assert.deepEqual(await header(page), [true, true, true, '']);
    assert.match(await bound(page), /^100\./);
    await read({ ...READ, enabled: true, unchecked: true });
    await page.waitForFunction(() => !TD.$('#self-off').hidden);
    assert.deepEqual(await header(page), [false, false, false, '원격 허용 · 확인할 수 없음']);
    assert.equal(await bound(page), '확인할 수 없음');
  });
});

test('an unclear answer is shown in the title bar at once and read again, one reading at a time', async () => {
  await withReadings({ ...READ, enabled: false }, async (page) => {
    await settingsTab(page, 'host');
    await page.waitForTimeout(300);
    await page.evaluate(async () => {
      const invoke = TD.mock.invoke;
      window.tailnet = (await invoke('get_app_state', {})).tailnet;
      Object.assign(window, { readings: 0, now: 0, most: 0, fails: true });
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_host_enabled') throw '[td:host.unchecked] The result could not be checked';
        if (cmd !== 'get_app_state') return invoke(cmd, args);
        readings += 1; now += 1; most = Math.max(most, now);
        try {
          if (readings > 1) await new Promise((done) => { window.answer = done; });
          if (fails) throw 'pipe busy';
          return await invoke(cmd, args);
        } finally { now -= 1; }
      };
    });
    await page.locator('#sw-host').click();
    await page.waitForFunction(() => TD.$('#self-off').textContent === '원격 허용 · 확인할 수 없음'); // before the second reading is over
    await page.waitForFunction(() => readings === 2);
    await page.evaluate(() => { TD.mock.emit('tailnet://peers-updated', tailnet); fails = false; }); // it is drawn again meanwhile
    await page.evaluate(() => answer());
    await page.waitForFunction(() => TD.$('#self-off').textContent === '원격 허용 꺼짐');
    assert.equal(await page.evaluate(() => most), 1);
  });
  await withReadings(READ, async (page, read) => {
    await page.waitForTimeout(300);
    await page.evaluate(() => { const invoke = TD.mock.invoke; window.readings = 0; TD.mock.invoke = (cmd, args) => { if (cmd === 'get_app_state') readings += 1; return invoke(cmd, args); }; });
    await read(UNREAD);
    await read(READ); // known before the next reading is due
    await page.waitForTimeout(1200);
    const before = await page.evaluate(() => readings);
    await page.waitForTimeout(1500);
    assert.equal(await page.evaluate(() => readings), before);
  });
});

test('options are shown at once when the first reading is on time, by an older service and without one', async () => {
  for (const [name, reading, uac] of [
    ['on time', READ, ['', 'switch true']], ['older service', OLD, ['', 'switch true']], ['no service', STOPPED, ['', 'switch false disabled']],
  ]) await withReadings(reading, async (page) => {
    await settingsTab(page, 'host');
    const rows = await serviceRows(page);
    assert.deepEqual(rows.allowUacControl, uac, name);
    assert.equal(rows.preLoginAccess[0], name === 'no service' ? '서비스 필요' : '준비됨', name);
    assert.match(rows.allowGhostPointer[1], /^switch (true|false)$/, name);
    assert.equal(await sawChecking(page), false, name);
  });
});

test('a service that stops is not taken for one that was not read yet', async () => {
  await withReadings(READ, async (page, read) => { // the event comes, the new status is still on its way
    await settingsTab(page, 'host');
    await page.evaluate(() => { window.holdStatus = new Promise(() => {}); });
    await read(STOPPED);
    await page.waitForFunction(() => TD.$('.prelogin-val .bdg-t').textContent === '서비스 필요', null, { timeout: 3000 });
    assert.equal(await sawChecking(page), false);
  });
  await withReadings(UNREAD, async (page) => { // it was never read, so there is no event either
    await settingsTab(page, 'host');
    await page.evaluate((next) => { window.reading = next; }, STOPPED);
    await page.waitForFunction(() => TD.$('.prelogin-val .bdg-t').textContent === '서비스 필요', null, { timeout: 6000 });
  });
});

test('no success is told for a value that was changed again before the answer', async () => {
  await withLauncher('&pin=1&prelogin=1', async (page) => {
    await settingsTab(page, 'host');
    // Another window presses at once after this one, and the answer holds what is there then.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke, toast = TD.toast;
      window.told = [];
      TD.toast = (text, tone, options) => { if (tone === 'ok') told.push(text); return toast(text, tone, options); };
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        if (!/^set_/.test(cmd) || !window.again) return reply;
        return invoke(cmd, cmd === 'set_host_disarm_at' ? { disarmAtUnix: again } : { ...args, enabled: !args.enabled, state: (await invoke('get_app_state')).host.state });
      };
    });
    const press = async (locator, successes, name) => {
      await page.evaluate(() => { window.told = []; });
      await locator.click();
      await page.waitForFunction(() => !document.querySelector('.set-pane [aria-busy=true]'));
      await page.waitForFunction((n) => told.length >= n, successes);
      await page.waitForTimeout(50); // and no more
      assert.equal(await page.evaluate(() => told.length), successes, name);
    };
    const later = Math.floor(Date.now() / 1000) + 9000;
    for (const again of [later, null]) {
      await page.evaluate((again) => { window.again = again; }, again);
      const successes = again ? 0 : 1;
      for (const id of ['allowHostCurtain', 'allowUacControl', 'autoLockOnDisconnect', 'allowGhostPointer', 'firewall', 'preLoginAccess', 'host']) {
        const sw = page.locator('#sw-' + id), before = await sw.getAttribute('aria-checked');
        await press(sw, successes, id);
        assert.equal(await sw.getAttribute('aria-checked') === before, !!again, id);
      }
      await press(page.locator('#host-disarm-seg [data-v="1h"]'), successes, 'timer');
      await press(page.locator('#btn-disarm-extend'), successes, 'one hour more');
    }
    await press(page.locator('#sw-host'), 1, 'on again');
    // The answer still holds what was asked for, but the news that it was changed again is here before it.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.late = true;
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        if (!late || !/^set_/.test(cmd)) return reply;
        const state = (await invoke('get_app_state')).host.state;
        await invoke(cmd, cmd === 'set_host_disarm_at' ? { disarmAtUnix: null } : { ...args, enabled: !args.enabled, state });
        return reply;
      };
    });
    for (const id of ['allowHostCurtain', 'firewall', 'host']) {
      const sw = page.locator('#sw-' + id), before = await sw.getAttribute('aria-checked');
      await press(sw, 0, 'late ' + id);
      assert.equal(await sw.getAttribute('aria-checked'), before, id);
    }
    await press(page.locator('#host-disarm-seg [data-v="4h"]'), 0, 'late timer');
    // Only the answer knows it so far.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.late = false;
      TD.mock.invoke = async (cmd, args) => {
        const reply = await invoke(cmd, args);
        return cmd === 'set_allow_host_curtain' ? { ...reply, allowHostCurtain: !args.enabled } : reply;
      };
    });
    await press(page.locator('#sw-allowHostCurtain'), 0, 'only the answer');
  }, 'ko');
});

test('minimized streaming defaults on, persists off and retries a failed change', async () => {
  await withLauncher('&pin=1', async (page) => {
    await page.setViewportSize({ width: 720, height: 440 });
    await settingsTab(page, 'display');
    await page.evaluate(async () => {
      const legacy = { ...await TD.ipc.getUiPreferences() };
      delete legacy.minimizePowerSave;
      TD.mock.emit('tailnet://ui-preferences-changed', legacy);
    });
    const sw = page.getByRole('switch', { name: '최소화 시 전송 줄이기' });
    const settled = (on) => page.locator(`#sw-minimize-power[aria-checked=${on}]:not([aria-busy])`).waitFor();
    const stored = () => page.evaluate(async () => (await TD.ipc.getUiPreferences()).minimizePowerSave);
    await settled(true);
    assert.equal(await sw.getAttribute('aria-describedby'), 'minimize-power-help');
    await sw.press('Space');
    await settled(false);
    assert.equal(await stored(), false);
    await page.evaluate(() => TD.settings.close());
    await settingsTab(page, 'display');
    await settled(false);
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'update_ui_preferences') return invoke(cmd, args);
        TD.mock.invoke = invoke;
        throw '[td:service.fileInUse] Could not read or save settings. A TailnetDesk file is in use';
      };
    });
    await sw.click();
    const error = page.locator('[data-row=minimize-power] + .kv-err');
    const retry = error.locator('button');
    await retry.waitFor();
    assert.match(await error.innerText(), /파일이 사용 중입니다/);
    await settled(false);
    assert.equal(await stored(), false);
    // Another window saves while the user is deciding whether to retry.
    const tray = await page.evaluate(async () => {
      const prefs = await TD.ipc.getUiPreferences();
      await TD.ipc.updateUiPreferences({ ...prefs, closeToTray: !prefs.closeToTray });
      return !prefs.closeToTray;
    });
    await page.locator(`#sw-tray[aria-checked=${tray}]`).waitFor();
    await retry.click();
    await settled(true);
    assert.equal(await stored(), true);
    assert.equal(await page.evaluate(async () => (await TD.ipc.getUiPreferences()).closeToTray), tray);
    assert.equal(await retry.count(), 0);
  });
});

test('a failed save does not bring back older preferences', async () => {
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'display');
    const shown = () => page.evaluate(() => ['tray', 'clipAuto'].map((id) => TD.$('#sw-' + id).getAttribute('aria-checked')));
    const stored = () => page.evaluate(async () => { const p = await real('get_ui_preferences'); return [p.closeToTray, p.clipboardAutoSync].map(String); });
    await page.evaluate(() => {
      window.real = TD.mock.invoke;
      window.lost = true;
      TD.mock.invoke = async (cmd, args) => {
        if (lost && cmd === 'update_ui_preferences') { await new Promise((resolve) => { window.go = resolve; }); throw 'pipe busy'; }
        if (lost && cmd === 'get_ui_preferences') throw 'pipe busy';
        return real(cmd, args);
      };
    });
    const [tray, clip] = await shown(), other = String(clip !== 'true');
    await page.locator('#sw-tray').click();
    await page.waitForFunction(() => window.go);
    await page.evaluate(async (on) => real('update_ui_preferences', { prefs: { ...await real('get_ui_preferences'), clipboardAutoSync: on } }), other === 'true');
    await page.evaluate(() => go());
    await page.locator('[data-row=tray] + .kv-err').waitFor();
    assert.deepEqual(await shown(), [tray, other]);
    await page.evaluate(() => { window.lost = false; });
    await page.locator('[data-row=tray] + .kv-err button').click();
    await page.waitForFunction((tray) => { const sw = TD.$('#sw-tray'); return !sw.hasAttribute('aria-busy') && sw.getAttribute('aria-checked') !== tray; }, tray);
    assert.deepEqual([await shown(), await stored()], [[String(tray !== 'true'), other], [String(tray !== 'true'), other]]);
  }, 'ko');
});

test('a folder that is answered between a failed save and a failed reading is kept', async () => {
  await withLauncher('&pin=1', async (page) => {
    await settingsTab(page, 'host');
    const folder = () => page.locator('.recv-path').innerText();
    const usual = await folder();
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_file_receive_dir') {
          const reply = await invoke(cmd, args); // every window hears of it, without the folder
          await new Promise((resolve) => { window.answerFolder = resolve; });
          return reply;
        }
        if (cmd === 'update_ui_preferences') throw 'pipe busy';
        if (cmd === 'get_ui_preferences') { await new Promise((resolve) => { window.go = resolve; }); throw 'pipe busy'; }
        return invoke(cmd, args);
      };
    });
    await page.locator('#recv-pick').click();
    await page.waitForFunction(() => window.answerFolder);
    await page.locator('#tab-display').click();
    const tray = await page.locator('#sw-tray').getAttribute('aria-checked');
    await page.locator('#sw-tray').click();
    await page.waitForFunction(() => window.go); // the save failed, and the preferences are being read again
    await page.evaluate(() => answerFolder());
    await page.locator('.toasts .toast', { hasText: '저장 위치를 바꿨습니다' }).waitFor();
    await page.evaluate(() => go());
    await page.locator('[data-row=tray] + .kv-err').waitFor();
    assert.equal(await page.locator('#sw-tray').getAttribute('aria-checked'), tray);
    await page.locator('#tab-host').click();
    assert.notEqual(await folder(), usual);
  }, 'ko');
});

test('the late answer about the folder changes only the folder', async () => {
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    const shown = () => page.evaluate(() => ['tray', 'clipAuto'].map((id) => TD.$('#sw-' + id).getAttribute('aria-checked')));
    const folder = () => page.locator('.recv-path').innerText();
    const saved = (dir) => until(page, async (dir) => !!(await TD.mock.invoke('get_ui_preferences')).fileReceiveDir === dir, dir);
    await settingsTab(page, 'display');
    let [tray, clip] = await shown();
    const usual = await (async () => { await page.locator('#tab-host').click(); return folder(); })();
    for (const [button, dir] of [['#recv-pick', true], ['#recv-reset', false]]) {
      await page.evaluate(() => { hold = { set_file_receive_dir: true }; });
      await page.locator(button).click();
      await page.waitForFunction(() => waiting.set_file_receive_dir?.length === 1);
      await saved(dir);
      // Another window changes something else, and this one is saving a switch when the answer comes.
      clip = String(clip !== 'true');
      await page.evaluate(async (on) => TD.mock.invoke('update_ui_preferences', { prefs: { ...await TD.mock.invoke('get_ui_preferences'), clipboardAutoSync: on } }), clip === 'true');
      await page.locator('#tab-display').click();
      assert.deepEqual(await shown(), [tray, clip]);
      if (dir) {
        // Its change has not reached the app yet.
        await page.evaluate(() => {
          const invoke = TD.mock.invoke;
          TD.mock.invoke = async (cmd, args) => {
            if (cmd === 'update_ui_preferences') { TD.mock.invoke = invoke; await new Promise((resolve) => { window.go = resolve; }); }
            return invoke(cmd, args);
          };
        });
        await page.locator('#sw-tray').click();
        await page.waitForFunction(() => window.go);
        tray = String(tray !== 'true');
      }
      await page.evaluate(() => { hold = {}; release('set_file_receive_dir'); });
      await page.locator('.toasts .toast', { hasText: dir ? '저장 위치를 바꿨습니다' : '기본값으로 되돌렸습니다' }).waitFor();
      assert.deepEqual(await shown(), [tray, clip], button);
      await page.locator('#tab-host').click();
      if (dir) {
        assert.notEqual(await folder(), usual);
        await page.evaluate(() => go());
        await page.locator('#tab-display').click();
        await page.waitForFunction(() => !TD.$('#sw-tray').hasAttribute('aria-busy'));
        assert.deepEqual(await shown(), [tray, clip], button);
        await page.locator('#tab-host').click();
      }
      assert.equal(await folder() === usual, !dir, button);
      assert.equal(await page.locator('#recv-reset').isEnabled(), dir);
    }
  }, 'ko');
});

test('older preferences that arrive late are ignored', async () => {
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await settingsTab(page, 'display');
    const theme = () => page.evaluate(() => [document.documentElement.dataset.theme, TD.$('#sw-tray').getAttribute('aria-checked')]);
    const elsewhere = (prefs) => page.evaluate(async (prefs) => TD.mock.invoke('update_ui_preferences', { prefs: { ...await TD.mock.invoke('get_ui_preferences'), ...prefs } }), prefs);
    // The answer of the switch is older than what another window stored meanwhile.
    await page.evaluate(() => { hold.update_ui_preferences = true; });
    await page.locator('#sw-tray').click();
    await page.waitForFunction(() => waiting.update_ui_preferences?.length === 1);
    await page.evaluate(() => { hold = {}; });
    await until(page, async () => (await TD.mock.invoke('get_ui_preferences')).closeToTray === false); // saved, only the answer is out
    await elsewhere({ theme: 'dark' });
    assert.deepEqual(await theme(), ['dark', 'false']);
    await page.evaluate(() => release('update_ui_preferences'));
    await page.waitForFunction(() => !TD.$('#sw-tray').hasAttribute('aria-busy'));
    assert.deepEqual(await theme(), ['dark', 'false']);
    // The next change is put on the newest preferences, not on the late ones.
    await page.locator('#sw-clipAuto').click();
    await page.waitForFunction(() => !TD.$('#sw-clipAuto').hasAttribute('aria-busy'));
    assert.deepEqual(await page.evaluate(async () => { const p = await TD.ipc.getUiPreferences(); return [p.theme, p.closeToTray, p.clipboardAutoSync]; }), ['dark', false, true]);
    await page.keyboard.press('Escape');
    // The same for the answer to a change in the PC list, and for an event that was overtaken.
    const rows = () => page.locator('#list > .prow:not(.is-hidden)').count();
    const all = await rows(), old = await page.evaluate(() => TD.ipc.getUiPreferences());
    const [one, two] = await page.evaluate(() => TD.$$('#list > .prow').map((li) => li.dataset.peer));
    await page.evaluate(() => { hold.set_peer_hidden = true; });
    await page.locator('#list > .prow').first().click({ button: 'right' });
    await page.getByText('목록에서 숨기기').click();
    await page.waitForFunction(() => waiting.set_peer_hidden?.length === 1);
    await page.evaluate((ids) => TD.mock.invoke('set_hidden_peers', { peerIds: ids }), [one, two]);
    assert.equal(await rows(), all - 2);
    await page.evaluate(() => { hold = {}; release('set_peer_hidden'); });
    await page.locator('.toasts .toast', { hasText: '숨겼습니다' }).waitFor();
    assert.equal(await rows(), all - 2);
    await page.evaluate((prefs) => TD.mock.emit('tailnet://ui-preferences-changed', { ...prefs, theme: 'light' }), old);
    assert.equal(await rows(), all - 2);
    assert.equal(await page.evaluate(() => document.documentElement.dataset.theme), 'dark');
  });
});

/* The time of the timer passes during a connection: remote access stays on until it ends, and the screen says so. */
test('a timer that ran out during a connection is still shown', async () => {
  const text = { ko: '이 연결이 끝나면 원격 허용이 꺼집니다.', en: 'Remote access turns off when this connection ends.', zh: '此连接结束后，远程允许将关闭。', ja: 'この接続が終わると、リモート許可はオフになります。' };
  for (const [lang, over] of Object.entries(text)) await withLauncher('&pin=1&disarm=40', async (page) => {
    await page.evaluate(() => TD.mock.simulateHost());
    await settingsTab(page, 'host');
    const row = page.locator('[data-row=disarmAt] .lbl-sub'), note = page.locator('#host-live');
    const chosen = () => page.locator('#host-disarm-seg [aria-pressed=true]').count();
    assert.notEqual(await row.innerText(), over);
    assert.ok(!(await note.innerText()).includes(over));
    assert.equal(await chosen(), 1);
    await page.clock.runFor(61000);
    assert.equal(await row.innerText(), over, lang);
    assert.ok((await note.innerText()).includes(over), lang);
    assert.equal(await chosen(), 0, 'not shown as "off"');
    if (process.env.TND_SP_SHOTS) await page.screenshot({ path: process.env.TND_SP_SHOTS + '/timer-' + lang + '.png' });
    // It can still be extended, and it runs again.
    if (lang === 'ko') {
      await page.locator('#btn-disarm-extend').click();
      await page.clock.runFor(1000);
      await page.locator('#set-disarm-live').waitFor();
      assert.ok(!(await note.innerText()).includes(over));
      await page.clock.runFor(3700000);
      assert.equal(await row.innerText(), over);
    }
    await page.keyboard.press('Escape');
    if (process.env.TND_SP_SHOTS) await page.screenshot({ path: process.env.TND_SP_SHOTS + '/timer-list-' + lang + '.png' });
    await note.locator('.hl-disc, button').last().click();
    await page.clock.runFor(1000);
    await page.waitForFunction(() => TD.$('#host-live').hidden);
    await settingsTab(page, 'host');
    assert.equal(await page.locator('#sw-host').getAttribute('aria-checked'), 'false', lang);
    assert.notEqual(await row.innerText(), over, lang);
    assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
  }, lang, null, true);
});

// Changes the mock before the page makes its first call.
const beforeStart = (change) => `(() => {
  let mock;
  window.TD = {};
  Object.defineProperty(window.TD, 'mock', { get: () => mock, set(value) { mock = value; (${change})(value); } });
})()`;

/* A request that arrives while the first state is being read is not in that state. It is new, not expired. */
test('a connection request that arrives during the start stays open', async () => {
  for (const lang of LANGUAGES) await withLauncher('', async (page) => {
    await page.locator('.approval').waitFor();
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.approval').count(), 1, lang);
    assert.equal(await page.evaluate(() => TD.launcherState().approvalOpen === window.asked), true, lang);
    assert.deepEqual(await toastTexts(page), [], lang);
  }, lang, beforeStart(`(mock) => {
    const invoke = mock.invoke;
    let first = true;
    mock.invoke = async (cmd, args) => {
      const answer = await invoke(cmd, args);
      if (cmd !== 'get_app_state' || !first) return answer;
      first = false;
      const old = JSON.parse(JSON.stringify(answer));
      window.asked = mock.simulateApproval().requestId;
      await new Promise((resolve) => setTimeout(resolve, 100));
      return old;
    };
  }`));
});

/* Without one of its events the list would silently miss requests. */
test('the launcher says when it could not listen to an event', async () => {
  for (const lang of LANGUAGES) {
    const warnings = [];
    await withLauncher('', async (page) => {
      const text = await page.evaluate(() => TD.t('새 연결 요청이나 상태 변화가 바로 표시되지 않을 수 있습니다 · 앱을 다시 시작하세요'));
      const toast = page.locator('.toasts .toast.err', { hasText: text });
      await toast.waitFor();
      assert.equal(await page.locator('#list > .prow').count() > 0, true, 'the list is there all the same');
      assert.deepEqual(await page.evaluate(() => window.warned), ['listen tailnet://approval-requested'], lang);
      await page.clock.fastForward(300000);
      assert.equal(await toast.count(), 1, 'still there for someone who opens the window later');
      assert.deepEqual(await missingText(page), [], lang);
    }, lang, beforeStart(`(mock) => {
      const listen = mock.listen, warn = console.warn;
      window.warned = [];
      console.warn = (...args) => { if (args[0] === 'listen') window.warned.push(args.join(' ')); warn(...args); };
      mock.listen = async (event, cb) => { if (event === 'tailnet://approval-requested') throw 'listener refused'; return listen(event, cb); };
    }`), true);
  }
});

/* The PIN was right and the change is on its way, so it cannot be taken back. Its result is told, and nothing stays busy or unlocked.
   The service ends every unlocking with the change, and so does the preview. */
test('closing the PIN window while the protection is being saved leaves a clean state', async () => {
  for (const error of [undefined, 'pipe busy']) for (const all of [false, true]) {
    await withLauncher('&pin=1', async (page) => {
      const label = error + ' ' + all;
      await holdReplies(page);
      await settingsTab(page, 'host');
      await page.evaluate(([late, before]) => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = async (cmd, args) => {
          if (cmd !== 'set_settings_protection') return invoke(cmd, args);
          // The settings are closed meanwhile: only what was changed before that can still succeed.
          let reply = before && !late && await invoke(cmd, args);
          await new Promise((resolve) => { (waiting[cmd] ||= []).push(resolve); });
          if (late) throw late; // refused before anything was changed
          reply ||= await invoke(cmd, args);
          return { ...reply, access: await invoke('lock_settings') };
        };
      }, [error, all]);
      const row = page.locator('[data-row=local-settings-auth] .switch');
      await row.click();
      await page.locator('#sp-pin-input').fill('739154');
      await page.keyboard.press('Enter');
      await page.waitForFunction(() => waiting.set_settings_protection?.length === 1);
      await page.keyboard.press('Escape');
      await page.locator('.sp-gate-dlg').waitFor({ state: 'detached' });
      if (all) {
        await page.keyboard.press('Escape');
        // A saved change has ended the unlock already.
        await page.waitForFunction((failed) => !TD.settings.isOpen() && (!failed || sent.includes('lock_settings')), !!error);
      }
      await page.evaluate(() => { hold = {}; release('set_settings_protection'); });
      await page.locator('.toasts .toast.' + (error ? 'err' : 'ok')).waitFor();
      if (!all && error) {
        await page.waitForFunction(() => {
          const sw = document.querySelector('[data-row=local-settings-auth] .switch');
          return sw && !sw.disabled && sw.getAttribute('aria-checked') === 'false';
        });
        await page.keyboard.press('Escape');
      }
      // Saved, the settings are locked at once and close by themselves.
      await page.waitForFunction(() => !TD.settings.isOpen() && sent.includes('lock_settings'));
      // Opened again, the settings are locked if the change was saved, and usable if it was not.
      await page.locator('#settings-btn').click();
      if (!error) await page.locator('.sp-gate-dlg #sp-pin-input').waitFor();
      else {
        await page.waitForFunction(() => TD.settings.isOpen());
        assert.equal(await row.isEnabled(), true, label);
        assert.equal(await row.getAttribute('aria-checked'), 'false', label);
      }
    });
  }
});

/* The two lists are independent: one that never answers does not hide the other. */
test('the OTP state and the one-time codes do not wait for each other', async () => {
  await withLauncher('&pin=1&totp=1', async (page) => {
    await holdReplies(page);
    await forgetTotp(page);
    await page.evaluate(() => { hold.list_one_time_codes = true; });
    await settingsTab(page, 'host');
    await page.locator('[data-mode=PinAndTotp][aria-pressed=true]').waitFor();
    assert.equal(await page.locator('.auth-otc-empty').innerText(), '확인 중');
  }, 'ko');
  await withLauncher('&pin=1&totp=1', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => { hold.list_one_time_codes = true; fail.get_totp_status = 'pipe busy'; });
    await settingsTab(page, 'host');
    await page.locator('[data-action=totp-retry]:enabled').waitFor({ timeout: 5000 });
  }, 'ko');
  await withLauncher('&pin=1&totp=1', async (page) => {
    await holdReplies(page);
    await forgetTotp(page);
    await page.evaluate(() => { hold.get_totp_status = true; fail.list_one_time_codes = 'pipe busy'; });
    await settingsTab(page, 'host');
    await page.locator('[data-action=otc-retry]:enabled').waitFor();
    await page.evaluate(() => { fail = {}; });
    await page.locator('[data-action=otc-retry]').click();
    await page.locator('.auth-otc-row').first().waitFor();
    assert.equal(await page.locator('[data-mode=PinAndTotp]').isDisabled(), true);
  }, 'ko');
});

/* Closing the settings ends its reads. The next sheet starts its own, and an old answer changes nothing. */
test('a read from a closed settings sheet does not reach the next one', async () => {
  await withLauncher('', async (page) => {
    await holdReplies(page);
    const codes = page.locator('.auth-otc-row');
    const count = (cmd) => page.evaluate((c) => sent.filter((x) => x === c).length, cmd);
    const pending = (cmd, n) => page.waitForFunction(([c, k]) => waiting[c]?.length === k, [cmd, n]);
    const settled = () => page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 50)));
    await page.evaluate(() => { hold.list_one_time_codes = hold.get_totp_status = true; });
    await settingsTab(page, 'host');
    await pending('list_one_time_codes', 1);
    await page.keyboard.press('Escape');
    // The first answers were taken before the code was issued and OTP was set up.
    await page.evaluate(async () => {
      await TD.mock.invoke('issue_one_time_code', { ttlSecs: 7200, viewOnly: true });
      await TD.mock.invoke('confirm_totp_setup', { secretBase32: 'A'.repeat(32), code: '123456', mode: 'totpOnly' });
    });
    const listed = await page.evaluate(async () => {
      hold = {};
      const { codes } = await TD.mock.invoke('list_one_time_codes');
      hold.list_one_time_codes = hold.get_totp_status = true;
      return codes.length;
    });
    const before = await count('list_one_time_codes');
    await settingsTab(page, 'host');
    await pending('list_one_time_codes', 2);
    assert.equal(await count('list_one_time_codes'), before + 1, 'the new sheet reads for itself');
    await page.evaluate(() => { release('list_one_time_codes'); release('get_totp_status'); });
    await settled();
    assert.equal(await codes.count(), 0, 'the old list is dropped');
    assert.equal(await page.locator('.auth-mode-seg [data-mode=TotpOnly]').getAttribute('aria-pressed'), 'true');
    await page.evaluate(() => { release('list_one_time_codes'); release('get_totp_status'); });
    await page.waitForFunction((n) => document.querySelectorAll('.auth-otc-row').length === n, listed);
    await page.keyboard.press('Escape');

    // The security log works the same way, and a failure of the old read is not shown either.
    await page.evaluate(() => { hold = { get_security_log: true, get_diag_summary: true }; });
    await settingsTab(page, 'security');
    await pending('get_security_log', 1);
    await page.keyboard.press('Escape');
    await settingsTab(page, 'security');
    await pending('get_security_log', 2);
    await page.evaluate(() => { release('get_security_log', 'too old'); release('get_diag_summary'); });
    await settled();
    assert.equal(await page.locator('.sr-err-line').count(), 0);
    await page.evaluate(() => { release('get_security_log'); release('get_diag_summary'); });
    await page.locator('.sr-row').first().waitFor();
  });
});

/* The answer to a read sent before the records were cleared still holds the cleared records. */
test('cleared security records do not come back with an older read', async () => {
  await withLauncher('', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => { hold = { get_security_log: true, get_diag_summary: true }; });
    await settingsTab(page, 'security');
    await page.waitForFunction(() => waiting.get_security_log?.length === 1 && waiting.get_diag_summary?.length === 1);
    await page.locator('.sr-btn-clear').click();
    await page.locator('.dlg .dlg-f .btn.danger').click();
    await page.locator('.toasts .toast.ok').waitFor();
    const count = (tab) => page.locator('.sr-tabs [data-tab=' + tab + '] .sr-cnt').innerText();
    assert.deepEqual([await count('access'), await count('alerts')], ['1', '0']);
    await page.evaluate(() => { release('get_security_log'); release('get_diag_summary'); });
    // The rest of that read is still good.
    await page.waitForFunction(() => Number(document.querySelector('.sr-tabs [data-tab=diag] .sr-cnt').textContent) > 0);
    assert.deepEqual([await count('access'), await count('alerts')], ['1', '0']);
  });
});

/* The security log and the diagnostics are read separately. "Nothing was blocked" needs a log that was read. */
test('a failed diagnostics read does not empty the security log, and an unread log is not called empty', async () => {
  for (const lang of LANGUAGES) {
    await withLauncher('', async (page) => {
      await holdReplies(page);
      const text = (key, vars) => page.evaluate(([k, v]) => TD.t(k, v), [key, vars]);
      const pane = page.locator('.sr-scroll');
      const count = (tab) => page.locator('.sr-tabs [data-tab=' + tab + '] .sr-cnt').innerText();
      const problem = page.locator('.sr-err-line');
      const tab = (id) => page.locator('.sr-tabs [data-tab=' + id + ']').click();
      const NONE = [await text('최근 {days}일간 접속·정책 기록이 없습니다.', { days: 14 }),
        await text('최근 {days}일간 실패·차단 시도가 없습니다.', { days: 14 }), await text('기록된 진단 항목이 없습니다.')];
      const LOG_FAILED = await text('보안 기록을 불러오지 못했습니다');
      const DIAG_FAILED = await text('진단 항목을 불러오지 못했습니다');
      const reopen = async (failing) => {
        await page.keyboard.press('Escape');
        await page.evaluate((f) => { fail = f; }, failing);
        await settingsTab(page, 'security');
      };

      // Only the diagnostics fail: the warnings stay visible.
      await page.evaluate(() => { fail = { get_diag_summary: 'pipe busy' }; });
      await settingsTab(page, 'security');
      await tab('alerts');
      await pane.locator('.sr-row').first().waitFor();
      assert.equal(await problem.count(), 0, lang);
      await tab('diag');
      assert.equal(await pane.innerText(), DIAG_FAILED, lang);
      assert.equal(await count('diag'), '–');
      await page.evaluate(() => { fail = {}; });
      await problem.locator('button').click();
      await pane.locator('.sr-diag-row').first().waitFor();
      assert.equal(await problem.count(), 0, lang);

      // Only the log fails: no tab says that nothing happened.
      await reopen({ get_security_log: 'pipe busy' });
      await pane.locator('.sr-diag-row').first().waitFor();
      for (const id of ['access', 'alerts']) {
        await tab(id);
        assert.equal(await pane.innerText(), LOG_FAILED, lang);
        assert.equal(await count(id), '–');
        assert.equal(await problem.count(), 1, lang);
      }
      await page.evaluate(() => { fail = {}; });
      await problem.locator('button').click();
      await pane.locator('.sr-row').first().waitFor();

      // Nothing is claimed while the first read is still running, either.
      await page.keyboard.press('Escape');
      await page.evaluate(() => { hold = { get_security_log: true }; });
      await settingsTab(page, 'security');
      await page.waitForFunction(() => waiting.get_security_log?.length === 1);
      assert.equal(await pane.innerText(), await text('불러오는 중'), lang);
      await page.evaluate(() => { hold = {}; release('get_security_log'); });
      await pane.locator('.sr-row').first().waitFor();
      assert.ok(!NONE.includes(await pane.innerText()));
      assert.deepEqual(await missingText(page), [], lang);
    }, lang);
  }
});

/* The list saves its filter, dismissed key warnings and layouts through the queue of the settings screen,
   so two saves cannot overwrite each other with an older copy of the whole file. */
test('the PC list saves only what it changed, behind the saves of the settings screen', async () => {
  await withLauncher('', async (page) => {
    const saved = () => page.evaluate(async () => {
      const p = await TD.mock.invoke('get_ui_preferences');
      return { theme: p.theme, online: p.launcherFilter.onlineOnly, dismissed: Object.keys(p.dismissedKeyExpiries).length };
    });
    const start = await saved();
    assert.deepEqual([start.online, start.dismissed], [false, 0]);
    // A theme save hangs while the list changes two things. The request is held here, not only its answer.
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.gate = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'update_ui_preferences') return invoke(cmd, args);
        const refuse = await new Promise((resolve) => gate.push(resolve));
        if (refuse) throw '[td:prefs.failed] Settings could not be saved';
        return invoke(cmd, args);
      };
      window.waitGate = async () => { while (!gate.length) await new Promise((r) => setTimeout(r, 5)); return gate.length; };
    });
    await settingsTab(page, 'display');
    await page.locator('[data-row=theme] [data-v=dark]').click();
    await page.keyboard.press('Escape');
    const chip = page.locator('[data-dismiss-key]');
    const chips = await chip.count();
    assert.ok(chips > 0);
    await chip.first().click();
    await page.locator('#lf-btn').click();
    await page.locator('#lf-anchor [role=switch]').first().click();
    await page.keyboard.press('Escape');
    assert.equal(await page.evaluate(() => waitGate()), 1, 'one save at a time');
    // Let the newest request finish first: without the queue the older copies would win.
    await page.evaluate(async () => { for (let i = 0; i < 3; i++) { await waitGate(); gate.pop()(); await new Promise((r) => setTimeout(r, 20)); } });
    const after = await saved();
    assert.deepEqual([after.theme, after.online, after.dismissed], ['dark', true, 1]);

    // A save that fails takes its own change back, on screen too, and leaves the one behind it alone.
    assert.equal(await chip.count(), chips - 1);
    await page.locator('#lf-btn').click();
    await page.locator('#lf-anchor [role=switch]').first().click();
    await page.locator('#lf-anchor [role=switch]').first().click();
    await page.keyboard.press('Escape');
    await page.evaluate(async () => { await waitGate(); gate.pop()(true); await new Promise((r) => setTimeout(r, 20)); await waitGate(); gate.pop()(); });
    await page.locator('.toasts .toast.err').waitFor();
    await page.waitForFunction(() => TD.launcherState().filter.onlineOnly === true);
    assert.equal((await saved()).online, true);
  });
  // The layout that a connection uses is saved the same way. It changes another field than the filter.
  await withLauncher('&qaconnect=30', async (page) => {
    const peer = 'pL3x9ACNTRL';
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.open = () => null;
      window.gate = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'update_ui_preferences') await new Promise((resolve) => gate.push(resolve));
        return invoke(cmd, args);
      };
    });
    await page.locator('#list > .prow[data-peer="' + peer + '"] .cell-name').click({ button: 'right' });
    await page.locator('#row-ctx [role=menuitem]').first().click();
    await page.locator('#conn-layout-seg [data-v=split]').click();
    if (await page.locator('.dlg.connect .conn-pin input[type=password]').isVisible()) await page.locator('.dlg.connect .conn-pin input[type=password]').fill('739154');
    await page.locator('.dlg.connect .btn.primary').click();
    await page.waitForFunction(() => gate.length === 1);
    await page.locator('#lf-btn').click();
    await page.locator('#lf-anchor [role=switch]').first().click();
    await page.waitForTimeout(80);
    // Without the queue both saves are on their way now, and the older copy would come last.
    await page.evaluate(async () => {
      for (let left = 2; left > 0;) {
        if (gate.length) { gate.pop()(); left -= 1; }
        await new Promise((resolve) => setTimeout(resolve, 20));
      }
    });
    await becomes(() => page.evaluate(async (peer) => {
      const saved = await TD.mock.invoke('get_ui_preferences');
      return [saved.peerConnectPresets[peer], saved.launcherFilter.onlineOnly];
    }, peer), ['split', true]);
    assert.equal(await page.evaluate(() => TD.launcherState().filter.onlineOnly), true);
  });
  // A key warning whose dismissal was not saved comes back.
  await withLauncher('&preffail=1', async (page) => {
    const chip = page.locator('[data-dismiss-key]');
    const chips = await chip.count();
    await chip.first().click();
    await page.locator('.toasts .toast.err').waitFor();
    assert.equal(await chip.count(), chips);
  });
});

/* A viewer and the settings both change the lens, and each sends the whole file. */
const lensViewer = async (page) => {
  const viewer = await page.context().newPage();
  await viewer.goto('https://viewer.test/viewer.html?mock=1&sessionId=sess-lens-1&lang=ko&monitorId=1&monitors=1');
  await viewer.waitForFunction(() => window.TD?.viewerState?.().canInput && TD.$('#b-loupe'));
  await viewer.mouse.move(500, 400);
  return {
    viewer,
    lens: () => viewer.evaluate(() => { const { size, zoom } = TD.viewerState().loupe.prefs; return [size, zoom]; }),
    zoomIn: async () => {
      const before = await viewer.evaluate(() => TD.viewerState().loupe.prefs.zoom);
      await viewer.keyboard.down('Alt');
      await viewer.waitForFunction(() => TD.viewerState().loupe.active);
      await viewer.mouse.wheel(0, -120);
      await viewer.waitForFunction((before) => TD.viewerState().loupe.prefs.zoom !== before, before);
      await viewer.keyboard.up('Alt');
      return viewer.evaluate(() => TD.viewerState().loupe.prefs.zoom);
    },
  };
};
const lensStored = (page, zoom) => require('./browser-support.cjs').until(page, async (zoom) => (await TD.ipc.getUiPreferences()).loupeZoom === zoom, zoom);
const storedLens = (page) => page.evaluate(async () => { const p = await TD.ipc.getUiPreferences(); return [p.loupeSize, p.loupeZoom, p.closeToTray]; });

test('a lens that is changed in a viewer stays when the settings save something else meanwhile', async () => {
  await withLauncher('', async (page) => {
    const { viewer, lens, zoomIn } = await lensViewer(page);
    await settingsTab(page, 'display');
    const [size, zoom, tray] = await storedLens(page);
    assert.equal(size, 'md');
    // The viewer sends its choice a moment after the wheel stops. That moment is as long as the test needs it.
    await viewer.evaluate(() => {
      const [set, clear] = [window.setTimeout, window.clearTimeout];
      window.parked = null;
      window.setTimeout = (run, ms, ...rest) => { if (ms !== 320) return set(run, ms, ...rest); window.parked = run; return -1; };
      window.clearTimeout = (id) => { if (id === -1) window.parked = null; else clear(id); };
    });
    const chosen = await zoomIn();
    assert.notEqual(chosen, zoom);
    // The settings save the tray and the size of the lens before that.
    await page.locator('#sw-tray').click();
    await page.locator('[data-row=loupeSize] [data-v=lg]').click();
    await viewer.waitForFunction(() => TD.viewerState().loupe.prefs.size === 'lg');
    assert.deepEqual(await lens(), ['lg', chosen], 'the news of the settings does not take the choice back');
    await viewer.evaluate(() => parked());
    await lensStored(page, chosen);
    assert.deepEqual(await storedLens(page), ['lg', chosen, !tray]);
    assert.deepEqual(await lens(), ['lg', chosen]);
    // Once it is stored, a newer change from elsewhere counts again.
    await page.locator('[data-row=loupeZoom] [data-v="1.5"]').click();
    await viewer.waitForFunction(() => TD.viewerState().loupe.prefs.zoom === 1.5);
  });
});

/* The settings send the whole file with the number of their copy. By that number the app sees that the lens in it is old. */
test('a lens that is changed while the settings save something else keeps its new value', async () => {
  await withLauncher('', async (page) => {
    const { lens, zoomIn } = await lensViewer(page);
    // Requests of the settings wait. Then the app handles them as launcher_preferences and keep_newer_loupe in commands.rs do.
    await page.evaluate(async () => {
      const invoke = TD.mock.invoke, lensOf = (p) => [p.loupeShape, p.loupeSize, p.loupeZoom];
      const at = {}, note = (p) => { at[p.revision] = lensOf(p); };
      note(await invoke('get_ui_preferences'));
      TD.mock.listen('tailnet://ui-preferences-changed', note);
      window.gate = []; window.asked = [];
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'update_ui_preferences') return invoke(cmd, args);
        asked.push({ size: args.prefs.loupeSize, zoom: args.prefs.loupeZoom, copy: at[args.prefs.revision] });
        await new Promise((resolve) => gate.push(resolve));
        const prefs = { ...args.prefs }, now = await invoke('get_ui_preferences');
        if (prefs.revision < now.revision) ['loupeShape', 'loupeSize', 'loupeZoom'].forEach((key, n) => { if (prefs[key] === at[prefs.revision][n]) prefs[key] = now[key]; });
        return invoke(cmd, { prefs });
      };
    });
    const waits = () => page.waitForFunction(() => gate.length === 1);
    const go = () => page.evaluate(() => gate.shift()());
    const quiet = () => page.waitForFunction(() => !gate.length && !TD.$('#settings-panel [aria-busy=true]'));
    const chosen = (row) => page.locator('[data-row=' + row + '] [aria-pressed=true]').getAttribute('data-v');
    await settingsTab(page, 'display');
    const [size, zoom, tray] = await storedLens(page);
    // The tray is on its way with the old lens in it when a viewer changes the lens.
    await page.locator('#sw-tray').click();
    await waits();
    const zoomed = await zoomIn();
    await lensStored(page, zoomed);
    // Behind it the settings change the size of the lens themselves.
    await page.locator('[data-row=loupeSize] [data-v=lg]').click();
    await go();
    await waits();
    assert.deepEqual(await page.evaluate(() => asked), [
      { size, zoom, copy: ['square', size, zoom] },
      { size: 'lg', zoom: zoomed, copy: ['square', size, zoomed] },
    ], 'each request has the number of the copy that it was made from');
    // And while the size is on its way, the tray again.
    await page.locator('#sw-tray').click();
    await go();
    await waits();
    await go();
    await quiet();
    assert.deepEqual(await storedLens(page), ['lg', zoomed, tray]);
    assert.deepEqual([await chosen('loupeSize'), Number(await chosen('loupeZoom'))], ['lg', zoomed], 'the settings show it');
    assert.deepEqual(await lens(), ['lg', zoomed], 'the viewer uses it');
  });
});

/* The service took a change, but the app could not save it in its own file. The app and the service differ now. */
test('a change that only the service has is said to be that, and the value of the service is read and shown', async () => {
  const said = { ko: /Windows 서비스에는 새 값이 남아 있을 수 있으니 표시된 값을 확인하고/, en: /The Windows service may use the new value, so check the value shown/, zh: /Windows 服务可能正在使用新值/, ja: /Windows サービスに新しい値が残っている可能性がある/ };
  const switches = [
    ['host', 'allowUacControl', 'set_allow_uac_control', 'allowUacControl'], ['host', 'allowHostCurtain', 'set_allow_host_curtain', 'allowHostCurtain'],
    ['host', 'allowGhostPointer', 'set_allow_ghost_pointer', 'allowGhostPointer'], ['host', 'autoLockOnDisconnect', 'set_auto_lock_on_disconnect', 'autoLockOnDisconnect'],
    ['system', 'allowHevc', 'set_allow_hevc', 'allowHevc'], ['system', 'vddAuto', 'set_host_option', 'autoCreateVddOnHeadless'],
    ['system', 'vddRemote', 'set_host_option', 'allowRemoteVddControl'], ['system', 'vddCleanup', 'set_host_option', 'cleanupTempVddOnDisconnect'],
    ['display', 'clipShare', 'set_host_option', 'shareClipboardToViewer'],
  ];
  // Only a reading tells what the service has: the news of the change was lost.
  const lag = (page) => page.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.service = {}; window.pressed = []; window.saves = false;
    TD.mock.invoke = async (cmd, args) => {
      if (/^set_(allow_|auto_lock|host_option|host_disarm)/.test(cmd) && !saves) {
        pressed.push(args);
        const names = { set_allow_uac_control: 'allowUacControl', set_allow_host_curtain: 'allowHostCurtain', set_allow_ghost_pointer: 'allowGhostPointer', set_auto_lock_on_disconnect: 'autoLockOnDisconnect', set_allow_hevc: 'allowHevc', set_host_disarm_at: 'hostDisarmAtUnix' };
        service[names[cmd] || args.option] = 'disarmAtUnix' in args ? args.disarmAtUnix : args.enabled;
        throw '[td:preferences.outOfStep] Not saved, but the service may use the new settings; change them again';
      }
      const reply = await invoke(cmd, args);
      return cmd === 'get_app_state' ? { ...reply, host: { ...reply.host, ...service } } : reply;
    };
  });
  const shows = (page, id, on) => page.waitForFunction(([id, on]) => { const el = document.getElementById('sw-' + id); return el && !el.hasAttribute('aria-busy') && el.getAttribute('aria-checked') === String(on); }, [id, on]);
  for (const [lang, text] of Object.entries(said)) await withLauncher('&pin=1', async (page) => {
    await lag(page);
    await page.locator('#settings-btn').click();
    for (const [tab, id, , field] of lang === 'ko' ? switches : switches.slice(0, 1)) {
      const label = lang + ' ' + id;
      await page.locator('#tab-' + tab).click();
      const before = await page.locator('#sw-' + id).getAttribute('aria-checked') === 'true';
      await page.locator('#sw-' + id).click();
      const error = page.locator('[data-row=' + id + '] + .kv-err');
      await error.waitFor();
      assert.match(await error.innerText(), text, label);
      await shows(page, id, !before);
      assert.equal(await page.evaluate((field) => service[field], field), !before, label);
      // Sent again it is the same change, not the opposite of what is shown by now.
      await error.locator('button').click();
      await page.waitForFunction(() => pressed.length === 2);
      await error.waitFor();
      const [first, second] = await page.evaluate(() => pressed.splice(0));
      assert.deepEqual(second, first, label);
      await shows(page, id, !before);
    }
    assert.deepEqual(await page.evaluate(() => TD.i18n.missing), []);
  }, lang);
  // The timer, in the settings and in the title bar.
  await withLauncher('&pin=1', async (page) => {
    await lag(page);
    await settingsTab(page, 'host');
    await page.locator('#host-disarm-seg [data-v="1h"]').click();
    const error = page.locator('[data-row=disarmAt] + .kv-err');
    await error.waitFor();
    assert.match(await error.innerText(), said.ko);
    const [{ disarmAtUnix }] = await page.evaluate(() => pressed.splice(0));
    await page.locator('#set-disarm-live[data-until="' + disarmAtUnix + '"]').waitFor();
    await page.keyboard.press('Escape');
    await page.waitForFunction(() => !TD.settings.isOpen());
    await page.locator('#disarm-chip').click();
    await page.locator('.toasts .toast.err').waitFor();
    assert.match(await page.locator('.toasts .toast.err').innerText(), said.ko);
    const [{ disarmAtUnix: later }] = await page.evaluate(() => pressed);
    assert.equal(later, disarmAtUnix + 3600);
    await page.locator('#settings-btn').click();
    await page.locator('#set-disarm-live[data-until="' + later + '"]').waitFor();
  });
});

/* There used to be two ways: all options at once with the preferences, or one of them. A press uses only the second one now. */
test('a press sends one option of the host only, and a preference that is saved meanwhile brings no old one back', async () => {
  const switches = [
    ['host', 'allowUacControl', 'set_allow_uac_control'], ['host', 'allowHostCurtain', 'set_allow_host_curtain'],
    ['host', 'allowGhostPointer', 'set_allow_ghost_pointer'], ['host', 'autoLockOnDisconnect', 'set_auto_lock_on_disconnect'],
    ['system', 'allowHevc', 'set_allow_hevc'], ['system', 'vddAuto', 'set_host_option', 'autoCreateVddOnHeadless'],
    ['system', 'vddRemote', 'set_host_option', 'allowRemoteVddControl'], ['system', 'vddCleanup', 'set_host_option', 'cleanupTempVddOnDisconnect'],
    ['display', 'clipShare', 'set_host_option', 'shareClipboardToViewer'],
  ];
  await withLauncher('&pin=1', async (page) => {
    await holdReplies(page);
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.changes = [];
      TD.mock.invoke = (cmd, args) => { if (/^(set|update)_/.test(cmd)) changes.push([cmd, args]); return invoke(cmd, args); };
    });
    await page.locator('#settings-btn').click();
    const options = () => page.evaluate(async (names) => { const { host } = await TD.ipc.getAppState(); return names.map((name) => host[name]); }, switches.map(([, id, , option]) => option || id));
    const quiet = (id) => page.waitForFunction((id) => { const el = document.getElementById('sw-' + id); return el && !el.hasAttribute('aria-busy'); }, id);
    for (const [n, [tab, id, cmd, option]] of switches.entries()) {
      const expected = await options(), on = !expected[n];
      expected[n] = on;
      // The preferences are on their way with the values from before the press.
      await page.locator('#tab-display').click();
      await page.evaluate(() => { changes.length = 0; hold.update_ui_preferences = true; });
      await page.locator('#sw-tray').click();
      await page.waitForFunction(() => waiting.update_ui_preferences?.length === 1);
      await page.locator('#tab-' + tab).click();
      await page.locator('#sw-' + id).click();
      await quiet(id);
      const sent = await page.evaluate(() => changes.splice(0));
      assert.deepEqual(sent.map(([cmd]) => cmd), ['update_ui_preferences', cmd], id);
      assert.deepEqual(sent[1][1], option ? { option, enabled: on } : { enabled: on }, id + ': nothing but this option');
      await page.evaluate(() => { hold = {}; release('update_ui_preferences'); });
      await page.locator('#tab-display').click();
      await quiet('tray');
      // The next one is made from what is there now.
      await page.locator('#sw-tray').click();
      await quiet('tray');
      const [[again, { prefs }]] = await page.evaluate(() => changes.splice(0));
      assert.equal(again, 'update_ui_preferences');
      if ((option || id) in prefs) assert.equal(prefs[option || id], on, id + ': the saved preferences carry the new value');
      assert.deepEqual(await options(), expected, id + ': no other option changed');
      await page.locator('#tab-' + tab).click();
      assert.equal(await page.locator('#sw-' + id).getAttribute('aria-checked'), String(on), id);
    }
  });
});

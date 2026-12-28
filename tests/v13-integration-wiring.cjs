'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { origin, launch, context } = require('./browser-support.cjs');

const ROOT = path.resolve(__dirname, '..');
const UI = path.join(ROOT, 'ui');
const read = (rel) => fs.readFileSync(path.join(UI, rel), 'utf8');

const names = (text, start, end) => text.split(start)[1].split(end)[0].replace(/\/\/.*/g, '').split(',').map(x => x.trim().replace(/'/g, '').split('::').pop()).filter(Boolean).sort();
const appCommands = () => names(fs.readFileSync(path.join(ROOT, 'src-tauri', 'src', 'lib.rs'), 'utf8'), 'generate_handler![', ']');

/* A name is never followed by a Korean particle that depends on its last letter. */
function testKoreanParticles() {
  const dir = path.join(UI, 'scripts');
  for (const file of fs.readdirSync(dir, { recursive: true }).filter(name => name.endsWith('.js'))) {
    assert.deepEqual(fs.readFileSync(path.join(dir, file), 'utf8').match(/.*(?:이\(가\)|을\(를\)|은\(는\)|와\(과\)|\(으\)로|[좌우] 주력|\{(?:name|host|peer)\}(?:을|를|이|가|은|는|과|와) ).*/g) || [], [], file);
  }
}

/* The browser says that a text was copied even when another program holds the clipboard. Copies go through the app. */
function testCopiesGoThroughTheApp() {
  for (const file of fs.readdirSync(UI, { recursive: true }).filter(name => /\.(?:js|html)$/.test(name))) {
    assert.doesNotMatch(fs.readFileSync(path.join(UI, file), 'utf8').replace(/\/\*[\s\S]*?\*\/|^\s*\/\/.*$/gm, ''), /\bnavigator\s*\??\.\s*clipboard|\.writeText\b|execCommand/, file);
  }
}

/* The UI and the app know the same commands. */
function testCommandNames() {
  assert.deepEqual(names(read('scripts/ipc.js'), 'COMMANDS = Object.freeze([', '])'), appCommands());
}

/* The preview refuses the same commands from a viewer window as the app. */
function testMainOnly(mock) {
  const files = fs.readdirSync(path.join(ROOT, 'src-tauri', 'src'), { recursive: true }).filter(x => x.endsWith('.rs'));
  const code = files.map(x => fs.readFileSync(path.join(ROOT, 'src-tauri', 'src', x), 'utf8').replace(/\r\n/g, '\n').replace(/^\s*\/\/.*\n/gm, '')).join('\n');
  const bodies = [...code.matchAll(/^(?:pub(?:\([^)]*\))? )?(?:async )?fn (\w+)[\s\S]*?\n\}/gm)];
  // A refusal goes on with `?`, or as the answer of the whole command.
  const asks = (names) => bodies.filter(x => new RegExp('\\b(?:' + names.join('|') + ')\\((?:&?app, )?&?window\\b[^;]*\\)(?:\\?|\\.await\\n\\}$)').test(x[0])).map(x => x[1]);
  const all = appCommands();
  // A command asks itself or through a function that does.
  const helpers = asks(['main_only']).filter(x => !all.includes(x));
  assert.deepEqual(all.filter(x => !bodies.some(b => b[1] === x)), [], 'every command is found');
  const only = asks(['main_only', ...helpers]).filter(x => all.includes(x)).sort();
  assert.deepEqual([...mock.MAIN_ONLY].sort(), only);
}

const EMOJI_RE = /[\u{1F300}-\u{1FAFF}\u{2600}-\u{26FF}\u{2700}-\u{27BF}]/u;

function testStaticAssetsAndCspHygiene() {
  const indexHtml = read('index.html');
  const viewerHtml = read('viewer.html');

  // 1. HTML asset loading order & strict CSP
  for (const css of ['styles/launcher-filters.css', 'styles/security-records.css', 'styles/auth-modals.css']) {
    assert.ok(indexHtml.includes(css), 'index.html missing stylesheet: ' + css);
  }
  const idxScripts = ['scripts/i18n/v13.js', 'scripts/launcher-filters.js', 'scripts/security-records.js', 'scripts/auth-modals.js'];
  const settingsPos = indexHtml.indexOf('scripts/settings.js');
  const launcherPos = indexHtml.indexOf('scripts/launcher.js');
  assert.ok(settingsPos > 0 && launcherPos > 0);
  for (const js of idxScripts) {
    const pos = indexHtml.indexOf(js);
    assert.ok(pos > 0 && pos < settingsPos && pos < launcherPos, 'index.html must load ' + js + ' before settings.js/launcher.js');
  }
  assert.ok(indexHtml.includes('id="disarm-chip"'), 'index.html missing #disarm-chip');
  assert.ok(indexHtml.includes('id="filter-strip-host"'), 'index.html missing #filter-strip-host');

  assert.ok(viewerHtml.includes('styles/loupe.css'), 'viewer.html missing styles/loupe.css');
  const loupePos = viewerHtml.indexOf('scripts/loupe.js');
  const viewerPos = viewerHtml.indexOf('scripts/viewer.js');
  assert.ok(viewerHtml.includes('scripts/i18n/v13.js'), 'viewer.html missing scripts/i18n/v13.js');
  assert.ok(loupePos > 0 && loupePos < viewerPos, 'viewer.html must load scripts/loupe.js before viewer.js');
  assert.ok(viewerHtml.includes('id="b-loupe"'), 'viewer.html missing #b-loupe');
  assert.ok(viewerHtml.includes('id="b-ping"'), 'viewer.html missing #b-ping');

  // Zero inline <style> or style="..." in HTML
  for (const [name, html] of [['index.html', indexHtml], ['viewer.html', viewerHtml]]) {
    assert.equal(/<style[\s>]/i.test(html), false, name + ' must not contain inline <style>');
    assert.equal(/\sstyle\s*=/i.test(html), false, name + ' must not contain inline style=');
    assert.equal(EMOJI_RE.test(html), false, name + ' must contain zero emojis');
  }

  // Zero innerHTML / outerHTML / insertAdjacentHTML / emojis in modified JS/CSS
  const jsFiles = [
    'scripts/ipc.js',
    'scripts/mock.js',
    'scripts/launcher.js',
    'scripts/viewer.js',
    'scripts/settings.js',
    'scripts/i18n/v13.js',
    'scripts/loupe.js',
    'scripts/launcher-filters.js',
    'scripts/security-records.js',
    'scripts/auth-modals.js',
  ];
  const stripComments = (s) => s.replace(/\/\*[\s\S]*?\*\//g, '').replace(/(^|[^:\\])\/\/[^\n]*/g, '$1');
  for (const rel of jsFiles) {
    const src = read(rel);
    assert.equal(/\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b/.test(src), false, rel + ' must not use innerHTML/outerHTML/insertAdjacentHTML');
    assert.equal(EMOJI_RE.test(stripComments(src)), false, rel + ' must not contain emojis in code/strings');
  }

  // A colour that is used more than once in the viewer has a name, so the uses cannot drift apart.
  const raw = read('styles/viewer.css').split('\n').filter(line => !/^\s*--/.test(line)).flatMap(line => line.match(/#[0-9a-f]{3,8}\b(?!.*\{)|rgba?\([^()]*\)/gi) || [])
    .map(color => color.toLowerCase().replace(/\s|(?<=[,( ])0(?=\.)/g, ''));
  assert.deepEqual([...new Set(raw.filter((color, i) => raw.indexOf(color) !== i))], [], 'viewer.css repeats these colours');

  console.log('PASS: Static assets and CSP hygiene');
}

function testI18nCompleteness() {
  const ctx = {
    TD: {},
    addEventListener: () => {},
    location: { search: '' },
    navigator: { language: 'ko' },
    document: { documentElement: { lang: 'ko', setAttribute: () => {} }, querySelectorAll: () => [], addEventListener: () => {} },
    localStorage: { getItem: () => null, setItem: () => {} },
    console,
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;
  vm.runInNewContext(read('scripts/i18n.js'), ctx);
  for (const f of fs.readdirSync(path.join(UI, 'scripts/i18n')).filter((x) => x.endsWith('.js'))) {
    vm.runInNewContext(read('scripts/i18n/' + f), ctx);
  }
  vm.runInNewContext(read('scripts/security-records.js'), ctx);
  const { i18n, t, securityRecords } = ctx.TD;
  const files = [
    'scripts/viewer.js', 'scripts/settings.js', 'scripts/launcher.js',
    'scripts/loupe.js', 'scripts/launcher-filters.js', 'scripts/security-records.js', 'scripts/auth-modals.js',
  ];
  const keys = new Set([
    ...Object.values(i18n.CODES),
    ...Object.values(securityRecords.EVENT_LABELS),
    ...Object.values(securityRecords.DETAIL_LABELS),
  ]);
  for (const code of [
    'totp.invalidCode', 'totp.notConfigured', 'otc.limit', 'otc.invalidTtl', 'otc.unknown',
    'host.invalidDisarmTime', 'host.securityUnavailable', 'service.rejected',
    'diag.exportUnavailable', 'diag.exportBusy', 'diag.exportType', 'diag.exportFailed',
    'pointer.unsupported', 'otp_required', 'totp_only_required', 'totp_unsupported', 'otc_unavailable',
  ]) {
    assert.ok(i18n.CODES[code], 'i18n.CODES missing v1.3 code: ' + code);
  }
  for (const f of files) {
    const src = read(f);
    for (const m of src.matchAll(/\b(?:t|tr)\(\s*'([^'\\\n]+)'/g)) keys.add(m[1]);
    for (const m of src.matchAll(/\blabel:\s*'([^'\\\n]+)'/g)) keys.add(m[1]);
    for (const m of src.matchAll(/\btip:\s*'([^'\\\n]+)'/g)) keys.add(m[1]);
  }
  for (const lang of ['en', 'zh', 'ja']) {
    i18n.setPref(lang);
    i18n.missing.length = 0;
    for (const k of keys) if (/[가-힣]/.test(k)) t(k);
    assert.deepEqual(Array.from(i18n.missing), [], 'Missing i18n keys in ' + lang);
  }
  console.log('PASS: Zero missing i18n keys across en/zh/ja');
}

async function testIpcMockRoundTrips() {
  const store = new Map();
  const ctx = {
    TD: {},
    console,
    Date,
    Math,
    JSON,
    Map,
    Set,
    Array,
    Object,
    Number,
    String,
    Boolean,
    Promise,
    Error,
    Uint8Array,
    ArrayBuffer,
    DataView,
    BigInt,
    URLSearchParams,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    crypto: require('node:crypto').webcrypto,
    location: { search: '?mock=1&nostage=1&rules=sample' },
    navigator: { language: 'ko' },
    localStorage: {
      getItem: (k) => (store.has(k) ? store.get(k) : null),
      setItem: (k, v) => store.set(k, String(v)),
      removeItem: (k) => store.delete(k),
    },
    document: {
      documentElement: { dataset: {}, lang: 'ko', setAttribute: () => {}, getAttribute: () => null },
      querySelectorAll: () => [],
      addEventListener: () => {},
    },
    addEventListener: () => {},
    matchMedia: () => ({ matches: true, addEventListener: () => {} }),
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;

  vm.runInNewContext(read('scripts/dom.js'), ctx);
  vm.runInNewContext(read('scripts/i18n.js'), ctx);
  vm.runInNewContext(read('scripts/i18n/v13.js'), ctx);
  vm.runInNewContext(read('scripts/mock.js'), ctx);
  vm.runInNewContext(read('scripts/ipc.js'), ctx);

  const ipc = ctx.TD.ipc;
  const mock = ctx.TD.mock;
  testMainOnly(mock);

  // 1. Auto-lock, disarm timer, ghost pointer
  const h1 = await ipc.setAutoLockOnDisconnect(true);
  assert.equal(h1.autoLockOnDisconnect, true);
  const futureUnix = Math.floor(Date.now() / 1000) + 3600;
  const h2 = await ipc.setHostDisarmAt(futureUnix);
  assert.equal(h2.hostDisarmAtUnix, futureUnix);
  const h3 = await ipc.setAllowGhostPointer(false);
  assert.equal(h3.allowGhostPointer, false);
  await ipc.setAllowGhostPointer(true);

  // 2. Per-peer viewOnlyOnly preserves 4-tier policy
  const voRes = await ipc.setPeerViewOnly('nT7kQ2CNTRL', true);
  const rule = voRes.deviceAccess.peerRules.find((r) => r.peerId === 'nT7kQ2CNTRL');
  assert.equal(rule.policy, 'trusted');
  assert.equal(rule.viewOnlyOnly, true);

  // 3. Security log + clear Tombstone + diag summary + export
  const logBefore = await ipc.getSecurityLog();
  assert.ok(Array.isArray(logBefore.entries) && logBefore.entries.length > 0);
  const logCleared = await ipc.clearSecurityLog();
  assert.equal(logCleared.entries.length, 1);
  assert.match(logCleared.entries[0].event, /clear/i);
  const diag = await ipc.getDiagSummary();
  assert.ok(diag.bytesCap > 0 && Array.isArray(diag.entries) && diag.entries.length > 0);
  const exp = await ipc.exportDiagSummaryTxt();
  assert.equal(exp.cancelled, false);
  assert.ok(exp.savedPathLabel.endsWith('.txt'));

  // 4. TOTP lifecycle with PascalCase -> camelCase normalization
  const t0 = await ipc.getTotpStatus();
  assert.equal(t0.configured, false);
  const setup = await ipc.startTotpSetup();
  assert.ok(setup.secretBase32.length >= 26 && setup.otpauthUri.startsWith('otpauth://totp/'));
  const t1 = await ipc.confirmTotpSetup(setup.secretBase32, '123456', 'PinAndTotp');
  assert.equal(t1.configured, true);
  assert.equal(t1.mode, 'pinAndTotp');
  const t2 = await ipc.setUnattendedAuthMode('TotpOnly');
  assert.equal(t2.mode, 'totpOnly');
  const t3 = await ipc.disableTotp();
  assert.equal(t3.configured, false);
  assert.equal(t3.mode, 'pinOnly');

  // 5. One-time code issue -> single-use burn -> reuse rejected -> revoke
  const issued = await ipc.issueOneTimeCode(7200, true);
  assert.ok(issued.code && issued.summary.viewOnly === true);
  const listed = await ipc.listOneTimeCodes();
  assert.ok(listed.codes.some((c) => c.id === issued.summary.id));
  const sess = await ipc.connectPeer({
    peerId: 'rP5m2DCNTRL',
    peerIp: '100.80.22.14',
    mode: 'oneTimeCode',
    oneTimeCode: issued.code,
    viewOnly: false,
  });
  assert.equal(sess.viewOnly, true, 'viewOnly OTC must enforce view-only session');
  await ipc.disconnectSession(sess.sessionId);
  await assert.rejects(
    () => ipc.connectPeer({ peerId: 'rP5m2DCNTRL', peerIp: '100.80.22.14', mode: 'oneTimeCode', oneTimeCode: issued.code }),
    /td:otc_unavailable/
  );
  const issued2 = await ipc.issueOneTimeCode(1800, false);
  const afterRevoke = await ipc.revokeOneTimeCode(issued2.summary.id);
  assert.equal(afterRevoke.codes.some((c) => c.id === issued2.summary.id), false);

  // 6. Structured OTP error triggers
  mock.peerAuthPolicy['nT7kQ2CNTRL'] = 'pinAndTotp';
  await assert.rejects(
    () => ipc.connectPeer({ peerId: 'nT7kQ2CNTRL', peerIp: '100.101.24.17', mode: 'unattendedPin', pin: '246810' }),
    /td:otp_required/
  );
  const okOtp = await ipc.connectPeer({ peerId: 'nT7kQ2CNTRL', peerIp: '100.101.24.17', mode: 'unattendedPin', pin: '246810', otpCode: '654321' });
  assert.ok(okOtp.sessionId);

  // 7. Pointer ping clamping (0..=10000 integer)
  await ipc.sendPointerPing(okOtp.sessionId, 1, 12345.6, -50);
  const lastPing = mock.pointerPings[mock.pointerPings.length - 1];
  assert.equal(lastPing.normX, 10000);
  assert.equal(lastPing.normY, 0);

  console.log('PASS: All 17 IPC/mock command round-trips, TOTP camelCase, OTC burn, and ping clamping');
}

/* The lens as the browser draws it, in every shape and size. */
async function testLoupeLook(page) {
  const look = await page.evaluate(() => {
    const lens = TD.$('.td-loupe'), before = [lens.dataset.shape, lens.dataset.size], out = {};
    for (const shape of TD.loupe.SHAPES) for (const size of Object.keys(TD.loupe.SIZES)) {
      Object.assign(lens.dataset, { shape, size });
      const s = getComputedStyle(lens), want = TD.loupe.dimensionsFor(shape, size);
      out[shape + ' ' + size] = [s.borderRadius, parseFloat(s.width) === want.width && parseFloat(s.height) === want.height];
    }
    [lens.dataset.shape, lens.dataset.size] = before;
    const line = (pseudo) => { const s = getComputedStyle(TD.$('.td-loupe-cross'), pseudo); return [s.left, s.top, s.width, s.height]; };
    const cross = getComputedStyle(TD.$('.td-loupe-cross')), badge = getComputedStyle(TD.$('.td-loupe-badge'));
    return { out, box: [cross.width, cross.height], upright: line('::before'), level: line('::after'), clicks: getComputedStyle(lens).pointerEvents, blur: badge.backdropFilter, digits: badge.fontVariantNumeric };
  });
  const corner = { square: '4px', rounded: '14px', circle: '50%' };
  for (const [name, [radius, fits]] of Object.entries(look.out)) assert.deepEqual([radius, fits], [corner[name.split(' ')[0]], true], name);
  // One pixel wide in the middle of 15, so the cross is sharp.
  assert.deepEqual([look.box, look.upright, look.level], [['15px', '15px'], ['7px', '0px', '1px', '15px'], ['0px', '7px', '15px', '1px']]);
  assert.deepEqual([look.clicks, look.blur, look.digits], ['none', 'none', 'tabular-nums']);
}

async function testBrowserEndToEnd() {
  const errors = [];
  const browser = await launch();
  try {
    // Part A: Viewer E2E (Features ① Loupe, ② Zen Focus, ③ Ghost Pointer)
    const vCtx = await context(browser, errors, { viewport: { width: 1280, height: 800 }, colorScheme: 'dark', reducedMotion: 'reduce' });
    const vp = await vCtx.newPage();
    await vp.addInitScript(() => {
      localStorage.setItem('td.mock.prefs', JSON.stringify({ toolbarClickOnly: true, toolbarDefaultsV2: true, hiddenToolbarItems: [], theme: 'dark', language: 'ko' }));
    });
    await vp.goto(origin + '/viewer.html?mock=1&sessionId=sess-v13-e2e&lang=ko&monitorId=1&monitors=2');
    await vp.waitForFunction(() => window.TD?.viewerState?.().canInput);
    if (await vp.locator('#tb').evaluate((el) => el.inert)) {
      const cue = await vp.locator('#handle').boundingBox();
      await vp.mouse.move(cue.x + cue.width / 2, cue.y + cue.height / 2);
      await vp.click('#handle');
    }

    // Feature ①: Loupe toolbar toggle + zero inline style
    await vp.click('#b-loupe');
    await vp.waitForFunction(() => TD.viewerState().loupe?.active === true);
    assert.equal(await vp.locator('.td-loupe').getAttribute('style'), null, '.td-loupe must have zero inline style');
    await testLoupeLook(vp);
    // A viewer window may not call what belongs to the main window.
    const refused = await vp.evaluate(() => Promise.all([...TD.mock.MAIN_ONLY].map(cmd => TD.mock.invoke(cmd, {}).then(() => cmd + ' was allowed', String))));
    assert.deepEqual([...new Set(refused)], ['Launcher required']);
    await vp.click('#b-loupe');
    await vp.waitForFunction(() => TD.viewerState().loupe?.active === false);

    // Feature ②: Split 0ms Zen Focus (button, Esc, Ctrl+Alt+Z, zero reconnects, stream alive)
    await vp.click('#b-split');
    await vp.waitForFunction(() => TD.viewerState().winIds.length === 2);
    await vp.keyboard.press('Enter'); // close split popover
    await vp.waitForSelector('.pane[data-mon="1"] .ptag-zen');
    await vp.click('.pane[data-mon="1"] .ptag-zen');
    const zenOn = await vp.evaluate(() => {
      const panes = TD.$('#panes');
      const p1 = TD.$('.pane[data-mon="1"]').getBoundingClientRect();
      const p2 = TD.$('.pane[data-mon="2"]');
      return {
        hasZen: panes.classList.contains('zen'),
        zenPane: panes.dataset.zenPane,
        zenMid: TD.viewerState().zenMid,
        fullWidth: Math.abs(p1.width - window.innerWidth) < 2,
        fullHeight: Math.abs(p1.height - window.innerHeight) < 2,
        otherCanvasAlive: !!p2.querySelector('canvas'),
        btnText: TD.$('.pane[data-mon="1"] .ptag-zen').textContent,
      };
    });
    assert.equal(zenOn.hasZen, true);
    assert.equal(zenOn.zenPane, '1');
    assert.equal(zenOn.zenMid, 1);
    assert.equal(zenOn.fullWidth, true);
    assert.equal(zenOn.fullHeight, true, 'Zen Focus pane must fill 100% viewport height');
    assert.equal(zenOn.otherCanvasAlive, true);
    assert.equal(zenOn.btnText, '분할로 복귀');

    await vp.keyboard.press('Escape');
    await vp.keyboard.press('Escape');
    await vp.waitForFunction(() => TD.viewerState().zenMid === null);
    await vp.locator('.pane[data-mon="1"] canvas.rc').focus();
    await vp.evaluate(() => {
      window.sentKeys = [];
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'send_session_input' && args.event.kind === 'key') sentKeys.push([args.event.scancode, args.event.pressed]);
        return invoke(cmd, args);
      };
    });
    await vp.keyboard.press('Control+Alt+KeyZ');
    await vp.waitForFunction(() => TD.viewerState().zenMid !== null);
    // The remote PC must not see a lone Ctrl+Alt: it would open a menu there.
    assert.deepEqual(await vp.evaluate(() => sentKeys), []);
    // The same for the lens. A short tap of Alt still is the menu key of the remote PC.
    await vp.keyboard.down('Alt');
    await vp.waitForFunction(() => TD.viewerState().loupe?.active === true);
    await vp.waitForTimeout(400);
    await vp.keyboard.up('Alt');
    assert.deepEqual(await vp.evaluate(() => sentKeys), []);
    await vp.keyboard.press('Alt');
    await vp.waitForFunction(() => sentKeys.length === 2);
    assert.deepEqual(await vp.evaluate(() => sentKeys), [[56, true], [56, false]]);
    await vp.keyboard.press('Control+Alt+KeyZ');
    await vp.waitForFunction(() => TD.viewerState().zenMid === null);
    // One Escape goes to the remote PC and the view stays enlarged. Two slow ones, or two with a key between them, do the same.
    await vp.keyboard.press('Control+Alt+KeyZ');
    await vp.waitForFunction(() => TD.viewerState().zenMid !== null);
    await vp.mouse.move(640, 400); // off the button: the first Escape would only close its tooltip
    await vp.waitForTimeout(600);
    await vp.evaluate(() => { sentKeys.length = 0; });
    const esc = [[1, true], [1, false]];
    await vp.keyboard.press('Escape');
    await vp.waitForTimeout(600);
    await vp.keyboard.press('Escape');
    await vp.keyboard.press('KeyA');
    await vp.keyboard.press('Escape');
    await vp.waitForFunction(() => sentKeys.length === 8);
    assert.deepEqual(await vp.evaluate(() => sentKeys), [...esc, ...esc, [30, true], [30, false], ...esc]);
    assert.notEqual(await vp.evaluate(() => TD.viewerState().zenMid), null);
    // The second quick one ends the enlarged view and stays here.
    await vp.waitForTimeout(600);
    await vp.evaluate(() => { sentKeys.length = 0; });
    await vp.keyboard.press('Escape');
    await vp.keyboard.press('Escape');
    await vp.waitForFunction(() => TD.viewerState().zenMid === null);
    assert.deepEqual(await vp.evaluate(() => sentKeys), esc);

    // Feature ① in Split 2-pane: active pane is pane 2, hovering pane 1 samples pane 1 (not #0b0e14)
    await vp.waitForFunction(() => TD.$$('.pane.waiting').length === 0);
    const p1Box = await vp.locator('.pane[data-mon="1"] canvas.rc').boundingBox();
    const p2Box = await vp.locator('.pane[data-mon="2"] canvas.rc').boundingBox();
    await vp.mouse.click(p2Box.x + p2Box.width * 0.5, p2Box.y + p2Box.height * 0.5);
    await vp.waitForFunction(() => TD.viewerState().activeMid === 2);
    if (await vp.locator('#tb').evaluate((el) => el.inert)) {
      const cue = await vp.locator('#handle').boundingBox();
      await vp.mouse.move(cue.x + cue.width / 2, cue.y + cue.height / 2);
      await vp.click('#handle');
    }
    const hoverX = p1Box.x + p1Box.width * 0.75;
    const hoverY = p1Box.y + p1Box.height * 0.5;
    await vp.mouse.move(hoverX, hoverY);
    await vp.click('#b-loupe');
    await vp.waitForFunction(() => TD.viewerState().loupe?.active === true);
    await vp.mouse.move(hoverX, hoverY);
    const splitLoupe = await vp.evaluate(({ hx, hy }) => {
      const lc = TD.$('.td-loupe-canvas');
      const lctx = lc.getContext('2d');
      const cx = Math.floor(lc.width / 2);
      const cy = Math.floor(lc.height / 2);
      const region = lctx.getImageData(cx - 4, cy - 4, 9, 9).data;
      let nonBgPixels = 0;
      const total = 81;
      for (let i = 0; i < region.length; i += 4) {
        const r = region[i], g = region[i + 1], b = region[i + 2];
        if (Math.abs(r - 11) > 4 || Math.abs(g - 14) > 4 || Math.abs(b - 20) > 4) nonBgPixels += 1;
      }
      // Sample just top-left of the crosshair center to avoid the composited remote cursor arrow (+x,+y)
      const clean = lctx.getImageData(cx - 12, cy - 12, 8, 8).data;
      let sumR = 0, sumG = 0, sumB = 0;
      for (let i = 0; i < clean.length; i += 4) {
        sumR += clean[i]; sumG += clean[i + 1]; sumB += clean[i + 2];
      }
      const avg = [Math.round(sumR / 64), Math.round(sumG / 64), Math.round(sumB / 64)];
      const p1Canvas = TD.$('.pane[data-mon="1"] canvas.rc');
      const rect = p1Canvas.getBoundingClientRect();
      const scale = Math.min(rect.width / p1Canvas.width, rect.height / p1Canvas.height);
      const cw = p1Canvas.width * scale;
      const ch = p1Canvas.height * scale;
      const left = rect.left + (rect.width - cw) / 2;
      const top = rect.top + (rect.height - ch) / 2;
      const sx = Math.max(4, Math.min(p1Canvas.width - 1, Math.round(((hx - left) / cw) * p1Canvas.width) - 4));
      const sy = Math.max(4, Math.min(p1Canvas.height - 1, Math.round(((hy - top) / ch) * p1Canvas.height) - 4));
      const p1Px = p1Canvas.getContext('2d').getImageData(sx, sy, 1, 1).data;
      return {
        activeMid: TD.viewerState().activeMid,
        nonBgPixels,
        total,
        avg,
        p1Sample: [p1Px[0], p1Px[1], p1Px[2]],
        channelDelta: Math.max(Math.abs(avg[0] - p1Px[0]), Math.abs(avg[1] - p1Px[1]), Math.abs(avg[2] - p1Px[2])),
      };
    }, { hx: hoverX, hy: hoverY });
    assert.equal(splitLoupe.activeMid, 2, 'Pane 2 must remain the active pane while hovering pane 1');
    assert.ok(splitLoupe.nonBgPixels >= 70, 'Loupe center must sample pane 1 desktop, not solid #0b0e14: ' + JSON.stringify(splitLoupe));
    assert.ok(splitLoupe.channelDelta <= 12, 'Loupe center RGB must match pane 1 sampled desktop pixel: ' + JSON.stringify(splitLoupe));
    assert.ok(splitLoupe.avg[2] > splitLoupe.avg[1], 'Pane 1 blue wallpaper should have B > G: ' + JSON.stringify(splitLoupe.avg));
    await vp.click('#b-loupe');
    await vp.waitForFunction(() => TD.viewerState().loupe?.active === false);

    // Also verify activate() picks hovered pane 1 directly via Alt hold while pane 2 is active
    await vp.mouse.move(hoverX, hoverY);
    await vp.keyboard.down('Alt');
    await vp.waitForFunction(() => TD.viewerState().loupe?.active === true);
    const altLoupe = await vp.evaluate(() => {
      const lc = TD.$('.td-loupe-canvas');
      const lctx = lc.getContext('2d');
      const cx = Math.floor(lc.width / 2);
      const cy = Math.floor(lc.height / 2);
      const region = lctx.getImageData(cx - 4, cy - 4, 9, 9).data;
      let nonBgPixels = 0;
      for (let i = 0; i < region.length; i += 4) {
        if (Math.abs(region[i] - 11) > 4 || Math.abs(region[i + 1] - 14) > 4 || Math.abs(region[i + 2] - 20) > 4) nonBgPixels += 1;
      }
      const clean = lctx.getImageData(cx - 12, cy - 12, 8, 8).data;
      let sumR = 0, sumG = 0, sumB = 0;
      for (let i = 0; i < clean.length; i += 4) {
        sumR += clean[i]; sumG += clean[i + 1]; sumB += clean[i + 2];
      }
      return {
        activeMid: TD.viewerState().activeMid,
        nonBgPixels,
        avg: [Math.round(sumR / 64), Math.round(sumG / 64), Math.round(sumB / 64)],
      };
    });
    assert.equal(altLoupe.activeMid, 2);
    assert.ok(altLoupe.nonBgPixels >= 70, 'Alt-hold activate() must sample hovered pane 1 instead of #0b0e14: ' + JSON.stringify(altLoupe));
    assert.ok(altLoupe.avg[2] > altLoupe.avg[1], 'Alt-hold loupe should sample pane 1 blue wallpaper: ' + JSON.stringify(altLoupe.avg));
    await vp.keyboard.up('Alt');
    await vp.waitForFunction(() => TD.viewerState().loupe?.active === false);

    // Feature ③: Ghost Pointer ping mode + echo ring (zero inline style)
    if (await vp.locator('#tb').evaluate((el) => el.inert)) {
      const cue = await vp.locator('#handle').boundingBox();
      await vp.mouse.move(cue.x + cue.width / 2, cue.y + cue.height / 2);
      await vp.click('#handle');
    }
    await vp.click('#b-ping');
    await vp.waitForFunction(() => TD.viewerState().pingMode === true);
    const box = await vp.locator('.pane[data-mon="1"] canvas.rc').boundingBox();
    await vp.mouse.click(box.x + box.width * 0.5, box.y + box.height * 0.5);
    await vp.waitForFunction(() => TD.mock.pointerPings.length >= 1);
    const pingCheck = await vp.evaluate(() => ({
      ping: TD.mock.pointerPings[TD.mock.pointerPings.length - 1],
      ringActive: TD.$('.td-ping-ring').classList.contains('active'),
      ringEdge: getComputedStyle(TD.$('.td-ping-ring')).boxShadow,
      ringInlineStyle: TD.$('.td-ping-ring').getAttribute('style'),
      missing: TD.i18n.missing,
    }));
    assert.equal(pingCheck.ringActive, true);
    assert.equal(pingCheck.ringEdge, 'rgba(255, 255, 255, 0.92) 0px 0px 0px 1px, rgba(0, 0, 0, 0.6) 0px 0px 0px 2px', 'a light and a dark edge, no glow');
    assert.equal(pingCheck.ringInlineStyle, null, '.td-ping-ring must have zero inline style');
    // High contrast takes shadows and backgrounds away. What is drawn on the remote picture keeps them.
    await vp.emulateMedia({ forcedColors: 'active' });
    const drawn = await vp.evaluate(() => {
      const guide = document.body.appendChild(TD.h('div', { class: 'pane-drop-guide', data: { edge: 'left' } }));
      const look = (el, pseudo) => { const s = getComputedStyle(el, pseudo); return [s.boxShadow !== 'none', s.backgroundColor]; };
      const all = { ring: look(TD.$('.td-ping-ring')), mark: look(TD.$('.td-ping-ring'), '::after'), guide: look(guide), end: look(guide, '::before'),
        ...Object.fromEntries(['.ptag', '.ptag-more', '.ptag-zen'].map(s => [s, look(TD.$(s))])), dot: [true, getComputedStyle(TD.$('.ptag-dot')).backgroundColor] };
      const plain = document.body.appendChild(TD.h('i'));
      plain.style.cssText = 'background:Canvas';
      const canvas = getComputedStyle(plain).backgroundColor;
      guide.remove(); plain.remove();
      return Object.entries(all).filter(([, [edge, color]]) => !edge || color === canvas || color === 'rgba(0, 0, 0, 0)').map(([name]) => name);
    });
    await vp.emulateMedia({ forcedColors: 'none' });
    assert.deepEqual(drawn, []);
    assert.ok(pingCheck.ping.normX >= 0 && pingCheck.ping.normX <= 10000);
    assert.deepEqual(pingCheck.missing, []);
    await vCtx.close();

    // Part B: Launcher & Settings E2E (Features ①, ③, ④, ⑤, ⑥, ⑦, ⑧, ⑨)
    const lCtx = await context(browser, errors, { viewport: { width: 1024, height: 720 }, colorScheme: 'dark', reducedMotion: 'reduce' });
    const lp = await lCtx.newPage();
    await lp.addInitScript(() => {
      localStorage.setItem('td.mock.prefs', JSON.stringify({ theme: 'dark', language: 'ko' }));
    });
    await lp.goto(origin + '/index.html?mock=1&lang=ko&nostage=1&rules=sample&gpuRecovered=1');
    await lp.waitForSelector('#list .prow[data-peer]');

    // Feature ⑥: Tailnet Key Expiry D-5 dismissible + expired non-dismissible
    assert.equal(await lp.locator('[data-peer="oN1w4ECNTRL"] .key-chip.is-expired').count(), 1);
    assert.equal(await lp.locator('[data-peer="oN1w4ECNTRL"] .key-chip-x').count(), 0, 'Expired key badge must not be dismissible');
    assert.equal(await lp.locator('[data-peer="hT0v8CCNTRL"] .key-chip.is-soon').count(), 1);
    // The button looks as small as before, but takes clicks in at least 24 x 24 px.
    assert.deepEqual(await lp.locator('[data-dismiss-key="hT0v8CCNTRL"]').evaluate((el) => {
      const r = el.getBoundingClientRect(), x = r.left + r.width / 2, y = r.top + r.height / 2;
      const hits = [[-11.5, 0], [11.5, 0], [0, -11.5], [0, 11.5], [-11.5, -11.5], [11.5, 11.5]].map(([dx, dy]) => el.contains(document.elementFromPoint(x + dx, y + dy)));
      return [r.width, r.height, hits];
    }), [14, 14, [true, true, true, true, true, true]]);
    await lp.click('[data-dismiss-key="hT0v8CCNTRL"]');
    await lp.waitForFunction(() => TD.$$('[data-peer="hT0v8CCNTRL"] .key-chip').length === 0);

    // Feature ⑧: Peer view-only badge + context menu toggle
    assert.equal(await lp.locator('[data-peer="hT0v8CCNTRL"] .vo-chip').count(), 1);
    await lp.locator('[data-peer="rP5m2DCNTRL"]').click({ button: 'right' });
    await lp.waitForSelector('#ctx-viewonly');
    await lp.click('#ctx-viewonly');
    await lp.waitForSelector('[data-peer="rP5m2DCNTRL"] .vo-chip');

    // Feature ⑨: Сиан 1 Persistent Composable Filters (0px hidden strip -> live onlineOnly + tier AND -> clear)
    assert.equal(await lp.locator('#lf-strip').isVisible(), false);
    const totalBefore = await lp.locator('#list .prow').count();
    await lp.click('#lf-btn');
    await lp.waitForSelector('#lf-pop:not([hidden])');
    await lp.click('#lf-sw-online');
    await lp.waitForSelector('#lf-strip:not([hidden])');
    // One line of a fixed height, so the list does not jump while filters change.
    assert.deepEqual(await lp.locator('#lf-strip').evaluate((el) => { const s = getComputedStyle(el); return [s.height, s.whiteSpace]; }), ['36px', 'nowrap']);
    assert.deepEqual(await lp.locator('#lf-chips').evaluate((el) => { const s = getComputedStyle(el); return [s.flexWrap, s.overflowX, getComputedStyle(el.querySelector('.lf-chip')).fontVariantNumeric]; }), ['nowrap', 'auto', 'tabular-nums']);
    const onlineOnlyCount = await lp.locator('#list .prow').count();
    assert.ok(onlineOnlyCount < totalBefore, 'onlineOnly filter must hide offline peers');
    await lp.click('#lf-clear');
    await lp.waitForFunction(() => TD.$('#lf-strip').hidden === true);
    assert.equal(await lp.locator('#list .prow').count(), totalBefore);

    // Feature ⑦: Client Auth Dialog entry from Connect dialog + OTC disables 24h remember
    await lp.click('[data-fk="rP5m2DCNTRL:connect"]');
    await lp.waitForSelector('#conn-alt-auth');
    await lp.click('#conn-alt-auth');
    await lp.waitForSelector('.auth-client-modal');
    await lp.click('.auth-client-modal [data-cmode="otc"]');
    const otcRememberHidden = await lp.evaluate(() => {
      const lbl = TD.$('.auth-client-modal [data-role="remember-device"]');
      const inp = lbl?.querySelector('input');
      return lbl?.hidden === true && inp?.disabled === true && inp?.checked === false;
    });
    assert.equal(otcRememberHidden, true, 'OTC tab must hide and disable 24h remember');
    await lp.keyboard.press('Escape');

    // Open Settings for Features ①, ③, ④, ⑤, ⑥, ⑦, ⑧
    await lp.click('#settings-btn');
    await lp.waitForSelector('.dlg.settings');
    assert.equal(await lp.locator('.set-nav [role="tab"]').count(), 6, 'Settings must have 6 tabs');

    // Feature ④ & ③ & ⑦ in Host Security tab
    await lp.click('#tab-host');
    await lp.waitForSelector('#host-disarm-seg');
    await lp.click('#host-disarm-seg button[data-v="1h"]');
    await lp.waitForSelector('#set-disarm-live');
    await lp.waitForSelector('#btn-disarm-extend');
    assert.equal(await lp.locator('#disarm-chip').isVisible(), true, 'Launcher topbar disarm chip must be visible');
    await lp.click('#sw-autoLockOnDisconnect');
    await lp.waitForSelector('#sw-autoLockOnDisconnect[aria-checked="true"]');
    await lp.click('#sw-allowGhostPointer');
    await lp.waitForSelector('#sw-allowGhostPointer[aria-checked="false"]');
    await lp.waitForSelector('#host-auth-mount .auth-host-wrap');
    await lp.click('#host-auth-mount [data-action="otc-issue"]');
    await lp.waitForSelector('.auth-otc-modal');

    // [P1 CWE-200/CWE-532] 발급 전 마스킹 유지 + 6개 조합(30분/2시간/24시간 × 원격 제어/열람 전용) 높이 0px 불변
    const otcPreCheck = await lp.evaluate(() => {
      const modal = TD.$('.auth-otc-modal');
      const val = modal.querySelector('.auth-big-val');
      const heights = [];
      for (const ttl of ['30m', '2h', '24h']) {
        for (const perm of ['control', 'viewOnly']) {
          modal.querySelector(`button[data-ttl="${ttl}"]`).click();
          modal.querySelector(`button[data-perm="${perm}"]`).click();
          heights.push(Math.round(modal.getBoundingClientRect().height));
        }
      }
      // 기본 2시간 · 원격 제어로 복원
      modal.querySelector('button[data-ttl="2h"]').click();
      modal.querySelector('button[data-perm="control"]').click();
      return {
        text: val.textContent,
        state: val.dataset.state,
        heights,
      };
    });
    assert.equal(otcPreCheck.text, '••••-••••', 'OTC modal must show masked placeholder before backend issue');
    assert.equal(otcPreCheck.state, 'pending');
    assert.equal(new Set(otcPreCheck.heights).size, 1, 'OTC modal height must stay 0px invariant across all 6 combinations: ' + JSON.stringify(otcPreCheck.heights));

    await lp.click('.auth-otc-modal .dlg-f .primary');
    await lp.waitForFunction(() => TD.$$('#host-auth-mount .auth-otc-row').length >= 2);
    await lp.waitForSelector('.auth-otc-modal .auth-big-val[data-state="issued"]');

    // 발급 직후 모달 내부에 실제 백엔드 코드 1회 표시(높이 불변), 플로팅 토스트에는 평문 코드(XXXX-XXXX) 0건
    const otcPostCheck = await lp.evaluate(() => {
      const modal = TD.$('.auth-otc-modal');
      const code = modal.querySelector('.auth-big-val').textContent.trim();
      const rowHints = TD.$$('#host-auth-mount .auth-otc-row .auth-otc-id').map((n) => n.textContent.trim());
      const toastTexts = TD.$$('.toasts .toast, [role="status"], [aria-live]')
        .filter((n) => !modal.contains(n))
        .map((n) => n.textContent || '');
      return {
        code,
        height: Math.round(modal.getBoundingClientRect().height),
        rowHints,
        toastTexts,
      };
    });
    const OTC_CODE_RE = /\b[23456789A-HJ-NP-Z]{4}-[23456789A-HJ-NP-Z]{4}\b/;
    assert.match(otcPostCheck.code, /^[23456789A-HJ-NP-Z]{4}-[23456789A-HJ-NP-Z]{4}$/, 'OTC modal must show real backend-issued code');
    assert.ok(Math.abs(otcPostCheck.height - otcPreCheck.heights[0]) <= 1, 'OTC modal height must stay invariant after issuing');
    assert.ok(otcPostCheck.rowHints.some((h) => h.startsWith(otcPostCheck.code.slice(0, 4))), 'Issued modal code prefix must match newly listed backend row');
    for (const txt of otcPostCheck.toastTexts) {
      assert.equal(txt.includes(otcPostCheck.code), false, 'Floating toast must never expose issued OTC code: ' + txt);
      assert.equal(OTC_CODE_RE.test(txt), false, 'Floating toast must never contain any XXXX-XXXX OTC code: ' + txt);
    }

    // 닫기 클릭 시 모달 제거 및 평문 코드 DOM 완전 소거 확인
    await lp.click('.auth-otc-modal .dlg-f .primary');
    await lp.waitForFunction(() => !TD.$('.auth-otc-modal'));
    const leakedAfterClose = await lp.evaluate((secret) => document.body.innerText.includes(secret), otcPostCheck.code);
    assert.equal(leakedAfterClose, false, 'Plaintext OTC code must be wiped from DOM after closing modal');

    // Feature ⑧ in Devices tab
    await lp.click('#tab-devices');
    await lp.waitForSelector('#peer-viewonly-rP5m2DCNTRL[aria-pressed="true"]');

    // Feature ⑤ Dedicated 6th Security Records tab (v1.3.1 3-vendor grouped consensus)
    await lp.click('#tab-security');
    await lp.waitForSelector('.sr-panel .sr-row');
    const srCheck = await lp.evaluate(() => {
      const panel = TD.$('.sr-panel');
      const text = panel.innerText;
      return {
        groupedDefault: !!panel.querySelector('.sr-view-seg button[data-view="grouped"][aria-pressed="true"]'),
        noRowIpByDefault: !/100\.\*\*\*\.\*\*\*\./.test(text) && !/\b100\.\d{1,3}\.\d{1,3}\.\d{1,3}\b/.test(text),
        ipChangedBadge: !!panel.querySelector('.sr-ip-changed'),
        noAccessInlineBlockBtn: !panel.querySelector('.sr-blk-btn'),
        noCopyLine: !text.includes('줄 복사'),
        noOpenFolder: !text.includes('폴더 열기'),
        localizedEvents: text.includes('원격 연결 허용됨') && !text.includes('sessionAccepted') && !text.includes('peerViewOnlyChanged'),
      };
    });
    assert.equal(srCheck.groupedDefault, true, 'Security records must default to PC별 grouped view');
    assert.equal(srCheck.noRowIpByDefault, true, 'Grouped collapsed rows must omit IP until [IP 표시] is enabled');
    assert.equal(srCheck.ipChangedBadge, true, 'Grouped peer with multiple IPs must display IP 변경 badge');
    assert.equal(srCheck.noAccessInlineBlockBtn, true, 'Access tab rows must not render inline block buttons');
    assert.equal(srCheck.noCopyLine, true);
    assert.equal(srCheck.noOpenFolder, true);
    assert.equal(srCheck.localizedEvents, true, 'Security records must render localized event labels instead of raw camelCase');

    // Clicking grouped peer row opens TD.dialog timeline modal with masked IP always shown
    await lp.click('.sr-panel .sr-row-hit');
    await lp.waitForSelector('.sr-peer-modal');
    const modalMaskedIp = await lp.evaluate(() => /100\.\*\*\*\.\*\*\*\./.test(TD.$('.sr-peer-modal').innerText));
    assert.equal(modalMaskedIp, true, 'Peer timeline modal must always show masked IP by default');
    await lp.click('.sr-peer-modal .dlg-x');
    await lp.waitForFunction(() => !TD.$('.sr-peer-modal'));

    // Switching to 시간순 (timeline) shows masked IP on rows by default
    await lp.click('.sr-view-seg button[data-view="timeline"]');
    await lp.waitForFunction(() => /100\.\*\*\*\.\*\*\*\./.test(TD.$('.sr-panel').innerText));

    // Clicking [IP 표시] reveals unmasked IP in timeline and grouped views
    await lp.click('.sr-btn-ip');
    await lp.waitForFunction(() => {
      const txt = TD.$('.sr-panel').innerText;
      return /\b100\.\d{1,3}\.\d{1,3}\.\d{1,3}\b/.test(txt) && !/100\.\*\*\*\.\*\*\*\./.test(txt);
    });
    await lp.click('.sr-view-seg button[data-view="grouped"]');
    await lp.waitForFunction(() => /\b100\.\d{1,3}\.\d{1,3}\.\d{1,3}\b/.test(TD.$('.sr-panel').innerText));

    // Feature ⑥ GPU Auto-Heal badge in System tab
    await lp.click('#tab-system');
    await lp.waitForFunction(() => TD.$('#settings-panel').innerText.includes('자동 복구됨'));

    // Feature ① 4K Loupe 3-row settings in Display tab
    await lp.click('#tab-display');
    await lp.waitForSelector('[data-row="loupeShape"]');
    await lp.waitForSelector('[data-row="loupeSize"]');
    await lp.waitForSelector('[data-row="loupeZoom"]');
    await lp.click('[data-row="loupeShape"] button[data-v="circle"]');
    await lp.waitForFunction(() => JSON.parse(localStorage.getItem('td.mock.prefs')).loupeShape === 'circle');

    assert.deepEqual(await lp.evaluate(() => TD.i18n.missing), []);
    await lCtx.close();

    assert.deepEqual(errors, [], 'Browser errors encountered: ' + JSON.stringify(errors));
    console.log('PASS: End-to-end Chromium verification of all 9 v1.3 features');
  } finally {
    await browser.close();
  }
}

(async () => {
  testStaticAssetsAndCspHygiene();
  testCommandNames();
  testCopiesGoThroughTheApp();
  testKoreanParticles();
  testI18nCompleteness();
  await testIpcMockRoundTrips();
  await testBrowserEndToEnd();
  console.log('ALL v1.3 integration wiring checks passed!');
})().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});

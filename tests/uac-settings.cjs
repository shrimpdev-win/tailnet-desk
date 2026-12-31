// Run with node tests/uac-settings.cjs. Exercises Host Settings UAC toggle,
// System status sync, reload persistence, non-service state, error rollback, and 4 locales.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch, chosen, becomes } = require('./browser-support.cjs');

const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve(__dirname, '../ui');
const origin = 'https://uac-settings.test';
const errors = [];

async function open(browser, query = '', language = 'ko', theme = 'dark', width = 960, height = 640) {
  const context = await browser.newContext({ viewport: { width, height }, reducedMotion: 'reduce', colorScheme: theme });
  context.setDefaultTimeout(15000);
  await context.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) { errors.push('Unexpected origin ' + url.origin); return route.abort(); }
    const file = path.resolve(ui, url.pathname === '/' ? 'index.html' : '.' + url.pathname);
    if (!file.startsWith(ui + path.sep) || !fs.existsSync(file)) {
      errors.push('Missing local asset ' + url.pathname);
      return route.abort();
    }
    const headers = url.pathname === '/' ? { 'content-security-policy': csp } : {};
    return route.fulfill({ path: file, headers });
  });
  await context.addInitScript(({ language, theme, origin }) => {
    if (location.origin === origin && !localStorage.getItem('td.mock.prefs')) {
      localStorage.setItem('td.mock.prefs', JSON.stringify({ language, theme }));
    }
  }, { language, theme, origin });
  const page = await context.newPage();
  page.on('pageerror', e => errors.push(e.stack || String(e)));
  page.on('console', e => { if (e.type() === 'error') errors.push(e.text()); });
  page.on('response', r => { if (r.status() >= 400) errors.push(r.url()); });
  await page.goto(origin + '/?mock=1' + query);
  await page.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
  return page;
}

async function openSettings(page, tab = 'host') {
  if (!(await page.locator('#settings-panel').isVisible().catch(() => false))) {
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
  }
  await page.locator('#tab-' + tab).click();
  await page.locator(`#tab-${tab}[aria-selected="true"]`).waitFor();
}

async function checkLayout(page, label) {
  const issues = await page.evaluate(() => {
    const out = [];
    if (document.documentElement.scrollWidth > innerWidth + 1) out.push('document horizontal overflow');
    const panel = document.querySelector('#settings-panel');
    if (panel && panel.scrollWidth > panel.clientWidth + 2) out.push('settings panel horizontal overflow');
    for (const row of document.querySelectorAll('#settings-panel .kv')) {
      if (!row.checkVisibility()) continue;
      if (row.scrollWidth > row.clientWidth + 2) out.push('kv overflow ' + (row.dataset.row || row.textContent.slice(0, 24)));
    }
    return out;
  });
  assert.deepEqual(issues, [], label + ': ' + issues.join(', '));
}

async function defaultAndPersistence(browser) {
  const page = await open(browser, '', 'ko', 'dark');
  try {
    // 1. Default OFF even when SYSTEM service is active
    await openSettings(page, 'host');
    const row = page.locator('[data-row="allowUacControl"]');
    await row.waitFor();
    const sw = page.locator('#sw-allowUacControl');
    assert.equal(await sw.getAttribute('role'), 'switch');
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
    assert.equal(await sw.isDisabled(), false);
    assert.equal(await row.locator('.lbl-sub').innerText(), '켜면 연결한 사람이 관리자 권한 확인(UAC) 창도 보고 승인할 수 있습니다');
    const tip = await row.locator('.lbl-t').getAttribute('data-tip');
    assert.match(tip, /관리자 권한 확인\(UAC\)/);
    assert.match(tip, /보기 전용/);
    assert.equal(await row.locator('.lbl-t').getAttribute('tabindex'), '0');
    const rowHeightOff = Math.round(await row.evaluate(el => el.getBoundingClientRect().height));

    // What a connected person may do has its own section, below the sign-in rows
    const orderOk = await page.evaluate(() => {
      const rows = Array.from(document.querySelectorAll('#settings-panel .kv'));
      const pinIdx = rows.findIndex(r => r.querySelector('.lbl-t')?.textContent === '무인 PIN');
      const uacIdx = rows.findIndex(r => r.dataset.row === 'allowUacControl');
      return pinIdx >= 0 && uacIdx > pinIdx && rows[uacIdx].closest('.set-group').getAttribute('aria-label') === '연결 중 권한';
    });
    assert.equal(orderOk, true, 'allowUacControl row must come after 무인 PIN');

    // System tab shows 꺼짐 badge by default
    await openSettings(page, 'system');
    const sysRow = page.locator('[data-row="uacControl"]');
    assert.equal(await sysRow.locator('.bdg-t').innerText(), '꺼짐');
    assert.equal(await sysRow.locator('.bdg.t-ok, .bdg.t-warn').count(), 0);
    assert.equal(await sysRow.locator('.lbl-sub').innerText(), '설정 › 원격 수신 보안에서 켤 수 있습니다');

    // 2. Toggle ON + verify System tab + verify general preference save does not clobber + reload persistence
    await openSettings(page, 'host');
    await sw.click();
    await page.locator('#sw-allowUacControl[aria-checked="true"]:not([aria-busy])').waitFor();
    assert.equal(await row.locator('.lbl-sub').innerText(), '켜면 연결한 사람이 관리자 권한 확인(UAC) 창도 보고 승인할 수 있습니다');
    const rowHeightOn = Math.round(await row.evaluate(el => el.getBoundingClientRect().height));
    assert.equal(rowHeightOn, rowHeightOff, 'allowUacControl row height must stay invariant when toggling ON/OFF');
    assert.match(await page.locator('.toast.ok').last().innerText(), /UAC 보안 화면 원격 제어 켜짐/);
    let snap = await page.evaluate(() => TD.ipc.getAppState());
    assert.equal(snap.host.allowUacControl, true);
    assert.equal(snap.host.uacControlReady, true);
    assert.equal(snap.uiPreferences.allowUacControl, true);

    await openSettings(page, 'system');
    assert.equal(await sysRow.locator('.bdg-t').innerText(), '활성');
    assert.equal(await sysRow.locator('.bdg.t-ok').count(), 1);
    assert.equal(await sysRow.locator('.lbl-sub').count(), 0);

    // Changing another preference must NOT clobber allowUacControl
    await openSettings(page, 'display');
    await page.locator('[data-row="theme"] [data-v="light"]').click();
    await page.locator('[data-row="theme"] [data-v="light"][aria-pressed="true"]').waitFor();
    snap = await page.evaluate(() => TD.ipc.getAppState());
    assert.equal(snap.host.allowUacControl, true);
    assert.equal(snap.uiPreferences.allowUacControl, true);

    // Reload persistence (ON)
    await page.reload();
    await page.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    await openSettings(page, 'host');
    assert.equal(await page.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'true');
    await openSettings(page, 'system');
    assert.equal(await page.locator('[data-row="uacControl"] .bdg-t').innerText(), '활성');

    // 3. Toggle OFF via keyboard Space + reload persistence + System tab 꺼짐 badge
    await openSettings(page, 'host');
    await page.locator('#sw-allowUacControl').focus();
    await page.keyboard.press('Space');
    await page.locator('#sw-allowUacControl[aria-checked="false"]:not([aria-busy])').waitFor();
    assert.match(await page.locator('.toast.ok').last().innerText(), /UAC 보안 화면 원격 제어 꺼짐/);
    snap = await page.evaluate(() => TD.ipc.getAppState());
    assert.equal(snap.host.allowUacControl, false);
    assert.equal(snap.host.uacControlReady, false);
    assert.equal(snap.uiPreferences.allowUacControl, false);

    await openSettings(page, 'system');
    assert.equal(await page.locator('[data-row="uacControl"] .bdg-t').innerText(), '꺼짐');
    assert.equal(await page.locator('[data-row="uacControl"] .bdg.t-ok, [data-row="uacControl"] .bdg.t-warn').count(), 0);

    await page.reload();
    await page.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    await openSettings(page, 'host');
    assert.equal(await page.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'false');
  } finally {
    await page.context().close();
  }

  // Also verify ?uac=1 enables ON initially (explicit opt-in)
  const onPage = await open(browser, '&uac=1', 'ko', 'dark');
  try {
    await openSettings(onPage, 'host');
    assert.equal(await onPage.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'true');
    assert.equal(await onPage.locator('#sw-allowUacControl').isDisabled(), false);
  } finally {
    await onPage.context().close();
  }
}

async function nonServiceDisabled(browser) {
  for (const query of ['&noservice=1', '&service=user']) {
    const page = await open(browser, query, 'ko', 'light');
    try {
      await openSettings(page, 'host');
      const sw = page.locator('#sw-allowUacControl');
      assert.equal(await sw.isDisabled(), true, query + ': switch must be disabled');
      assert.equal(await sw.getAttribute('aria-checked'), 'false');
      assert.equal(
        await page.locator('[data-row="allowUacControl"] .lbl-sub').innerText(),
        '켜면 연결한 사람이 관리자 권한 확인(UAC) 창도 보고 승인할 수 있습니다\nWindows 시스템 서비스(TailnetDeskSvc)가 설치·실행 중일 때만 사용할 수 있습니다',
      );
      const errCode = await page.evaluate(async () => {
        try { await TD.ipc.setAllowUacControl(true); return null; }
        catch (e) { return TD.i18n.code(TD.ipc.rawErr(e)); }
      });
      assert.equal(errCode, 'service.unavailable');

      await openSettings(page, 'system');
      const sysRow = page.locator('[data-row="uacControl"]');
      assert.equal(await sysRow.locator('.bdg-t').innerText(), '서비스 필요');
      assert.equal(await sysRow.locator('.bdg.t-warn').count(), 1);
      assert.equal(await sysRow.locator('.lbl-sub').innerText(), 'Windows 시스템 서비스(TailnetDeskSvc)가 필요합니다');
    } finally {
      await page.context().close();
    }
  }
}

async function adminErrorRollback(browser) {
  const page = await open(browser, '&uacfail=admin&qabusy=60', 'ko', 'dark');
  try {
    await openSettings(page, 'host');
    const sw = page.locator('#sw-allowUacControl');
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
    await sw.click();
    const err = page.locator('[data-row="allowUacControl"] + .kv-err[role="alert"]');
    await err.waitFor();
    const msg = await err.innerText();
    assert.match(msg, /Windows 관리자 확인\(UAC\)/);
    assert.doesNotMatch(msg, /다시 실행|재실행|An administrator/);
    // Rolled back cleanly
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
    assert.equal(await page.evaluate(async () => (await TD.ipc.getAppState()).host.allowUacControl), false);
    // Retry button is focused and can succeed once admin succeeds
    const retryFocused = await err.locator('button').evaluate(el => document.activeElement === el);
    assert.equal(retryFocused, true);

    await page.evaluate(() => {
      const orig = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'set_allow_uac_control') {
          const app = await orig('get_app_state', {});
          return { ...app.host, allowUacControl: !!args.enabled, uacControlReady: !!args.enabled };
        }
        return orig(cmd, args);
      };
    });
    await err.locator('button').click();
    await page.locator('#sw-allowUacControl[aria-checked="true"]:not([aria-busy])').waitFor();
    assert.equal(await page.locator('[data-row="allowUacControl"] + .kv-err').count(), 0);
  } finally {
    await page.context().close();
  }
}

async function localesAndThemes(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    for (const theme of ['light', 'dark']) {
      const page = await open(browser, '', lang, theme);
      try {
        assert.equal(await page.evaluate(() => TD.i18n.lang), lang);
        // Check Help sheet updated text + zero missing keys
        await page.locator('#help-btn').click();
        await page.locator('.guide-sheet').waitFor();
        await page.keyboard.press('Escape');

        // Host tab (OFF by default)
        await openSettings(page, 'host');
        await checkLayout(page, `host-off-${lang}-${theme}`);
        assert.equal(await page.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'false');

        // Toggle ON -> check Host tab (ON) + System tab (ON)
        await page.locator('#sw-allowUacControl').click();
        await page.locator('#sw-allowUacControl[aria-checked="true"]:not([aria-busy])').waitFor();
        await checkLayout(page, `host-on-${lang}-${theme}`);
        await openSettings(page, 'system');
        await checkLayout(page, `system-on-${lang}-${theme}`);

        // Toggle back OFF -> check System tab (OFF)
        await openSettings(page, 'host');
        await page.locator('#sw-allowUacControl').click();
        await page.locator('#sw-allowUacControl[aria-checked="false"]:not([aria-busy])').waitFor();
        await openSettings(page, 'system');
        await checkLayout(page, `system-off-${lang}-${theme}`);

        assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], `Missing i18n keys for ${lang}/${theme}`);
      } finally {
        await page.context().close();
      }
    }

    // Non-service strings in all 4 languages
    const nsPage = await open(browser, '&noservice=1', lang, 'dark');
    try {
      await openSettings(nsPage, 'host');
      await checkLayout(nsPage, `host-noservice-${lang}`);
      await openSettings(nsPage, 'system');
      await checkLayout(nsPage, `system-noservice-${lang}`);
      assert.deepEqual(await nsPage.evaluate(() => TD.i18n.missing), [], `Missing noservice i18n keys for ${lang}`);
    } finally {
      await nsPage.context().close();
    }
  }
}

// What each of the risky settings allows is written on the screen, in full, in every language and window size.
async function visibleExplanations(browser) {
  const seen = new Set();
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const theme of ['light', 'dark']) {
    const page = await open(browser, '&pin=1&tsunattended=disabled', lang, theme);
    try {
      await openSettings(page, 'host');
      for (const width of [480, 720, 900, 960]) {
        await page.setViewportSize({ width, height: 640 });
        await checkLayout(page, `explained-${lang}-${width}`);
        const rows = await page.evaluate(() => ['allowUacControl', 'preLoginAccess', 'allowHostCurtain'].map(key => {
          const sub = document.querySelector('[data-row="' + key + '"] .lbl-sub');
          return sub && { text: sub.textContent, cut: sub.scrollWidth > sub.clientWidth + 1 || sub.scrollHeight > sub.clientHeight + 1 };
        }));
        for (const row of rows) {
          assert.ok(row?.text, lang + ' ' + width);
          assert.equal(row.cut, false, lang + ' ' + width + ' ' + row.text);
          seen.add(row.text);
        }
        if (process.env.TND_UAC_SHOTS) {
          await page.locator('[data-row="allowUacControl"]').scrollIntoViewIfNeeded();
          await page.locator('[data-row="allowHostCurtain"]').scrollIntoViewIfNeeded();
          await page.screenshot({ path: path.join(process.env.TND_UAC_SHOTS, `3-2-explained-${lang}-${theme}-${width}.png`) });
        }
      }
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
  assert.equal(seen.size, 12, 'three texts in four languages');
}

/* The receiving tab asks in this order: may others connect, how do they sign in, what may they do, the rest. */
async function hostSections(browser) {
  const inOrder = [
    ['연결 받기', ['#sw-host', '#host-disarm-seg', '#btn-disarm-extend']],
    ['인증', ['.remember-policy', '[aria-label="무인 PIN 설정"]']],
    ['무인 인증 · 2차 인증', ['[data-row="unattendedMode"] .auth-mode-seg', '[data-action="totp-setup"]']],
    ['1회용 접속 코드', ['[data-action="otc-issue"]']],
    ['연결 중 권한', ['#sw-allowGhostPointer', '#sw-allowUacControl', '#sw-allowHostCurtain', '#sw-autoLockOnDisconnect']],
    ['파일 전송', ['#recv-pick']],
    ['고급', ['#sw-preLoginAccess', '#sw-firewall', '[data-row="fingerprint"]']],
  ];
  const page = await open(browser);
  const modes = () => page.evaluate(() => [...document.querySelectorAll('[data-row="unattendedMode"] .auth-mode-seg button')].map(b => [b.dataset.mode, b.getAttribute('aria-pressed'), b.disabled]));
  const note = page.locator('[data-row="unattendedMode"] .auth-kv-sub');
  try {
    await openSettings(page, 'host');
    assert.deepEqual(await page.locator('#settings-panel .set-group').evaluateAll(list => list.map(el => el.getAttribute('aria-label'))), inOrder.map(([title]) => title));
    for (const [title, controls] of inOrder) for (const control of controls) {
      assert.equal(await page.locator('#settings-panel ' + control).count(), 1, control);
      assert.equal(await page.locator('#settings-panel ' + control).evaluate(el => el.closest('.set-group').getAttribute('aria-label')), title, control);
    }

    // Without a PIN no PIN option looks chosen or can be chosen. OTP alone needs no PIN and stays open.
    assert.deepEqual(await modes(), [['PinOnly', 'false', true], ['TotpOnly', 'false', false], ['PinAndTotp', 'false', true]]);
    assert.equal(await note.innerText(), 'PIN을 쓰려면 먼저 무인 PIN을 설정하세요');
    await page.locator('[aria-label="무인 PIN 설정"]').click();
    const fields = page.locator('.dlg input.pin');
    await fields.nth(0).fill('482915');
    await fields.nth(1).fill('482915');
    await page.keyboard.press('Enter');
    await page.locator('[aria-label="무인 PIN 해제"]').waitFor();
    assert.deepEqual(await modes(), [['PinOnly', 'true', false], ['TotpOnly', 'false', false], ['PinAndTotp', 'false', false]]);
    assert.equal(await note.count(), 0);
    await page.locator('[aria-label="무인 PIN 해제"]').click();
    await page.locator('[aria-label="무인 PIN 설정"]').waitFor();
    assert.deepEqual((await modes())[0], ['PinOnly', 'false', true]);

    // HEVC is about this PC's video hardware: it sits with the encoder and still works there.
    assert.equal(await page.locator('#sw-allowHevc').count(), 0);
    await openSettings(page, 'system');
    assert.equal(await page.locator('#sw-allowHevc').evaluate(el => el.closest('.set-group').getAttribute('aria-label')), '화면 캡처');
    const before = await page.locator('#sw-allowHevc').getAttribute('aria-checked');
    const after = String(before !== 'true');
    await page.click('#sw-allowHevc');
    await page.locator('#sw-allowHevc[aria-checked="' + after + '"]:not([aria-busy])').waitFor();
    assert.equal(String((await page.evaluate(() => TD.ipc.getAppState())).host.allowHevc), after);
    await openSettings(page, 'host');
    await openSettings(page, 'system');
    assert.equal(await page.locator('#sw-allowHevc').getAttribute('aria-checked'), after);
  } finally {
    await page.context().close();
  }

  for (const [lang, theme] of [['ko', 'dark'], ['en', 'light'], ['zh', 'dark'], ['ja', 'light']]) {
    const p = await open(browser, '', lang, theme);
    try {
      for (const width of [480, 720, 900]) {
        await p.setViewportSize({ width, height: 640 });
        for (const tab of ['host', 'system']) {
          await openSettings(p, tab);
          await checkLayout(p, `sections-${lang}-${tab}-${width}`);
        }
        await openSettings(p, 'host');
        assert.equal(await p.locator('[data-row="unattendedMode"] .auth-kv-sub').evaluate(el => el.scrollWidth > el.clientWidth + 1 || el.scrollHeight > el.clientHeight + 1), false, lang + ' ' + width);
        if (process.env.TND_UAC_SHOTS) for (const [name, at] of [['top', '#sw-host'], ['sign-in', '[data-row="unattendedMode"]'], ['while', '#sw-allowUacControl'], ['advanced', '[data-row="fingerprint"]']]) {
          await p.locator(at).evaluate(el => el.scrollIntoView({ block: 'center' }));
          await p.screenshot({ path: path.join(process.env.TND_UAC_SHOTS, `3-3-${name}-${lang}-${theme}-${width}.png`) });
        }
      }
      assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await p.context().close();
    }
  }
}

/* What is saved is the summary in the open preview, although the page has read a newer one since. */
async function exportSavesPreview(browser) {
  const page = await open(browser);
  try {
    await openSettings(page, 'security');
    await page.locator('.sr-tabs button[data-tab="diag"]').click();
    await page.locator('.sr-diag-row').first().waitFor();
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.saved = [];
      window.reads = 0;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'export_diag_summary_txt') saved.push(args?.text);
        const res = await invoke(cmd, args);
        return cmd === 'get_diag_summary' ? { ...res, exportText: res.exportText + '\n[read ' + ++reads + '] <b>&amp;  ' } : res;
      };
    });
    await page.locator('.sr-btn-export').click();
    const shown = await page.locator('.sr-export-pre').textContent();
    assert.match(shown, /\[read 1\] <b>&amp; {2}$/);
    await page.evaluate(() => TD.ipc.getDiagSummary());
    await page.locator('.sr-export-modal .btn.primary').click();
    await page.locator('.sr-export-modal').waitFor({ state: 'detached' });
    assert.deepEqual(await page.evaluate(() => [saved, reads]), [[shown], 2]);
  } finally {
    await page.context().close();
  }
}

/* A driver that only works after a restart is not announced as if it could be used at once. */
async function driverNeedsRestart(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const restart of [true, false]) {
    const page = await open(browser, '&vdd=none' + (restart ? '&vddinstall=restart' : ''), lang, 'dark', 720, 640);
    try {
      await openSettings(page, 'system');
      await page.locator('#vdd-install').click();
      const toast = page.locator('.toast').filter({ hasText: await page.evaluate(() => TD.t('가상 모니터 드라이버 설치 완료')) });
      await toast.waitFor();
      const hint = await page.evaluate(() => TD.t('PC를 다시 시작해야 가상 모니터를 쓸 수 있습니다'));
      assert.equal((await toast.innerText()).includes(hint), restart, lang);
      assert.equal(await toast.evaluate(el => el.classList.contains(el.textContent.includes('·') ? 'warn' : 'ok')), true, lang);
      assert.equal(await toast.evaluate(el => el.scrollWidth <= el.clientWidth + 1), true, lang);
      assert.equal(await page.locator('#vdd-install').count(), 0);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

/* The installer ended without an error, but the driver is not there. */
async function driverNotFound(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const answer of [null, { driverState: 'notInstalled' }, { driverState: 'enumerationError', detected: true }]) {
    const page = await open(browser, '&vdd=none', lang, 'dark', 720, 640);
    try {
      await page.evaluate(answer => { TD.ipc.installVirtualDisplay = async () => answer && { ...await TD.ipc.getVirtualDisplayStatus(), ...answer }; }, answer);
      await openSettings(page, 'system');
      await page.locator('#vdd-install').click();
      const toast = page.locator('.toast.warn').filter({ hasText: await page.evaluate(() => TD.t(TD.i18n.CODES['vdd.installUnverified'])) });
      await toast.waitFor({ timeout: 5000 });
      assert.equal(await page.locator('.toast').filter({ hasText: await page.evaluate(() => TD.t('가상 모니터 드라이버 설치 완료')) }).count(), 0, lang);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

/* The backend itself could not confirm the driver. The reason stays at the button, with another try. */
async function driverUnconfirmed(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const page = await open(browser, '&vdd=none&qabusy=30', lang, 'dark', 720, 640);
    try {
      await page.evaluate(() => {
        const install = TD.ipc.installVirtualDisplay;
        let first = true;
        TD.ipc.installVirtualDisplay = () => { if (!first) return install(); first = false; return Promise.reject('[td:vdd.installUnverified] Driver not found'); };
      });
      await openSettings(page, 'system');
      await page.locator('#vdd-install').click();
      const line = page.locator('[data-row=vddInstall] + .kv-err');
      await line.waitFor();
      assert.ok((await line.innerText()).includes(await page.evaluate(() => TD.t(TD.i18n.CODES['vdd.installUnverified']))), lang);
      const done = page.locator('.toast').filter({ hasText: await page.evaluate(() => TD.t('가상 모니터 드라이버 설치 완료')) });
      assert.equal(await done.count(), 0, lang);
      assert.equal(await page.locator('#vdd-install').isEnabled(), true, lang);
      await line.locator('button').click();
      await done.waitFor();
      assert.equal(await line.count(), 0, lang);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

/* A virtual display that cannot be added or removed: the button is off and says why, without advice that cannot be followed. */
async function onlyRemovable(browser) {
  const FULL = '쓸 수 있는 가상 모니터가 없습니다 · Virtual Driver Control에서 화면 수를 늘려 주세요';
  // More displays in the driver would not help a PC that duplicates its screens, and an unused one is not the reason. An older service does not tell it.
  const DOUBLE = '이 PC가 화면을 복제하고 있어 가상 모니터를 추가할 수 없습니다 · Windows 디스플레이 설정에서 ‘확장’으로 바꾸세요';
  for (const lang of ['ko', 'en', 'zh', 'ja']) for (const [managed, canRemove, reason, virtualDuplicated] of [[[3], true, DOUBLE, true], [[], false, DOUBLE, true], [[], false, FULL, false], [[3], true, 'vdd.noFreeSlot'], [[3], false, FULL], [[], false, FULL], [[3, 4, 5, 6], true, 'vdd.limit']]) {
    const page = await open(browser, '&vdd=ready', lang, 'dark', 720, 640);
    try {
      await openSettings(page, 'system');
      assert.equal(await page.locator('#vdd-add').isEnabled(), true);
      await page.evaluate(([managed, canRemove, virtualDuplicated]) => {
        const ask = TD.ipc.getVirtualDisplayStatus;
        TD.ipc.getVirtualDisplayStatus = async () => ({ ...await ask(), managedMonitorIds: managed, canAdd: false, canRemove, virtualDuplicated });
        TD.ipc.addVirtualMonitor = async () => true;
      }, [managed, canRemove, virtualDuplicated]);
      // The screen reads the state again after each change.
      await page.locator('#vdd-add').click();
      const [why, stuck] = await page.evaluate(codes => codes.map(code => TD.t(TD.i18n.CODES[code] || code)), [reason, 'vdd.primaryMonitor']);
      await page.locator('[data-row=vddAdd]', { hasText: why }).waitFor({ timeout: 5000 });
      assert.equal(await page.locator('#vdd-add').isDisabled(), true, lang);
      const remove = page.locator('[data-row^=vddRm]');
      assert.equal(await remove.count(), managed.length);
      const cut = await page.locator('[data-row^=vdd] .lbl-sub').evaluateAll(list => list.filter(el => el.scrollWidth > el.clientWidth || el.scrollHeight > el.clientHeight + 1).map(el => el.textContent));
      assert.deepEqual(cut, [], lang + ': the advice can be read');
      for (const one of await remove.all()) {
        assert.equal(await one.locator('button').isEnabled(), canRemove, lang);
        assert.equal((await one.innerText()).includes(stuck), !canRemove, lang);
      }
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

/* The driver does not answer for a moment. That is no missing slot, and the button comes back by itself. */
async function driverBusy(browser) {
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    const page = await open(browser, '&vdd=ready', lang, 'dark', 720, 640);
    try {
      await page.evaluate(() => {
        const ask = TD.ipc.getVirtualDisplayStatus;
        window.driverBusy = true;
        TD.ipc.getVirtualDisplayStatus = async () => ({ ...await ask(), managedMonitorIds: [3], canRemove: true, ...driverBusy && { canAdd: false, addUnavailableReason: 'busy' } });
      });
      await openSettings(page, 'system');
      const row = page.locator('[data-row=vddAdd]');
      const [busy, full] = await page.evaluate(() => ['vdd.busy', 'vdd.noFreeSlot'].map(code => TD.t(TD.i18n.CODES[code])));
      await row.filter({ hasText: busy }).waitFor({ timeout: 8000 });
      assert.equal((await row.innerText()).includes(full), false, lang);
      assert.equal(await page.locator('#vdd-add').isDisabled(), true, lang);
      await page.evaluate(() => { driverBusy = false; });
      await page.locator('#vdd-add:not([disabled])').waitFor({ timeout: 8000 });
      assert.equal((await row.innerText()).includes(busy), false, lang);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

/* The displays could not be read: 0 would be a statement. */
async function displaysNotRead(browser) {
  for (const [lang, virtualCount] of [['ko', 0], ['en', 1], ['zh', 0], ['ja', 1]]) {
    const page = await open(browser, '&vdd=enum', lang, 'dark', 720, 640);
    try {
      await page.evaluate(async (virtualCount) => {
        const status = { ...await TD.ipc.getVirtualDisplayStatus(), physicalCount: 0, virtualCount, managedMonitorIds: [] };
        TD.ipc.getVirtualDisplayStatus = async () => status;
      }, virtualCount);
      await openSettings(page, 'system');
      await page.getByRole('button', { name: await page.evaluate(() => TD.t('시스템 상태 다시 확인')) }).click();
      const [physical, virtual] = await page.evaluate(() => [TD.t('실제 —'), TD.t('가상 —')]);
      await becomes(() => page.locator('.vdd-count .bdg').allInnerTexts(), [physical, virtual], lang);
      assert.equal(await page.locator('.vdd-count .t-warn, .vdd-count .t-ok').count(), 0, lang);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

/* A GPU state that the backend does not send is not known. It is never shown as healthy. */
async function gpuState(browser) {
  for (const [query, lang, text, dot] of [
    ['', 'ko', 'GPU 상태 알 수 없음', 'dot'], ['', 'en', 'GPU status unknown', 'dot'], ['', 'zh', 'GPU 状态未知', 'dot'], ['', 'ja', 'GPU 不明', 'dot'],
    ['&gpu=unwatched', 'ko', 'GPU 상태 알 수 없음', 'dot'],
    ['&gpu=ok', 'ko', 'GPU 정상', 'dot ok'], ['&gpu=limited', 'ko', 'GPU 일시 제한', 'dot warn'],
  ]) {
    const page = await open(browser, query, lang, 'dark', 720, 640);
    try {
      await openSettings(page, 'security');
      await page.locator('.sr-tabs button[data-tab="diag"]').click();
      await page.locator('.sr-diag-row').first().waitFor();
      const foot = page.locator('.sr-foot-l');
      assert.ok((await foot.innerText()).split(' · ').includes(text), lang + query + ': ' + await foot.innerText());
      assert.equal(await foot.locator('.dot').getAttribute('class'), dot, lang + query);
      if (process.env.TND_UAC_SHOTS && !query) await page.screenshot({ path: path.join(process.env.TND_UAC_SHOTS, 'u-3-gpu-' + lang + '.png') });
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

/* v1.3.1b: 4개 언어 × 밝게/어둡게 × 720×440 · 840×540 — 줄바꿈 0 · 가로 넘침 0 · 누락 번역 0 */
async function oneLine(page, label, selectors) {
  const issues = await page.evaluate((selectors) => {
    const out = [];
    const lines = (n) => {
      const spans = [];
      const tw = document.createTreeWalker(n, NodeFilter.SHOW_TEXT);
      for (let x = tw.nextNode(); x; x = tw.nextNode()) {
        const pe = x.parentElement;
        if (!x.nodeValue.trim() || !pe || !pe.checkVisibility({ checkVisibilityCSS: true }) || pe.closest('.sr-only,[hidden]')) continue;
        const r = document.createRange();
        r.selectNodeContents(x);
        for (const rc of r.getClientRects()) if (rc.width > 0.5 && rc.height > 0.5) spans.push([rc.top, rc.bottom]);
      }
      spans.sort((a, b) => a[0] - b[0]);
      let count = 0, bottom = -1e9;
      for (const [top, b] of spans) { if (top >= bottom - 2) { count++; bottom = b; } else bottom = Math.max(bottom, b); }
      return count;
    };
    if (document.documentElement.scrollWidth > innerWidth + 1) out.push('document horizontal overflow');
    for (const sel of selectors) {
      for (const n of document.querySelectorAll(sel)) {
        if (!n.checkVisibility({ checkVisibilityCSS: true }) || !n.getBoundingClientRect().width) continue;
        const text = sel + ' "' + n.textContent.trim().replace(/\s+/g, ' ').slice(0, 40) + '"';
        if (lines(n) > 1) out.push('wrap ' + text);
        if (getComputedStyle(n).overflowX !== 'visible' && n.scrollWidth > n.clientWidth + 1) out.push('overflow ' + n.scrollWidth + '>' + n.clientWidth + ' ' + text);
        const r = n.getBoundingClientRect();
        if (r.right > innerWidth + 1 || r.left < -1) out.push('offscreen ' + text);
      }
    }
    return out;
  }, selectors);
  assert.deepEqual(issues, [], label + ': ' + issues.join(' | '));
}

async function zeroWrap(browser) {
  const nav = ['.set-nav button', '.set-nav button .ell', '#settings-panel h4.set-gh', '#settings-panel .set-ghrow'];
  const records = ['.sr-top', '.sr-top .sr-title', '.sr-acts', '.sr-acts button', '.sr-tab-row', '.sr-tabs button', '.sr-foot-l', '.sr-foot-l .ell', '.sr-foot-r'];
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    for (const theme of ['dark', 'light']) {
      for (const [width, height] of [[720, 440], [840, 540]]) {
        const tag = `zero-wrap ${lang}/${theme}/${width}x${height}`;
        const page = await open(browser, '&disarm=7200&pin=1', lang, theme, width, height);
        try {
          // 런처: 필터 팝오버(수신 규칙) + 호스트 라이브 바(공유 일시 중지 / 연결 끊기)
          await page.locator('#lf-btn').click();
          await page.locator('#lf-pop').waitFor();
          await oneLine(page, tag + ' filter', ['#lf-pop .lf-tier-opt', '#lf-pop .lf-pop-lbl', '#lf-pop .lf-pop-row']);
          await page.keyboard.press('Escape');
          await page.evaluate(() => TD.mock.simulateHost('pL3x9ACNTRL', { viewOnly: true }));
          await page.locator('#host-live').waitFor();
          await oneLine(page, tag + ' host-live', ['#host-live button', '#host-live-badges > *']);

          const tabMetrics = [];
          for (const tab of ['host', 'devices', 'security', 'system', 'display', 'about']) {
            await openSettings(page, tab);
            const extra = tab === 'host' ? ['#host-disarm-seg', '#host-disarm-seg button', '#btn-disarm-extend']
              : tab === 'security' ? records
              : tab === 'display' ? ['.lang-opt'] : [];
            await oneLine(page, `${tag} ${tab}`, nav.concat(extra));
            tabMetrics.push(await page.evaluate((tabName) => {
              const panel = document.getElementById('settings-panel');
              const pr = panel.getBoundingClientRect();
              const h4 = panel.querySelector('h4.set-gh');
              const h4r = h4.getBoundingClientRect();
              const card = panel.querySelector('.set-card, .sr-card');
              const cr = card.getBoundingClientRect();
              return {
                tab: tabName,
                top: Math.round((h4r.top - pr.top) * 2) / 2,
                left: Math.round((h4r.left - pr.left) * 2) / 2,
                cardW: Math.round(cr.width),
              };
            }, tab));
          }
          const base = tabMetrics[0];
          for (const m of tabMetrics.slice(1)) {
            assert.ok(Math.abs(m.top - base.top) <= 0.5, `${tag} first header top mismatch ${m.tab}=${m.top} vs ${base.tab}=${base.top}`);
            assert.ok(Math.abs(m.left - base.left) <= 0.5, `${tag} first header left mismatch ${m.tab}=${m.left} vs ${base.tab}=${base.left}`);
            assert.ok(Math.abs(m.cardW - base.cardW) <= 1, `${tag} card width mismatch ${m.tab}=${m.cardW} vs ${base.tab}=${base.cardW}`);
          }

          // 보안 기록: 12px 그룹 헤더 · [기억 전체 철회] 없음 · 3개 탭 모두 한 줄
          await openSettings(page, 'security');
          assert.equal(await page.locator('.sr-top.set-ghrow h4.set-gh.sr-title').count(), 1, tag + ' header');
          assert.equal(await page.locator('.sr-panel h3, .sr-btn-revoke').count(), 0, tag + ' no h3 / revoke-all');
          for (const srTab of ['alerts', 'diag', 'access']) {
            await page.locator(`.sr-tabs button[data-tab="${srTab}"]`).click();
            await oneLine(page, `${tag} security:${srTab}`, nav.concat(records, ['.sr-tab-row > .btn']));
            assert.equal(await page.locator('.sr-tab-row > .sr-btn-export').isVisible(), srTab === 'diag', tag + ' export only on diag');
          }
          assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], 'Missing i18n keys for ' + tag);
        } finally {
          await page.context().close();
        }
      }
    }
  }
}

async function layoutStability(browser) {
  const page = await open(browser, '&pin=1&prelogin=1&tsunattended=enabled&rules=nT7kQ2CNTRL:blocked&locked=nT7kQ2CNTRL,oN1w4ECNTRL', 'ko', 'dark', 840, 540);
  try {
    await page.evaluate(() => { document.documentElement.dataset.shell = 'tauri'; });
    // 1. Titlebar icon positions and search input width stay invariant across 720px..1080px
    const sweep = [];
    for (const width of [720, 780, 820, 840, 900, 901, 980, 981, 1080]) {
      await page.setViewportSize({ width, height: 540 });
      sweep.push(await page.evaluate(() => {
        const brand = document.querySelector('.td-brand').getBoundingClientRect();
        const ip = document.querySelector('#self').getBoundingClientRect();
        const find = document.querySelector('.td-find').getBoundingClientRect();
        const filter = document.querySelector('#lf-btn').getBoundingClientRect();
        const title = document.querySelector('.td-title');
        return {
          brandX: Math.round(brand.left),
          brandW: Math.round(brand.width),
          ipX: Math.round(ip.left),
          findW: Math.round(find.width),
          findFromRight: Math.round(window.innerWidth - find.left),
          filterW: Math.round(filter.width),
          overflow: title.scrollWidth > title.clientWidth + 1,
        };
      }));
    }
    const baseBar = sweep[0];
    for (const s of sweep) {
      assert.equal(s.overflow, false, 'titlebar overflow');
      assert.equal(s.brandX, baseBar.brandX, 'brand icon X must stay invariant');
      assert.equal(s.brandW, baseBar.brandW, 'brand width must stay invariant');
      assert.equal(s.ipX, baseBar.ipX, 'IP chip X must stay invariant');
      assert.equal(s.findW, baseBar.findW, 'search input width must stay invariant');
      assert.equal(s.findFromRight, baseBar.findFromRight, 'search input right offset must stay invariant');
      assert.equal(s.filterW, baseBar.filterW, 'filter button width must stay invariant');
    }

    // Filter count 0 <-> 1 keeps search input X invariant
    await page.setViewportSize({ width: 840, height: 540 });
    const findX0 = await page.evaluate(() => Math.round(document.querySelector('.td-find').getBoundingClientRect().left));
    await page.click('#lf-btn');
    await page.click('#lf-sw-online');
    await page.keyboard.press('Escape');
    const findX1 = await page.evaluate(() => Math.round(document.querySelector('.td-find').getBoundingClientRect().left));
    assert.equal(findX1, findX0, 'toggling filter count must not shift search input');

    // 2. Host toggles and disarm presets keep row heights 0px invariant
    await openSettings(page, 'host');
    const hostHeights = () => page.evaluate(() => Array.from(document.querySelectorAll('#settings-panel .kv, #settings-panel .auth-kv')).map(el => Math.round(el.getBoundingClientRect().height)));
    const before = await hostHeights();
    await page.click('#sw-preLoginAccess');
    await page.locator('#sw-preLoginAccess[aria-checked="false"]:not([aria-busy])').waitFor();
    await page.click('#sw-allowHostCurtain');
    await page.locator('#sw-allowHostCurtain[aria-checked="true"]:not([aria-busy])').waitFor();
    await page.click('#sw-allowGhostPointer');
    await page.locator('#sw-allowGhostPointer[aria-checked="false"]:not([aria-busy])').waitFor();
    await page.click('#host-disarm-seg button[data-v="1h"]');
    await page.locator('#set-disarm-live').waitFor();
    const after = await hostHeights();
    assert.deepEqual(after, before, 'toggling host options must not change any row height');

    // 3. Devices peer rows keep identical height and aligned control columns across locked/unlocked states
    await openSettings(page, 'devices');
    await page.locator('#peer-list .peer-row').first().waitFor();
    const peers = await page.evaluate(() => Array.from(document.querySelectorAll('#peer-list .peer-row')).map(r => ({
      h: Math.round(r.getBoundingClientRect().height),
      selX: Math.round(r.querySelector('select').getBoundingClientRect().left),
      eyeX: Math.round(r.querySelector('.peer-vo-btn').getBoundingClientRect().left),
      lockX: Math.round(r.querySelector('.peer-lock-btn').getBoundingClientRect().left),
      lockW: Math.round(r.querySelector('.peer-lock-btn').getBoundingClientRect().width),
    })));
    assert.equal(new Set(peers.map(p => p.h)).size, 1, 'all peer rows must share the same height');
    assert.equal(new Set(peers.map(p => p.selX)).size, 1, 'all peer policy selects must align vertically');
    assert.equal(new Set(peers.map(p => p.eyeX)).size, 1, 'all peer view-only buttons must align vertically');
    assert.equal(new Set(peers.map(p => p.lockX)).size, 1, 'all peer lock buttons must align vertically');
    assert.equal(new Set(peers.map(p => p.lockW)).size, 1, 'locked and unlocked buttons must share the same width');
  } finally {
    await page.context().close();
  }
}

// The close button must stay fully visible for every language and IPv4 length, with and without the disarm chip.
async function titlebarFits(browser) {
  const problems = [];
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    for (const ip of ['100.94.7.12', '100.94.17.12', '100.100.100.100']) {
      for (const disarm of ['', '&disarm=3600', '&scenario=empty']) { // empty: remote access is off
        const page = await open(browser, '&selfip=' + ip + disarm, language, 'dark', 720, 440);
        try {
          await page.evaluate(() => { document.documentElement.dataset.shell = 'tauri'; });
          assert.equal(await page.locator('#self-ip').textContent(), ip);
          for (const width of [720, 740, 744, 745, 755, 756, 780, 800, 801, 840, 900, 901, 960]) {
            await page.setViewportSize({ width, height: 440 });
            const m = await page.evaluate(() => {
              const title = document.querySelector('.td-title');
              return {
                over: title.scrollWidth - title.clientWidth,
                closeRight: Math.round(document.querySelector('.td-win').getBoundingClientRect().right),
                toolsOver: Math.round(document.querySelector('#help-btn').getBoundingClientRect().right - document.querySelector('.td-win').getBoundingClientRect().left),
                chip: !!document.querySelector('#disarm-chip')?.checkVisibility(),
              };
            });
            if (m.over > 0 || m.closeRight > width || m.toolsOver > 0) problems.push({ language, ip, disarm, width, ...m });
          }
        } finally {
          await page.context().close();
        }
      }
    }
  }
  assert.deepEqual(problems, [], 'titlebar overflow');
}

// The settings button must always lead somewhere: a refusal explains itself and can be retried in place.
async function gateFeedback(browser) {
  const page = await open(browser, '&privacyfail=1', 'ko', 'dark', 840, 540);
  try {
    const setGate = gate => page.evaluate(gate => {
      window.gateReal ||= TD.ipc.getSettingsAccess;
      TD.ipc.getSettingsAccess = gate ? async () => ({ ...(await window.gateReal()), gate }) : window.gateReal;
    }, gate);
    const dialog = page.locator('.sp-gate-dlg');

    // The launcher skips the gate while protection is off, so turn it on first.
    await page.evaluate(async () => {
      const { policy } = await TD.ipc.getSettingsProtection();
      await TD.ipc.setSettingsProtection(policy.revision, 'trustedOnly', 'off', true);
    });
    await setGate({ state: 'blockedByRemote', canPause: true });
    await page.click('#settings-btn');
    await dialog.waitFor();
    await dialog.locator('.btn.primary').click();
    await dialog.locator('.err-msg:not([hidden])').waitFor();
    assert.ok((await dialog.locator('.err-msg').textContent()).trim());
    await dialog.locator('.btn.ghost').click();
    await dialog.waitFor({ state: 'detached' });

    await setGate({ state: 'unavailable' });
    await page.click('#settings-btn');
    await dialog.waitFor();
    await dialog.locator('.btn.primary').click();
    await dialog.locator('.err-msg:not([hidden])').waitFor();
    await setGate(null);
    await dialog.locator('.btn.primary').click();
    await page.locator('#settings-panel').waitFor();
    assert.equal(await dialog.count(), 0);
  } finally {
    await page.context().close();
  }
}

(async () => {
  const browser = await launch();
  try {
    // TND_CASE=<function name> runs a single case while working on it.
    const runs = [defaultAndPersistence, nonServiceDisabled, adminErrorRollback, localesAndThemes, visibleExplanations, hostSections, exportSavesPreview, driverNeedsRestart, driverNotFound, driverUnconfirmed, onlyRemovable, driverBusy, displaysNotRead, gpuState, zeroWrap, layoutStability, titlebarFits, gateFeedback];
    for (const run of chosen(runs)) await run(browser);
    assert.deepEqual(errors, []);
    console.log('UAC settings passed: default OFF, OFF/ON reload persistence, keyboard toggle, non-service disabled state, admin rollback+retry, help sheet, 4-locale x light/dark i18n & layout, zero-wrap, layout stability at 720x440 / 840x540, titlebar fit for long IPs, and settings gate feedback.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

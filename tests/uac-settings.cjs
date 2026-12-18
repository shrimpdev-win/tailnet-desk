// Run with node tests/uac-settings.cjs. Exercises Host Settings UAC toggle,
// System status sync, reload persistence, non-service state, error rollback, and 4 locales.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch } = require('./browser-support.cjs');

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
    // 1. Default ON when SYSTEM service is active
    await openSettings(page, 'host');
    const row = page.locator('[data-row="allowUacControl"]');
    await row.waitFor();
    const sw = page.locator('#sw-allowUacControl');
    assert.equal(await sw.getAttribute('role'), 'switch');
    assert.equal(await sw.getAttribute('aria-checked'), 'true');
    assert.equal(await sw.isDisabled(), false);
    assert.match(await row.locator('.lbl-sub').innerText(), /기본 켜짐/);
    const tip = await row.locator('.lbl-t').getAttribute('data-tip');
    assert.match(tip, /관리자 권한 확인\(UAC\)/);
    assert.match(tip, /보기 전용/);
    assert.equal(await row.locator('.lbl-t').getAttribute('tabindex'), '0');

    // Verify placement is AFTER 무인 PIN (so .remember-policy stays above the fold)
    const orderOk = await page.evaluate(() => {
      const card = document.querySelector('#settings-panel .set-card');
      const rows = Array.from(card.querySelectorAll('.kv'));
      const pinIdx = rows.findIndex(r => r.textContent.includes('무인 PIN'));
      const uacIdx = rows.findIndex(r => r.dataset.row === 'allowUacControl');
      return pinIdx >= 0 && uacIdx > pinIdx;
    });
    assert.equal(orderOk, true, 'allowUacControl row must come after 무인 PIN');

    // System tab shows 활성 badge
    await openSettings(page, 'system');
    const sysRow = page.locator('[data-row="uacControl"]');
    assert.equal(await sysRow.locator('.bdg-t').innerText(), '활성');
    assert.equal(await sysRow.locator('.bdg.t-ok').count(), 1);
    assert.equal(await sysRow.locator('.lbl-sub').count(), 0);

    // 2. Toggle OFF + verify System tab + verify general preference save does not clobber + reload persistence
    await openSettings(page, 'host');
    await sw.click();
    await page.locator('#sw-allowUacControl[aria-checked="false"]:not([aria-busy])').waitFor();
    assert.match(await row.locator('.lbl-sub').innerText(), /꺼짐 · UAC 화면/);
    assert.match(await page.locator('.toast.ok').last().innerText(), /UAC 보안 화면 원격 제어 꺼짐/);
    let snap = await page.evaluate(() => TD.ipc.getAppState());
    assert.equal(snap.host.allowUacControl, false);
    assert.equal(snap.host.uacControlReady, false);
    assert.equal(snap.uiPreferences.allowUacControl, false);

    await openSettings(page, 'system');
    assert.equal(await sysRow.locator('.bdg-t').innerText(), '꺼짐');
    assert.equal(await sysRow.locator('.bdg.t-ok, .bdg.t-warn').count(), 0);
    assert.equal(await sysRow.locator('.lbl-sub').innerText(), '설정 › 호스트 보안에서 켤 수 있습니다');

    // Changing another preference must NOT clobber allowUacControl
    await openSettings(page, 'display');
    await page.locator('[data-row="theme"] [data-v="light"]').click();
    await page.locator('[data-row="theme"] [data-v="light"][aria-pressed="true"]').waitFor();
    snap = await page.evaluate(() => TD.ipc.getAppState());
    assert.equal(snap.host.allowUacControl, false);
    assert.equal(snap.uiPreferences.allowUacControl, false);

    // Reload persistence (OFF)
    await page.reload();
    await page.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    await openSettings(page, 'host');
    assert.equal(await page.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'false');
    await openSettings(page, 'system');
    assert.equal(await page.locator('[data-row="uacControl"] .bdg-t').innerText(), '꺼짐');

    // 3. Toggle ON via keyboard Space + reload persistence + System tab 활성 badge
    await openSettings(page, 'host');
    await page.locator('#sw-allowUacControl').focus();
    await page.keyboard.press('Space');
    await page.locator('#sw-allowUacControl[aria-checked="true"]:not([aria-busy])').waitFor();
    assert.match(await page.locator('.toast.ok').last().innerText(), /UAC 보안 화면 원격 제어 켜짐/);
    snap = await page.evaluate(() => TD.ipc.getAppState());
    assert.equal(snap.host.allowUacControl, true);
    assert.equal(snap.host.uacControlReady, true);
    assert.equal(snap.uiPreferences.allowUacControl, true);

    await openSettings(page, 'system');
    assert.equal(await page.locator('[data-row="uacControl"] .bdg-t').innerText(), '활성');
    assert.equal(await page.locator('[data-row="uacControl"] .bdg.t-ok').count(), 1);

    await page.reload();
    await page.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    await openSettings(page, 'host');
    assert.equal(await page.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'true');
  } finally {
    await page.context().close();
  }

  // Also verify ?uac=0 forces OFF initially
  const offPage = await open(browser, '&uac=0', 'ko', 'dark');
  try {
    await openSettings(offPage, 'host');
    assert.equal(await offPage.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'false');
    assert.equal(await offPage.locator('#sw-allowUacControl').isDisabled(), false);
  } finally {
    await offPage.context().close();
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
        'Windows 시스템 서비스(TailnetDeskSvc)가 설치·실행 중일 때만 사용할 수 있습니다',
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
    assert.equal(await sw.getAttribute('aria-checked'), 'true');
    await sw.click();
    const err = page.locator('[data-row="allowUacControl"] + .kv-err[role="alert"]');
    await err.waitFor();
    const msg = await err.innerText();
    assert.match(msg, /관리자 권한/);
    assert.doesNotMatch(msg, /An administrator/);
    // Rolled back cleanly
    assert.equal(await sw.getAttribute('aria-checked'), 'true');
    assert.equal(await page.evaluate(async () => (await TD.ipc.getAppState()).host.allowUacControl), true);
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
    await page.locator('#sw-allowUacControl[aria-checked="false"]:not([aria-busy])').waitFor();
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

        // Host tab (ON)
        await openSettings(page, 'host');
        await checkLayout(page, `host-on-${lang}-${theme}`);
        assert.equal(await page.locator('#sw-allowUacControl').getAttribute('aria-checked'), 'true');

        // Toggle OFF -> check Host tab (OFF) + System tab (OFF)
        await page.locator('#sw-allowUacControl').click();
        await page.locator('#sw-allowUacControl[aria-checked="false"]:not([aria-busy])').waitFor();
        await checkLayout(page, `host-off-${lang}-${theme}`);
        await openSettings(page, 'system');
        await checkLayout(page, `system-off-${lang}-${theme}`);

        // Toggle back ON -> check System tab (ON)
        await openSettings(page, 'host');
        await page.locator('#sw-allowUacControl').click();
        await page.locator('#sw-allowUacControl[aria-checked="true"]:not([aria-busy])').waitFor();
        await openSettings(page, 'system');
        await checkLayout(page, `system-on-${lang}-${theme}`);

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

(async () => {
  const browser = await launch();
  try {
    await defaultAndPersistence(browser);
    await nonServiceDisabled(browser);
    await adminErrorRollback(browser);
    await localesAndThemes(browser);
    assert.deepEqual(errors, []);
    console.log('UAC settings passed: default ON, OFF/ON reload persistence, keyboard toggle, non-service disabled state, admin rollback+retry, help sheet, and 4-locale x light/dark i18n & layout.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

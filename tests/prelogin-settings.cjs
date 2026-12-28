// Run with node tests/prelogin-settings.cjs.
// Exercises Host Security "재부팅 후 로그인 전 원격 접속" 1-click switch,
// all 5 status badges (준비됨 / Tailscale Unattended 꺼짐 / 무인 PIN 필요 / 서비스 필요 / 정책 차단),
// 1-click Tailscale Unattended enable button, PIN dialog guidance, UAC cancellation rollback,
// and all 4 locales (ko/en/zh/ja) across dark/light themes with zero missing i18n keys or overflow.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch } = require('./browser-support.cjs');

const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve(__dirname, '../ui');
const origin = 'https://prelogin-settings.test';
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

async function openHostSettings(page) {
  if (!(await page.locator('#settings-panel').isVisible().catch(() => false))) {
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
  }
  await page.locator('#tab-host').click();
  await page.locator('#tab-host[aria-selected="true"]').waitFor();
  await page.locator('[data-row="preLoginAccess"]').waitFor();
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

async function statusBadgesAndPinGuidance(browser) {
  // 1. 무인 PIN 필요 — clicking switch without PIN opens PIN dialog + warning toast
  let page = await open(browser, '&tsunattended=enabled', 'ko', 'dark');
  try {
    await openHostSettings(page);
    const row = page.locator('[data-row="preLoginAccess"]');
    assert.equal(await row.locator('.bdg-t').innerText(), '무인 PIN 필요');
    assert.equal(await row.locator('.bdg.t-warn').count(), 1);
    const sw = page.locator('#sw-preLoginAccess');
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
    assert.equal(await sw.isDisabled(), false);

    // Click switch -> opens PIN dialog and shows guidance toast
    await sw.click();
    await page.locator('.dlg:not(.settings) input.pin').first().waitFor();
    assert.match(await page.locator('.toast.warn').last().innerText(), /무인 PIN을 설정하세요/);
    // Save a valid PIN (742918) in the dialog -> badge switches to 꺼짐, then 1-click ON -> 준비됨
    const pinInputs = page.locator('.dlg:not(.settings) input.pin');
    await pinInputs.nth(0).fill('742918');
    await pinInputs.nth(1).fill('742918');
    await page.locator('.dlg:not(.settings) .dlg-f .primary').click();
    await page.locator('.dlg:not(.settings)').waitFor({ state: 'detached' });
    assert.equal(await row.locator('.bdg-t').innerText(), '꺼짐');
    const rowHeightOff = Math.round(await row.evaluate(el => el.getBoundingClientRect().height));

    await sw.click();
    await page.locator('#sw-preLoginAccess[aria-checked="true"]:not([aria-busy])').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), '준비됨');
    assert.equal(await row.locator('.bdg.t-ok').count(), 1);
    assert.equal(await row.locator('.lbl-sub').innerText(), '켜면 다시 시작한 뒤 아무도 로그인하지 않은 상태에서도 무인 PIN으로 연결할 수 있습니다');
    assert.match(await row.locator('.lbl-t').getAttribute('data-tip'), /준비됨/);
    assert.match(await row.locator('.bdg').getAttribute('data-tip'), /준비됨/);
    const rowHeightOn = Math.round(await row.evaluate(el => el.getBoundingClientRect().height));
    assert.equal(rowHeightOn, rowHeightOff, 'preLoginAccess row height must not change when toggled ON/OFF');

    // Verify status IPC and that turning OFF keeps Tailscale unattended intact
    let status = await page.evaluate(() => TD.ipc.getPreLoginStatus());
    assert.equal(status.preLoginAccessEnabled, true);
    assert.equal(status.settingsScope, 'admin');
    assert.equal(status.tailscaleUnattended, 'enabled');

    await sw.click();
    await page.locator('#sw-preLoginAccess[aria-checked="false"]:not([aria-busy])').waitFor();
    status = await page.evaluate(() => TD.ipc.getPreLoginStatus());
    assert.equal(status.preLoginAccessEnabled, false);
    assert.equal(status.settingsScope, 'user');
    assert.equal(status.tailscaleUnattended, 'enabled', 'turning OFF must never disable Tailscale unattended');
  } finally {
    await page.context().close();
  }

  // 2. Tailscale Unattended 꺼짐 + 1-click Tailscale 켜기 button
  page = await open(browser, '&pin=1&tsunattended=disabled&qabusy=40', 'ko', 'dark');
  try {
    await openHostSettings(page);
    const row = page.locator('[data-row="preLoginAccess"]');
    assert.equal(await row.locator('.bdg-t').innerText(), 'Tailscale Unattended 꺼짐');
    assert.equal(await row.locator('.bdg.t-warn').count(), 1);
    const fixBtn = page.locator('#btn-enable-ts-unattended');
    await fixBtn.waitFor();
    await checkLayout(page, 'tailscale-disabled-ko');

    await fixBtn.click();
    await fixBtn.waitFor({ state: 'detached' });
    assert.equal(await row.locator('.bdg-t').innerText(), '꺼짐');
    assert.match(await page.locator('.toast.ok').last().innerText(), /Tailscale Unattended 켜짐/);

    // Now turn ON -> 준비됨
    await page.locator('#sw-preLoginAccess').click();
    await page.locator('#sw-preLoginAccess[aria-checked="true"]:not([aria-busy])').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), '준비됨');
  } finally {
    await page.context().close();
  }

  // 3. 서비스 필요 (non-service / user-mode)
  page = await open(browser, '&noservice=1&pin=1&tsunattended=enabled', 'ko', 'light');
  try {
    await openHostSettings(page);
    const row = page.locator('[data-row="preLoginAccess"]');
    assert.equal(await row.locator('.bdg-t').innerText(), '서비스 필요');
    assert.equal(await row.locator('.bdg.t-warn').count(), 1);
    assert.equal(await page.locator('#sw-preLoginAccess').isDisabled(), true);
    assert.equal(await page.locator('#btn-enable-ts-unattended').count(), 0);
  } finally {
    await page.context().close();
  }

  // 4. 정책 차단 (Tailscale UnattendedMode = never)
  page = await open(browser, '&pin=1&tsunattended=blockedByPolicy', 'ko', 'dark');
  try {
    await openHostSettings(page);
    const row = page.locator('[data-row="preLoginAccess"]');
    assert.equal(await row.locator('.bdg-t').innerText(), '정책 차단');
    assert.equal(await row.locator('.bdg.t-err').count(), 1);
    assert.equal(await page.locator('#sw-preLoginAccess').isDisabled(), true);
    assert.equal(await page.locator('#btn-enable-ts-unattended').count(), 0);
  } finally {
    await page.context().close();
  }

  // 5. UAC cancellation rolls back switch and shows localized error + retry button
  page = await open(browser, '&pin=1&tsunattended=enabled&preloginfail=cancel&qabusy=40', 'ko', 'dark');
  try {
    await openHostSettings(page);
    const sw = page.locator('#sw-preLoginAccess');
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
    await sw.click();
    const err = page.locator('[data-row="preLoginAccess"] + .kv-err[role="alert"]');
    await err.waitFor();
    assert.match(await err.innerText(), /관리자 권한 확인\(UAC\)을 취소했습니다/);
    assert.equal(await sw.getAttribute('aria-checked'), 'false');
  } finally {
    await page.context().close();
  }
}

// Turning it on failed and the service cannot be read: neither on nor off may be shown, and off stays within reach.
async function unclearState(browser) {
  for (const [lang, theme, code] of [['ko', 'dark', 'unclear'], ['en', 'light', 'timeout'], ['zh', 'dark', 'timeout'], ['ja', 'light', 'unclear']]) {
    const page = await open(browser, '&pin=1&tsunattended=enabled&preloginfail=' + code, lang, theme, 720, 540);
    try {
      await openHostSettings(page);
      const badge = page.locator('[data-row="preLoginAccess"] .bdg-t'), control = page.locator('#sw-preLoginAccess');
      const error = page.locator('[data-row="preLoginAccess"] + .kv-err[role="alert"]');
      const [off, ready, unknown, turnOff, unclear, failed] = await page.evaluate(code => [...['꺼짐', '준비됨', '확인할 수 없음', '꺼 두기'].map(text => TD.t(text)), TD.i18n.err('[td:prelogin.' + code + '] detail'), TD.t('로그인 전 원격 접속 설정을 바꾸지 못했습니다')], code);
      assert.notEqual(unclear, failed, 'nobody knows that it failed');
      const showsUnknown = async when => {
        assert.equal(await badge.innerText(), unknown, lang + ' ' + when);
        assert.equal(await control.getAttribute('role'), null, 'not a switch that reads as on or off');
        assert.equal(await control.getAttribute('aria-checked'), null);
        assert.equal(await control.innerText(), turnOff);
      };
      const reading = (on, unread) => page.evaluate(([on, unread]) => TD.mock.simulateUnchecked(unread, { preLoginAccessEnabled: on }), [on, unread]);
      assert.equal(await badge.innerText(), off);
      await control.click();
      await error.waitFor();
      await showsUnknown('after the failure');
      assert.equal(await error.locator('.grow').innerText(), unclear);
      assert.equal(await error.locator('button').count(), 0, 'no retry: it would turn it on again');
      await checkLayout(page, 'prelogin-unclear-' + lang);
      if (process.env.TND_ACCESS_SHOTS) await page.screenshot({ path: path.join(process.env.TND_ACCESS_SHOTS, 'prelogin-unclear-' + lang + '.png') });
      // The service answers again: the real value is back and the doubt is gone.
      await reading(false, false);
      await page.locator('#sw-preLoginAccess[role="switch"][aria-checked="false"]').waitFor();
      assert.equal(await badge.innerText(), off);
      assert.equal(await error.count(), 0);
      await reading(true, false);
      await page.locator('#sw-preLoginAccess[role="switch"][aria-checked="true"]').waitFor();
      assert.equal(await badge.innerText(), ready);
      // Unreadable again: the only thing on offer is to turn it off.
      await reading(false, true);
      await page.locator('#sw-preLoginAccess:not([role])').waitFor();
      await showsUnknown('unreadable');
      const sent = await page.evaluate(() => {
        const invoke = TD.mock.invoke, sent = window.preLoginSent = [];
        TD.mock.invoke = (cmd, args) => { if (cmd === 'set_pre_login_access') sent.push(args.enabled); return invoke(cmd, args); };
        return sent;
      });
      assert.deepEqual(sent, []);
      await control.focus();
      await page.keyboard.press('Enter');
      await page.waitForFunction(() => preLoginSent.length && !TD.$('#sw-preLoginAccess').hasAttribute('aria-busy'));
      assert.deepEqual(await page.evaluate(() => preLoginSent), [false], lang);
      await showsUnknown('until it is read');
      assert.equal(await page.evaluate(() => TD.$('#settings-panel').contains(document.activeElement)), true, 'keyboard focus stays in the settings');
      assert.notEqual(await badge.innerText(), ready);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], lang);
    } finally {
      await page.context().close();
    }
  }
}

// Only the elevated helper took too long. The service answers, but its "off" may be about to change.
async function helperStillRunning(browser) {
  const page = await open(browser, '&pin=1&tsunattended=enabled&preloginfail=answered', 'ko', 'dark', 720, 540);
  try {
    const badge = page.locator('[data-row="preLoginAccess"] .bdg-t'), control = page.locator('#sw-preLoginAccess');
    const unknown = async when => {
      assert.equal(await badge.innerText(), '확인할 수 없음', when);
      assert.equal(await control.getAttribute('role'), null, when);
      assert.equal(await control.innerText(), '꺼 두기', when);
    };
    await page.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (window.noState && cmd === 'get_app_state') throw 'pipe busy';
        const reply = invoke(cmd, args);
        if (window.late && cmd === 'get_app_state') await new Promise(resolve => { (window.held ||= []).push(resolve); });
        return reply;
      };
      window.late = true;
      TD.settings.markHostSyncNeeded(); // the opened settings read the state
    });
    await openHostSettings(page);
    await page.waitForFunction(() => window.held?.length);
    await page.evaluate(() => { window.late = false; window.noState = true; });
    await control.click();
    await page.locator('[data-row="preLoginAccess"] + .kv-err[role="alert"]').waitFor();
    await unknown('after the failure');
    await page.evaluate(() => held.forEach(resolve => resolve()));
    await page.waitForTimeout(100);
    await unknown('a reading from before the failure');
    // Closing the window does not make it known.
    await page.keyboard.press('Escape');
    await page.waitForFunction(() => !TD.settings.isOpen());
    await openHostSettings(page);
    await unknown('opened again without a reading');
    // The next real reading does.
    await page.keyboard.press('Escape');
    await page.waitForFunction(() => !TD.settings.isOpen());
    await page.evaluate(() => { window.noState = false; });
    await openHostSettings(page);
    await page.locator('#sw-preLoginAccess[role="switch"][aria-checked="false"]').waitFor();
    assert.equal(await badge.innerText(), '꺼짐');
    const again = async () => {
      await control.click();
      await page.locator('[data-row="preLoginAccess"] + .kv-err[role="alert"]').waitFor();
      await unknown('once more');
    };
    // Opened again, the settings read by themselves.
    await again();
    await page.keyboard.press('Escape');
    await page.waitForFunction(() => !TD.settings.isOpen());
    await openHostSettings(page);
    await page.locator('#sw-preLoginAccess[role="switch"][aria-checked="false"]').waitFor();
    // News from the app is a reading too: the helper finished after all.
    await again();
    await page.evaluate(() => TD.mock.simulateUnchecked(false, { preLoginAccessEnabled: true }));
    await page.locator('#sw-preLoginAccess[role="switch"][aria-checked="true"]').waitFor();
  } finally { await page.context().close(); }
}

// The same when Tailscale could not be set up in time: its answer is not known, so there is no retry.
async function tailscaleTimeout(browser) {
  const page = await open(browser, '&pin=1&tsunattended=disabled&tsfail=timeout', 'ko', 'dark', 720, 540);
  try {
    await openHostSettings(page);
    await page.locator('#btn-enable-ts-unattended').click();
    const error = page.locator('.kv-err[role="alert"]');
    await error.waitFor();
    assert.equal(await error.innerText(), '제시간에 끝나지 않아 바뀌었는지 확실하지 않습니다 · 잠시 뒤 상태를 다시 확인하세요');
    assert.equal(await error.locator('button').count(), 0);
  } finally { await page.context().close(); }
}

async function allFourLocalesAndThemes(browser) {
  const expectedReady = {
    ko: '준비됨',
    en: 'Ready',
    zh: '就绪',
    ja: '準備完了',
  };
  const expectedTsOff = {
    ko: 'Tailscale Unattended 꺼짐',
    en: 'Tailscale Unattended off',
    zh: 'Tailscale 无人值守已关闭',
    ja: 'Tailscale Unattended オフ',
  };
  const expectedBlocked = {
    ko: '정책 차단',
    en: 'Blocked by policy',
    zh: '已被策略阻止',
    ja: 'ポリシーでブロック',
  };

  for (const [lang, theme] of [['ko', 'dark'], ['en', 'light'], ['zh', 'dark'], ['ja', 'light']]) {
    // Check 준비됨 at narrow 720x540 viewport
    let page = await open(browser, '&prelogin=1&tsunattended=enabled', lang, theme, 720, 540);
    try {
      await openHostSettings(page);
      assert.equal(await page.locator('[data-row="preLoginAccess"] .bdg-t').innerText(), expectedReady[lang]);
      await checkLayout(page, `prelogin-ready-${lang}-${theme}`);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], `missing i18n keys in ${lang} (ready)`);
    } finally {
      await page.context().close();
    }

    // Check Tailscale Unattended 꺼짐 + inline button at 720x540 viewport
    page = await open(browser, '&pin=1&tsunattended=disabled', lang, theme, 720, 540);
    try {
      await openHostSettings(page);
      assert.equal(await page.locator('[data-row="preLoginAccess"] .bdg-t').innerText(), expectedTsOff[lang]);
      assert.equal(await page.locator('#btn-enable-ts-unattended').isVisible(), true);
      await checkLayout(page, `prelogin-tsoff-${lang}-${theme}`);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], `missing i18n keys in ${lang} (tsOff)`);
    } finally {
      await page.context().close();
    }

    // Check 정책 차단 + UAC cancel error translation
    page = await open(browser, '&pin=1&tsunattended=blockedByPolicy', lang, theme, 960, 640);
    try {
      await openHostSettings(page);
      assert.equal(await page.locator('[data-row="preLoginAccess"] .bdg-t').innerText(), expectedBlocked[lang]);
      const errCodes = await page.evaluate(() => {
        const codes = [
          'prelogin.uacCancelled',
          'prelogin.notElevated',
          'prelogin.pinRequired',
          'prelogin.policyBlocked',
          'prelogin.tailscaleUnavailable',
          'prelogin.untrustedBinary',
          'prelogin.unclear',
          'prelogin.failed',
        ];
        return codes.map(c => TD.i18n.err('[td:' + c + '] detail'));
      });
      assert.equal(errCodes.every(s => typeof s === 'string' && s.length > 0), true);
      assert.deepEqual(await page.evaluate(() => TD.i18n.missing), [], `missing i18n keys in ${lang} (blocked+errors)`);
    } finally {
      await page.context().close();
    }
  }
}

(async () => {
  const browser = await launch();
  try {
    await statusBadgesAndPinGuidance(browser);
    await unclearState(browser);
    await helperStillRunning(browser);
    await tailscaleTimeout(browser);
    await allFourLocalesAndThemes(browser);
    assert.deepEqual(errors, [], 'console/page/network errors: ' + errors.join('\n'));
    console.log('prelogin-settings.cjs OK');
  } finally {
    await browser.close();
  }
})().catch(err => {
  console.error(err);
  process.exit(1);
});

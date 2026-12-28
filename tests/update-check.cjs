// Run with node tests/update-check.cjs.
// Verifies manual-only update check in Settings -> About:
// - 0 automatic background calls on launch, settings open, or tab navigation
// - 0 nav-warn dots, 0 popups, 0 toasts across every state
// - State transitions: idle -> checking -> upToDate -> updateAvailable (+ notes + XSS textContent + download URL) -> error -> retry
// - All 4 locales (ko/en/zh/ja) x 2 themes (dark/light) with 0 missing i18n keys and 0 layout overflow
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { launch } = require('./browser-support.cjs');

const csp = require('../src-tauri/tauri.conf.json').app.security.csp;
const ui = path.resolve(__dirname, '../ui');
const origin = 'https://update-check.test';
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

async function openAboutSettings(page) {
  if (!(await page.locator('#settings-panel').isVisible().catch(() => false))) {
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
  }
  await page.locator('#tab-about').click();
  await page.locator('#tab-about[aria-selected="true"]').waitFor();
  await page.locator('[data-row="update"]').waitFor();
}

async function assertNoChromeAlerts(page, label) {
  const state = await page.evaluate(() => ({
    aboutWarnHidden: document.querySelector('#tab-about .nav-warn')?.hidden === true,
    settingsBtnWarn: document.querySelector('#settings-btn')?.classList.contains('warn') === true,
    toastCount: document.querySelectorAll('.toast').length,
    extraDialogs: document.querySelectorAll('.dlg:not(.settings)').length,
    updateStorageKeys: Object.keys(localStorage).filter(k => /update/i.test(k)),
  }));
  assert.equal(state.aboutWarnHidden, true, label + ': #tab-about .nav-warn must stay hidden');
  assert.equal(state.settingsBtnWarn, false, label + ': #settings-btn must not show warn dot');
  assert.equal(state.toastCount, 0, label + ': must show zero toasts');
  assert.equal(state.extraDialogs, 0, label + ': must show zero popups/modals');
  assert.deepEqual(state.updateStorageKeys, [], label + ': must not persist update state in localStorage');
}

async function checkLayout(page, label) {
  const issues = await page.evaluate(() => {
    const out = [];
    if (document.documentElement.scrollWidth > innerWidth + 1) out.push('document horizontal overflow');
    const panel = document.querySelector('#settings-panel');
    if (panel && panel.scrollWidth > panel.clientWidth + 2) out.push('settings panel horizontal overflow');
    for (const el of document.querySelectorAll('#settings-panel .kv, #settings-panel .update-notes')) {
      if (!el.checkVisibility()) continue;
      if (el.scrollWidth > el.clientWidth + 2) out.push('overflow ' + (el.dataset.row || el.className));
    }
    return out;
  });
  assert.deepEqual(issues, [], label + ': ' + issues.join(', '));
}

async function testZeroAutoCallsAndTransitions(browser) {
  const page = await open(browser, '&updatedelay=80', 'ko', 'dark', 960, 640);
  try {
    // 1. App launch alone -> 0 update checks
    assert.equal(await page.evaluate(() => TD.mock.updateChecks.length), 0);

    // 2. Open settings and visit every tab -> still 0 update checks
    await page.locator('#settings-btn').click();
    await page.locator('#settings-panel').waitFor();
    for (const tab of ['#tab-host', '#tab-devices', '#tab-system', '#tab-display', '#tab-about']) {
      await page.locator(tab).click();
      await page.locator(tab + '[aria-selected="true"]').waitFor();
    }
    assert.equal(await page.evaluate(() => TD.mock.updateChecks.length), 0, 'opening Settings -> About must not trigger check_for_update');
    await assertNoChromeAlerts(page, 'idle');

    // 3. Verify placement inside "버전" card: 버전 -> 업데이트 -> 코드 서명
    const rowOrder = await page.evaluate(() => {
      const card = document.querySelector('#settings-panel .set-group:first-child .set-card');
      return Array.from(card.querySelectorAll(':scope > .kv')).map(el => el.querySelector('.lbl-t')?.textContent);
    });
    assert.deepEqual(rowOrder, ['TailnetDesk', '업데이트', '코드 서명']);
    // No row repeats the heading above it, and what is not a state has no state dot.
    for (const tab of ['about', 'display']) {
      await page.locator('#tab-' + tab).click();
      await page.locator('#tab-' + tab + '[aria-selected=true]').waitFor();
      assert.deepEqual(await page.locator('#settings-panel .set-group').evaluateAll(groups => groups.flatMap(group => [...group.querySelectorAll('.lbl-t')].filter(label => label.textContent === group.querySelector('.set-gh').textContent).map(label => label.textContent))), []);
      if (tab === 'about') assert.equal(await page.locator('#settings-panel .set-group').nth(1).locator('.bdg').count(), 0);
    }
    await page.locator('#tab-about').click();

    // 4. Initial idle state UI
    const row = page.locator('[data-row="update"]');
    assert.equal(await row.locator('.lbl-sub').innerText(), '직접 확인할 때만 공식 사이트(shrimpdev.win)에 연결합니다.');
    assert.equal(await page.locator('#btn-check-update').innerText(), '업데이트 확인');
    assert.equal(await row.locator('.bdg').count(), 0);
    await checkLayout(page, 'ko-idle');

    // 4b. idle -> busy: keeps idle state without warning badge and shows neutral retry hint
    await page.evaluate(() => { TD.mock.updateMode = 'busy'; TD.mock.updateDelay = 0; });
    await page.locator('#btn-check-update').click();
    await page.waitForFunction(() => document.querySelector('[data-row="update"] .lbl-sub')?.textContent === '잠시 후 다시 시도해 주세요.');
    assert.equal(await row.locator('.bdg').count(), 0, 'idle -> busy must not show error badge');
    assert.equal(await page.locator('#btn-check-update').innerText(), '업데이트 확인');
    await assertNoChromeAlerts(page, 'idle-busy');

    // 5. Click check -> checking (busy badge + disabled button) -> upToDate
    await page.evaluate(() => { TD.mock.updateMode = 'upToDate'; TD.mock.updateDelay = 1500; });
    await page.locator('#btn-check-update').click();
    await row.locator('.bdg.t-busy').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), '확인 중');
    assert.equal(await page.locator('#btn-check-update').isDisabled(), true);

    await row.locator('.bdg.t-ok').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), '최신 버전');
    assert.equal(await page.locator('#btn-check-update').innerText(), '다시 확인');
    assert.equal(await page.locator('#btn-check-update').isDisabled(), false);
    assert.equal(await page.evaluate(() => TD.mock.updateChecks.length), 2);
    await assertNoChromeAlerts(page, 'upToDate');

    // 5b. upToDate -> cooldown: preserves ok badge, no error badge, shows neutral hint
    await page.evaluate(() => { TD.mock.updateMode = 'cooldown'; TD.mock.updateDelay = 0; });
    await page.locator('#btn-check-update').click();
    await page.waitForFunction(() => document.querySelector('[data-row="update"] .lbl-sub')?.textContent === '잠시 후 다시 시도해 주세요.');
    assert.equal(await row.locator('.bdg.t-ok .bdg-t').innerText(), '최신 버전');
    assert.equal(await row.locator('.bdg.t-warn').count(), 0, 'upToDate -> cooldown must not show error badge');
    await assertNoChromeAlerts(page, 'upToDate-cooldown');

    // 6. Transition to updateAvailable with 6 notes + XSS string -> capped at 4 lines, safe textContent, download page click
    await page.evaluate(() => {
      TD.mock.updateMode = 'available';
      TD.mock.updateDelay = 0;
      TD.mock.updatePayload = {
        latestVersion: '1.4.2',
        date: '2026-12-21',
        notes: [
          '<img src=x onerror=alert(1)> 안전 텍스트 렌더링 검증',
          '두 번째 변경 사항',
          '세 번째 변경 사항',
          '네 번째 변경 사항',
          '다섯 번째 항목은 4줄 상한으로 표시되지 않음',
          '여섯 번째 항목도 생략',
        ],
      };
    });
    await page.locator('#btn-check-update').click();
    await row.locator('.bdg.t-info').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), 'v1.4.2 사용 가능');
    const dlBtn = page.locator('#btn-open-update-download');
    assert.equal(await dlBtn.innerText(), '다운로드 열기');
    assert.equal(await dlBtn.evaluate(el => el.classList.contains('primary')), true);
    assert.equal(await page.locator('#btn-check-update').innerText(), '다시 확인');

    const notesBox = page.locator('#settings-panel .set-group:first-child .set-card .update-notes');
    await notesBox.waitFor();
    assert.equal(await notesBox.locator('strong').innerText(), 'v1.4.2');
    assert.equal(await notesBox.locator('.update-notes-date').innerText(), '2026-12-21');
    assert.equal(await notesBox.locator('li').count(), 4);
    assert.equal(await notesBox.locator('img, script').count(), 0, 'notes must never inject HTML');
    assert.equal(await notesBox.locator('li').first().innerText(), '<img src=x onerror=alert(1)> 안전 텍스트 렌더링 검증');

    // 6b. updateAvailable -> cooldown: preserves the available version, download button, and release notes box
    await page.evaluate(() => { TD.mock.updateMode = 'cooldown'; });
    await page.locator('#btn-check-update').click();
    await page.waitForFunction(() => document.querySelector('[data-row="update"] .lbl-sub')?.textContent === '잠시 후 다시 시도해 주세요.');
    assert.equal(await row.locator('.bdg.t-info .bdg-t').innerText(), 'v1.4.2 사용 가능');
    assert.equal(await row.locator('.bdg.t-warn').count(), 0, 'updateAvailable -> cooldown must not show error badge');
    assert.equal(await dlBtn.isVisible(), true);
    assert.equal(await notesBox.locator('li').count(), 4);
    await assertNoChromeAlerts(page, 'updateAvailable-cooldown');

    // 6c. open_update_download_page failure shows inline error only (zero toasts/popups/nav-warn)
    await page.evaluate(() => { TD.mock.updateOpenFail = true; });
    await dlBtn.click();
    const openErr = page.locator('#settings-panel .set-group:first-child .set-card .kv-err[role="alert"]');
    await openErr.waitFor();
    assert.match(await openErr.innerText(), /다운로드 페이지를 열지 못했습니다\./);
    assert.deepEqual(await page.evaluate(() => TD.mock.updateDownloads), []);
    await assertNoChromeAlerts(page, 'open-download-fail');

    // Recover open_update_download_page -> inline error clears and URL opens
    await page.evaluate(() => { TD.mock.updateOpenFail = false; });
    await dlBtn.click();
    await openErr.waitFor({ state: 'detached' });
    const downloads = await page.evaluate(() => TD.mock.updateDownloads);
    assert.deepEqual(downloads, [{ lang: 'ko', url: 'https://shrimpdev.win/ko/programs/tailnet-desk/' }]);
    await assertNoChromeAlerts(page, 'updateAvailable');
    await checkLayout(page, 'ko-available');

    // 6d. Unexpected status payload fails closed into error state (never upToDate)
    await page.evaluate(() => {
      TD.mock.updateMode = 'upToDate';
      TD.mock.updatePayload = { status: 'unexpected' };
    });
    await page.locator('#btn-check-update').click();
    await row.locator('.bdg.t-warn').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), '확인 실패');

    // 7. Transition to error -> warn badge + exact subtitle + no release notes box
    await page.evaluate(() => {
      TD.mock.updateMode = 'error';
      TD.mock.updatePayload = null;
    });
    await page.locator('#btn-check-update').click();
    await row.locator('.bdg.t-warn').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), '확인 실패');
    assert.equal(
      await row.locator('.lbl-sub').innerText(),
      '공식 사이트에 연결하지 못했습니다. 네트워크 상태를 확인한 뒤 다시 시도해 주세요.'
    );
    assert.equal(await notesBox.count(), 0);
    assert.equal(await page.locator('#btn-check-update').innerText(), '다시 확인');
    await assertNoChromeAlerts(page, 'error');
    await checkLayout(page, 'ko-error');

    // 8. Retry from error -> upToDate
    await page.evaluate(() => { TD.mock.updateMode = 'upToDate'; });
    await page.locator('#btn-check-update').click();
    await row.locator('.bdg.t-ok').waitFor();
    assert.equal(await row.locator('.bdg-t').innerText(), '최신 버전');
    assert.equal(await page.evaluate(() => TD.mock.updateChecks.length), 8);
    await assertNoChromeAlerts(page, 'retry-upToDate');
  } finally {
    await page.context().close();
  }
}

async function testAllLocalesAndThemes(browser) {
  const expected = {
    ko: { avail: 'v1.4.2 사용 가능', dl: '다운로드 열기', ok: '최신 버전', err: '확인 실패' },
    en: { avail: 'v1.4.2 available', dl: 'Open download', ok: 'Up to date', err: 'Check failed' },
    zh: { avail: 'v1.4.2 可用', dl: '打开下载页', ok: '已是最新版本', err: '检查失败' },
    ja: { avail: 'v1.4.2 が利用可能', dl: 'ダウンロードを開く', ok: '最新バージョン', err: '確認に失敗' },
  };

  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    for (const theme of ['dark', 'light']) {
      const page = await open(browser, '&update=available', lang, theme, 720, 540);
      try {
        await openAboutSettings(page);
        assert.equal(await page.evaluate(() => TD.mock.updateChecks.length), 0, `${lang}-${theme}: zero auto-calls`);
        await checkLayout(page, `${lang}-${theme}-idle`);

        // Check -> updateAvailable + open download for this locale
        await page.locator('#btn-check-update').click();
        const row = page.locator('[data-row="update"]');
        await row.locator('.bdg.t-info').waitFor();
        assert.equal(await row.locator('.bdg-t').innerText(), expected[lang].avail);
        assert.equal(await page.locator('#btn-open-update-download').innerText(), expected[lang].dl);
        await page.locator('#btn-open-update-download').click();
        assert.deepEqual(await page.evaluate(() => TD.mock.updateDownloads), [
          { lang, url: `https://shrimpdev.win/${lang}/programs/tailnet-desk/` },
        ]);
        await checkLayout(page, `${lang}-${theme}-available`);
        await assertNoChromeAlerts(page, `${lang}-${theme}-available`);

        // Transition to error
        await page.evaluate(() => { TD.mock.updateMode = 'error'; });
        await page.locator('#btn-check-update').click();
        await row.locator('.bdg.t-warn').waitFor();
        assert.equal(await row.locator('.bdg-t').innerText(), expected[lang].err);
        await checkLayout(page, `${lang}-${theme}-error`);

        // Transition to upToDate
        await page.evaluate(() => { TD.mock.updateMode = 'upToDate'; });
        await page.locator('#btn-check-update').click();
        await row.locator('.bdg.t-ok').waitFor();
        assert.equal(await row.locator('.bdg-t').innerText(), expected[lang].ok);
        await checkLayout(page, `${lang}-${theme}-upToDate`);

        // Zero missing i18n keys across all states + update error codes
        const missing = await page.evaluate(() => {
          for (const code of ['update.busy', 'update.cooldown', 'update.openFailed', 'update.failed', 'update.httpError', 'update.invalidResponse', 'update.tooLarge']) {
            TD.i18n.err('[td:' + code + '] detail');
          }
          return TD.i18n.missing;
        });
        assert.deepEqual(missing, [], `${lang}-${theme}: missing i18n keys: ${missing.join(', ')}`);
      } finally {
        await page.context().close();
      }
    }
  }
}

(async () => {
  const browser = await launch();
  try {
    await testZeroAutoCallsAndTransitions(browser);
    await testAllLocalesAndThemes(browser);
    assert.deepEqual(errors, [], 'console/page/network errors: ' + errors.join('\n'));
    console.log('update-check.cjs OK');
  } finally {
    await browser.close();
  }
})().catch(err => {
  console.error(err);
  process.exit(1);
});

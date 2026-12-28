// Run with node tests/peer-access-policy.cjs. Exercises per-PC access control against the mock backend:
// the outbound connection lock, the inbound policy (trust / always require approval / block), both combined,
// the host-wide default policy, the fall back from PIN to approval, the device management tab with one row per PC, offline and hidden PCs,
// keyboard use, failures and all four locales.
// TND_ACCESS_SHOTS=<dir> also saves screenshots.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { origin, launch, context, until, chosen, becomes, drawn } = require('./browser-support.cjs');

const errors = [];
const shots = process.env.TND_ACCESS_SHOTS;
if (shots) fs.mkdirSync(shots, { recursive: true });

const OFFICE = 'nT7kQ2CNTRL'; // OFFICE-DESKTOP, online
const STUDY = 'pL3x9ACNTRL'; // STUDY-LAPTOP, online, the mock's incoming session and approval peer
const PARENTS = 'rP5m2DCNTRL'; // PARENTS-PC, online, no legacy state label
const NAS = 'oN1w4ECNTRL'; // OLD-WIN10-NAS, offline
const HTPC = 'hT0v8CCNTRL'; // MEDIA-HTPC, online
const LOCKED = '연결 잠금 상태입니다 · 우클릭 메뉴에서 해제한 뒤 연결하세요';

/* ---------- helpers ---------- */
const ready = p => p.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
async function launcher(browser, { query = '', language = 'ko', theme = 'dark', width = 960, height = 640, devices = null, clock = false } = {}) {
  const ctx = await context(browser, errors, { viewport: { width, height }, colorScheme: theme });
  const p = await ctx.newPage();
  if (clock) await p.clock.install();
  await p.addInitScript(({ language, theme, devices }) => {
    if (!localStorage.getItem('td.mock.prefs')) localStorage.setItem('td.mock.prefs', JSON.stringify({ language, theme }));
    if (devices && !localStorage.getItem('td.mock.devices')) localStorage.setItem('td.mock.devices', JSON.stringify(devices));
    // The launcher's 15 s refresh redraws the list, which closes an open row menu. Keep it out of these steps.
    const every = window.setInterval;
    window.setInterval = (fn, ms, ...rest) => (ms === 15000 ? 0 : every(fn, ms, ...rest));
    // A blocked inline style or script fires this even where the console stays silent.
    document.addEventListener('securitypolicyviolation', e => console.error('CSP ' + e.violatedDirective + ' ' + e.blockedURI));
  }, { language, theme, devices });
  await p.goto(origin + '/index.html?mock=1' + query);
  await ready(p);
  return p;
}
const row = (p, peer) => p.locator('#list > .prow[data-peer="' + peer + '"]');
const badge = (p, peer) => row(p, peer).locator('.state');
const chip = (p, peer) => row(p, peer).locator('.acc-chip');
const menu = p => p.locator('#row-ctx');
/* The incoming rules: one submenu of the row menu, exactly one of them is chosen. */
const RULE_IDS = ['ctx-default', 'ctx-trust', 'ctx-approve', 'ctx-block'];
const snapshot = p => p.evaluate(() => TD.ipc.getAppState());
const rules = async p => Object.fromEntries(((await snapshot(p)).deviceAccess.host.peerRules || []).map(rule => [rule.peerId, rule.policy]));
const locked = async p => (await snapshot(p)).uiPreferences.lockedPeerIds;
const toasts = p => p.evaluate(() => [...document.querySelectorAll('.toasts .toast .toast-message')].map(el => el.textContent));
const clearToasts = async p => {
  await p.evaluate(() => document.querySelectorAll('.toasts .toast .ib').forEach(close => close.click()));
  await p.waitForFunction(() => !document.querySelector('.toasts .toast'));
};
const toast = (p, text) => p.waitForFunction(text => [...document.querySelectorAll('.toasts .toast-message')].some(el => el.textContent === text), text);
async function openMenu(p, peer) {
  await row(p, peer).locator('.cell-name').click({ button: 'right' });
  await menu(p).waitFor();
}
async function pick(p, peer, id) {
  await openMenu(p, peer);
  if (RULE_IDS.includes(id)) await p.locator('#ctx-rule').click();
  await p.locator('#' + id).click();
  await menu(p).waitFor({ state: 'detached' });
}
/* The online-only filter, switched in the Ctrl+K search. */
async function onlineOnly(p) {
  await p.keyboard.press('Control+K');
  await p.keyboard.type('온라인 PC만');
  await p.keyboard.press('Enter');
}
/* aria-checked of [lock, trust, always approve, block] for one PC */
async function checks(p, peer) {
  await openMenu(p, peer);
  await p.locator('#ctx-rule').click();
  assert.equal(await p.locator('#ctx-rules [role="menuitemradio"][aria-checked="true"]').count(), 1);
  const allChecks = p.locator('#row-ctx :is([role="menuitemcheckbox"], [role="menuitemradio"])');
  const allState = await allChecks.evaluateAll(list => list.map(el => el.getAttribute('aria-checked') === 'true'));
  // The tick on screen says the same thing as aria-checked.
  assert.deepEqual(await allChecks.evaluateAll(list => list.map(el => getComputedStyle(el.querySelector('.ctx-check')).visibility === 'visible')), allState);
  const items = p.locator('#ctx-lock, #ctx-trust, #ctx-approve, #ctx-block');
  const out = await items.evaluateAll(list => list.map(el => el.getAttribute('aria-checked') === 'true'));
  await p.keyboard.press('Escape');
  await menu(p).waitFor({ state: 'detached' });
  return out;
}
/* The access rule beside the name, and what the PC is doing in the state column. */
const waitText = (p, peer, selector, text) => p.waitForFunction(([peer, selector, text]) => (document.querySelector('#list > .prow[data-peer="' + peer + '"] ' + selector)?.textContent ?? '') === text, [peer, selector, text]);
const waitBadge = (p, peer, text) => waitText(p, peer, '.acc-t', text);
const waitState = (p, peer, text) => waitText(p, peer, '.state .st-t', text);
const tip = (p, peer) => chip(p, peer).getAttribute('data-tip');
async function settings(p) {
  await p.locator('#settings-btn').click();
  await p.locator('#tab-devices').click();
  await p.locator('#tab-devices[aria-selected="true"]').waitFor();
  await p.locator('#peer-rules').waitFor();
}
/* Every row of the PC list: row|name|badges */
const ruleRows = p => p.locator('#peer-rules .kv').evaluateAll(list => list.map(el => [el.dataset.row, el.querySelector('.lbl-t').textContent, ...[...el.querySelectorAll('.bdg-t')].map(b => b.textContent)].join('|')));
const policyOf = (p, peer) => p.locator('#peer-policy-' + peer);
const setPolicy = async (p, peer, value) => {
  await policyOf(p, peer).selectOption(value);
  await p.waitForFunction(([id, value]) => { const el = document.getElementById(id); return el?.value === value && el.getAttribute('aria-busy') !== 'true'; }, ['peer-policy-' + peer, value]);
};
const setDefault = async (p, value) => {
  await p.locator('#default-inbound-policy [data-v=' + value + ']').click();
  await p.locator('#default-inbound-policy [data-v=' + value + '][aria-pressed=true]:enabled').waitFor();
};
const defaultPolicy = async p => (await snapshot(p)).deviceAccess.host.defaultInboundPolicy;
const live = async p => (await snapshot(p)).hostSession;
async function noOverflow(p, label, selectors) {
  const issues = await p.evaluate(({ selectors, shots }) => {
    const out = [];
    if (document.documentElement.scrollWidth > innerWidth + 1) out.push('document');
    for (const selector of selectors) for (const el of document.querySelectorAll(selector)) {
      if (!el.checkVisibility()) continue;
      const r = el.getBoundingClientRect();
      if (r.left < -1 || r.right > innerWidth + 1 || r.top < -1) out.push(selector + ' outside the window');
      if (el.scrollWidth > el.clientWidth + 1) out.push(selector + ' clips its content');
    }
    // Playwright leaves a style attribute behind when it takes a screenshot.
    if (!shots) for (const el of document.querySelectorAll('[style]')) out.push('inline style on ' + el.cloneNode().outerHTML);
    return out;
  }, { selectors, shots: !!shots });
  assert.deepEqual(issues, [], label);
}
const shot = async (p, name) => { if (shots) await p.screenshot({ path: path.join(shots, name + '.png'), animations: 'disabled' }); };
async function scenario(page, run) {
  const p = await page;
  try { await run(p); } finally { await p.context().close(); }
}

/* ---------- 1. Connection lock ---------- */
const connectionLock = browser => scenario(launcher(browser), async p => {
  assert.equal(await p.locator('.acc-chip').count(), 0, 'nothing is marked by default');
  assert.deepEqual(await checks(p, PARENTS), [false, false, false, false]);
  await pick(p, PARENTS, 'ctx-lock');
  await toast(p, 'PARENTS-PC 연결을 잠갔습니다');
  await waitBadge(p, PARENTS, '연결 잠금');
  assert.deepEqual(await locked(p), [PARENTS]);
  assert.deepEqual(await p.evaluate(() => TD.mock.accessCalls), [{ cmd: 'set_peer_locked', peerId: PARENTS, locked: true }]);
  assert.deepEqual(await checks(p, PARENTS), [true, false, false, false]);

  // Both buttons explain themselves on hover and on click. Neither opens the connect dialog.
  for (const icon of ['connect', 'eye']) {
    const button = p.locator('[data-fk="' + PARENTS + ':' + icon + '"]');
    assert.equal(await button.getAttribute('aria-disabled'), 'true');
    await clearToasts(p);
    await button.hover();
    await p.waitForFunction(() => document.querySelector('#td-tip.is-open')?.textContent === '연결 잠금 상태 · 우클릭에서 해제');
    await button.click({ force: true }); // a real click: Playwright itself waits on aria-disabled
    await toast(p, LOCKED);
  }
  // Double click, Enter and the palette (remote control and view-only).
  const attempts = [
    () => row(p, PARENTS).locator('.cell-name').dblclick(),
    async () => { await row(p, PARENTS).focus(); await p.keyboard.press('Enter'); },
    ...['Enter', 'Shift+Enter'].map(key => async () => {
      await p.keyboard.press('Control+K');
      await p.locator('.palette input').fill('PARENTS');
      assert.match(await p.locator('.pal-it small').first().innerText(), /^연결 잠금 · /);
      await p.keyboard.press(key);
    }),
  ];
  for (const attempt of attempts) {
    await clearToasts(p);
    await attempt();
    await toast(p, LOCKED);
    assert.equal(await p.locator('.dlg').count(), 0);
  }
  await shot(p, 'lock');
  // The menu leaves out connections that cannot start, as it does for an offline PC.
  await openMenu(p, PARENTS);
  assert.equal(await p.locator('#row-ctx [role="menuitem"] :is(.i-connect, .i-eye)').count(), 0);
  await p.keyboard.press('Escape');
  assert.equal(await p.evaluate(() => TD.mock.lastRequest), undefined, 'no request left the launcher');
  // The backend refuses as well.
  assert.match(await p.evaluate(peerId => TD.ipc.connectPeer({ peerId }).catch(String), PARENTS), /\[td:peer\.outboundLocked\]/);

  // The lock survives an unrelated preference save and a reload.
  await p.evaluate(async () => { const prefs = await TD.ipc.getUiPreferences(); await TD.ipc.updateUiPreferences({ ...prefs, lockedPeerIds: [] }); });
  assert.deepEqual(await locked(p), [PARENTS]);
  await p.reload();
  await ready(p);
  await waitBadge(p, PARENTS, '연결 잠금');
  await pick(p, PARENTS, 'ctx-lock');
  await toast(p, 'PARENTS-PC 연결 잠금을 해제했습니다');
  await waitBadge(p, PARENTS, '');
  assert.deepEqual(await locked(p), []);
  await row(p, PARENTS).locator('.cell-name').dblclick();
  await p.locator('.dlg.connect').waitFor();
});

/* A lock never touches a session that is already open. */
const lockWhileLive = browser => scenario(launcher(browser, { query: '&qaconnect=30' }), async p => {
  await p.evaluate(() => {
    window.open = () => null;
    const invoke = TD.mock.invoke;
    window.opened = 0;
    TD.mock.invoke = (cmd, args) => { if (cmd !== 'open_viewer_window') return invoke(cmd, args); window.opened += 1; return Promise.resolve(true); };
  });
  await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
  await p.locator('.connect .dlg-f .primary').click();
  await p.locator('[data-fk="' + PARENTS + ':disconnect"]').waitFor();
  await pick(p, PARENTS, 'ctx-lock');
  await toast(p, 'PARENTS-PC 연결을 잠갔습니다');
  assert.equal(await badge(p, PARENTS).innerText(), '연결됨');
  assert.match(await tip(p, PARENTS), /연결 잠금/);
  const before = await p.evaluate(() => window.opened);
  await p.locator('[data-fk="' + PARENTS + ':window"]').click();
  await row(p, PARENTS).locator('.cell-name').dblclick();
  await p.waitForFunction(n => window.opened === n, before + 2);
  assert(!(await toasts(p)).includes(LOCKED));
  await p.locator('[data-fk="' + PARENTS + ':disconnect"]').click();
  await waitBadge(p, PARENTS, '연결 잠금');
  assert.equal(await p.locator('[data-fk="' + PARENTS + ':connect"]').getAttribute('aria-disabled'), 'true');
});

/* ---------- 2. Always require approval ---------- */
const alwaysApprove = browser => {
  const day = Math.floor(Date.now() / 1000) + 3600;
  const devices = { host: { enabled: true, devices: [
    { id: 'g1', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', viewOnly: false, expiresAtUnix: day },
    { id: 'g2', peerName: 'PARENTS-PC', peerIp: '100.115.60.33', viewOnly: false, expiresAtUnix: day },
  ] }, remembered: [{ id: 's1', peerId: STUDY, peerName: 'STUDY-LAPTOP', viewOnly: false, expiresAtUnix: day }] };
  return scenario(launcher(browser, { devices }), async p => {
    await settings(p);
    const granted = () => p.locator('#remembered-list [data-row^=revoke-]').evaluateAll(list => list.map(el => el.dataset.row));
    assert.deepEqual(await granted(), ['revoke-g1', 'revoke-g2']);
    assert.equal(await p.locator('#local-remembered-list [data-row=forget-s1]').count(), 1);
    await p.keyboard.press('Escape');
    // Main list right-click shows "24시간 인증 유지 철회" for PCs with an active host grant.
    await openMenu(p, STUDY);
    await p.locator('#ctx-revoke-grant').waitFor();
    assert.match(await p.locator('#ctx-revoke-grant .ctx-label').innerText(), /24시간 인증 유지 철회/);
    await p.keyboard.press('Escape');
    await menu(p).waitFor({ state: 'detached' });
    // A session that came in by PIN ends, with a single message about it.
    await p.evaluate(peer => TD.mock.simulateHost(peer, { auth: 'pin' }), STUDY);
    await p.locator('#host-live').waitFor();
    await clearToasts(p);
    await pick(p, STUDY, 'ctx-approve');
    await toast(p, 'STUDY-LAPTOP의 접속은 항상 승인을 받도록 설정하고 현재 연결을 끊었습니다');
    assert.equal((await toasts(p)).length, 1);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    await waitBadge(p, STUDY, '항상 승인');
    assert.deepEqual(await rules(p), { [STUDY]: 'alwaysApprove' });
    assert.deepEqual((await snapshot(p)).deviceAccess.host.devices.map(item => item.id), ['g2'], 'only its own grant is revoked');
    // This PC's own saved access to that host is a separate thing. It stays, and so does what the state column says.
    assert.match(await tip(p, STUDY), /^항상 승인 · /);
    await waitState(p, STUDY, '화면 잠김');
    assert.deepEqual(await checks(p, STUDY), [false, false, true, false]);
    await settings(p);
    assert.deepEqual(await granted(), ['revoke-g2']);
    await p.keyboard.press('Escape');
    // Revoke remaining grant directly from PARENTS-PC right-click menu.
    await clearToasts(p);
    await pick(p, PARENTS, 'ctx-revoke-grant');
    await toast(p, 'PARENTS-PC의 24시간 인증 유지를 철회했습니다');
    assert.deepEqual((await snapshot(p)).deviceAccess.host.devices, []);
    await openMenu(p, PARENTS);
    assert.equal(await p.locator('#ctx-revoke-grant').count(), 0);
    await p.keyboard.press('Escape');
    await menu(p).waitFor({ state: 'detached' });

    // An approved session stays when the rule is set again.
    await pick(p, STUDY, 'ctx-default');
    await toast(p, 'STUDY-LAPTOP의 접속을 기본 설정으로 되돌렸습니다');
    await waitBadge(p, STUDY, '');
    await p.evaluate(peer => TD.mock.simulateHost(peer, { auth: 'approval' }), STUDY);
    await pick(p, STUDY, 'ctx-approve');
    await toast(p, 'STUDY-LAPTOP의 접속은 항상 승인을 받도록 설정했습니다');
    assert.equal(await p.locator('#host-live').isVisible(), true);
    assert.equal(await badge(p, STUDY).innerText(), '내 PC 제어 중');
    assert.match(await tip(p, STUDY), /항상 승인/);
    await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'disconnected' }), STUDY);
    await waitBadge(p, STUDY, '항상 승인');
    // Its approval prompt no longer offers 24-hour access.
    await p.evaluate(() => TD.mock.simulateApproval());
    await p.locator('.dlg.approval').waitFor();
    assert.equal(await p.locator('#remember-host').count(), 0);
  });
};

// Do not launch more administrator prompts after a cancellation or an
// uncertain reply. The second grant may already have been revoked.
async function peerGrantElevation(browser) {
  const devices = ['first', 'second', 'last'].map(id => ({
    id, peerId: STUDY, peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', viewOnly: false,
    expiresAtUnix: Math.floor(Date.now() / 1000) + 3600,
  }));
  for (const code of ['prelogin.uacCancelled', 'prelogin.timeout', 'host.elevationUnclear']) {
    await scenario(launcher(browser, { devices: { host: { enabled: true, devices }, remembered: [] } }), async p => {
      await p.evaluate(code => {
        const invoke = TD.mock.invoke;
        window.revokes = [];
        window.readBack = false;
        TD.mock.invoke = async (cmd, args) => {
          if (cmd === 'get_app_state' && revokes.includes('second')) window.readBack = true;
          if (cmd !== 'revoke_remembered_device') return invoke(cmd, args);
          revokes.push(args.id);
          if (args.id !== 'second') return invoke(cmd, args);
          if (code !== 'prelogin.uacCancelled') await invoke(cmd, args);
          throw `[td:${code}] Administrator confirmation interrupted`;
        };
      }, code);
      await pick(p, STUDY, 'ctx-revoke-grant');
      await p.locator('.toasts .toast.err').waitFor();
      if (code !== 'prelogin.uacCancelled') await p.waitForFunction(() => window.readBack);
      assert.deepEqual(await p.evaluate(() => revokes), ['first', 'second'], code);
      assert.equal(await p.locator('.toasts .toast.ok').count(), 0);
      await settings(p);
      const remaining = await p.locator('#remembered-list [data-row^=revoke-]').evaluateAll(rows => rows.map(el => el.dataset.row));
      assert.deepEqual(remaining, code === 'prelogin.uacCancelled' ? ['revoke-second', 'revoke-last'] : ['revoke-last'], code);
    });
  }
}

/* ---------- 3. Block incoming ---------- */
const blockIncoming = browser => scenario(launcher(browser), async p => {
  await p.evaluate(peer => TD.mock.simulateHost(peer), STUDY);
  await p.locator('#host-live').waitFor();
  await waitState(p, STUDY, '내 PC 제어 중');
  await clearToasts(p);
  await pick(p, STUDY, 'ctx-block');
  await toast(p, 'STUDY-LAPTOP의 원격 수신을 차단하고 현재 연결을 끊었습니다');
  assert.equal((await toasts(p)).length, 1, 'one message, not an extra "ended" notice');
  await p.locator('#host-live').waitFor({ state: 'hidden' });
  await waitBadge(p, STUDY, '수신 차단');
  assert.equal((await snapshot(p)).hostSession, null);
  assert.deepEqual(await rules(p), { [STUDY]: 'blocked' });
  assert.equal(await p.evaluate(() => TD.mock.simulateApproval()), null, 'a blocked PC cannot ask');
  // Blocking is one-way: connecting out still works, and the PC is still listed.
  await row(p, STUDY).locator('.cell-name').dblclick();
  await p.locator('.dlg.connect').waitFor();
  await p.keyboard.press('Escape');
  // The inbound choices exclude each other.
  await pick(p, STUDY, 'ctx-approve');
  await waitBadge(p, STUDY, '항상 승인');
  assert.deepEqual(await checks(p, STUDY), [false, false, true, false]);
  await pick(p, STUDY, 'ctx-block');
  await toast(p, 'STUDY-LAPTOP의 원격 수신을 차단했습니다');
  assert.deepEqual(await checks(p, STUDY), [false, false, false, true]);
  // Blocking someone else leaves a running session alone.
  await pick(p, STUDY, 'ctx-default');
  await waitBadge(p, STUDY, '');
  await p.evaluate(peer => TD.mock.simulateHost(peer), STUDY);
  await pick(p, PARENTS, 'ctx-block');
  await toast(p, 'PARENTS-PC의 원격 수신을 차단했습니다');
  assert.equal(await p.locator('#host-live').isVisible(), true);

  // A request that arrives while the rule is being saved is withdrawn with it.
  await p.evaluate(peer => TD.mock.simulateHost(peer, { state: 'disconnected' }), STUDY);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'set_peer_inbound_policy') TD.mock.simulateApproval();
      return invoke(cmd, args);
    };
  });
  await pick(p, STUDY, 'ctx-block');
  await waitBadge(p, STUDY, '수신 차단');
  await p.locator('.dlg.approval').waitFor({ state: 'detached' });
  assert.deepEqual((await snapshot(p)).pendingApprovals, []);
});

/* ---------- 4. Both axes at once ---------- */
const combined = browser => scenario(launcher(browser), async p => {
  await pick(p, PARENTS, 'ctx-lock');
  await pick(p, PARENTS, 'ctx-block');
  await waitBadge(p, PARENTS, '차단 · 잠금');
  assert.equal(await chip(p, PARENTS).evaluate(el => el.className), 'acc-chip t-bad');
  assert.equal(await tip(p, PARENTS), '수신 차단 · 내 PC로 들어오는 연결을 모두 거절합니다\n연결 잠금 · 내 PC에서 연결하지 못하게 잠갔습니다');
  assert.deepEqual(await checks(p, PARENTS), [true, false, false, true]);
  await chip(p, PARENTS).hover();
  await p.waitForFunction(() => /수신 차단[^]*연결 잠금/.test(document.querySelector('#td-tip.is-open')?.textContent || ''));
  await pick(p, PARENTS, 'ctx-approve');
  await waitBadge(p, PARENTS, '승인 · 잠금');
  assert.equal(await chip(p, PARENTS).evaluate(el => el.className), 'acc-chip t-warn');
  assert.equal(await tip(p, PARENTS), '항상 승인 · 내 PC에 접속할 때마다 승인이 필요합니다\n연결 잠금 · 내 PC에서 연결하지 못하게 잠갔습니다');
  assert.deepEqual(await checks(p, PARENTS), [true, false, true, false]);
  await pick(p, PARENTS, 'ctx-lock');
  await waitBadge(p, PARENTS, '항상 승인');
  assert.deepEqual(await rules(p), { [PARENTS]: 'alwaysApprove' });
});

/* ---------- 5. Offline and hidden PCs ---------- */
const offlineAndHidden = browser => scenario(launcher(browser), async p => {
  await pick(p, NAS, 'ctx-block');
  await pick(p, NAS, 'ctx-lock');
  await waitBadge(p, NAS, '차단 · 잠금');
  assert.equal((await row(p, NAS).locator('.path').innerText()).trim(), '오프라인');
  assert.equal(await p.locator('[data-fk="' + NAS + ':connect"]').isDisabled(), true);
  assert.equal(await p.locator('[data-fk="' + NAS + ':connect"]').getAttribute('data-tip'), '오프라인');
  // Hide it: the badge stays beside the name in the folded section.
  await openMenu(p, NAS);
  await p.locator('#row-ctx [role="menuitem"]', { hasText: '목록에서 숨기기' }).click();
  await p.locator('#hidden-toggle').click();
  await row(p, NAS).and(p.locator('.is-hidden')).waitFor();
  await waitBadge(p, NAS, '차단 · 잠금');
  assert.equal(await row(p, NAS).locator('.acts .btn').count(), 1);
  await shot(p, 'offline-hidden');
  for (const [width, height] of [[960, 640], [640, 520], [480, 480]]) {
    await p.setViewportSize({ width, height });
    await noOverflow(p, 'hidden row ' + width, ['.table', '.prow.is-hidden', '.prow.is-hidden .acts']);
  }
  await p.setViewportSize({ width: 960, height: 640 });
  // Both rules can be removed right there.
  await pick(p, NAS, 'ctx-lock');
  await waitBadge(p, NAS, '수신 차단');
  await pick(p, NAS, 'ctx-default');
  await waitBadge(p, NAS, '');
  assert.deepEqual([await locked(p), await rules(p)], [[], {}]);
});

/* ---------- 6. Device management tab ---------- */
const EMPTY_RULES = '규칙이 설정된 PC가 없습니다.';
const settingsRules = browser => scenario(launcher(browser, {
  query: '&locked=' + [NAS, PARENTS, 'gone-peer'] + '&rules=' + [NAS + ':blocked', OFFICE + ':alwaysApprove'],
}), async p => {
  await waitBadge(p, NAS, '차단 · 잠금');
  await p.evaluate(peer => TD.ipc.setPeerHidden(peer, true), NAS); // hidden and offline, still listed below
  await settings(p);
  assert.deepEqual(await p.locator('.set-nav [role=tab]').evaluateAll(list => list.map(el => el.id)), ['tab-host', 'tab-devices', 'tab-security', 'tab-system', 'tab-display', 'tab-about']);
  // One row per PC, also for a PC that is blocked and locked. PCs with a rule come first, then by name.
  assert.deepEqual(await ruleRows(p), [
    'peer-gone-peer|gone-peer|연결 잠금',
    'peer-' + OFFICE + '|OFFICE-DESKTOP|항상 승인',
    'peer-' + NAS + '|OLD-WIN10-NAS|수신 차단|연결 잠금',
    'peer-' + PARENTS + '|PARENTS-PC|연결 잠금',
    'peer-' + HTPC + '|MEDIA-HTPC',
    'peer-' + STUDY + '|STUDY-LAPTOP',
  ]);
  assert.deepEqual(await Promise.all(['all', 'ruled'].map(v => p.locator('#peer-filter-' + v).innerText())), ['전체 (6)', '규칙 설정됨 (4)']);
  await shot(p, 'settings');

  // Filter and search work together, and the search field keeps the focus while typing.
  await p.locator('#peer-filter-ruled').click();
  assert.equal((await ruleRows(p)).length, 4);
  await p.locator('#peer-search').click();
  await p.keyboard.type('office');
  assert.deepEqual(await ruleRows(p), ['peer-' + OFFICE + '|OFFICE-DESKTOP|항상 승인']);
  await p.locator('#peer-search').fill('100.88.142.5');
  assert.equal(await p.locator('#peer-list .rule-empty').innerText(), '검색 결과 없음', 'STUDY-LAPTOP has no rule');
  await p.locator('#peer-filter-all').click();
  assert.deepEqual(await ruleRows(p), ['peer-' + STUDY + '|STUDY-LAPTOP']);
  // A background redraw keeps the caret and the selection, so typing goes on in the same place.
  const caret = () => p.evaluate(() => { const el = document.activeElement; return [el.id, el.selectionStart, el.selectionEnd, el.selectionDirection]; });
  for (const [start, end, direction] of [[4, 4, 'none'], [2, 7, 'backward']]) {
    const replaced = await p.evaluate(([start, end, direction]) => {
      const old = document.getElementById('peer-search');
      old.focus();
      old.setSelectionRange(start, end, direction);
      TD.settings.render();
      return old !== document.getElementById('peer-search');
    }, [start, end, direction]);
    assert(replaced, 'the redraw replaced the field');
    const [id, ...range] = await caret();
    assert.deepEqual([id, ...range.slice(0, 2)], ['peer-search', start, end]);
    if (start !== end) assert.equal(range[2], direction);
  }
  await p.locator('#peer-search').fill('');

  // A PC that left the tailnet can only be reset.
  assert.deepEqual(await policyOf(p, 'gone-peer').locator('option:enabled').evaluateAll(list => list.map(el => el.value)), ['default']);
  await p.locator('#peer-lock-gone-peer').click();
  await p.locator('[data-row="peer-gone-peer"]').waitFor({ state: 'detached' });

  // All four rules from the same row. The PC list behind the sheet follows at once.
  const expected = { trusted: '신뢰', alwaysApprove: '항상 승인', blocked: '수신 차단', default: '' };
  for (const [value, label] of Object.entries(expected)) {
    await setPolicy(p, PARENTS, value);
    assert.deepEqual((await ruleRows(p)).filter(r => r.includes(PARENTS)), ['peer-' + PARENTS + '|PARENTS-PC' + (label && '|' + label) + '|연결 잠금']);
    assert.equal((await rules(p))[PARENTS], value === 'default' ? undefined : value);
  }
  await waitBadge(p, PARENTS, '연결 잠금');
  await p.locator('#peer-lock-' + PARENTS).click();
  await toast(p, 'PARENTS-PC 연결 잠금을 해제했습니다');
  await waitBadge(p, PARENTS, '');
  assert.equal(await p.locator('[data-fk="' + PARENTS + ':connect"]').getAttribute('aria-disabled'), null);
  await p.locator('#peer-lock-' + PARENTS).click();
  await toast(p, 'PARENTS-PC 연결을 잠갔습니다');
  await waitBadge(p, PARENTS, '연결 잠금');
  await p.locator('#peer-lock-' + PARENTS).click();
  await waitBadge(p, PARENTS, '');

  // Arrow and letter keys on a closed select must not save the rules they pass.
  const before = await rules(p);
  for (const key of ['ArrowDown', 'End', 'b']) {
    await policyOf(p, STUDY).focus();
    await p.keyboard.press(key);
    await p.keyboard.press('Escape');
    assert.deepEqual(await rules(p), before, key);
    if (!await p.locator('#peer-rules').isVisible()) await settings(p);
  }

  await setPolicy(p, OFFICE, 'default');
  await toast(p, 'OFFICE-DESKTOP의 접속을 기본 설정으로 되돌렸습니다');
  await waitBadge(p, OFFICE, '');
  await setPolicy(p, NAS, 'default');
  await p.locator('#peer-lock-' + NAS).click();
  await p.locator('#peer-filter-ruled').click();
  assert.equal(await p.locator('#peer-list .rule-empty').innerText(), EMPTY_RULES);
  assert.equal(await p.locator('#peer-rules .kv').count(), 0);
  assert.equal(await p.locator('#peer-search').count(), 0, 'five PCs need no search');
  assert.deepEqual([await locked(p), await rules(p)], [[], {}]);
});

/* A long list grows with its content. Only #settings-panel scrolls, so there is one scrollbar. */
const singleScrollbar = async browser => {
  const day = Math.floor(Date.now() / 1000) + 80000;
  const extra = Array.from({ length: 12 }, (_, i) => 'extra-pc-' + String(i).padStart(2, '0'));
  const devices = {
    host: { enabled: true, devices: Array.from({ length: 9 }, (_, i) => ({ id: 'g' + i, peerName: 'REMEMBERED-' + i, peerIp: '100.64.0.' + (10 + i), viewOnly: i % 2 === 0, expiresAtUnix: day })) },
    remembered: Array.from({ length: 6 }, (_, i) => ({ id: 's' + i, peerId: i ? 'saved-' + i : STUDY, peerName: 'SAVED-' + i, viewOnly: false, expiresAtUnix: day })),
  };
  for (const theme of ['light', 'dark']) await scenario(launcher(browser, { theme, devices, query: '&locked=' + extra + '&rules=' + [NAS + ':blocked', OFFICE + ':alwaysApprove'] }), async p => {
    await settings(p);
    assert.equal((await ruleRows(p)).length, 17);
    assert.deepEqual([await p.locator('#remembered-list .kv').count(), await p.locator('#local-remembered-list .kv').count()], [9, 6]);
    for (const [width, height] of [[1280, 900], [960, 640], [720, 560], [480, 480], [400, 560]]) {
      await p.setViewportSize({ width, height });
      const tag = theme + ' ' + width;
      const result = await p.evaluate(() => {
        const panel = document.getElementById('settings-panel');
        const nested = [...panel.querySelectorAll('*')].filter(el => /auto|scroll/.test(getComputedStyle(el).overflowY)).map(el => el.cloneNode().outerHTML);
        panel.scrollTop = panel.scrollHeight;
        const last = panel.querySelector('#local-remembered-list .kv:last-child').getBoundingClientRect(), box = panel.getBoundingClientRect();
        const scrolls = panel.scrollTop > 0;
        panel.scrollTop = 0;
        return { nested, own: getComputedStyle(panel).overflowY, scrolls, reached: last.bottom <= box.bottom + 1 };
      });
      assert.deepEqual(result, { nested: [], own: 'auto', scrolls: true, reached: true }, tag);
      await noOverflow(p, tag, ['#settings-panel', '#peer-rules .kv', '#peer-rules .val', '#peer-list', '#remembered-list .kv', '#local-remembered-list .kv']);
      // The name, badges and IP never run into the policy controls.
      assert.deepEqual(await p.locator('#peer-list .peer-row').evaluateAll(list => list.filter(el => {
        const a = el.querySelector('.lbl').getBoundingClientRect(), b = el.querySelector('.val').getBoundingClientRect();
        return a.right > b.left + 0.5 && a.bottom > b.top + 0.5;
      }).map(el => el.dataset.row)), [], tag + ' label overlaps the controls');
      await p.locator('#peer-rules').evaluate(el => el.scrollIntoView({ block: 'start' }));
      await shot(p, 'single-scroll-' + theme + '-' + width);
    }
    // A redraw in the middle of the list keeps the place, the focus and the caret.
    await p.setViewportSize({ width: 960, height: 640 });
    await p.locator('#peer-search').fill('pc');
    await p.locator('#peer-search').evaluate(el => el.setSelectionRange(1, 1));
    const place = () => p.evaluate(() => [document.getElementById('settings-panel').scrollTop, document.activeElement.id, document.activeElement.selectionStart]);
    await p.locator('#settings-panel').evaluate(el => { el.scrollTop = 150; });
    const before = await place();
    assert.deepEqual(before, [150, 'peer-search', 1]);
    await p.evaluate(() => TD.settings.render());
    assert.deepEqual(await place(), before);
  });
};

/* 호스트 보안 keeps no device list. The remembered devices of both directions live in 기기 관리. */
const separateTabs = browser => {
  const day = Math.floor(Date.now() / 1000) + 3600;
  const grant = (id, peerName, peerIp) => ({ id, peerName, peerIp, viewOnly: false, expiresAtUnix: day });
  const devices = {
    host: { enabled: true, devices: [grant('g1', 'STUDY-LAPTOP', '100.88.142.5'), grant('g2', 'PARENTS-PC', '100.115.60.33'), grant('g3', 'OFFICE-DESKTOP', '100.101.24.17')] },
    remembered: [{ id: 's1', peerId: STUDY, peerName: 'STUDY-LAPTOP', viewOnly: false, expiresAtUnix: day }],
  };
  return scenario(launcher(browser, { devices, query: '&locked=' + PARENTS + '&rules=' + PARENTS + ':blocked' }), async p => {
    await settings(p);
    assert.equal(await p.locator('#remembered-list .kv').count(), 3);
    assert.equal(await p.locator('#local-remembered-list .kv').count(), 1);
    // The same name as in the connection window and the policy.
    assert.equal(await p.locator('#remembered-devices .set-gh').innerText(), '24시간 인증 유지 기기');
    const named = await p.locator('#remembered-devices').evaluate(el => [el.innerText, ...[...el.querySelectorAll('[aria-label]')].map(x => x.getAttribute('aria-label'))].join('\n'));
    assert.doesNotMatch(named, /기억|재접속/);
    assert.deepEqual(await p.evaluate(() => Object.entries(TD.i18n._dicts.en).filter(([key, text]) => key.includes('유지') && /forget|remember/i.test(text))), [], 'the same in English');
    await p.locator('#tab-host').click();
    await p.locator('[data-row=remember-policy]').waitFor();
    for (const gone of ['#peer-rules', '.dev-list', '#default-inbound-policy', '#remembered-devices', '#btn-remembered-list', '[data-row^=remembered-devices]',
      '[data-row^=revoke-]', '[data-row^=forget-]', '[data-row^=peer-]', '[data-row^=rule-]']) {
      assert.equal(await p.locator('#settings-panel ' + gone).count(), 0, gone + ' is not part of the host tab');
    }
    const hostText = await p.locator('#settings-panel').innerText();
    assert.doesNotMatch(hostText, /기억|재접속/);
    for (const name of ['STUDY-LAPTOP', 'PARENTS-PC', 'OFFICE-DESKTOP', 'OLD-WIN10-NAS']) assert(!hostText.includes(name), name);

    await p.locator('#tab-devices').click();
    await p.locator('[data-row=revoke-g1] button').click();
    await toast(p, '24시간 인증 유지를 철회했습니다.');
    assert.deepEqual((await snapshot(p)).deviceAccess.host.devices.map(item => item.id), ['g2', 'g3']);
    await p.locator('#btn-revoke-all-remembered').click();
    await p.locator('#remembered-list').waitFor({ state: 'detached' });
    assert.deepEqual((await snapshot(p)).deviceAccess.host.devices, []);
    await p.locator('[data-row=forget-s1] button').click();
    await p.locator('#local-remembered-list').waitFor({ state: 'detached' });
    assert.deepEqual((await snapshot(p)).deviceAccess.remembered, []);
    assert.equal(await p.locator('#remembered-devices .rule-empty').innerText(), '24시간 인증 유지 중인 기기가 없습니다.');
    assert.equal(await p.locator('#btn-revoke-all-remembered').count(), 0);
  });
};

/* ---------- 7. Default policy and trusted PCs ---------- */
const defaultInbound = browser => {
  const day = Math.floor(Date.now() / 1000) + 3600;
  const grants = { host: { enabled: true, devices: [
    { id: 'g1', peerName: 'STUDY-LAPTOP', peerIp: '100.88.142.5', viewOnly: false, expiresAtUnix: day },
    { id: 'g2', peerName: 'PARENTS-PC', peerIp: '100.115.60.33', viewOnly: false, expiresAtUnix: day },
  ] }, remembered: [] };
  return scenario(launcher(browser, { devices: grants }), async p => {
    const warning = p.locator('#no-trusted-warning');
    const held = async () => (await snapshot(p)).deviceAccess.host.devices.map(item => item.id);
    // The launcher menu marks a PC as trusted and clears it again.
    await pick(p, PARENTS, 'ctx-trust');
    await toast(p, 'PARENTS-PC에 신뢰 기기 표시를 했습니다');
    await waitBadge(p, PARENTS, '신뢰');
    assert.equal(await chip(p, PARENTS).evaluate(el => el.className), 'acc-chip t-ok');
    assert.equal(await tip(p, PARENTS), '신뢰 · 기본 수신 정책만 예외로 합니다. 태그와 인증 조건은 그대로입니다');
    assert.deepEqual(await checks(p, PARENTS), [false, true, false, false]);
    assert.deepEqual(await rules(p), { [PARENTS]: 'trusted' });
    assert.deepEqual(await held(), ['g1', 'g2'], 'trusting a PC keeps its grant');

    // Always approve: a PIN session of an untrusted PC ends, its grant goes, and the trusted PC keeps its own.
    await p.evaluate(peer => TD.mock.simulateHost(peer, { auth: 'pin' }), STUDY);
    await settings(p);
    assert.equal(await p.locator('#default-inbound-policy [aria-pressed=true]').getAttribute('data-v'), 'allowAll');
    assert.equal(await warning.count(), 0);
    await setDefault(p, 'alwaysApprove');
    await toast(p, '기본 수신 정책을 바꾸고 현재 연결을 끊었습니다');
    assert.equal(await defaultPolicy(p), 'alwaysApprove');
    assert.equal(await live(p), null);
    assert.deepEqual(await held(), ['g2']);
    assert.equal(await warning.count(), 0);
    // A session accepted in the approval window may stay, but not under the allowlist.
    await p.evaluate(peer => TD.mock.simulateHost(peer, { auth: 'approval' }), STUDY);
    await setDefault(p, 'allowAll');
    await setDefault(p, 'alwaysApprove');
    assert.equal((await live(p)).peerId, STUDY);
    await setDefault(p, 'allowlistOnly');
    assert.equal(await live(p), null);
    assert.equal(await warning.count(), 0, 'one PC is trusted');
    assert.equal(await p.evaluate(() => TD.mock.simulateApproval()), null, 'an untrusted PC cannot even ask');

    // Taking trust away blocks the PC at once. Its session and grant go, and the warning appears.
    await p.evaluate(peer => TD.mock.simulateHost(peer, { auth: 'pin' }), PARENTS);
    await setPolicy(p, PARENTS, 'default');
    await toast(p, 'PARENTS-PC의 접속을 기본 설정으로 되돌리고 현재 연결을 끊었습니다');
    assert.equal(await live(p), null);
    assert.deepEqual(await held(), []);
    await warning.waitFor();
    assert.equal(await warning.innerText(), '신뢰한 PC가 없어 들어오는 원격 연결이 모두 차단됩니다. 아래에서 PC를 하나 이상 신뢰로 바꾸세요.');
    await shot(p, 'allowlist-empty');
    // Only `trusted` lets a PC in. `alwaysApprove` does not, and its row says so.
    await setPolicy(p, STUDY, 'alwaysApprove');
    assert.match(await p.locator('[data-row="peer-' + STUDY + '"] .lbl-sub').innerText(), /선택 기기만 허용 중이라 차단됩니다/);
    assert.equal(await warning.count(), 1);
    assert.equal(await p.evaluate(() => TD.mock.simulateApproval()), null);
    await setPolicy(p, STUDY, 'trusted');
    await warning.waitFor({ state: 'detached' });
    await p.evaluate(() => { TD.mock.simulateApproval(); });
    assert.equal((await snapshot(p)).pendingApprovals.length, 1);
    // A request that is already waiting is withdrawn together with the trust.
    await p.locator('.dlg.approval').waitFor();
    await p.evaluate(peer => TD.ipc.setPeerInboundPolicy(peer, 'default'), STUDY);
    assert.deepEqual((await snapshot(p)).pendingApprovals, []);

    // The choice survives a reload, also when no PC has a rule.
    await p.reload();
    await ready(p);
    assert.deepEqual([await defaultPolicy(p), await rules(p)], ['allowlistOnly', {}]);
    await settings(p);
    await warning.waitFor();
    await setDefault(p, 'allowAll');
    await warning.waitFor({ state: 'detached' });
    assert.deepEqual(await p.evaluate(() => TD.mock.accessCalls), [{ cmd: 'set_default_inbound_policy', policy: 'allowAll' }]);
    await p.keyboard.press('Escape');
    // Trusted and locked share one badge, and the menu clears the trust again.
    await pick(p, PARENTS, 'ctx-trust');
    await pick(p, PARENTS, 'ctx-lock');
    await waitBadge(p, PARENTS, '신뢰 · 잠금');
    await pick(p, PARENTS, 'ctx-lock');
    await pick(p, PARENTS, 'ctx-default');
    await waitBadge(p, PARENTS, '');
    assert.deepEqual(await rules(p), {});
  });
};

/* Saving fails: nothing pretends to have changed. */
async function failures(browser) {
  await scenario(launcher(browser, { query: '&rulefail=1&rules=' + OFFICE + ':blocked' }), async p => {
    await pick(p, PARENTS, 'ctx-block');
    await toast(p, 'PC별 접근 규칙을 저장하지 못했습니다 · 잠시 후 다시 시도하세요');
    assert.equal(await chip(p, PARENTS).count(), 0);
    await settings(p);
    const key = 'peer-' + OFFICE;
    await policyOf(p, OFFICE).selectOption('trusted');
    await p.locator('[data-row="' + key + '"] + .kv-err').waitFor();
    assert.equal(await p.locator('[data-row="' + key + '"]').count(), 1);
    assert.equal(await policyOf(p, OFFICE).inputValue(), 'blocked');
    await waitBadge(p, OFFICE, '수신 차단');
    await p.locator('#default-inbound-policy [data-v=allowlistOnly]').click();
    await p.locator('[data-row=default-inbound] + .kv-err').waitFor();
    assert.equal(await p.locator('#default-inbound-policy [aria-pressed=true]').getAttribute('data-v'), 'allowAll');
    assert.equal(await p.locator('#no-trusted-warning').count(), 0);
  });
  await scenario(launcher(browser, { query: '&preffail=1' }), async p => {
    await pick(p, PARENTS, 'ctx-lock');
    await toast(p, '설정을 저장하지 못했습니다');
    assert.equal(await chip(p, PARENTS).count(), 0);
  });
  // A filter that was not saved must not stay on screen: it would be gone after a restart.
  await scenario(launcher(browser, { query: '&preffail=1' }), async p => {
    const shown = () => p.evaluate(() => ({ online: TD.launcherState().filter.onlineOnly, strip: !document.querySelector('#lf-strip').hidden,
      pcs: document.querySelectorAll('#list > .prow').length }));
    const before = await shown();
    assert.deepEqual([before.online, before.strip], [false, false]);
    await onlineOnly(p);
    await toast(p, '설정을 저장하지 못했습니다');
    assert.deepEqual(await shown(), before, 'the list and the filter button go back to the saved filter');
  });
  // An older save that fails late must not undo a newer change that was saved.
  await scenario(launcher(browser), async p => {
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      let first = true;
      TD.mock.invoke = (cmd, args) => {
        if (cmd !== 'update_ui_preferences' || !first) return invoke(cmd, args);
        first = false;
        return new Promise((_, reject) => { window.failFirst = () => reject('[td:prefs.failed] Settings could not be saved'); });
      };
    });
    await onlineOnly(p);
    await p.locator('.lf-chip-rm[data-rm=onlineOnly]').waitFor();
    await p.evaluate(() => document.querySelector('#lf-btn').click());
    await p.locator('#lf-anchor [role=switch]').nth(1).click();
    // Saves go one after another, so the newer one is sent when the older one has failed.
    await p.evaluate(() => failFirst());
    await toast(p, '설정을 저장하지 못했습니다');
    await until(p, async () => (await TD.ipc.getUiPreferences()).launcherFilter.excludeLocked === true);
    const filter = await p.evaluate(() => TD.launcherState().filter);
    assert.deepEqual([filter.onlineOnly, filter.excludeLocked], [true, true]);
  });
  // No answer from the service: rules are unknown, not absent.
  await scenario(launcher(browser, { query: '&rememberLegacy=1' }), async p => {
    await settings(p);
    const rows = await ruleRows(p);
    assert.equal(rows[0], 'rule-none|수신 규칙|사용 불가');
    assert(rows.length > 1, 'the connection lock works without the service');
    assert.equal(await p.locator('.peer-policy:enabled').count(), 0);
    assert.match(await p.locator('[data-row=default-inbound]').innerText(), /사용 불가/);
    assert.match(await p.locator('[data-row=remembered-none]').innerText(), /사용 불가/);
    assert.equal(await p.locator('#default-inbound-policy, .rule-empty').count(), 0);
  });
}

/* Trust is bound to the tailnet: a trusted PC that left it cannot connect, so the warning stays. */
const staleTrust = browser => scenario(launcher(browser, { query: '&inbound=allowlistOnly&rules=gone-peer:trusted' }), async p => {
  const warning = p.locator('#no-trusted-warning');
  await settings(p);
  assert.deepEqual(await rules(p), { 'gone-peer': 'trusted' });
  assert.equal(await warning.count(), 1, 'only a PC outside the tailnet is trusted');
  // An offline PC of this tailnet counts: it can connect once it is back.
  await setPolicy(p, NAS, 'trusted');
  await warning.waitFor({ state: 'detached' });
  await setPolicy(p, NAS, 'default');
  await warning.waitFor();
  // With the tailnet down no PC is known, so any trusted rule counts.
  await p.evaluate(async () => {
    const down = { ...(await TD.ipc.getAppState()).tailnet, running: false, peers: [] };
    TD.ipc.refreshPeers = async () => down;
  });
  await p.keyboard.press('Escape');
  await p.locator('#refresh').click();
  await p.locator('#notice').waitFor();
  await settings(p);
  assert.equal(await warning.count(), 0);
  // The same while the tab is open and the list was old before: only the last answer changes.
  const answer = (change) => p.evaluate(async (change) => {
    const { tailnet } = await TD.ipc.getAppState();
    TD.ipc.refreshPeers = async () => ({ ...tailnet, ...change });
    TD.$('#refresh').click();
  }, change);
  await answer({ stale: true });
  await warning.waitFor();
  await answer({ stale: true, running: false });
  await warning.waitFor({ state: 'detached' });
  await answer({ stale: true });
  await warning.waitFor();
  // A trusted PC comes into the tailnet.
  const trusted = await p.evaluate(async () => { const { peers } = (await TD.ipc.getAppState()).tailnet; return [...peers, { ...peers[0], peerId: 'gone-peer' }]; });
  await answer({ stale: true, peers: trusted });
  await warning.waitFor({ state: 'detached' });
});

/* ---------- Tailscale tags: the same scope for discovery and both directions ---------- */
const HOME = 'shrimp-home.ts.net';
const allowedTags = (...tags) => ({ network: HOME, dnsSuffix: HOME, tags, blockedTags: [], disabled: false });
const noTagLimit = { network: '', dnsSuffix: '', tags: [], blockedTags: [], disabled: false };
const tagCalls = p => p.evaluate(() => TD.mock.accessCalls.filter(c => c.cmd === 'set_peer_tag_policy').map(c => c.policy));
const savedTags = async p => (await snapshot(p)).deviceAccess.host.peerTagPolicy;
const displayed = p => p.locator('#list > .prow[data-peer]').evaluateAll(rows => rows.map(r => r.dataset.peer).sort());
const expectPeers = (p, ...ids) => becomes(() => displayed(p), ids.sort(), 'launcher peer IDs');
const tagInput = p => p.locator('#peer-tag-allow');
const tagPreview = p => p.locator('#peer-tag-preview');
const tagToggle = p => p.locator('#peer-tag-toggle');
const tagRow = (p, tag) => p.locator(`.peer-tag-row[data-tag="${tag}"]`);
const tagEnabled = (p, tag) => tagRow(p, tag).locator('.peer-tag-enabled[role=switch]');
const tagMode = (p, tag, mode) => tagRow(p, tag).locator(`.peer-tag-mode button[data-v=${mode}]`);
const tagDevices = policy => ({ host: { enabled: false, devices: [], peerTagPolicy: policy }, remembered: [] });
const mixedTags = { ...allowedTags('tag:dev'), blockedTags: ['tag:office'] };
const tagShot = async (p, name) => {
  if (!shots) return;
  await clearToasts(p);
  await p.mouse.move(5, 5);
  await tagInput(p).scrollIntoViewIfNeeded();
  await shot(p, name);
};
const tagEditorReady = p => p.locator('#peer-tag-access:not([aria-busy]) #peer-tag-allow:enabled').waitFor();
const expectQuietTagEditor = async p => {
  assert.equal(await p.locator('[aria-modal=true]').count(), 1, 'only the settings sheet is open');
  assert.deepEqual(await toasts(p), [], 'tag changes do not announce a result');
};
const expectRegistry = async (p, policy) => {
  await tagEditorReady(p);
  assert.deepEqual(await savedTags(p), policy);
  const rows = await p.locator('.peer-tag-row').evaluateAll(list => Object.fromEntries(list.map(el => [
    el.dataset.tag, [el.querySelector('.peer-tag-enabled[role=switch]')?.getAttribute('aria-checked'),
      ...Array.from(el.querySelectorAll('.peer-tag-mode [aria-pressed=true]'), button => button.dataset.v)],
  ])));
  const expected = {};
  for (const [mode, tags] of [['allow', policy.tags], ['deny', policy.blockedTags]]) {
    for (const tag of tags) expected[tag] = [String(!policy.inactiveTags?.includes(tag)), mode];
  }
  assert.deepEqual(rows, expected, 'each saved name keeps its own switch and exactly one mode');
  assert.equal(await tagToggle(p).getAttribute('aria-checked'), String(!!Object.keys(expected).length && !policy.disabled));
};
const addTag = async (p, text) => {
  await tagInput(p).fill(text);
  await p.locator('#add-peer-tag').click();
  await tagEditorReady(p);
  assert.equal(await tagInput(p).inputValue(), '');
};
const removeLastTag = async p => {
  await p.locator('.peer-tag-row .peer-tag-del').click();
  await tagEditorReady(p);
  await p.locator('.peer-tag-row').waitFor({ state: 'detached' });
};
const clearTags = async p => {
  await removeLastTag(p);
  assert.deepEqual(await savedTags(p), noTagLimit);
};
const deniedByTag = async (p, peerId, why = 'Peer tag not allowed') => {
  assert.equal(await p.evaluate(id => TD.ipc.connectPeer({ peerId: id, mode: 'hostApprovalPopup' }).catch(String), peerId), why);
  assert.equal(await p.evaluate(id => TD.mock.simulateHost(id, { auth: 'remembered' }), peerId), null);
};
const tagEmpty = async (p, title) => {
  await p.locator('#empty-title').waitFor();
  await becomes(() => p.locator('#empty-title').innerText(), title);
  assert.equal(await p.locator('#empty-steps').isVisible(), false, 'the first-run guide is not a tag error');
  assert.deepEqual(await displayed(p), []);
};

const peerTagAccess = browser => scenario(launcher(browser, {
  query: '&locked=' + [NAS, 'gone-peer'] + '&rules=' + [STUDY + ':blocked', PARENTS + ':trusted'],
  devices: {
    host: { enabled: true, devices: [] },
    remembered: [{ id: 'old', peerId: PARENTS, peerName: 'PARENTS-PC', viewOnly: false, expiresAtUnix: Math.floor(Date.now() / 1000) + 3600 }],
  },
}), async p => {
  const initial = await snapshot(p);
  assert.equal(initial.deviceAccess.host.peerTagPolicySupported, true);
  assert.deepEqual(initial.deviceAccess.host.peerTagPolicy, noTagLimit);
  assert.deepEqual(new Set(initial.tailnet.tagGroups), new Set([
    { tags: ['tag:dev', 'tag:office'], count: 1 }, { tags: ['tag:dev'], count: 1 }, { tags: ['tag:office-west'], count: 1 },
  ]), 'the preview gets anonymous tag sets, not PC names or IDs');
  await expectPeers(p, OFFICE, STUDY, HTPC, PARENTS, NAS);
  await pick(p, PARENTS, 'ctx-pin');
  await row(p, PARENTS).locator('.pin-mark').waitFor();
  await clearToasts(p);
  await settings(p);
  assert.equal(await tagToggle(p).isDisabled(), true);
  assert.equal(await tagInput(p).inputValue(), '');
  assert.equal(await tagInput(p).getAttribute('placeholder'), null, 'do not suggest a tag on an unconfigured tailnet');
  assert.equal(await p.locator('#peer-tag-status').innerText(), '비활성');
  const heightBefore = (await p.locator('#peer-tag-access').boundingBox()).height;
  for (const invalid of ['tag:*', 'tag:office*', 'tag:1dev', 'tag:ok, tag:dev', 'office dev', 'bad_name', 'tag:' + 'x'.repeat(64)]) {
    await tagInput(p).fill(invalid);
    assert.equal(await tagInput(p).getAttribute('aria-invalid'), 'true', invalid);
    assert.equal(await p.locator('#add-peer-tag').isDisabled(), true, invalid);
  }
  assert.equal((await p.locator('#peer-tag-access').boundingBox()).height, heightBefore, 'typing never shifts card height');
  await tagInput(p).fill(' TAG:DEV ');
  assert.deepEqual(await tagCalls(p), []);
  await shot(p, 'tags-preview');
  await tagInput(p).press('Enter');
  await expectPeers(p, OFFICE, STUDY);
  await expectRegistry(p, allowedTags('tag:dev'));
  await tagInput(p).fill('Dev');
  assert.equal(await tagInput(p).getAttribute('aria-invalid'), 'true');
  assert.equal(await p.locator('#add-peer-tag').isDisabled(), true);
  await addTag(p, 'Office');
  assert.equal(await p.locator('#peer-tag-status').innerText(), '활성');
  assert.equal(await tagToggle(p).getAttribute('aria-checked'), 'true');
  assert.equal(await tagPreview(p).innerText(), '일치하는 PC: 2대', 'two tags on one PC count only once');
  const policy = allowedTags('tag:dev', 'tag:office');
  assert.deepEqual(await tagCalls(p), [allowedTags('tag:dev'), policy], 'one registration per save');
  await expectRegistry(p, policy);
  for (const control of [tagEnabled(p, 'tag:office'), tagMode(p, 'tag:office', 'allow'),
    tagMode(p, 'tag:office', 'deny'), tagRow(p, 'tag:office').locator('.peer-tag-del')]) {
    assert.ok(await control.getAttribute('data-tip'));
  }
  // Deny beats allow on intersection peer (OFFICE carries both tag:dev and tag:office).
  await tagMode(p, 'tag:office', 'deny').click();
  await expectPeers(p, STUDY);
  assert.equal(await tagPreview(p).innerText(), '일치하는 PC: 1대');
  await expectRegistry(p, mixedTags);
  await deniedByTag(p, OFFICE);
  // Toggle switch OFF pauses restriction while preserving all registered tags.
  await tagToggle(p).click();
  await expectPeers(p, OFFICE, STUDY, HTPC, PARENTS, NAS);
  await expectRegistry(p, { ...mixedTags, disabled: true });
  await expectQuietTagEditor(p);
  assert.equal(await p.locator('#peer-tag-status').innerText(), '일시 중지');
  // Re-enable switch restores restriction immediately without re-adding tags.
  await tagToggle(p).click();
  await expectPeers(p, STUDY);
  assert.equal(await p.locator('#peer-tag-status').innerText(), '활성');
  // Switch tag:office back to allow to verify allow-both behavior & rest of flow.
  await tagMode(p, 'tag:office', 'allow').click();
  await expectPeers(p, OFFICE, STUDY);
  const current = await snapshot(p);
  assert.deepEqual(current.tailnet.peers.map(x => x.peerId), [OFFICE, STUDY]);
  assert.deepEqual(current.tailnet.tagGroups, initial.tailnet.tagGroups, 'a different tag can still be previewed');
  assert.deepEqual(current.deviceAccess.remembered, []);
  assert.deepEqual(await ruleRows(p), ['peer-' + STUDY + '|STUDY-LAPTOP|수신 차단', 'peer-' + OFFICE + '|OFFICE-DESKTOP']);
  assert.equal(await p.locator('#local-remembered-list [data-row=forget-old]').count(), 0);
  await tagInput(p).fill('   ');
  assert.equal(await p.locator('#add-peer-tag').isDisabled(), true);
  await tagInput(p).press('Enter');
  assert.deepEqual(await savedTags(p), policy, 'blank input is never a clear request');
  await expectQuietTagEditor(p);
  await p.keyboard.press('Escape');
  await waitBadge(p, STUDY, '수신 차단');
  assert.equal(await p.evaluate(() => TD.mock.simulateApproval()), null, 'a matching tag never overrides a block');
  assert.match(await p.evaluate(id => TD.ipc.connectPeer({ peerId: id, mode: 'hostApprovalPopup' }).catch(String), STUDY), /auth\.pinRequired/);
  await deniedByTag(p, PARENTS); // trusted, pinned, remembered, but only a prefix matches
  await deniedByTag(p, HTPC); // online but tagless
  await p.locator('#q').fill('parents');
  await tagEmpty(p, '검색 결과 없음');
  await p.locator('#q').fill('');
  await p.keyboard.press('Control+K');
  await p.locator('.pal-it', { hasText: 'OFFICE-DESKTOP' }).waitFor();
  await p.keyboard.type('parents');
  assert.equal(await p.locator('.pal-it', { hasText: 'PARENTS-PC' }).count(), 0);
  await p.keyboard.press('Escape');
  await row(p, OFFICE).locator('.cell-name').dblclick();
  await p.locator('.dlg.connect').waitFor();
  await p.keyboard.press('Escape');
  await p.reload();
  await ready(p);
  await expectPeers(p, OFFICE, STUDY);
  await shot(p, 'tags-restricted');
  await pick(p, OFFICE, 'ctx-lock');
  await waitBadge(p, OFFICE, '연결 잠금');
  assert.match(await p.evaluate(id => TD.ipc.connectPeer({ peerId: id }).catch(String), OFFICE), /peer\.outboundLocked/);
  await pick(p, OFFICE, 'ctx-lock');
  await waitBadge(p, OFFICE, '');
  await clearToasts(p);
  await settings(p);
  await tagRow(p, 'tag:dev').locator('.peer-tag-del').click();
  await expectPeers(p, OFFICE);
  await expectRegistry(p, allowedTags('tag:office'));
  await clearTags(p);
  await expectQuietTagEditor(p);
  await expectPeers(p, OFFICE, STUDY, HTPC, PARENTS, NAS);
  await row(p, PARENTS).locator('.pin-mark').waitFor();
  assert.deepEqual((await snapshot(p)).deviceAccess.remembered, initial.deviceAccess.remembered);
  assert.deepEqual(await locked(p), initial.uiPreferences.lockedPeerIds);
  assert.deepEqual(await rules(p), { [STUDY]: 'blocked', [PARENTS]: 'trusted' });
  assert.deepEqual(await tagCalls(p), [allowedTags('tag:office'), noTagLimit], 'each deletion saved once after reload');
});

// A block is registered as a block, never as a temporary allow. Turning off
// individual rules and pausing the master are two independent saved choices.
const peerTagSwitches = browser => scenario(launcher(browser, { theme: 'light' }), async p => {
  const dev = tagEnabled(p, 'tag:dev'), office = tagEnabled(p, 'tag:office');
  const blocked = { ...allowedTags(), blockedTags: ['tag:office'] };
  const denyOnly = { ...mixedTags, inactiveTags: ['tag:dev'] };
  const inactive = { ...mixedTags, inactiveTags: ['tag:dev', 'tag:office'] };
  const reopen = async () => {
    await p.reload();
    await ready(p);
    await settings(p);
  };
  await settings(p);
  await p.locator('.peer-tag-add-mode [data-v=deny]').click();
  await addTag(p, 'office');
  await expectRegistry(p, blocked);
  assert.deepEqual(await tagCalls(p), [blocked]);
  assert.equal(await p.locator('.peer-tag-add-mode [data-v=allow]').getAttribute('aria-pressed'), 'true');
  await expectPeers(p, STUDY, PARENTS, HTPC);
  await addTag(p, 'dev');
  await expectRegistry(p, mixedTags);
  await expectPeers(p, STUDY);
  await tagShot(p, 'tags-allow-and-block');

  await dev.press('Space');
  await expectRegistry(p, denyOnly);
  assert.deepEqual(await tagCalls(p), [blocked, mixedTags, denyOnly]);
  await expectQuietTagEditor(p);
  await expectPeers(p, STUDY, PARENTS, HTPC);
  assert.equal(await tagPreview(p).innerText(), '일치하는 PC: 3대', 'block-only counts confirmed untagged PCs, not expired keys');
  await deniedByTag(p, OFFICE);
  await tagShot(p, 'tags-block-only');

  await office.click();
  await expectRegistry(p, inactive);
  assert.deepEqual(await tagCalls(p), [blocked, mixedTags, denyOnly, inactive]);
  await expectQuietTagEditor(p);
  await expectPeers(p, OFFICE, STUDY, PARENTS, HTPC, NAS);
  await reopen();
  await expectRegistry(p, inactive);
  assert.equal(await p.locator('#peer-tag-status').innerText(), '활성 태그 없음');
  assert.equal(await tagPreview(p).innerText(), '태그 제한 없음 · 전체 5대', 'an inactive filter counts the same PCs as the list');
  await tagShot(p, 'tags-all-inactive');
  await tagMode(p, 'tag:office', 'allow').click();
  await expectRegistry(p, { ...allowedTags('tag:dev', 'tag:office'), inactiveTags: inactive.inactiveTags });
  await tagMode(p, 'tag:office', 'deny').click();
  await expectRegistry(p, inactive);
  await office.click();
  await expectRegistry(p, denyOnly);
  await expectPeers(p, STUDY, PARENTS, HTPC);

  await tagToggle(p).click();
  await expectRegistry(p, { ...denyOnly, disabled: true });
  await expectQuietTagEditor(p);
  await reopen();
  await expectRegistry(p, { ...denyOnly, disabled: true });
  await expectPeers(p, OFFICE, STUDY, PARENTS, HTPC, NAS);
  assert.equal(await p.locator('#peer-tag-status').innerText(), '일시 중지');
  await tagShot(p, 'tags-master-paused');
  await dev.click();
  await expectRegistry(p, { ...mixedTags, disabled: true });
  await office.click();
  await expectRegistry(p, { ...mixedTags, disabled: true, inactiveTags: ['tag:office'] });
  await expectPeers(p, OFFICE, STUDY, PARENTS, HTPC, NAS);
  await tagToggle(p).click();
  await expectRegistry(p, { ...mixedTags, inactiveTags: ['tag:office'] });
  await expectPeers(p, OFFICE, STUDY);
  await office.click();
  await expectRegistry(p, mixedTags); // no empty inactiveTags field on the wire
  await expectPeers(p, STUDY);

  await tagRow(p, 'tag:dev').locator('.peer-tag-del').click();
  await expectRegistry(p, blocked);
  await expectPeers(p, STUDY, PARENTS, HTPC);
  await tagMode(p, 'tag:office', 'allow').click();
  await expectRegistry(p, allowedTags('tag:office'));
  await expectPeers(p, OFFICE);
  await tagMode(p, 'tag:office', 'deny').click();
  await expectRegistry(p, blocked);
  await expectQuietTagEditor(p);
  await clearTags(p);
  await expectQuietTagEditor(p);
  await expectPeers(p, OFFICE, STUDY, PARENTS, HTPC, NAS);
});

async function peerTagDirectSaves(browser) {
  const tags = Array.from({ length: 7 }, (_, i) => 'tag:t' + i);
  // The same peers stay visible while the seven switches are saved independently.
  const policy = allowedTags('tag:dev', ...tags);
  await scenario(launcher(browser, { query: '&adminhost=1', devices: tagDevices(policy) }), async p => {
    await settings(p);
    assert.equal((await snapshot(p)).host.optionsNeedConfirmation, true);
    await expectRegistry(p, policy);
    assert.equal(await p.locator('#peer-tag-access').getByRole('button', { name: /적용|저장/ }).count(), 0);
    await p.evaluate(() => {
      // Count sends before the mock can discard duplicate writes.
      const invoke = TD.mock.invoke;
      window.tagSaves = 0;
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'set_peer_tag_policy') window.tagSaves++;
        return invoke(cmd, args);
      };
    });
    for (const [i, tag] of tags.entries()) {
      await tagEnabled(p, tag).click();
      await expectRegistry(p, { ...policy, inactiveTags: tags.slice(0, i + 1) });
      await expectQuietTagEditor(p);
      assert.equal(await p.evaluate(() => window.tagSaves), i + 1, tag);
    }
    assert.equal(await p.evaluate(() => TD.mock.uacAsked || 0), 0);
    await p.reload();
    await ready(p);
    await settings(p);
    await expectRegistry(p, { ...policy, inactiveTags: tags });
  });
}

const peerTagRefusal = browser => scenario(launcher(browser, { devices: tagDevices(allowedTags('tag:dev')) }), async p => {
  await settings(p);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd !== 'set_peer_tag_policy') return invoke(cmd, args);
      TD.mock.invoke = invoke;
      return Promise.reject('Peer tag policy unavailable');
    };
  });
  await tagEnabled(p, 'tag:dev').click();
  const error = p.locator('#peer-tag-access .kv-err');
  await error.locator('button:enabled').waitFor();
  assert.match(await error.innerText(), /태그 제한 설정을 확인할 수 없습니다/);
  await expectRegistry(p, allowedTags('tag:dev'));
  await expectPeers(p, OFFICE, STUDY);
  assert.deepEqual(await tagCalls(p), []);
  await expectQuietTagEditor(p);
  await tagShot(p, 'tags-save-refused');
  await error.locator('button').click();
  const retried = { ...allowedTags('tag:dev'), inactiveTags: ['tag:dev'] };
  await expectRegistry(p, retried);
  assert.deepEqual(await tagCalls(p), [retried], 'retry saves the refused change once');
  await expectPeers(p, OFFICE, STUDY, PARENTS, HTPC, NAS);
  assert.equal(await error.count(), 0);
  await expectQuietTagEditor(p);
});

// Closing the sheet cannot discard a pending save's failure or carry its retry into another sheet.
async function peerTagLateFailure(browser) {
  const original = allowedTags('tag:dev');
  for (const reopenFirst of [false, true]) {
    await scenario(launcher(browser, { query: '&adminhost=1', devices: tagDevices(original) }), async p => {
      const warning = p.locator('#settings-btn.warn[data-tip*="태그"]');
      const deviceWarning = p.locator('#tab-devices .nav-warn');
      const error = p.locator('#peer-tag-access .kv-err');
      const dialogs = [];
      p.on('dialog', async d => { dialogs.push(d.message()); await d.dismiss(); });
      await settings(p);
      await expectRegistry(p, original);
      await p.evaluate(() => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = (cmd, args) => {
          if (cmd !== 'set_peer_tag_policy') return invoke(cmd, args);
          TD.mock.invoke = invoke;
          return new Promise((_, reject) => { window.refuseTagSave = () => reject('Peer tag policy unavailable'); });
        };
      });
      await tagEnabled(p, 'tag:dev').click();
      await p.waitForFunction(() => typeof window.refuseTagSave === 'function');
      await expectQuietTagEditor(p);
      await p.keyboard.press('Escape');
      await p.locator('[aria-modal=true]').waitFor({ state: 'detached' });
      assert.equal(await warning.count(), 0, 'a pending save is not a failure');
      if (reopenFirst) await settings(p);
      await p.evaluate(() => window.refuseTagSave());
      if (!reopenFirst) {
        await warning.waitFor();
        assert.equal(await p.locator('[aria-modal=true]').count(), 0, 'a late failure must not open a dialog');
        assert.deepEqual(await toasts(p), []);
        await settings(p);
      }
      await error.waitFor();
      await deviceWarning.waitFor();
      assert.match(await error.innerText(), /태그 제한 설정을 확인할 수 없습니다/);
      assert.equal(await error.locator('button').count(), 0, 'no retry from the dismissed sheet');
      await expectRegistry(p, original);
      await expectPeers(p, OFFICE, STUDY);
      assert.deepEqual(await tagCalls(p), []);
      await expectQuietTagEditor(p);

      const updated = allowedTags('tag:dev', 'tag:office');
      await addTag(p, 'office');
      await expectRegistry(p, updated);
      assert.deepEqual(await tagCalls(p), [updated], 'only the new edit is saved');
      assert.equal(await error.count(), 0);
      assert.equal(await p.locator('#tab-devices[data-tip*="태그"] .nav-warn').isVisible(), false);
      await expectQuietTagEditor(p);
      await p.keyboard.press('Escape');
      await p.locator('[aria-modal=true]').waitFor({ state: 'detached' });
      assert.equal(await warning.count(), 0, 'the tag warning is cleared');
      await settings(p);
      await expectRegistry(p, updated);
      assert.equal(await error.count(), 0, 'reopening does not revive the old failure');
      assert.deepEqual(dialogs, []);
      assert.equal(await p.evaluate(() => TD.mock.uacAsked || 0), 0);
    });
  }
}

const peerTagRefresh = browser => scenario(launcher(browser, {
  devices: tagDevices(allowedTags('tag:dev')),
}), async p => {
  const refresh = async (patch, warning) => {
    if (warning) await clearToasts(p);
    if (patch) await p.evaluate(next => TD.mock.simulateTailnet(next), patch);
    await p.locator('#refresh').click();
    if (warning) {
      await tagEmpty(p, warning);
      await toast(p, warning);
      assert(!(await toasts(p)).includes('목록 갱신 · 0대'));
    }
  };
  const unchecked = '태그를 확인할 때까지 PC 목록을 숨깁니다';
  const changed = '현재 테일넷을 다시 확인하세요.';
  await expectPeers(p, OFFICE, STUDY);
  await openMenu(p, OFFICE);
  await menu(p).getByRole('menuitem', { name: '목록에서 숨기기' }).click();
  await expectPeers(p, STUDY);
  await p.evaluate(id => TD.mock.simulateHost(id), OFFICE);
  await p.locator('#host-live').waitFor();
  await refresh({ tagsByPeer: { [OFFICE]: ['tag:office'] } });
  await expectPeers(p, STUDY);
  await p.locator('#hidden-bar').waitFor({ state: 'hidden' });
  assert.equal(await live(p), null);
  await deniedByTag(p, OFFICE);
  await refresh({ stale: true });
  await tagEmpty(p, unchecked);
  assert.equal((await snapshot(p)).tailnet.tagGroups, undefined);
  await deniedByTag(p, STUDY);
  await settings(p);
  await tagInput(p).fill('tag:office');
  assert.equal(await p.locator('#add-peer-tag').isDisabled(), true);
  assert.equal(await tagToggle(p).isEnabled(), true);
  await p.keyboard.press('Escape');
  await shot(p, 'tags-stale');
  await refresh({ stale: false, tagDnsSuffix: 'elsewhere.ts.net' }, changed);
  await deniedByTag(p, STUDY);
  await p.locator('#empty-refresh').click();
  assert.equal(await tagInput(p).inputValue(), '', 'a same-name tailnet does not inherit the old tags');
  assert.equal(await tagRow(p, 'tag:dev').locator('.peer-tag-del').isDisabled(), true,
    'row delete must be disabled when saved rules belong to another tailnet');
  assert.equal(await p.locator('#clear-peer-tags').isEnabled(), true);
  await clearToasts(p);
  await tagInput(p).fill('tag:dev');
  // The source changed again without notifying the editor. The displayed scope must not be rebound.
  await p.evaluate(() => TD.mock.simulateTailnet({ tagDnsSuffix: 'moved.ts.net' }));
  await p.locator('#add-peer-tag').click();
  const error = p.locator('#peer-tag-access .kv-err');
  assert.equal(await error.locator('.grow').innerText(), changed);
  assert.equal(await error.locator('button:enabled').count(), 0, 'do not replay a save on another tailnet');
  assert.deepEqual(await tagCalls(p), []);
  await expectRegistry(p, allowedTags('tag:dev'));
  await expectQuietTagEditor(p);
  assert.equal(await tagEnabled(p, 'tag:dev').isDisabled(), true);
  await p.keyboard.press('Escape');
  await refresh({ tagDnsSuffix: null }, unchecked);
  await settings(p);
  await tagInput(p).fill('tag:office');
  assert.equal(await p.locator('#add-peer-tag').isDisabled(), true);
  await p.keyboard.press('Escape');
  await refresh({ tailnetName: 'other', tagDnsSuffix: HOME }, changed);
  await refresh({ tailnetName: HOME });
  await expectPeers(p, STUDY);
  const unavailable = '태그 제한 설정을 확인할 수 없습니다.';
  await refresh({ peerTagPolicyUnavailable: true }, unavailable);
  await deniedByTag(p, STUDY, 'Peer tag policy unavailable');
  await refresh(null, unavailable); // still unavailable
  await refresh({ peerTagPolicyUnavailable: false });
  await expectPeers(p, STUDY);
  // An external notification is still supported. An old, unfiltered list cannot undo a save.
  await p.evaluate(async id => {
    const { tailnet } = await TD.ipc.getAppState();
    const late = { ...tailnet, peers: [...tailnet.peers, { ...tailnet.peers[0], peerId: id, tags: ['tag:office'] }] };
    TD.mock.emit(TD.ipc.EVENTS.peersUpdated, late);
  }, OFFICE);
  await expectPeers(p, STUDY);
  assert.equal(await p.locator('#hidden-bar').isVisible(), false, 'a late event cannot bring back the hidden blocked PC');
  await clearToasts(p);
  await settings(p);
  // The launcher still has a fresh, restricted list. Only the clear's read-back gets through:
  // hold the host event sent by the save, and a second one arriving during that read-back.
  await p.evaluate(async () => {
    await TD.mock.simulateTailnet({ stale: true });
    const invoke = TD.mock.invoke;
    const held = new Promise(resolve => { window.releaseHostReads = () => { TD.mock.invoke = invoke; resolve(); }; });
    let saved = false;
    TD.mock.invoke = async (cmd, args) => {
      const reply = invoke(cmd, args);
      if (cmd === 'set_peer_tag_policy') {
        const result = await reply;
        saved = true;
        return result;
      }
      if (cmd !== 'get_app_state') return reply;
      if (!saved) { await held; return reply; }
      saved = false;
      const app = await reply;
      TD.mock.emit(TD.ipc.EVENTS.hostStateChanged, app.host);
      return app;
    };
  });
  try {
    await removeLastTag(p); // Observe completion in the editor, without issuing another held read.
    await expectQuietTagEditor(p);
    assert.deepEqual(await displayed(p), [STUDY, HTPC, PARENTS, NAS].sort(), 'the stale cache is complete when editing resumes');
    assert.equal(await p.locator('#hidden-toggle').innerText(), '숨긴 PC 1대 보기');
  } finally { await p.evaluate(() => releaseHostReads()); }
  await p.keyboard.press('Escape');
  await p.locator('#hidden-toggle').click();
  await row(p, OFFICE).and(p.locator('.is-hidden')).waitFor();
  const restored = await snapshot(p);
  assert.deepEqual(restored.deviceAccess.host.peerTagPolicy, noTagLimit);
  assert(restored.tailnet.stale);
  assert.deepEqual(restored.tailnet.peers.find(x => x.peerId === OFFICE).tags, ['tag:office'], 'the source was refreshed, not rolled back');
  await settings(p);
  // The account label is not necessarily its DNS suffix. The local PC never counts as a match.
  const status = patch => p.evaluate(async patch => {
    await TD.mock.simulateTailnet(patch);
    TD.mock.emit(TD.ipc.EVENTS.peersUpdated, (await TD.ipc.getAppState()).tailnet);
  }, patch);
  await status({ stale: false, tailnetName: 'Workshop', tagDnsSuffix: 'team.ts.net', selfPeerId: OFFICE,
    tagsByPeer: { [OFFICE]: ['tag:dev', 'tag:office'], [PARENTS]: ['tag:dev'] } });
  assert.deepEqual((await snapshot(p)).tailnet.tagGroups, [{ tags: ['tag:dev'], count: 2 }]);
  await tagInput(p).fill('tag:dev');
  await p.locator('#add-peer-tag').click();
  await expectPeers(p, STUDY, PARENTS);
  assert.equal(await tagPreview(p).innerText(), '일치하는 PC: 2대');
  assert.deepEqual(await savedTags(p), { network: 'Workshop', dnsSuffix: 'team.ts.net', tags: ['tag:dev'], blockedTags: [], disabled: false });
  await status({ stale: true });
  await tagEmpty(p, unchecked);
  await clearTags(p); // clearing locally is possible even without fresh membership evidence
});

const peerTagHidden = browser => scenario(launcher(browser), async p => {
  for (const id of [OFFICE, PARENTS]) {
    await openMenu(p, id);
    await menu(p).getByRole('menuitem', { name: '목록에서 숨기기' }).click();
    await row(p, id).waitFor({ state: 'detached' });
  }
  await settings(p);
  await addTag(p, 'tag:dev');
  await p.keyboard.press('Escape');
  await expectPeers(p, STUDY);
  assert.equal(await p.locator('#hidden-toggle').innerText(), '숨긴 PC 1대 보기');
  await p.locator('#hidden-toggle').click();
  await expectPeers(p, OFFICE, STUDY);
  await p.locator('#hidden-restore-all').click();
  await p.locator('#hidden-bar').waitFor({ state: 'hidden' });
  assert.deepEqual((await snapshot(p)).uiPreferences.hiddenPeerIds, [PARENTS]);
  await settings(p);
  await clearTags(p);
  await p.keyboard.press('Escape');
  await expectPeers(p, OFFICE, STUDY, HTPC, NAS);
  await p.locator('#hidden-toggle').click();
  await row(p, PARENTS).and(p.locator('.is-hidden')).waitFor();
});

async function peerTagNoMatch(browser) {
  for (const [language, preview, listTitle] of [
    ['ko', '일치하는 PC: 0대', '허용 태그와 일치하는 PC가 없습니다'],
    ['en', 'Matching PCs: 0', 'No PCs match these tags'],
    ['zh', '匹配的电脑：0 台', '没有电脑匹配允许的标签'],
    ['ja', '一致するPC: 0台', '許可したタグに一致するPCがありません'],
  ]) await scenario(launcher(browser, {
    language, width: 480, height: 520, theme: language === 'en' ? 'light' : 'dark',
  }), async p => {
    await settings(p);
    await tagInput(p).fill('tag:missing');
    await tagPreview(p).scrollIntoViewIfNeeded();
    await noOverflow(p, language + ' tag preview', ['#settings-panel', '#peer-tag-preview', '#add-peer-tag', '#peer-tag-toggle']);
    await shot(p, 'tags-zero-preview-' + language);
    await expectPeers(p, OFFICE, STUDY, HTPC, PARENTS, NAS);
    assert.deepEqual(await tagCalls(p), []);
    await p.locator('#add-peer-tag').click();
    await expectRegistry(p, allowedTags('tag:missing'));
    assert.deepEqual(await tagCalls(p), [allowedTags('tag:missing')]);
    await expectQuietTagEditor(p);
    assert.equal(await tagPreview(p).innerText(), preview);
    await tagPreview(p).scrollIntoViewIfNeeded();
    await noOverflow(p, language + ' zero matches', ['#peer-tag-preview', '#peer-tag-status']);
    await tagRow(p, 'tag:missing').scrollIntoViewIfNeeded();
    await noOverflow(p, language + ' registered tag', ['.peer-tag-row', '.peer-tag-enabled', '.peer-tag-mode', '.peer-tag-del']);
    await tagShot(p, 'tags-zero-active-' + language);
    await p.keyboard.press('Escape');
    await tagEmpty(p, listTitle);
    assert.deepEqual(await savedTags(p), allowedTags('tag:missing'));
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await noOverflow(p, language + ' no matches', ['#empty-title', '#empty-refresh']);
    await shot(p, 'tags-zero-list-' + language);
  });
}

async function peerTagCompatibility(browser) {
  for (const options of [{ query: '&tagLegacy=1' }, { devices: { host: { enabled: false, devices: [], peerTagPolicySupported: false }, remembered: [] } }]) {
    await scenario(launcher(browser, options), async p => {
      await expectPeers(p, OFFICE, STUDY, HTPC, PARENTS, NAS);
      await row(p, PARENTS).locator('.cell-name').dblclick();
      await p.locator('.dlg.connect').waitFor();
      await p.keyboard.press('Escape');
      await settings(p);
      assert.match(await p.locator('#peer-tag-access').innerText(), /태그 제한 확인 불가/);
      assert.equal(await p.locator('#peer-tag-allow, #add-peer-tag, #peer-tag-toggle, #clear-peer-tags').count(), 0);
      assert.equal(await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy).catch(String), allowedTags('tag:dev')), 'Peer tag policy unavailable');
      assert.deepEqual(await tagCalls(p), []);
    });
  }
}

// A tag lookup failure is not an empty set. An offline PC with verified tags
// remains discoverable but cannot be connected to until it comes back online.
const peerTagEvidence = browser => scenario(launcher(browser, { query: '&qaconnect=5' }), async p => {
  const block = { ...allowedTags(), blockedTags: ['tag:office'] };
  await p.evaluate(async ({ nas, htpc, policy }) => {
    const { peers } = (await TD.ipc.getAppState()).tailnet;
    Object.assign(peers.find(x => x.peerId === nas), { keyExpired: false, keyExpiryUnix: null, tags: ['tag:dev'] });
    await TD.mock.simulateTailnet({ peers, tagsByPeer: { [htpc]: null } });
    await TD.ipc.setPeerTagPolicy(policy);
  }, { nas: NAS, htpc: HTPC, policy: block });
  await expectPeers(p, STUDY, PARENTS, NAS);
  await deniedByTag(p, HTPC);
  await deniedByTag(p, OFFICE);
  assert.equal((await snapshot(p)).tailnet.untaggedPeerCount, 0);
  const update = patch => p.evaluate(async next => {
    await TD.mock.simulateTailnet(next);
    TD.mock.emit(TD.ipc.EVENTS.peersUpdated, (await TD.ipc.getAppState()).tailnet);
  }, patch);
  await update({ tagsByPeer: { [HTPC]: [] } });
  await expectPeers(p, STUDY, PARENTS, HTPC, NAS);
  assert.equal((await snapshot(p)).tailnet.untaggedPeerCount, 1);
  await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy), mixedTags);
  await expectPeers(p, STUDY, NAS);
  await row(p, NAS).and(p.locator('.off')).waitFor();
  assert.match(await p.evaluate(peerId => TD.ipc.connectPeer({ peerId, mode: 'hostApprovalPopup' }).catch(String), NAS), /offline/);
  await shot(p, 'tags-offline-match');

  // Only the inactive set changes, in another window. A full snapshot and a
  // late unfiltered event must both respect the newest active deny.
  const unblocked = { ...mixedTags, inactiveTags: ['tag:office'] };
  await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy), unblocked);
  await expectPeers(p, OFFICE, STUDY, NAS);
  const earlier = (await snapshot(p)).tailnet;
  await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy), mixedTags);
  await expectPeers(p, STUDY, NAS);
  await p.evaluate(tn => TD.mock.emit(TD.ipc.EVENTS.peersUpdated, tn), earlier);
  await expectPeers(p, STUDY, NAS);
  await p.evaluate(async () => {
    await TD.mock.simulateTailnet({ stale: true });
    TD.mock.emit(TD.ipc.EVENTS.hostStateChanged, (await TD.ipc.getAppState()).host);
  });
  await tagEmpty(p, '태그를 확인할 때까지 PC 목록을 숨깁니다');
  await deniedByTag(p, STUDY);
  const allOff = { ...mixedTags, inactiveTags: ['tag:dev', 'tag:office'] };
  await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy), allOff);
  await expectPeers(p, OFFICE, STUDY, PARENTS, HTPC, NAS);
  assert.equal(await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy).catch(String), mixedTags), 'Tailnet changed');
  assert.deepEqual(await savedTags(p), allOff);
  await update({ stale: false, tailnetName: 'Workshop', tagDnsSuffix: 'work.ts.net' });
  await settings(p);
  await tagInput(p).fill('office');
  assert.deepEqual(await savedTags(p), allOff);
  await shot(p, 'tags-replace-tailnet');
  await p.locator('#add-peer-tag').click();
  const replacement = { ...allowedTags('tag:office'), network: 'Workshop', dnsSuffix: 'work.ts.net' };
  await expectRegistry(p, replacement);
  await expectQuietTagEditor(p);
  await expectPeers(p, OFFICE);
  await update({ tailnetName: HOME, tagDnsSuffix: HOME });
  await p.locator('#clear-peer-tags').click();
  await expectRegistry(p, noTagLimit);
  await expectQuietTagEditor(p);
  assert.deepEqual((await tagCalls(p)).slice(-2), [replacement, noTagLimit]);
  await expectPeers(p, OFFICE, STUDY, PARENTS, HTPC, NAS);
});

// A tag match is not an access grant. Conversely, even a trusted PC with
// a saved sign-in cannot override a missing allow or an active block.
const peerTagRuleIntersection = browser => scenario(launcher(browser, {
  // Compact widths reduce concurrent rule chips to icons. Check both full labels here.
  width: 1140, height: 760, query: '&locked=' + OFFICE,
  devices: {
    host: {
      enabled: true, devices: [], defaultInboundPolicy: 'allowlistOnly',
      peerTagPolicy: { ...mixedTags, inactiveTags: ['tag:office'] },
      peerRules: [
        { network: HOME, peerId: OFFICE, policy: 'trusted', viewOnlyOnly: true },
        { network: HOME, peerId: STUDY, policy: 'blocked' },
        { network: HOME, peerId: PARENTS, policy: 'trusted' },
      ],
    },
    remembered: [{ id: 'family', peerId: PARENTS, peerName: 'PARENTS-PC', viewOnly: false, expiresAtUnix: Math.floor(Date.now() / 1000) + 3600 }],
  },
}), async p => {
  const initial = (await snapshot(p)).deviceAccess.host.peerRules;
  const protectedRules = async () => {
    const state = await snapshot(p);
    assert.deepEqual(state.uiPreferences.lockedPeerIds, [OFFICE]);
    assert.deepEqual(state.deviceAccess.host.peerRules, initial);
    assert.equal(state.deviceAccess.host.defaultInboundPolicy, 'allowlistOnly');
    assert.equal(await p.evaluate(() => TD.mock.simulateApproval()), null, 'the matching STUDY tag cannot bypass its inbound block');
    assert.equal(await p.evaluate(peerId => TD.mock.simulateHost(peerId, { auth: 'pin' }), STUDY), null);
  };
  const officeLimits = async () => {
    await waitBadge(p, OFFICE, '신뢰 · 잠금');
    const view = row(p, OFFICE).locator('.vo-chip');
    assert.ok(await chip(p, OFFICE).isVisible() && await view.isVisible());
    // Compact windows use two icons. Their tooltip must still distinguish all three restrictions.
    assert.match(await tip(p, OFFICE), /^신뢰 · .*태그.*인증.*\n보기 전용 · .*\n연결 잠금 · /);
    if (p.viewportSize().width > 1000) {
      assert.equal(await chip(p, OFFICE).innerText(), '신뢰 · 잠금');
      assert.equal(await view.innerText(), '보기 전용');
    }
    assert.match(await p.evaluate(peerId => TD.ipc.connectPeer({ peerId, mode: 'hostApprovalPopup' }).catch(String), OFFICE), /peer\.outboundLocked/);
    const id = await p.evaluate(peerId => TD.mock.simulateHost(peerId, { auth: 'pin', viewOnly: false }), OFFICE);
    assert.ok(id, 'the outbound lock does not block a trusted incoming PC');
    await p.locator('#host-live').waitFor();
    const session = await live(p);
    assert.equal(session.sessionId, id);
    assert.equal(session.peerId, OFFICE);
    assert.equal(session.viewOnly, true, 'trust cannot lift the view-only cap');
    await p.evaluate(peerId => TD.mock.simulateHost(peerId, { state: 'disconnected' }), OFFICE);
    await p.locator('#host-live').waitFor({ state: 'hidden' });
    assert.equal(await live(p), null);
  };
  const deviceRules = async () => {
    await settings(p);
    const rows = await ruleRows(p);
    assert.deepEqual(rows.filter(r => r.startsWith('peer-' + OFFICE + '|')), ['peer-' + OFFICE + '|OFFICE-DESKTOP|신뢰|보기 전용|연결 잠금']);
    assert.deepEqual(rows.filter(r => r.startsWith('peer-' + STUDY + '|')), ['peer-' + STUDY + '|STUDY-LAPTOP|수신 차단']);
    assert.equal(await policyOf(p, OFFICE).inputValue(), 'trusted');
    assert.equal(await policyOf(p, STUDY).inputValue(), 'blocked');
    assert.equal(await p.locator('#peer-viewonly-' + OFFICE).getAttribute('aria-pressed'), 'true');
    assert.equal(await p.locator('#peer-lock-' + OFFICE).getAttribute('aria-pressed'), 'true');
  };
  await expectPeers(p, OFFICE, STUDY);
  await waitBadge(p, STUDY, '수신 차단');
  await protectedRules();
  await officeLimits();
  await deniedByTag(p, PARENTS);
  assert.deepEqual((await snapshot(p)).deviceAccess.remembered, []);
  await deviceRules();
  await tagEnabled(p, 'tag:office').click();
  await expectRegistry(p, mixedTags);
  await expectPeers(p, STUDY);
  await protectedRules();
  await deniedByTag(p, OFFICE);
  await deniedByTag(p, PARENTS);
  await p.locator('#no-trusted-warning').waitFor();
  assert.match(await p.locator('#no-trusted-warning').innerText(), /태그와 신뢰 조건.*모든 수신 연결이 차단/);
  await tagShot(p, 'tags-crossed-rules');
  await p.setViewportSize({ width: 787, height: 506 });
  await tagInput(p).scrollIntoViewIfNeeded();
  await noOverflow(p, 'individual tag controls on a compact desktop',
    ['.peer-tag-controls', '.peer-tag-row', '.peer-tag-mode', '#default-inbound-policy']);
  await tagShot(p, 'tags-compact');

  await tagToggle(p).click();
  await expectRegistry(p, { ...mixedTags, disabled: true });
  // A visible switch tooltip would consume Escape before the settings sheet.
  await p.mouse.move(5, 5);
  await p.keyboard.press('Escape');
  await p.locator('#settings-panel').waitFor({ state: 'detached' });
  await expectPeers(p, OFFICE, STUDY, HTPC, PARENTS, NAS);
  await protectedRules();
  await officeLimits();
  await waitBadge(p, PARENTS, '신뢰');
  assert.equal((await snapshot(p)).deviceAccess.remembered[0].peerId, PARENTS);
  assert.equal(await p.evaluate(id => TD.mock.simulateHost(id), HTPC), null, 'pausing tags does not disable trusted-only mode');
  assert.ok(await p.evaluate(id => TD.mock.simulateHost(id, { auth: 'remembered' }), PARENTS));
  await p.evaluate(id => TD.mock.simulateHost(id, { state: 'disconnected' }), PARENTS);
  await p.locator('#host-live').waitFor({ state: 'hidden' });

  await deviceRules();
  assert.equal(await p.locator('#no-trusted-warning').count(), 0, 'trusted PCs count again when filtering pauses');
  if (shots) await clearToasts(p);
  await policyOf(p, OFFICE).scrollIntoViewIfNeeded();
  await noOverflow(p, 'combined trust, view-only and lock controls fit together',
    ['#peer-policy-' + OFFICE, '#peer-viewonly-' + OFFICE, '#peer-lock-' + OFFICE]);
  await shot(p, 'devices-compact');
  await tagToggle(p).click();
  await expectRegistry(p, mixedTags);
  await p.reload();
  await ready(p);
  await expectPeers(p, STUDY);
  await protectedRules();
  await deniedByTag(p, OFFICE);
  await deniedByTag(p, PARENTS);
  assert.deepEqual((await snapshot(p)).deviceAccess.remembered, []);
  await settings(p);
  await expectRegistry(p, mixedTags);
  assert.deepEqual(await ruleRows(p), ['peer-' + STUDY + '|STUDY-LAPTOP|수신 차단']);
});

const peerTagSession = browser => scenario(launcher(browser, {
  devices: tagDevices({ ...mixedTags, inactiveTags: ['tag:office'] }),
}), async p => {
  await expectPeers(p, OFFICE, STUDY);
  assert.ok(await p.evaluate(id => TD.mock.simulateHost(id), OFFICE));
  await p.locator('#host-live').waitFor();
  await clearToasts(p);
  await settings(p);
  await tagEnabled(p, 'tag:office').click();
  await expectRegistry(p, mixedTags);
  await p.locator('#host-live').waitFor({ state: 'hidden' });
  assert.equal(await live(p), null, 'activating a deny ends the excluded connection');
  await expectQuietTagEditor(p);
  await p.keyboard.press('Escape');
  await expectPeers(p, STUDY);
  const session = await p.evaluate(id => TD.mock.simulateHost(id), STUDY);
  assert.ok(session);
  const registry = { ...mixedTags, tags: ['tag:dev', 'tag:office-west'], inactiveTags: ['tag:office-west'] };
  await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy), registry); // it admits no new PCs
  for (const next of [
    { ...registry, inactiveTags: [] }, // activate another allow
    { ...registry, inactiveTags: ['tag:office-west', 'tag:dev'] }, // block-only
    { ...registry, inactiveTags: ['tag:office-west', 'tag:office'] }, // remove the deny
    { ...registry, disabled: true },
  ]) {
    assert.match(await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy).catch(String), next), /settings\.locked/);
    assert.deepEqual(await savedTags(p), registry);
    assert.equal((await live(p)).sessionId, session);
    await expectPeers(p, STUDY);
  }
  await p.evaluate(id => TD.mock.simulateHost(id, { state: 'reconnecting' }), STUDY);
  assert.match(await p.evaluate(policy => TD.ipc.setPeerTagPolicy(policy).catch(String), noTagLimit), /settings\.locked/);
  assert.deepEqual(await tagCalls(p), [mixedTags, registry]);
});

async function peerTagInvalid(browser) {
  const names = Array.from({ length: 31 }, (_, n) => 'tag:t' + n);
  const full = { ...allowedTags(...names), blockedTags: ['tag:office'], inactiveTags: names };
  await scenario(launcher(browser, { devices: tagDevices(full) }), async p => {
    await settings(p);
    await expectRegistry(p, full);
    await tagInput(p).fill('another');
    assert.equal(await tagInput(p).getAttribute('aria-invalid'), 'true');
    assert.equal(await p.locator('#add-peer-tag').isDisabled(), true);
    assert.match(await p.locator('#peer-tag-feedback').innerText(), /32/);
    await tagShot(p, 'tags-registration-limit');
    for (const policy of [
      { ...full, blockedTags: ['tag:office', 'tag:another'] },
      { ...mixedTags, inactiveTags: ['tag:dev', 'tag:dev'] }, { ...mixedTags, inactiveTags: ['tag:unknown'] },
      { ...mixedTags, inactiveTags: null }, { ...mixedTags, inactiveTags: 'tag:office' },
      { ...mixedTags, tags: ['tag:office'] }, { ...mixedTags, disabled: 'true' },
      { ...noTagLimit, inactiveTags: ['tag:dev'] }, { ...noTagLimit, disabled: true },
    ]) assert.equal(await p.evaluate(next => TD.ipc.setPeerTagPolicy(next).catch(String), policy), 'Invalid peer tag policy');
    assert.deepEqual(await tagCalls(p), []);
    await expectPeers(p, STUDY, PARENTS, HTPC);
  });
  const unavailable = '태그 제한 설정을 확인할 수 없습니다.';
  for (const options of [
    { query: '&tagLegacy=1', devices: tagDevices({ ...mixedTags, disabled: true }) },
    { devices: tagDevices({ ...mixedTags, inactiveTags: ['tag:unknown'], disabled: true }) },
    { devices: { host: { enabled: false, devices: [], peerTagPolicySupported: true }, remembered: [] } },
  ]) await scenario(launcher(browser, options), async p => {
    await tagEmpty(p, unavailable);
    await deniedByTag(p, STUDY, 'Peer tag policy unavailable');
    await settings(p);
    assert.equal(await p.locator('#peer-tag-access [role=switch]:enabled, #add-peer-tag:enabled').count(), 0);
    assert.deepEqual(await tagCalls(p), []);
  });
  // A malformed *reply* must fail closed even if the adapter did not raise
  // its unavailable flag. An unpaired list is never sufficient for recovery.
  await scenario(launcher(browser), async p => {
    for (const fault of ['missing', 'invalid']) {
      await p.evaluate(async fault => {
        const invoke = TD.mock.invoke;
        window.restoreTagRead = () => { TD.mock.invoke = invoke; };
        TD.mock.invoke = async (cmd, args) => {
          const app = await invoke(cmd, args);
          if (cmd === 'get_app_state') {
            const host = app.deviceAccess.host;
            if (fault === 'missing') delete host.peerTagPolicy;
            else host.peerTagPolicy.inactiveTags = ['tag:unregistered'];
          }
          return app;
        };
        TD.mock.emit(TD.ipc.EVENTS.hostStateChanged, (await invoke('get_app_state')).host);
      }, fault);
      await tagEmpty(p, unavailable);
      await p.evaluate(async () => {
        restoreTagRead();
        TD.mock.emit(TD.ipc.EVENTS.peersUpdated, (await TD.ipc.getAppState()).tailnet);
      });
      assert.deepEqual(await displayed(p), []);
      await p.locator('#refresh').click();
      await expectPeers(p, OFFICE, STUDY, HTPC, PARENTS, NAS);
    }
  });
}

const peerRuleNetworks = browser => scenario(launcher(browser, {
  devices: { host: { enabled: false, devices: [], peerRules: [
    { peerId: STUDY, policy: 'alwaysApprove' },
    { peerId: OFFICE, policy: 'blocked', network: HOME },
    { peerId: OFFICE, policy: 'trusted', network: 'other.ts.net', viewOnlyOnly: true },
    { peerId: PARENTS, policy: 'trusted', network: 'other.ts.net', viewOnlyOnly: true },
  ] }, remembered: [] },
}), async p => {
  await waitBadge(p, STUDY, '항상 승인');
  await waitBadge(p, OFFICE, '수신 차단');
  assert.equal(await chip(p, PARENTS).count(), 0);
  assert.equal(await p.locator('#list .vo-chip').count(), 0);
  assert.deepEqual(await checks(p, OFFICE), [false, false, false, true]);
  assert.equal(await p.evaluate(id => TD.mock.simulateHost(id), OFFICE), null);
  await settings(p);
  const selected = () => Promise.all([STUDY, OFFICE, PARENTS].map(id => policyOf(p, id).inputValue()));
  assert.deepEqual(await selected(), ['alwaysApprove', 'blocked', 'default']);
  assert.equal(await p.locator('#peer-rules .peer-vo-btn[aria-pressed=true]').count(), 0);
  await p.keyboard.press('Escape');
  await p.evaluate(() => TD.mock.simulateTailnet({ tailnetName: null }));
  await p.locator('#refresh').click();
  await chip(p, OFFICE).waitFor({ state: 'detached' });
  await waitBadge(p, STUDY, '항상 승인'); // only the legacy rule is unscoped
  assert.equal(await chip(p, PARENTS).count(), 0);
  assert.equal(await p.locator('#list .vo-chip').count(), 0);
  assert.deepEqual(await checks(p, OFFICE), [false, false, false, false]);
  await settings(p);
  assert.deepEqual(await selected(), ['alwaysApprove', 'default', 'default']);
  assert.equal(await p.locator('#peer-rules .peer-vo-btn[aria-pressed=true]').count(), 0);
  assert(await p.evaluate(id => TD.mock.simulateHost(id), OFFICE), 'the scoped block is not active without a matching network');
});

/* ---------- 8. Keyboard ---------- */
const keyboard = browser => scenario(launcher(browser), async p => {
  const focused = () => p.evaluate(() => document.activeElement.id || document.activeElement.dataset.peer || document.activeElement.textContent);
  await row(p, PARENTS).focus();
  await p.keyboard.press('Shift+F10');
  await menu(p).waitFor();
  assert.equal(await p.locator('#row-ctx [role="menuitemcheckbox"]').count(), 2);
  assert.equal(await p.locator('#row-ctx [role="menuitemradio"]').count(), 4);
  // Closed, the submenu says which rule is in use.
  assert.equal(await p.locator('#ctx-rules').isVisible(), false);
  assert.equal(await p.locator('#ctx-rule').innerText(), '수신 규칙\n기본 설정 사용');
  while (await focused() !== 'ctx-rule') await p.keyboard.press('ArrowDown');
  await p.keyboard.press('ArrowRight');
  assert.equal(await p.locator('#ctx-rule').getAttribute('aria-expanded'), 'true');
  assert.equal(await focused(), 'ctx-default', 'opens on the chosen rule');
  await p.keyboard.press('ArrowLeft');
  assert.deepEqual([await focused(), await p.locator('#ctx-rules').isVisible()], ['ctx-rule', false]);
  await p.keyboard.press('Enter');
  await p.keyboard.press('Home');
  for (const id of ['ctx-lock', 'ctx-default', 'ctx-trust', 'ctx-approve', 'ctx-block', 'ctx-viewonly']) {
    const item = p.locator('#' + id);
    assert.equal(await item.getAttribute('aria-checked'), String(id === 'ctx-default'));
    assert((await item.getAttribute('aria-label')).length > 0);
    assert((await p.locator('#' + await item.getAttribute('aria-describedby')).innerText()).length > 0);
  }
  const walked = [];
  const total = await p.locator('#row-ctx button').count();
  for (let i = 0; i < total; i++) { walked.push(await focused()); await p.keyboard.press('ArrowDown'); }
  assert.deepEqual(walked.filter(id => id.startsWith('ctx-')), ['ctx-lock', 'ctx-rule', 'ctx-default', 'ctx-trust', 'ctx-approve', 'ctx-block', 'ctx-viewonly', 'ctx-pin']);
  assert.equal(await focused(), walked[0], 'ArrowDown wraps around');
  await p.keyboard.press('End');
  assert.equal(await focused(), walked.at(-1));
  await p.keyboard.press('Home');
  assert.equal(await focused(), walked[0]);
  await p.keyboard.press('Escape');
  await menu(p).waitFor({ state: 'detached' });
  assert.equal(await focused(), PARENTS, 'Escape returns to the row');
  await p.keyboard.press('Shift+F10');
  while (await focused() !== 'ctx-lock') await p.keyboard.press('ArrowDown');
  await p.keyboard.press('Space');
  await waitBadge(p, PARENTS, '연결 잠금');
  assert.equal(await focused(), PARENTS, 'focus stays on the row after a change');
});

/* The menu fits a small window while the rules are closed, and says so when there is more below. */
const shortMenu = browser => scenario(launcher(browser, { width: 720, height: 440 }), async p => {
  const seen = () => menu(p).evaluate(el => ({ cut: el.scrollHeight > el.clientHeight + 2, cue: getComputedStyle(el.querySelector('.ctx-more')).visibility === 'visible', inside: el.getBoundingClientRect().bottom <= innerHeight }));
  await openMenu(p, PARENTS);
  assert.equal(await p.locator('#ctx-online-only').count(), 0, 'a filter of the whole list is not an action on one PC');
  assert.deepEqual(await seen(), { cut: false, cue: false, inside: true });
  await p.locator('#ctx-rule').click();
  await menu(p).evaluate(el => { el.scrollTop = 0; });
  await p.waitForFunction(() => document.querySelector('.ctx-more').classList.contains('is-on'));
  assert.deepEqual(await seen(), { cut: true, cue: true, inside: true });
  await shot(p, 'menu-cue-ko-dark-720');
  await menu(p).evaluate(el => { el.scrollTop = el.scrollHeight; });
  await p.waitForFunction(() => !document.querySelector('.ctx-more').classList.contains('is-on'));
  // Choosing the rule that is already in use changes nothing.
  await p.locator('#ctx-default').click();
  await menu(p).waitFor({ state: 'detached' });
  assert.deepEqual([await rules(p), await toasts(p)], [{}, []]);
});

/* A second click at the same place folds the rules again. It never changes a rule, wherever the menu had to open. */
async function secondClickChangesNothing(browser) {
  for (const [width, height] of [[720, 440], [960, 640]]) for (const wait of [0, 1000]) for (const start of ['closed', 'scrolled']) {
    await scenario(launcher(browser, { width, height }), async p => {
      const label = [width, wait, start].join(' ');
      // Enough PCs for a row at the bottom edge.
      await p.evaluate(async () => {
        const { tailnet } = await TD.ipc.getAppState();
        const extra = Array.from({ length: 12 }, (_, i) => ({ ...tailnet.peers[0], peerId: 'extra' + i, hostName: 'EXTRA-' + i }));
        TD.ipc.refreshPeers = async () => ({ ...tailnet, peers: [...extra, ...tailnet.peers.filter(x => x.online)] });
      });
      await p.locator('#refresh').click();
      await row(p, 'extra11').waitFor({ state: 'attached' });
      await p.evaluate(() => TD.mock.simulateHost());
      await p.waitForFunction(() => TD.launcherState().hostSession);
      const before = await live(p);
      await clearToasts(p);
      const peer = PARENTS;
      await row(p, peer).evaluate(el => el.scrollIntoView({ block: 'end' }));
      const edge = await row(p, peer).boundingBox();
      assert.ok(edge.y + edge.height > height - 60, label + ' row at the bottom edge');
      await openMenu(p, peer);
      const state = () => p.evaluate(() => { const r = TD.$('#row-ctx').getBoundingClientRect(); return { open: !TD.$('#ctx-rules').hidden, inside: r.top >= 5 && r.bottom <= innerHeight - 5, top: TD.$('#ctx-rule').getBoundingClientRect().top }; });
      if (start === 'scrolled') {
        // Opened with the keyboard and scrolled to the end: folding must not bring another entry under the pointer.
        await p.locator('#ctx-rule').press('Enter');
        await menu(p).evaluate(el => { el.scrollTop = TD.$('#ctx-rule').offsetTop - 10; });
      }
      const box = await p.locator('#ctx-rule').boundingBox();
      const x = box.x + box.width / 2, y = box.y + box.height / 2;
      const hit = () => p.evaluate(([x, y]) => document.elementFromPoint(x, y)?.closest('button')?.id, [x, y]);
      const open = (await state()).open;
      for (let i = 0; i < 4; i++) {
        assert.equal(await hit(), 'ctx-rule', label + ' click ' + i);
        if (wait || i > 1) {
          await p.mouse.click(x, y);
          await p.waitForTimeout(i ? 0 : wait);
        } else { await p.mouse.dblclick(x, y); i++; }
        await shot(p, 'second-click-' + label.replaceAll(' ', '-') + '-' + i);
        assert.equal(await menu(p).count(), 1, label);
        const now = await state();
        assert.deepEqual([now.open, now.inside], [i % 2 ? open : !open, true], label + ' click ' + i);
        assert.ok(Math.abs(now.top - box.y) < 1.5, label + ' moved by ' + (now.top - box.y));
      }
      assert.equal(await hit(), 'ctx-rule', label);
      assert.deepEqual([await rules(p), await locked(p), await toasts(p).then(list => list.filter(text => /수신|신뢰|승인|잠/.test(text)))], [{}, [], []], label);
      assert.equal((await live(p)).sessionId, before.sessionId, label);
      // Every rule can still be reached and chosen on purpose.
      if (!(await state()).open) await p.mouse.click(x, y);
      await p.locator('#ctx-block').click();
      await menu(p).waitFor({ state: 'detached' });
      await waitBadge(p, peer, '수신 차단');
      assert.deepEqual(await rules(p), { [peer]: 'blocked' });
      // The next menu is not limited by the size of this one.
      await openMenu(p, peer);
      assert.ok(await menu(p).evaluate(el => el.scrollHeight <= el.clientHeight + 2), label);
    });
  }
}

/* A row with an open connection at the bottom edge, and a connection to this PC: buttons that must not be hit by accident. */
async function busyLauncher(p) {
  await p.evaluate(async () => {
    const { tailnet } = await TD.ipc.getAppState();
    const extra = Array.from({ length: 12 }, (_, i) => ({ ...tailnet.peers[0], peerId: 'extra' + i, hostName: 'EXTRA-' + i }));
    TD.ipc.refreshPeers = async () => ({ ...tailnet, peers: [...extra, ...tailnet.peers.filter(x => x.online)] });
  });
  await p.locator('#refresh').click();
  await row(p, 'extra11').waitFor({ state: 'attached' });
  await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
  // The live badge can precede viewer startup. A late focus change or monitor update dismisses the menu.
  const [viewer] = await Promise.all([p.waitForEvent('popup'), p.locator('.connect .dlg-f .primary').click()]);
  await viewer.waitForFunction(() => window.TD?.viewerState?.().canInput);
  await p.bringToFront();
  await row(p, PARENTS).locator('.state.live').waitFor();
  await p.evaluate(() => TD.mock.simulateHost());
  await p.waitForFunction(() => TD.launcherState().hostSession);
  await clearToasts(p);
  await row(p, PARENTS).evaluate(el => el.scrollIntoView({ block: 'end' }));
  await drawn(p); // Deliver the list scroll before opening a menu that closes on outside scroll.
  await p.evaluate(() => {
    window.changes = [];
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => { if (!/^(get_|refresh_|ping_|list_)/.test(cmd)) changes.push(cmd); return invoke(cmd, args); };
  });
}
const changes = p => p.evaluate(() => window.changes.splice(0));
const tookPlace = (p, cmd) => p.waitForFunction(cmd => window.changes.includes(cmd), cmd);

/* Folding or opening the rules never moves their entry away from the pointer, sideways either. */
async function rulesStayUnderPointer(browser) {
  const wrong = [];
  for (const [width, height] of [[720, 440], [960, 640]]) for (const side of ['middle', 'right']) await scenario(launcher(browser, { width, height, query: '&qaconnect=30' }), async p => {
    await busyLauncher(p);
    for (const spot of ['arrow', 'label', 'centre']) for (const phase of ['opening', 'folding']) for (const wait of [0, 1000]) {
      const label = [width, side, spot, phase, wait ? 'two clicks' : 'double click'].join(' ');
      const line = await row(p, PARENTS).boundingBox();
      await p.mouse.click(side === 'right' ? line.x + line.width - 14 : line.x + line.width / 2, line.y + line.height / 2, { button: 'right' });
      await menu(p).waitFor();
      const rule = () => p.evaluate(() => { const r = TD.$('#ctx-rule')?.getBoundingClientRect(); return r && [r.left, r.right, r.top].map(Math.round).join(); });
      if (phase === 'folding') await p.locator('#ctx-rule').click();
      const box = await p.locator('#ctx-rule').boundingBox(), before = await rule();
      const x = spot === 'arrow' ? box.x + box.width - 5 : spot === 'label' ? box.x + 6 : box.x + box.width / 2, y = box.y + box.height / 2;
      if (wait) { await p.mouse.click(x, y); await p.waitForTimeout(wait); await p.mouse.click(x, y); } else await p.mouse.dblclick(x, y);
      await p.waitForTimeout(60);
      const after = await rule(), open = await p.evaluate(() => TD.$('#ctx-rules') && !TD.$('#ctx-rules').hidden);
      const ran = await changes(p), set = Object.keys(await rules(p)).length;
      if (after !== before || open !== (phase === 'folding') || ran.length || set) wrong.push(label + ': ' + [before, after, open, ran.join('+'), set].join(' | '));
      if (phase === 'opening' && spot === 'arrow' && !wait && after) {
        await p.locator('#ctx-rule').click();
        await shot(p, 'rules-' + width + '-' + side);
        if (!await p.evaluate(() => TD.$('#ctx-trust').getBoundingClientRect().bottom <= TD.$('.ctx-more').getBoundingClientRect().top + 1)) wrong.push(label + ': fewer than two rules can be read without scrolling');
      }
      if (await menu(p).count()) await p.keyboard.press('Escape');
      if (!await row(p, PARENTS).locator('.state.live').count()) throw new Error('The connection was ended. ' + wrong.join('\n'));
      await clearToasts(p);
    }
  });
  assert.deepEqual(wrong, []);
}

/* The press that closes the menu does nothing else. The next one works as always. */
async function closingPressEndsThere(browser) {
  const end = '[data-fk="' + PARENTS + ':disconnect"]';
  for (const kind of ['mouse', 'touch', 'pen']) {
    const p = await launcher(browser, { query: '&qaconnect=30' });
    const cdp = await p.context().newCDPSession(p);
    if (kind === 'touch') await cdp.send('Emulation.setTouchEmulationEnabled', { enabled: true });
    const centre = async selector => { await p.locator(selector).waitFor(); return p.locator(selector).evaluate(el => { const b = el.getBoundingClientRect(); return [b.x + b.width / 2, b.y + b.height / 2]; }); };
    const press = async (x, y) => {
      if (kind === 'mouse') return p.mouse.click(x, y);
      if (kind === 'touch') {
        await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [{ x, y }] });
        await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
      } else for (const type of ['mousePressed', 'mouseReleased']) await cdp.send('Input.dispatchMouseEvent', { type, x, y, button: 'left', clickCount: 1, pointerType: 'pen' });
      await p.waitForTimeout(80);
    };
    await scenario(p, async () => {
      await busyLauncher(p);
      await p.evaluate(() => { window.kinds = []; window.addEventListener('pointerdown', e => kinds.push(e.pointerType), true); });
      for (const target of [end, '#host-privacy-btn', '#host-disconnect-btn', '#settings-btn', '[data-fk="extra11:connect"]']) {
        await openMenu(p, 'extra10');
        // Not a place that the menu covers.
        const [x, y] = await centre(target);
        assert.equal(await p.evaluate(([x, y]) => !!document.elementFromPoint(x, y).closest('#row-ctx'), [x, y]), false);
        await press(x, y);
        await menu(p).waitFor({ state: 'detached' });
        assert.deepEqual([await changes(p), await p.locator('.dlg, #settings-panel').count()], [[], 0], kind + ' ' + target);
      }
      assert.deepEqual(await p.evaluate(() => [...new Set(kinds.slice(1))].filter(type => type !== 'mouse')), kind === 'mouse' ? [] : [kind]);
      // The next press works.
      await press(...await centre('#host-privacy-btn'));
      await tookPlace(p, 'set_host_privacy_paused');
      await press(...await centre(end));
      await tookPlace(p, 'disconnect_session');
    });
  }
  await scenario(launcher(browser, { query: '&qaconnect=30' }), async p => {
    await busyLauncher(p);
    const at = async selector => { const b = await p.locator(selector).boundingBox(); return [b.x + b.width / 2, b.y + b.height / 2]; };
    // A right click on another row opens the menu of that row, and nothing is left over for the next click.
    await openMenu(p, 'extra10');
    const other = await p.evaluate(() => [...document.querySelectorAll('#list > .prow .path')].find(el => {
      const b = el.getBoundingClientRect(), hit = document.elementFromPoint(b.x + b.width / 2, b.y + b.height / 2);
      return el.contains(hit) && el.closest('.prow').dataset.peer !== 'extra10';
    }).closest('.prow').dataset.peer); // one that the menu does not cover
    await p.mouse.click(...await at('#list > .prow[data-peer="' + other + '"] .path'), { button: 'right' });
    await p.waitForFunction(peer => document.querySelector('.prow[aria-expanded=true]')?.dataset.peer === peer, other);
    await p.keyboard.press('Escape');
    await p.mouse.click(...await at('#settings-btn'));
    await p.locator('#settings-panel').waitFor();
    await p.keyboard.press('Escape');
    await p.locator('#settings-panel').waitFor({ state: 'detached' });
    // A press that ends elsewhere has no click: the next click and the keyboard still work.
    for (const next of ['mouse', 'keyboard']) {
      await openMenu(p, 'extra10');
      await p.mouse.move(...await at('#settings-btn'));
      await p.mouse.down();
      await menu(p).waitFor({ state: 'detached' });
      await p.mouse.move(-20, -20);
      await p.mouse.up();
      if (next === 'mouse') await p.mouse.click(...await at('#settings-btn'));
      else { await p.locator('#settings-btn').focus(); await p.keyboard.press('Enter'); }
      await p.locator('#settings-panel').waitFor();
      await p.keyboard.press('Escape');
      await p.locator('#settings-panel').waitFor({ state: 'detached' });
    }
    // A double click on an entry that closes the menu does not reach what is behind it.
    assert.deepEqual(await changes(p), []);
    const line = await row(p, 'extra11').boundingBox();
    await p.mouse.click(line.x + line.width - 4, line.y + 4, { button: 'right' });
    const spot = await p.evaluate(() => {
      const box = TD.$('#row-ctx'), list = [...box.querySelectorAll('button')].filter(b => b.checkVisibility() && b.querySelector('.i-copy'));
      const r = list[0].getBoundingClientRect(), found = [];
      box.style.visibility = 'hidden';
      for (let x = r.left + 2; x < r.right; x += 4) for (let y = r.top + 2; y < r.bottom; y += 4) if (document.elementFromPoint(x, y)?.closest('.prow button')) found.push([x, y]);
      box.removeAttribute('style');
      return found[0];
    });
    assert.ok(spot, 'the copy entry lies over a button of a row');
    await p.mouse.dblclick(...spot);
    const ran = []; // `changes` empties its list
    await becomes(async () => { ran.push(...await changes(p)); return ran; }, ['copy_text']);
    await p.waitForTimeout(100); // nothing else follows
    assert.deepEqual([[...ran, ...await changes(p)], await p.locator('.dlg').count(), await menu(p).count()], [['copy_text'], 0, 0]); // the entry itself, once
  });
}

/* The filter popover is inside the window, whatever is left of the button. */
async function filterPopoverFits(browser) {
  for (const language of ['ko', 'ja']) for (const width of [360, 400, 440, 520, 720]) await scenario(launcher(browser, { language, width, height: 480 }), async p => {
    await p.locator('#lf-btn').click();
    const place = () => p.evaluate(() => { const r = TD.$('.lf-pop').getBoundingClientRect(), b = TD.$('#lf-btn').getBoundingClientRect(); return { inside: r.left >= 0 && r.right <= innerWidth, below: r.top >= b.bottom && r.top <= b.bottom + 14, at: [r.left, r.right, r.top, b.bottom] }; });
    const now = await place();
    assert.deepEqual([now.inside, now.below], [true, true], [language, width, now.at].join(' '));
    await shot(p, 'filter-' + language + '-' + width);
    // An open popover follows the window.
    await p.setViewportSize({ width: 400, height: 480 });
    await p.waitForFunction(() => { const r = TD.$('.lf-pop').getBoundingClientRect(); return r.left >= 0 && r.right <= innerWidth; });
  });
}

/* ---------- What a row says about its PC ---------- */
/* The list and the Ctrl+K search show the same dot for the same PC, and a command does not look like an offline PC. */
const sameDots = browser => scenario(launcher(browser, { query: '&qaconnect=30' }), async p => {
  await p.evaluate(() => {
    window.open = () => null;
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => (cmd === 'open_viewer_window' ? Promise.resolve(true)
      : cmd === 'connect_peer' && args.request.peerId === 'hT0v8CCNTRL' ? Promise.reject('[td:peer.offline] Peer is offline') : invoke(cmd, args));
  });
  for (const peer of [PARENTS, HTPC]) {
    await p.locator('[data-fk="' + peer + ':connect"]').click();
    if (peer === HTPC) await p.locator('.connect input[type=password]').fill('482913');
    await p.locator('.connect .dlg-f .primary').click();
    await row(p, peer).locator(peer === PARENTS ? '.state.live' : '.state.fail').waitFor();
  }
  const listed = await p.locator('#list > .prow').evaluateAll(list => Object.fromEntries(list.map(el => [el.querySelector('strong').textContent, el.querySelector('.cell-name .dot').className.trim()])));
  assert.deepEqual(listed, { 'OFFICE-DESKTOP': 'dot ok', 'STUDY-LAPTOP': 'dot warn', 'MEDIA-HTPC': 'dot err', 'PARENTS-PC': 'dot ok', 'OLD-WIN10-NAS': 'dot' });
  await p.keyboard.press('Control+K');
  await p.locator('.pal-it').first().waitFor();
  const items = await p.locator('.pal-it').evaluateAll(list => list.map(el => [el.querySelector('strong').textContent, el.firstElementChild.className.trim(), el.firstElementChild.getAttribute('aria-hidden')]));
  assert.deepEqual(Object.fromEntries(items.slice(0, 5).map(([name, dot]) => [name, dot])), listed);
  for (const [name, mark, hidden] of items.slice(5)) assert.match(mark + ' ' + hidden, /^ico i-[a-z-]+ sm true$/, name);
  await shot(p, 'palette');
});

/* A rule for incoming connections never hides how this PC can connect out: both are on screen. */
async function rulesKeepState(browser) {
  const day = Math.floor(Date.now() / 1000) + 3600;
  const devices = { host: { enabled: true, devices: [] }, remembered: [{ id: 's1', peerId: PARENTS, peerName: 'PARENTS-PC', viewOnly: false, expiresAtUnix: day }] };
  const query = '&locked=' + [OFFICE] + '&viewOnly=' + [HTPC, OFFICE] + '&rules=' + [OFFICE + ':blocked', STUDY + ':trusted', PARENTS + ':trusted', HTPC + ':blocked'];
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, query, devices }), async p => {
    const shown = await p.locator('#list > .prow').evaluateAll(list => Object.fromEntries(list.map(el => [el.dataset.peer, [el.querySelector('.acc-t')?.textContent ?? '', el.querySelector('.state .st-t')?.textContent ?? '']])));
    const say = (...texts) => p.evaluate(texts => texts.map(text => TD.t(text)), texts);
    assert.deepEqual(shown[OFFICE], await say('차단 · 잠금', '무인'));
    assert.deepEqual(shown[STUDY], await say('신뢰', '화면 잠김'));
    assert.deepEqual(shown[PARENTS], await say('신뢰', '인증 유지'));
    assert.deepEqual(shown[HTPC], await say('수신 차단', '무인'));
    assert.deepEqual(shown[NAS], ['', '']);
    // Up to three marks beside a name: nothing is cut off, and the name stays readable.
    for (const [width, height] of [[1101, 640], [1001, 640], [960, 640], [901, 600], [820, 600], [720, 440], [640, 480], [480, 480]]) {
      await p.setViewportSize({ width, height });
      const cut = await p.locator('.pname-row').evaluateAll(list => list.filter(el => {
        const name = el.querySelector('strong');
        return el.scrollWidth > el.clientWidth || name.scrollWidth > name.clientWidth;
      }).map(el => el.textContent));
      assert.deepEqual(cut, [], language + ' ' + width);
      await shot(p, 'rules-' + language + '-' + width);
    }
  });
}

/* The reason of a failed connection stays in the row, readable without a mouse, after its notice is gone. */
async function failureReason(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, theme: language === 'en' ? 'light' : 'dark', query: '&qaconnect=30' }), async p => {
    const code = 'auth.pinUnavailable'; // one of the longest reasons
    const [failed, reason] = await p.evaluate(code => [TD.t('실패'), TD.t(TD.i18n.CODES[code])], code);
    await p.evaluate(code => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' ? Promise.reject('[td:' + code + '] refused') : invoke(cmd, args));
    }, code);
    const height = (await row(p, OFFICE).boundingBox()).height;
    await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
    await p.locator('.connect .dlg-f .primary').click();
    await waitState(p, PARENTS, failed);
    await clearToasts(p);
    for (const [width, h] of [[960, 640], [720, 440], [480, 480]]) {
      await p.setViewportSize({ width, height: h });
      const line = row(p, PARENTS).locator('.sub-err');
      assert.equal(await line.innerText(), reason, language + ' ' + width);
      const cut = await row(p, PARENTS).evaluate(el => {
        const outer = el.getBoundingClientRect(), line = el.querySelector('.sub-err'), inner = line.getBoundingClientRect();
        return [line.scrollWidth > line.clientWidth + 1, inner.top < outer.top, inner.bottom > outer.bottom, el.scrollWidth > el.clientWidth + 1];
      });
      assert.deepEqual(cut, [false, false, false, false], language + ' ' + width);
      assert.equal((await row(p, OFFICE).boundingBox()).height, height, 'other rows keep their height');
      await shot(p, 'failed-' + language + '-' + width);
    }
    // Trying again takes the old reason away.
    await p.evaluate(() => { const invoke = TD.mock.invoke; TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' ? new Promise(() => {}) : invoke(cmd, args)); });
    await p.locator('[data-fk="' + PARENTS + ':retry"]').click();
    await p.locator('.connect .dlg-f .primary').click();
    await row(p, PARENTS).locator('.state.busy').waitFor();
    assert.equal(await p.locator('.sub-err').count(), 0);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* Tailscale stopped or gives no answer: the list is only what was known before, and it looks and acts like that. */
const NOT_NOW = 'Tailscale이 꺼져 있거나 응답하지 않아 연결할 수 없습니다 · Tailscale을 확인한 뒤 [다시 시도]를 누르세요';
const OPEN_TAILSCALE = 'Tailscale 앱에서 연결을 켜 주세요.';
async function outdatedList(browser) {
  const paths = p => p.locator('#list > .prow').evaluateAll(list => list.map(el => el.querySelector('.path').textContent.trim()));
  const toneless = p => p.locator('#list > .prow:not(.live) .dot').evaluateAll(list => list.every(el => el.className.trim() === 'dot'));
  const notice = p => p.locator('#notice .n-msg').innerText();
  const kind = text => text.replace(/\d+ms$/, ''); // the latency changes with every answer
  await scenario(launcher(browser, { query: '&qaconnect=30' }), async p => {
    await p.evaluate(() => {
      window.open = () => null;
      const invoke = TD.mock.invoke, refresh = TD.ipc.refreshPeers, now = Date.now;
      TD.mock.invoke = (cmd, args) => (cmd === 'open_viewer_window' ? Promise.resolve(true) : invoke(cmd, args));
      TD.ipc.refreshPeers = () => (window.down ? Promise.reject('tailscale.exe status exit 1') : refresh());
      window.later = minutes => { Date.now = () => now() + minutes * 60000; };
    });
    await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
    await p.locator('.connect .dlg-f .primary').click();
    await row(p, PARENTS).locator('.state.live').waitFor();
    const fresh = await paths(p);
    assert.match(fresh[0], /^직접 \d+ms$/);
    await p.evaluate(() => { window.down = true; later(12); });
    await p.locator('#refresh').click();
    await p.locator('#notice').waitFor();
    assert.deepEqual(new Set(await paths(p)), new Set(['12분 전 확인']));
    assert.equal(await toneless(p), true, 'no PC looks online');
    // The notice says what to do. The raw command error is only in its tooltip.
    assert.equal(await notice(p), 'Tailscale 응답 없음\n' + OPEN_TAILSCALE);
    assert.match(await p.locator('#notice .n-msg').getAttribute('data-tip'), /exit 1/);
    await shot(p, 'outdated');
    // Every way to start a connection says why it does not.
    const attempts = [
      ...['connect', 'eye'].map(icon => async () => {
        const button = p.locator('[data-fk="' + OFFICE + ':' + icon + '"]');
        assert.equal(await button.getAttribute('aria-disabled'), 'true');
        await button.click({ force: true });
      }),
      () => row(p, OFFICE).locator('.cell-name').dblclick(),
      async () => { await row(p, OFFICE).focus(); await p.keyboard.press('Enter'); },
      async () => { await p.keyboard.press('Control+K'); await p.locator('.palette input').fill('OFFICE'); assert.equal(await p.locator('.pal-it .path').first().innerText(), '12분 전 확인'); await p.keyboard.press('Enter'); },
    ];
    for (const attempt of attempts) {
      await clearToasts(p);
      await attempt();
      await toast(p, NOT_NOW);
      assert.equal(await p.locator('.dlg.connect').count(), 0);
    }
    await openMenu(p, OFFICE);
    assert.equal(await p.locator('#row-ctx [role="menuitem"] :is(.i-connect, .i-eye)').count(), 0);
    await p.keyboard.press('Escape');
    // An open connection can still be used and ended.
    for (const icon of ['window', 'disconnect']) assert.equal(await p.locator('[data-fk="' + PARENTS + ':' + icon + '"]').getAttribute('aria-disabled'), null);
    // The age keeps counting, and everything comes back with the next answer.
    await p.evaluate(() => later(125));
    await p.locator('#refresh').click();
    await p.waitForFunction(() => document.querySelector('#list .path').textContent === '2시간 전 확인');
    await p.evaluate(() => { window.down = false; });
    await p.locator('#notice .btn').click();
    await p.locator('#notice').waitFor({ state: 'hidden' });
    assert.deepEqual((await paths(p)).map(kind), fresh.map(kind));
    assert.equal(await p.locator('[data-fk="' + OFFICE + ':connect"]').getAttribute('aria-disabled'), null);
  });
  // Stopped before the app started: nobody knows how old the list is. No raw text in any language.
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, theme: language === 'ja' ? 'light' : 'dark', query: '&scenario=error' }), async p => {
    const [unknown, open, blocked] = await p.evaluate(texts => texts.map(text => TD.t(text)), ['확인 안 됨', OPEN_TAILSCALE, NOT_NOW]);
    assert.deepEqual(new Set(await paths(p)), new Set([unknown]), language);
    assert.equal((await notice(p)).split('\n')[1], open, language);
    assert.match(await p.locator('#notice .n-msg').getAttribute('data-tip'), /exit 1/, language);
    await p.locator('[data-fk="' + OFFICE + ':connect"]').click({ force: true });
    await toast(p, blocked);
    await p.evaluate(() => { TD.t('{n}분 전 확인', { n: 5 }); TD.t('{n}시간 전 확인', { n: 5 }); });
    for (const [width, height] of [[960, 640], [720, 440], [480, 480]]) {
      await p.setViewportSize({ width, height });
      await noOverflow(p, language + ' outdated ' + width, ['.table', '#notice', '#list > .prow']);
      await shot(p, 'outdated-' + language + '-' + width);
    }
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
  // A health message while Tailscale runs says nothing about the age of the list.
  await scenario(launcher(browser), async p => {
    const fresh = await paths(p);
    await p.evaluate(async () => {
      const tailnet = { ...(await TD.ipc.getAppState()).tailnet, warning: 'Some peers are advertising routes' };
      TD.ipc.refreshPeers = async () => tailnet;
    });
    await p.locator('#refresh').click();
    await p.locator('#notice').waitFor();
    assert.deepEqual(await paths(p), fresh);
    assert.equal(await p.locator('[data-fk="' + OFFICE + ':connect"]').getAttribute('aria-disabled'), null);
  });
}

/* Without its events the launcher still starts, but it says that something may be missing. */
async function missingEvents(browser) {
  const mock = fs.readFileSync(path.join(__dirname, '../ui/scripts/mock.js'), 'utf8');
  const text = '새 연결 요청이나 상태 변화가 바로 표시되지 않을 수 있습니다 · 앱을 다시 시작하세요';
  for (const [language, refused] of [['ko', 1], ['en', 3], ['zh', 1], ['ja', 1], ['ko', 0]]) {
    const ctx = await context(browser, errors, { viewport: { width: 720, height: 440 } });
    await ctx.route('**/scripts/mock.js', route => route.fulfill({ contentType: 'text/javascript', body: mock + `
      ;(() => {
        const listen = TD.mock.listen;
        let left = ${refused};
        TD.mock.listen = async (event, cb) => { if (/approval|session-state|host-state/.test(event) && left-- > 0) throw 'listener refused'; return listen(event, cb); };
      })();` }));
    const p = await ctx.newPage();
    const warnings = [];
    p.on('console', m => { if (m.type() === 'warning') warnings.push(m.text()); });
    await p.addInitScript(language => localStorage.setItem('td.mock.prefs', JSON.stringify({ language, theme: 'dark' })), language);
    await p.goto(origin + '/index.html?mock=1');
    await ready(p);
    await row(p, OFFICE).waitFor();
    if (refused) await p.locator('.toasts .toast').waitFor();
    const expected = await p.evaluate(text => TD.t(text), text);
    assert.deepEqual(await toasts(p), refused ? [expected] : [], language);
    assert.equal(warnings.filter(line => line.startsWith('listen tailnet://')).length, refused ? 1 : 0);
    if (refused) {
      assert.equal(await p.locator('.toasts .toast.err').getAttribute('role'), 'alert');
      await noOverflow(p, language + ' missing events', ['.toasts .toast']);
      await shot(p, 'missing-events-' + language);
    }
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await ctx.close();
  }
}

/* A full byte count can still end in cancellation or a failed save. */
async function receivingUntilSaved(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, width: 480, height: 480 }), async p => {
    const emit = (transferId, state, bytesSent, totalBytes, bytesPerSec = 0) => p.evaluate(event => {
      TD.mock.emit(TD.ipc.EVENTS.fileProgress, event);
    }, { isHost: true, direction: 'receive', fileName: 'report\u202e.bin', transferId, state, bytesSent, totalBytes, bytesPerSec });
    const chip = p.locator('.rxchip.active'), bar = chip.locator('.fbar');
    const [checking, hashing, working, cancel, got, failed, cancelled] = await p.evaluate(() =>
      ['확인 중', '파일 확인 중…', '처리 중…', '{file} 받기 취소', '받음', '실패', '취소됨'].map(key => TD.t(key, { file: 'report.bin' })));
    const confirm = async () => {
      assert.equal(await chip.locator('.rx-meta').innerText(), '99% · ' + checking, language);
      assert.equal(await bar.getAttribute('aria-label'), 'report.bin 99% · ' + checking, language);
      assert.equal(await bar.evaluate(el => el.position), 0.99);
      assert.ok(await chip.getByRole('button', { name: cancel, exact: true }).isEnabled());
    };
    await emit('save', 'hashing', 8, 8, 64);
    assert.equal(await chip.locator('.rx-meta').innerText(), hashing);
    assert.equal(await bar.getAttribute('value'), null);
    await emit('save', 'transferring', 0, 8);
    assert.equal(await bar.getAttribute('aria-label'), 'report.bin 0%');
    await chip.getByRole('button', { name: cancel, exact: true }).focus();
    await emit('save', 'transferring', 8, 8, 2048);
    await confirm();
    assert.ok(await chip.locator('button').evaluate(button => button === document.activeElement));
    await noOverflow(p, language + ' waiting for save', ['.rxchip.active', '.rx-meta', '.rxchip.active button']);
    await emit('save', 'done', 8, 8);
    await emit('save', 'transferring', 7, 8);
    assert.equal(await p.locator('.rxchip.done .rx-meta').innerText(), '8 B · ' + got);
    assert.equal(await p.locator('.rxchip.done .fbar').count(), 0);

    await emit('fail', 'transferring', 8, 8, 2048);
    await confirm();
    await emit('fail', 'failed', 8, 8);
    assert.equal(await p.locator('.rxchip.failed .rx-meta').innerText(), failed);
    await emit('cancel', 'transferring', 0, 0);
    assert.equal(await chip.locator('.rx-meta').innerText(), '0 B · ' + working);
    assert.equal(await bar.getAttribute('value'), null);
    await emit('cancel', 'transferring', 4, null);
    assert.equal(await bar.getAttribute('aria-label'), 'report.bin ' + working);
    await emit('cancel', 'transferring', 8, 8);
    await confirm();
    await emit('cancel', 'cancelled', 8, 8);
    assert.equal(await p.locator('.rxchip.cancelled .rx-meta').innerText(), cancelled);
    assert.equal(await p.locator('.rxchip .fbar').count(), 0);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* A received file whose sender could not be told is still received, with a note. */
async function receivedButUntold(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, width: 480, height: 480 }), async p => {
    const text = await p.evaluate(() => {
      TD.mock.simulateReceive('a-rather-long-report-name.txt', 'File saved, completion unconfirmed: File transfer stopped', 'done');
      return '24 MB · ' + TD.t('받음') + ' · ' + TD.t('상대 PC에는 완료로 표시되지 않을 수 있습니다');
    });
    assert.equal(await p.locator('.rxchip.done .rx-meta').textContent(), text, language);
    await noOverflow(p, language + ' received file', ['.rxchip', '.rx-meta', '.rxchip button']);
    await shot(p, 'received-untold-' + language);
    const receipt = await p.evaluate(() => {
      const name = 'report\u202e (1).txt';
      const event = { isHost: true, direction: 'receive', state: 'done', transferId: 'service-receipt:1',
        fileName: name, savedName: name, bytesSent: 42, totalBytes: 42, serviceReceipt: true };
      TD.mock.emit(TD.ipc.EVENTS.fileProgress, event);
      TD.mock.emit(TD.ipc.EVENTS.fileProgress, event);
      return { done: '42 B · ' + TD.t('받음'), close: TD.t('닫기'), tip: 'report (1).txt · 42 B' };
    });
    const service = p.locator('.rxchip.done').filter({ hasText: 'report (1).txt' });
    assert.equal(await service.count(), 1, language);
    assert.equal(await service.locator('.rx-name').getAttribute('data-tip'), receipt.tip);
    assert.equal(await service.locator('.rx-meta').textContent(), receipt.done);
    assert.equal(await service.locator('button').getAttribute('aria-label'), receipt.close);
    await noOverflow(p, language + ' service receipt', ['.rxchip', '.rx-meta', '.rxchip button']);
    await shot(p, 'service-receipt-' + language);
    await service.locator('button').click();
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });

  // A peer can choose the same transfer ID as a service receipt.
  await scenario(launcher(browser), async p => {
    const id = 'service-receipt:collision';
    const event = { isHost: true, direction: 'receive', state: 'done', transferId: id, bytesSent: 12, totalBytes: 12 };
    const app = { ...event, fileName: 'app.txt', bytesSent: 2516582, totalBytes: 2516582 };
    const service = { ...event, serviceReceipt: true, fileName: 'service.txt', savedName: 'service.txt' };
    const emit = payload => p.evaluate(data => TD.mock.emit(TD.ipc.EVENTS.fileProgress, data), payload);
    const names = () => p.locator('.rxchip .rx-name').allTextContents();
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      let lost = false;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'open_transfer_folder') return TD.mock.folderOpened.push(args.transferId);
        if (cmd === 'acknowledge_service_receipt' && !lost) {
          lost = true;
          throw new Error('window closing');
        }
        return invoke(cmd, args);
      };
    });
    const confirmed = () => p.evaluate(() => [...TD.mock.shownReceipts]);
    await emit({ ...app, state: 'transferring', bytesSent: 6 });
    await emit(service);
    assert.deepEqual(await names(), ['service.txt', 'app.txt']);
    assert.deepEqual(await confirmed(), []);
    await p.locator('.rxchip.done button').click();
    await emit(service);
    await emit(app);
    assert.deepEqual(await confirmed(), [id]);
    assert.deepEqual(await names(), ['app.txt']);
    assert.equal(await p.locator('.rxchip.done .rx-meta').innerText(), '2.4 MB · 받음');
    await p.locator('.rxchip.done').getByRole('button', { name: '폴더 열기', exact: true }).click();
    assert.deepEqual(await p.evaluate(() => TD.mock.folderOpened), [id]);
    await p.locator('.rxchip .ib').click();

    const transferId = 'service-receipt:second';
    await emit({ ...app, transferId });
    await p.locator('.rxchip .ib').click();
    assert.deepEqual(await confirmed(), [id]);
    await emit({ ...service, transferId });
    await emit({ ...app, transferId });
    assert.deepEqual(await confirmed(), [id, transferId]);
    assert.deepEqual(await names(), ['service.txt']);
  });
}

/* WebView2's document can stay visible while the native launcher is in the tray. */
async function receiptWindow(p) {
  await p.clock.pauseAt(new Date(await p.evaluate(() => Date.now() + 1000)));
  await p.evaluate(() => {
    window.launcherWindow = { visible: false, minimized: true, hidden: false };
    Object.defineProperty(document, 'hidden', { get: () => launcherWindow.hidden });
    TD.ipc.win.isVisible = async () => launcherWindow.visible;
    TD.ipc.win.isMinimized = async () => launcherWindow.minimized;
    window.receive = (name, extra = {}) => TD.mock.emit(TD.ipc.EVENTS.fileProgress, {
      isHost: true, direction: 'receive', state: 'done', serviceReceipt: true, transferId: 'service-receipt:' + name,
      fileName: name + '.txt', savedName: name + '.txt', totalBytes: 42, bytesSent: 42,
      issuedAtUnixMs: Date.now(), remainingMs: 300000, consoleSessionId: 1, ...extra,
    });
    const ack = TD.ipc.acknowledgeServiceReceipt;
    window.acks = [];
    TD.ipc.acknowledgeServiceReceipt = async id => {
      acks.push(id);
      if (id === 'service-receipt:lost' && acks.filter(a => a === id).length === 1) throw new Error('late reply');
      return ack(id);
    };
  });
  const names = () => p.locator('.rxchip .rx-name').allTextContents();
  const attempts = () => p.evaluate(() => acks);
  const change = (state, event) => p.evaluate(([state, event]) => {
    Object.assign(launcherWindow, state);
    if (event) (event === 'visibilitychange' ? document : window).dispatchEvent(new Event(event));
  }, [state, event]);
  return { names, attempts, change };
}

const serviceReceiptsInTray = browser => scenario(launcher(browser, { clock: true }), async p => {
  const { names, attempts, change } = await receiptWindow(p);
  const unknownAccount = { tailnetName: null, tagDnsSuffix: null, selfPeerId: null, peerTagPolicyUnavailable: true, running: false, peers: [] };
  await p.evaluate(() => {
    receive('saved');
    receive('saved');
    TD.mock.emit(TD.ipc.EVENTS.sessionState, { isHost: true, sessionId: 'ended', peerId: 'sender', state: 'disconnected' });
  });
  await p.clock.runFor(20000); // Longer than a legacy service's entire retention window.
  assert.deepEqual(await names(), []);
  await change({ visible: true }, 'focus');
  assert.deepEqual(await names(), [], 'showing the HWND did not restore it yet');
  await change({ minimized: false, hidden: true }, 'visibilitychange');
  await p.clock.runFor(2000);
  assert.deepEqual(await attempts(), [], 'neither hidden state counts as delivery');
  await change({ hidden: false }, 'visibilitychange');
  assert.deepEqual(await names(), ['saved.txt']);
  assert.deepEqual(await attempts(), ['service-receipt:saved']);
  assert.equal(await p.locator('.rxchip button').count(), 1, 'no folder action for a service receipt');
  await shot(p, 'tray-receipt-restored');

  // Closing to the tray need not change document.hidden or produce a window event.
  await p.clock.runFor(7000);
  await change({ visible: false });
  await p.clock.runFor(2000);
  assert.deepEqual(await names(), []);
  await p.clock.fastForward(20000);
  await change({ visible: true });
  await p.clock.runFor(5000);
  assert.deepEqual(await names(), ['saved.txt']);
  await change({ minimized: true }, 'blur');
  await change({ minimized: false }, 'focus');
  await p.clock.runFor(4000);
  await change({}, 'focus');
  await p.clock.runFor(3999);
  assert.deepEqual(await names(), ['saved.txt'], 'a full readable interval after restore');
  assert.deepEqual(await attempts(), ['service-receipt:saved'], 'restoring is not a new delivery');
  await p.clock.runFor(1);
  assert.deepEqual(await names(), [], 'an extra focus did not restart the clock');

  // Resolve the old "visible" answer last, after a more recent minimize.
  await p.evaluate(() => {
    const visible = TD.ipc.win.isVisible;
    TD.ipc.win.isVisible = () => new Promise(resolve => { window.oldVisible = resolve; });
    receive('lost');
    TD.ipc.win.isVisible = visible;
  });
  await change({ minimized: true }, 'blur');
  await p.evaluate(() => oldVisible(true));
  assert.deepEqual(await names(), []);
  await p.evaluate(() => {
    const minimized = TD.ipc.win.isMinimized;
    TD.ipc.win.isMinimized = () => new Promise(resolve => { window.slowMinimized = resolve; });
    window.dispatchEvent(new Event('focus'));
    TD.ipc.win.isMinimized = minimized;
  });
  await p.clock.runFor(1100);
  await p.evaluate(() => slowMinimized(false));
  assert.deepEqual(await names(), [], 'a stale native snapshot cannot authorize an ACK');
  assert.deepEqual(await attempts(), ['service-receipt:saved']);
  await p.evaluate(async () => {
    const read = TD.ipc.getServiceStatus;
    const status = await read();
    TD.ipc.getServiceStatus = () => new Promise(resolve => {
      window.currentConsole = () => { TD.ipc.getServiceStatus = read; resolve(status); };
    });
  });
  await change({ minimized: false }, 'focus');
  await change({ visible: false });
  await p.evaluate(() => currentConsole());
  assert.deepEqual(await names(), [], 'a hide during the service query prevented display');
  assert.deepEqual(await attempts(), ['service-receipt:saved']);
  await change({ visible: true }, 'focus');
  assert.deepEqual(await names(), ['lost.txt']);
  assert.deepEqual(await p.evaluate(() => [...TD.mock.shownReceipts]), ['service-receipt:saved']);
  await p.clock.runFor(5000);
  await p.evaluate(() => receive('lost'));
  assert.deepEqual(await names(), ['lost.txt']);
  assert.deepEqual(await p.evaluate(() => [...TD.mock.shownReceipts]), ['service-receipt:saved', 'service-receipt:lost']);
  await p.evaluate(async status => TD.mock.emit(TD.ipc.EVENTS.peersUpdated, { ...(await TD.ipc.getAppState()).tailnet, ...status }), unknownAccount);
  assert.deepEqual(await names(), ['lost.txt'], 'an unavailable tailnet does not prove that the account changed');
  await p.clock.runFor(3000);
  assert.deepEqual(await names(), [], 'an ACK retry did not extend delivery');

  await change({ visible: false }, 'blur');
  await p.evaluate(() => receive('old'));
  await p.clock.fastForward(5 * 60000 + 1);
  await change({ visible: true }, 'focus');
  await p.evaluate(() => {
    receive('delayed', { issuedAtUnixMs: Date.now() - 3000, remainingMs: 2500 });
    receive('other-console', { consoleSessionId: 2 });
  });
  assert.deepEqual(await names(), [], 'expired or other-console notifications stay out of the launcher');
  await change({ visible: false }, 'blur');
  await p.evaluate(() => {
    receive('switched');
    window.serviceStatus = TD.ipc.getServiceStatus;
    TD.ipc.getServiceStatus = async () => ({ ...await serviceStatus(), activeSessionId: 2 });
  });
  await change({ visible: true }, 'focus');
  assert.deepEqual(await names(), [], 'the user changed while the launcher was hidden');
  await p.evaluate(async () => {
    TD.ipc.getServiceStatus = serviceStatus;
    TD.mock.emit(TD.ipc.EVENTS.hostStateChanged, (await TD.ipc.getAppState()).host);
  });
  await change({ visible: false }, 'blur');
  await p.evaluate(async status => {
    receive('previous-account');
    const { tailnet } = await TD.ipc.getAppState();
    TD.mock.emit(TD.ipc.EVENTS.peersUpdated, { ...tailnet, ...status });
    TD.mock.emit(TD.ipc.EVENTS.peersUpdated, { ...tailnet, selfPeerId: 'another-account', tailnetName: 'another.ts.net' });
    receive('previous-account');
  }, unknownAccount);
  await change({ visible: true }, 'focus');
  assert.deepEqual(await names(), []);
  assert.deepEqual(await attempts(), ['service-receipt:saved', 'service-receipt:lost', 'service-receipt:lost']);

  await change({ visible: false }, 'blur');
  await p.evaluate(() => receive('last-chance'));
  await p.clock.fastForward(296000);
  await change({ visible: true }, 'focus');
  await p.clock.runFor(7999);
  assert.deepEqual(await names(), ['last-chance.txt'], 'the holding limit does not cut short a visible receipt');
  await p.clock.runFor(1);
  assert.deepEqual(await names(), []);

  // A batch waits for a free slot instead of acknowledging invisible overflow.
  await change({ visible: false }, 'blur');
  await p.evaluate(() => { for (const id of ['a', 'b', 'c', 'd']) receive(id); });
  await change({ visible: true }, 'focus');
  assert.deepEqual(await names(), ['c.txt', 'b.txt', 'a.txt']);
  assert.equal((await attempts()).includes('service-receipt:d'), false);
  await p.evaluate(() => document.querySelector('.rxchip button').click());
  await p.clock.runFor(1000);
  assert.deepEqual(await names(), ['d.txt', 'b.txt', 'a.txt']);
  await change({ visible: false }, 'blur');
  await change({ visible: true }, 'focus');
  assert.deepEqual(await names(), ['d.txt', 'b.txt', 'a.txt'], 'a dismissed receipt stays dismissed');
  await p.evaluate(() => window.dispatchEvent(new Event('pagehide')));
  await p.clock.runFor(9000);
  assert.deepEqual(await names(), []);
});

const serviceReceiptReconnect = browser => scenario(launcher(browser, { clock: true }), async p => {
  const { names, attempts, change } = await receiptWindow(p);
  await p.evaluate(async () => {
    window.readStatus = TD.ipc.getServiceStatus;
    const status = await readStatus();
    window.probes = 0;
    TD.ipc.getServiceStatus = () => new Promise(resolve => {
      probes++;
      window.releaseStatus = () => resolve(status);
    });
    receive('first');
  });
  await change({ visible: true, minimized: false }, 'focus');
  await p.clock.runFor(9000);
  await p.evaluate(() => { receive('first'); receive('second'); });
  await change({}, 'focus');
  await p.clock.runFor(4000);
  assert.equal(await p.evaluate(() => probes), 1, 'a slow service has just one outstanding read');
  assert.deepEqual(await attempts(), []);
  await p.evaluate(() => releaseStatus());
  assert.deepEqual(await names(), ['second.txt', 'first.txt']);
  assert.deepEqual(await attempts(), ['service-receipt:first', 'service-receipt:second']);
  await p.evaluate(() => { receive('first'); receive('second'); });
  await p.clock.runFor(8000);
  assert.deepEqual(await names(), []);
  assert.equal((await attempts()).length, 2, 'a confirmed receipt was not acknowledged again');

  // An old worker's clock and a new page's clock need not agree. Replaying
  // after a wall-clock correction must not extend the monotonic deadline.
  await change({ visible: false }, 'blur');
  await p.evaluate(() => {
    TD.ipc.getServiceStatus = readStatus;
    receive('near-expiry', { remainingMs: 3000 });
  });
  await p.clock.runFor(2000);
  await p.evaluate(() => receive('near-expiry', { issuedAtUnixMs: Date.now() + 60000 }));
  await p.clock.runFor(1000);
  await change({ visible: true }, 'focus');
  assert.deepEqual(await names(), []);
  assert.equal((await attempts()).length, 2);

  await change({ visible: false }, 'blur');
  await p.evaluate(() => {
    probes = 0;
    TD.ipc.getServiceStatus = async () => { probes++; throw new Error('reconnecting'); };
    receive('retry');
  });
  await change({ visible: true }, 'focus');
  await p.clock.runFor(45000);
  assert.equal(await p.evaluate(() => probes), 3, 'a broken service is not queried indefinitely');
  assert.deepEqual(await names(), []);
  await p.evaluate(() => receive('retry'));
  assert.equal(await p.evaluate(() => probes), 3, 'a fresh authenticated poll did not need a fourth status check');
  assert.deepEqual(await names(), ['retry.txt']);
  assert.deepEqual(await attempts(), ['service-receipt:first', 'service-receipt:second', 'service-receipt:retry']);
  await p.clock.runFor(8000);

  // A listener coming back after a WebView replacement can receive the
  // entire worker backlog at once. Each name gets one visible interval.
  await change({ visible: false }, 'blur');
  await p.evaluate(() => {
    TD.ipc.getServiceStatus = readStatus;
    for (let i = 0; i < 16; i++) receive('burst-' + i, { remainingMs: 260000 });
  });
  await change({ visible: true }, 'focus');
  await p.clock.runFor(2000);
  await p.evaluate(() => { receive('burst-16'); receive('burst-17'); });
  assert.deepEqual(await names(), ['burst-2.txt', 'burst-1.txt', 'burst-0.txt']);
  await change({ minimized: true }, 'blur');
  await p.evaluate(() => {
    // The worker resends its whole backlog while three ACKed cards are paused.
    for (let i = 3; i < 19; i++) receive('burst-' + i, { remainingMs: 250000 });
  });
  assert.equal((await attempts()).length, 6);
  await change({ minimized: false }, 'focus');
  for (let start = 0; start < 19; start += 3) {
    const batch = [];
    for (let i = start; i < Math.min(start + 3, 19); i++) batch.unshift('burst-' + i + '.txt');
    assert.deepEqual(await names(), batch);
    await p.clock.runFor(7999);
    assert.deepEqual(await names(), batch);
    await p.clock.runFor(1);
  }
  assert.deepEqual(await names(), []);
  assert.deepEqual((await attempts()).slice(3), Array.from({ length: 19 }, (_, i) => 'service-receipt:burst-' + i));

  const ackCount = async name => (await attempts()).filter(id => id === 'service-receipt:' + name).length;
  // App transfers can displace a partially read service card, not dismiss it.
  await p.evaluate(() => {
    receive('covered', { remainingMs: 12000 });
    receive('expired-under-cover', { remainingMs: 4000 });
  });
  await p.clock.runFor(2000);
  await p.evaluate(() => {
    for (const name of ['one', 'two', 'three']) receive(name, { serviceReceipt: false });
    receive('covered');
  });
  assert.deepEqual(await names(), ['three.txt', 'two.txt', 'one.txt']);
  await p.clock.runFor(9000);
  assert.deepEqual(await names(), ['covered.txt']);
  await p.clock.runFor(8000);
  assert.deepEqual(await names(), []);
  assert.equal(await ackCount('covered'), 1);

  // A stale sample must neither remove an existing card nor admit the next.
  await p.evaluate(() => receive('reading'));
  await p.evaluate(() => {
    const visible = TD.ipc.win.isVisible;
    TD.ipc.win.isVisible = () => new Promise(resolve => { window.lateVisible = resolve; });
    receive('waiting');
    TD.ipc.win.isVisible = visible;
  });
  await p.clock.runFor(1000);
  await p.evaluate(() => lateVisible(true));
  assert.deepEqual(await names(), ['reading.txt']);
  assert.equal(await ackCount('waiting'), 0);
  await p.clock.runFor(1000);
  assert.deepEqual(await names(), ['waiting.txt', 'reading.txt']);
  await p.clock.runFor(8000);
  assert.deepEqual(await names(), []);
  assert.equal(await ackCount('reading'), 1);
  assert.equal(await ackCount('waiting'), 1);

  await p.evaluate(() => receive('interrupted'));
  await p.evaluate(() => {
    probes = 0;
    window.readVisible = TD.ipc.win.isVisible;
    TD.ipc.win.isVisible = () => new Promise(resolve => {
      probes++;
      setTimeout(() => resolve(true), 1100);
    });
    receive('unverified');
  });
  await p.clock.runFor(7999);
  assert.deepEqual(await names(), ['interrupted.txt']);
  await p.clock.runFor(10000);
  assert.deepEqual(await names(), []);
  assert.equal(await p.evaluate(() => probes), 3, 'slow window samples have a bounded retry budget');
  assert.equal(await ackCount('unverified'), 0);
  await p.evaluate(() => { TD.ipc.win.isVisible = readVisible; });
  await change({}, 'focus');
  assert.deepEqual(await names(), ['unverified.txt', 'interrupted.txt']);
  assert.equal(await ackCount('interrupted'), 1);
  assert.equal(await ackCount('unverified'), 1);
  await p.clock.runFor(8000);

  await p.evaluate(() => receive('clock', { issuedAtUnixMs: Date.now() - 600000 }));
  assert.deepEqual(await names(), [], 'a delayed dispatch is not readable');
  await p.evaluate(() => receive('clock', { remainingMs: 25000 }));
  assert.deepEqual(await names(), ['clock.txt'], 'a fresh sample after a clock jump is still eligible');
  await p.evaluate(() => receive('clock', { issuedAtUnixMs: Date.now() - 600000 }));
  await p.clock.runFor(7999);
  assert.deepEqual(await names(), ['clock.txt']);
  await p.clock.runFor(1);
  assert.deepEqual(await names(), []);
  assert.equal(await ackCount('clock'), 1);

  await change({ visible: false }, 'blur');
  await p.evaluate(() => {
    probes = 0;
    TD.ipc.getServiceStatus = async () => {
      probes++;
      return { ...await readStatus(), runningAsSystem: false, serviceRuns: true, activeSessionId: 1 };
    };
    receive('fallback');
  });
  await change({ visible: true }, 'focus');
  await p.clock.runFor(20000);
  await p.evaluate(() => receive('fallback'));
  assert.equal(await p.evaluate(() => probes), 1, 'the local fallback does not start a warning loop');
  assert.deepEqual(await names(), [], 'the local console ID alone is not a service answer');
  assert.equal(await ackCount('fallback'), 0);
  await p.evaluate(() => { TD.ipc.getServiceStatus = readStatus; });
  await change({}, 'focus');
  assert.deepEqual(await names(), ['fallback.txt']);
  assert.equal(await ackCount('fallback'), 1);
  await change({ minimized: true }, 'blur');
  await p.evaluate(() => {
    TD.ipc.getServiceStatus = async () => ({ ...await readStatus(), activeSessionId: 2 });
    receive('fallback');
  });
  await change({ minimized: false }, 'focus');
  assert.deepEqual(await names(), [], 'even a previously ACKed card belongs only to its original console');
  assert.equal(await ackCount('fallback'), 1);
});

/* Tailscale answers too slowly: the backend repeats its last list for a while and marks it as stale. */
async function slowAnswer(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, theme: language === 'ja' ? 'light' : 'dark' }), async p => {
    const [slow, old, updated] = await p.evaluate(texts => texts.map(text => TD.t(text, { n: 5 })), ['Tailscale 응답 없음', '마지막으로 확인된 목록입니다 · 지금은 다를 수 있습니다', '목록 갱신 · {n}대']);
    const notice = async () => (await p.locator('#notice .n-msg').innerText()).trim();
    await p.evaluate(() => {
      const now = Date.now;
      window.asked = 0;
      window.stale = true;
      TD.ipc.refreshPeers = async () => { const tailnet = { ...(await TD.ipc.getAppState()).tailnet, stale }; asked++; return tailnet; };
      window.later = minutes => { Date.now = () => now() + minutes * 60000; };
    });
    await clearToasts(p);
    await p.locator('#refresh').click();
    await p.locator('#notice').waitFor();
    assert.equal(await notice(), slow + '\n' + old, language);
    assert.deepEqual(await toasts(p), [], language + ': nothing was updated');
    // Only the answer is late: the PCs can still be used, but no row looks as if it had just been checked.
    assert.equal(await p.locator('[data-fk="' + OFFICE + ':connect"]').getAttribute('aria-disabled'), null);
    const looks = () => p.evaluate(() => {
      const old = TD.t('{n}분 전 확인', { n: 1 }), rows = [...document.querySelectorAll('#list > .prow[data-peer]')];
      return [rows.filter(r => r.querySelector('.path').textContent === old && r.getAttribute('aria-label').includes(old) && !r.querySelector('.path .dot.ok, .path .dot.vio') && r.classList.contains('off')).length / rows.length,
        TD.$('#self-dot').classList.contains('err')];
    });
    assert.deepEqual(await looks(), [1, true], language);
    // Neither does it after a failure, when the old list comes by itself or the window comes back.
    await p.evaluate(() => { const answer = TD.ipc.refreshPeers; TD.ipc.refreshPeers = () => Promise.reject('no answer'); window.back = () => { TD.ipc.refreshPeers = answer; }; });
    await p.locator('#refresh').click();
    await p.waitForFunction(id => document.querySelector('[data-fk="' + id + ':connect"]').getAttribute('aria-disabled'), OFFICE);
    await p.evaluate(async () => { back(); TD.mock.emit('tailnet://peers-updated', { ...(await TD.ipc.getAppState()).tailnet, stale }); });
    await p.waitForFunction(id => !document.querySelector('[data-fk="' + id + ':connect"]').getAttribute('aria-disabled'), OFFICE);
    assert.deepEqual(await looks(), [1, true], language);
    await p.evaluate(() => { asked = 0; window.dispatchEvent(new Event('focus')); });
    await p.waitForFunction(() => asked === 1);
    for (const [width, height] of [[960, 640], [720, 440], [480, 480]]) {
      await p.setViewportSize({ width, height });
      await noOverflow(p, language + ' stale ' + width, ['.table', '#notice', '#list > .prow']);
      await shot(p, 'stale-' + language + '-' + width);
    }
    // The next real answer takes the notice away and is announced.
    await p.evaluate(() => { stale = false; });
    await p.locator('#refresh').click();
    await p.locator('#notice').waitFor({ state: 'hidden' });
    await toast(p, updated);
    assert.deepEqual(await looks(), [0, false], language);
    // A late answer does not make the list look newer: its age counts from the last real answer.
    await p.evaluate(() => { stale = true; later(12); asked = 0; });
    await p.locator('#refresh').click();
    await p.waitForFunction(() => asked === 1);
    await p.locator('#notice').waitFor();
    await p.evaluate(() => { TD.ipc.refreshPeers = () => Promise.reject('no answer'); });
    await p.locator('#refresh').click();
    const age = await p.evaluate(() => TD.t('{n}분 전 확인', { n: 12 }));
    await p.waitForFunction(age => [...document.querySelectorAll('#list .path')].every(el => el.textContent === age), age);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* What the real backend answers when Tailscale stops: not running, with no PCs or with all of them offline. */
const tailscaleStops = async browser => {
  const start = async p => {
    await p.evaluate(() => {
      window.opened = 0;
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => (cmd === 'open_viewer_window' ? (opened++, Promise.resolve(true)) : invoke(cmd, args));
      window.stopped = { installed: true, running: false, tailnetName: null, selfIp: null, selfPeerId: null, selfHostName: null, peers: [], warning: null };
      // answer(tailnet) makes one change to every following answer.
      window.answer = change => { TD.ipc.refreshPeers = async () => change((await TD.ipc.getAppState()).tailnet); };
    });
    await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
    await p.locator('.connect .dlg-f .primary').click();
    await row(p, PARENTS).locator('.state.live').waitFor();
    await clearToasts(p);
  };
  const refresh = p => p.locator('#refresh').click();
  const listed = p => p.locator('#list > .prow').evaluateAll(list => list.map(el => el.dataset.peer).sort());
  const look = (p, peer) => row(p, peer).evaluate(el => [el.classList.contains('off'), el.querySelector('.cell-name .dot').className.trim()]);
  const opens = async (p, act) => { const before = await p.evaluate(() => opened); await act(); await p.waitForFunction(n => opened === n + 1, before); };
  const find = async (p, name) => { await p.keyboard.press('Control+K'); await p.locator('.palette input').fill(name); await p.keyboard.press('Enter'); };
  const all = [OFFICE, STUDY, PARENTS, NAS, HTPC].sort();
  const useOpen = async p => {
    assert.deepEqual(await look(p, PARENTS), [false, 'dot ok'], 'an open connection is not greyed out');
    await opens(p, () => row(p, PARENTS).locator('.cell-name').dblclick());
    await opens(p, async () => { await row(p, PARENTS).focus(); await p.keyboard.press('Enter'); });
    await opens(p, () => find(p, 'PARENTS'));
  };
  for (const answer of [() => stopped, tn => ({ ...tn, running: false, peers: tn.peers.map(peer => ({ ...peer, online: false })) })]) await scenario(launcher(browser, { query: '&qaconnect=30' }), async p => {
    await start(p);
    assert.equal(await p.locator('#self-dot').getAttribute('class'), 'dot ok');
    await p.evaluate('answer(' + answer + ')');
    await refresh(p);
    await p.locator('#notice').waitFor();
    assert.deepEqual(await listed(p), all, 'the last known list stays');
    assert.equal(await p.locator('#self-dot').getAttribute('class'), 'dot err');
    assert.deepEqual(await toasts(p), [], 'nothing was updated');
    await useOpen(p);
    // Whether a PC is offline is not known either: a PC that was offline before gives the same reason as the others.
    for (const peer of [OFFICE, NAS]) {
      assert.deepEqual(await look(p, peer), [true, 'dot']);
      for (const icon of ['connect', 'eye']) {
        const button = p.locator('[data-fk="' + peer + ':' + icon + '"]');
        assert.deepEqual([await button.isDisabled(), await button.getAttribute('data-tip')], [true, NOT_NOW]);
      }
      for (const attempt of [() => p.locator('[data-fk="' + peer + ':connect"]').click({ force: true }), () => row(p, peer).locator('.cell-name').dblclick(), () => find(p, peer === NAS ? 'NAS' : 'OFFICE')]) {
        await clearToasts(p);
        await attempt();
        await toast(p, NOT_NOW);
        assert.equal((await toasts(p)).length, 1);
      }
    }
    // Running again with fewer PCs: the kept ones go away.
    await p.evaluate(([office, parents]) => answer(tn => ({ ...tn, peers: tn.peers.filter(peer => [office, parents].includes(peer.peerId)) })), [OFFICE, PARENTS]);
    await refresh(p);
    await p.locator('#notice').waitFor({ state: 'hidden' });
    assert.deepEqual(await listed(p), [OFFICE, PARENTS].sort());
    assert.equal(await p.locator('#self-dot').getAttribute('class'), 'dot ok');
    // Another Tailscale account, before it is connected: the PCs of the old one are not shown.
    await p.evaluate(() => answer(() => ({ ...stopped, tailnetName: 'other.example', selfPeerId: 'other-self' })));
    await refresh(p);
    await p.waitForFunction(() => !document.querySelector('#list > .prow'));
  });
  // Tailscale runs, only this PC is reported offline: its open connection still counts.
  await scenario(launcher(browser, { query: '&qaconnect=30' }), async p => {
    await start(p);
    await p.evaluate(id => answer(tn => ({ ...tn, peers: tn.peers.map(peer => (peer.peerId === id ? { ...peer, online: false } : peer)) })), PARENTS);
    await refresh(p);
    await p.waitForFunction(() => /오프라인/.test(document.querySelector('.prow.live .path').textContent));
    await useOpen(p);
  });
  // "Try again" in the failure notice and "Reconnect" from the viewer give the reason too.
  await scenario(launcher(browser, { query: '&qaconnect=30' }), async p => {
    await start(p);
    await p.evaluate(id => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' && args.request.peerId === id ? Promise.reject('[td:peer.offline] Peer is offline') : invoke(cmd, args));
    }, STUDY);
    await p.locator('[data-fk="' + STUDY + ':connect"]').click();
    await p.locator('.connect input[type=password]').fill('482913');
    await p.locator('.connect .dlg-f .primary').click();
    const again = p.locator('.toasts .toast .btn', { hasText: '다시 시도' });
    await again.waitFor();
    await p.evaluate(() => answer(() => stopped));
    await refresh(p);
    await p.locator('#notice').waitFor();
    await again.click();
    await toast(p, NOT_NOW);
    const reconnect = peer => p.evaluate(peerId => {
      window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect', newValue: JSON.stringify({ peerId, sessionId: 'ended', at: Date.now() }) }));
    }, peer);
    await clearToasts(p);
    await reconnect(OFFICE);
    await toast(p, NOT_NOW);
    assert.equal(await p.locator('.dlg.connect').count(), 0);
    // Tailscale is back, only the list does not know it yet: the viewer's button works at once.
    await p.evaluate(() => answer(tn => tn));
    await reconnect(OFFICE);
    await p.locator('.dlg.connect').waitFor();
    await p.keyboard.press('Escape');
  });
  // Showing the window again asks at once, not with the next 15 s refresh (which these tests switch off).
  for (const event of ['focus', 'visibilitychange']) await scenario(launcher(browser), async p => {
    await p.evaluate(() => {
      const refresh = TD.ipc.refreshPeers;
      window.asked = 0;
      TD.ipc.refreshPeers = () => (asked++, window.down ? Promise.reject('no answer') : refresh());
      window.show = event => (event === 'focus' ? window : document).dispatchEvent(new Event(event));
      window.down = true;
    });
    await refresh(p);
    await p.locator('#notice').waitFor();
    assert.equal(await p.locator('#self-dot').getAttribute('class'), 'dot err', 'no green dot without an answer');
    await p.evaluate(event => { window.down = false; show(event); }, event);
    await p.locator('#notice').waitFor({ state: 'hidden' });
    assert.equal(await p.locator('[data-fk="' + OFFICE + ':connect"]').getAttribute('aria-disabled'), null);
    assert.equal(await p.locator('#self-dot').getAttribute('class'), 'dot ok');
    // With a current list, showing the window asks nothing.
    assert.equal(await p.evaluate(event => { asked = 0; show(event); return asked; }, event), 0);
  });
};

/* The button that connects says so. Its accessible name keeps the PC name, and it fits at every width. */
async function connectLabel(browser) {
  for (const [language, theme, label] of [['ko', 'dark', '연결'], ['en', 'light', 'Connect'], ['zh', 'dark', '连接'], ['ja', 'light', '接続']]) await scenario(launcher(browser, { language, theme, query: '&locked=' + OFFICE }), async p => {
    for (const [width, height] of [[1280, 800], [960, 640], [900, 600], [720, 440], [480, 480]]) {
      await p.setViewportSize({ width, height });
      await p.waitForFunction(() => [...document.querySelectorAll('#list > .prow')].every(el => el.querySelector('.acts').childElementCount === 2));
      const buttons = await p.locator('[data-fk$=":connect"]').evaluateAll(list => list.map(el => {
        const outer = el.closest('.prow').getBoundingClientRect(), acts = el.parentElement.getBoundingClientRect(), box = el.getBoundingClientRect(), state = el.closest('.prow').querySelector('.state').getBoundingClientRect();
        return [el.innerText, el.getAttribute('aria-label').toLowerCase().includes(el.innerText.toLowerCase()), box.left >= acts.left - 1 && box.right <= outer.right && box.height <= outer.height && box.left >= state.left, el.parentElement.scrollWidth <= el.parentElement.clientWidth];
      }));
      assert.equal(buttons.length, 5);
      for (const button of buttons) assert.deepEqual(button, [label, true, true, true], language + ' ' + width);
      await noOverflow(p, language + ' ' + width, ['.table', '#list > .prow', '.prow .acts']);
      assert.deepEqual(await p.locator('.pname-row > strong').evaluateAll(list => list.filter(el => el.scrollWidth > el.clientWidth).map(el => el.textContent)), [], language + ' ' + width + ' PC name cut off');
      await shot(p, 'connect-' + language + '-' + theme + '-' + width);
    }
    // Only the button that connects has text.
    assert.equal(await p.locator('[data-fk$=":eye"]').first().innerText(), '');
  });
}

/* The small texts of a row can be read, and the rows keep their height. */
const rowText = browser => scenario(launcher(browser, { query: '&viewOnly=' + PARENTS + '&locked=' + OFFICE }), async p => {
  const px = selector => p.locator('#list ' + selector).evaluateAll(list => [...new Set(list.map(el => parseFloat(getComputedStyle(el).fontSize)))]);
  for (const [width, height] of [[1280, 800], [960, 640], [720, 440], [480, 480]]) {
    await p.setViewportSize({ width, height });
    assert.deepEqual(await px(':is(.acc-chip, .vo-chip, .key-chip)'), [11.5]);
    // Under the name: the DNS name, or the address where the window is too narrow for its column.
    const under = width > 850 ? '.sub-dns' : '.sub-ip';
    assert.deepEqual([await px(under), await p.locator('#list .pname > small:visible').evaluateAll(list => [...new Set(list.map(el => el.className))])], [[12], ['ell ' + under.slice(1)]], String(width));
    const rows = await p.locator('#list > .prow').evaluateAll(list => list.map(el => {
      const outer = el.getBoundingClientRect(), inner = el.querySelector('.pname').getBoundingClientRect();
      return [Math.round(outer.height), inner.top >= outer.top && inner.bottom <= outer.bottom, [...el.querySelectorAll('.pname-row > *')].every(x => { const r = x.getBoundingClientRect(), box = x.parentElement.getBoundingClientRect(); return r.top >= box.top - 0.5 && r.bottom <= box.bottom + 0.5; })];
    }));
    assert.deepEqual(rows, rows.map(() => [44, true, true]), String(width));
  }
});

/* The app answers a view-only limit with the rules of this PC and says if it ended a connection (PeerViewOnlyResult in
 * device_access.rs). The list follows that answer: here the state cannot be read again after it. */
const viewOnlyAnswer = browser => scenario(launcher(browser), async p => {
  const protocol = fs.readFileSync(path.join(__dirname, '../crates/protocol/src/lib.rs'), 'utf8');
  const fields = protocol.match(/pub struct DeviceAccess \{([^}]*)\}/)[1].match(/(?<=pub )\w+/g).map(name => name.replace(/_(.)/g, (_, c) => c.toUpperCase())).sort();
  const keys = async on => p.evaluate(async ([peer, on]) => { const answer = await TD.ipc.setPeerViewOnly(peer, on); return [Object.keys(answer).sort(), Object.keys(answer.deviceAccess).sort()]; }, [OFFICE, on]);
  const others = () => p.evaluate(async () => [(await TD.ipc.getAppState()).deviceAccess.host, await TD.ipc.setRememberPolicy(true), await TD.ipc.revokeRememberedDevice('none')].map(host => Object.keys(host).sort()));
  assert.deepEqual(await keys(true), [['deviceAccess', 'endedSession'], fields], 'the preview answers like the app');
  assert.deepEqual(await keys(false), [['deviceAccess', 'endedSession'], fields.filter(name => name !== 'peerRules')], 'and leaves an empty list of rules out');
  assert.deepEqual(await others(), Array(3).fill(fields.filter(name => name !== 'peerRules')));
  await p.evaluate(peer => TD.ipc.setPeerInboundPolicy(peer, 'trusted'), OFFICE);
  assert.equal(await p.evaluate(async () => 'viewOnlyOnly' in (await TD.ipc.getAppState()).deviceAccess.host.peerRules[0]), false, 'a limit that is off is left out');
  await p.evaluate(peer => TD.ipc.setPeerInboundPolicy(peer, 'default'), OFFICE);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'get_app_state') throw 'pipe busy';
      const answer = await invoke(cmd, args);
      return cmd === 'set_peer_view_only' ? { ...answer, ...window.form } : answer;
    };
    window.form = { endedSession: true };
  });
  const limited = peer => row(p, peer).locator('.vo-chip');
  await pick(p, PARENTS, 'ctx-viewonly');
  await toast(p, 'PARENTS-PC에 보기 전용 제한을 적용하고 현재 연결을 끊었습니다');
  await limited(PARENTS).waitFor();
  await clearToasts(p);
  // An answer that is not the rules of this PC changes nothing on screen.
  await p.evaluate(() => { window.form = { deviceAccess: { peerRules: [] }, endedSession: 'no' }; });
  await pick(p, HTPC, 'ctx-viewonly');
  await toast(p, 'MEDIA-HTPC에 보기 전용 제한을 적용했습니다');
  assert.deepEqual([await limited(PARENTS).count(), await limited(HTPC).count()], [1, 0]);
  await clearToasts(p);
  // Without any rule left the answer has no list of rules, and the mark goes away.
  await p.evaluate(async peer => { window.form = {}; await TD.ipc.setPeerViewOnly(peer, false); }, HTPC);
  await pick(p, PARENTS, 'ctx-viewonly');
  await limited(PARENTS).waitFor({ state: 'detached' });
});

/* The window for PIN, OTP and one-time codes names the 24-hour option like the other one, and it can be cancelled. */
async function authWindow(browser) {
  for (const [language, theme] of [['ko', 'dark'], ['en', 'light'], ['zh', 'dark'], ['ja', 'light']]) await scenario(launcher(browser, { language, theme }), async p => {
    await p.evaluate(() => { window.asked = []; const invoke = TD.mock.invoke; TD.mock.invoke = (cmd, args) => { asked.push(cmd); return invoke(cmd, args); }; });
    const [name, cancel] = await p.evaluate(() => [TD.t('24시간 인증 유지'), TD.t('취소')]);
    for (const [width, height] of [[960, 640], [720, 440], [480, 480]]) {
      await p.setViewportSize({ width, height });
      await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
      assert.equal(await p.locator('.connect .dlg-f label').first().evaluate((el, name) => el.innerText.startsWith(name), name), true, language);
      await p.locator('#conn-alt-auth').click();
      const auth = p.locator('.auth-client-modal');
      await auth.waitFor();
      assert.equal((await auth.locator('[data-role="remember-device"]').innerText()).startsWith(name), true, language + ' same name');
      await noOverflow(p, language + ' auth ' + width, ['.auth-client-modal', '.auth-client-modal .dlg-f', '.auth-client-modal .dlg-f .btn', '.auth-client-modal .auth-chk .ell']);
      await shot(p, 'auth-' + language + '-' + theme + '-' + width);
      await auth.locator('.dlg-f').getByRole('button', { name: cancel, exact: true }).click();
      await auth.waitFor({ state: 'detached' });
    }
    assert.equal(await p.evaluate(() => asked.includes('connect_peer')), false, 'nothing was started');
    // Path, layout and view only are there as in the first window, and the choices of the first one stay.
    const text = key => p.evaluate(key => TD.t(key), key);
    const auth = p.locator('.auth-client-modal'), bar = auth.locator('.auth-host-bar');
    for (const [peer, path, viewOnly] of [[PARENTS, '중계', false], [OFFICE, '직접', true]]) {
      await p.locator('[data-fk="' + peer + (viewOnly ? ':eye"]' : ':connect"]')).click();
      await p.locator('.connect .conn-layout [data-v=split]').click();
      await p.locator('#conn-alt-auth').click();
      await auth.waitFor();
      assert((await bar.innerText()).includes(' · ' + await text(path)), language + ' path');
      assert.equal((await bar.innerText()).includes(await text('보기 전용')), viewOnly, language);
      assert.equal(await auth.locator('.conn-layout [data-v=split]').getAttribute('aria-pressed'), 'true');
      for (const width of [720, 480]) {
        await p.setViewportSize({ width, height: 640 });
        await noOverflow(p, language + ' auth layout ' + width, ['.auth-client-modal', '.auth-client-modal .dlg-b', '.auth-client-modal .auth-host-bar', '.auth-client-modal .conn-layout', '.auth-client-modal .dlg-f']);
        await shot(p, 'auth-layout-' + language + '-' + theme + '-' + width + (viewOnly ? '-view' : ''));
      }
      await auth.locator('.conn-layout [data-v=allWindows]').click();
      await auth.locator('.auth-client-tabs [data-cmode=otc]').click();
      await auth.locator('.auth-code-inp').fill('ABCD2345');
      await p.evaluate(() => { TD.mock.invoke = (invoke => (cmd, args) => (cmd === 'connect_peer' ? (window.sent = args, Promise.reject('[td:auth.modeUnavailable] refused')) : invoke(cmd, args)))(TD.mock.invoke); });
      await auth.locator('.dlg-f .primary').click();
      await p.waitForFunction(() => window.sent);
      const sent = await p.evaluate(peer => [JSON.stringify(window.sent).includes('"viewOnly":true'), TD.settings && JSON.stringify(window.sent).includes(peer)], peer);
      assert.deepEqual(sent, [viewOnly, true]);
      await until(p, async peer => (await TD.ipc.getAppState()).uiPreferences.peerConnectPresets[peer] === 'allWindows', peer);
      await p.evaluate(() => { window.sent = null; });
      await clearToasts(p);
    }
    await p.evaluate(() => { TD.t('PIN이나 24시간 인증 유지 없이 매번 승인 창에서 확인합니다'); });
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* A pinned PC stays at the top, also offline, after a refresh and after a new start. */
async function pinned(browser) {
  const order = p => p.locator('#list > .prow').evaluateAll(list => list.map(el => el.dataset.peer));
  for (const [language, theme] of [['ko', 'dark'], ['en', 'light'], ['zh', 'dark'], ['ja', 'light']]) await scenario(launcher(browser, { language, theme }), async p => {
    const text = key => p.evaluate(key => TD.t(key), key);
    const label = async peer => { await openMenu(p, peer); const label = await p.locator('#ctx-pin').innerText(); await p.keyboard.press('Escape'); return label; };
    const before = await order(p);
    assert.equal(before.at(-1), NAS, 'the PC that is off is last');
    assert.equal(await label(NAS), await text('목록 맨 위에 고정'));
    await pick(p, NAS, 'ctx-pin');
    const now = [NAS, ...before.slice(0, -1)];
    assert.deepEqual(await order(p), now);
    await pick(p, before[2], 'ctx-pin');
    const two = [before[2], NAS, ...before.filter(peer => peer !== NAS && peer !== before[2])];
    assert.deepEqual(await order(p), two, 'among the pinned the one that is on comes first');
    assert.match(await row(p, NAS).getAttribute('aria-label'), new RegExp(await text('맨 위에 고정됨')));
    assert.equal(await p.locator('.pin-mark').count(), 2);
    for (const width of [960, 720, 480]) {
      await p.setViewportSize({ width, height: 640 });
      await noOverflow(p, language + ' pin ' + width, ['.table', '#list > .prow', '.pname-row']);
      await shot(p, 'pin-' + language + '-' + theme + '-' + width);
    }
    await p.setViewportSize({ width: 960, height: 640 });
    await p.reload();
    await row(p, NAS).waitFor();
    assert.deepEqual(await order(p), two, 'kept after a new start');
    assert.equal(await label(NAS), await text('고정 해제'));
    await pick(p, NAS, 'ctx-pin');
    await pick(p, before[2], 'ctx-pin');
    assert.deepEqual(await order(p), before);
    // What could not be stored is not shown as pinned.
    await p.evaluate(() => { Storage.prototype.setItem = () => { throw new Error('full'); }; });
    await pick(p, NAS, 'ctx-pin');
    await toast(p, await text('고정 상태를 저장하지 못했습니다'));
    assert.deepEqual(await order(p), before);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* The help starts with the first connection and can be searched. */
async function helpSearch(browser) {
  for (const [language, theme] of [['ko', 'light'], ['en', 'dark'], ['zh', 'light'], ['ja', 'dark']]) await scenario(launcher(browser, { language, theme }), async p => {
    const text = key => p.evaluate(key => TD.t(key), key);
    const titles = () => p.locator('.guide-sec:visible h3').allInnerTexts();
    const search = p.locator('#guide-search');
    await p.keyboard.press('F1');
    const all = await titles();
    assert.deepEqual(all.slice(0, 2), [await text('다른 PC에 연결하기'), await text('내 PC에서 연결 받기')]);
    assert.equal(all.length, 6);
    assert.equal(await search.evaluate(el => el === document.activeElement), true, 'typing searches at once');
    await noOverflow(p, language + ' help', ['.guide-sheet', '.guide-body', '.guide-row']);
    assert(await search.evaluate(el => el.offsetHeight) >= 28, 'the search field is not squashed');
    await shot(p, 'help-' + language + '-' + theme);
    // One line, one shortcut, a whole section by its title, and nothing.
    await search.fill(' ctrl+K ');
    assert.deepEqual([await titles(), await p.locator('.keys kbd:visible').allInnerTexts(), await p.locator('.keys span:visible').count(), await p.locator('.guide-row:visible').count()], [[await text('단축키')], ['Ctrl+K'], 1, 0]);
    await search.fill((await text('상태 아이콘')).toUpperCase());
    assert.deepEqual([await titles(), await p.locator('.guide-row:visible').count()], [[await text('상태 아이콘')], 7]);
    assert.equal(await p.locator('.guide-none').isVisible(), false);
    await search.fill('zzzz');
    assert.deepEqual([await titles(), await p.locator('.guide-none').innerText()], [[], await text('검색 결과 없음')]);
    await shot(p, 'help-none-' + language);
    // Another language keeps the search. Leaving and opening again starts anew.
    await p.evaluate(language => TD.i18n.setPref(language === 'ko' ? 'en' : 'ko'), language);
    assert.deepEqual([await search.inputValue(), await titles()], ['zzzz', []]);
    assert.equal(await search.evaluate(el => el === document.activeElement), true, 'the keyboard stays in the search field');
    await p.evaluate(language => TD.i18n.setPref(language), language);
    await p.keyboard.press('F1');
    await search.waitFor({ state: 'detached' });
    await p.setViewportSize({ width: 480, height: 440 });
    await p.keyboard.press('F1');
    assert.deepEqual(await titles(), all);
    await noOverflow(p, language + ' help 480', ['.guide-sheet', '.guide-body', '.guide-row']);
    await shot(p, 'help-480-' + language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* Without an answer of Tailscale the settings cannot know which PC is in the tailnet or online. */
async function settingsUnknown(browser) {
  const stopped = { installed: true, running: false, tailnetName: null, selfIp: null, selfPeerId: null, selfHostName: null, peers: [], warning: null };
  const allOff = 'tn => ({ ...tn, running: false, peers: tn.peers.map(peer => ({ ...peer, online: false })) })';
  const answers = { stopped: '() => (' + JSON.stringify(stopped) + ')', allOff, stale: 'tn => ({ ...tn, stale: true })', none: '() => { throw "tailscale.exe status exit 1"; }' };
  for (const [name, answer] of Object.entries(answers)) for (const rules of ['', '&rules=' + ['gone-peer:blocked', NAS + ':alwaysApprove']]) await scenario(launcher(browser, { query: rules }), async p => {
    const states = () => p.locator('#peer-list').innerText();
    if (rules) {
      await settings(p);
      assert.match(await states(), /현재 테일넷에 없음/);
      assert.match(await states(), /오프라인/);
      await p.keyboard.press('Escape');
    }
    await p.evaluate('{ const read = TD.ipc.getAppState; TD.ipc.refreshPeers = async () => (' + answer + ')((await read()).tailnet); }');
    await p.locator('#refresh').click();
    await p.waitForFunction(() => document.querySelector('#notice:not([hidden])') || document.querySelector('#list .path')?.textContent.includes('확인'));
    await settings(p);
    assert.doesNotMatch(await states(), /테일넷에|오프라인/, name);
    const subs = await p.locator('#peer-list .lbl-sub').allInnerTexts();
    if (subs.length) assert.deepEqual(subs.filter(text => !text.includes('상태를 알 수 없음')), [], name);
    else assert.match(await states(), /PC 목록을 알 수 없습니다/, name);
    await shot(p, 'settings-unknown-' + name + (rules ? '-rules' : ''));
    // The tab stays open while the list can be read again, and while it gets lost again.
    if (!rules) return;
    await p.evaluate(() => { const lost = TD.ipc.refreshPeers; TD.ipc.refreshPeers = async () => { TD.ipc.refreshPeers = lost; return (await TD.ipc.getAppState()).tailnet; }; });
    await p.evaluate(() => TD.$('#refresh').click());
    await p.waitForFunction(() => /현재 테일넷에 없음/.test(TD.$('#peer-list').innerText));
    await p.evaluate(() => TD.$('#refresh').click());
    await p.waitForFunction(() => !/테일넷에|오프라인/.test(TD.$('#peer-list').innerText));
  });
}

/* Plain words for the path, the Tailscale sign-in and the filter, short enough for every width. */
async function plainWords(browser) {
  for (const [language, theme] of [['ko', 'dark'], ['en', 'light'], ['zh', 'dark'], ['ja', 'light']]) for (const query of ['', '&viewOnly=' + [HTPC, NAS] + '&rules=' + [HTPC + ':blocked', NAS + ':alwaysApprove']]) await scenario(launcher(browser, { language, theme, query }), async p => {
    const text = (key, vars) => p.evaluate(([key, vars]) => TD.t(key, vars), [key, vars]);
    const [direct, relay] = [await text('직접'), await text('중계')];
    assert.match(await row(p, OFFICE).locator('.path').innerText(), new RegExp('^' + direct + ' \\d+ms$'));
    assert.match(await row(p, STUDY).locator('.path').innerText(), new RegExp('^' + relay + ' \\d+ms$'));
    if (!query) assert.equal(await row(p, HTPC).locator('.key-chip').innerText(), await text('Tailscale 로그인 {days}일 후 만료', { days: 5 }));
    for (const [width, height] of [[1280, 800], [960, 640], [900, 600], [720, 440], [480, 480]]) {
      await p.setViewportSize({ width, height });
      await noOverflow(p, language + ' words ' + width, ['.table', '#list > .prow']);
      const cut = await p.locator('.pname-row').evaluateAll(list => list.filter(el => el.querySelector('strong').scrollWidth > el.querySelector('strong').clientWidth || el.scrollWidth > el.clientWidth).map(el => el.textContent));
      // With three marks beside the name the smallest window may shorten the name.
      if (!query || width > 480) assert.deepEqual(cut, [], language + ' ' + width);
      assert.match(await row(p, HTPC).locator('.key-chip').getAttribute('data-tip'), /Tailscale/);
      await shot(p, 'words-' + language + '-' + theme + '-' + width + (query ? '-marks' : ''));
    }
    await p.setViewportSize({ width: 960, height: 640 });
    await p.locator('#lf-btn').click();
    assert.equal(await p.locator('.lf-tier-opt[data-tier=normal]').innerText(), await text('차단·승인 필요 제외'));
    assert.deepEqual(await p.locator('.lf-tier-opt').evaluateAll(list => list.filter(el => el.scrollWidth > el.clientWidth || el.scrollHeight > el.clientHeight + 1).map(el => el.textContent)), [], language);
    await shot(p, 'words-filter-' + language + '-' + theme);
    await p.keyboard.press('Escape');
    await p.keyboard.press('F1');
    await p.locator('.dlg').waitFor();
    assert.doesNotMatch(await p.locator('body').innerText(), /DERP|P2P|TS 키|TS key/);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* A screen reader hears the same as the row shows: reachable or not, status, rules and why it failed. */
async function spokenRows(browser) {
  const query = '&qaconnect=30&locked=' + [OFFICE] + '&viewOnly=' + [HTPC] + '&rules=' + [OFFICE + ':blocked', STUDY + ':trusted', HTPC + ':alwaysApprove'];
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, query }), async p => {
    const said = peer => row(p, peer).getAttribute('aria-label');
    const say = async (name, ...texts) => [name, ...await p.evaluate(texts => texts.map(text => TD.t(text)), texts)].join(', ');
    assert.equal(await said(OFFICE), await say('OFFICE-DESKTOP', '온라인 · 직접', '무인', '차단 · 잠금'));
    assert.equal(await said(STUDY), await say('STUDY-LAPTOP', '온라인 · 중계', '화면 잠김', '신뢰'));
    assert.equal(await said(HTPC), await say('MEDIA-HTPC', '온라인 · 직접', '무인', '항상 승인', '보기 전용으로 제한') + ', ' + await p.evaluate(() => TD.t('Tailscale 로그인 {days}일 후 만료', { days: 5 })));
    assert.equal(await said(PARENTS), await say('PARENTS-PC', '온라인 · 중계'));
    assert.equal(await said(NAS), await say('OLD-WIN10-NAS', '오프라인', 'Tailscale 로그인 만료됨'));
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' ? new Promise((_, reject) => { window.refuse = () => reject('[td:auth.noModes] refused'); }) : invoke(cmd, args));
    });
    await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
    await p.locator('.connect .dlg-f .primary').click();
    await p.waitForFunction(() => window.refuse);
    assert.equal(await said(PARENTS), await say('PARENTS-PC', '온라인 · 중계', '연결 중'));
    await p.evaluate(() => refuse());
    await row(p, PARENTS).locator('.sub-err').waitFor();
    assert.equal(await said(PARENTS), await say('PARENTS-PC', '온라인 · 중계', '실패', '상대 PC에 사용할 수 있는 인증 방식이 없습니다 · 상대 PC의 설정 › 원격 수신 보안을 확인하세요'));
    // An outdated list does not say "online".
    await p.evaluate(() => { TD.ipc.refreshPeers = () => Promise.reject('no answer'); });
    await p.locator('#refresh').click();
    await p.locator('#notice').waitFor();
    assert.equal(await said(STUDY), ['STUDY-LAPTOP', await row(p, STUDY).locator('.path').textContent(), ...(await say('', '화면 잠김', '신뢰')).split(', ').slice(1)].join(', '));
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* Remote access is off (the default): the start screen says so in words, and leads to the setting. */
async function hostOff(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, theme: language === 'en' ? 'light' : 'dark', query: '&selfip=100.100.100.100' }), async p => {
    const off = p.locator('#self-off'), text = await p.evaluate(() => TD.t('원격 허용 꺼짐'));
    assert.equal(await off.isVisible(), false, 'nothing to say while it is on');
    await p.evaluate(() => { document.documentElement.dataset.shell = 'tauri'; TD.mock.simulateHostStop(); });
    await off.waitFor();
    await clearToasts(p);
    for (const [width, height] of [[960, 640], [745, 480], [720, 440], [640, 440]]) {
      await p.setViewportSize({ width, height });
      assert.equal(await off.innerText(), text, language + ' ' + width);
      const clear = await p.evaluate(() => {
        const box = document.querySelector('#self').getBoundingClientRect(), text = document.querySelector('#self-off');
        return [text.scrollWidth <= text.clientWidth + 1, box.right <= document.querySelector('.td-tools').getBoundingClientRect().left];
      });
      assert.deepEqual(clear, [true, true], language + ' ' + width);
      await shot(p, 'host-off-' + language + '-' + width);
    }
    assert((await p.locator('#self').getAttribute('aria-label')).includes('100.100.100.100, ' + text));
    // The longest text of this place, also beside the timer: whole from 640px on, and never wider than the window.
    for (const timer of [false, true]) {
      await p.evaluate((at) => TD.mock.simulateUnchecked(true, { enabled: true, hostDisarmAtUnix: at }), timer ? Math.floor(Date.now() / 1000) + 35000 : null);
      await p.waitForFunction((t) => document.querySelector('#self-off').textContent.endsWith(TD.t('확인할 수 없음')) && document.querySelector('#disarm-chip').hidden === !t, timer);
      // Below 850px the timer has no room beside this text. How long is left is still said here.
      const left = await p.evaluate(() => [document.querySelector('#disarm-chip').textContent, document.querySelector('#self').dataset.tip, document.querySelector('#self').getAttribute('aria-label')]);
      const label = await p.evaluate(() => TD.t('자동 해제 {time}', { time: '' }).trim());
      if (timer) assert(left[0].includes(label) && /\d\d:\d\d/.test(left[0]) && left[1].split('\n').includes(left[0]) && left[2].endsWith(', ' + left[0]), language + ' ' + left);
      else assert(!left[1].includes(label) && !left[2].includes(label), language + ' ' + left);
      for (const width of [1100, 1061, 1060, 960, 901, 900, 851, 850, 801, 800, 745, 720, 640, 480]) {
        await p.setViewportSize({ width, height: 480 });
        assert.deepEqual(await p.evaluate(() => {
          const text = document.querySelector('#self-off'), box = (at) => document.querySelector(at).getBoundingClientRect();
          return { whole: text.scrollWidth <= text.clientWidth + 1, clear: box('#self').right <= box('.td-tools').left, inside: document.documentElement.scrollWidth <= innerWidth, search: innerWidth < 720 || box('.td-find').width >= 90 };
        }), { whole: width >= 640, clear: true, inside: true, search: true }, [language, width, timer].join(' '));
      }
    }
    // On, but nobody can connect: the words fit here too.
    await p.evaluate(() => { TD.mock.simulateUnchecked(false, { enabled: true, hostDisarmAtUnix: null }); TD.mock.simulateNotReceiving('port'); });
    await p.waitForFunction(() => document.querySelector('#self-off').textContent === TD.t('연결을 받지 못함'));
    for (const width of [960, 745, 720, 640, 360]) {
      await p.setViewportSize({ width, height: 480 });
      const [whole, clear] = await p.evaluate(() => { const text = document.querySelector('#self-off'); return [text.scrollWidth <= text.clientWidth + 1, document.querySelector('#self').getBoundingClientRect().right <= document.querySelector('.td-tools').getBoundingClientRect().left]; });
      assert.deepEqual([width < 640 || whole, clear], [true, true], language + ' ' + width);
      await shot(p, 'not-receiving-' + language + '-' + width);
    }
    await p.setViewportSize({ width: 960, height: 640 });
    await p.evaluate(() => TD.mock.simulateNotReceiving(null));
    await p.evaluate(() => { TD.mock.simulateUnchecked(false); TD.mock.simulateHostStop(); });
    await p.waitForFunction((t) => document.querySelector('#self-off').textContent === t, text);
    // By mouse and by keyboard.
    await p.locator('#self').click();
    await p.locator('#tab-host[aria-selected="true"]').waitFor();
    await p.keyboard.press('Escape');
    await p.locator('#settings-panel').waitFor({ state: 'detached' });
    await p.locator('#self').focus();
    await p.keyboard.press('Enter');
    await p.locator('#tab-host[aria-selected="true"]').waitFor();
    await p.keyboard.press('Escape');
    await p.locator('#settings-panel').waitFor({ state: 'detached' });
    assert.equal(await p.evaluate(() => document.activeElement.id), 'self');
    // Turning it on there takes the words away.
    await p.locator('#self').click();
    await p.locator('#sw-host').click();
    await off.waitFor({ state: 'hidden' });
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* One icon, one meaning: seeing only, limiting a PC to seeing, a locked screen and a locked connection all look different. */
async function distinctIcons(browser) {
  const icon = async place => (await place.locator('.ico').first().getAttribute('class')).split(' ').find(name => name.startsWith('i-'));
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, theme: language === 'en' ? 'light' : 'dark', query: '&locked=' + [STUDY] + '&viewOnly=' + [STUDY] }), async p => {
    const locked = await p.evaluate(() => TD.t('화면 잠김'));
    assert.equal(await row(p, STUDY).locator('.state .st-t').innerText(), locked);
    const seen = {
      screenLocked: await icon(row(p, STUDY).locator('.state')),
      connectionLocked: await icon(row(p, STUDY).locator('.acc-chip')),
      limited: await icon(row(p, STUDY).locator('.vo-chip')),
      viewOnlyConnect: await icon(p.locator('[data-fk="' + STUDY + ':eye"]')),
      connect: await icon(p.locator('[data-fk="' + STUDY + ':connect"]')),
    };
    assert.equal(new Set(Object.values(seen)).size, 5, JSON.stringify(seen));
    // The row menu and the device list use the same pictures for the same things.
    await openMenu(p, STUDY);
    await shot(p, 'icons-menu-' + language);
    assert.equal(await icon(p.locator('#ctx-lock')), seen.connectionLocked);
    assert.equal(await icon(p.locator('#ctx-viewonly')), seen.limited);
    await p.keyboard.press('Escape');
    await p.evaluate(() => TD.settings.open('devices'));
    await p.locator('#peer-lock-' + STUDY).waitFor();
    assert.equal(await icon(p.locator('#peer-lock-' + STUDY)), seen.connectionLocked);
    assert.equal(await icon(p.locator('#peer-viewonly-' + STUDY)), seen.limited);
    await shot(p, 'icons-devices-' + language);
    await p.keyboard.press('Escape');
    await p.locator('#settings-panel').waitFor({ state: 'detached' });
    // The help names every one of them once.
    await p.keyboard.press('F1');
    const help = await p.locator('.guide-row').evaluateAll(list => list.map(el => [[...el.querySelector('.ico')?.classList || []].find(name => name.startsWith('i-')), el.querySelector('strong').textContent]));
    assert.deepEqual(help.filter(([name]) => name === seen.screenLocked).map(([, title]) => title), [locked]);
    for (const name of [seen.connectionLocked, seen.limited]) assert.equal(help.filter(item => item[0] === name).length, 1);
    await shot(p, 'icons-help-' + language);
    // Every icon picture exists.
    const missing = await p.evaluate(async () => {
      const urls = [...document.styleSheets].filter(sheet => sheet.href?.endsWith('/icons.css')).flatMap(sheet => [...sheet.cssRules]).flatMap(rule => [...rule.cssText.matchAll(/url\("([^"]+)"\)/g)].map(match => match[1]));
      const bad = await Promise.all([...new Set(urls)].map(url => new Promise(done => { const image = new Image(); image.onload = () => done(null); image.onerror = () => done(url); image.src = new URL(url, location.origin + '/styles/icons.css'); })));
      return urls.length ? bad.filter(Boolean) : ['no icons'];
    });
    assert.deepEqual(missing, []);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
}

/* ---------- 9. Four locales, light and dark ---------- */
async function locales(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) for (const theme of ['dark', 'light']) {
    const tag = language + '-' + theme;
    const query = '&locked=' + [OFFICE, PARENTS, NAS] + '&rules=' + [STUDY + ':alwaysApprove', HTPC + ':blocked', PARENTS + ':alwaysApprove', NAS + ':blocked'];
    await scenario(launcher(browser, { language, theme, query }), async p => {
      assert.equal(await p.evaluate(() => TD.i18n.lang), language);
      // All five badges, each readable in full at the default size.
      const labels = await p.locator('.acc-t').allInnerTexts();
      assert.equal(new Set(labels).size, 5, tag);
      assert.deepEqual(await p.locator('.pname-row').evaluateAll(list => list.filter(el => el.scrollWidth > el.clientWidth).map(el => el.textContent)), [], tag + ' badge cut off');
      for (const [width, height] of [[960, 640], [720, 440], [480, 480]]) {
        await p.setViewportSize({ width, height });
        await openMenu(p, PARENTS);
        await noOverflow(p, tag + ' menu ' + width, ['#row-ctx', '#row-ctx button', '.table']);
        assert.ok(await menu(p).evaluate(el => el.getBoundingClientRect().bottom <= innerHeight), tag);
        await shot(p, 'menu-' + tag + '-' + width);
        await p.locator('#ctx-rule').click();
        await noOverflow(p, tag + ' open menu ' + width, ['#row-ctx', '#row-ctx button', '.table']);
        assert.ok(await menu(p).evaluate(el => el.getBoundingClientRect().bottom <= innerHeight), tag);
        await shot(p, 'menu-open-' + tag + '-' + width);
        await p.keyboard.press('Escape');
        await settings(p);
        await noOverflow(p, tag + ' settings ' + width, ['#settings-panel', '#default-inbound-policy', '#no-trusted-warning', '#peer-rules', '#peer-rules .kv', '#peer-rules .val', '#peer-filter', '#remembered-devices']);
        if (width === 720) { await p.locator('#peer-rules').scrollIntoViewIfNeeded(); await shot(p, 'settings-' + tag); }
        await p.keyboard.press('Escape');
      }
      await p.setViewportSize({ width: 960, height: 640 });
      // Walk every message once.
      await row(p, PARENTS).locator('.cell-name').dblclick();
      await p.locator('.toasts .toast.warn').waitFor();
      const accessLabel = () => chip(p, PARENTS).locator('.acc-t').innerText();
      for (const id of ['ctx-block', 'ctx-default', 'ctx-trust', 'ctx-lock', 'ctx-default', 'ctx-approve', 'ctx-lock']) {
        await clearToasts(p);
        await pick(p, PARENTS, id);
        await p.locator('.toasts .toast.ok').waitFor();
        if ((await rules(p))[PARENTS] === 'trusted') labels.push(await accessLabel());
      }
      assert.equal(new Set(labels).size, 7, tag);
      for (const id of ['ctx-approve', 'ctx-block']) {
        await p.evaluate(async peer => { await TD.ipc.setPeerInboundPolicy(peer, 'default'); TD.mock.simulateHost(peer, { auth: 'pin' }); }, STUDY);
        await clearToasts(p);
        await pick(p, STUDY, id);
        await p.locator('.toasts .toast.ok').waitFor();
      }
      await settings(p);
      for (const value of ['alwaysApprove', 'allowlistOnly']) {
        await setDefault(p, value);
        for (const [width, height] of [[960, 640], [480, 480]]) {
          await p.setViewportSize({ width, height });
          await noOverflow(p, tag + ' ' + value + ' ' + width, ['#settings-panel', '#default-inbound-policy', '#no-trusted-warning', '#peer-rules .kv', '#peer-rules .val']);
        }
        await p.setViewportSize({ width: 960, height: 640 });
      }
      await p.locator('#no-trusted-warning').waitFor();
      await shot(p, 'allowlist-' + tag);
      for (const peer of Object.keys(await rules(p))) await setPolicy(p, peer, 'default');
      for (const peer of await locked(p)) {
        await p.locator('#peer-lock-' + peer).click();
        await p.locator('[data-row="peer-' + peer + '"] .bdg').waitFor({ state: 'detached' });
      }
      await p.locator('#peer-filter-ruled').click();
      await p.locator('#peer-list .rule-empty').waitFor();
      const untranslated = await p.evaluate(() => {
        const codes = ['peer.outboundLocked', 'peer.policyUnavailable'];
        for (const code of codes) TD.ipc.errText('[td:' + code + '] detail');
        TD.t('수신 규칙');
        return [TD.i18n.missing, codes.filter(code => !TD.i18n.LANGS.every(lang => TD.i18n.has(TD.i18n.CODES[code], lang)))];
      });
      assert.deepEqual(untranslated, [[], []], tag);
      if (language !== 'ko') assert.doesNotMatch(labels.join(), /[가-힣]/, tag);
    });
  }
}

/* ---------- PIN against a host that requires approval ---------- */
const PIN_FALLBACK = '상대 PC가 승인 확인을 요구해 승인 요청을 보냈습니다';
const VERSION_HINT = /버전|version|版本|バージョン/i;
const pinFallback = async browser => {
  // Record every connection stage, and keep viewer windows from opening.
  const prepare = p => p.evaluate(async () => {
    window.stages = [];
    await TD.ipc.listen(TD.ipc.EVENTS.connectStage, ev => window.stages.push([ev.stage, ev.timeoutSecs ?? null]));
    window.open = () => null;
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => (cmd === 'open_viewer_window' ? Promise.resolve(true) : invoke(cmd, args));
  });
  const connectWithPin = async p => {
    await p.locator('[data-fk="' + PARENTS + ':connect"], [data-fk="' + PARENTS + ':retry"]').click();
    const pin = p.locator('.connect input[type=password]');
    if (!await pin.isVisible()) await p.locator('.connect .conn-mode [role=switch]').click();
    await pin.fill('482913');
    await p.locator('.connect .dlg-f .primary').click();
  };
  const stages = p => p.evaluate(() => window.stages);
  const visible = p => p.evaluate(() => document.body.innerText);

  for (const query of ['&rules=' + PARENTS + ':alwaysApprove', '&inbound=alwaysApprove']) {
    await scenario(launcher(browser, { query: query + '&qaconnect=2500' }), async p => {
      await prepare(p);
      await connectWithPin(p);
      // The row waits for approval with the full countdown, and one notice says why.
      await toast(p, 'PARENTS-PC · ' + PIN_FALLBACK);
      await row(p, PARENTS).locator('.prog').waitFor();
      assert.match(await badge(p, PARENTS).innerText(), /^승인 대기 · 0:(30|2\d)$/);
      assert.equal((await toasts(p)).length, 1);
      assert.doesNotMatch(await visible(p), VERSION_HINT);
      await shot(p, 'pin-fallback');
      // Cancelling works as for any other approval request.
      await p.locator('[data-fk="' + PARENTS + ':cancel"]').click();
      await row(p, PARENTS).locator('.state.busy').waitFor({ state: 'detached' });
      await clearToasts(p);
      await p.evaluate(() => { window.stages.length = 0; });
      // Once approved, the same attempt connects.
      await connectWithPin(p);
      await waitState(p, PARENTS, '연결됨');
      assert.deepEqual(await stages(p), [['dialing', null], ['fingerprint', null], ['handshaking', null], ['approvalRequired', 30], ['approvalSent', 30], ['opening', null]]);
      assert.doesNotMatch(await visible(p), VERSION_HINT);
    });
  }
  // A host that accepts the PIN is asked for nothing else.
  await scenario(launcher(browser), async p => {
    await prepare(p);
    await connectWithPin(p);
    await waitState(p, PARENTS, '연결됨');
    assert.deepEqual((await stages(p)).map(([stage]) => stage), ['dialing', 'fingerprint', 'handshaking', 'pinVerifying', 'opening']);
    assert(!(await toasts(p)).some(text => text.includes(PIN_FALLBACK)));
  });
  // The notice and both refusals are translated, and none of them blames the app version.
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, query: '&rules=' + PARENTS + ':alwaysApprove&qaconnect=2500' }), async p => {
    await prepare(p);
    const notice = 'PARENTS-PC · ' + await p.evaluate(text => TD.t(text), PIN_FALLBACK);
    await connectWithPin(p);
    await toast(p, notice);
    await noOverflow(p, language, ['.toasts .toast']);
    await p.locator('[data-fk="' + PARENTS + ':cancel"]').click();
    await row(p, PARENTS).locator('.state.busy').waitFor({ state: 'detached' });
    const texts = [notice];
    for (const code of ['auth.pinUnavailable', 'auth.modeUnavailable']) {
      await clearToasts(p);
      await p.evaluate(code => {
        const invoke = TD.mock.invoke;
        TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' ? Promise.reject('[td:' + code + '] Host refused the mode') : invoke(cmd, args));
      }, code);
      await connectWithPin(p);
      const text = await p.evaluate(code => TD.t(TD.i18n.CODES[code]), code);
      await p.waitForFunction(text => [...document.querySelectorAll('.toasts .toast.err .toast-message')].some(el => el.textContent.endsWith(text)), text);
      assert.doesNotMatch(await visible(p), VERSION_HINT);
      texts.push(text);
    }
    assert.equal(new Set(texts).size, 3);
    if (language !== 'ko') assert.doesNotMatch(texts.join(), /[가-힣]/, language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
};

/* A PC that wants PIN + OTP: the PIN is typed once and kept for that attempt only; later the right fields are there at once. */
const pinAndOtp = async browser => {
  const PIN = '739154', KIND = 'td.signInKind';
  const auth = p => p.locator('.auth-client-modal'), first = p => p.locator('.dlg.connect');
  const pinField = dlg => dlg.locator('input[type=password]'), otpField = dlg => dlg.locator('input[inputmode=numeric][type=text]');
  const kind = (p, peer = PARENTS) => p.evaluate(([key, peer]) => TD.peerSetting(key, peer) ?? null, [KIND, peer]);
  // An open hint would take the first Esc.
  const esc = async p => { await p.mouse.move(1, 1); await p.waitForFunction(() => !document.querySelector('#td-tip.is-open')); await p.keyboard.press('Escape'); };
  const said = [];
  const SAVED = { devices: { host: { enabled: true, devices: [] }, remembered: [{ id: 'saved', peerId: PARENTS, peerName: 'PC', viewOnly: false, expiresAtUnix: Math.floor(Date.now() / 1000) + 3600 }] }, query: '&remember=1' };
  const run = (policy, steps, opts = {}) => scenario(launcher(browser, opts), async p => {
    p.on('console', m => said.push(m.text()));
    await p.evaluate(([policy, peers]) => {
      TD.mock.peerAuthPolicy = Object.fromEntries(peers.map(peer => [peer, policy]));
      window.sent = []; window.answers = []; window.kept = []; window.limits = new Map();
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => {
        if (cmd !== 'connect_peer') return invoke(cmd, args);
        const { peerId, mode, pin, otpCode } = args.request;
        sent.push({ peerId, mode, pin, otpCode });
        return answers.length ? answers.shift()(() => invoke(cmd, args)) : invoke(cmd, args);
      };
      // Every PIN that is still kept has its time limit running.
      const set = window.setTimeout, clear = window.clearTimeout;
      window.setTimeout = (fn, ms, ...rest) => { const id = set(fn, ms, ...rest); if (ms === 120000) limits.set(id, fn); return id; };
      window.clearTimeout = id => { limits.delete(id); clear(id); };
    }, [policy, [PARENTS, OFFICE, STUDY]]);
    await steps(p);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), []);
  });
  const open = async (p, peer = PARENTS) => { await p.locator('[data-fk="' + peer + ':connect"], [data-fk="' + peer + ':retry"]').click(); await first(p).waitFor(); };
  const lock = (p, on) => p.evaluate(([peer, on]) => TD.ipc.setPeerLocked(peer, on), [PARENTS, on]);
  const go = dlg => dlg.locator('.dlg-f .primary').click();
  const typePin = async p => {
    await open(p);
    if (await p.locator('.connect .switch').getAttribute('aria-checked') !== 'true') await p.locator('.connect .switch').click();
    await pinField(first(p)).fill(PIN);
  };
  const askOtp = async p => {
    await typePin(p);
    await go(first(p));
    await auth(p).waitFor();
    // The caller's own handle, only to see whether the PIN is gone.
    assert.equal(await p.evaluate(() => limits.size), 1, 'the PIN is kept');
  };
  const gone = async (p, how) => {
    assert.equal(await p.evaluate(() => limits.size), 0, 'no PIN is left after ' + how);
    const seen = await p.evaluate(() => JSON.stringify([{ ...localStorage }, { ...sessionStorage }, document.documentElement.outerHTML, [...document.querySelectorAll('input')].map(x => x.value)]));
    assert.equal(seen.includes(PIN), false, how);
  };

  // First connection: only the six digits are asked for, and the other choices stay.
  await run('pinAndTotp', async p => {
    await typePin(p);
    assert.equal(await otpField(first(p)).isVisible(), false, 'nothing is known about this PC yet');
    await p.locator('.connect .conn-layout [data-v=split]').click();
    await p.locator('#remember-viewer').check();
    await go(first(p));
    await auth(p).waitFor();
    assert.equal(await pinField(auth(p)).isVisible(), false);
    assert.equal(await otpField(auth(p)).evaluate(el => el === document.activeElement), true);
    assert.equal(await auth(p).locator('.auth-pin-kept').isVisible(), true);
    // A note, not an error: the PIN was not refused.
    assert.equal(await auth(p).locator('.auth-err-line').isVisible(), false);
    assert.equal(await auth(p).locator('[data-role=pin-kept-note]').innerText(), '상대 PC는 6자리 OTP 인증이 필요합니다');
    assert.equal(await auth(p).locator('[data-role=remember-device] input').isChecked(), true);
    assert.equal(await auth(p).locator('.conn-layout [data-v=split]').getAttribute('aria-pressed'), 'true');
    const seen = await p.evaluate(() => JSON.stringify([{ ...localStorage }, { ...sessionStorage }, document.documentElement.outerHTML, [...document.querySelectorAll('input')].map(x => x.value)]));
    assert.equal(seen.includes(PIN), false, 'the kept PIN is nowhere on the page');
    // A code that is no code sends nothing and keeps the PIN.
    await otpField(auth(p)).fill('12');
    await go(auth(p));
    assert.equal(await auth(p).locator('.auth-pin-kept').isVisible(), true);
    await otpField(auth(p)).fill('123 456');
    await go(auth(p));
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.deepEqual(await p.evaluate(() => sent), [{ peerId: PARENTS, mode: 'unattendedPin', pin: PIN, otpCode: null }, { peerId: PARENTS, mode: 'unattendedPin', pin: PIN, otpCode: '123456' }]);
    await gone(p, 'it was sent');
    assert.equal(await kind(p), 'PinAndTotp');
  });

  // Every way out of the window forgets the PIN.
  await run('pinAndTotp', async p => {
    const text = key => p.evaluate(key => TD.t(key), key);
    for (const [how, close] of [
      ['cancel', async () => auth(p).getByRole('button', { name: await text('취소'), exact: true }).click()],
      ['Esc', async () => { await esc(p); }],
      ['close', () => auth(p).locator('.dlg-x').click()],
      ['a press beside it', () => p.mouse.click(20, 320)],
      ['the request for approval', async () => { await p.evaluate(() => answers.push(() => Promise.reject('Connection declined'))); await auth(p).locator('.auth-client-foot > .btn.ghost.sm').click(); }],
    ]) {
      await p.evaluate(key => localStorage.removeItem(key), KIND);
      await askOtp(p);
      await close().catch(e => { throw new Error(how + ': ' + e.message); });
      await auth(p).waitFor({ state: 'detached', timeout: 4000 }).catch(() => { throw new Error('still open after ' + how); });
      await gone(p, how);
    }
    for (const [how, act] of [
      ['the other tab', async () => { await auth(p).locator('[data-cmode=otc]').click(); await auth(p).locator('[data-cmode=unattended]').click(); }],
      ['typing it again', async () => auth(p).getByRole('button', { name: await text('PIN 다시 입력'), exact: true }).click()],
      ['the time limit', () => p.evaluate(() => [...limits.values()][0]())],
      ['a lock of the PC', () => lock(p, true)],
    ]) {
      await p.evaluate(key => localStorage.removeItem(key), KIND);
      await askOtp(p);
      await act();
      await pinField(auth(p)).waitFor();
      assert.equal(await auth(p).locator('.auth-pin-kept').isVisible(), false);
      assert.equal(await auth(p).locator('[data-role=pin-kept-note]').isVisible(), false);
      assert.equal(await auth(p).locator('.auth-err-line').isVisible(), how === 'the time limit' || how === 'a lock of the PC', how);
      await gone(p, how);
      // Both are needed again.
      const before = await p.evaluate(() => sent.length);
      await otpField(auth(p)).fill('123456');
      await go(auth(p));
      assert.equal(await p.evaluate(() => sent.length), before, how);
      await esc(p);
      if (how === 'a lock of the PC') await lock(p, false);
    }
  });

  // While the PC is asked: cancel, a lock and another PC. A late answer opens nothing.
  await run('pinAndTotp', async p => {
    for (const [how, act] of [
      ['cancel', () => p.locator('[data-peer="' + PARENTS + '"] [data-fk="' + PARENTS + ':cancel"]').click()],
      ['another PC', async () => { await open(p, OFFICE); await esc(p); }],
      ['a lock of the PC', () => lock(p, true)],
    ]) {
      await p.evaluate(key => { localStorage.removeItem(key); answers.push(() => new Promise((_, no) => { window.late = no; })); }, KIND);
      await typePin(p);
      await go(first(p));
      await p.waitForFunction(() => window.late && limits.size === 1);
      await act();
      await p.waitForFunction(() => limits.size === 0, null, { timeout: 5000 }).catch(() => {});
      await gone(p, how + ' while connecting');
      await p.evaluate(() => { late('[td:otp_required] x'); window.late = null; });
      if (how === 'cancel') { await p.waitForTimeout(150); assert.equal(await auth(p).count(), 0); }
      else { await auth(p).waitFor(); assert.equal(await pinField(auth(p)).isVisible(), true, how); await esc(p); }
    }
  });
  // Any other answer forgets it too.
  await run('pinOnly', async p => {
    for (const answer of ['Connection declined', '[td:tofu.mismatch] x', '[td:totp_only_required] x', '[td:auth.pinRequired] x', 'Hello timeout']) {
      await p.evaluate(answer => answers.push(() => Promise.reject(answer)), answer);
      await typePin(p);
      await go(first(p));
      await p.waitForFunction(() => limits.size === 0 && !document.querySelector('.prow.busy'));
      await gone(p, answer);
      if (await auth(p).count()) assert.equal(await auth(p).locator('.auth-pin-kept').count(), 0);
      while (await p.evaluate(() => TD.dialogOpen())) await p.evaluate(() => TD.closeTopDialog());
      await p.evaluate(key => localStorage.removeItem(key), KIND);
    }
  });

  // A refusal does not say which of the two was wrong, and both are asked for again.
  await run('pinAndTotp', async p => {
    await askOtp(p);
    await p.evaluate(() => answers.push(() => Promise.reject('Connection declined')));
    await otpField(auth(p)).fill('123456');
    await go(auth(p));
    const retry = p.locator('.toasts .toast .btn', { hasText: '다시 시도' });
    await retry.waitFor();
    assert.doesNotMatch(await p.locator('.toasts').innerText(), /PIN|OTP/);
    await gone(p, 'the refusal');
    await retry.click();
    await first(p).waitFor();
    for (const field of [pinField(first(p)), otpField(first(p))]) { assert.equal(await field.isVisible(), true); assert.equal(await field.inputValue(), ''); }
    // From now on one window is enough.
    await pinField(first(p)).fill(PIN);
    await go(first(p));
    assert.equal(await p.locator('.connect .err-msg').innerText(), '6자리 OTP 코드를 입력하세요');
    await otpField(first(p)).fill('654321');
    await otpField(first(p)).press('Enter');
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.deepEqual(await p.evaluate(() => sent.at(-1)), { peerId: PARENTS, mode: 'unattendedPin', pin: PIN, otpCode: '654321' });
    assert.equal(await p.evaluate(() => sent.length), 3);
    await gone(p, 'both were sent together');
  });

  // OTP alone: the PIN is of no use there, and the next window asks for the digits only.
  await run('totpOnly', async p => {
    await typePin(p);
    await go(first(p));
    await auth(p).waitFor();
    assert.equal(await pinField(auth(p)).count(), 0);
    await gone(p, 'OTP only');
    assert.equal(await kind(p), 'TotpOnly');
    await esc(p);
    await open(p);
    assert.equal(await pinField(first(p)).isVisible(), false);
    assert.equal(await otpField(first(p)).evaluate(el => el === document.activeElement), true);
    await otpField(first(p)).fill('123456');
    await go(first(p));
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.deepEqual(await p.evaluate(() => sent.at(-1)), { peerId: PARENTS, mode: 'totpOnly', pin: null, otpCode: '123456' });
    assert.equal(await kind(p), 'TotpOnly');
  });

  // What is stored can be wrong. Nobody is stuck with it.
  const store = (p, value, peer = PARENTS) => p.evaluate(([key, peer, value]) => TD.savePeerSetting(key, peer, value), [KIND, peer, value]);
  await run('pinOnly', async p => {
    await store(p, 'TotpOnly');
    await open(p);
    await otpField(first(p)).fill('123456');
    await go(first(p));
    await toast(p, '상대 PC의 인증 방식이 바뀌었습니다 · 다시 선택하세요');
    await first(p).waitFor();
    assert.equal(await kind(p), null);
    assert.equal(await otpField(first(p)).isVisible(), false);
    await esc(p);
    await p.evaluate(() => answers.push(() => Promise.reject('[td:auth.pinUnavailable] x')));
    await store(p, 'PinAndTotp');
    await open(p);
    await pinField(first(p)).fill(PIN); await otpField(first(p)).fill('123456');
    await go(first(p));
    await p.waitForFunction(key => !(JSON.parse(localStorage.getItem(key)) || {}).rP5m2DCNTRL, KIND);
    // Someone without the authenticator any more gets in with the PIN alone.
    for (const stored of ['TotpOnly', 'PinAndTotp']) {
      await store(p, stored);
      await open(p);
      await p.locator('#conn-pin-only').click();
      assert.equal(await otpField(first(p)).isVisible(), false);
      assert.equal(await p.locator('#conn-pin-only').isVisible(), false);
      if (stored === 'PinAndTotp') break;
      await esc(p);
    }
    await pinField(first(p)).fill(PIN);
    await go(first(p));
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.deepEqual(await p.evaluate(() => sent.at(-1)), { peerId: PARENTS, mode: 'unattendedPin', pin: PIN, otpCode: null });
    assert.equal(await kind(p), 'PinOnly', 'the PC takes the PIN alone now');
  });
  await run('totpOnly', async p => {
    await store(p, 'PinAndTotp');
    await open(p);
    await pinField(first(p)).fill(PIN); await otpField(first(p)).fill('123456');
    await go(first(p));
    await auth(p).waitFor();
    assert.equal(await pinField(auth(p)).count(), 0);
    assert.equal(await kind(p), 'TotpOnly');
  });
  // An approval that the PC asked for instead tells nothing about the kind.
  await run('pinOnly', async p => {
    await store(p, 'PinAndTotp');
    await p.evaluate(peer => answers.push(go => { TD.mock.emit('tailnet://connect-stage', { peerId: peer, stage: 'approvalRequired', timeoutSecs: 30 }); return go(); }), PARENTS);
    await open(p);
    await p.locator('#conn-pin-only').click();
    await pinField(first(p)).fill(PIN);
    await go(first(p));
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.equal(await kind(p), 'PinAndTotp');
  });
  // A PC that takes only the PIN: the switch is on from the second time. Only the way is kept, and only as long as it works.
  await run('pinOnly', async p => {
    const live = '#list > .prow[data-peer="' + PARENTS + '"].live';
    const on = () => p.locator('.connect .switch').getAttribute('aria-checked');
    const end = async () => { await p.evaluate(peer => TD.ipc.disconnectSession(TD.launcherState().rows.find(r => r.id === peer).sessionId), PARENTS); await p.waitForFunction(live => !document.querySelector(live), live); };
    const byPin = async () => { await pinField(first(p)).fill(PIN); await go(first(p)); };
    await open(p);
    assert.equal(await on(), 'false', 'nothing is known yet');
    await p.locator('.connect .switch').click();
    await byPin();
    await p.locator(live).waitFor();
    assert.equal(await kind(p), 'PinOnly');
    await gone(p, 'a connection by PIN');
    await end();
    await open(p);
    assert.deepEqual([await on(), await pinField(first(p)).isVisible(), await otpField(first(p)).isVisible(), await p.locator('#conn-pin-only').isVisible()], ['true', true, false, false]);
    assert.equal(await pinField(first(p)).evaluate(el => el === document.activeElement && el.value === ''), true);
    assert.equal(await p.locator('.connect .dlg-f .primary').innerText(), 'PIN으로 연결');
    // What says nothing about the PIN leaves it.
    await p.evaluate(() => answers.push(() => Promise.reject('Hello timeout')));
    await byPin();
    await p.waitForFunction(peer => TD.launcherState().rows.find(r => r.id === peer).phase === 'failed', PARENTS);
    assert.equal(await kind(p), 'PinOnly');
    // Refused: the window is the usual one again.
    for (const error of ['Connection declined', '[td:auth.pinUnavailable] x', '[td:auth.modeUnavailable] x', '[td:auth.noModes] Connection declined']) {
      await store(p, 'PinOnly');
      await p.evaluate(error => answers.push(() => Promise.reject(error)), error);
      const before = await p.evaluate(() => sent.length);
      await open(p);
      await byPin();
      await p.waitForFunction(before => sent.length > before, before);
      await p.waitForFunction(peer => TD.launcherState().rows.find(r => r.id === peer).phase === 'failed', PARENTS);
      assert.equal(await kind(p), null, error);
      await open(p);
      assert.equal(await on(), 'false', error);
      await esc(p);
    }
    // The PC wants another way now.
    for (const [code, want] of [['otp_required', 'PinAndTotp'], ['totp_only_required', 'TotpOnly']]) {
      await store(p, 'PinOnly');
      await p.evaluate(code => answers.push(() => Promise.reject('[td:' + code + '] x')), code);
      await open(p);
      await byPin();
      await auth(p).waitFor();
      assert.equal(await kind(p), want);
      await esc(p);
      await auth(p).waitFor({ state: 'detached' });
    }
    // Somebody approved instead: asked for by the user, or by the PC.
    for (const asked of [true, false]) {
      await store(p, 'PinOnly');
      await open(p);
      if (asked) { await p.locator('.connect .switch').click(); await go(first(p)); }
      else {
        await p.evaluate(peer => answers.push(go => { TD.mock.emit('tailnet://connect-stage', { peerId: peer, stage: 'approvalRequired', timeoutSecs: 30 }); return go(); }), PARENTS);
        await byPin();
      }
      await p.locator(live).waitFor();
      assert.equal(await kind(p), null, String(asked));
      await end();
    }
    await gone(p, 'all of them');
  });
  // An old PC takes no OTP at all. Then nothing is stored any more, whichever of the two was sent.
  await run('pinAndTotp', async p => {
    await store(p, 'PinAndTotp');
    await p.evaluate(() => answers.push(() => Promise.reject('[td:totp_unsupported] x')));
    await open(p);
    await pinField(first(p)).fill(PIN); await otpField(first(p)).fill('123456');
    await go(first(p));
    await toast(p, '상대 PC의 인증 방식이 바뀌었습니다 · 다시 선택하세요');
    await first(p).waitFor();
    assert.equal(await kind(p), null);
    assert.equal(await otpField(first(p)).isVisible(), false);
    await gone(p, 'totp_unsupported');
  });

  // The PC is not the one any more that the PIN was typed for: gone from the list, another address, another account.
  const change = (p, how) => p.evaluate(async ([how, peer]) => {
    const tn = JSON.parse(JSON.stringify((await TD.ipc.getAppState()).tailnet));
    if (how === 'offline') tn.peers.find(x => x.peerId === peer).online = false;
    if (how === 'gone') tn.peers = tn.peers.filter(x => x.peerId !== peer);
    if (how === 'address') tn.peers.find(x => x.peerId === peer).tailscaleIp = '100.99.9.9';
    if (how === 'tailnet') tn.tailnetName = 'other.ts.net';
    if (how === 'account') tn.selfPeerId = 'nOTHERCNTRL';
    TD.mock.emit('tailnet://peers-updated', tn);
  }, [how, PARENTS]);
  for (const how of ['nothing', 'gone', 'address', 'tailnet', 'account']) await run('pinAndTotp', async p => {
    await askOtp(p);
    await change(p, how);
    if (how === 'nothing') { assert.equal(await p.evaluate(() => limits.size), 1, 'a new list alone changes nothing'); return; }
    await pinField(auth(p)).waitFor();
    await gone(p, 'a change: ' + how);
  });
  // Looked at again right before it is sent: here the time is over, but the timer did not run (the PC slept).
  await run('pinAndTotp', async p => {
    await askOtp(p);
    await otpField(auth(p)).fill('123456');
    await p.evaluate(() => { const now = Date.now; Date.now = () => now() + 121000; });
    await go(auth(p));
    await pinField(auth(p)).waitFor();
    assert.equal(await p.evaluate(() => sent.length), 1);
    await gone(p, 'the time ran out');
  });

  // The PIN goes while its button has the focus: the focus stays in the window. Another field keeps it.
  for (const onButton of [true, false]) await run('pinAndTotp', async p => {
    await askOtp(p);
    await (onButton ? auth(p).locator('.auth-pin-kept .btn') : otpField(auth(p))).focus();
    await p.evaluate(() => [...limits.values()][0]());
    await pinField(auth(p)).waitFor();
    assert.equal(await (onButton ? pinField : otpField)(auth(p)).evaluate(el => el === document.activeElement), true);
  });
  // Asking for an approval instead is no reason for a message that the PIN is gone.
  await run('pinAndTotp', async p => {
    await askOtp(p);
    await p.evaluate(() => { window.alerts = []; const line = document.querySelector('.auth-client-modal .auth-err-line'); new MutationObserver(() => alerts.push(line.textContent)).observe(line, { subtree: true, childList: true, characterData: true }); });
    await auth(p).locator('.auth-client-foot > .btn.ghost.sm').click();
    await p.waitForFunction(() => sent.length === 2);
    assert.deepEqual(await p.evaluate(() => alerts.filter(Boolean)), []);
    await gone(p, 'the approval');
  });
  // Nothing is sent and nothing is left if it ends while the app still looks which video formats it can show.
  for (const how of ['cancel', 'lock', 'fails']) await run('pinAndTotp', async p => {
    await typePin(p);
    await p.evaluate(() => { TD.ipc.detectH264 = () => new Promise((yes, no) => { window.found = yes; window.broke = no; }); });
    await go(first(p));
    await p.waitForFunction(() => window.found && limits.size === 1);
    if (how === 'cancel') await p.locator('[data-fk="' + PARENTS + ':cancel"]').click();
    if (how === 'lock') { await lock(p, true); await p.waitForFunction(() => limits.size === 0); }
    if (how === 'fails') await p.evaluate(() => broke(new Error('x')));
    await p.evaluate(() => found(true));
    await p.waitForFunction(() => limits.size === 0 && !document.querySelector('.prow.busy'));
    if (how === 'lock') await toast(p, LOCKED);
    await gone(p, how + ' before it was sent');
    assert.deepEqual(await p.evaluate(() => sent), []);
  });
  // The time runs out just after the look at it: what was looked at is sent, never an empty PIN.
  await run('pinOnly', async p => {
    await typePin(p);
    await p.evaluate(() => { TD.ipc.detectH264 = async () => { const now = Date.now; let asked = 0; Date.now = () => now() + (asked++ ? 121000 : 0); return true; }; });
    await go(first(p));
    await p.waitForFunction(() => sent.length === 1);
    assert.equal(await p.evaluate(() => sent[0].pin), PIN);
  });
  // The PC wants an approval instead: the PIN goes at once, not with the answer.
  await run('pinOnly', async p => {
    await p.evaluate(() => answers.push(() => new Promise((_, no) => { window.late = no; })));
    await typePin(p);
    await go(first(p));
    await p.waitForFunction(() => window.late && limits.size === 1);
    await p.evaluate(peer => TD.mock.emit('tailnet://connect-stage', { peerId: peer, stage: 'approvalRequired', timeoutSecs: 30 }), PARENTS);
    await gone(p, 'approvalRequired');
    await p.evaluate(() => late('Connection declined'));
  });
  // The second window cannot be opened: it fails, or the user has opened something else meanwhile.
  await run('pinAndTotp', async p => {
    await typePin(p);
    await p.evaluate(() => { const open = TD.authModals.openClientAuthDialog; TD.authModals.openClientAuthDialog = () => { TD.authModals.openClientAuthDialog = open; throw new Error('no window'); }; });
    await go(first(p));
    await p.waitForFunction(() => sent.length === 1 && limits.size === 0);
    await gone(p, 'a window that failed');
    await becomes(() => errors.length, 1);
    assert.deepEqual(errors.splice(0).map(x => /no window/.test(String(x?.message || x))), [true], 'only the failure made here');
    await p.evaluate(() => answers.push(() => new Promise((_, no) => { window.late = no; })));
    await p.evaluate(key => localStorage.removeItem(key), KIND);
    await typePin(p);
    await go(first(p));
    await p.waitForFunction(() => window.late);
    await p.evaluate(() => TD.settings.open('system'));
    await p.locator('#settings-panel').waitFor();
    await p.evaluate(() => late('[td:otp_required] x'));
    await p.locator('.toasts .toast.warn .btn', { hasText: '다시 시도' }).waitFor();
    assert.equal(await auth(p).count(), 0);
    await gone(p, 'another window');
  });
  // The same when the PC wants an OTP: "try again" has the reason, the layout and the 24-hour choice.
  for (const [code, text, policy] of [['otp_required', '2차 인증 OTP 코드가 필요합니다', 'PinAndTotp'], ['totp_only_required', '상대 PC는 6자리 OTP 인증이 필요합니다', 'TotpOnly']]) await run('pinOnly', async p => {
    await p.evaluate(code => answers.push(() => new Promise((_, no) => { window.refuse = () => no('[td:' + code + '] x'); })), code);
    await typePin(p);
    await first(p).locator('.conn-layout [data-v=split]').click();
    await p.locator('#remember-viewer').check();
    await go(first(p));
    await p.waitForFunction(() => window.refuse);
    // Whatever is stored as the last layout, the choice of this attempt counts.
    await p.evaluate(peer => TD.ipc.getUiPreferences().then(prefs => TD.ipc.updateUiPreferences({ ...prefs, peerConnectPresets: { ...prefs.peerConnectPresets, [peer]: 'primary' } })), PARENTS);
    await p.evaluate(() => TD.settings.open('system'));
    await p.locator('#settings-panel').waitFor();
    await p.evaluate(() => refuse());
    const told = p.locator('.toasts .toast.warn').filter({ hasText: text });
    await told.waitFor();
    // Still open: it says the same again and is not silent.
    await told.locator('.btn').click();
    await told.waitFor();
    assert.equal(await auth(p).count(), 0);
    await esc(p);
    await told.locator('.btn').click();
    await auth(p).waitFor();
    assert.ok((await auth(p).innerText()).includes(text), code);
    assert.equal(await auth(p).locator('.conn-layout [data-v=split]').getAttribute('aria-pressed'), 'true', code);
    assert.equal(await auth(p).locator('[data-role="remember-device"] input').isChecked(), true, code);
    assert.equal(await pinField(auth(p)).count(), policy === 'TotpOnly' ? 0 : 1, code);
    await gone(p, code);
  });
  // A one-time code that is not valid: back to the field for the code, with the reason.
  await run('pinOnly', async p => {
    await open(p);
    await first(p).locator('.conn-layout [data-v=split]').click();
    await p.locator('#conn-alt-auth').click();
    await auth(p).locator('.auth-client-tabs [data-cmode=otc]').click();
    await auth(p).locator('.auth-code-inp').fill('ABCD2345');
    await p.evaluate(() => answers.push(() => Promise.reject('[td:otc_unavailable] x')));
    await go(auth(p));
    await p.locator('.toasts .toast.err .btn', { hasText: '다시 시도' }).click();
    await auth(p).waitFor();
    assert.ok((await auth(p).innerText()).includes('1회용 접속 코드가 만료되었거나 사용할 수 없습니다'));
    assert.equal(await auth(p).locator('.auth-code-inp').isVisible(), true);
    assert.equal(await auth(p).locator('.auth-code-inp').inputValue(), '');
    assert.equal(await auth(p).locator('.conn-layout [data-v=split]').getAttribute('aria-pressed'), 'true');
  });
  // Any other failure keeps the choices too. The offer to try again goes with the PC.
  await run('pinOnly', async p => {
    await p.evaluate(() => answers.push(() => Promise.reject('Hello timeout')));
    await typePin(p);
    await p.locator('#remember-viewer').check();
    await go(first(p));
    const again = p.locator('.toasts .toast.err .btn', { hasText: '다시 시도' });
    await again.click();
    await first(p).waitFor();
    assert.equal(await p.locator('#remember-viewer').isChecked(), true);
    await esc(p);
    await p.evaluate(() => answers.push(() => Promise.reject('Hello timeout')));
    await typePin(p);
    await go(first(p));
    await again.waitFor();
    await change(p, 'gone');
    await p.locator('#list > .prow[data-peer="' + PARENTS + '"]').waitFor({ state: 'detached' });
    await again.waitFor({ state: 'detached' });
  });
  // Another window is open when "try again" is pressed: the notice comes again and says why, as often as it takes.
  await run('pinOnly', async p => {
    await p.evaluate(() => answers.push(() => Promise.reject('Hello timeout')));
    await typePin(p);
    await p.locator('.connect .conn-layout [data-v=split]').click();
    await p.locator('#remember-viewer').check();
    await go(first(p));
    const again = p.locator('.toasts .toast .btn', { hasText: '다시 시도' });
    await again.waitFor();
    await p.evaluate(() => TD.settings.open('system'));
    await p.locator('#settings-panel').waitFor();
    for (let i = 0; i < 2; i++) {
      await again.click();
      await p.locator('.toasts .toast.warn').filter({ hasText: 'PARENTS-PC · 열려 있는 창의 작업이 끝난 뒤 다시 연결하세요' }).waitFor();
      assert.deepEqual([await p.locator('.toasts .toast').count(), await first(p).count()], [1, 0]);
    }
    await esc(p);
    await p.locator('#settings-panel').waitFor({ state: 'detached' });
    await again.click();
    await first(p).waitFor();
    assert.equal(await p.locator('#remember-viewer').isChecked(), true);
    assert.equal(await p.locator('.connect .conn-layout [data-v=split]').getAttribute('aria-pressed'), 'true');
    assert.deepEqual(await toasts(p), []);
  });
  // The offer to try again stays while the list is read again, and goes when there is nothing left to try.
  for (const end of ['connecting', 'live', 'offline']) await run('pinOnly', async p => {
    await p.evaluate(() => answers.push(() => Promise.reject('Hello timeout')));
    await typePin(p);
    await go(first(p));
    const again = p.locator('.toasts .toast.err .btn', { hasText: '다시 시도' });
    await again.waitFor();
    await change(p, 'nothing');
    assert.equal(await again.count(), 1);
    if (end === 'offline') await change(p, 'offline');
    else {
      if (end === 'connecting') await p.evaluate(() => answers.push(() => new Promise(() => {})));
      await typePin(p);
      await go(first(p));
      await p.waitForFunction(([peer, phase]) => TD.launcherState().rows.find(r => r.id === peer).phase === phase, [PARENTS, end]);
    }
    await again.waitFor({ state: 'detached' });
  });
  // The other sign-in cannot open, because something else was opened while its module was loading: it says so.
  await run('pinAndTotp', async p => {
    await open(p);
    await p.evaluate(() => {
      const module = TD.authModals;
      TD.authModals = null; // as before its first use
      TD.needModule = async () => { TD.settings.open('system'); await new Promise(go => { window.loaded = go; }); TD.authModals = module; };
    });
    await p.locator('#conn-alt-auth').click();
    await p.locator('#settings-panel').waitFor();
    await p.evaluate(() => loaded());
    await p.locator('.toasts .toast.warn .btn', { hasText: '다시 시도' }).waitFor();
    assert.equal(await auth(p).count(), 0);
  });
  // Or the same PC was connected meanwhile, or is about to be: what is typed there would go nowhere.
  for (const phase of ['connecting', 'live']) await run('pinAndTotp', async p => {
    await p.evaluate(phase => {
      const module = TD.authModals;
      TD.authModals = null; // as before its first use
      TD.needModule = async () => { await new Promise(go => { window.loaded = go; }); TD.authModals = module; };
      if (phase === 'connecting') answers.push(() => new Promise(() => {}));
      window.shown = [];
      TD.ipc.openViewerWindow = async id => { shown.push(id); };
    }, phase);
    await open(p);
    await p.locator('#conn-alt-auth').click();
    await p.waitForFunction(() => window.loaded);
    await open(p);
    if (await p.locator('.connect .switch').getAttribute('aria-checked') === 'true') await p.locator('.connect .switch').click();
    await go(first(p));
    await p.waitForFunction(([peer, phase]) => TD.launcherState().rows.find(r => r.id === peer).phase === phase, [PARENTS, phase]);
    await p.evaluate(() => { shown.length = 0; loaded(); });
    if (phase === 'live') await p.waitForFunction(() => shown.length || document.querySelector('.auth-client-modal'));
    else await p.waitForFunction(() => document.querySelector('.toasts .toast.info, .auth-client-modal'));
    assert.deepEqual([await auth(p).count(), await p.evaluate(() => shown.length)], [0, phase === 'live' ? 1 : 0], phase);
    if (phase === 'connecting') assert.match(await p.locator('.toasts .toast.info').innerText(), /이미 연결하는 중입니다/);
  });
  // While the window is loading, another PC is chosen, or the connection to this one is cancelled: the last word counts.
  for (const then of ['other', 'same', 'cancel']) await run('pinAndTotp', async p => {
    await p.evaluate(() => {
      const module = TD.authModals;
      TD.authModals = null; // as before its first use
      const file = new Promise(go => { window.loaded = () => { TD.authModals = module; go(); return new Promise(done => setTimeout(done)); }; });
      window.asked = 0;
      TD.needModule = () => { asked++; return file; };
      answers.push(() => new Promise(() => {}));
    });
    await open(p);
    await p.locator('#conn-alt-auth').click();
    await p.waitForFunction(() => asked === 1);
    await open(p, then === 'other' ? OFFICE : PARENTS);
    if (then !== 'cancel') {
      await p.locator('#conn-alt-auth').click();
      await p.waitForFunction(() => asked === 2);
    } else {
      if (await p.locator('.connect .switch').getAttribute('aria-checked') === 'true') await p.locator('.connect .switch').click();
      await go(first(p));
      await p.locator('[data-fk="' + PARENTS + ':cancel"]').click();
      await p.locator('.toasts .toast').filter({ hasText: '연결을 취소했습니다' }).waitFor();
    }
    await p.evaluate(() => loaded());
    if (then === 'cancel') {
      assert.equal(await auth(p).count(), 0, 'cancelled is cancelled');
      assert.equal(await p.locator('.toasts .toast').count(), 1);
      return;
    }
    if (then === 'same') {
      assert.match(await auth(p).innerText(), /PARENTS-PC/);
      assert.deepEqual(await toasts(p), [], 'nothing was cancelled');
      return;
    }
    assert.match(await auth(p).innerText(), /OFFICE-DESKTOP/);
    const told = p.locator('.toasts .toast.warn').filter({ hasText: 'PARENTS-PC' });
    assert.equal(await told.count(), 1, 'the first one is not dropped in silence');
    await esc(p);
    await told.locator('.btn').click();
    await auth(p).filter({ hasText: 'PARENTS-PC' }).waitFor();
  });
  // Two PCs that ask again have a notice each, and each button leads to its own PC.
  await run('pinAndTotp', async p => {
    await p.evaluate(() => { window.refuse = []; });
    for (const peer of [OFFICE, PARENTS]) {
      await p.evaluate(() => answers.push(() => new Promise((_, no) => { refuse.push(() => no('[td:auth.pinRequired] x')); })));
      await store(p, 'PinAndTotp', peer);
      await open(p, peer);
      await pinField(first(p)).fill(PIN); await otpField(first(p)).fill('123456');
      await go(first(p));
      await p.waitForFunction(n => refuse.length === n, peer === OFFICE ? 1 : 2);
    }
    await p.locator('#settings-btn').click();
    await p.locator('#settings-panel').waitFor();
    const told = name => p.locator('.toasts .toast.warn').filter({ hasText: name });
    for (const [i, name] of ['OFFICE-DESKTOP', 'PARENTS-PC'].entries()) {
      await p.evaluate(i => refuse[i](), i);
      await told(name).waitFor();
    }
    assert.equal(await told('OFFICE-DESKTOP').count(), 1);
    await esc(p);
    await told('OFFICE-DESKTOP').locator('.btn').click();
    await first(p).waitFor();
    assert.match(await first(p).innerText(), /OFFICE-DESKTOP/);
    assert.equal(await told('PARENTS-PC').count(), 1);
  });
  // Any answer that asks the user again waits while something else is open, says so, and leads back with the same choices.
  for (const [code, text] of [['auth.pinRequired', '무인 PIN을 입력하세요'], ['totp_unsupported', '인증 방식이 바뀌었습니다']]) await run('pinAndTotp', async p => {
    await store(p, 'PinAndTotp');
    await p.evaluate(code => answers.push(() => new Promise((_, no) => { window.refuse = () => no('[td:' + code + '] x'); })), code);
    await open(p);
    await pinField(first(p)).fill(PIN); await otpField(first(p)).fill('123456');
    await p.locator('#remember-viewer').check();
    await go(first(p));
    await p.waitForFunction(() => window.refuse);
    await p.locator('#settings-btn').click();
    await p.locator('#settings-panel').waitFor();
    await p.evaluate(() => refuse());
    const toast = p.locator('.toasts .toast.warn').filter({ hasText: text });
    await toast.waitFor();
    assert.equal(await p.locator('.toasts .toast.warn').count(), 1, code);
    assert.deepEqual([await first(p).count(), await p.locator('#settings-panel').isVisible()], [0, true], code);
    // It can be read in a narrow window too, and the button is inside.
    const size = p.viewportSize();
    await p.setViewportSize({ width: 360, height: 560 });
    const box = await toast.boundingBox();
    assert.ok(box.height < 110 && box.x >= 0 && box.x + box.width <= 360 && box.y + box.height <= 560, JSON.stringify(box));
    await p.setViewportSize(size);
    // Pressed while the settings are still open, it says the same again.
    await toast.locator('.btn').click();
    await toast.waitFor();
    assert.equal(await first(p).count(), 0);
    await esc(p);
    await toast.locator('.btn').click();
    await first(p).waitFor();
    assert.equal(await p.locator('#remember-viewer').isChecked(), true, code);
    if (code === 'auth.pinRequired') assert.equal(await p.locator('.connect .switch').isDisabled(), true, 'only a PIN helps');
  });
  await run('pinAndTotp', async p => {
    await p.evaluate(() => answers.push(() => new Promise((_, no) => { window.refuse = () => no('[td:auth.rememberExpired] x'); })));
    await open(p);
    await go(first(p));
    await p.waitForFunction(() => window.refuse);
    assert.equal(await p.evaluate(() => sent[0].mode), 'rememberedDevice');
    await p.locator('#settings-btn').click();
    await p.locator('#settings-panel').waitFor();
    await p.evaluate(() => refuse());
    const toast = p.locator('.toasts .toast.warn').filter({ hasText: '24시간 인증 유지를 사용할 수 없습니다' });
    await toast.waitFor();
    assert.deepEqual([await toast.count(), await first(p).count()], [1, 0]);
    await esc(p);
    await toast.locator('.btn').click();
    await first(p).waitFor();
    assert.equal(await p.locator('#remember-viewer').isVisible(), true, 'it asks for a new sign-in');
  }, SAVED);
  // A second try for a PC that is connecting says so. It asks for nothing, and the PIN of the first attempt is kept.
  for (const language of ['ko', 'en', 'zh', 'ja']) await run('pinAndTotp', async p => {
    await p.evaluate(() => answers.push(() => new Promise((_, no) => { window.refuse = () => no('[td:otp_required] x'); })));
    await typePin(p);
    await go(first(p));
    await p.waitForFunction(() => window.refuse);
    await p.keyboard.press('Control+K');
    await p.locator('.palette input').fill('PARENTS');
    await p.locator('.palette .pal-it').first().waitFor();
    await p.keyboard.press('Enter');
    await p.locator('.toasts .toast.info').filter({ hasText: { ko: '이미 연결하는 중입니다', en: 'Already connecting to', zh: '已在连接', ja: 'すでに接続中です' }[language] }).waitFor();
    assert.deepEqual([await first(p).count(), await p.evaluate(() => sent.length), await p.evaluate(() => TD.i18n.missing)], [0, 1, []]);
    await p.evaluate(() => refuse());
    await auth(p).waitFor();
    assert.equal(await pinField(auth(p)).isVisible(), false, 'the PIN of the first attempt is still there');
  }, { language });
  // The same on the row itself, by mouse and by keyboard, also when the PC went offline meanwhile.
  for (const press of ['mouse', 'keyboard', 'offline']) await run('pinAndTotp', async p => {
    await p.evaluate(() => answers.push(() => new Promise(() => {})));
    await typePin(p);
    await go(first(p));
    await p.waitForFunction(() => sent.length === 1);
    const line = p.locator('#list > .prow[data-peer="' + PARENTS + '"]');
    await p.locator('#list > .prow.busy[data-peer="' + PARENTS + '"]').waitFor();
    if (press === 'offline') { await change(p, 'offline'); await p.locator('#list > .prow.busy.off[data-peer="' + PARENTS + '"]').waitFor(); }
    const told = p.locator('.toasts .toast.info').filter({ hasText: '이미 연결하는 중입니다' });
    assert.equal(await told.count(), 0, 'the first attempt itself says nothing');
    for (let i = 0; i < 2; i++) {
      if (press === 'keyboard') { await line.focus(); await p.keyboard.press('Enter'); }
      else await line.locator('.cell-name strong').dblclick();
      await told.waitFor();
      assert.deepEqual([await told.count(), await first(p).count(), await p.evaluate(() => sent.length)], [1, 0, 1], press);
    }
  });
  // And from the search.
  await run('pinAndTotp', async p => {
    await p.evaluate(() => answers.push(() => new Promise(() => {})));
    await typePin(p);
    await go(first(p));
    await p.waitForFunction(() => sent.length === 1);
    await change(p, 'offline');
    await p.locator('#list > .prow.busy.off[data-peer="' + PARENTS + '"]').waitFor();
    await p.keyboard.press('Control+K');
    await p.locator('.palette input').fill('PARENTS');
    await p.locator('.palette .pal-it').first().waitFor();
    await p.keyboard.press('Enter');
    await p.waitForFunction(() => document.querySelector('.toasts .toast.info, .toasts .toast.warn'));
    assert.match(await p.locator('.toasts .toast.info, .toasts .toast.warn').innerText(), /이미 연결하는 중입니다/);
  });
  // The notice goes with the attempt that it is about, and before the next one comes: only three fit. Its own time never ends here.
  for (const [end, text] of [['cancelled', '연결을 취소했습니다'], ['failed', '연결 실패'], ['no window', '뷰어 창을 열 수 없습니다'], ['ended', '연결 종료'], ['connected', null]]) await run('pinAndTotp', async p => {
    await p.evaluate(() => {
      const set = window.setTimeout;
      window.setTimeout = (fn, ms, ...rest) => (ms === 4000 ? 0 : set(fn, ms, ...rest));
      answers.push(connect => new Promise((yes, no) => { window.end = how => (how === 'failed' ? no('Hello timeout') : yes(connect())); }));
    });
    await store(p, 'PinAndTotp');
    await open(p);
    await pinField(first(p)).fill(PIN); await otpField(first(p)).fill('123456');
    await go(first(p));
    await p.waitForFunction(() => window.end);
    await p.evaluate(() => { TD.toast('other 1'); TD.toast('other 2'); });
    await p.locator('#list > .prow[data-peer="' + PARENTS + '"] .cell-name strong').dblclick();
    const told = p.locator('.toasts .toast.info').filter({ hasText: '이미 연결하는 중입니다' });
    await told.waitFor();
    // A new list alone does not take it away.
    await change(p, 'offline');
    await p.locator('#list > .prow.busy.off[data-peer="' + PARENTS + '"]').waitFor();
    assert.equal(await told.count(), 1);
    await p.evaluate(([end, peer]) => {
      if (end === 'no window') TD.ipc.openViewerWindow = async () => { throw 'x'; };
      if (end === 'ended') TD.ipc.openViewerWindow = async id => { TD.mock.emit(TD.ipc.EVENTS.sessionState, { sessionId: id, peerId: peer, isHost: false, state: 'disconnected' }); };
    }, [end, PARENTS]);
    if (end === 'cancelled') await p.locator('[data-fk="' + PARENTS + ':cancel"]').click();
    else await p.evaluate(end => window.end(end), end);
    if (text) await p.locator('.toasts .toast').filter({ hasText: text }).waitFor();
    else await p.waitForFunction(peer => TD.launcherState().rows.find(r => r.id === peer).phase === 'live', PARENTS);
    assert.equal(await told.count(), 0, end);
    assert.deepEqual((await toasts(p)).filter(x => x.startsWith('other ')), ['other 1', 'other 2'], end);
  });
  // The first window opens again with the 24-hour choice.
  for (const code of ['auth.pinRequired', 'totp_unsupported']) for (const chosen of [true, false]) await run('pinOnly', async p => {
    if (code === 'totp_unsupported') await store(p, 'PinAndTotp');
    await p.evaluate(code => answers.push(() => Promise.reject('[td:' + code + '] x')), code);
    await open(p);
    if (code === 'totp_unsupported') { await pinField(first(p)).fill(PIN); await otpField(first(p)).fill('123456'); }
    else if (await p.locator('.connect .switch').getAttribute('aria-checked') === 'true') await p.locator('.connect .switch').click();
    if (chosen) await p.locator('#remember-viewer').check();
    await go(first(p));
    await p.waitForFunction(() => sent.length === 1 && document.querySelector('.dlg.connect'));
    assert.equal(await p.locator('#remember-viewer').isChecked(), chosen, code);
  });
  // The tabs do not keep what was typed, and the 24-hour choice goes along.
  await run('pinAndTotp', async p => {
    await typePin(p);
    await p.locator('#remember-viewer').check();
    await p.locator('#conn-alt-auth').click();
    await auth(p).waitFor();
    assert.equal(await auth(p).locator('[data-role=remember-device] input').isChecked(), true);
    await pinField(auth(p)).fill(PIN); await otpField(auth(p)).fill('123456');
    await auth(p).locator('[data-cmode=otc]').click();
    await gone(p, 'the other tab, typed there');
    await auth(p).locator('.auth-code-inp').fill('ABCD2345');
    await auth(p).locator('[data-cmode=unattended]').click();
    assert.deepEqual(await auth(p).locator('input:not([type=checkbox])').evaluateAll(all => all.map(x => x.value)), ['', '', '']);
    await p.evaluate(() => { const invoke = TD.mock.invoke; window.asked = []; TD.mock.invoke = (cmd, args) => { if (cmd === 'remember_device' || cmd === 'forget_device') asked.push([cmd, args.remember]); return invoke(cmd, args); }; });
    await auth(p).locator('.auth-client-foot > .btn.ghost.sm').click();
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.deepEqual(await p.evaluate(() => [sent.at(-1).mode, asked]), ['hostApprovalPopup', [['remember_device', true]]]);
  }, { query: '&remember=1' });
  // The tab for one-time codes hides the choice. An approval that is asked for from there still has it.
  for (const chosen of [true, false]) await run('pinAndTotp', async p => {
    await typePin(p);
    if (chosen) await p.locator('#remember-viewer').check();
    await p.locator('#conn-alt-auth').click();
    await auth(p).locator('[data-cmode=otc]').click();
    await p.evaluate(() => { const invoke = TD.mock.invoke; window.asked = []; TD.mock.invoke = (cmd, args) => { if (cmd === 'remember_device') asked.push(args.remember); return invoke(cmd, args); }; });
    await auth(p).locator('.auth-client-foot > .btn.ghost.sm').click();
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.deepEqual(await p.evaluate(() => [sent.at(-1).mode, asked]), ['hostApprovalPopup', [chosen]]);
  }, { query: '&remember=1' });

  // A locked PC that takes an OTP alone has no use for a PIN: neither window asks for one.
  await run('totpOnly', async p => {
    await store(p, 'TotpOnly', STUDY);
    for (const other of [false, true]) {
      await open(p, STUDY);
      assert.equal(await pinField(first(p)).isVisible(), false);
      assert.equal(await p.locator('.connect .lede').innerText(), 'OTP가 맞으면 승인 없이 바로 연결합니다.');
      if (other) {
        await p.locator('#conn-alt-auth').click();
        await auth(p).waitFor();
        assert.equal(await pinField(auth(p)).count(), 0);
        await otpField(auth(p)).fill('123456');
        await go(auth(p));
      } else {
        await p.evaluate(() => answers.push(() => Promise.reject('Connection declined')));
        await otpField(first(p)).fill('123456');
        await go(first(p));
      }
      await p.waitForFunction(n => sent.length === n, other ? 2 : 1);
      assert.deepEqual(await p.evaluate(() => sent.at(-1)), { peerId: STUDY, mode: 'totpOnly', pin: null, otpCode: '123456' });
      await p.waitForFunction(() => !document.querySelector('.prow.busy'));
    }
  });
  // The same PC seen for the first time: nothing is known, so the other way offers the OTP alone.
  await run('totpOnly', async p => {
    await open(p, STUDY);
    await p.locator('#remember-viewer').check();
    await p.locator('#conn-alt-auth').click();
    await auth(p).locator('.auth-otp-only').click();
    await otpField(auth(p)).fill('123456');
    assert.equal(await pinField(auth(p)).count(), 0);
    assert.equal(await auth(p).locator('.auth-otp-only').count(), 0);
    assert.equal(await auth(p).locator('[data-role=remember-device] input').isChecked(), true);
    await go(auth(p));
    await p.waitForFunction(() => sent.length === 1);
    assert.deepEqual(await p.evaluate(() => sent[0]), { peerId: STUDY, mode: 'totpOnly', pin: null, otpCode: '123456' });
    await p.waitForFunction(([key, peer]) => TD.peerSetting(key, peer) === 'TotpOnly', [KIND, STUDY]);
  });
  // It is locked, but the list does not say so yet, and it is asked for an approval: the reason, and the field for the OTP.
  for (const after of ['otp', 'nothing takes it', 'settings']) await run('totpOnly', async p => {
    if (after === 'settings') await p.evaluate(() => answers.push(ask => { TD.settings.open('system'); return ask(); }));
    await open(p);
    if (await p.locator('.connect .switch').getAttribute('aria-checked') === 'true') await p.locator('.connect .switch').click();
    await p.locator('.connect .conn-layout [data-v=split]').click();
    await p.locator('#remember-viewer').check();
    await go(first(p));
    if (after === 'settings') {
      const told = p.locator('.toasts .toast.warn').filter({ hasText: '이 인증 방식을 허용하지 않습니다' });
      await told.waitFor();
      assert.equal(await auth(p).count(), 0);
      await esc(p);
      await told.locator('.btn').click();
    }
    await auth(p).waitFor();
    assert.equal(await p.evaluate(() => sent[0].mode), 'hostApprovalPopup');
    assert.match(await auth(p).locator('.auth-err-line').innerText(), /이 인증 방식을 허용하지 않습니다/);
    assert.equal(await auth(p).locator('.auth-err-line > span').evaluate(el => el.scrollWidth <= el.clientWidth), true, 'the reason is not cut off');
    assert.deepEqual([await pinField(auth(p)).count(), await otpField(auth(p)).isVisible(), await auth(p).locator('[data-cmode=otc]').isVisible()], [0, true, true]);
    assert.equal(await auth(p).locator('.auth-client-foot').count(), 0, 'an approval is not offered again');
    assert.equal(await auth(p).locator('[data-role=remember-device] input').isChecked(), true);
    assert.equal(await auth(p).locator('.conn-layout [data-v=split]').getAttribute('aria-pressed'), 'true');
    assert.equal(await kind(p), null, 'what it takes is not known before it took it');
    if (after === 'nothing takes it') await p.evaluate(() => answers.push(() => Promise.reject('[td:totp_unsupported] x')));
    await otpField(auth(p)).fill('123456');
    await go(auth(p));
    if (after === 'nothing takes it') {
      await first(p).waitFor();
      assert.equal(await p.locator('.connect .switch').isDisabled(), false, 'every way is open again');
      return;
    }
    await p.waitForFunction(peer => document.querySelector('#list > .prow[data-peer="' + peer + '"].live'), PARENTS);
    assert.deepEqual(await p.evaluate(() => sent.at(-1)), { peerId: PARENTS, mode: 'totpOnly', pin: null, otpCode: '123456' });
    assert.equal(await kind(p), 'TotpOnly');
  }, { query: '&pinRequired=1' });
  // Not for a PC with somebody in front of it, and not for one that has just asked for the PIN.
  await run('pinOnly', async p => {
    await open(p);
    await p.locator('#conn-alt-auth').click();
    await auth(p).waitFor();
    assert.equal(await auth(p).locator('.auth-otp-only').count(), 0);
    await esc(p);
    await p.evaluate(() => answers.push(() => Promise.reject('[td:auth.pinRequired] x')));
    await open(p);
    if (await p.locator('.connect .switch').getAttribute('aria-checked') === 'true') await p.locator('.connect .switch').click();
    await go(first(p));
    await p.waitForFunction(() => sent.length === 1 && document.querySelector('.dlg.connect'));
    await p.locator('#conn-alt-auth').click();
    await auth(p).waitFor();
    assert.equal(await auth(p).locator('.auth-otp-only').count(), 0);
  });
  // It says that it takes a PIN after all, or the user has only a PIN: then the PIN is asked for.
  await run('pinOnly', async p => {
    await store(p, 'TotpOnly', STUDY);
    await open(p, STUDY);
    await p.locator('#conn-pin-only').click();
    assert.equal(await pinField(first(p)).isVisible(), true);
    await esc(p);
    await store(p, 'TotpOnly');
    await p.evaluate(() => answers.push(() => Promise.reject('[td:auth.pinRequired] x')));
    await open(p);
    await p.locator('.connect .switch').click();
    await go(first(p));
    await pinField(first(p)).waitFor();
    assert.equal(await otpField(first(p)).isVisible(), false);
    assert.equal(await kind(p), null);
  });
  // PIN + OTP on a locked PC and a saved sign-in are as before, and what is not a kind counts as nothing.
  await run('pinAndTotp', async p => {
    await store(p, 'PinAndTotp', STUDY);
    await open(p, STUDY);
    assert.equal(await pinField(first(p)).isVisible(), true);
    assert.equal(await otpField(first(p)).isVisible(), false);
    assert.equal(await p.locator('#conn-pin-only').isVisible(), false);
    await esc(p);
    for (const other of ['totpOnly', 'constructor', { a: 1 }, 1]) {
      await store(p, other);
      await open(p);
      assert.equal(await otpField(first(p)).isVisible(), false);
      await esc(p);
    }
  }, { query: '&scenario=default' });
  await run('pinAndTotp', async p => {
    await store(p, 'PinAndTotp');
    await open(p);
    assert.equal(await p.locator('.connect .dlg-f .primary').innerText(), '연결');
    for (const el of [pinField(first(p)), otpField(first(p)), p.locator('#conn-pin-only')]) assert.equal(await el.isVisible(), false);
  }, SAVED);
  await run('totpOnly', async p => {
    await store(p, 'TotpOnly');
    await open(p);
    await p.locator('.connect .remember-actions .btn', { hasText: '다시 인증' }).click();
    assert.equal(await otpField(first(p)).evaluate(el => el === document.activeElement), true, 'the focus is on the field that is there');
  }, SAVED);

  for (const [language, theme] of [['ko', 'light'], ['en', 'dark'], ['zh', 'light'], ['ja', 'dark']]) await run('pinAndTotp', async p => {
    const looks = async (name, box) => {
      for (const [width, height] of [[720, 480], [360, 560]]) {
        await p.setViewportSize({ width, height });
        // Only the list behind it is wider than 360 px.
        const cut = await p.evaluate(selectors => selectors.filter(selector => [...document.querySelectorAll(selector)].some(el => el.checkVisibility() &&
          (el.scrollWidth > el.clientWidth + 1 || el.getBoundingClientRect().left < 0 || el.getBoundingClientRect().right > innerWidth))),
        [box, box + ' .dlg-b', box + ' .conn-layout', box + ' .conn-layout .seg', box + ' .conn-layout .seg button', box + ' .dlg-f', box + ' .dlg-f .btn', box + ' .conn-pin .note', box + ' .conn-mode .lbl', box + ' .conn-alt-row', box + ' .conn-alt-row .btn', box + ' .auth-pin-kept', box + ' .auth-err-line > span']);
        assert.deepEqual(cut, [], language + ' ' + name + ' ' + width);
        await shot(p, 'pin-otp-' + name + '-' + language + '-' + theme + '-' + width);
      }
      await p.setViewportSize({ width: 960, height: 640 });
    };
    const texts = [];
    for (const stored of ['PinAndTotp', 'TotpOnly']) {
      await store(p, stored);
      await open(p);
      texts.push(await first(p).innerText());
      await looks(stored, '.dlg.connect');
      await esc(p);
    }
    await store(p, undefined);
    await askOtp(p);
    texts.push(await auth(p).innerText());
    await looks('kept', '.auth-client-modal');
    await p.evaluate(() => [...limits.values()][0]());
    texts.push(await auth(p).innerText());
    await looks('dropped', '.auth-client-modal');
    if (language === 'en') assert.match(texts[2], /The other PC requires 6-digit OTP/);
    if (language !== 'ko') assert.doesNotMatch(texts.join(), /[가-힣]/, language);
  }, { language, theme });
  assert.equal(said.some(text => text.includes(PIN)), false, 'nothing in the console');
};

/* A locked PC has nobody who could approve, and it may have no PIN either: say so and never offer approval again. */
const lockedNoPin = async browser => {
  const approval = p => p.locator('.auth-client-modal .auth-client-foot > .btn.ghost.sm');
  for (const language of ['ko', 'en', 'zh', 'ja']) await scenario(launcher(browser, { language, width: 720, height: 480, query: '&authPolicy=pinAndTotp' }), async p => {
    const lede = () => p.locator('.connect .lede').innerText();
    const say = text => p.evaluate(text => TD.t(text), text);
    const pinPrompt = await p.evaluate(() => TD.t(TD.i18n.CODES['auth.pinRequired']));
    await p.locator('[data-fk="' + STUDY + ':connect"]').click();
    assert.equal(await lede(), await say('이 PC는 잠겨 있고 무인 PIN이 없는 것으로 보입니다. 그 PC에서 잠금을 풀고 다시 연결하세요. PIN이나 1회용 코드를 알고 있으면 지금 연결할 수 있습니다.'));
    await noOverflow(p, language, ['.connect', '.connect .lede']);
    await shot(p, '1-11-locked-no-pin-' + language);
    // The other way to sign in does not offer the approval that cannot work.
    await p.locator('#conn-alt-auth').click();
    await p.locator('.auth-client-modal').waitFor();
    assert.equal(await approval(p).count(), 0);
    await p.keyboard.press('Escape');
    // A PC that asks for the code after its PIN is still locked.
    await p.locator('[data-fk="' + STUDY + ':connect"]').click();
    await p.locator('.connect input[type=password]').fill('482913');
    await p.locator('.connect .dlg-f .primary').click();
    await p.locator('.auth-client-modal .auth-pin-kept').waitFor();
    assert.equal(await approval(p).count(), 0);
    await p.keyboard.press('Escape');
    // The PC itself says that it is locked and takes a PIN: the listing does not know about either.
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      let asked = false;
      TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' && !asked ? (asked = true, Promise.reject('[td:auth.pinRequired] Locked')) : invoke(cmd, args));
    });
    await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
    await p.locator('.connect .dlg-f .primary').click();
    await p.locator('.connect input[type=password]:visible').waitFor();
    assert.equal(await lede(), pinPrompt);
    await p.locator('.connect input[type=password]').fill('482913');
    await p.locator('.connect .dlg-f .primary').click();
    await p.locator('.auth-client-modal .auth-pin-kept').waitFor();
    await p.mouse.move(1, 1); // Off the layout choice, whose hint would take the first Esc.
    assert.equal(await approval(p).count(), 0);
    await p.keyboard.press('Escape');
    // Not locked: approval stays an option.
    await p.locator('[data-fk="' + PARENTS + ':connect"]').click();
    await p.locator('#conn-alt-auth').click();
    await p.locator('.auth-client-modal').waitFor();
    assert.equal(await approval(p).count(), 1);
    await p.keyboard.press('Escape');
    const refused = await p.evaluate(() => TD.ipc.errText('[td:desktop.unavailable] x'));
    assert.match(refused, /PIN/);
    if (language !== 'ko') assert.doesNotMatch(refused, /[가-힣]/);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
  });
};

// A long delay does not lower the quality, so the path says only what the user will notice.
async function slowPath(browser) {
  for (const [language, tip] of [['ko', '지연이 큽니다 · 화면이 늦게 반응할 수 있습니다'], ['en', 'High latency · The screen may respond slowly'],
    ['zh', '延迟较高 · 画面响应可能较慢'], ['ja', '遅延が大きくなっています · 画面の反応が遅れることがあります']]) {
    const p = await launcher(browser, { language, query: '&scenario=stress' });
    const slow = p.locator('#list .path').filter({ hasText: '999ms' });
    assert.equal(await slow.getAttribute('data-tip'), tip);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
}

// The app does not know which version the other PC needs, so it names none.
async function noOldVersion(browser) {
  for (const [language, text] of [['ko', '상대 PC의 앱을 업데이트하세요'], ['en', 'Update the app on the remote PC'], ['zh', '请更新远程电脑上的应用'], ['ja', 'リモート PC のアプリを更新してください']]) {
    const p = await launcher(browser, { language });
    const told = await p.evaluate(() => TD.ipc.errText('[td:clipboard.unsupported] Peer does not support this operation'));
    assert.equal(told.split(' · ')[1], text);
    assert.doesNotMatch(told, /\d/);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
}

// Two PCs have to be in one tailnet. The account can be another one.
async function firstSteps(browser) {
  for (const [language, text] of [['ko', '같은 테일넷에 로그인'], ['en', 'Sign in to the same tailnet'], ['zh', '登录同一个 tailnet'], ['ja', '同じ tailnet にサインイン']]) {
    const p = await launcher(browser, { language, query: '&scenario=empty' });
    assert.equal((await p.locator('#empty-steps li').first().innerText()).split(' · ')[1], text);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
}

(async () => {
  const browser = await launch();
  try {
    for (const run of chosen([firstSteps, noOldVersion, slowPath, connectionLock, lockWhileLive, alwaysApprove, blockIncoming, combined, offlineAndHidden, settingsRules, singleScrollbar, separateTabs, defaultInbound, staleTrust, pinFallback, lockedNoPin, pinAndOtp, failures, keyboard, shortMenu, secondClickChangesNothing, rulesStayUnderPointer, closingPressEndsThere, filterPopoverFits, sameDots, rulesKeepState, failureReason, outdatedList, receivingUntilSaved, receivedButUntold, serviceReceiptsInTray, serviceReceiptReconnect, missingEvents, slowAnswer, tailscaleStops, connectLabel, rowText, viewOnlyAnswer, settingsUnknown, helpSearch, pinned, authWindow, plainWords, spokenRows, hostOff, distinctIcons, locales,
      peerTagAccess, peerTagSwitches, peerTagDirectSaves, peerTagRefusal, peerTagLateFailure, peerTagRefresh, peerTagHidden, peerTagNoMatch, peerTagCompatibility,
      peerTagEvidence, peerTagRuleIntersection, peerTagSession, peerTagInvalid, peerRuleNetworks, peerGrantElevation])) {
      await run(browser);
      assert.deepEqual(errors, [], run.name);
    }
    console.log('Peer access passed: connection lock on every path, always require approval, block incoming, both combined, offline and hidden PCs, device management with one row per PC and one scrollbar, default policy with trusted PCs, PIN falling back to approval, host tab without device lists, failures, keyboard and 4 locales x 2 themes.');
  } finally {
    if (errors.length) console.error(errors);
    await browser.close();
  }
})().catch(e => { console.error(e); process.exitCode = 1; });

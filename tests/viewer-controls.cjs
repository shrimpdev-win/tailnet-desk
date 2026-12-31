// Exercise the production toolbar and commands in a fresh, local Chromium profile.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { origin, launch, context, until, chosen, reconnecting, reconnected, drawn, moveTo, becomes } = require('./browser-support.cjs');

const shots = process.env.TND_CONTROL_SHOTS;
if (shots) fs.mkdirSync(shots, { recursive: true });
const errors = [];
const row = id => '.cp-it[data-v="' + id + '"]';
const eye = id => '.cp-row[data-item="' + id + '"] .cp-visibility';
async function shot(p, name) {
  if (shots) await p.screenshot({ path: path.join(shots, 'after-' + name + '.png'), animations: 'disabled' });
}
async function ready(p) {
  await p.waitForFunction(() => window.TD?.viewerState?.().canInput && TD.$('#b-move').ariaLabel.includes('F8')
    && !TD.$('#qa-dock').hidden && TD.viewerState().clickOnly && !!TD.$('#b-file').ariaLabel);
  // Folded bars reveal a cue near the saved position. A click-only cue needs an explicit click.
  await p.evaluate(() => { if (!TD.$('#tb').inert) TD.$('#chip').focus(); });
  if (await p.locator('#tb').evaluate(el => el.inert)) {
    const cue = await p.locator('#handle').boundingBox();
    // Park on the actual cue, including on slow WebView startups.
    await p.mouse.move(cue.x + cue.width / 2, cue.y + cue.height / 2);
    await p.click('#handle');
  }
  await p.locator('#tb:not([inert]) #chip').hover();
}
let session = 0;
async function open(browser, { width = 1280, height = 800, theme = 'dark', language = 'ko',
  prefs = {}, motion = false, monitors = 3, params = '' } = {}) {
  const ctx = await context(browser, errors, { viewport: { width, height }, colorScheme: theme,
    reducedMotion: motion ? 'no-preference' : 'reduce' });
  const p = await ctx.newPage();
  await p.addInitScript(settings => {
    if (!localStorage.getItem('td.mock.prefs')) localStorage.setItem('td.mock.prefs', JSON.stringify(settings));
  }, { toolbarClickOnly: true, toolbarDefaultsV2: true, theme, language, ...prefs });
  await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-controls-' + ++session +
    '&lang=' + language + '&monitorId=1&monitors=' + monitors + params);
  await ready(p);
  await p.evaluate(() => {
    window.calls = [];
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (!cmd.startsWith('poll_')) calls.push(cmd);
      return invoke(cmd, args);
    };
  });
  return p;
}

async function geometry(p) {
  const issues = await p.evaluate(() => {
    const invalid = [];
    for (const el of TD.$$('#tb, #ov > .pop, #fcard, #qa-dock.open #rail, #perf-panel, .pane-badge, .cp-row, .fc-tabs, .fc-foot')) {
      if (!el.offsetWidth || getComputedStyle(el).visibility === 'hidden') continue;
      const r = el.getBoundingClientRect();
      const child = el.matches('.cp-row,.fc-tabs,.fc-foot');
      if (el.scrollWidth > el.clientWidth + 1 || r.left < -0.5 || r.right > innerWidth + .5 ||
        (!child && (r.top < -.5 || r.bottom > innerHeight + .5))) invalid.push([el.id || el.className, r.toJSON(), el.scrollWidth]);
    }
    if (document.documentElement.scrollWidth > innerWidth) invalid.push('page overflow');
    return invalid;
  });
  assert.deepEqual(issues, []);
}

async function commands(browser) {
  const p = await open(browser, { prefs: { hiddenToolbarItems: ['fileList', 'scale', 'viewOnly', 'sas', 'keyframe'] } });
  assert.equal(await p.locator('#tb #b-help, #tb [data-item=help], #b-flist, .pane-badge:visible').count(), 0);
  assert.equal(await p.isVisible('#b-file'), true);
  await shot(p, 'toolbar');
  await p.click('#b-custom');
  await geometry(p);
  await shot(p, 'commands');
  assert.equal(await p.locator('#cpop [role=checkbox], #cpop .cbox, #cpop input[type=checkbox]').count(), 0);
  assert.equal(await p.locator('.cp-visibility').count(), await p.locator('#tb [data-item]').count());
  assert.equal(await p.locator('.cp-help').count(), 1);
  assert.equal(await p.locator('.cp-help [aria-pressed], [aria-controls="b-help"]').count(), 0);
  assert.equal(await p.getAttribute(eye('scale'), 'aria-pressed'), 'false');
  const first = await p.locator(eye('scale')).boundingBox();
  await p.click(eye('scale'));
  await p.waitForSelector(eye('scale') + '[aria-pressed=true] .i-check');
  assert.equal(await p.isVisible('#b-scale'), true);
  assert.equal(await p.getAttribute('#b-scale', 'aria-pressed'), 'false');
  const second = await p.locator(eye('scale')).boundingBox();
  assert.ok(Math.abs(second.x - first.x) < 1, 'Visibility column shifted as the toolbar grew');
  await p.click(eye('scale'));
  await p.waitForSelector(eye('scale') + '[aria-pressed=false] .i-plus');
  assert.equal(await p.isVisible('#b-scale'), false);
  await p.click(row('scale') + ' .ell');
  assert.equal(await p.isVisible('#cpop'), false);
  assert.equal(await p.getAttribute('#b-scale', 'aria-pressed'), 'true');
  assert.equal(await p.isVisible('#b-scale'), false);
  await p.click('#b-custom');
  await p.focus(row('file'));
  await p.keyboard.press('ArrowRight');
  await p.keyboard.press('Space');
  await p.waitForSelector(eye('file') + '[aria-pressed=false]');
  assert.equal(await p.isVisible('#fcard'), false);
  await p.keyboard.press('ArrowLeft');
  await p.keyboard.press('Enter');
  await p.waitForSelector('#fcard');
  assert.equal(await p.isVisible('#b-file'), false);
  await geometry(p);
  await p.keyboard.press('Escape');
  assert.equal(await p.isVisible('#fcard'), false);
  assert.equal(await p.evaluate(() => document.activeElement.id), 'b-custom');
  await p.click('#b-custom');
  await p.click(row('help'));
  await p.waitForSelector('#hpop');
  assert.equal(await p.evaluate(() => TD.$('#hpop').contains(document.activeElement)), true);
  assert.match(await p.innerText('#hpop'), /F8/);
  await shot(p, 'shortcuts');
  await p.keyboard.press('Escape');
  assert.equal(await p.isVisible('#hpop'), false);
  assert.equal(await p.isVisible('#b-custom'), true);
  await p.click('#b-custom');
  await p.click(eye('move'));
  assert.equal(await p.isVisible('.move-panel'), false);
  await p.click(row('move'));
  await p.waitForSelector('.move-panel[aria-busy=false]');
  await p.keyboard.press('Escape');
  await p.reload();
  await ready(p);
  assert.equal(await p.isVisible('#b-file'), false);
  assert.equal(await p.isVisible('#b-move'), false);
  await p.click('#b-custom');
  await p.click('.custom-pop .pp-f .btn');
  await p.waitForSelector('#b-file');
  await p.waitForSelector('#b-move');
  assert.equal(await p.locator('#tb [data-item=help]').count(), 0);
  await p.click(row('quality'));
  await p.waitForSelector('#pop');
  await p.click('#b-custom');
  await p.click(row('viewOnly'));
  await p.waitForSelector('#stage.view-only');
  await p.click('#b-file');
  assert.equal(await p.isDisabled('#file-send'), true);
  assert.match(await p.innerText('#file-send-hint'), /보기 전용/);
  await shot(p, 'view-only');
  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  assert.equal(await p.isDisabled('#file-request'), true);
  await p.context().close();
  console.log('Commands: independent eye controls, hidden and visible actions, keyboard, shortcuts, saved defaults and view-only passed.');
}

async function files(browser) {
  const p = await open(browser, { width: 960, height: 640, monitors: 1 });
  assert.equal(await p.locator('.pane-badge:visible').count(), 0);
  assert.equal(await p.locator('#tb [aria-controls=fcard]').count(), 1);
  await p.click('#b-file');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  assert.equal(await p.isVisible('#file-sent'), true);
  assert.equal(await p.isEnabled('#file-send'), true);
  assert.equal(await p.innerText('#file-received'), '파일 보내기');
  assert.equal(await p.innerText('#file-sent'), '파일 가져오기');
  const [sendTabBox, receiveTabBox] = await Promise.all([
    p.locator('#file-received').boundingBox(),
    p.locator('#file-sent').boundingBox(),
  ]);
  assert.ok(sendTabBox.x < receiveTabBox.x, 'Send tab (local->remote) must appear first');
  assert.match(await p.innerText('#received-empty'), /아직 보낸/);
  // The footer speaks only when a state needs words: no drag-and-drop tutorial beside the action.
  assert.equal(await p.textContent('#file-send-hint'), '');
  assert.equal(await p.isVisible('#file-send-hint'), false);
  assert.equal(await p.getAttribute('#file-send', 'aria-describedby'), 'file-send-hint');
  assert.doesNotMatch(await p.innerText('#fcard'), /끌어|아래 버튼/);
  const footOf = (panel, button) => p.evaluate(([panel, button]) => {
    const foot = TD.$(panel + ' .fc-foot').getBoundingClientRect();
    const cta = TD.$(button).getBoundingClientRect();
    const inbox = TD.$(panel + ' #file-inbox')?.getBoundingClientRect();
    return {
      height: foot.height, end: foot.right - cta.right, ctaHeight: cta.height,
      inboxFirst: !inbox || (inbox.right <= cta.left && Math.abs(inbox.top + inbox.height / 2 - cta.top - cta.height / 2) < 1),
    };
  }, [panel, button]);
  const sendFoot = await footOf('#received-panel', '#file-send');
  assert.ok(sendFoot.height <= 48 && sendFoot.end >= 0 && sendFoot.end <= 4, 'Send action sits alone at the end of one row: ' + JSON.stringify(sendFoot));
  assert.match(await p.innerText('#file-direction'), /^내 PC → .+/);
  assert.equal(await p.evaluate(() => calls.includes('viewer_inbox')), false);
  const reasons = await p.evaluate(() => ['Download unavailable', 'File receive user unavailable',
    'File receive requires control', 'File transfer busy', 'File offer refused'].map(s => TD.ipc.errText(s)));
  assert.equal(new Set(reasons).size, 5);
  assert.match(reasons[0], /수신 폴더/);
  assert.ok(reasons.every(reason => !/거부/.test(reason)));
  await shot(p, 'received-empty');
  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  assert.match(await p.innerText('#sent-empty'), /아직 받은/);
  assert.equal(await p.textContent('#file-receive-hint'), '');
  assert.equal(await p.isVisible('#file-receive-hint'), false);
  assert.doesNotMatch(await p.innerText('#fcard'), /끌어|아래 버튼/);
  const receiveFoot = await footOf('#sent-panel', '#file-request');
  assert.ok(receiveFoot.height <= 48 && receiveFoot.end >= 0 && receiveFoot.end <= 4 && receiveFoot.inboxFirst,
    'Folder button and request action share one row: ' + JSON.stringify(receiveFoot));
  assert.equal(await p.innerText('#file-request'), '원격 파일 선택');
  assert.match(await p.innerText('#file-direction'), /.+ → 내 PC$/);
  assert.equal(await p.isEnabled('#file-request'), true);
  assert.equal(await p.isVisible('#file-inbox'), true);
  await p.click('#file-inbox');
  assert.equal(await p.evaluate(() => TD.mock.downloadsOpened), 1);
  await shot(p, 'sent-empty');
  await p.evaluate(() => {
    const original = TD.ipc.listSessionTransfers;
    let attempt = 0;
    TD.ipc.listSessionTransfers = id => {
      ++attempt;
      if (attempt === 1) return new Promise(resolve => {
        window.completeInbox = () => resolve([{ sessionId: id, transferId: 'late', fileName: 'late.txt', direction: 'send', state: 'done' }]);
      });
      if (attempt === 2) throw new Error('Unavailable');
      return original(id);
    };
  });
  await p.click('#file-refresh');
  await p.waitForSelector('#sent-panel[aria-busy=true]');
  assert.equal(await p.isDisabled('#file-refresh'), true);
  await shot(p, 'sent-loading');
  await p.click('#file-received');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  await p.evaluate(() => completeInbox());
  assert.match(await p.innerText('#received-empty'), /전송 기록을 불러오지 못했습니다/);
  assert.equal(await p.locator('#received-list li').count(), 0);
  await shot(p, 'received-error');
  await p.click('#file-refresh');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  assert.match(await p.innerText('#received-empty'), /아직 보낸/);
  await p.evaluate(() => TD.mock.simulateReceive('other-session.pdf'));
  await p.focus('#file-received');
  await p.keyboard.press('End');
  await p.waitForSelector('#sent-panel');
  await p.keyboard.press('Home');
  await p.waitForSelector('#received-panel');
  await p.keyboard.press('ArrowLeft');
  await p.waitForSelector('#sent-panel');
  await p.keyboard.press('ArrowRight');
  await p.waitForSelector('#received-panel');
  const [picker] = await Promise.all([p.waitForEvent('filechooser'), p.click('#file-send')]);
  await picker.setFiles(['전달 자료.zip', 'cancel.pdf', 'fail.txt'].map(name => ({
    name, mimeType: 'text/plain', buffer: Buffer.from('fixture'),
  })));
  await p.waitForSelector('#received-list .fbar');
  await p.click('.frow:has-text("cancel.pdf") .fr-acts button');
  await p.waitForSelector('.frow.cancelled');
  assert.equal(await p.isVisible('#flist-n'), true);
  await shot(p, 'received-busy');
  await p.waitForSelector('.frow.failed .file-retry');
  await p.waitForSelector('#received-list .frow.done');
  assert.match(await p.locator('#received-list .frow.done .fr-meta').first().innerText(), /보냄/);
  await p.waitForSelector('#flist-n', { state: 'hidden' });
  assert.equal(await p.locator('#received-list li').count(), 3);
  await p.click('.frow.cancelled .fr-acts button');
  await p.click('#bd-hide');
  await p.click('#b-file');
  await p.waitForSelector('#received-list .frow.done');
  assert.equal(await p.locator('#received-list li').count(), 2);
  await shot(p, 'received-results');
  await p.evaluate(() => { TD.ipc.isTauri = true; });
  await p.click('.file-retry');
  await p.waitForSelector('#file-send[aria-busy=true]');
  await p.waitForSelector('#file-send[aria-busy=false]');
  assert.equal(await p.evaluate(() => TD.mock.picks), 1);
  await p.waitForSelector('#received-list .frow:has-text("현장 사진 모음.zip")');
  assert.equal(await p.locator('#received-list li').count(), 4);
  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  assert.equal(await p.locator('#sent-list li').count(), 0);
  await p.click('#file-request');
  await p.waitForSelector('#sent-list .frow.selecting');
  assert.equal(await p.isDisabled('#file-request'), true);
  await p.waitForSelector('#sent-list .frow.done');
  assert.equal(await p.locator('#sent-list .fr-name').innerText(), '회의자료 12월.pdf');
  assert.match(await p.locator('#sent-list .frow.done .fr-meta').innerText(), /받음/);
  assert.equal(await p.isEnabled('#file-request'), true);
  await geometry(p);
  await shot(p, 'host-sent');
  await p.click('#file-received');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  assert.equal(await p.locator('#received-list:has-text("회의자료")').count(), 0);
  await p.keyboard.press('Escape');
  assert.equal(await p.isVisible('#fcard'), false);
  assert.equal(await p.locator('#received-list li').count(), 0);
  await p.context().close();
  const old = await open(browser, { params: '&oldFiles=1' });
  await old.click('#b-file');
  assert.equal(await old.isEnabled('#file-send'), true);
  await old.click('#file-sent');
  assert.equal(await old.isDisabled('#file-request'), true);
  assert.match(await old.innerText('#file-receive-hint'), /업데이트/);
  await old.context().close();
  console.log('Files: host directions, scoped history, delayed replies, legacy capability, distinct errors, selection, cancellation, retry and dismissal passed.');
}

async function remoteReveal(browser) {
  const p = await open(browser, { monitors: 1 });
  const remote = p.locator('#received-list .frow.done .file-remote-reveal');
  const count = cmd => p.evaluate(name => calls.filter(c => c === name).length, cmd);
  const sendOne = async page => {
    await page.click('#b-file');
    await page.waitForSelector('#received-panel[aria-busy=false]');
    await page.setInputFiles('#file-pick', { name: '보고서.txt', mimeType: 'text/plain', buffer: Buffer.from('fixture') });
    await page.waitForSelector('#received-list .frow.done');
  };
  await sendOne(p);
  assert.equal(await remote.getAttribute('aria-label'), '원격 PC에서 파일 위치 열기');
  // Sent files offer the remote path first, then the remote folder, then dismissal.
  const labels = list => p.locator(list + ' .frow.done .fr-acts button').evaluateAll(all => all.map(b => b.ariaLabel));
  assert.deepEqual(await labels('#received-list'), ['원격 PC 경로 복사', '원격 PC에서 파일 위치 열기', '목록에서 지우기']);
  const remoteCopy = p.locator('.file-remote-copy');
  await p.evaluate(() => {
    TD.mock.handOffDelay = 200;
    const button = TD.$('.file-remote-copy');
    button.click();
    button.disabled = false;
    button.click();
  });
  assert.equal(await remoteCopy.getAttribute('aria-busy'), 'true');
  await p.waitForSelector('.toast:has-text("원격 PC에 경로를 복사했습니다")');
  await p.waitForSelector('.file-remote-copy[aria-busy=false]:enabled');
  assert.equal(await p.evaluate(() => TD.mock.remoteCopied.length), 1);
  assert.equal(await count('copy_transfer_path'), 0);
  await p.evaluate(() => { TD.mock.handOffDelay = 0; TD.mock.handOffError = 'Received file no longer exists'; });
  await remoteCopy.click();
  await p.waitForSelector('.toast:has-text("파일이 옮겨졌거나 삭제되었습니다")');
  await p.evaluate(() => { TD.mock.handOffError = null; });

  // Two clicks before the first reply, including one that bypasses the disabled state.
  await p.evaluate(() => {
    TD.mock.revealDelay = 400;
    const button = TD.$('.file-remote-reveal');
    button.click();
    button.disabled = false;
    button.click();
    TD.i18n.setPref('en', { user: true }); // rebuilds the row while the request is pending
    TD.i18n.setPref('ko', { user: true });
  });
  assert.equal(await remote.isDisabled(), true);
  assert.equal(await remote.getAttribute('aria-busy'), 'true');
  await p.waitForSelector('.toast:has-text("원격 PC에서 폴더를 열었습니다")');
  await p.waitForSelector('.file-remote-reveal[aria-busy=false]:enabled');
  const tid = await remote.getAttribute('data-tid');
  assert.deepEqual(await p.evaluate(() => TD.mock.remoteRevealed.map(x => x.transferId)), [tid]);
  assert.equal(await count('reveal_remote_transfer'), 1);
  assert.equal(await count('open_transfer_folder'), 0);

  // A failure explains itself and leaves the action available.
  await p.evaluate(() => { TD.mock.revealDelay = 0; TD.mock.revealError = 'Remote folder open timed out'; });
  await remote.click();
  await p.waitForSelector('.toast:has-text("원격 PC가 폴더 열기에 응답하지 않습니다")');
  await p.waitForSelector('.file-remote-reveal:enabled');

  // Received files stay on this PC.
  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  await p.click('#file-request');
  const received = p.locator('#sent-list .frow.done');
  await received.waitFor();
  assert.equal(await received.locator('.file-remote-reveal').count(), 0);
  assert.deepEqual(await labels('#sent-list'), ['내 PC 경로 복사', '내 PC에서 파일 위치 열기', '목록에서 지우기']);
  await received.locator('[aria-label="내 PC에서 파일 위치 열기"]').click();
  await received.locator('[aria-label="내 PC 경로 복사"]').click();
  await p.waitForFunction(() => TD.mock.folderOpened.length === 1 && TD.mock.pathCopied.length === 1);
  assert.equal(await count('open_transfer_folder'), 1);
  assert.equal(await count('copy_transfer_path'), 1);
  assert.equal(await count('reveal_remote_transfer'), 2);

  const blocked = async (page, text) => {
    await page.waitForFunction(tip => {
      const button = TD.$('#received-list .file-remote-reveal');
      return button?.disabled && button.dataset.tip === tip && button.ariaLabel === tip;
    }, text);
  };
  await p.click('#file-received');
  await p.waitForSelector('.file-remote-reveal:enabled');
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
  await blocked(p, '원격 PC가 잠금/보안 화면입니다');
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready', { desktop: 'winlogon' }));
  await blocked(p, '원격 PC가 잠금/보안 화면입니다');
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  await p.waitForSelector('.file-remote-reveal:enabled');
  await p.evaluate(() => TD.ipc.sendSessionControl(new URLSearchParams(location.search).get('sessionId'),
    { kind: 'setViewOnly', viewOnly: true }));
  await blocked(p, '보기 전용에서는 원격 폴더를 열 수 없습니다');
  await p.context().close();

  const old = await open(browser, { monitors: 1, params: '&oldFiles=1' });
  await sendOne(old);
  await blocked(old, '원격 PC 폴더 열기 · 상대 PC 앱을 업데이트하세요');
  await old.context().close();

  for (const language of ['en', 'ja', 'zh']) {
    const page = await open(browser, { monitors: 1, language });
    // The viewer has no launcher settings dictionary. The transfer and its
    // tooltip still have to explain when a tag was lost after file selection.
    await page.click('#b-file');
    await page.click('#file-received');
    await page.waitForSelector('#received-panel[aria-busy=false]');
    await page.evaluate(() => TD.mock.emit(TD.ipc.EVENTS.fileProgress, {
      sessionId: TD.params().get('sessionId'), transferId: 'tag-denied', direction: 'send',
      fileName: 'policy.pdf', bytesSent: 0, totalBytes: 8, state: 'failed', error: 'Peer tag not allowed',
    }));
    const meta = page.locator('#received-list [data-tid="tag-denied"] .fr-meta');
    const denied = await meta.innerText();
    assert.match(denied, { en: /no matching Tailscale tag/i, ja: /Tailscale タグ/, zh: /Tailscale 标签/ }[language]);
    assert.equal(await meta.getAttribute('data-tip'), denied);
    const result = await page.evaluate(() => [[
      'Peer tag policy unavailable', 'Invalid peer tag policy', 'Tailnet changed',
      'Too many folder open requests', 'Remote folder open already pending', 'Remote folder open timed out',
      'Unknown transfer', 'Remote transfer expired', 'Remote folder reveal requires host update',
      'Received file no longer exists', 'Cannot copy the remote path', 'Nothing here accepts the file', 'Cannot drop the file',
      'Cannot drag the file', 'Remote file request timed out', 'Remote file request requires host update',
    ].map(e => TD.ipc.errText(e)).concat([
      '이전 연결', '원격 PC 경로 복사', '원격 PC에 경로를 복사했습니다', '원격 PC에 파일을 놓았습니다', '여기에 놓기', '원격 화면에 놓으세요', '보기 전용에서는 사용할 수 없습니다',
      '원격 PC에서 파일 위치 열기', '내 PC에서 파일 위치 열기', '내 PC 경로 복사', '원격 PC에서 폴더를 열었습니다',
      '원격 PC 폴더 열기 · 상대 PC 앱을 업데이트하세요', '보기 전용에서는 원격 폴더를 열 수 없습니다', '원격 PC가 잠금/보안 화면입니다',
    ].map(key => TD.t(key))), TD.i18n.missing]);
    assert.ok(result[0].every(text => text && !/[가-힣]/.test(text)), language + JSON.stringify(result[0]));
    assert.deepEqual(result[1], [], language);
    await page.context().close();
  }
  console.log('Remote reveal: sent and received targets, one request per click burst, blocked states, errors and translations passed.');
}

// The viewer session survives a resume; the host's grants for old uploads do not.
async function remoteTransferReconnect(browser) {
  const p = await open(browser, { monitors: 1 });
  const prior = id => p.locator(`#received-list .frow[data-tid="${id}"]`);
  const reason = '이전 연결에서 보낸 파일입니다 · 원격 작업을 하려면 다시 보내세요';
  const expired = async id => {
    const row = prior(id);
    assert.match(await row.locator('.fr-meta').innerText(), /보냄.*이전 연결/);
    for (const action of ['copy', 'reveal']) {
      const button = row.locator('.file-remote-' + action);
      assert.equal(await button.isDisabled(), true);
      assert.equal(await button.getAttribute('aria-busy'), 'false');
      assert.equal(await button.getAttribute('aria-label'), reason);
      assert.equal(await button.getAttribute('data-tip'), reason);
    }
  };
  const drag = async row => {
    await row.scrollIntoViewIfNeeded();
    const box = await row.locator('.fr-name').boundingBox();
    const canvas = await p.locator('canvas.rc').boundingBox();
    await p.mouse.move(box.x + 5, box.y + box.height / 2);
    await p.mouse.down();
    await p.mouse.move(canvas.x + canvas.width * 0.75, canvas.y + canvas.height / 2, { steps: 5 });
    await p.mouse.up();
  };
  await p.evaluate(() => {
    const sessionId = TD.params().get('sessionId');
    window.upload = id => ({ sessionId, transferId: id, direction: 'send', state: 'done', fileName: id + '.txt', bytesSent: 8, totalBytes: 8 });
    window.archive = [upload('before'), upload('drag')];
    const list = TD.ipc.listSessionTransfers;
    TD.ipc.listSessionTransfers = async id => [...await list(id), ...archive];
    const invoke = TD.mock.invoke;
    window.oldCalls = [];
    window.answers = {};
    TD.mock.invoke = (cmd, args) => {
      if (args?.transferId === 'refused') return Promise.reject('Remote transfer expired');
      if (!['before', 'drag'].includes(args?.transferId)) return invoke(cmd, args);
      oldCalls.push(cmd);
      return new Promise((resolve, reject) => { answers[cmd] = { resolve, reject }; });
    };
  });
  await p.click('#b-file');
  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  await p.click('#file-request');
  await p.waitForSelector('#sent-list .frow.done');
  await p.click('#file-received');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  await prior('before').locator('.file-remote-reveal').click();
  await prior('before').locator('.file-remote-copy').click();
  await drag(prior('drag'));
  await p.waitForFunction(() => !!answers.drop_remote_transfer);
  await p.evaluate(() => {
    TD.mock.emit('tailnet://file-progress', { ...upload('late'), state: 'transferring' });
    TD.mock.emit('tailnet://file-progress', { ...upload('omitted'), state: 'transferring' });
    // Hold the old snapshot and fail the first new one: neither can restore the old actions.
    const list = TD.ipc.listSessionTransfers;
    TD.ipc.listSessionTransfers = () => new Promise(resolve => {
      window.oldList = () => resolve([upload('stale-read')]);
      TD.ipc.listSessionTransfers = async () => {
        TD.ipc.listSessionTransfers = list;
        throw new Error('Unavailable');
      };
    });
  });
  await p.click('#file-refresh');
  await p.waitForFunction(() => !!window.oldList);
  await reconnecting(p);
  await p.evaluate(() => oldList());
  await reconnected(p);
  await p.waitForFunction(() => TD.viewerState().canInput && TD.$('#received-empty').classList.contains('is-error'));
  assert.equal(await prior('stale-read').count(), 0);
  await expired('before');
  await p.evaluate(() => {
    answers.copy_remote_transfer_path.reject('Unknown transfer');
    answers.reveal_remote_transfer.resolve(true);
    answers.drop_remote_transfer.resolve(true);
    TD.mock.emit('tailnet://file-transfer-updated', { ...upload('late'), pathCopied: true });
    archive.push({ ...upload('archived'), remoteExpired: true }, upload('refused'));
    return new Promise(requestAnimationFrame);
  });
  await expired('late');
  assert.doesNotMatch(await p.locator('.toast').allTextContents().then(text => text.join(' ')),
    /옮겨졌거나 삭제|폴더를 열었습니다|파일을 놓았습니다|원격 클립보드에 복사했습니다/);
  await p.click('#file-refresh');
  await prior('archived').waitFor();
  await expired('archived');
  await expired('before');
  await shot(p, 'previous-connection');
  // The new snapshot omits an old in-flight upload. A late completion still belongs to the old link.
  assert.equal(await prior('omitted').count(), 0);
  await p.evaluate(() => TD.mock.emit('tailnet://file-transfer-updated', upload('omitted')));
  await expired('omitted');
  await drag(prior('before'));
  await p.locator('.toast.warn', { hasText: reason }).waitFor();
  await prior('before').locator('.file-remote-copy, .file-remote-reveal').evaluateAll(buttons => {
    for (const button of buttons) { button.disabled = false; button.click(); }
  });
  assert.deepEqual(await p.evaluate(() => oldCalls), ['reveal_remote_transfer', 'copy_remote_transfer_path', 'drop_remote_transfer']);
  // A native refusal can also arrive before this window learns the connection changed.
  await prior('refused').locator('.file-remote-copy').click();
  await expired('refused');

  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  await p.click('#sent-list [aria-label="내 PC에서 파일 위치 열기"]');
  await p.click('#sent-list [aria-label="내 PC 경로 복사"]');
  await p.click('#file-inbox');
  await p.waitForFunction(() => TD.mock.folderOpened.length === 1 && TD.mock.pathCopied.length === 1 && TD.mock.downloadsOpened === 1);
  await p.click('#file-received');
  await p.setInputFiles('#file-pick', { name: 'fresh.txt', mimeType: 'text/plain', buffer: Buffer.from('fresh') });
  const fresh = p.locator('#received-list .frow.done', { hasText: 'fresh.txt' });
  await fresh.locator('.file-remote-copy').click();
  await fresh.locator('.file-remote-reveal').click();
  await drag(fresh);
  await p.waitForFunction(() => TD.mock.remoteDrops.length === 1);
  const id = await fresh.getAttribute('data-tid');
  assert.deepEqual(await p.evaluate(() => [TD.mock.remoteCopied[0], TD.mock.remoteRevealed[0].transferId, TD.mock.remoteDrops[0].transferId]), [id, id, id]);
  await expired('before');
  await expired('refused');

  // Revocation is independent of progress ordering, including a read that loses a race with a live tick.
  await p.evaluate(() => {
    const tick = (id, bytesSent, remoteExpired) => ({ ...upload(id), state: 'transferring', bytesSent, remoteExpired });
    for (const id of ['duplicate', 'older', 'during-read']) TD.mock.emit('tailnet://file-progress', tick(id, 5, false));
    TD.mock.emit('tailnet://file-transfer-updated', tick('duplicate', 5, true));
    TD.mock.emit('tailnet://file-progress', tick('older', 4, true));
    TD.ipc.listSessionTransfers = async () => {
      TD.mock.emit('tailnet://file-progress', tick('during-read', 7, false));
      return [tick('duplicate', 5, false), tick('older', 5, false), tick('during-read', 3, true)];
    };
  });
  await p.click('#file-refresh');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  assert.equal(await prior('during-read').locator('.fbar').getAttribute('value'), '87');
  for (const id of ['duplicate', 'older', 'during-read']) {
    await p.evaluate(id => {
      TD.mock.emit('tailnet://file-transfer-updated', { ...upload(id), remoteExpired: false, pathCopied: true });
      TD.mock.emit('tailnet://file-progress', upload(id));
    }, id);
    await expired(id);
  }
  assert.equal(await p.locator('.toast', { hasText: '보낸 파일 경로를 원격 클립보드에 복사했습니다' }).count(), 0);
  await p.context().close();
}

async function rowDrag(browser) {
  const p = await open(browser, { monitors: 1 });
  const count = cmd => p.evaluate(name => calls.filter(c => c === name).length, cmd);
  await p.click('#b-file');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  await p.setInputFiles('#file-pick', { name: '보고서.txt', mimeType: 'text/plain', buffer: Buffer.from('fixture') });
  const sent = p.locator('#received-list .frow.done .fr-name');
  await sent.waitFor();
  const canvas = await p.locator('canvas.rc').boundingBox();
  const at = { x: canvas.x + canvas.width * 0.75, y: canvas.y + canvas.height / 2 };
  const grab = async (row, to) => {
    const box = await row.boundingBox();
    await p.mouse.move(box.x + 12, box.y + box.height / 2);
    await p.mouse.down();
    await p.mouse.move(to.x, to.y, { steps: 5 });
  };

  // A plain click on a row is not a drag.
  await sent.click();
  assert.equal(await p.locator('#pane-drag-ghost').isVisible(), false);

  // The drop point reaches the host. No remote input is sent while dragging.
  const before = await count('send_session_input');
  await grab(sent, at);
  await p.waitForSelector('.pane.file-target');
  assert.match(await p.innerText('#pane-drag-ghost'), /보고서\.txt[^]*여기에 놓기/);
  await shot(p, 'row-drag');
  assert.equal(await count('send_session_input'), before);
  await p.mouse.up();
  await p.waitForSelector('.toast:has-text("원격 PC에 파일을 놓았습니다")');
  const [drop] = await p.evaluate(() => TD.mock.remoteDrops);
  assert.equal(drop.monitorId, 1);
  assert.ok(Math.abs(drop.normX - 7500) < 200 && Math.abs(drop.normY - 5000) < 200, JSON.stringify(drop));
  assert.equal(await p.locator('.pane.file-target, #pane-drag-ghost:visible').count(), 0);
  assert.equal(await p.isVisible('#fcard'), true);

  // Escape ends the drag alone. A release over the card itself drops nothing.
  await grab(sent, at);
  await p.waitForSelector('.pane.file-target');
  await p.keyboard.press('Escape');
  await p.mouse.up();
  const box = await p.locator('#fcard').boundingBox();
  await grab(sent, { x: box.x + box.width / 2, y: box.y + 10 });
  await p.mouse.up();
  assert.equal(await p.isVisible('#fcard'), true);
  assert.equal(await count('drop_remote_transfer'), 1);

  // The remote window may refuse the file.
  await p.evaluate(() => { TD.mock.handOffError = 'Nothing here accepts the file'; });
  await grab(sent, at);
  await p.mouse.up();
  await p.waitForSelector('.toast:has-text("여기에는 파일을 놓을 수 없습니다")');

  // The pointer controls the remote PC again afterwards.
  const resumed = await count('send_session_input');
  await p.mouse.move(at.x - 60, at.y - 40, { steps: 3 });
  await p.waitForFunction(n => calls.filter(c => c === 'send_session_input').length > n, resumed);

  // Pausing blocks all three remote actions for the same reason.
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
  await p.waitForFunction(() => TD.viewerState().privacyPaused);
  const reason = await p.evaluate(() => TD.t('상대가 화면 공유를 일시 중지한 동안에는 사용할 수 없습니다'));
  for (const button of ['.file-remote-reveal', '.file-remote-copy']) {
    assert.equal(await p.isDisabled(button), true);
    assert.equal(await p.getAttribute(button, 'data-tip'), reason);
    assert.equal(await p.getAttribute(button, 'aria-label'), reason);
  }
  await grab(sent, at);
  await p.mouse.up();
  await p.locator('.toast.warn', { hasText: reason }).waitFor();
  assert.equal(await count('drop_remote_transfer'), 2);
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
  await p.waitForFunction(() => TD.viewerState().canInput);

  // Received files join a Windows drag as soon as the pointer moves.
  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  await p.click('#file-request');
  const received = p.locator('#sent-list .frow.done .fr-name');
  await received.waitFor();
  await grab(received, at);
  await p.waitForFunction(() => TD.mock.draggedOut.length === 1);
  await p.mouse.up();
  assert.equal(await p.locator('#pane-drag-ghost').isVisible(), false);
  assert.equal(await count('drop_remote_transfer'), 2);
  await p.context().close();

  // An older host explains itself instead of starting a drag.
  const old = await open(browser, { monitors: 1, params: '&oldFiles=1' });
  await old.click('#b-file');
  await old.waitForSelector('#received-panel[aria-busy=false]');
  await old.setInputFiles('#file-pick', { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('x') });
  await old.waitForSelector('#received-list .frow.done');
  assert.equal(await old.isDisabled('.file-remote-copy'), true);
  const row = await old.locator('#received-list .fr-name').boundingBox();
  await old.mouse.move(row.x + 5, row.y + 5);
  await old.mouse.down();
  await old.mouse.move(at.x, at.y, { steps: 4 });
  await old.waitForSelector('.toast:has-text("상대 PC의 앱을 업데이트하세요")');
  await old.mouse.up();
  assert.deepEqual(await old.evaluate(() => TD.mock.remoteDrops), []);
  await old.context().close();
  console.log('Row drag: remote drop point, cancel, refusal, resumed input, local drag and legacy host passed.');
}

async function rawPointer(browser) {
  const p = await open(browser, { monitors: 1 });
  const box = await p.locator('canvas.rc').boundingBox();
  const x = box.x + box.width / 2, y = box.y + box.height / 2;
  await moveTo(p, x, y);
  await p.evaluate(() => {
    window.seen = { raw: 0, aligned: 0 };
    window.points = [];
    const canvas = TD.$('canvas.rc');
    canvas.addEventListener('pointerrawupdate', () => { seen.raw++; });
    canvas.addEventListener('pointermove', () => { seen.aligned++; });
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input') points.push(args.event);
      return invoke(cmd, args);
    };
  });
  await p.mouse.move(x + 40, y + 20);
  await p.waitForFunction(() => seen.raw === 1 && seen.aligned === 1 && points.length);
  await p.waitForTimeout(50);
  assert.equal(await p.evaluate(() => points.filter(e => e.kind === 'mouseMove').length), 1, 'The aligned echo must not be sent again');
  // Scripted pointermove still works after raw input was seen.
  await p.evaluate(([clientX, clientY]) => TD.$('canvas.rc').dispatchEvent(
    new PointerEvent('pointermove', { pointerId: 1, clientX, clientY, bubbles: true })), [x - 40, y - 20]);
  await p.waitForFunction(() => points.filter(e => e.kind === 'mouseMove').length === 2);
  await p.context().close();
  console.log('Raw pointer: one send per sample and pointermove fallback passed.');
}

async function fileDrop(browser) {
  const p = await open(browser, { width: 960, height: 640, monitors: 1 });
  const client = await p.context().newCDPSession(p);
  const dir = fs.mkdtempSync(path.join(require('node:os').tmpdir(), 'td-drop-'));
  const fixture = path.join(dir, '전송 확인.txt');
  fs.writeFileSync(fixture, 'TailnetDesk drag-and-drop test');
  const drag = (type, x, y, files = [fixture]) => client.send('Input.dispatchDragEvent',
    { type, x, y, data: { items: [], files, dragOperationsMask: 1 } });
  const series = ['하나.txt', '둘.txt', '셋.txt'].map(name => path.join(dir, name));
  try {
    await p.click('#b-file');
    await p.waitForSelector('#fcard');
    await p.evaluate(() => {
      const card = TD.$('#fcard');
      window.hiddenCount = 0;
      new MutationObserver(changes => {
        for (const event of changes) if (event.oldValue === null) ++window.hiddenCount;
      }).observe(card, { attributes: true, attributeFilter: ['hidden'], attributeOldValue: true });
    });
    const anchored = async () => {
      const box = await p.locator('#fcard').boundingBox();
      assert.ok(box && Math.abs(box.x - 10) <= 1 && Math.abs(640 - box.y - box.height - 10) <= 1, JSON.stringify(box));
    };
    await anchored();
    await p.click('#b-custom');
    await p.waitForSelector('#cpop');
    await p.click('#b-custom');
    await p.click('#b-collapse');
    await p.waitForSelector('#tb[inert]', { state: 'attached' });
    await anchored();
    const count = () => p.evaluate(() => calls.filter(c => c === 'send_session_input').length);
    const before = await count();
    await p.mouse.move(680, 240);
    await p.mouse.down();
    await p.mouse.move(740, 380, { steps: 6 });
    await p.mouse.up();
    await p.mouse.wheel(0, 100);
    await p.keyboard.press('a');
    await p.waitForFunction(n => calls.filter(c => c === 'send_session_input').length >= n + 5, before);
    await anchored();
    await p.click('#file-sent');
    await p.waitForSelector('#sent-panel[aria-busy=false]');
    await p.evaluate(() => window.dispatchEvent(new Event('blur')));
    await drag('dragEnter', 700, 300);
    await drag('dragOver', 152, 544);
    await p.waitForSelector('#fcard.drop-ready');
    assert.equal(await p.isVisible('#drop'), false);
    await shot(p, 'drop-ready');
    await drag('dragCancel', 152, 544);
    await p.mouse.move(152, 544);
    await p.waitForSelector('#fcard:not(.drop-ready)');
    assert.equal(await p.isVisible('#sent-panel'), true);
    await drag('dragEnter', 690, 300);
    await drag('dragOver', 152, 544);
    await drag('drop', 152, 544);
    await p.evaluate(() => window.dispatchEvent(new Event('focus')));
    await p.waitForSelector('#received-panel .fbar');
    await shot(p, 'drop-progress');
    await p.waitForSelector('#received-list .frow.done:has-text("전송 확인.txt")');
    await p.mouse.move(790, 280);
    await p.waitForTimeout(3500);
    await anchored();
    assert.deepEqual(await p.evaluate(() => [hiddenCount, calls.filter(c => c === 'send_file_to_peer').length]), [0, 1]);
    assert.equal(await p.locator('#fcard.drop-ready, #drop:visible').count(), 0);
    await shot(p, 'drop-sent');
    await p.focus('#file-received');
    await p.keyboard.press('Escape');
    assert.equal(await p.isVisible('#fcard'), false);
    await drag('dragEnter', 680, 300);
    await drag('dragOver', 690, 290);
    await p.waitForSelector('#drop');
    await drag('drop', 690, 290);
    await p.waitForFunction(() => TD.$$('#received-list .frow.done').length === 2);
    await p.waitForTimeout(3500);
    await anchored();
    assert.equal(await p.evaluate(() => calls.filter(c => c === 'send_file_to_peer').length), 2);
    assert.equal(await p.locator('#tb').evaluate(el => el.inert), true);
    // A slow first file must not defer claiming the second until another drop.
    for (const file of series) fs.writeFileSync(file, 'TailnetDesk consecutive drop');
    await p.evaluate(() => {
      const original = TD.ipc.sendFileToPeer;
      const paused = new Promise(resolve => { window.resumeFirst = resolve; });
      window.submittedFiles = [];
      TD.ipc.sendFileToPeer = async (session, file) => {
        submittedFiles.push(file);
        if (submittedFiles.length === 1) await paused;
        return original(session, file);
      };
    });
    for (const batch of [series.slice(0, 2), series.slice(2)]) {
      await drag('dragEnter', 700, 300, batch);
      await drag('dragOver', 152, 544, batch);
      await drag('drop', 152, 544, batch);
    }
    assert.deepEqual(await p.evaluate(() => submittedFiles), ['하나.txt', '둘.txt', '셋.txt']);
    await p.evaluate(() => resumeFirst());
    await p.waitForFunction(() => TD.$$('#received-list .frow.done').length === 5);
    assert.equal(await p.isVisible('#received-panel'), true);
    assert.equal(await p.evaluate(() => calls.filter(c => c === 'send_file_to_peer').length), 5);
    await anchored();
    await p.click('#bd-hide');
    await p.waitForSelector('#fcard', { state: 'hidden' });
  } finally {
    await p.context().close();
    for (const file of series) if (fs.existsSync(file)) fs.unlinkSync(file);
    fs.unlinkSync(fixture);
    fs.rmdirSync(dir);
  }
  console.log('File drop: blur and focus, cancel, progress, persistent bottom left, consecutive drops and exactly one send per file passed.');
}

async function deliberateReveal(browser) {
  const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 } });
  const p = await ctx.newPage();
  await p.addInitScript(() => localStorage.setItem('td.mock.prefs', JSON.stringify({
    toolbarClickOnly: false, toolbarDefaultsV2: true, theme: 'dark', language: 'ko'
  })));
  await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-cues&lang=ko&monitorId=1&monitors=1');
  await p.waitForFunction(() => window.TD?.viewerState?.().canInput && !TD.$('#qa-dock').hidden);
  const closed = async () => assert.deepEqual(await p.evaluate(() => [
    TD.viewerState().clickOnly, TD.$('#tb').inert, TD.$('#rail').inert,
    TD.$('#handle').ariaExpanded
  ]), [false, true, true, 'false']);
  await closed();
  const handle = await p.locator('#handle').boundingBox();
  const cx = handle.x + handle.width / 2, cy = handle.y + handle.height / 2;
  for (const [x, y] of [[20, 2], [cx - 230, 1], [cx + 195, 4], [1250, 3], [1279, 200],
    [1240, 420], [1278, 590], [cx + 114, cy], [cx, cy + 42]]) {
    await p.mouse.move(x, y);
    await closed();
  }
  await p.waitForFunction(() => getComputedStyle(TD.$('#handle')).opacity === '1');
  await shot(p, 'near-top-still-closed');
  await p.mouse.move(cx, 245);
  await p.mouse.down();
  await p.mouse.move(cx, cy, { steps: 10 });
  await p.mouse.move(1278, 400, { steps: 8 });
  await closed();
  await p.mouse.up();
  await p.mouse.move(cx, cy + 35);
  await p.waitForFunction(() => getComputedStyle(TD.$('#handle')).opacity === '1');
  await p.mouse.move(cx, cy);
  await p.waitForSelector('#tb:not([inert])');
  await shot(p, 'on-top-open');
  await p.mouse.move(640, 350);
  await p.waitForFunction(() => TD.$('#tb').inert);
  await closed();
  await ctx.close();
  console.log('Only the folded button reveals the toolbar. Startup, near and distant edges, and held drags stay closed.');
}

// The toolbar shows itself for the first connections, because its folded handle is invisible.
async function toolbarIntro(browser) {
  const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 }, reducedMotion: 'reduce' });
  for (let visit = 1; visit <= 4; visit++) {
    const p = await ctx.newPage();
    await p.addInitScript(() => localStorage.setItem('td.mock.prefs', JSON.stringify({
      toolbarClickOnly: false, toolbarDefaultsV2: true, theme: 'dark', language: 'ko'
    })));
    await p.goto(origin + '/viewer.html?mock=1&intro=1&sessionId=sess-intro-' + visit + '&lang=ko&monitorId=1&monitors=1');
    await p.waitForFunction(() => window.TD?.viewerState?.().canInput && !TD.$('#stage').classList.contains('waiting'));
    if (visit > 3) {
      await p.waitForTimeout(400);
      assert.equal(await p.evaluate(() => TD.$('#tb').inert), true, 'only three times');
    } else {
      await p.waitForFunction(() => !TD.$('#tb').inert);
      assert.match(await p.locator('.toasts').innerText(), /툴바는 화면 가장자리의 손잡이나 .+로 다시 열 수 있습니다/);
      assert.equal(await p.evaluate(() => TD.$('#ov').contains(document.activeElement)), false, 'keys still go to the remote PC');
      if (visit === 1) await p.waitForFunction(() => TD.$('#tb').inert, null, { timeout: 9000 });
    }
    assert.equal(await p.evaluate(() => localStorage.getItem('td.toolbarIntro')), String(Math.min(visit, 3)));
    await p.close();
  }
  await ctx.close();
  console.log('Toolbar introduction: three times, folds again and takes no focus.');
}

async function pauseBlocksFileAndSas(browser) {
  const p = await open(browser, { monitors: 1, params: '&sas=1', prefs: { hiddenToolbarItems: [] } });
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.sentActions = [];
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_control' && args.command.kind === 'sendSas') sentActions.push('sas');
      if (cmd === 'send_file_to_peer' || cmd === 'pick_and_send_files') sentActions.push('file');
      return invoke(cmd, args);
    };
  });
  assert.equal(await p.isEnabled('#b-sas'), true);
  await p.click('#b-file');
  const choose = async () => (await Promise.all([p.waitForEvent('filechooser'), p.click('#file-send')]))[0];
  const pending = await choose();
  // The browser mock advances layout and privacy independently.
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
  await p.waitForFunction(() => TD.viewerState().privacyPaused);
  const reason = await p.evaluate(() => TD.t('상대가 화면 공유를 일시 중지한 동안에는 사용할 수 없습니다'));
  assert.equal(await p.isDisabled('#file-send'), true);
  assert.equal(await p.innerText('#file-send-hint'), reason);
  assert.equal(await p.getAttribute('#b-sas', 'aria-disabled'), 'true');
  await p.evaluate(() => { TD.$('#file-send').click(); TD.$('#b-sas').click(); });
  await p.locator('.toast.warn', { hasText: reason }).waitFor();
  assert.deepEqual(await p.evaluate(() => sentActions), []);

  const resumed = await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
  await p.waitForFunction(() => TD.viewerState().canInput && !TD.viewerState().privacyPaused);
  const file = { name: 'sample.txt', mimeType: 'text/plain', buffer: Buffer.from('fixture') };
  await pending.setFiles(file);
  assert.deepEqual(await p.evaluate(() => sentActions), []);
  assert.equal(await p.isEnabled('#b-sas'), true);
  // Both hosts can report only the final resume, at the previous layout epoch.
  const beforePause = await choose();
  await p.evaluate(({ sessionId, privacyEpoch }) => {
    TD.mock.emit('tailnet://host-privacy-changed', { sessionId, paused: false, epoch: privacyEpoch });
  }, resumed);
  await beforePause.setFiles(file);
  assert.deepEqual(await p.evaluate(() => sentActions), []);

  // A fresh choice survives ordinary settings sync and stale notices.
  const fresh = await choose();
  await p.evaluate(({ sessionId, privacyEpoch }) => {
    const snapshot = { sessionId, state: 'connected', privacyPaused: false };
    TD.mock.emit('tailnet://session-state', snapshot);
    TD.mock.emit('tailnet://session-state', snapshot);
    TD.mock.emit('tailnet://host-privacy-changed', { sessionId, paused: false, epoch: privacyEpoch - 1 });
  }, resumed);
  await fresh.setFiles(file);
  await p.evaluate(() => TD.$('#b-sas').click());
  assert.deepEqual(await p.evaluate(() => sentActions), ['file', 'sas']);
  await p.context().close();
  await privacyNoticeOrdering(browser);
  await nativePickerPause(browser);
}

async function privacyNoticeOrdering(browser) {
  const p = await open(browser, { monitors: 1, params: '&sas=1&stateepoch=0', prefs: { hiddenToolbarItems: [] } });
  await p.click('#b-file');
  await p.evaluate(() => {
    TD.ipc.isTauri = true;
    const { sessionId, epoch } = TD.mock.setSessionSilent(null, {});
    window.notice = (paused, epoch) => TD.mock.emit('tailnet://host-privacy-changed', { sessionId, paused, epoch });
    window.broadcast = patch => TD.mock.emit('tailnet://session-state', { sessionId, state: 'connected', ...patch });
    notice(true, epoch - 1);
  });
  assert.equal(await p.isEnabled('#file-send'), true, 'new window starts at its snapshot epoch');
  await p.evaluate(() => {
    const { sessionId } = TD.mock.setSessionSilent(null, { epoch: 8 });
    TD.mock.emit('tailnet://desktop-state', { sessionId, displayState: 'ready', epoch: 8, controllable: true });
    notice(true, 7);
  });
  assert.equal(await p.isEnabled('#file-send'), true, 'desktop event advances the layout epoch');

  for (const [paused, viewOnly] of [[true, true], [false, false], [false, true]]) {
    await p.evaluate(paused => {
      // The last read catches a pause that is coalesced away before delivery.
      TD.mock.setSessionSilent(null, { privacyPaused: !paused });
      const invoke = TD.mock.invoke;
      window.releaseRead = null;
      TD.mock.invoke = async (cmd, args) => {
        const result = await invoke(cmd, args);
        if (cmd !== 'get_session_info') return result;
        TD.mock.invoke = invoke;
        await new Promise(resolve => { window.releaseRead = resolve; });
        return result;
      };
      const { sessionId } = TD.mock.setSessionSilent(null, {});
      TD.mock.emit('tailnet://active-monitors', { sessionId, monitorIds: [1] });
    }, paused);
    await p.waitForFunction(() => !!window.releaseRead);
    await p.evaluate(({ paused, viewOnly }) => {
      // Only the retried read can supply the new view-only flag.
      TD.mock.setSessionSilent(null, { privacyPaused: paused, viewOnly });
      notice(paused, 8);
      releaseRead();
    }, { paused, viewOnly });
    await p.waitForFunction(viewOnly => TD.$('#b-mode').getAttribute('aria-pressed') === String(viewOnly), viewOnly);
    await p.evaluate(paused => {
      broadcast({ privacyPaused: !paused });
      notice(!paused, 7);
    }, paused);
    assert.equal(await p.evaluate(() => TD.viewerState().privacyPaused), paused);
    assert.equal(await p.isDisabled('#file-send'), paused || viewOnly);
    assert.equal(await p.getAttribute('#b-sas', 'aria-disabled'), paused || viewOnly ? 'true' : null);
    if (paused) {
      assert.equal(await p.innerText('#file-send-hint'), await p.getAttribute('#b-sas', 'data-tip'));
      assert.equal(await p.isVisible('#card.privacy'), true);
    }
  }
  await p.evaluate(() => notice(true, 8));
  await reconnecting(p);
  assert.equal(await p.getAttribute('#b-sas', 'data-tip'), await p.evaluate(() => TD.t('재연결 중')));
  await p.evaluate(() => TD.mock.setSessionSilent(null, { epoch: 2, privacyPaused: false, viewOnly: false }));
  await reconnected(p);
  await p.waitForFunction(() => TD.viewerState().canInput);
  await p.evaluate(() => notice(true, 1));
  assert.equal(await p.isEnabled('#file-send'), true, 'recovered window uses its snapshot epoch');
  await p.evaluate(() => notice(true, 2));
  assert.equal(await p.isDisabled('#file-send'), true, 'new connection accepts a lower baseline');
  await p.evaluate(() => broadcast({ state: 'disconnected' }));
  assert.equal(await p.getAttribute('#b-sas', 'data-tip'), await p.evaluate(() => TD.t('연결이 끝났습니다')));
  await p.context().close();
}

async function nativePickerPause(browser) {
  const p = await open(browser, { monitors: 1, language: 'en' });
  await p.click('#b-file');
  const reason = await p.evaluate(() => {
    TD.ipc.isTauri = true;
    TD.ipc.pickAndSendFiles = () => new Promise((_, reject) => { window.rejectPick = reject; });
    return TD.t('상대가 화면 공유를 일시 중지한 동안에는 사용할 수 없습니다');
  });
  const changed = 'Connection changed during file selection';
  for (const [events, error] of [
    [[true], 'File transfer is unavailable'],
    [[true, false], changed],
    [[false], changed],
    [[], changed],
    [[], 'File transfer is unavailable'],
  ]) {
    await p.click('#file-send');
    await p.evaluate(({ events, error }) => {
      const { sessionId, epoch } = TD.mock.setSessionSilent(null, {});
      for (const paused of events) TD.mock.emit('tailnet://host-privacy-changed', { sessionId, paused, epoch });
      rejectPick(error);
    }, { events, error });
    await p.waitForFunction(() => TD.$('#file-send').getAttribute('aria-busy') === 'false');
    const toast = p.locator(events.length ? '.toast.warn' : '.toast.err');
    assert.equal(await toast.locator('.toast-message').innerText(), events.length ? reason :
      await p.evaluate(() => TD.t('파일 보내기 실패') + ' · ' + TD.ipc.errText('File transfer is unavailable')));
    await toast.locator('button').click();
    if (events.at(-1)) await p.evaluate(() => {
      const { sessionId, epoch } = TD.mock.setSessionSilent(null, {});
      TD.mock.emit('tailnet://host-privacy-changed', { sessionId, paused: false, epoch });
    });
  }
  await p.context().close();
}

// Ending the session here is not a lost connection, whichever answer comes first.
async function leavingOnPurpose(browser) {
  const p = await open(browser, { monitors: 1 });
  await p.evaluate(() => {
    window.close = () => {};
    const invoke = TD.mock.invoke;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd === 'close_viewer_window') return true;
      const result = await invoke(cmd, args);
      if (cmd === 'disconnect_session') await new Promise(done => { window.finishDisconnect = done; });
      return result;
    };
  });
  await p.click('#b-disc');
  await p.waitForFunction(() => window.finishDisconnect && TD.viewerState().ended);
  const title = () => p.locator('#card-title').innerText();
  assert.equal(await title(), '연결을 끊었습니다');
  assert.equal(await p.locator('#card-actions button').count(), 1, 'no reconnect after leaving');
  await p.evaluate(() => finishDisconnect());
  await p.waitForTimeout(100);
  assert.equal(await title(), '연결을 끊었습니다');
  await p.context().close();
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const other = await open(browser, { monitors: 1, language });
    const raw = ['Ctrl+Alt+Del could not be sent', 'SoftwareSASGeneration policy is not enabled'];
    const [sent, policy] = await other.evaluate(list => list.map(e => TD.ipc.errText(e)), raw);
    assert.match(sent, /Ctrl\+Alt\+Del/);
    assert.notEqual(sent, raw[0], language);
    assert.notEqual(sent, policy, language);
    if (language !== 'ko') assert.doesNotMatch(sent, /[가-힣]/);
    await other.context().close();
  }
  console.log('Leaving on purpose and an unsent Ctrl+Alt+Del each say what happened.');
}

// The file arrived but one side was not told, or nobody knows: neither is called a plain success or a failure.
async function unconfirmedTransfers(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const p = await open(browser, { monitors: 1, language, width: 720, height: 480 });
    await p.evaluate(() => {
      const list = TD.mock.invoke, sessionId = TD.params().get('sessionId');
      const row = (transferId, direction, state, error) => ({ sessionId, transferId, direction, fileName: transferId + '.bin', totalBytes: 2048, bytesSent: 2048, state, error });
      TD.mock.invoke = (cmd, args) => (cmd === 'list_session_transfers' ? Promise.resolve([
        row('unknown', 'send', 'failed', 'Completion unconfirmed'), row('refused', 'send', 'failed', 'Download failed'), row('sent', 'send', 'done', null),
        row('saved', 'receive', 'done', 'File saved, completion unconfirmed: File transfer timed out'), row('got', 'receive', 'done', null)]) : list(cmd, args));
    });
    await p.click('#b-file');
    const meta = id => p.locator('[data-tid="' + id + '"] .fr-meta').textContent();
    await p.locator('[data-tid="unknown"]').waitFor();
    const [unknown, failed, sent, got, untold] = await p.evaluate(list => list.map(text => TD.t(text)), ['완료 여부 미확인 · 상대 PC를 확인하세요', '실패', '보냄', '받음', '상대 PC에는 완료로 표시되지 않을 수 있습니다']);
    assert.equal(await meta('unknown'), unknown, language);
    assert.equal(await p.locator('[data-tid="unknown"] .fr-meta').getAttribute('data-tip'), unknown);
    assert.ok((await meta('refused')).startsWith(failed + ' · '), language);
    assert.equal(await meta('sent'), '2 KB · ' + sent);
    await p.click('#file-sent');
    await p.locator('[data-tid="saved"]').waitFor();
    assert.equal(await meta('saved'), '2 KB · ' + got + ' · ' + untold, language);
    assert.equal(await p.locator('[data-tid="saved"] .fr-meta').getAttribute('data-tip'), '2 KB · ' + got + ' · ' + untold);
    assert.equal(await meta('got'), '2 KB · ' + got);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  console.log('File transfers: an unconfirmed result is shown as such on both sides.');
}

// Only a session that is already gone counts as ended when the command fails. Anything else keeps the window and says so.
async function disconnectFails(browser) {
  for (const [language, error, gone] of [['ko', 'Background task stopped'], ['en', 'State unavailable'], ['zh', 'Access denied'], ['ja', 'State unavailable'], ['ko', 'Session unavailable', true], ['en', 'Unknown session', true]]) {
    const p = await open(browser, { monitors: 1, language });
    await p.evaluate(error => {
      window.closes = 0;
      window.close = () => { closes++; };
      const invoke = TD.mock.invoke;
      window.refuse = true;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'close_viewer_window') return true;
        if (cmd === 'disconnect_session' && refuse) throw error;
        return invoke(cmd, args);
      };
    }, error);
    await p.click('#b-disc');
    if (!gone) {
      const toast = p.locator('.toast.err .toast-message');
      await toast.waitFor();
      const [text, what, why] = await p.evaluate(error => [TD.$('.toast.err .toast-message').textContent, TD.t('연결을 끊지 못했습니다'), TD.ipc.errText(error)], error);
      assert.equal(text, what + ' · ' + why);
      assert.deepEqual(await p.evaluate(() => { const s = TD.viewerState(); return [s.ended, s.canInput, closes]; }), [false, true, 0], language);
      // A connection that is lost later is not one the user has ended.
      await p.evaluate(() => { refuse = false; });
      await p.click('#b-disc');
    }
    await p.waitForFunction(() => TD.viewerState().ended && closes > 0);
    assert.equal(await p.locator('#card-title').innerText(), await p.evaluate(() => TD.t('연결을 끊었습니다')));
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  // A second press while the first is on its way asks nothing again, and a failure leaves no trace:
  // when the connection is lost afterwards, the user has not ended it.
  for (const language of ['ko', 'en']) {
    const p = await open(browser, { monitors: 1, language });
    await p.evaluate(() => {
      window.close = () => {};
      window.asked = 0;
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'disconnect_session') return invoke(cmd, args);
        asked++;
        await new Promise(resolve => { window.answer = resolve; });
        throw 'State unavailable';
      };
    });
    await p.click('#b-disc');
    await p.waitForFunction(() => window.answer);
    await p.click('#b-disc');
    await p.evaluate(() => new Promise(resolve => setTimeout(resolve, 60)));
    assert.equal(await p.evaluate(() => asked), 1, language);
    await p.evaluate(() => answer());
    await p.locator('.toast.err').waitFor();
    await p.evaluate(() => TD.mock.simulateReconnect(null, { okAt: 1, reason: 'other' }));
    await p.waitForFunction(() => TD.viewerState().ended);
    assert.equal(await p.locator('#card-title').innerText(), await p.evaluate(() => TD.t('원격 연결이 끊어졌습니다')), language);
    await p.context().close();
  }
  console.log('Disconnect: a failure is shown and the window stays, a session that is gone counts as ended.');
}

async function surfaces(browser) {
  const p = await open(browser, { motion: true, theme: 'light' });
  const idle = () => p.waitForFunction(() => TD.$('#tb').inert && !TD.$('#handle').inert &&
    getComputedStyle(TD.$('#handle')).opacity === '1' && getComputedStyle(TD.$('#tb')).visibility === 'hidden');
  const expanded = () => p.waitForFunction(() => !TD.$('#tb').inert && TD.$('#handle').inert &&
    getComputedStyle(TD.$('#handle')).visibility === 'hidden' && getComputedStyle(TD.$('#tb')).opacity === '1');
  await expanded();
  assert.equal(await p.isVisible('#handle'), false);
  assert.deepEqual(await p.evaluate(() => ['#tb', '#handle', '#rail'].map(s =>
    getComputedStyle(TD.$(s)).transitionDuration.split(',').some(n => parseFloat(n) > 0))), [true, true, true]);
  await p.click('#b-collapse');
  await idle();
  const cueHidden = selector => p.waitForFunction(selector => {
    const style = getComputedStyle(TD.$(selector));
    return style.visibility === 'hidden' && style.opacity === '0' && style.pointerEvents === 'none';
  }, selector);
  await p.mouse.move(620, 370);
  await cueHidden('#handle');
  await cueHidden('#rail-tab');
  await shot(p, 'idle');
  await p.mouse.move(640, 36);
  await idle();
  await shot(p, 'folded');
  await p.click('#handle');
  await expanded();
  await p.click('#mseg [aria-checked=true]');
  await p.waitForSelector('.monitor-menu [data-op=move]');
  await p.keyboard.press('Escape');
  await p.click('#b-custom');
  await p.click('#custom-perf');
  await p.focus('#custom-transparency');
  await p.keyboard.press('Home');
  await p.keyboard.press('End');
  assert.equal(await p.inputValue('#custom-transparency'), '40');
  // One material: the file manager and the dock wear exactly what the toolbar wears.
  const glass = () => p.evaluate(() => ['#tb', '#fcard', '#rail', '#rail-pop', '.perf-values', '#perf-close']
    .map(s => getComputedStyle(TD.$(s)).backgroundColor));
  const colors = await glass();
  assert.deepEqual(await p.evaluate(() =>
    ['#tb', '#handle', '#fcard', '#rail', '#rail-tab', '.perf-values', '#perf-close']
      .filter(s => getComputedStyle(TD.$(s)).backdropFilter !== 'none')), []);
  // The slider spends half its travel on opacity, so its 40% maximum still leaves a readable 0.8.
  assert.ok(colors.every(color => color === colors[0] && /, 0\.8\)$/.test(color)), colors.join('/'));
  // Popups of the toolbar are for reading, so the remote screen never shows through them.
  const popups = await p.evaluate(() => TD.$$('#ov .pop').map(el => [el.id, getComputedStyle(el).backgroundColor]));
  assert.ok(popups.some(([id]) => id === 'cpop'));
  for (const [id, color] of popups) assert.equal(color, 'rgb(250, 250, 252)', id);
  await p.click('#b-custom');
  await p.mouse.move(1240, 400);
  await p.waitForFunction(() => getComputedStyle(TD.$('#rail-tab')).opacity === '1');
  await shot(p, 'edge');
  await p.hover('#rail-tab');
  await p.waitForTimeout(220);
  assert.equal(await p.locator('#rail').evaluate(el => el.inert), true);
  await p.click('#rail-tab');
  await p.waitForSelector('#qa-dock.held #rail');
  await cueHidden('#rail-tab');
  await p.click('#rail-settings');
  await p.waitForSelector('#rail-click-only[aria-checked=true]');
  assert.equal(await p.inputValue('#rail-transparency'), '40');
  await p.focus('#rail-transparency');
  await p.keyboard.press('ArrowLeft');
  assert.equal(await p.inputValue('#custom-transparency'), '39');
  const stepped = await glass();
  const steppedAlpha = Number(/, ([0-9.]+)\)$/.exec(stepped[0])?.[1]);
  assert.ok(stepped.every(color => color === stepped[0]) && Math.abs(steppedAlpha - 0.805) < 0.003,
    'Every surface steps with the slider: ' + stepped.join('/'));
  await shot(p, 'rail-settings');
  await p.keyboard.press('End');
  await p.click('#rail-click-only');
  await p.waitForFunction(() => !TD.viewerState().clickOnly && TD.$('#custom-click-only').ariaChecked === 'false');
  await p.click('#rail-collapse');
  await p.waitForSelector('#rail', { state: 'hidden' });
  await p.mouse.move(800, 460);
  await p.mouse.move(1240, 400);
  await p.waitForFunction(() => getComputedStyle(TD.$('#rail-tab')).opacity === '1');
  assert.equal(await p.locator('#rail').evaluate(el => el.inert), true);
  const trigger = await p.locator('#rail-tab').boundingBox();
  await p.mouse.move(trigger.x + trigger.width / 2, trigger.y + trigger.height / 2);
  await p.waitForSelector('#qa-dock.open #rail');
  await cueHidden('#rail-tab');
  await p.mouse.move(800, 460);
  await p.waitForSelector('#rail', { state: 'hidden' });
  await p.keyboard.press('Control+Alt+q');
  await p.click('#rail-settings');
  await p.click('#rail-click-only');
  await p.waitForFunction(() => TD.viewerState().clickOnly && TD.$('#custom-click-only').ariaChecked === 'true');
  if (await p.locator('#tb').evaluate(el => el.inert)) await p.keyboard.press('Control+Alt+Home');
  await p.click('#rail-pop [data-v=hidden]');
  await p.waitForFunction(() => TD.$('#qa-dock').dataset.mode === 'hidden');
  assert.equal(await p.isVisible('#rail-tab'), false);
  for (let i = 0; i < 2; i++) {
    await p.click('#b-actions');
    await p.waitForSelector('#qa-dock.held #rail');
    await p.waitForFunction(() => getComputedStyle(TD.$('#rail')).opacity === '1');
    assert.equal(await p.getAttribute('#b-actions', 'aria-expanded'), 'true');
    await cueHidden('#rail-tab');
    if (!i) await shot(p, 'actions-open');
    await p.keyboard.press('Escape');
    await p.waitForFunction(() => TD.$('#rail').inert);
    assert.equal(await p.getAttribute('#b-actions', 'aria-expanded'), 'false');
    assert.equal(await p.isVisible('#b-actions'), true);
  }
  await p.mouse.move(1240, 400);
  await p.click('#rail-tab');
  await p.waitForSelector('#qa-dock.held #rail');
  await p.click('#rail-collapse');
  await p.waitForFunction(() => TD.$('#rail').inert);
  await p.click('#b-file');
  await p.keyboard.press('Control+Alt+q');
  await p.waitForSelector('#qa-dock.open #rail');
  assert.equal(await p.isVisible('#fcard'), true);
  await p.keyboard.press('Control+Alt+q');
  await p.waitForFunction(() => TD.$('#rail').inert);
  assert.equal(await p.getAttribute('#qa-dock', 'data-mode'), 'drawer');
  await p.reload();
  await ready(p);
  await p.click('#b-custom');
  assert.equal(await p.inputValue('#custom-transparency'), '40');
  assert.deepEqual(await glass(), colors);
  assert.equal(await p.isVisible('#perf-panel'), true);
  await p.context().close();
  console.log('Surfaces: animated handle and toolbar, shared opacity, monitor menu and restoring a closed or hidden dock passed.');
}

async function preferences(browser) {
  const p = await open(browser);
  await p.focus('canvas.rc');
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.escapeKeys = [];
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input' && args.event.kind === 'key' && args.event.scancode === 1) escapeKeys.push(args.event.pressed);
      return invoke(cmd, args);
    };
  });
  await p.keyboard.press('Control+Shift+Escape');
  await p.waitForFunction(() => escapeKeys.length === 2);
  assert.deepEqual(await p.evaluate(() => escapeKeys), [true, false]);
  assert.equal(await p.isVisible('#b-custom'), true);
  const checkTheme = (pref, effective) => p.waitForFunction(([pref, effective]) =>
    document.documentElement.dataset.themePref === pref && document.documentElement.dataset.theme === effective &&
      getComputedStyle(document.documentElement).colorScheme === effective, [pref, effective]);
  await p.emulateMedia({ colorScheme: 'light' });
  await checkTheme('dark', 'dark');
  // Only the main window changes the theme.
  const home = await p.context().newPage();
  await home.goto(origin + '/index.html?mock=1&lang=ko');
  await home.waitForFunction(() => window.TD?.ipc && !document.body.classList.contains('is-loading'));
  const setTheme = theme => home.evaluate(async theme => TD.ipc.updateUiPreferences({ ...await TD.ipc.getUiPreferences(), theme }), theme);
  await p.evaluate(async () => {
    const get = TD.ipc.getUiPreferences;
    const initial = await get();
    TD.ipc.getUiPreferences = () => new Promise(resolve => { window.stale = () => resolve(initial); });
    window.dispatchEvent(new Event('focus'));
    TD.ipc.getUiPreferences = get;
  });
  await setTheme('light');
  await checkTheme('light', 'light');
  await p.evaluate(() => stale());
  await p.waitForTimeout(100);
  await checkTheme('light', 'light');
  await setTheme('system');
  await checkTheme('system', 'light');
  await p.emulateMedia({ colorScheme: 'dark' });
  await checkTheme('system', 'dark');

  await p.click('#b-custom');
  await p.evaluate(() => {
    const update = TD.ipc.updateViewerToolbar;
    let first = true;
    TD.ipc.updateViewerToolbar = async list => {
      if (first) { first = false; await new Promise(resolve => { window.resumeSave = resolve; }); }
      return update(list);
    };
  });
  for (const id of ['actions', 'quality', 'clipboard', 'quality']) await p.click(eye(id));
  assert.equal(await p.isVisible('#b-actions'), false);
  assert.equal(await p.isVisible('#b-q'), true);
  assert.equal(await p.isVisible('#b-clip'), false);
  await p.evaluate(() => resumeSave());
  await p.waitForFunction(() => {
    const items = JSON.parse(localStorage.getItem('td.mock.prefs')).hiddenToolbarItems;
    return items.includes('actions') && items.includes('clipboard') && !items.includes('quality');
  });
  await p.click(row('actions'));
  await p.waitForSelector('#qa-dock.open #rail');
  await p.keyboard.press('Escape');
  await p.waitForFunction(() => TD.$('#rail').inert);
  await p.click('#b-custom');
  await p.click(row('clipboard'));
  await p.waitForSelector('#clpop');
  assert.equal(await p.getAttribute('#clip-file-path', 'aria-checked'), 'false');
  await p.click('#clip-file-path');
  await p.waitForFunction(() => TD.viewerState().clipFilePath === true && JSON.parse(localStorage.getItem('td.mock.prefs')).autoCopySentFilePath === true);
  assert.equal(await p.getAttribute('#clip-file-path', 'aria-checked'), 'true');
  await p.click('#clip-file-path');
  await p.waitForFunction(() => TD.viewerState().clipFilePath === false && JSON.parse(localStorage.getItem('td.mock.prefs')).autoCopySentFilePath === false);
  await p.click('#b-custom');
  await p.click('#custom-click-only');
  await p.waitForFunction(() => !TD.viewerState().clickOnly);
  for (const [id, panel] of [['file', '#fcard'], ['help', '#hpop']]) {
    await p.click(row(id));
    await p.waitForSelector(panel);
    await p.focus(id === 'file' ? '#file-received' : 'canvas.rc');
    await p.keyboard.press('Escape');
    assert.equal(await p.isVisible(panel), false);
    await p.click('#b-custom');
  }
  assert.deepEqual(await p.evaluate(() => escapeKeys), [true, false]);
  await p.evaluate(() => { TD.ipc.updateViewerToolbar = async () => { throw new Error('Write failed'); }; });
  await p.click(eye('file'));
  await p.waitForSelector(eye('file') + '[aria-pressed=true]');
  assert.equal(await p.isVisible('#b-file'), true);
  await p.context().close();
  console.log('Preferences: dark mode override, live light and system changes, stale focus reads, rapid eye clicks, hidden dock and failed save passed.');
}

async function matrix(browser) {
  for (const [width, height] of [[480, 480], [960, 640], [1280, 800], [1600, 920]]) {
    for (const theme of ['dark', 'light']) {
      for (const language of ['ko', 'en', 'ja', 'zh']) {
        const p = await open(browser, { width, height, theme, language });
        const tag = language + '-' + theme + '-' + width;
        try {
          await geometry(p);
          await p.click('#b-custom');
          await geometry(p);
          assert.equal(await p.locator('.cp-row').count(), 13);
          assert.equal(await p.getAttribute(eye('file'), 'aria-pressed'), 'true');
          assert.equal(await p.getAttribute(eye('scale'), 'aria-pressed'), 'false');
          if (language === 'ko' || width === 960) await shot(p, 'commands-' + tag);
          await p.click(row('file'));
          await p.waitForSelector('#file-send');
          await geometry(p);
          await p.click('#file-sent');
          await p.waitForSelector('#sent-panel[aria-busy=false]');
          await geometry(p);
          if (width === 960 || (language === 'ko' && width === 480)) await shot(p, 'files-' + tag);
          await p.click('#bd-hide');
          const translated = await p.evaluate(() => TD.ipc.errText(new Error('WebCodecs VideoDecoder 미지원')));
          assert.equal(translated, {
            ko: 'WebCodecs VideoDecoder 미지원',
            en: 'WebCodecs VideoDecoder not supported',
            ja: 'WebCodecs VideoDecoder は未対応です',
            zh: '不支持 WebCodecs VideoDecoder',
          }[language]);
          assert.deepEqual(await p.evaluate(() => [TD.i18n.lang, document.documentElement.dataset.theme, TD.i18n.missing]),
            [language, theme, []]);
        } catch (e) { console.error(tag); throw e; }
        await p.context().close();
      }
    }
  }
  console.log('Toolbar, commands and file tabs: 4 languages x 2 themes x 4 viewport sizes passed.');
}

async function fileSaveConfirmation(browser) {
  const p = await open(browser, { monitors: 1 });
  await p.click('#b-file');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  const transfer = (id, state, sent, total, extra) => p.evaluate(({ id, state, sent, total, extra }) => {
    TD.mock.emit('tailnet://file-progress', { sessionId: TD.params().get('sessionId'), transferId: id,
      direction: 'send', fileName: id + '.bin', state, bytesSent: sent, totalBytes: total, ...extra });
  }, { id, state, sent, total, extra });
  const item = id => p.locator(`.frow[data-tid="${id}"]`);
  const bar = id => item(id).locator('.fbar');
  const meta = id => item(id).locator('.fr-meta').innerText();

  await transfer('save', 'hashing', 8, 8, { bytesPerSec: 80 });
  assert.equal(await bar('save').getAttribute('value'), null);
  assert.equal(await meta('save'), '파일 확인 중…');
  await transfer('save', 'transferring', 0, 8);
  assert.equal(await bar('save').getAttribute('aria-label'), 'save.bin 0%');
  await transfer('save', 'transferring', 8, 8, { bytesPerSec: 12000 });
  for (const [lang, checking] of [['ko', '확인 중'], ['en', 'Checking'], ['zh', '正在确认'], ['ja', '確認中']]) {
    if (lang !== 'ko') await p.evaluate(lang => TD.i18n.setPref(lang, { user: true }), lang);
    assert.equal(await bar('save').getAttribute('value'), '99');
    assert.equal(await bar('save').getAttribute('aria-label'), 'save.bin 99% · ' + checking);
    assert.equal(await meta('save'), '99% · ' + checking);
    assert.equal(await item('save').locator('.file-remote-copy').count(), 0);
  }
  await p.evaluate(() => TD.i18n.setPref('ko', { user: true }));
  assert.ok(await item('save').locator('[aria-label="save.bin 전송 취소"]').isEnabled());
  await transfer('save', 'done', 8, 8);
  assert.equal(await meta('save'), '8 B · 보냄');
  assert.equal(await bar('save').count(), 0);
  assert.ok(await item('save').locator('.file-remote-copy').isEnabled());

  await transfer('empty', 'transferring', 0, 0);
  assert.equal(await bar('empty').getAttribute('value'), null);
  assert.equal(await meta('empty'), '0 B · 처리 중…');
  await transfer('empty', 'done', 0, 0);
  assert.equal(await meta('empty'), '0 B · 보냄');
  await transfer('unknown', 'transferring', 3, null);
  assert.equal(await bar('unknown').getAttribute('value'), null);
  assert.doesNotMatch(await bar('unknown').getAttribute('aria-label'), /%|0 B/);
  await transfer('unknown', 'transferring', 4, 4);
  assert.equal(await bar('unknown').getAttribute('value'), '99');
  await transfer('unknown', 'failed', 4, 4, { error: 'Completion unconfirmed' });
  assert.equal(await meta('unknown'), '완료 여부 미확인 · 상대 PC를 확인하세요');
  assert.ok(await item('unknown').locator('.file-retry').isEnabled());

  await p.click('#file-sent');
  await p.waitForSelector('#sent-panel[aria-busy=false]');
  for (const [state, text] of [['cancelled', '취소됨'], ['failed', '실패'], ['done', '8 B · 받음']]) {
    await transfer(state, 'transferring', 8, 8, { direction: 'receive' });
    assert.equal(await bar(state).getAttribute('aria-label'), state + '.bin 99% · 확인 중');
    await transfer(state, state, 8, 8, { direction: 'receive' });
    assert.equal(await meta(state), text);
    assert.equal(await bar(state).count(), 0);
  }
  assert.ok(await p.isHidden('#flist-n'));
  assert.deepEqual(await p.evaluate(() => TD.i18n.missing), []);
  await p.context().close();
}

async function fileManagerRegressions(browser) {
  // 1) Stage transition (hashing -> transferring with bytesSent reset to 0) & relabel() retry-disabled preservation
  const ctx = await context(browser, errors, { viewport: { width: 960, height: 640 }, colorScheme: 'dark' });
  const p = await ctx.newPage();
  await p.addInitScript(() => {
    localStorage.setItem('td.mock.prefs', JSON.stringify({ toolbarClickOnly: true, toolbarDefaultsV2: true, theme: 'dark', language: 'ko' }));
  });
  await p.route('**/scripts/viewer.js*', route => {
    const source = fs.readFileSync(path.resolve(__dirname, '../ui/scripts/viewer.js'), 'utf8');
    const hook = `(() => {
      window.__evHooks = {};
      const origListen = TD.ipc.listen;
      TD.ipc.listen = (ev, cb) => {
        (window.__evHooks[ev] ||= []).push(cb);
        return origListen(ev, cb);
      };
    })();\n`;
    return route.fulfill({ body: hook + source, contentType: 'text/javascript' });
  });
  const sid = 'sess-fm-reg-' + ++session;
  await p.goto(origin + '/viewer.html?mock=1&sessionId=' + sid + '&lang=ko&monitorId=1&monitors=1');
  await ready(p);
  await p.click('#b-file');
  await p.waitForSelector('#received-panel[aria-busy=false]');
  await p.evaluate((sessionId) => {
    const emit = (payload) => (window.__evHooks['tailnet://file-progress'] || []).forEach(fn => fn(payload));
    const base = { sessionId, transferId: 'tx-stage', direction: 'send', fileName: 'stage.bin', totalBytes: 1000, bytesPerSec: 0 };
    emit({ ...base, state: 'hashing', bytesSent: 1000 });
    emit({ ...base, state: 'transferring', bytesSent: 0, bytesPerSec: 250 });
  }, sid);
  await p.waitForSelector('#received-list [data-tid="tx-stage"] .fbar');
  assert.equal(await p.locator('#received-list [data-tid="tx-stage"] .fbar').getAttribute('value'), '0');
  await p.evaluate((sessionId) => {
    const emit = (payload) => (window.__evHooks['tailnet://file-progress'] || []).forEach(fn => fn(payload));
    const base = { sessionId, transferId: 'tx-stage', direction: 'send', fileName: 'stage.bin', totalBytes: 1000, bytesPerSec: 250 };
    emit({ ...base, state: 'transferring', bytesSent: 500 });
    emit({ ...base, state: 'transferring', bytesSent: 100 }); // stale in-stage update must be ignored
  }, sid);
  assert.equal(await p.locator('#received-list [data-tid="tx-stage"] .fbar').getAttribute('value'), '50');
  // Failed row retry button must remain disabled after relabel() in view-only mode.
  await p.evaluate((sessionId) => {
    const emit = (payload) => (window.__evHooks['tailnet://file-progress'] || []).forEach(fn => fn(payload));
    emit({ sessionId, transferId: 'tx-fail', direction: 'send', fileName: 'err.bin', totalBytes: 100, bytesSent: 0, state: 'failed', error: 'Download unavailable' });
  }, sid);
  await p.waitForSelector('#received-list [data-tid="tx-fail"] .file-retry');
  await p.click('#b-custom');
  await p.click(row('viewOnly'));
  await p.waitForSelector('#stage.view-only');
  assert.equal(await p.isDisabled('#received-list [data-tid="tx-fail"] .file-retry'), true);
  await p.evaluate(() => TD.i18n.setPref('en', { user: true }));
  assert.equal(await p.isDisabled('#received-list [data-tid="tx-fail"] .file-retry'), true);
  assert.equal(await p.innerText('#file-received'), 'Send file');
  assert.equal(await p.innerText('#file-sent'), 'Get files');
  assert.deepEqual(await p.evaluate(() => TD.i18n.missing), []);
  await ctx.close();

  // 2) ipc.onDragDrop must log and reject instead of silently swallowing plugin:event|listen failure.
  const ctx2 = await context(browser, errors, { viewport: { width: 640, height: 480 } });
  const p2 = await ctx2.newPage();
  const warnings = [];
  p2.on('console', msg => { if (msg.type() === 'warning') warnings.push(msg.text()); });
  await p2.addInitScript(() => {
    window.__unlistenCalls = [];
    window.__listenTargets = [];
    window.__eventTargets = [];
    let nextId = 1;
    window.__TAURI_INTERNALS__ = {
      metadata: { currentWebview: { label: 'viewer-s-w1' } },
      transformCallback: () => 42,
      invoke: async (cmd, args) => {
        if (cmd === 'plugin:event|listen' && args.event?.startsWith('tauri://drag-')) {
          window.__listenTargets.push([args.event, args.target?.label]);
          if (args.event === 'tauri://drag-drop') throw new Error('event permission denied');
          return nextId++;
        }
        if (cmd === 'plugin:event|listen') {
          window.__eventTargets.push([args.event, args.target]);
          return nextId++;
        }
        if (cmd === 'plugin:event|unlisten') {
          window.__unlistenCalls.push(args.event);
          return null;
        }
        return null;
      },
    };
  });
  await p2.goto(origin + '/index.html');
  const dragResult = await p2.evaluate(async () => {
    try {
      await TD.ipc.onDragDrop(() => {});
      return { rejected: false };
    } catch (e) {
      return { rejected: true, message: e.message, targets: window.__listenTargets, unlistened: window.__unlistenCalls };
    }
  });
  assert.equal(dragResult.rejected, true);
  assert.match(dragResult.message, /tauri:\/\/drag-drop/);
  assert.ok(dragResult.targets.every(([, lbl]) => lbl === 'viewer-s-w1'));
  assert.ok(dragResult.unlistened.includes('tauri://drag-enter'));
  assert.ok(warnings.some(w => w.includes('native drag-drop listen failed')));
  const subscriptions = await p2.evaluate(async () => {
    const { listen, EVENTS } = TD.ipc;
    const run = async () => {
      window.__eventTargets = [];
      for (const name of ['frameReady', 'fileProgress', 'fileTransferUpdated', 'sessionState', 'desktopState', 'peersUpdated']) {
        const off = await listen(EVENTS[name], () => {});
        await off();
      }
      return window.__eventTargets;
    };
    const raw = await run();
    window.__TAURI__ = { event: { listen: (name, callback, options) => {
      window.__eventTargets.push([name, options?.target]);
      return () => {};
    } } };
    return [raw, await run()];
  });
  const onlyViewer = { kind: 'WebviewWindow', label: 'viewer-s-w1' };
  for (const handlers of subscriptions) assert.deepEqual(handlers, [
    ['tailnet://frame-ready', onlyViewer],
    ['tailnet://file-progress', onlyViewer],
    ['tailnet://file-transfer-updated', onlyViewer],
    ['tailnet://session-state', onlyViewer],
    ['tailnet://desktop-state', onlyViewer],
    ['tailnet://peers-updated', { kind: 'Any' }],
  ]);
  // Values reach the app as they are, so it can refuse a wrong one. A helper must not turn it into another valid one.
  const sent = await p2.evaluate(async () => {
    const T = window.__TAURI_INTERNALS__, before = T.invoke, calls = [];
    let answer = null;
    T.invoke = async (cmd, args) => { calls.push([cmd, args]); return answer; };
    const { ipc } = TD;
    await ipc.issueOneTimeCode(600, 'yes');
    await ipc.setHiddenPeers('all');
    await ipc.setPeerViewOnly('p', 1);
    await ipc.setWindowMonitors('s', [1, 'x'], [1]);
    await ipc.openViewerWindow('s', undefined, []);
    await ipc.transferWindowMonitors('s', [1, 2], { kind: 'join', source: 2, anchor: 1 });
    await ipc.moveWindow('s', { kind: 'inspect' });
    const remembered = [];
    for (answer of [null, 'pendingUnlock', 1700000000]) remembered.push(await ipc.rememberDevice('s', true));
    T.invoke = before;
    return { calls: calls.slice(0, 7), remembered };
  });
  assert.deepEqual(sent.calls, [
    ['issue_one_time_code', { ttlSecs: 600, viewOnly: 'yes' }],
    ['set_hidden_peers', { peerIds: 'all' }],
    ['set_peer_view_only', { peerId: 'p', viewOnlyOnly: 1 }],
    ['set_window_monitors', { sessionId: 's', monitorIds: [1, 'x'], expected: [1] }],
    ['open_viewer_window', { sessionId: 's', monitorId: null, monitorIds: null }],
    ['set_window_monitors', { sessionId: 's', monitorIds: [1, 2], transfer: { kind: 'join', source: 2, anchor: 1 } }],
    ['window_move', { sessionId: 's', operation: { kind: 'inspect' } }],
  ]);
  assert.deepEqual(sent.remembered, [
    { state: 'none', expiresAtUnix: null },
    { state: 'pendingUnlock', expiresAtUnix: null },
    { state: 'saved', expiresAtUnix: 1700000000 },
  ]);
  await ctx2.close();
  console.log('File manager regressions: stage transition, relabel order, and native onDragDrop error visibility passed.');
}

async function sprint3Regressions(browser) {
  // 1) Monochrome .btn.primary contrast + disabled distinction, one shared surface material that every
  //    floating panel (including #fcard and #rail) follows, z-index popovers above #fcard,
  //    #cpop 2-column desktop + narrow fallback, and Option A docking notches.
  for (const theme of ['dark', 'light']) {
    const p = await open(browser, { width: 1280, height: 960, theme });
    await p.click('#b-file');
    await p.waitForSelector('#received-panel[aria-busy=false]');
    const cta = await p.evaluate(() => {
      const enabled = getComputedStyle(TD.$('#file-send'));
      // Temporarily inspect disabled styling on #file-request (or switch tab)
      const disabledBtn = TD.h('button', { class: 'btn primary', type: 'button', disabled: true, text: 'Disabled' });
      document.body.append(disabledBtn);
      const disabled = getComputedStyle(disabledBtn);
      const track = on => {
        const sw = TD.switchBtn(on, 'probe', () => {});
        TD.$('#fcard').append(sw);
        const color = getComputedStyle(TD.$('.trk', sw)).backgroundColor;
        sw.remove();
        return color;
      };
      const result = {
        bg: enabled.backgroundColor, fg: enabled.color, switchOn: track(true), switchOff: track(false),
        disBg: disabled.backgroundColor, disFg: disabled.color, disOpacity: disabled.opacity, disCursor: disabled.cursor,
      };
      disabledBtn.remove();
      return result;
    });
    // Ink primary: off-white on dark surfaces, near-black on light ones. Blue is left to focus and drop targets.
    const ink = theme === 'dark' ? ['rgb(245, 245, 247)', 'rgb(13, 15, 19)'] : ['rgb(17, 24, 39)', 'rgb(255, 255, 255)'];
    assert.equal(cta.bg, ink[0], theme + ' primary CTA must be solid monochrome ink');
    assert.equal(cta.fg, ink[1], theme + ' primary CTA label must invert against the ink');
    assert.equal(cta.switchOn, ink[0], theme + ' switch ON track must share the primary ink');
    assert.notEqual(cta.switchOff, ink[0], theme + ' switch OFF track must stay distinct');
    assert.notEqual(cta.disBg, cta.bg, theme + ' disabled primary CTA must be visually distinct');
    assert.equal(cta.disOpacity, '1');
    assert.equal(cta.disCursor, 'not-allowed');

    // Unified transparency: #tb, #fcard, #rail and #rail-pop resolve to one colour at every slider stop,
    // and the stop maps to 1 / .92 / .84 / .8 so no panel washes out to flat grey over a white desktop.
    const surfaces = await p.evaluate(() => {
      const link = TD.$('link[href$="styles/viewer-tools.css"]');
      const rule = Array.from(link.sheet.cssRules).find(r => r.selectorText === 'body.viewer');
      const prev = rule.style.getPropertyValue('--vt-alpha');
      const read = () => ['#tb', '#fcard', '#rail', '#rail-pop'].map(s => getComputedStyle(TD.$(s)).backgroundColor);
      const out = { base: read(), stops: {} };
      for (const level of [0, 16, 32, 40]) {
        rule.style.setProperty('--vt-alpha', String((200 - level) / 200));
        out.stops[level] = read();
      }
      rule.style.setProperty('--vt-alpha', prev);
      out.edges = ['#tb', '#fcard', '#rail'].map(s => getComputedStyle(TD.$(s)).boxShadow);
      return out;
    });
    const rgb = theme === 'dark' ? '17, 19, 24' : '250, 250, 252';
    // The worst screen behind the toolbar must not make the idle status unreadable.
    const contrast = await p.evaluate(dark => {
      const channels = color => color.match(/[\d.]+/g).map(Number);
      const light = c => c.slice(0, 3).map(v => (v /= 255) <= .04045 ? v / 12.92 : ((v + .055) / 1.055) ** 2.4)
        .reduce((sum, v, i) => sum + v * [.2126, .7152, .0722][i], 0);
      const el = TD.$('#c-fps'), was = el.className;
      el.className = 'c-fps idle';
      const text = channels(getComputedStyle(el).color);
      el.className = was;
      const [r, g, b, a = 1] = channels(getComputedStyle(TD.$('#tb')).backgroundColor);
      const behind = [r, g, b].map(v => v * a + (dark ? 255 : 0) * (1 - a));
      const [hi, lo] = [light(text), light(behind)].sort((x, y) => y - x);
      return (hi + .05) / (lo + .05);
    }, theme === 'dark');
    assert.ok(contrast >= 4.5, theme + ' idle status contrast: ' + contrast.toFixed(2));
    const expectAt = { 0: 'rgb(' + rgb + ')', 16: 'rgba(' + rgb + ', 0.92)', 32: 'rgba(' + rgb + ', 0.84)', 40: 'rgba(' + rgb + ', 0.8)' };
    assert.ok(surfaces.base.every(color => color === expectAt[32]), theme + ' default 32% surfaces: ' + surfaces.base.join('/'));
    for (const level of [0, 16, 32, 40])
      assert.ok(surfaces.stops[level].every(color => color === expectAt[level]),
        theme + ' surfaces at ' + level + '%: ' + surfaces.stops[level].join('/'));
    assert.ok(surfaces.edges.every(edge => edge === surfaces.edges[0] && /inset/.test(edge)),
      theme + ' surfaces share one rim, contour and drop shadow: ' + surfaces.edges.join(' | '));

    // Z-index hierarchy: open toolbar popover & #qa-dock/#rail-pop must layer strictly above #fcard
    await p.click('#b-custom');
    await p.waitForSelector('#cpop');
    const layers = await p.evaluate(() => ({
      fcard: Number(getComputedStyle(TD.$('#fcard')).zIndex),
      ovPop: Number(getComputedStyle(TD.$('#ov')).zIndex),
      qaDock: Number(getComputedStyle(TD.$('#qa-dock')).zIndex),
    }));
    assert.ok(layers.ovPop > layers.fcard, 'Open popover must layer above #fcard: ' + JSON.stringify(layers));
    assert.ok(layers.qaDock > layers.fcard, '#qa-dock must layer above #fcard: ' + JSON.stringify(layers));

    // #cpop 2-column horizontal layout at desktop height >= 900px
    const cpopDesktop = await p.evaluate(() => {
      const pop = TD.$('#cpop').getBoundingClientRect();
      const left = TD.$('#cpop .cp-settings').getBoundingClientRect();
      const right = TD.$('#cpop .cp-items').getBoundingClientRect();
      const rows = TD.$$('#cpop .cp-row').slice(0, 2).map(el => el.getBoundingClientRect());
      return {
        w: pop.width, h: pop.height,
        sideBySide: left.right <= right.left + 1 && Math.abs(left.top - right.top) < 4,
        twoCols: rows[0].right <= rows[1].left + 1 && Math.abs(rows[0].top - rows[1].top) < 4,
        overflow: document.documentElement.scrollWidth > innerWidth,
      };
    });
    assert.ok(cpopDesktop.w >= 500 && cpopDesktop.w <= 580, 'Desktop #cpop width: ' + cpopDesktop.w);
    assert.ok(cpopDesktop.h <= 430, 'Desktop #cpop height must be compact (not tall strip): ' + cpopDesktop.h);
    assert.equal(cpopDesktop.sideBySide, true, 'Desktop #cpop settings and items must sit side by side');
    assert.equal(cpopDesktop.twoCols, true, 'Desktop #cpop items must use 2-column grid');
    assert.equal(cpopDesktop.overflow, false);

    // Responsive narrow fallback (<= 580px): stacks cleanly with zero overflow
    await p.setViewportSize({ width: 540, height: 640 });
    await drawn(p);
    await geometry(p);
    const cpopNarrow = await p.evaluate(() => {
      const left = TD.$('#cpop .cp-settings').getBoundingClientRect();
      const right = TD.$('#cpop .cp-items').getBoundingClientRect();
      const rows = TD.$$('#cpop .cp-row').slice(0, 2).map(el => el.getBoundingClientRect());
      return {
        stacked: left.bottom <= right.top + 12,
        twoCols: rows[0].right <= rows[1].left + 1 && Math.abs(rows[0].top - rows[1].top) < 4,
        overflow: document.documentElement.scrollWidth > innerWidth,
      };
    });
    assert.equal(cpopNarrow.stacked, true, 'Narrow #cpop must stack columns vertically');
    assert.equal(cpopNarrow.twoCols, true, 'Narrow #cpop must keep 2-column item grid');
    assert.equal(cpopNarrow.overflow, false);

    // Option A docking notch geometry & no-dash styling for #handle and #rail-tab
    await p.setViewportSize({ width: 1280, height: 800 });
    await p.click('#b-custom');
    await p.click('#b-collapse');
    await p.waitForFunction(() => TD.$('#tb').inert && !TD.$('#handle').inert);
    const notch = await p.evaluate(() => {
      const hEl = TD.$('#handle'), rEl = TD.$('#rail-tab');
      const hb = hEl.getBoundingClientRect(), rb = rEl.getBoundingClientRect();
      const hs = getComputedStyle(hEl), rs = getComputedStyle(rEl);
      const ha = getComputedStyle(hEl, '::after'), ra = getComputedStyle(rEl, '::after');
      return {
        hTop: hb.top, hW: Math.round(hb.width), hH: Math.round(hb.height),
        hBorderTop: hs.borderTopWidth, hRadius: hs.borderRadius, hAfterBg: ha.backgroundImage,
        rRightGap: Math.round(innerWidth - rb.right), rW: Math.round(rb.width), rH: Math.round(rb.height),
        rBorderRight: rs.borderRightWidth, rRadius: rs.borderRadius, rAfterBg: ra.backgroundImage,
      };
    });
    assert.equal(notch.hTop, 0, '#handle must dock flush to top edge');
    assert.equal(notch.hW, 44);
    assert.equal(notch.hH, 14);
    assert.equal(notch.hBorderTop, '0px');
    assert.equal(notch.hRadius, '0px 0px 10px 10px');
    assert.equal(notch.hAfterBg, 'none', '#handle must not use linear-gradient dashes');
    assert.equal(notch.rRightGap, 0, '#rail-tab must dock flush to right edge');
    assert.equal(notch.rW, 14);
    assert.ok(notch.rH >= 24 && notch.rH > notch.rW, 'the vertical handle must remain easy to reach');
    assert.equal(notch.rBorderRight, '0px');
    assert.equal(notch.rRadius, '10px 0px 0px 10px');
    assert.equal(notch.rAfterBg, 'none', '#rail-tab must not use linear-gradient dashes');

    await p.context().close();
  }

  // 2) Modal inert + focus trap + BLOCKED_ATTRS + TD.safeDisplay + syncFullscreen aria-label + HiDPI actual 1:1
  const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1.5, colorScheme: 'dark' });
  const p = await ctx.newPage();
  await p.addInitScript(() => {
    localStorage.setItem('td.mock.prefs', JSON.stringify({ toolbarClickOnly: true, toolbarDefaultsV2: true, theme: 'dark', language: 'ko' }));
  });
  await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-s3-a11y&lang=ko&monitorId=1&monitors=1');
  await ready(p);

  const a11y = await p.evaluate(() => {
    const blockedUpper = (() => { try { TD.h('div', { attrs: { STYLE: 'color:red' } }); return false; } catch { return true; } })();
    const blockedOn = (() => { try { TD.h('div', { attrs: { ONCLICK: 'alert(1)' } }); return false; } catch { return true; } })();
    // Pre-inert one container to verify original inert state restoration
    const preTarget = TD.$('#card');
    preTarget.inert = true;
    const btnA = TD.h('button', { type: 'button', id: 'dlg-a', text: 'A' });
    const btnB = TD.h('button', { type: 'button', id: 'dlg-b', text: 'B' });
    const dlg = TD.dialog({ title: 'Modal\u202eCheck', body: TD.h('div', { class: 'dlg-b' }, [btnA, btnB]) });
    const ids = ['#stage', '#ov', '#fcard', '#qa-dock', '#perf-panel', '#card'];
    const duringInert = ids.map(s => TD.$(s).inert);
    const sanitizedTitle = dlg.titleEl.textContent;
    window.__testDlg = dlg;
    // safeDisplay in badge & setBadgeText
    const b = TD.badge('Safe\u202eText', 'ok', 'Tip\u202eText');
    TD.setBadgeText(b, 'Next\u202eVal');
    return {
      blockedUpper, blockedOn, duringInert, sanitizedTitle,
      badgeTip: b.dataset.tip, badgeText: b.textContent,
    };
  });
  assert.equal(a11y.blockedUpper, true);
  assert.equal(a11y.blockedOn, true);
  assert.deepEqual(a11y.duringInert, [true, true, true, true, true, true]);
  assert.equal(a11y.sanitizedTitle, 'ModalCheck');
  assert.equal(a11y.badgeTip, 'TipText');
  assert.equal(a11y.badgeText, 'NextVal');
  // Verify Tab / Shift+Tab stays trapped inside modal dialog
  await p.focus('#dlg-b');
  await p.keyboard.press('Tab');
  assert.equal(await p.evaluate(() => TD.$('.dlg').contains(document.activeElement)), true);
  await p.keyboard.press('Shift+Tab');
  assert.equal(await p.evaluate(() => document.activeElement.id), 'dlg-b');
  const afterInert = await p.evaluate(() => {
    window.__testDlg.close();
    delete window.__testDlg;
    const ids = ['#stage', '#ov', '#fcard', '#qa-dock', '#perf-panel', '#card'];
    const res = ids.map(s => TD.$(s).inert);
    TD.$('#card').inert = false;
    return res;
  });
  assert.deepEqual(afterInert, [false, false, false, false, false, true]);
  // Verify tooltip.js sanitizes raw BiDi overrides even if set directly on dataset.tip
  await p.evaluate(() => {
    const b = TD.$('#b-custom');
    b.dataset.tip = 'Safe\u202eTooltip';
  });
  await p.hover('#b-custom');
  await p.waitForFunction(() => TD.tooltip.open);
  assert.equal(await p.evaluate(() => TD.tooltip.node.textContent), 'SafeTooltip');
  await p.mouse.move(400, 400);

  // A tip that only repeats what is already readable stays away until that text is cut off.
  await p.evaluate(() => {
    const row = TD.h('button', { id: 'tip-probe', attrs: { 'data-tip': '바탕화면 · Win+D' } }, [
      TD.h('strong', { class: 'ell', text: '바탕화면' }), TD.h('small', { class: 'ell', text: 'Win+D' })]);
    Object.assign(row.style, { position: 'fixed', left: '400px', top: '300px', width: '200px', zIndex: 99, display: 'grid' });
    document.body.append(row);
  });
  await p.waitForTimeout(600);
  await p.hover('#tip-probe');
  await p.waitForTimeout(700);
  assert.equal(await p.evaluate(() => TD.tooltip.open), false, 'a tip must not repeat visible text');
  await p.mouse.move(700, 500);
  await p.evaluate(() => { TD.$('#tip-probe').style.width = '40px'; });
  await p.hover('#tip-probe');
  await p.waitForFunction(() => TD.tooltip.open);
  await p.mouse.move(700, 500);
  await p.evaluate(() => TD.$('#tip-probe').remove());

  // syncFullscreen aria-label synced on start and relabel()
  assert.equal(await p.getAttribute('#b-full', 'aria-label'), '전체화면');
  assert.equal(await p.getAttribute('#b-full', 'data-tip'), '전체화면');
  await p.evaluate(() => TD.i18n.setPref('en', { user: true }));
  assert.equal(await p.getAttribute('#b-full', 'aria-label'), 'Full screen');
  assert.equal(await p.getAttribute('#b-full', 'data-tip'), 'Full screen');

  // HiDPI actual 1:1 mode at deviceScaleFactor = 1.5
  await p.click('#b-custom');
  await p.click(row('scale'));
  await p.waitForSelector('#stage.actual');
  const hidpi = await p.evaluate(() => {
    const cv = TD.$('canvas.rc');
    const r = cv.getBoundingClientRect();
    return { w: cv.width, h: cv.height, cssW: r.width, cssH: r.height, dpr: window.devicePixelRatio };
  });
  assert.equal(hidpi.dpr, 1.5);
  assert.ok(Math.abs(hidpi.cssW - hidpi.w / 1.5) < 1, 'HiDPI 1:1 width mismatch: ' + JSON.stringify(hidpi));
  assert.ok(Math.abs(hidpi.cssH - hidpi.h / 1.5) < 1, 'HiDPI 1:1 height mismatch: ' + JSON.stringify(hidpi));
  await ctx.close();

  // 3) S.keyAsked < 1000ms guard: non-forced keyframe request fires immediately when performance.now() < 1000
  const ctxKey = await context(browser, errors, { viewport: { width: 960, height: 640 } });
  const pk = await ctxKey.newPage();
  await pk.addInitScript(() => {
    localStorage.setItem('td.mock.prefs', JSON.stringify({ toolbarClickOnly: true, toolbarDefaultsV2: true, theme: 'dark', language: 'ko' }));
    performance.now = () => 120;
  });
  await pk.route('**/scripts/viewer.js*', route => {
    const source = fs.readFileSync(path.resolve(__dirname, '../ui/scripts/viewer.js'), 'utf8');
    const hook = `(() => {
      window.__keyReqs = 0;
      window.__deltaPolled = false;
      const orig = TD.ipc.sendSessionControl;
      TD.ipc.sendSessionControl = (sid, cmd) => {
        if (cmd?.kind === 'requestKeyframe') window.__keyReqs++;
        return orig(sid, cmd);
      };
      const origPoll = TD.ipc.pollViewerFrame;
      TD.ipc.pollViewerFrame = async (sid, mid) => {
        if (!window.__deltaPolled) {
          window.__polls = (window.__polls || 0) + 1;
          if (!window.__deliver) return null; // first the requests of the start itself
          window.__deltaPolled = true;
          const buf = new ArrayBuffer(62), dv = new DataView(buf);
          dv.setUint32(8, mid); dv.setUint32(12, 1280); dv.setUint32(16, 720);
          // A valid RAW delta of one pixel. A broken one would ask in another way.
          dv.setUint8(28, TD.frame.CODEC.RAW); dv.setUint32(30, 1);
          dv.setUint32(42, 1); dv.setUint32(46, 1); dv.setUint32(54, 4);
          return buf;
        }
        return origPoll(sid, mid);
      };
    })();\n`;
    return route.fulfill({ body: hook + source, contentType: 'text/javascript' });
  });
  await pk.goto(origin + '/viewer.html?mock=1&sessionId=sess-keyguard&lang=ko&monitorId=1&monitors=1');
  await pk.waitForFunction(() => window.__polls && window.__keyReqs && TD.viewerState?.().display === 'ready');
  await pk.waitForTimeout(300); // the start asks more than once
  const asked = await pk.evaluate(() => { window.__deliver = true; TD.mock.simulateFrameReady(1); return window.__keyReqs; });
  await pk.waitForFunction(() => window.__deltaPolled);
  // The clock stands still, so only the first request of this pane can be sent.
  await pk.waitForFunction(asked => window.__keyReqs > asked, asked).catch(() => assert.fail('Non-forced requestKey must fire immediately when performance.now() < 1000'));
  await ctxKey.close();

  // 4) Launcher <720px narrow viewport & 8 file-error translations in en/zh/ja
  for (const lang of ['en', 'zh', 'ja']) {
    const ctxL = await context(browser, errors, { viewport: { width: 540, height: 480 }, colorScheme: 'dark' });
    const pl = await ctxL.newPage();
    await pl.addInitScript(language => {
      localStorage.setItem('td.mock.prefs', JSON.stringify({ theme: 'dark', language }));
    }, lang);
    await pl.goto(origin + '/index.html?mock=1&lang=' + lang);
    await pl.waitForSelector('#list .prow[data-peer]');
    const checkL = await pl.evaluate(() => {
      const errs = [
        'File offer refused', 'File receive requires control', 'File receive user unavailable',
        'Download unavailable', 'Download failed', 'Invalid file offer metadata',
        'Host file picker unavailable', 'Host file unavailable',
      ].map(e => TD.ipc.errText(e));
      const setBtn = TD.$('#settings-btn').getBoundingClientRect();
      return {
        overflow: document.documentElement.scrollWidth > innerWidth,
        settingsVisible: setBtn.right <= innerWidth + 0.5 && setBtn.width > 0,
        errs,
        missing: TD.i18n.missing,
      };
    });
    assert.equal(checkL.overflow, false, 'Launcher narrow viewport overflow in ' + lang);
    assert.equal(checkL.settingsVisible, true, 'Launcher settings button clipped in ' + lang);
    assert.deepEqual(checkL.missing, [], 'Launcher missing file-error i18n keys in ' + lang);
    assert.ok(checkL.errs.every(msg => !/[가-힣]/.test(msg)), 'Launcher file errors must be translated in ' + lang + ': ' + JSON.stringify(checkL.errs));
    await ctxL.close();
  }
  console.log('Sprint 3 regressions: monochrome CTA, unified surface opacity, z-index, 2-col cpop, docking notches, modal inert, safeDisplay, fullscreen aria-label, HiDPI 1:1, keyAsked <1000ms, launcher narrow & i18n passed.');
}

async function rebootRecovery(browser) {
  // Keep the same viewer window through a wait longer than the old five attempts.
  const waiting = await open(browser);
  const before = await waiting.evaluate(() => TD.viewerState().winIds);
  await reconnecting(waiting);
  await waiting.waitForSelector('#card.reconnect');
  const stop = waiting.locator('#card-actions button').first();
  await stop.focus();
  for (let attempt = 2; attempt <= 9; attempt++) {
    await waiting.evaluate(async attempt => {
      const sessionId = TD.params().get('sessionId');
      TD.mock.setSessionSilent(sessionId, { reconnectAttempt: attempt });
      TD.mock.emit('tailnet://session-state', await TD.ipc.getSessionInfo(sessionId, null));
    }, attempt);
    await waiting.waitForFunction(attempt => TD.$('#card-sub').textContent.includes(attempt + '/26'), attempt);
  }
  assert.equal(await stop.evaluate(el => el === document.activeElement), true);
  assert.equal(await waiting.evaluate(() => TD.viewerState().canInput), false);
  await reconnected(waiting);
  await waiting.waitForFunction(() => TD.viewerState().canInput && !TD.viewerState().reconnecting);
  assert.deepEqual(await waiting.evaluate(() => TD.viewerState().winIds), before);
  assert.equal(await waiting.evaluate(() => calls.includes('disconnect_session')), false);
  await waiting.context().close();

  // Both buttons must work while the transport is waiting. A late mock timer
  // must never resurrect a session cancelled by the viewer.
  for (const action of [0, 1]) {
    const p = await open(browser);
    await p.evaluate(() => {
      window.close = () => { window.closedByViewer = true; };
      // The timer of the mock is kept back: it goes off after the session has ended.
      const later = window.setTimeout;
      window.setTimeout = (run, ms, ...args) => { if (ms !== 987654) return later(run, ms, ...args); window.lateTimer = run; return 0; };
      TD.mock.simulateReconnect(null, { okAt: 2, ms: 987654 });
      window.setTimeout = later;
    });
    await p.locator('#card.reconnect #card-actions button').nth(action).click();
    await p.waitForFunction(() => window.closedByViewer && TD.viewerState().ended);
    assert.equal(await p.evaluate(() => calls.includes('disconnect_session')), action === 0);
    await p.evaluate(() => lateTimer());
    assert.equal(await p.evaluate(async () => (await TD.ipc.getSessionInfo(TD.params().get('sessionId'), null)).state), 'disconnected');
    await p.context().close();
  }

  // Exercise the real storage-event handoff from a viewer to its launcher.
  // The launcher still sees an unlocked PC and has stale saved-device metadata.
  for (const [language, reason] of [
    ['ko', 'auth.pinRequired'], ['en', 'reconnect.hostBack'],
    ['zh', 'auth.pinRequired'], ['ja', 'reconnect.hostBack'],
    // The other PC refused. The saved sign-in is not offered first, unless it may be what still works (dataUnavailable).
    ['ko', 'reconnect.declined'], ['en', 'host.disabled'], ['zh', 'auth.noModes'], ['ko', 'auth.dataUnavailable'],
  ]) {
    const p = await open(browser, { language, params: '&peer=rP5m2DCNTRL' });
    await p.evaluate(async () => {
      await TD.ipc.sendSessionControl(TD.params().get('sessionId'), { kind: 'setViewOnly', viewOnly: true });
      localStorage.setItem('td.mock.devices', JSON.stringify({
        host: { enabled: true, devices: [] },
        remembered: [{ id: 'saved', peerId: 'rP5m2DCNTRL', peerName: 'PC', viewOnly: true, expiresAtUnix: Math.floor(Date.now() / 1000) + 3600 }],
      }));
    });
    const launcher = await p.context().newPage();
    const openLauncher = async () => {
      await launcher.goto(origin + '/index.html?mock=1&remember=1&lang=' + language);
      await launcher.waitForFunction(() => window.TD?.mock && !document.body.classList.contains('is-loading'));
    };
    if (language !== 'ja') await openLauncher();
    await p.bringToFront();
    await reconnecting(p);
    await p.waitForSelector('#card.reconnect');
    assert.equal(await p.locator('#card-title').innerText(), await p.evaluate(() => TD.t('다시 연결 중…')));
    assert.equal(await p.locator('#card-actions button').count(), 2);
    assert.match(await p.locator('#card-sub').innerText(), /26/);
    await reconnected(p, reason);
    await p.waitForFunction(() => TD.viewerState().ended);
    assert.equal(await p.locator('#card-sub').innerText(), await p.evaluate(code => TD.t(TD.i18n.CODES[code]), reason));
    const back = ['auth.pinRequired', 'reconnect.hostBack'].includes(reason);
    assert.equal(await p.locator('#card-title').innerText(), await p.evaluate(back => TD.t(back ? '상대 PC가 다시 온라인 상태입니다' : '원격 연결이 끊어졌습니다'), back), reason);
    if (language !== 'ko') assert.doesNotMatch(await p.locator('#card').innerText(), /[가-힣]/);
    await shot(p, 'reconnect-' + language);
    await p.locator('#card-actions .primary').click();
    // The request must survive a launcher that has not finished loading yet.
    if (language === 'ja') await openLauncher();
    await launcher.waitForSelector('.connect');
    assert.equal(await launcher.evaluate(() => localStorage.getItem('td.reconnect')), null);
    assert.equal(await launcher.evaluate(() => TD.ipc.errText('peer is offline') === TD.t('테일넷에서 오프라인')), true);
    const pin = reason === 'auth.pinRequired', keeps = reason === 'auth.dataUnavailable';
    // The box beside it names a reason that signing in again does not change.
    if (!pin) {
      const box = await launcher.locator('.connect .remember-box > span').first().innerText();
      const told = ['host.disabled', 'auth.noModes'].includes(reason) ? reason : 'auth.rememberExpired';
      if (keeps) assert(box.startsWith(await launcher.evaluate(() => TD.deviceScope(true))), box);
      else assert.equal(box, await launcher.evaluate(code => TD.t(TD.i18n.CODES[code]), told), reason);
    }
    assert.equal(await launcher.locator('.connect input[type=password]').isVisible(), pin);
    if (pin) {
      assert.equal(await launcher.locator('.connect input[type=password]').inputValue(), '');
      assert.equal(await launcher.locator('.connect .lede').innerText(), await launcher.evaluate(() => TD.t(TD.i18n.CODES['auth.pinRequired'])));
    }
    assert.equal(await launcher.locator('.connect .dlg-f .primary').innerText(),
      await launcher.evaluate(key => TD.t(key), pin ? 'PIN으로 연결' : keeps ? '연결' : '승인 요청'), reason);
    assert.ok((await launcher.locator('.connect').innerText()).includes(await launcher.evaluate(() => TD.t('보기 전용'))));
    assert.equal(await launcher.evaluate(() => !!TD.mock.lastRequest), false);
    // A stored reason that is not one of the two is not shown.
    if (reason === 'host.disabled') for (const other of ['Call this number', 'tofu.mismatch', 'constructor', { code: 'host.disabled' }, undefined]) {
      await launcher.keyboard.press('Escape');
      await launcher.locator('.connect').waitFor({ state: 'detached' });
      await launcher.evaluate(reason => window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect',
        newValue: JSON.stringify({ peerId: 'rP5m2DCNTRL', sessionId: 'ended', viewOnly: true, reauthenticate: true, reason, at: Date.now() }) })), other);
      await launcher.waitForSelector('.connect');
      assert.equal(await launcher.locator('.connect .remember-box > span').first().innerText(),
        await launcher.evaluate(() => TD.t(TD.i18n.CODES['auth.rememberExpired'])), String(other));
    }
    // It belongs to that request only: not to a refusal of the saved sign-in from before.
    if (reason === 'host.disabled') {
      const again = async () => {
        await launcher.keyboard.press('Escape');
        await launcher.locator('.connect').waitFor({ state: 'detached' });
        await launcher.evaluate(() => window.dispatchEvent(new StorageEvent('storage', { key: 'td.reconnect',
          newValue: JSON.stringify({ peerId: 'rP5m2DCNTRL', sessionId: 'ended', viewOnly: true, reauthenticate: false, reason: 'host.disabled', at: Date.now() }) })));
        await launcher.waitForSelector('.connect');
      };
      await again();
      await launcher.evaluate(() => { const invoke = TD.mock.invoke; TD.mock.invoke = (cmd, args) => (cmd === 'connect_peer' ? Promise.reject('[td:auth.rememberExpired]') : invoke(cmd, args)); });
      await launcher.locator('.connect .dlg-f .primary').click();
      await launcher.locator('.connect #remember-viewer').waitFor();
      await again();
      assert.equal(await launcher.locator('.connect .remember-box > span').first().innerText(),
        await launcher.evaluate(() => TD.t(TD.i18n.CODES['auth.rememberExpired'])));
    }
    await launcher.context().close();
  }
  console.log('Reboot recovery: extended wait, stable cancel controls, same-window recovery, close, PIN and approval handoff in four languages passed.');
}

async function codecWiring(browser) {
  // 1) Legacy v1.1 session (no videoHevc): codec row disabled at auto.
  const legacy = await open(browser, { monitors: 1 });
  await legacy.click('#b-q');
  await legacy.waitForSelector('#pop-codec-opts button');
  const legacyState = await legacy.evaluate(() => ({
    disabled: TD.$$('#pop-codec-opts button').map(b => b.disabled),
    checked: TD.$$('#pop-codec-opts button').map(b => [b.dataset.codec, b.getAttribute('aria-checked')]),
    calls: TD.mock.codecCalls.slice(),
  }));
  assert.deepEqual(legacyState.disabled, [true, true, true]);
  assert.deepEqual(legacyState.checked, [['auto', 'true'], ['hevc', 'false'], ['h264', 'false']]);
  assert.deepEqual(legacyState.calls, []);
  await legacy.context().close();

  // The notice names the side that lacks HEVC, in all four languages.
  for (const lang of ['ko', 'en', 'zh', 'ja']) {
    for (const [supported, text] of [
      [true, "상대 PC가 이 연결에 HEVC를 제공하지 않아 H.264로 동작합니다. 상대 PC의 설정에서 'HEVC 하드웨어 인코딩 허용'을 확인한 후 다시 연결하세요."],
      [false, '이 PC에서 HEVC 하드웨어 디코딩을 사용할 수 없어 H.264로 동작합니다'],
    ]) {
      const v = await open(browser, { monitors: 1, language: lang });
      await v.evaluate((ok) => { TD.ipc.detectHevc = async () => ok; }, supported);
      await v.click('#b-q');
      await v.waitForFunction((key) => TD.$('#pop-codec-opts button').dataset.tip === TD.t(key), text);
      if (lang !== 'ko') assert.equal(await v.evaluate((key) => TD.t(key) !== key, text), true, lang + ': ' + text);
      await v.context().close();
    }
  }

  // 2) Negotiated videoHevc session: 2nd row controls -> set_video_codec, fallback -> report_video_codec_fallback, resume preservation.
  const p = await open(browser, { monitors: 1, params: '&hevc=1' });
  await p.click('#b-q');
  await p.waitForSelector('#pop-codec-opts button:not(:disabled)');
  await p.click('#pop-codec-opts button[data-codec="hevc"]');
  await p.waitForFunction(() => TD.mock.codecCalls.some(c => c.kind === 'setVideoCodec' && c.preference === 'hevc'));
  assert.equal(await p.getAttribute('#pop-codec-opts button[data-codec="hevc"]', 'aria-checked'), 'true');
  assert.equal(await p.evaluate(() => TD.viewerState().codecPref), 'hevc');
  await geometry(p);

  // Resume with videoHevc kept preserves codec preference in UI state and popover.
  // Observe the full reconnecting -> connected transition deterministically via session-state events.
  const reconnectTrace = await p.evaluate(async () => {
    const states = [];
    let sawReconnecting = false;
    let done;
    const settled = new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('reconnect transition timed out: ' + JSON.stringify(states))), 8000);
      done = () => { clearTimeout(timer); resolve(); };
    });
    const unlisten = await TD.ipc.listen('tailnet://session-state', ev => {
      const st = ev && ev.state;
      if (!st) return;
      states.push(st);
      if (st === 'reconnecting') sawReconnecting = true;
      if (sawReconnecting && st === 'connected') done();
    });
    try {
      TD.mock.simulateReconnect(null, { okAt: 2, ms: 120 });
      const midReconnecting = TD.viewerState().reconnecting;
      await settled;
      return { states, midReconnecting, finalReconnecting: TD.viewerState().reconnecting };
    } finally {
      unlisten();
    }
  });
  assert.equal(reconnectTrace.midReconnecting, true);
  assert.equal(reconnectTrace.finalReconnecting, false);
  assert.ok(reconnectTrace.states.includes('reconnecting') && reconnectTrace.states[reconnectTrace.states.length - 1] === 'connected');
  await p.click('#b-q');
  await p.waitForSelector('#pop-codec-opts button[data-codec="hevc"][aria-checked="true"]');
  assert.equal(await p.evaluate(() => TD.viewerState().codecPref), 'hevc');
  await p.click('#b-q');

  // Drive the real sink and viewer with a deterministic WebCodecs implementation.
  await p.evaluate(() => {
    const queue = [];
    let action;
    window.hevcOutputs = 0;
    window.queueHevc = (...actions) => { queue.push(...actions); TD.mock.simulateFrameReady(1); };
    window.EncodedVideoChunk = class FakeChunk { constructor(init) { Object.assign(this, init); } };
    window.VideoDecoder = class TestHevcDecoder {
      constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; }
      configure(cfg) {
        if (action === 'unsupported' && (cfg.codec.startsWith('hev') || cfg.codec.startsWith('hvc'))) {
          const e = new Error('HEVC HW unavailable');
          e.name = 'NotSupportedError';
          throw e;
        }
        this.state = 'configured';
      }
      decode() {
        if (action === 'throw') throw new Error('bad keyframe');
        if (action === 'error') return queueMicrotask(() => this.init.error(new Error('lost reference')));
        const frame = document.createElement('canvas');
        frame.displayWidth = frame.width = 1280;
        frame.displayHeight = frame.height = 720;
        frame.close = () => {};
        this.init.output(frame);
        window.hevcOutputs++;
      }
      close() { this.state = 'closed'; }
    };
    TD.ipc.pollViewerFrame = async (sid, mid) => {
      if (!queue.length) return null;
      action = queue.shift();
      const payload = new Uint8Array([0, 0, 0, 1, 0x26, 0x01]);
      const buf = new ArrayBuffer(34 + payload.length);
      const dv = new DataView(buf);
      dv.setBigUint64(0, 77n);
      dv.setUint32(8, mid);
      dv.setUint32(12, 1280);
      dv.setUint32(16, 720);
      dv.setBigUint64(20, BigInt(Date.now()));
      dv.setUint8(28, window.frameCodec || 4); // CODEC.HEVC
      dv.setUint8(29, 1); // isKeyframe
      new Uint8Array(buf, 34).set(payload);
      return buf;
    };
    window.queueHevc('unsupported');
  });
  await p.waitForFunction(() => TD.mock.codecCalls.some(c => c.kind === 'reportVideoCodecFallback'));
  const fb = await p.evaluate(() => ({
    report: TD.mock.codecCalls.find(c => c.kind === 'reportVideoCodecFallback'),
    state: TD.viewerState(),
  }));
  assert.equal(fb.report.monitorId, 1);
  assert.equal(fb.report.failedCodec, 'hevcAnnexB');
  assert.equal(fb.report.reason, 'unsupported');
  assert.ok(Number.isSafeInteger(fb.report.lastGoodSeq) && fb.report.lastGoodSeq >= 1, 'BigInt raw sequence must populate lastGoodSeq: ' + fb.report.lastGoodSeq);
  assert.equal(fb.state.hevcFallbackLocked, true);
  assert.equal(fb.state.codecPref, 'h264');
  await p.click('#b-q');
  const lockedPop = await p.evaluate(() => ({
    disabled: TD.$$('#pop-codec-opts button').map(b => b.disabled),
    checked: TD.$$('#pop-codec-opts button').map(b => [b.dataset.codec, b.getAttribute('aria-checked')]),
    tip: TD.$('#pop-codec-opts button[data-codec="hevc"]').dataset.tip,
  }));
  assert.deepEqual(lockedPop.disabled, [false, false, false]);
  assert.deepEqual(lockedPop.checked, [['auto', 'false'], ['hevc', 'false'], ['h264', 'true']]);
  assert.match(lockedPop.tip, /다시 시도.*HEVC.*자동/);

  // A failed IPC send cannot unlock a sink. Auto retries on the same pane.
  await p.evaluate(() => {
    const send = TD.ipc.setVideoCodec;
    TD.ipc.setVideoCodec = async () => {
      TD.ipc.setVideoCodec = send;
      window.retryRejected = true;
      throw new Error('Session unavailable');
    };
  });
  await p.click('#pop-codec-opts button[data-codec="auto"]');
  await p.waitForFunction(() => window.retryRejected);
  assert.equal(await p.evaluate(() => TD.viewerState().hevcFallbackLocked), true);
  await p.click('#pop-codec-opts button[data-codec="auto"]');
  await p.waitForFunction(() => !TD.viewerState().hevcFallbackLocked && TD.viewerState().codecPref === 'auto');
  const requests = await p.evaluate(() => {
    const before = TD.mock.keyRequests;
    window.queueHevc('error', 'throw', 'ok', 'ok', 'ok', 'ok', 'ok');
    return before;
  });
  await p.waitForFunction(() => window.hevcOutputs === 5 && TD.viewerState().activeCodec === 'HEVC');
  assert.ok(await p.evaluate(() => TD.mock.keyRequests) >= requests + 2);
  assert.equal(await p.evaluate(() => TD.mock.codecCalls.filter(c => c.kind === 'reportVideoCodecFallback').length), 1);
  assert.equal(await p.evaluate(() => TD.viewerState().hevcFallbackLocked), false);

  // Five outputs reset the streak. Isolated good frames between failures do not.
  await p.evaluate(() => window.queueHevc('throw', 'ok', 'error', 'ok', 'error'));
  await p.waitForFunction(() => TD.viewerState().hevcFallbackLocked && TD.viewerState().codecPref === 'h264');
  assert.equal(await p.evaluate(() => window.hevcOutputs), 7);
  assert.deepEqual(await p.evaluate(() => TD.mock.codecCalls.filter(c => c.kind === 'reportVideoCodecFallback').map(c => c.reason)), ['unsupported', 'decodeError']);
  assert.equal(await p.evaluate(() => TD.mock.codecCalls.filter(c => c.kind === 'reportVideoCodecFallback')[1].lastGoodSeq), 77, 'BigInt HEVC sequence 77n must update lastGoodSeq');
  // Hold back the IPC response after the native state event has been published.
  await p.evaluate(() => {
    const set = TD.ipc.setVideoCodec;
    TD.ipc.setVideoCodec = async (id, pref) => {
      TD.ipc.setVideoCodec = set;
      const ok = await set(id, pref);
      await new Promise(resolve => { window.finishRetry = resolve; });
      return ok;
    };
  });
  await p.click('#pop-codec-opts button[data-codec="hevc"]');
  await p.waitForFunction(() => window.finishRetry && !TD.viewerState().hevcFallbackLocked && TD.viewerState().codecPref === 'hevc');
  await p.evaluate(() => window.queueHevc('ok'));
  await p.waitForFunction(() => TD.viewerState().activeCodec === 'HEVC');

  // Session events from another window must update existing sinks as well.
  await p.evaluate(async () => {
    const id = TD.params().get('sessionId');
    await TD.ipc.reportVideoCodecFallback(id, 1, 'hevcAnnexB', 'decodeError', 77);
    await TD.ipc.setVideoCodec(id, 'h264');
  });
  await p.waitForFunction(() => TD.viewerState().hevcFallbackLocked && !TD.viewerState().activeCodec);
  assert.equal(await p.evaluate(async () => {
    window.finishRetry();
    await new Promise(requestAnimationFrame);
    return TD.viewerState().hevcFallbackLocked;
  }), true, 'a delayed retry response cannot clear a newer failure from another window');
  await p.evaluate(() => TD.ipc.setVideoCodec(TD.params().get('sessionId'), 'auto'));
  await p.waitForFunction(() => !TD.viewerState().hevcFallbackLocked && TD.viewerState().codecPref === 'auto');
  await p.evaluate(() => window.queueHevc('ok'));
  await p.waitForFunction(() => TD.viewerState().activeCodec === 'HEVC');

  // A host still verifying its encoder sends H.264 first. The open menu says so
  // and follows the later switch to HEVC in the same session.
  if (await p.locator('#pop-codec-opts').isHidden()) await p.click('#b-q');
  await p.evaluate(() => { window.frameCodec = TD.frame.CODEC.H264; window.queueHevc('ok'); });
  const codecTip = '#pop-codec-opts button[data-codec="hevc"]';
  await p.waitForFunction((sel) => TD.viewerState().activeCodec === 'H.264' && /자동으로 바뀝니다/.test(TD.$(sel).dataset.tip), codecTip);
  assert.equal(await p.locator(codecTip).isEnabled(), true);
  // The host never answers a codec choice and may refuse it, so only the received video proves the switch.
  const note = () => p.evaluate(() => [...document.querySelectorAll('.toasts .toast')].map(n => n.textContent).filter(s => /HEVC/.test(s)));
  await p.click(codecTip);
  await p.waitForFunction(() => TD.viewerState().codecPref === 'hevc' && document.querySelector('.toasts .toast'));
  assert.match((await note()).join(), /HEVC 전환을 요청했습니다/);
  await p.evaluate(() => window.queueHevc('ok', 'ok'));
  await p.waitForTimeout(300);
  assert.doesNotMatch((await note()).join(), /코덱 · HEVC/, 'H.264 video must not be announced as HEVC');
  await p.evaluate(() => { window.frameCodec = TD.frame.CODEC.HEVC; window.queueHevc('ok'); });
  await p.waitForFunction((sel) => TD.viewerState().activeCodec === 'HEVC' && !/자동으로 바뀝니다/.test(TD.$(sel).dataset.tip), codecTip);
  await p.waitForFunction(() => [...document.querySelectorAll('.toasts .toast')].some(n => n.textContent.includes('코덱 · HEVC')));
  assert.deepEqual(await p.evaluate(() => TD.i18n.missing), []);
  await p.context().close();

  // 3) View-only session with videoHevc still permits codec preference without lifting viewOnly.
  const voCtx = await context(browser, errors, { viewport: { width: 1280, height: 800 }, colorScheme: 'dark' });
  const vo = await voCtx.newPage();
  await vo.addInitScript(() => {
    localStorage.setItem('td.mock.prefs', JSON.stringify({ toolbarClickOnly: true, toolbarDefaultsV2: true, theme: 'dark', language: 'ko' }));
  });
  await vo.goto(origin + '/viewer.html?mock=1&sessionId=sess-codec-vo&lang=ko&monitorId=1&monitors=1&hevc=1&viewOnly=1');
  await vo.waitForFunction(() => window.TD?.viewerState?.() && !TD.$('#stage').classList.contains('waiting') && TD.$('#stage').classList.contains('view-only'));
  if (await vo.locator('#tb').evaluate(el => el.inert)) {
    const cue = await vo.locator('#handle').boundingBox();
    await vo.mouse.move(cue.x + cue.width / 2, cue.y + cue.height / 2);
    await vo.click('#handle');
  }
  await vo.click('#b-q');
  await vo.click('#pop-codec-opts button[data-codec="h264"]');
  await vo.waitForFunction(() => TD.mock.codecCalls.some(c => c.kind === 'setVideoCodec' && c.preference === 'h264'));
  assert.equal(await vo.evaluate(() => TD.$('#stage').classList.contains('view-only')), true);
  assert.equal(await vo.evaluate(() => TD.viewerState().canInput), false);
  await voCtx.close();

  // 4) Launcher connect passes both h264Supported and hevcSupported (from detectHevc) to connect_peer.
  const lCtx = await context(browser, errors, { viewport: { width: 1024, height: 700 }, colorScheme: 'dark' });
  const lp = await lCtx.newPage();
  await lp.addInitScript(() => {
    localStorage.setItem('td.mock.prefs', JSON.stringify({ theme: 'dark', language: 'ko' }));
    function FakeVD() {}
    FakeVD.isConfigSupported = async (cfg) => ({
      supported: cfg.codec.startsWith('avc1') || (cfg.codec.startsWith('hev1') && cfg.hardwareAcceleration === 'prefer-hardware'),
    });
    window.VideoDecoder = FakeVD;
  });
  await lp.goto(origin + '/index.html?mock=1&lang=ko&nostage=1');
  await lp.waitForSelector('[data-fk="rP5m2DCNTRL:connect"]');
  await lp.click('[data-fk="rP5m2DCNTRL:connect"]');
  await lp.locator('.dlg-f .btn.primary').click();
  await lp.waitForFunction(() => !!TD.mock.lastRequest);
  const req = await lp.evaluate(() => TD.mock.lastRequest);
  assert.equal(req.h264Supported, true);
  assert.equal(req.hevcSupported, true);
  await lCtx.close();

  // 5) One bad moment must not disable a codec until the app restarts.
  const rCtx = await context(browser, errors, { viewport: { width: 1024, height: 700 }, colorScheme: 'dark' });
  const rp = await rCtx.newPage();
  await rp.addInitScript(() => {
    window.gpuReady = false;
    window.gpuProbes = 0;
    window.VideoDecoder = class { static async isConfigSupported() { window.gpuProbes++; return { supported: window.gpuReady }; } };
  });
  await rp.goto(origin + '/index.html?mock=1&lang=ko&nostage=1');
  assert.deepEqual(await rp.evaluate(async () => {
    const both = () => Promise.all([TD.ipc.detectH264(), TD.ipc.detectHevc()]);
    const seen = [await both()];
    window.gpuReady = true;
    seen.push(await both());
    const probes = window.gpuProbes;
    window.gpuReady = false;
    seen.push(await both()); // Supported is remembered without asking again.
    return { seen, again: window.gpuProbes - probes };
  }), { seen: [[false, false], [true, true], [true, true]], again: 0 });
  await rCtx.close();

  console.log('Codec wiring: legacy disabled, view-only allowed, HEVC IDR recovery, fallback, manual retry, cross-window sync, resume and launcher detectHevc passed.');
}

async function v12ReconnectAndPointerRegressions(browser) {
  // 1) Bug 1: lostConnectedEventRecovers — backend transitions to connected WITHOUT session-state event.
  {
    const p = await open(browser, { monitors: 1 });
    await p.evaluate(() => {
      const sid = TD.params().get('sessionId');
      TD.mock.simulateReconnect(sid, { fail: true, ms: 60000 });
    });
    await p.waitForFunction(() => TD.viewerState().reconnecting && !TD.$('#card').hidden && TD.$('#card').classList.contains('reconnect'));
    await p.evaluate(() => {
      const sid = TD.params().get('sessionId');
      TD.mock.setSessionSilent(sid, { state: 'connected', reconnectAttempt: 0, reconnectReason: null });
    });
    await p.waitForFunction(() => !TD.viewerState().reconnecting && !TD.$('#card').classList.contains('reconnect'), null, { timeout: 3000 });
    await p.context().close();
  }

  // 2) Bug 1: lostDisconnectedEventRecovers — backend transitions to disconnected WITHOUT session-state event.
  {
    const p = await open(browser, { monitors: 1 });
    await p.evaluate(() => {
      const sid = TD.params().get('sessionId');
      TD.mock.simulateReconnect(sid, { fail: true, ms: 60000 });
    });
    await p.waitForFunction(() => TD.viewerState().reconnecting);
    await p.evaluate(() => {
      const sid = TD.params().get('sessionId');
      TD.mock.setSessionSilent(sid, { state: 'disconnected', reconnectAttempt: 0, reconnectReason: 'reconnect.hostBack' });
    });
    await p.waitForFunction(() => TD.viewerState().ended && !TD.viewerState().reconnecting, null, { timeout: 3000 });
    await p.context().close();
  }

  // 3) Bug 1: sessionStateListenerFailureStillClearsReconnectCard — auxiliary update throws, finally still runs onSessionState.
  {
    const p = await open(browser, { monitors: 1 });
    await p.evaluate(() => {
      const sid = TD.params().get('sessionId');
      TD.mock.simulateReconnect(sid, { fail: true, ms: 60000 });
    });
    await p.waitForFunction(() => TD.viewerState().reconnecting && TD.$('#card').classList.contains('reconnect'));
    await p.evaluate(() => {
      const origSafe = TD.safeDisplay;
      let tripped = false;
      TD.safeDisplay = (v) => {
        if (!tripped) { tripped = true; throw new Error('simulated sessionState UI failure'); }
        return origSafe(v);
      };
      const sid = TD.params().get('sessionId');
      TD.mock.simulateReconnect(sid, { okAt: 1, ms: 10 });
    });
    await p.waitForFunction(() => !TD.viewerState().reconnecting && !TD.$('#card').classList.contains('reconnect'), null, { timeout: 3000 });
    await p.context().close();
  }

  // 4) Bug 4: pointerRecoveryAfterLostCaptureWithStaleButtons
  {
    const p = await open(browser, { monitors: 1 });
    const box = await p.locator('canvas.rc').boundingBox();
    const x = Math.round(box.x + box.width / 2), y = Math.round(box.y + box.height / 2);
    await p.evaluate(() => {
      window.inputLog = [];
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'send_session_input') window.inputLog.push(args.event);
        return invoke(cmd, args);
      };
    });
    // 4a) Fresh external drag (buttons=1 without prior press or blur) must NOT move or synthesize click.
    await p.evaluate(([cx, cy]) => {
      TD.$('canvas.rc').dispatchEvent(new PointerEvent('pointermove', {
        bubbles: true, pointerId: 1, pointerType: 'mouse', isPrimary: true, clientX: cx + 10, clientY: cy + 5, buttons: 1,
      }));
    }, [x, y]);
    await p.waitForTimeout(30);
    assert.deepEqual(await p.evaluate(() => window.inputLog), [], 'fresh external drag must not send move or click');

    // 4b) Internal drag -> lostpointercapture -> stale pointermove(buttons=1) must keep moving WITHOUT synthesizing mouseButton.
    await p.mouse.move(x, y);
    await p.mouse.down({ button: 'left' });
    await p.waitForFunction(() => window.inputLog.some(e => e.kind === 'mouseButton' && e.pressed));
    await p.evaluate(([cx, cy]) => {
      const cv = TD.$('canvas.rc');
      cv.dispatchEvent(new PointerEvent('lostpointercapture', { bubbles: true, pointerId: 1, pointerType: 'mouse', isPrimary: true }));
      window.inputLog = [];
      cv.dispatchEvent(new PointerEvent('pointermove', {
        bubbles: true, pointerId: 1, pointerType: 'mouse', isPrimary: true, clientX: cx + 40, clientY: cy + 20, buttons: 1,
      }));
    }, [x, y]);
    await p.waitForFunction(() => window.inputLog.some(e => e.kind === 'mouseMove')); // stale buttons after lostpointercapture must not freeze mouseMove
    await drawn(p);
    const afterLost = await p.evaluate(() => window.inputLog.slice());
    assert.equal(afterLost.filter(e => e.kind === 'mouseButton' && e.pressed).length, 0, 'must never synthesize false remote mouseButton pressed:true');

    // 4c) blur -> focus -> stale pointermove(buttons=1) also recovers without click.
    await p.evaluate(([cx, cy]) => {
      window.dispatchEvent(new Event('blur'));
      window.dispatchEvent(new Event('focus'));
      window.inputLog = [];
      TD.$('canvas.rc').dispatchEvent(new PointerEvent('pointermove', {
        bubbles: true, pointerId: 1, pointerType: 'mouse', isPrimary: true, clientX: cx - 30, clientY: cy - 15, buttons: 1,
      }));
    }, [x, y]);
    await p.waitForFunction(() => window.inputLog.some(e => e.kind === 'mouseMove')); // nor after blur -> focus
    await drawn(p);
    const afterBlurFocus = await p.evaluate(() => window.inputLog.slice());
    assert.equal(afterBlurFocus.filter(e => e.kind === 'mouseButton' && e.pressed).length, 0);

    // 4d) buttons=0 normalizes state; subsequent fresh external drag is blocked again.
    await p.mouse.up({ button: 'left' }).catch(() => {});
    await p.evaluate(([cx, cy]) => {
      const cv = TD.$('canvas.rc');
      cv.dispatchEvent(new PointerEvent('pointermove', {
        bubbles: true, pointerId: 1, pointerType: 'mouse', isPrimary: true, clientX: cx, clientY: cy, buttons: 0,
      }));
    }, [x, y]);
    await drawn(p);
    await p.evaluate(([cx, cy]) => {
      window.inputLog = [];
      TD.$('canvas.rc').dispatchEvent(new PointerEvent('pointermove', {
        bubbles: true, pointerId: 1, pointerType: 'mouse', isPrimary: true, clientX: cx + 15, clientY: cy + 15, buttons: 1,
      }));
    }, [x, y]);
    await p.waitForTimeout(30);
    assert.deepEqual(await p.evaluate(() => window.inputLog), [], 'after buttons=0 normalization, fresh external drag must stay blocked');
    await p.context().close();
  }

  // 5) Bug 4: droppedRawUpdateMustNotSuppressAlignedMove & raw reset on blur/pointerleave/lostpointercapture
  {
    const p = await open(browser, { monitors: 1 });
    const box = await p.locator('canvas.rc').boundingBox();
    const x = Math.round(box.x + box.width / 2), y = Math.round(box.y + box.height / 2);
    await moveTo(p, x, y);
    await p.evaluate(() => {
      window.rawMoves = [];
      window.rawEvents = 0;
      window.alignedEvents = 0;
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'send_session_input' && args.event?.kind === 'mouseMove') window.rawMoves.push(args.event);
        return invoke(cmd, args);
      };
      const cv = TD.$('canvas.rc');
      const sid = TD.params().get('sessionId');
      // Block input right before the next real pointerrawupdate (without covering canvas with #card),
      // then restore controllable right after viewer's raw listener runs.
      TD.mock.simulateDesktop(sid, 'ready', { controllable: false });
      cv.addEventListener('pointerrawupdate', () => {
        window.rawEvents++;
        TD.mock.simulateDesktop(sid, 'ready', { controllable: true });
      }, { once: true });
      cv.addEventListener('pointermove', () => { window.alignedEvents++; });
    });
    await p.mouse.move(x + 35, y + 25);
    await p.waitForFunction(() => window.rawEvents === 1 && window.alignedEvents >= 1);
    // The pointerrawupdate that !canInput() dropped must not suppress the aligned pointermove after it.
    await p.waitForFunction(() => window.rawMoves.length >= 1);

    // Also verify blur / pointerleave resets raw cache.
    await p.evaluate(() => {
      window.rawMoves = [];
      window.dispatchEvent(new Event('blur'));
      TD.$('canvas.rc').dispatchEvent(new PointerEvent('pointerleave', { bubbles: true, pointerId: 1, pointerType: 'mouse' }));
    });
    await p.mouse.move(x - 20, y - 10);
    await p.waitForFunction(() => window.rawMoves.length >= 1);
    await p.context().close();
  }

  // 6) Bug 4: focusLossRecoversWithoutClick
  {
    const p = await open(browser, { monitors: 1 });
    const box = await p.locator('canvas.rc').boundingBox();
    const x = Math.round(box.x + box.width / 2), y = Math.round(box.y + box.height / 2);
    await moveTo(p, x, y);
    await p.evaluate(() => {
      window.unfocused = true;
      window.acceptedMoves = 0;
      window.rejectedMoves = 0;
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'send_session_input' && args.event?.kind === 'mouseMove') {
          if (window.unfocused) { window.rejectedMoves++; return false; }
          window.acceptedMoves++;
        }
        return invoke(cmd, args);
      };
    });
    await p.mouse.move(x + 20, y + 10);
    await p.waitForFunction(() => window.rejectedMoves >= 1);
    // Focus returns WITHOUT any click; immediate move must succeed cleanly!
    await p.evaluate(() => {
      window.unfocused = false;
      window.dispatchEvent(new Event('focus'));
    });
    await p.mouse.move(x + 45, y + 25);
    await p.waitForFunction(() => window.acceptedMoves >= 1, null, { timeout: 2000 });
    assert.ok(await p.evaluate(() => TD.viewerStats.movesRejected >= 1), 'rejected unfocused move should be tracked in viewerStats.movesRejected');
    await p.context().close();
  }

  console.log('v1.2 Reconnect & Pointer regressions: lost connected/disconnected watchdog, listener exception recovery, stale buttons, dropped raw echo, and focus-loss recovery passed.');
}

async function hostCursorBakedFailOpen(browser) {
  const p = await open(browser, { monitors: 2 });
  // Open 2-pane split so we verify per-pane isolation AND global monitorId:null reset.
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !document.querySelector('.pane.waiting'));
  await p.click('#b-split');
  await p.waitForSelector('#split-pop', { state: 'hidden' });

  const cursorOf = mid => p.evaluate(id => {
    const cv = document.querySelector('.pane[data-mon="' + id + '"] canvas.rc');
    return {
      baked: cv.classList.contains('host-cursor-baked'),
      cursor: getComputedStyle(cv).cursor,
    };
  }, mid);

  // 1) Normal hover: default OS cursor (no .host-cursor-baked).
  const box1 = await p.locator('.pane[data-mon="1"] canvas.rc').boundingBox();
  await p.mouse.move(box1.x + box1.width / 2, box1.y + box1.height / 2);
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });
  assert.deepEqual(await cursorOf(2), { baked: false, cursor: 'default' });

  // 2) bakedInVideo: true on pane 1 -> cursor: none ONLY on pane 1 canvas; pane 2 & toolbar/badge unaffected.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  assert.deepEqual(await cursorOf(2), { baked: false, cursor: 'default' });
  const outsideCursors = await p.evaluate(() => ({
    toolbar: getComputedStyle(TD.$('#tb')).cursor,
    badge: getComputedStyle(document.querySelector('.pane[data-mon="1"] .ptag')).cursor,
  }));
  assert.notEqual(outsideCursors.toolbar, 'none');
  assert.notEqual(outsideCursors.badge, 'none');

  // 3) bakedInVideo: false -> immediately restores default OS cursor.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });

  // 4) monitorId: null && bakedInVideo: false -> clears ALL panes fail-open; monitorId: null && true ignored.
  await p.evaluate(() => {
    TD.mock.simulateHostCursorState(null, 1, true);
    TD.mock.simulateHostCursorState(null, 2, true);
  });
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  assert.deepEqual(await cursorOf(2), { baked: true, cursor: 'none' });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, null, false));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });
  assert.deepEqual(await cursorOf(2), { baked: false, cursor: 'default' });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, null, true));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });
  assert.deepEqual(await cursorOf(2), { baked: false, cursor: 'default' });

  // 5) Fail-open on window blur.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  await p.evaluate(() => window.dispatchEvent(new Event('blur')));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });

  // 6) Fail-open on viewOnly: removes .host-cursor-baked, preserves cursor: not-allowed, ignores new baked=true, and stays default after exiting viewOnly.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  await p.evaluate(() => TD.ipc.sendSessionControl(TD.params().get('sessionId'), { kind: 'setViewOnly', viewOnly: true }));
  await p.waitForSelector('#stage.view-only');
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'not-allowed' });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'not-allowed' });
  await p.evaluate(() => TD.ipc.sendSessionControl(TD.params().get('sessionId'), { kind: 'setViewOnly', viewOnly: false }));
  await p.waitForFunction(() => !TD.$('#stage').classList.contains('view-only'));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });

  // 7) Fail-open on desktopHeld, privacyPaused, epoch change, and reconnecting.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
  await p.waitForFunction(() => TD.viewerState().display === 'desktopHeld');
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  await p.waitForFunction(() => TD.viewerState().display === 'ready' && !document.querySelector('.pane.waiting'));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });

  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
  await p.waitForFunction(() => TD.viewerState().privacyPaused);
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
  await p.waitForFunction(() => !TD.viewerState().privacyPaused && !document.querySelector('.pane.waiting'));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });

  // Epoch advance while display stays 'ready' clears baked cursor.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });

  // Reconnecting clears baked cursor.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true));
  assert.deepEqual(await cursorOf(1), { baked: true, cursor: 'none' });
  await reconnecting(p);
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });
  await reconnected(p);
  await p.waitForFunction(() => !TD.viewerState().reconnecting && !document.querySelector('.pane.waiting'));
  assert.deepEqual(await cursorOf(1), { baked: false, cursor: 'default' });

  // 8) 2-second frame-stall watchdog: while frames are stalled for >= 2s, baked cursor clears fail-open automatically.
  // The page itself takes the time, so that a slow test does not count.
  await p.evaluate(() => {
    const canvas = document.querySelector('.pane[data-mon="1"] canvas.rc');
    window.baked = [];
    new MutationObserver(() => {
      const on = canvas.classList.contains('host-cursor-baked');
      if (on !== baked.at(-1)?.on) baked.push({ on, at: performance.now() });
    }).observe(canvas, { attributes: true, attributeFilter: ['class'] });
    TD.mock.waitFrame = true;
    TD.mock.simulateHostCursorState(null, 1, true);
  });
  await p.waitForFunction(() => {
    const cv = document.querySelector('.pane[data-mon="1"] canvas.rc');
    return cv && !cv.classList.contains('host-cursor-baked') && getComputedStyle(cv).cursor === 'default';
  }, null, { timeout: 4000 });
  const changes = await p.evaluate(() => baked);
  assert.deepEqual(changes.map(({ on }) => on), [true, false]);
  const elapsed = changes[1].at - changes[0].at;
  assert.ok(elapsed >= 1800, '2s frame-stall watchdog cleared too early: ' + elapsed + 'ms');
  await p.evaluate(() => { TD.mock.waitFrame = false; });

  await p.context().close();
  console.log('Host cursor baked: per-pane cursor:none, restore, monitorId:null, blur, viewOnly, desktopHeld, privacyPaused, epoch, reconnect, and 2s stall fail-open passed.');
}

async function hostCursorShapesAndCopyPolish(browser) {
  const p = await open(browser, { monitors: 3, prefs: { hiddenToolbarItems: [] } });
  // Open 2-pane split so we verify per-pane isolation, global reset, and split/copy labels.
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length >= 2 && !TD.$('#split-pop').hidden && !document.querySelector('.pane.waiting'));

  // Zero-wrap & purified Korean copy check on #split-pop, #cpop, .monitor-menu, .move-panel.
  const splitUi = await p.evaluate(() => {
    const pop = TD.$('#split-pop');
    const endBtn = pop.querySelector('[data-v="end"]');
    const monLine = pop.querySelector('.split-line > span');
    const lh = parseFloat(getComputedStyle(monLine).lineHeight);
    return {
      endText: endBtn?.textContent.trim(),
      endTip: endBtn?.dataset.tip,
      endOverflow: endBtn ? endBtn.scrollWidth > endBtn.clientWidth + 1 : true,
      endHeight: endBtn ? endBtn.getBoundingClientRect().height : 999,
      monLineText: monLine?.textContent.trim(),
      monLineWrapped: monLine.getBoundingClientRect().height > lh * 1.4,
      popOverflow: pop.scrollWidth > pop.clientWidth + 1,
    };
  });
  assert.equal(splitUi.endText, '분할 종료');
  assert.equal(splitUi.endTip, '분할 끝내기 · 이 패널만 보기');
  assert.equal(splitUi.endOverflow, false);
  assert.ok(splitUi.endHeight <= 30, '분할 종료 button must stay single-line: ' + splitUi.endHeight);
  assert.equal(splitUi.monLineText, '분할에 넣을 모니터');
  assert.equal(splitUi.monLineWrapped, false);
  assert.equal(splitUi.popOverflow, false);

  await p.click('#b-custom');
  await p.waitForSelector('#cpop:not([hidden])');
  const cpopUi = await p.evaluate(() => {
    const pop = TD.$('#cpop');
    const items = [...pop.querySelectorAll('.cp-it')].map(el => {
      const span = el.querySelector('.ell');
      const r = span.getBoundingClientRect();
      const lh = parseFloat(getComputedStyle(span).lineHeight);
      return { v: el.dataset.v, text: span.textContent, wrapped: r.height > lh * 1.4, overflow: el.scrollWidth > el.clientWidth + 1 };
    });
    return {
      overflow: pop.scrollWidth > pop.clientWidth + 1,
      wrapped: items.filter(x => x.wrapped),
      splitLabel: items.find(x => x.v === 'split')?.text,
      curtainLabel: items.find(x => x.v === 'hostCurtain')?.text,
      curtainAria: TD.$('#b-curtain').getAttribute('aria-label'),
    };
  });
  assert.equal(cpopUi.overflow, false);
  assert.deepEqual(cpopUi.wrapped, [], 'No #cpop toolbar label may wrap onto 2 lines');
  assert.equal(cpopUi.splitLabel, '분할 보기');
  assert.equal(cpopUi.curtainLabel, '상대 모니터 가리기');
  assert.equal(cpopUi.curtainAria, '상대 모니터 가리기');
  await p.click('#b-custom');
  await p.waitForSelector('#cpop', { state: 'hidden' });

  // Monitor menu zero-wrap check.
  await p.click('.pane[data-mon="1"] .ptag-more');
  await p.waitForSelector('.monitor-menu');
  const menuUi = await p.evaluate(() => {
    const m = document.querySelector('.monitor-menu');
    const btns = [...m.querySelectorAll('button')].map(el => {
      const span = el.querySelector('span:last-child');
      const r = span.getBoundingClientRect();
      const lh = parseFloat(getComputedStyle(span).lineHeight);
      return { op: el.dataset.op, wrapped: r.height > lh * 1.4, overflow: el.scrollWidth > el.clientWidth + 1 };
    });
    return { overflow: m.scrollWidth > m.clientWidth + 1, wrapped: btns.filter(x => x.wrapped || x.overflow) };
  });
  assert.equal(menuUi.overflow, false);
  assert.deepEqual(menuUi.wrapped, []);
  await p.keyboard.press('Escape');
  await p.waitForSelector('.monitor-menu', { state: 'hidden' });

  // Window-move purified label ('모니터') & zero-wrap check.
  await p.click('#b-move');
  await p.waitForSelector('.move-panel[aria-busy=false]');
  const moveUi = await p.evaluate(() => {
    const m = document.querySelector('.move-panel');
    const screens = [...m.querySelectorAll('.move-screen')].map(el => {
      const span = el.querySelector('span');
      const r = span.getBoundingClientRect();
      const lh = parseFloat(getComputedStyle(span).lineHeight);
      return { id: el.dataset.id, aria: el.getAttribute('aria-label'), text: span.textContent, wrapped: r.height > lh * 1.4, overflow: span.scrollWidth > span.clientWidth + 1 };
    });
    return { overflow: m.scrollWidth > m.clientWidth + 1, screens };
  });
  assert.equal(moveUi.overflow, false);
  assert.ok(moveUi.screens.some(s => s.text === '모니터' && s.aria.includes('모니터')), 'window-move must use 모니터 instead of 실제/물리');
  assert.ok(!moveUi.screens.some(s => /물리|실제/.test(s.aria + s.text) || s.aria.includes(' · 모니터 · ')));
  assert.deepEqual(moveUi.screens.filter(s => s.wrapped || s.overflow), []);
  await p.keyboard.press('Escape');
  await p.waitForSelector('.move-panel', { state: 'hidden' });

  const stateOf = mid => p.evaluate(id => {
    const cv = document.querySelector('.pane[data-mon="' + id + '"] canvas.rc');
    return {
      baked: cv.classList.contains('host-cursor-baked'),
      dataCursor: cv.dataset.cursor ?? null,
      cursor: getComputedStyle(cv).cursor,
      styleAttr: cv.getAttribute('style'),
      stateShape: TD.viewerState().hostCursorShape[id],
    };
  }, mid);

  // 1) All allowlisted remote cursor shapes map via dataset.cursor + CSS (zero inline style) with per-pane isolation.
  const shapeExpectations = [
    ['ewResize', 'ew-resize'],
    ['nsResize', 'ns-resize'],
    ['nwseResize', 'nwse-resize'],
    ['neswResize', 'nesw-resize'],
    ['text', 'text'],
    ['pointer', 'pointer'],
    ['move', 'move'],
    ['wait', 'wait'],
    ['progress', 'progress'],
    ['notAllowed', 'not-allowed'],
    ['crosshair', 'crosshair'],
    ['help', 'help'],
  ];
  for (const [shape, cssCursor] of shapeExpectations) {
    await p.evaluate(s => TD.mock.simulateHostCursorState(null, 1, false, s), shape);
    assert.deepEqual(await stateOf(1), {
      baked: false, dataCursor: shape, cursor: cssCursor, styleAttr: null, stateShape: shape,
    }, 'shape mismatch for ' + shape);
    assert.deepEqual(await stateOf(2), {
      baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
    }, 'pane 2 must stay isolated from pane 1 shape ' + shape);
  }
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'default'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });

  // 2) Unknown / malicious shape strings are rejected (falls back to 'default', zero inline style).
  for (const bad of ['url("javascript:alert(1)"), auto', 'grab', '__proto__', 'constructor', '', null, 42]) {
    await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'ewResize'));
    assert.equal((await stateOf(1)).cursor, 'ew-resize');
    await p.evaluate(s => TD.mock.simulateHostCursorState(null, 1, false, s), bad);
    assert.deepEqual(await stateOf(1), {
      baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
    }, 'malicious/unknown shape must fall back to default: ' + String(bad));
  }

  // 3) bakedInVideo: true overrides shape with cursor: none, and returning to bakedInVideo: false restores ew-resize.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'ewResize'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: 'ewResize', cursor: 'ew-resize', styleAttr: null, stateShape: 'ewResize',
  });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true, 'ewResize'));
  assert.deepEqual(await stateOf(1), {
    baked: true, dataCursor: null, cursor: 'none', styleAttr: null, stateShape: 'ewResize',
  });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'ewResize'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: 'ewResize', cursor: 'ew-resize', styleAttr: null, stateShape: 'ewResize',
  });

  // 4) Ping mode CSS priority overrides active data-cursor with crosshair and restores on exit.
  await p.click('#b-ping');
  await p.waitForSelector('#stage.ping-mode');
  assert.equal((await stateOf(1)).cursor, 'crosshair');
  await p.click('#b-ping');
  await p.waitForFunction(() => !TD.$('#stage').classList.contains('ping-mode'));
  assert.equal((await stateOf(1)).cursor, 'ew-resize');

  // 5) Reset (monitorId: null, bakedInVideo: false) clears data-cursor across ALL panes; bakedInVideo: true is ignored.
  await p.evaluate(() => {
    TD.mock.simulateHostCursorState(null, 1, false, 'ewResize');
    TD.mock.simulateHostCursorState(null, 2, false, 'pointer');
  });
  assert.equal((await stateOf(1)).dataCursor, 'ewResize');
  assert.equal((await stateOf(2)).dataCursor, 'pointer');
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, null, true, 'text'));
  assert.equal((await stateOf(1)).dataCursor, 'ewResize');
  assert.equal((await stateOf(2)).dataCursor, 'pointer');
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, null, false));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });
  assert.deepEqual(await stateOf(2), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });

  // 6) viewOnly, privacyPaused, and desktopHeld clear data-cursor cleanly and reject incoming shapes while blocked.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'nsResize'));
  assert.equal((await stateOf(1)).cursor, 'ns-resize');
  await p.evaluate(() => TD.ipc.sendSessionControl(TD.params().get('sessionId'), { kind: 'setViewOnly', viewOnly: true }));
  await p.waitForSelector('#stage.view-only');
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'not-allowed', styleAttr: null, stateShape: 'default',
  });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'ewResize'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'not-allowed', styleAttr: null, stateShape: 'default',
  });
  await p.evaluate(() => TD.ipc.sendSessionControl(TD.params().get('sessionId'), { kind: 'setViewOnly', viewOnly: false }));
  await p.waitForFunction(() => !TD.$('#stage').classList.contains('view-only'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });

  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'nwseResize'));
  assert.equal((await stateOf(1)).cursor, 'nwse-resize');
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
  await p.waitForFunction(() => TD.viewerState().privacyPaused);
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'text'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
  await p.waitForFunction(() => !TD.viewerState().privacyPaused && !document.querySelector('.pane.waiting'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });

  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'neswResize'));
  assert.equal((await stateOf(1)).cursor, 'nesw-resize');
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
  await p.waitForFunction(() => TD.viewerState().display === 'desktopHeld');
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, false, 'pointer'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  await p.waitForFunction(() => TD.viewerState().display === 'ready' && !document.querySelector('.pane.waiting'));
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: null, cursor: 'default', styleAttr: null, stateShape: 'default',
  });

  // 7) HOST_CURSOR_STALL_MS (2s) fails open ONLY bakedInVideo, NOT an active 'ewResize' shape.
  await p.evaluate(() => {
    TD.mock.waitFrame = true;
    TD.mock.simulateHostCursorState(null, 1, false, 'ewResize');
  });
  await p.waitForTimeout(2300);
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: 'ewResize', cursor: 'ew-resize', styleAttr: null, stateShape: 'ewResize',
  }, '2s idle screen while hovering resize edge must NOT clear active ewResize shape');

  // When bakedInVideo: true WITH shape: 'ewResize' stalls for 2s, baked fails open while restoring 'ewResize'.
  await p.evaluate(() => TD.mock.simulateHostCursorState(null, 1, true, 'ewResize'));
  assert.deepEqual(await stateOf(1), {
    baked: true, dataCursor: null, cursor: 'none', styleAttr: null, stateShape: 'ewResize',
  });
  await p.waitForFunction(() => {
    const cv = document.querySelector('.pane[data-mon="1"] canvas.rc');
    return cv && !cv.classList.contains('host-cursor-baked') && cv.dataset.cursor === 'ewResize' && getComputedStyle(cv).cursor === 'ew-resize';
  }, null, { timeout: 4000 });
  assert.deepEqual(await stateOf(1), {
    baked: false, dataCursor: 'ewResize', cursor: 'ew-resize', styleAttr: null, stateShape: 'ewResize',
  });
  await p.evaluate(() => { TD.mock.waitFrame = false; });

  await p.context().close();
  console.log('Host cursor shapes & copy polish: 12 shapes via data-cursor, allowlist rejection, baked override, viewOnly/privacy/desktopHeld/reset clear, 2s stall preservation, and zero-wrap labels passed.');
}

// Labels make room for a toolbar that stays open over them, and only then.
async function pinnedToolbarLeavesLabels(browser) {
  // In a short pane the bottom toolbar overlaps the resting labels and must lift them.
  const p = await open(browser, { height: 600, monitors: 2, prefs: { hiddenToolbarItems: [] } });
  const boxes = () => p.evaluate(() => {
    const tb = TD.$('#tb').getBoundingClientRect();
    return TD.$$('.pane').map((pane) => {
      const box = pane.querySelector('.pane-badge').getBoundingClientRect(), frame = pane.getBoundingClientRect();
      const hits = [...pane.querySelectorAll('.pane-badge button')].every((b) => { const r = b.getBoundingClientRect(); return b.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2)); });
      return { up: Math.round(frame.bottom - box.bottom), clear: box.bottom <= tb.top || box.top >= tb.bottom || box.right <= tb.left || box.left >= tb.right, hits, inside: box.top >= frame.top };
    });
  });
  const settle = () => p.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(() => requestAnimationFrame(r)))));
  const drag = async (y) => {
    const chip = await p.locator('#chip').boundingBox();
    await p.mouse.move(chip.x + chip.width / 2, chip.y + chip.height / 2);
    await p.mouse.down();
    await p.mouse.move(chip.x + chip.width / 2, y, { steps: 6 });
    await p.mouse.up();
    await settle();
  };
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2);
  await p.keyboard.press('Enter');
  await p.waitForSelector('.pane[data-mon="2"] .ptag-zen');
  await p.click('#b-pin');
  // Only the pin keeps the toolbar open from here on.
  await p.click('#b-custom');
  await p.click('#custom-click-only');
  await p.waitForFunction(() => !TD.viewerState().clickOnly);
  await p.click('#b-custom');
  await settle();
  // With the toolbar at the top both labels clear the bottom corner.
  const resting = (await boxes()).map(x => x.up);
  assert.equal(resting.length, 2);
  assert.ok(resting.every(up => up >= 16 && up <= 60 && up === resting[0]));
  await drag(p.viewportSize().height - 10);
  for (const scale of ['fit', 'actual']) {
    if (scale === 'actual') { await p.click('#b-scale'); await p.waitForSelector('#stage.actual'); await settle(); }
    const now = await boxes();
    assert.ok(now.some((x, i) => x.up > resting[i]), scale + ' ' + JSON.stringify(now));
    assert.ok(now.every((x) => x.clear && x.hits && x.inside), scale + ' ' + JSON.stringify(now));
  }
  // One panel alone has its label at the edge of the window.
  await p.click('.pane[data-mon="1"] .ptag-zen');
  await p.waitForFunction(() => TD.viewerState().zenMid === 1);
  await settle();
  const alone = (await boxes())[0];
  assert.ok(alone.clear && alone.hits, JSON.stringify(alone));
  await p.click('.pane[data-mon="1"] .ptag-zen');
  await p.waitForFunction(() => TD.viewerState().zenMid === null);
  // Unpinned it folds again: the labels keep their place and do not jump under the pointer.
  await p.click('#b-pin');
  await settle();
  assert.deepEqual((await boxes()).map((x) => x.up), resting);
  await p.click('#b-pin');
  await settle();
  assert.ok((await boxes()).some((x, i) => x.up > resting[i]));
  await drag(20);
  assert.deepEqual((await boxes()).map((x) => x.up), resting);
  await p.context().close();
}

async function v131PerfAndUiRegressions(browser) {
  // 1) U-18: Bottom-docked toolbar must return topInset=16 so loupe tracks cursor near top without sticking to bottom.
  //    U-19: Split Zen Focus in 1:1 (actual) mode keeps .pane-badge fixed, .ptag-zen matches .ptag bg, and viewer popovers disable backdrop-filter.
  {
    const p = await open(browser, { monitors: 2, prefs: { hiddenToolbarItems: [] } });
    assert.equal(await p.evaluate(() => typeof TD.ipc.unregisterWindow), 'function');

    // Drag toolbar (#chip) down to the bottom of the viewport so tb.top >= 120.
    const chipBox = await p.locator('#chip').boundingBox();
    await p.mouse.move(chipBox.x + chipBox.width / 2, chipBox.y + chipBox.height / 2);
    await p.mouse.down();
    await p.mouse.move(chipBox.x + chipBox.width / 2, 770, { steps: 6 });
    await p.mouse.up();
    await p.waitForFunction(() => TD.$('#tb').getBoundingClientRect().top > 600);

    // Pin loupe, move cursor near top-center (640, 260), and wait a rAF for coalesced placement.
    await p.click('#b-loupe');
    await p.waitForFunction(() => TD.viewerState().loupe?.active === true);
    await p.mouse.move(640, 260);
    await p.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
    const topCenter = await p.evaluate(() => ({
      styleAttr: TD.$('.td-loupe').getAttribute('style'),
      rect: TD.$('.td-loupe').getBoundingClientRect().toJSON(),
      tbTop: TD.$('#tb').getBoundingClientRect().top,
    }));
    assert.equal(topCenter.styleAttr, null, '.td-loupe must have zero inline style');
    assert.ok(topCenter.tbTop > 600, 'toolbar must be bottom-docked');
    assert.ok(topCenter.rect.top >= 16 && topCenter.rect.top < 120,
      'bottom-docked toolbar must use topInset=16 (not tb.bottom+8); got top=' + topCenter.rect.top);

    // Move cursor to very top (120, 24) so loupe flips below cursor and clamps at minTop=16 (not bottom).
    await p.mouse.move(120, 24);
    await p.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
    const nearTop = await p.evaluate(() => TD.$('.td-loupe').getBoundingClientRect().toJSON());
    assert.ok(nearTop.top >= 16 && nearTop.top < 80,
      'near-top loupe with bottom-docked toolbar must stay near top; got top=' + nearTop.top);
    await p.click('#b-loupe');
    await p.waitForFunction(() => TD.viewerState().loupe?.active === false);

    // U-19 + viewer backdrop-filter:none
    await p.click('#b-split');
    await p.waitForFunction(() => TD.viewerState().winIds.length === 2);
    const popBlur = await p.evaluate(() => getComputedStyle(TD.$('#split-pop')).backdropFilter);
    assert.equal(popBlur, 'none', 'viewer popovers must disable backdrop-filter over live video');
    await p.keyboard.press('Enter');
    await p.waitForSelector('.pane[data-mon="1"] .ptag-zen');
    const tagBgs = await p.evaluate(() => ({
      ptag: getComputedStyle(TD.$('.pane[data-mon="1"] .ptag')).backgroundColor,
      zen: getComputedStyle(TD.$('.pane[data-mon="1"] .ptag-zen')).backgroundColor,
    }));
    assert.equal(tagBgs.zen, tagBgs.ptag, '.ptag-zen default background must match .ptag');
    await p.click('#b-scale');
    await p.waitForSelector('#stage.actual');
    await p.click('.pane[data-mon="1"] .ptag-zen');
    await p.waitForFunction(() => TD.viewerState().zenMid === 1);
    const zenBadgePos = await p.evaluate(() => getComputedStyle(TD.$('.pane.is-zen .pane-badge')).position);
    assert.equal(zenBadgePos, 'fixed', 'U-19: .pane-badge must be fixed in 1:1 actual Zen Focus mode');
    // The return button sits between .ptag and .ptag-more, so all three must be the same pill.
    await p.mouse.move(5, 400);
    await p.evaluate(() => document.activeElement?.blur());
    await drawn(p);
    const pills = await p.evaluate(() => {
      const look = (sel) => {
        const s = getComputedStyle(TD.$('.pane.is-zen ' + sel));
        return { bg: s.backgroundColor, color: s.color, shadow: s.boxShadow };
      };
      return { tag: look('.ptag'), zen: look('.ptag-zen[aria-pressed="true"]'), more: look('.ptag-more') };
    });
    assert.deepEqual(pills.zen, pills.more, 'the return button must match the more button');
    assert.equal(pills.zen.bg, pills.tag.bg, 'the return button must match the size tag background');
    assert.equal(pills.zen.color, pills.tag.color, 'the return button must match the size tag text');
    await p.context().close();
  }

  // 2) Idle watchdog backoff: healthy idle pane backs off backupPulls (2500ms threshold / 1000ms interval instead of 250ms).
  {
    const p = await open(browser, { monitors: 1 });
    await p.waitForFunction(() => TD.viewerStats.framesDrawn >= 1 && !document.querySelector('.pane.waiting'));
    // How long nothing had been read when it pulls by itself. The page takes the time, so that a slow test does not count.
    await p.evaluate(() => {
      const stats = TD.viewerStats, invoke = TD.mock.invoke;
      let pulls = stats.backupPulls;
      window.read = window.quiet = null;
      TD.mock.invoke = (cmd, args) => { if (cmd === 'poll_viewer_frame') window.read = performance.now(); return invoke(cmd, args); };
      Object.defineProperty(stats, 'backupPulls', { get: () => pulls, set: n => { pulls = n; if (read !== null) window.quiet ??= performance.now() - read; } });
    });
    await p.waitForFunction(() => read !== null);
    await p.evaluate(() => { TD.mock.waitFrame = true; quiet = null; });
    await p.waitForFunction(() => quiet !== null);
    const quiet = await p.evaluate(() => window.quiet);
    assert.ok(quiet >= 2400, `healthy idle watchdog must back off to 2.5 s, not ${quiet} ms`);
    await p.evaluate(() => { TD.mock.waitFrame = false; });
    await p.context().close();
  }

  console.log('v1.3.1 Perf & UI regressions: BigInt sequence, U-18 bottom toolbar loupeTopInset, U-19 Zen fixed badge, backdrop-filter:none, and idle watchdog backoff passed.');
}

// P2-4: keys waiting behind a slow Ctrl+V clipboard sync belong to the control session that queued them.
// A session-state event that takes control away must discard them, not send them once the sync ends.
async function viewOnlyDropsPendingPaste(browser) {
  const lateGrant = 'revoked before the control request resolves';
  for (const order of ['viewOnly while syncing', 'viewOnly then control again', lateGrant]) {
    const p = await open(browser, { monitors: 1, prefs: { clipboardAutoSync: true } });
    await p.waitForFunction(() => TD.viewerState().canInput);
    await p.evaluate(delayGrant => {
      const invoke = TD.mock.invoke;
      window.sent = [];
      window.syncs = 0;
      TD.mock.invoke = (cmd, args) => {
        if (delayGrant && cmd === 'send_session_control' && args.command.kind === 'setViewOnly' && !args.command.viewOnly) {
          return new Promise(resolve => { window.finishGrant = () => resolve(true); });
        }
        if (cmd === 'clipboard_sync_for_paste') {
          syncs += 1;
          if (syncs > 1) return Promise.resolve(true);
          return new Promise(resolve => { window.finishSync = () => resolve(true); });
        }
        if (cmd === 'send_session_input') {
          const e = args.event;
          if (e.kind === 'key') sent.push(e.scancode + (e.pressed ? ':down' : ':up'));
          return Promise.resolve(true);
        }
        return invoke(cmd, args);
      };
      // The mock host changes the mode itself, so the viewer only learns about it from the event.
      window.hostViewOnly = viewOnly => invoke('send_session_control',
        { sessionId: new URLSearchParams(location.search).get('sessionId'), command: { kind: 'setViewOnly', viewOnly } });
    }, order === lateGrant);
    if (order === lateGrant) {
      // The grant event enables input before the request itself returns.
      await p.evaluate(() => hostViewOnly(true));
      await p.waitForFunction(() => !TD.viewerState().canInput);
      await p.evaluate(() => TD.$('#b-mode').click());
      await p.waitForFunction(() => !!window.finishGrant);
      await p.evaluate(() => hostViewOnly(false));
      await p.waitForFunction(() => TD.viewerState().canInput);
    }
    await p.evaluate(holdCtrl => {
      TD.$('#remote-canvas').focus();
      const key = (type, code, k, ctrlKey) => window.dispatchEvent(
        new KeyboardEvent(type, { bubbles: true, cancelable: true, code, key: k, ctrlKey }));
      window.releaseCtrl = () => key('keyup', 'ControlLeft', 'Control', false);
      window.tryDeniedKey = () => {
        key('keydown', 'KeyD', 'd', true);
        key('keyup', 'KeyD', 'd', true);
      };
      key('keydown', 'ControlLeft', 'Control', true);
      key('keydown', 'KeyV', 'v', true);
      key('keyup', 'KeyV', 'v', true);
      if (holdCtrl) {
        // This second paste is still queued when the host revokes control.
        key('keydown', 'KeyV', 'v', true);
        key('keyup', 'KeyV', 'v', true);
      } else releaseCtrl();
      key('keydown', 'KeyA', 'a', holdCtrl);
      key('keyup', 'KeyA', 'a', holdCtrl);
    }, order === lateGrant);
    await p.waitForFunction(() => syncs === 1);
    assert.deepEqual(await p.evaluate(() => sent), ['29:down'], order + ': only Ctrl precedes the pending sync');

    await p.evaluate(() => hostViewOnly(true));
    await p.waitForFunction(() => !TD.viewerState().canInput);
    if (order === lateGrant) {
      await p.evaluate(() => finishGrant());
      await p.waitForFunction(() => !TD.$('#b-mode').hasAttribute('aria-busy'));
      assert.equal(await p.getAttribute('#b-mode', 'aria-pressed'), 'true', order);
      assert.equal(await p.evaluate(() => TD.viewerState().canInput), false, order);
      await p.evaluate(() => tryDeniedKey());
    }
    if (order !== 'viewOnly while syncing') {
      await p.evaluate(() => hostViewOnly(false));
      await p.waitForFunction(() => TD.viewerState().canInput);
    }
    if (order !== lateGrant) await p.evaluate(() => finishSync());
    const expected = ['29:down'];
    if (order !== 'viewOnly while syncing') {
      await p.focus('#remote-canvas');
      if (order === lateGrant) await p.evaluate(() => releaseCtrl());
      // A fresh key-up marks the end of the FIFO, including any stale key or modifier events.
      await p.keyboard.press('b');
      expected.push('48:down', '48:up');
      if (order === lateGrant) {
        assert.deepEqual(await p.evaluate(() => sent), expected, order + ': fresh input must not wait for stale paste');
        await p.evaluate(() => finishSync());
      }
    }
    assert.deepEqual(await p.evaluate(() => sent), expected, order + ': keys of the old generation must not reach the host');
    assert.equal(await p.evaluate(() => syncs), 1, order + ': queued paste must not start');
    await p.context().close();
  }
  console.log('P2-4: a view-only session-state event discards keys waiting for the paste sync.');
}

// P2-4: the host may refuse a control request before the button's own IPC resolves.
// The late IPC result must not overwrite the newer session-state.
async function lateModeResponseKeepsHostDenial(browser) {
  for (const denied of [true, false]) {
    const label = denied ? 'denied while pending' : 'granted, no event';
    const p = await open(browser, { monitors: 1 });
    await p.waitForFunction(() => TD.viewerState().canInput);
    await p.evaluate(() => TD.$('#b-mode').click()); // hidden from the default toolbar
    await p.waitForFunction(() => TD.$('#b-mode').getAttribute('aria-pressed') === 'true' && !TD.$('#b-mode').hasAttribute('aria-busy'));
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.finishMode = null;
      TD.mock.invoke = (cmd, args) => cmd === 'send_session_control' && args.command.kind === 'setViewOnly'
        ? new Promise(resolve => { window.finishMode = () => resolve(true); }) : invoke(cmd, args);
      // The mock host refuses: the state goes back to view-only and only the event says so.
      window.hostDenies = () => invoke('send_session_control',
        { sessionId: new URLSearchParams(location.search).get('sessionId'), command: { kind: 'setViewOnly', viewOnly: true } });
      TD.$('.toasts')?.replaceChildren();
    });
    await p.evaluate(() => TD.$('#b-mode').click());
    await p.waitForFunction(() => finishMode);
    if (denied) await p.evaluate(() => hostDenies());
    await p.evaluate(() => finishMode());
    await p.waitForFunction(() => !TD.$('#b-mode').hasAttribute('aria-busy'));
    const state = await p.evaluate(() => ({
      pressed: TD.$('#b-mode').getAttribute('aria-pressed'),
      viewOnly: TD.$('.view-only') !== null,
      canInput: TD.viewerState().canInput,
      toasts: Array.from(document.querySelectorAll('.toasts .toast-message'), n => n.textContent),
    }));
    assert.equal(state.pressed, String(denied), label);
    assert.equal(state.viewOnly, denied, label);
    assert.equal(state.canInput, !denied, label);
    assert.equal(state.toasts.includes('조작 모드'), !denied, label + ': ' + state.toasts.join(' | '));
    await p.context().close();
  }
  console.log('P2-4: a late control-request response keeps the host denial that arrived first.');
}

// The button shows the real state: a refused switch must not look like full screen, nor like a window.
async function fullscreenRefused(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const p = await open(browser, { monitors: 1, language });
    const state = () => p.evaluate(() => [TD.$('#b-full').getAttribute('aria-pressed'), TD.$('#b-full').ariaLabel]);
    const labels = await p.evaluate(() => [TD.t('전체화면'), TD.t('전체화면 끝내기')]);
    const refused = key => p.waitForFunction(key => [...document.querySelectorAll('.toasts .toast.err')].some(n => n.textContent.includes(TD.t(key))), key);
    await p.evaluate(() => {
      window.full = null;
      window.refuse = true;
      Object.defineProperty(document, 'fullscreenElement', { configurable: true, get: () => full });
      const change = next => (refuse ? Promise.reject(new TypeError('denied')) : (full = next, Promise.resolve()));
      document.documentElement.requestFullscreen = () => change(document.documentElement);
      document.exitFullscreen = () => change(null);
    });
    await p.click('#b-full');
    await refused('전체화면으로 바꾸지 못했습니다');
    assert.deepEqual(await state(), ['false', labels[0]], language);
    await p.evaluate(() => { refuse = false; });
    await p.click('#b-full');
    await p.waitForFunction(() => TD.$('#b-full').getAttribute('aria-pressed') === 'true');
    await p.evaluate(() => { refuse = true; });
    await p.click('#b-full');
    await refused('전체화면을 끝내지 못했습니다');
    assert.deepEqual(await state(), ['true', labels[1]], language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  // In the app the window itself is asked. The page knows nothing about a full screen that the window made.
  const mock = fs.readFileSync(path.join(__dirname, '../ui/scripts/mock.js'), 'utf8');
  const guard = "if (typeof window.__TAURI_INTERNALS__?.invoke === 'function') return;";
  assert.ok(mock.includes(guard));
  const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 } });
  await ctx.route('**/scripts/mock.js', route => route.fulfill({ contentType: 'text/javascript', body: mock.replace(guard, '') }));
  const p = await ctx.newPage();
  await p.addInitScript(() => {
    localStorage.setItem('td.mock.prefs', JSON.stringify({ toolbarClickOnly: true, toolbarDefaultsV2: true, theme: 'dark', language: 'ko' }));
    const callbacks = [];
    window.real = false; window.refuse = false; window.asked = [];
    Element.prototype.requestFullscreen = () => Promise.reject(new TypeError('denied'));
    window.__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: 'viewer-full-w1' } },
      transformCallback: callback => callbacks.push(callback) - 1,
      invoke: async (cmd, args) => {
        if (cmd === 'plugin:event|listen') { if (args.event.startsWith('tailnet://')) TD.mock.listen(args.event, payload => callbacks[args.handler]({ payload })); return args.handler; }
        if (cmd === 'plugin:window|is_fullscreen') return real;
        if (cmd === 'plugin:window|set_fullscreen') { asked.push(args); if (refuse) throw 'not allowed'; real = args.value; return null; }
        return cmd.startsWith('plugin:') ? null : TD.mock.invoke(cmd, args);
      },
    };
  });
  await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-controls-' + ++session + '&lang=ko&monitorId=1&monitors=1');
  await ready(p);
  assert.equal(await p.evaluate(() => TD.ipc.isTauri), true);
  const pressed = () => p.locator('#b-full').getAttribute('aria-pressed');
  await p.evaluate(() => { refuse = true; });
  await p.click('#b-full');
  await p.locator('.toasts .toast.err', { hasText: '전체화면으로 바꾸지 못했습니다' }).waitFor();
  assert.equal(await pressed(), 'false');
  await p.evaluate(() => { refuse = false; });
  await p.click('#b-full');
  await p.waitForFunction(() => TD.$('#b-full').getAttribute('aria-pressed') === 'true');
  await p.evaluate(() => { refuse = true; });
  await p.click('#b-full');
  await p.locator('.toasts .toast.err', { hasText: '전체화면을 끝내지 못했습니다' }).waitFor();
  assert.equal(await pressed(), 'true', 'the window is still full screen');
  assert.deepEqual(await p.evaluate(() => asked.map(({ label, value }) => [label, value])), [['viewer-full-w1', true], ['viewer-full-w1', true], ['viewer-full-w1', false]]);
  // Windows ended the full screen without telling the page. A refused switch still ends with the real state.
  await p.evaluate(() => { real = false; });
  await p.click('#b-full');
  await p.waitForFunction(() => TD.$('#b-full').getAttribute('aria-pressed') === 'false');
  await ctx.close();
  console.log('Full screen: a refused switch keeps the real state and says so.');
}

/* A refused switch of the monitor stays refused, whatever its text says. No other command is tried instead. */
async function refusedMonitorSwitch(browser) {
  const p = await open(browser, { monitors: 2 });
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.kinds = [];
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'set_window_monitors') return Promise.reject('Monitor not found');
      if (args?.command) kinds.push(args.command.kind);
      return invoke(cmd, args);
    };
  });
  const before = await p.evaluate(() => TD.viewerState().winIds);
  await p.locator('#mseg [data-mid="2"]').click();
  await p.locator('.toasts .toast.err').waitFor();
  assert.deepEqual(await p.evaluate(() => [TD.viewerState().winIds, kinds.includes('selectMonitor')]), [before, false]);
  await p.context().close();
  console.log('Monitors: a refused switch does not try an older command.');
}

/* The last display is gone, and the answer to its removal is not there yet: nothing is being added. */
async function removalSaysSo(browser) {
  for (const [language, busy, idle] of [['ko', '가상 모니터 제거 중…', '가상 모니터 추가'], ['en', 'Removing virtual monitor…'], ['zh', '正在移除虚拟显示器…'], ['ja', '仮想モニターを削除中…']]) {
    const p = await open(browser, { monitors: 1, language });
    await p.evaluate(() => {
      TD.mock.setSessionSilent(null, { managedVirtualIds: [2], monitors: [{ id: 2, name: 'V2', width: 1920, height: 1080, originX: 0, originY: 0, scaleFactor: 1, isPrimary: false, isVirtual: true }] });
      TD.mock.simulateVdd(null);
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        const add = cmd === 'add_virtual_monitor';
        if (!add && cmd !== 'remove_virtual_monitor') return invoke(cmd, args);
        // The preview keeps the last display, but on Windows it can go before the answer is there.
        if (!add) { TD.mock.setSessionSilent(null, { monitors: [], managedVirtualIds: [] }); TD.mock.simulateDesktop(null, 'waitingDisplay'); }
        await new Promise(resolve => { window.release = resolve; });
        return add ? invoke(cmd, args) : true;
      };
    });
    await p.locator('#b-vadd').click();
    await p.locator('#vdd-pop [data-v=remove-2]').click();
    await p.locator('#nd-add').waitFor();
    assert.deepEqual(await p.locator('#nd-add').evaluate(el => [el.innerText, el.disabled, el.getAttribute('aria-busy')]), [busy, true, 'true'], language);
    assert.equal(await p.evaluate(() => TD.$('#vdd-pop').innerText.includes(TD.t('처리 중…'))), false, language);
    await p.evaluate(() => release());
    await p.waitForFunction(() => TD.$('#nd-add') && !TD.$('#nd-add').disabled);
    assert.equal(await p.locator('#nd-add').innerText(), idle || await p.evaluate(() => TD.t('가상 모니터 추가')), language);
    // Adding one still says so.
    await p.locator('#nd-add').click();
    assert.equal(await p.locator('#nd-add').innerText(), await p.evaluate(() => TD.t('추가 중…')), language);
    await p.waitForFunction(() => window.release);
    await p.evaluate(() => release());
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  console.log('Virtual displays: a removal is not called adding.');
}

/* With the four displays that the app makes at most, more of them in the driver would not help. The main one stays. */
async function virtualDisplayLimits(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) for (const count of [1, 2, 4]) {
    const p = await open(browser, { monitors: 1, language });
    await p.evaluate(count => {
      const managedVirtualIds = Array.from({ length: count }, (_, i) => i + 1);
      TD.mock.setSessionSilent(null, { managedVirtualIds, monitors: managedVirtualIds.map(id => ({ id, name: 'V' + id, width: 1920, height: 1080, originX: (id - 1) * 1920, originY: 0, scaleFactor: 1, isPrimary: id === 1, isVirtual: true })) });
      TD.mock.simulateVdd('noFreeSlot');
    }, count);
    await p.locator('#b-vadd').click();
    await p.locator('#vdd-pop [data-v=remove-' + count + ']').waitFor();
    const full = '원격 PC에 쓸 수 있는 가상 모니터가 없습니다 · 원격 PC가 화면 복제 중이면 ‘확장’으로 바꾸고, 아니면 Virtual Driver Control에서 화면 수를 늘려 주세요';
    const why = await p.evaluate(text => TD.t(text), count === 4 ? '가상 모니터를 더 만들 수 없습니다'
      : count === 2 ? '가상 모니터 여유 슬롯이 없습니다 · 사용하지 않는 가상 모니터를 제거하세요' : full);
    assert.equal(await p.locator('#vdd-pop .monitor-note').innerText(), why, language);
    const enabled = await p.locator('#vdd-pop [data-v^=remove-]').evaluateAll(all => all.map(el => !el.disabled));
    assert.deepEqual(enabled, Array.from({ length: count }, (_, i) => i > 0), language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  console.log('Virtual displays: the reason fits the count, and the main display cannot be removed.');
}

/* The driver of the other PC does not answer for a moment: the host sends no reason. The next layout brings the choices back. */
async function virtualDisplayBusy(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const p = await open(browser, { monitors: 1, language });
    await p.evaluate(() => TD.mock.setSessionSilent(null, { vddUnavailableReason: null, canAddVirtualDisplay: false }));
    await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
    await p.locator('#b-vadd').click();
    const note = p.locator('#vdd-pop .monitor-note');
    const now = await p.evaluate(() => TD.t('지금은 가상 모니터를 추가할 수 없습니다'));
    await p.waitForFunction(now => document.querySelector('#vdd-pop .monitor-note')?.innerText === now, now);
    await p.evaluate(() => TD.mock.simulateVdd(null));
    await note.waitFor({ state: 'detached' });
    assert.equal(await p.locator('#vdd-pop [data-v="1080p"]').isEnabled(), true, language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  console.log('Virtual displays: the choices come back with the next layout.');
}

// The launcher reconnects from a stored request. If it cannot be stored, closing the window would lose both.
async function reconnectNotStored(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const p = await open(browser, { monitors: 1, language });
    await p.evaluate(() => {
      window.closes = 0;
      window.close = () => { closes++; };
      const setItem = Storage.prototype.setItem;
      window.blockStorage = true;
      Storage.prototype.setItem = function (key, value) {
        if (key === 'td.reconnect' && blockStorage) throw new DOMException('Storage is full', 'QuotaExceededError');
        return setItem.call(this, key, value);
      };
      TD.mock.simulateReconnect(null, { reason: 'reconnect.hostBack', okAt: 3, ms: 100 });
    });
    const again = p.locator('#card-actions .primary');
    await p.waitForFunction(() => TD.viewerState().ended);
    await again.click();
    await p.waitForFunction(() => [...document.querySelectorAll('.toasts .toast.err')].some(n => n.textContent.includes(TD.t('다시 연결을 요청하지 못했습니다 · PC 목록에서 연결하세요'))));
    assert.deepEqual(await p.evaluate(() => [closes, calls.includes('close_viewer_window')]), [0, false], language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    // The button still works once the request can be stored.
    await p.evaluate(() => { blockStorage = false; });
    await again.click();
    await p.waitForFunction(() => closes > 0);
    assert.ok(await p.evaluate(() => JSON.parse(localStorage.getItem('td.reconnect')).peerId));
    await p.context().close();
  }
  console.log('Reconnect: the window stays open when the request could not be stored.');
}

// After an HEVC failure the notice says H.264 is on its way only when the host took the request.
/* Each monitor has an encoder of its own. With several in the window the quality menu shows the codec of each one, and why they can differ. */
async function codecPerMonitor(browser) {
  const WHY = '모니터마다 다를 수 있습니다 · 화면이 바뀌지 않고 있거나, 그 모니터의 그래픽 카드가 HEVC로 인코딩하지 못할 수 있습니다';
  for (const [language, theme, width] of [['ko', 'light', 1280], ['en', 'dark', 360], ['zh', 'light', 480], ['ja', 'dark', 360]]) {
    const p = await open(browser, { language, theme, width, monitors: 2, params: '&hevc=1' });
    await p.evaluate(() => {
      const frames = {};
      const tiles = TD.ipc.pollViewerFrame;
      window.send = (codecs) => { Object.assign(frames, codecs); for (const mid of Object.keys(codecs)) TD.mock.simulateFrameReady(Number(mid)); };
      window.EncodedVideoChunk = class { constructor(init) { Object.assign(this, init); } };
      window.VideoDecoder = class {
        constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; }
        configure() { this.state = 'configured'; }
        decode() {
          const frame = document.createElement('canvas');
          frame.displayWidth = frame.width = 320;
          frame.displayHeight = frame.height = 180;
          frame.close = () => {};
          this.init.output(frame);
        }
        close() { this.state = 'closed'; }
      };
      TD.ipc.pollViewerFrame = async (sid, mid, ...rest) => {
        if (window.tilesAgain) return tiles(sid, mid, ...rest);
        const codec = frames[mid];
        if (!codec) return null;
        delete frames[mid];
        const refused = codec === 'wrong size'; // tiles that change a picture of another size
        const buf = new ArrayBuffer(refused ? 34 : 40), dv = new DataView(buf);
        dv.setBigUint64(0, 5n); dv.setUint32(8, mid); dv.setUint32(12, refused ? 640 : 320); dv.setUint32(16, 180);
        dv.setBigUint64(20, BigInt(Date.now())); dv.setUint8(28, refused ? TD.frame.CODEC.RAW : codec); dv.setUint8(29, refused ? 0 : 1);
        if (refused) return buf;
        new Uint8Array(buf, 34).set([0, 0, 0, 1, 0x26, 1]);
        return buf;
      };
    });
    const { H264, HEVC } = await p.evaluate(() => TD.frame.CODEC);
    const rows = p.locator('#pop-mons .pop-mon'), why = p.locator('#pop-mons .pop-mons-why');
    const said = (codecs) => p.waitForFunction((want) => JSON.stringify([...document.querySelectorAll('#pop-mons .pop-mon')].map((row) => row.lastElementChild.textContent)) === want, JSON.stringify(codecs));
    const [tiles, sentence, ...names] = await p.evaluate((why) => [TD.t('타일 (코덱 없음)'), TD.t(why), TD.t('모니터 {n}', { n: 1 }), TD.t('모니터 {n}', { n: 2 })], WHY);
    // One monitor: the toolbar says its codec already.
    await p.click('#b-q');
    assert.equal(await p.locator('#pop-mons').isVisible(), false);
    await p.click('#b-q');
    await p.click('#b-split');
    await p.waitForFunction(() => TD.viewerState().winIds.length === 2);
    await p.keyboard.press('Escape');
    await p.click('#b-q');
    await p.evaluate((codec) => send({ 1: codec, 2: codec }), HEVC);
    await said(['HEVC', 'HEVC']);
    assert.equal(await why.count(), 0, language);
    assert.deepEqual(await rows.evaluateAll((all) => all.map((row) => row.firstElementChild.textContent)), names);
    // The open menu follows a monitor that is not the active one.
    const other = await p.evaluate(() => TD.viewerState().winIds.find((id) => id !== TD.viewerState().activeMid));
    await p.evaluate(([mid, codec]) => send({ [mid]: codec }), [other, H264]);
    await said(other === 1 ? ['H.264', 'HEVC'] : ['HEVC', 'H.264']);
    assert.equal(await why.innerText(), sentence, language);
    assert.equal(await p.locator('#pop-mons').getAttribute('aria-label'), await p.evaluate(() => TD.t('모니터별 코덱')));
    await geometry(p);
    assert.deepEqual(await p.locator('#pop').evaluate((pop) => [...pop.querySelectorAll('.pop-mons, .pop-mons *')].filter((el) => el.scrollWidth > el.clientWidth + 1 && getComputedStyle(el).display !== 'inline').length), 0, language);
    await shot(p, ['codec-per-monitor', language, theme, width].join('-'));
    // The tips of the codecs belong to the active monitor, also when it changes with the menu open.
    const waits = () => p.evaluate(() => TD.$('#pop-codec-opts button[data-codec="hevc"]').dataset.tip === TD.t('이 모니터의 마지막 화면은 H.264로 받았습니다. 화면이 바뀌고 상대 PC가 HEVC를 보낼 수 있으면 자동으로 바뀝니다.'));
    assert.equal(await waits(), false, language);
    for (const [active, waiting] of [[other, true], [3 - other, false]]) {
      await p.keyboard.press('Control+Alt+m');
      await p.waitForFunction((mid) => TD.viewerState().activeMid === mid, active);
      assert.equal(await p.locator('#pop-codec-opts').isVisible(), true);
      assert.equal(await waits(), waiting, language);
    }
    // The monitor whose picture stands still: the menu does not say that the other PC is sending.
    await p.evaluate((codec) => send({ 1: codec, 2: codec }), H264);
    await said(['H.264', 'H.264']);
    assert.equal(await why.count(), 0, language);
    await p.waitForFunction(() => TD.$('#pop-codec-opts button[data-codec="hevc"]').dataset.tip === TD.t('이 모니터의 마지막 화면은 H.264로 받았습니다. 화면이 바뀌고 상대 PC가 HEVC를 보낼 수 있으면 자동으로 바뀝니다.'));
    // Tiles that are refused change nothing on the screen, so the picture there keeps its codec.
    const asked = await p.evaluate(() => { const asked = TD.mock.keyRequests; send({ 1: 'wrong size' }); return asked; });
    await p.waitForFunction((asked) => TD.mock.keyRequests > asked, asked);
    await p.evaluate((codec) => send({ 2: codec }), HEVC);
    await said(['H.264', 'HEVC']);
    // Pictures without a video codec have a name too, and do not stand for HEVC or H.264.
    await p.evaluate(() => { window.tilesAgain = true; for (const id of [1, 2]) TD.mock.simulateFrameReady(id); });
    await said([tiles, tiles]);
    assert.equal(await why.count(), 0, language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  console.log('Codec: with several monitors the menu shows the one of each, and why they can differ.');
}

async function codecFallbackAnswer(browser) {
  const FAILED = '영상을 H.264로 전환하지 못했습니다 · 화면이 멈춰 있으면 다시 시도하세요';
  const SWITCHED = 'HEVC 하드웨어 디코딩을 사용할 수 없어 H.264로 전환했습니다';
  const toasts = p => p.evaluate(keys => keys.map(key => [...document.querySelectorAll('.toasts .toast')].filter(n => n.textContent.includes(TD.t(key))).length), [FAILED, SWITCHED]);
  // [report accepted, H.264 preference accepted]
  for (const [language, report, set] of [['ko', false, false], ['en', false, false], ['zh', false, false], ['ja', false, false], ['ko', true, false], ['ko', false, true]]) {
    const label = [language, report, set].join();
    const p = await open(browser, { monitors: 1, language, params: '&hevc=1' });
    await p.evaluate(([report, set]) => {
      window.accept = { report_video_codec_fallback: report, set_video_codec: set };
      window.sent = [];
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (!(cmd in accept)) return invoke(cmd, args);
        await new Promise(resolve => setTimeout(resolve, 50));
        sent.push(cmd);
        if (!accept[cmd]) throw 'Session unavailable';
        return invoke(cmd, args);
      };
      window.EncodedVideoChunk = class { constructor(init) { Object.assign(this, init); } };
      window.VideoDecoder = class {
        constructor() { this.state = 'unconfigured'; this.decodeQueueSize = 0; }
        configure() { throw new DOMException('HEVC HW unavailable', 'NotSupportedError'); }
        decode() {}
        close() { this.state = 'closed'; }
      };
      let frames = 1;
      TD.ipc.pollViewerFrame = async (sid, mid) => {
        if (!frames--) { frames = 0; return null; }
        const dv = new DataView(new ArrayBuffer(40));
        dv.setBigUint64(0, 77n);
        dv.setUint32(8, mid);
        dv.setUint32(12, 1280);
        dv.setUint32(16, 720);
        dv.setBigUint64(20, BigInt(Date.now()));
        dv.setUint8(28, TD.frame.CODEC.HEVC);
        dv.setUint8(29, 1);
        new Uint8Array(dv.buffer, 34).set([0, 0, 0, 1, 0x26, 0x01]);
        return dv.buffer;
      };
      TD.mock.simulateFrameReady(1);
    }, [report, set]);
    await p.waitForFunction(() => TD.viewerState().hevcFallbackLocked && sent.length === 2);
    const refused = !report && !set;
    await p.waitForFunction(key => [...document.querySelectorAll('.toasts .toast')].some(n => n.textContent.includes(TD.t(key))), refused ? FAILED : SWITCHED);
    assert.deepEqual(await toasts(p), refused ? [1, 0] : [0, 1], label);
    if (refused) {
      await p.click('#b-q');
      const tip = () => p.getAttribute('#pop-codec-opts button[data-codec="h264"]', 'data-tip');
      const failedText = await p.evaluate(key => TD.t(key), FAILED);
      assert.equal(await tip(), failedText, label);
      // Trying again while the host still refuses says so again. The H.264 entry in the menu works as well.
      await p.evaluate(() => document.querySelectorAll('.toasts .toast').forEach(el => el.remove()));
      await p.click('#pop-codec-opts button[data-codec="h264"]');
      await p.waitForFunction(() => sent.length === 3);
      await p.locator('.toasts .toast').first().waitFor();
      assert.equal(await p.locator('.toasts .toast').count(), 1, label);
      assert.deepEqual(await toasts(p), [1, 0], label);
      const keys = await p.evaluate(() => { accept.set_video_codec = true; return TD.mock.keyRequests; });
      await p.locator('.toasts .toast.err button', { hasText: await p.evaluate(() => TD.t('다시 시도')) }).click();
      await p.waitForFunction(before => TD.mock.codecCalls.some(c => c.kind === 'setVideoCodec' && c.preference === 'h264') && TD.mock.keyRequests > before, keys);
      if (await p.locator('#pop-codec-opts').isHidden()) await p.click('#b-q'); // clicking the notice may close the menu
      assert.notEqual(await tip(), failedText, label);
      assert.equal(await p.evaluate(() => TD.viewerState().codecPref), 'h264');
      assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], label);
    }
    await p.context().close();
  }
  console.log('Codec fallback: H.264 is announced only when the host accepted it, and a refusal can be retried.');
}

// Anything that closes the lens also releases its button, so the next click turns it on again.
async function loupeButtonFollowsLens(browser) {
  const p = await open(browser, { monitors: 1, prefs: { hiddenToolbarItems: [] } });
  const state = () => p.evaluate(() => [TD.$('#b-loupe').getAttribute('aria-pressed'), TD.viewerState().loupe.pinned]);
  const turnOn = async () => {
    await p.click('#b-loupe');
    await p.waitForFunction(() => TD.viewerState().loupe.active);
    assert.deepEqual(await state(), ['true', true]);
  };
  const offTip = await p.getAttribute('#b-loupe', 'data-tip');
  await turnOn();
  await p.click('#b-q');
  assert.deepEqual(await state(), ['false', false], 'opening another menu');
  assert.equal(await p.getAttribute('#b-loupe', 'data-tip'), offTip);
  await turnOn();
  await p.evaluate(() => window.dispatchEvent(new Event('blur')));
  assert.deepEqual(await state(), ['false', false], 'leaving the window');
  await turnOn();
  await p.click('#b-loupe');
  assert.deepEqual(await state(), ['false', false], 'the button itself');
  await p.context().close();
  console.log('Lens button: follows the lens when a menu or another window closes it.');
}

// A lens setting that could not be saved goes back to the stored one and says so. A newer choice stays.
async function loupeSaveFails(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const p = await open(browser, { monitors: 1, language, prefs: { hiddenToolbarItems: [], loupeZoom: 2 } });
    const zoom = () => p.evaluate(() => TD.viewerState().loupe.prefs.zoom);
    await p.evaluate(() => {
      const update = TD.ipc.updateUiPreferences;
      window.sent = [];
      window.answer = null;
      TD.ipc.updateUiPreferences = prefs => {
        sent.push(prefs.loupeZoom);
        return answer === 'ok' ? update(prefs) : new Promise((_, reject) => { window.fail = () => reject('[td:prefs.failed] Settings could not be saved'); });
      };
    });
    const wheel = async (by = -120) => {
      await p.keyboard.down('Alt');
      await p.waitForFunction(() => TD.viewerState().loupe.active);
      const before = await zoom();
      await p.mouse.wheel(0, by);
      await p.waitForFunction(before => TD.viewerState().loupe.prefs.zoom !== before, before);
      await p.keyboard.up('Alt');
      return zoom();
    };
    const errors = () => p.locator('.toast.err').count();
    await p.mouse.move(500, 400);
    const first = await wheel();
    assert.notEqual(first, 2);
    await p.waitForFunction(() => sent.length === 1);
    // A second choice while the first one is being saved is not taken back, and waits for the answer.
    const second = await wheel();
    await p.evaluate(() => fail());
    await p.waitForFunction(() => sent.length === 2);
    assert.deepEqual([await zoom(), await errors()], [second, 0], 'the second save has the choice in it, so nothing is lost yet');
    await p.evaluate(() => fail());
    await p.waitForFunction(() => TD.viewerState().loupe.prefs.zoom === 2);
    assert.equal(await errors(), 1);
    assert.ok((await p.locator('.toast.err').innerText()).includes(await p.evaluate(() => TD.t('설정을 저장하지 못했습니다'))));
    await p.evaluate(() => { answer = 'ok'; });
    const third = await wheel();
    await p.waitForFunction(() => sent.length === 3);
    await until(p, async zoom => (await TD.ipc.getUiPreferences()).loupeZoom === zoom, third);
    assert.equal(await zoom(), third);
    // A save that fails is not worth a word when the next one is stored.
    await p.evaluate(() => {
      const toast = TD.toast;
      window.said = [];
      TD.toast = (...args) => { said.push(args[0]); return toast(...args); };
      answer = null;
    });
    await wheel(120);
    await p.waitForFunction(() => sent.length === 4);
    await p.evaluate(() => { answer = 'ok'; });
    const last = await wheel(120);
    await p.evaluate(() => fail());
    await until(p, async zoom => (await TD.ipc.getUiPreferences()).loupeZoom === zoom, last);
    await p.waitForFunction(() => sent.length === 5);
    assert.deepEqual([await p.evaluate(() => said), await zoom()], [[], last], language);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
  console.log('Lens settings: a failed save goes back to the stored value and says so.');
}

// The answers of two saves could come in the wrong order, so the second waits for the first and starts from its answer.
async function loupeSavesInTurn(browser) {
  const p = await open(browser, { monitors: 1, prefs: { hiddenToolbarItems: [], loupeZoom: 1.5, loupeSize: 'md' } });
  const lens = () => p.evaluate(() => { const { size, zoom } = TD.viewerState().loupe.prefs; return [size, zoom]; });
  const stored = () => p.evaluate(async () => { const now = await TD.ipc.getUiPreferences(); return [now.loupeSize, now.loupeZoom]; });
  await p.evaluate(() => {
    const update = TD.ipc.updateUiPreferences;
    const [set, clear] = [window.setTimeout, window.clearTimeout];
    // The moment after the wheel stops ends when the test says so.
    window.setTimeout = (run, ms, ...rest) => { if (ms !== 320) return set(run, ms, ...rest); window.parked = run; return -1; };
    window.clearTimeout = id => { if (id === -1) window.parked = null; else clear(id); };
    window.go = () => { const run = parked; window.parked = null; run(); };
    window.sent = [];
    window.gate = [];
    TD.ipc.updateUiPreferences = async prefs => {
      sent.push([prefs.loupeSize, prefs.loupeZoom, prefs.revision]);
      await new Promise(done => gate.push(done));
      return update(prefs);
    };
  });
  const wheel = async by => {
    const before = await lens();
    await p.keyboard.down('Alt');
    await p.waitForFunction(() => TD.viewerState().loupe.active);
    await p.mouse.wheel(0, by);
    await p.waitForFunction(before => TD.viewerState().loupe.prefs.zoom !== before, before[1]);
    await p.keyboard.up('Alt');
    await p.waitForFunction(() => window.parked);
    return (await lens())[1];
  };
  await p.mouse.move(500, 400);
  const first = await wheel(-120);
  await p.evaluate(() => go());
  await p.waitForFunction(() => gate.length === 1);
  await wheel(-120);
  await p.evaluate(() => go());
  const last = await wheel(-120);
  await p.evaluate(() => go());
  assert.equal(await p.evaluate(() => sent.length), 1, 'the first one is not answered yet');
  assert.notEqual(last, first);
  await p.evaluate(() => gate.shift()());
  await p.waitForFunction(() => gate.length === 1 && sent.length === 2);
  const [one, two] = await p.evaluate(() => sent);
  assert.equal(two[1], last, 'only the newest choice is sent');
  assert.ok(two[2] > one[2], 'made from the answer to the first');
  await p.evaluate(() => gate.shift()());
  await until(p, async zoom => (await TD.ipc.getUiPreferences()).loupeZoom === zoom, last);
  await p.evaluate(() => new Promise(done => setTimeout(done, 0)));
  assert.equal(await p.evaluate(() => sent.length), 2);
  assert.deepEqual(await lens(), await stored());
  await p.context().close();

  // The settings could not be read when the window opened. They are read before the first save, or the user hears of it.
  // Coming back to the window starts another reading meanwhile, which does not end.
  for (const [readable, again] of [[true, false], [true, true], [false, false]]) {
    const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 } }), q = await ctx.newPage();
    await q.addInitScript(() => {
      localStorage.setItem('td.mock.prefs', JSON.stringify({ language: 'ko', loupeZoom: 2, loupeSize: 'lg', hiddenToolbarItems: [] }));
      let mock;
      window.TD = window.TD || {};
      window.unread = true;
      Object.defineProperty(window.TD, 'mock', { configurable: true, get: () => mock, set: value => {
        const invoke = value.invoke;
        value.invoke = (cmd, args) => cmd === 'get_ui_preferences' && window.unread ? Promise.reject('pipe busy') : invoke(cmd, args);
        mock = value;
      } });
    });
    await q.goto(origin + '/viewer.html?mock=1&sessionId=sess-controls-' + ++session + '&lang=ko&monitorId=1&monitors=1');
    await q.waitForFunction(() => window.TD?.viewerState?.().canInput && TD.viewerState().loupe);
    assert.equal(await q.evaluate(() => TD.viewerState().loupe.prefs.size), 'md', 'nothing was read');
    await q.evaluate(([readable, again]) => {
      window.unread = !readable;
      if (!again) return;
      const read = TD.ipc.getUiPreferences;
      // Coming back reads again only some time after the last reading.
      const now = performance.now.bind(performance);
      performance.now = () => now() + 60000;
      window.reads = 0;
      TD.ipc.getUiPreferences = async () => {
        if (++reads === 1) { window.dispatchEvent(new Event('focus')); return read(); }
        if (reads === 2) return new Promise(() => {});
        return read();
      };
    }, [readable, again]);
    await q.mouse.move(500, 500);
    await q.keyboard.down('Alt');
    await q.waitForFunction(() => TD.viewerState().loupe.active);
    await q.mouse.wheel(0, -120);
    await q.waitForFunction(() => TD.viewerState().loupe.prefs.zoom !== 2);
    const chosen = await q.evaluate(() => TD.viewerState().loupe.prefs.zoom);
    await q.keyboard.up('Alt');
    if (again) await q.waitForFunction(() => reads >= 2);
    if (readable) {
      await until(q, async zoom => (await TD.ipc.getUiPreferences()).loupeZoom === zoom, chosen);
      await q.waitForFunction(() => TD.viewerState().loupe.prefs.size === 'lg');
      assert.equal(await q.evaluate(async () => (await TD.ipc.getUiPreferences()).loupeSize), 'lg', 'the size that was never read is not replaced');
      assert.equal(await q.locator('.toast.err').count(), 0);
    } else {
      await q.locator('.toast.err').filter({ hasText: '설정을 저장하지 못했습니다' }).waitFor();
      assert.equal(await q.evaluate(() => TD.viewerState().loupe.prefs.zoom), 2);
    }
    await ctx.close();
  }
  console.log('Lens settings: one save at a time, and never without the stored ones.');
}

// A monitor shortcut works while the resolution menu is open, so the menu has to change monitors too.
async function resolutionFollowsMonitor(browser) {
  const p = await open(browser, { monitors: 2, prefs: { hiddenToolbarItems: [] } });
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !document.querySelector('.pane.waiting'));
  await p.keyboard.press('Enter');
  await p.evaluate(() => {
    window.changed = [];
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'set_remote_display_mode') changed.push(args.monitorId);
      return invoke(cmd, args);
    };
  });
  const first = await p.evaluate(() => TD.viewerState().activeMid), second = first === 1 ? 2 : 1;
  const listed = mid => p.waitForFunction(id => {
    const m = TD.viewerState().displayMode;
    return m.monitorId === id && !m.loading && m.modes.length && TD.$('#res-list .res-mode:enabled');
  }, mid);
  await p.click('#b-res');
  await listed(first);
  const heading = await p.innerText('#res-cur .ell');
  await p.keyboard.press('Control+Alt+Shift+Digit' + second);
  await p.waitForFunction(id => TD.viewerState().activeMid === id, second);
  await listed(second);
  assert.notEqual(await p.innerText('#res-cur .ell'), heading);
  await p.locator('#res-list .res-mode:not([aria-current])').first().click();
  await p.waitForFunction(() => changed.length === 1);
  assert.deepEqual(await p.evaluate(() => changed), [second]);
  await p.context().close();
  // The shortcut can also come while the first list is still on its way.
  const slow = await open(browser, { monitors: 2, prefs: { hiddenToolbarItems: [] } });
  await slow.click('#b-split');
  await slow.waitForFunction(() => TD.viewerState().winIds.length === 2 && !document.querySelector('.pane.waiting'));
  await slow.keyboard.press('Enter');
  const from = await slow.evaluate(() => TD.viewerState().activeMid);
  await slow.click('#b-res');
  await slow.keyboard.press('Control+Alt+Shift+Digit' + (from === 1 ? 2 : 1));
  await slow.waitForFunction(id => TD.viewerState().displayMode.monitorId === id && TD.viewerState().displayMode.modes.length, from === 1 ? 2 : 1);
  await slow.context().close();
  console.log('Resolution menu: follows the monitor picked with a shortcut.');
}

// Only the window that shows a monitor can keep its new resolution, so the monitor may not leave before the answer.
async function pendingModeKeepsMonitor(browser) {
  const p = await open(browser, { monitors: 2, prefs: { hiddenToolbarItems: [] } });
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !document.querySelector('.pane.waiting'));
  await p.keyboard.press('Enter');
  await p.evaluate(() => {
    window.moved = [];
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'open_viewer_window') { moved.push(args.monitorId); return Promise.resolve(true); }
      if (cmd === 'set_window_monitors') moved.push(args.transfer?.kind || args.monitorIds);
      return invoke(cmd, args);
    };
  });
  const mid = await p.evaluate(() => TD.viewerState().activeMid);
  const detach = async id => {
    await p.click('.pane[data-mon="' + id + '"] .ptag-more');
    await p.click('.monitor-menu [data-op="detach"]');
  };
  const warned = p.locator('.toasts .toast.warn', { hasText: '먼저 해상도 변경을 유지할지 선택하세요' });
  await p.click('#b-res');
  await p.locator('#res-list .res-mode:enabled:not([aria-current])').first().click();
  await p.locator('#res-keep').waitFor();
  await detach(mid);
  await warned.waitFor();
  // Closing its pane or replacing it would lose the answer just the same.
  await p.locator('.toasts .toast .ib').first().click();
  await p.evaluate(id => TD.$('#mseg [data-mid="' + id + '"]').click(), mid);
  await warned.waitFor();
  assert.deepEqual(await p.evaluate(() => moved), []);
  assert.deepEqual(await p.evaluate(() => TD.viewerState().winIds.slice().sort()), [1, 2]);
  await p.click('#res-keep');
  await p.locator('.toasts .toast.ok', { hasText: '해상도를 유지합니다' }).waitFor();
  await detach(mid);
  await p.waitForFunction(id => moved.length === 1 && moved[0] === id, mid);
  await p.context().close();
  console.log('Resolution check: its monitor stays in the window until the answer is given.');
}

// A drawer's center is its hit target, even after a drag, resize or reload.
async function edgeBarPlacement(browser) {
  const p = await open(browser, { width: 1568, height: 843, monitors: 3, prefs: { hiddenToolbarItems: [] } });
  const first = '.pane[data-mon="1"] ';
  const left = first + '.ptag-toggle', right = '#rail-tab';
  const box = selector => p.locator(selector).evaluate(el => {
    const { x, y, width, height, bottom } = el.getBoundingClientRect();
    return { x, y, width, height, bottom, cx: x + width / 2, cy: y + height / 2 };
  });
  const split = async () => {
    await p.click('#b-split');
    await p.click('#split-pop [data-v="hero-left-3"]');
    await p.click('#split-pop [data-v="done"]');
    await p.waitForFunction(() => TD.viewerState().winIds.length === 3 && !TD.$('.pane.waiting'));
    await drawn(p);
  };
  const delta = (a, b, message) => {
    const d = Math.abs(a - b);
    assert.ok(d <= 0.5, `${message}: ${a} vs ${b}`);
    return d;
  };
  const reveal = async selector => {
    const r = await box(selector);
    await p.mouse.move(selector === left ? r.x + r.width + 7 : r.x - 7, r.cy);
    await p.locator(selector).waitFor({ state: 'visible' });
    await drawn(p);
    return box(selector);
  };
  const dragBy = async (selector, dy, cancel = false, dx = 0) => {
    const { cx, cy } = await box(selector);
    await p.mouse.move(cx, cy);
    await p.mouse.down();
    await p.mouse.move(cx + dx, cy + dy, { steps: 6 });
    if (cancel) await p.keyboard.press('Escape');
    await p.mouse.up();
    await drawn(p);
  };
  const cycle = async (selector, opened, close) => {
    const before = await reveal(selector);
    await p.click(selector);
    await p.locator(opened).waitFor();
    await drawn(p);
    const expanded = await box(opened);
    const opening = delta(before.cy, expanded.cy, selector + ' opens at its handle');
    await close();
    await p.locator(opened).waitFor({ state: 'hidden' });
    await drawn(p);
    const closing = delta(before.cy, (await box(selector)).cy, selector + ' returns to its handle');
    return Math.max(opening, closing);
  };
  const leftCycle = () => cycle(left, first + '.ptag-controls', () => p.keyboard.press('Escape'));
  const rightCycle = () => cycle(right, '#rail', () => p.click('#rail-collapse'));
  await split();
  const ordinary = await p.evaluate(() => TD.$$('.pane').map(el => {
    const pane = el.getBoundingClientRect(), buttons = el.querySelector('.ptag-controls').getBoundingClientRect();
    return [pane.height, pane.bottom - buttons.bottom];
  }));
  for (const [h, gap] of ordinary) delta(gap, Math.min(60, Math.max(16, h * .056)), 'regular split is unchanged');
  await shot(p, 'bars-three-panes');
  await p.click('#b-full');
  await p.waitForSelector('#b-full[aria-pressed="true"]');
  await drawn(p);
  const full = await p.evaluate(() => TD.$$('.pane').map(el => {
    const frame = el.getBoundingClientRect();
    const controls = el.querySelector('.ptag-controls').getBoundingClientRect();
    const display = Number(el.dataset.mon);
    const factor = Math.min(frame.width / 16, frame.height / 9);
    const pictureBottom = (frame.top + frame.bottom + 9 * factor) / 2;
    const taskbarTop = pictureBottom - 9 * factor * (display === 2 ? 72 / 1440 : 48 / 1080);
    const startX = frame.x + (frame.width - 16 * factor) / 2 + (pictureBottom - taskbarTop) / 2;
    const hit = document.elementFromPoint(startX, (pictureBottom + taskbarTop) / 2);
    return { display, gap: frame.bottom - controls.bottom, clear: controls.bottom <= taskbarTop ||
      controls.top >= pictureBottom, clickedCanvas: hit === el.querySelector('canvas.rc') };
  }));
  assert.ok(full.every(pane => pane.clear && pane.clickedCanvas), 'full-screen taskbars: ' + JSON.stringify(full));
  await shot(p, 'bars-fullscreen');
  await p.click('#b-full');
  await p.waitForSelector('#b-full[aria-pressed="false"]');
  await drawn(p);
  delta((await box(first.trim())).bottom - (await box(first + '.ptag-controls')).bottom, ordinary[0][1], 'leaving fullscreen restores the split');
  await p.click(first + '.ptag-zen');
  await p.waitForSelector(first.trim() + '.is-zen');
  await drawn(p);
  const expanded = await box(first + '.ptag-controls');
  const gap = p.viewportSize().height - expanded.bottom;
  const taskbar = 48 * p.viewportSize().height / 1080;
  assert.ok(gap > taskbar && gap < taskbar + 6, 'fit view clears the scaled taskbar without floating above it: ' + gap);
  assert.ok(await p.evaluate(y => document.elementFromPoint(20, y)?.matches('.pane.is-zen canvas'), 843 - taskbar / 2));
  await shot(p, 'bars-enlarged');
  await dragBy(first + '.ptag-more', -105);
  delta((await box(first + '.ptag-controls')).cy, expanded.cy - 105, 'moving the monitor bar does not reorder the panes');
  await p.focus(first + '.ptag-more');
  await p.keyboard.press('Home');
  await drawn(p);
  delta((await box(first + '.ptag-controls')).cy, expanded.cy, 'Home resets the bar');
  await p.click(first + '.ptag-zen');
  await p.click('#b-custom');
  await p.click('#custom-monitor-bar');
  await p.waitForSelector('#custom-monitor-bar[aria-checked=true]');
  await p.keyboard.press('Escape');
  await drawn(p);
  const start = await reveal(left);
  const other = await reveal(right);
  assert.deepEqual([start.width, start.height], [other.width, other.height]);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.drawerEvents = [];
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input' && !['mouseMove', 'releaseAllKeys'].includes(args.event.kind)) drawerEvents.push(args.event.kind);
      if (cmd === 'run_quick_action') drawerEvents.push(cmd);
      return invoke(cmd, args);
    };
  });
  await reveal(left);
  await dragBy(left, -208);
  const leftMoved = await box(left);
  delta(leftMoved.cy, start.cy - 208, 'left drag follows pointer');
  assert.equal(await p.getAttribute(left, 'aria-expanded'), 'false');
  await reveal(right);
  await dragBy(right, -135);
  const rightMoved = await box(right);
  delta(rightMoved.cy, other.cy - 135, 'right drag follows pointer independently');
  assert.equal(await p.getAttribute(right, 'aria-expanded'), 'false');
  await reveal(right);
  await dragBy(right, 90, true);
  delta((await box(right)).cy, rightMoved.cy, 'Escape rolls a local drag back');
  await p.keyboard.press('a');
  await p.waitForFunction(() => drawerEvents.length >= 2);
  assert.deepEqual(await p.evaluate(() => drawerEvents.splice(0)), ['key', 'key'], 'only the next deliberate keystroke reaches the PC');
  const shifts = [await leftCycle(), await rightCycle()];
  assert.ok(await p.isVisible('#tb'), 'Escape on the opened drawer leaves the toolbar alone');
  await reveal(right);
  await p.focus(right);
  await p.keyboard.press('ArrowDown');
  await drawn(p);
  delta((await box(right)).cy, rightMoved.cy + 8, 'local keyboard adjustment');
  assert.deepEqual(await p.evaluate(() => drawerEvents), []);
  await p.reload();
  await ready(p);
  await split();
  delta((await box(left)).cy, leftMoved.cy, 'left position survives reload');
  delta((await box(right)).cy, rightMoved.cy + 8, 'right position survives reload');
  await p.setViewportSize({ width: 720, height: 440 });
  await drawn(p);
  shifts.push(await leftCycle(), await rightCycle());
  await reveal(right);
  await p.click(right);
  const rail = await box('#rail'), tools = await box('#tb');
  assert.ok(rail.y >= tools.bottom, 'the toolbar must not cover the rail on a short screen');
  await shot(p, 'bars-narrow');
  await p.click('#rail-settings');
  await drawn(p);
  const settings = await box('#rail-pop');
  assert.ok(settings.y >= 0 && settings.bottom <= 440, JSON.stringify(settings));
  await p.keyboard.press('Escape');
  await p.click('#rail-collapse');
  await p.setViewportSize({ width: 1568, height: 843 });
  await p.click('#b-custom');
  await p.click('#custom-reset-position');
  await p.keyboard.press('Escape');
  await drawn(p);
  delta((await box(left)).cy, start.cy, 'restore original left handle');
  delta((await box(right)).cy, other.cy, 'restore original right handle');
  assert.deepEqual(await p.evaluate(() => TD.viewerState().winIds), [1, 2, 3]);
  await p.click('#b-custom');
  await p.click('#custom-click-only');
  await p.waitForFunction(() => !TD.viewerState().clickOnly);
  await p.keyboard.press('Escape');
  for (const [selector, grip, opened, dx] of [
    [left, first + '.ptag-more', first + '.ptag-controls', 290],
    [right, '#rail-settings', '#rail', -220],
  ]) {
    const { cx, cy } = await reveal(selector);
    await p.mouse.move(cx, cy);
    await p.locator(opened).waitFor();
    await dragBy(grip, -60, false, dx);
    await p.locator(opened).waitFor({ state: 'hidden' });
    delta((await box(selector)).cy, cy - 60, 'releasing a dragged drawer outside the controls must retract it');
  }
  await p.context().close();
  console.log('Drawer placement, CSS px:', JSON.stringify({ ordinary, full, gap, taskbar, shifts }));
}

async function monitorBarDrawer(browser) {
  const p = await open(browser, { monitors: 2, prefs: { hiddenToolbarItems: [] } });
  const split = async () => {
    await p.click('#b-split');
    await p.waitForSelector('#split-pop');
    await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !TD.$('.pane.waiting'));
    await p.keyboard.press('Escape');
  };
  const setting = p.locator('#custom-monitor-bar[role=switch]');
  const saved = value => until(p, async v => (await TD.ipc.getUiPreferences()).monitorBarCollapsed === v, value);
  const badge = id => p.locator('.pane[data-mon="' + id + '"] .pane-badge');
  const toggle = id => badge(id).locator('button.ptag-toggle');
  const controls = id => badge(id).locator(':is(.ptag,.ptag-zen,.ptag-more):visible');
  const alwaysShown = async () => {
    await saved(false);
    for (const id of [1, 2]) assert.equal(await controls(id).count(), 3);
  };
  const drawer = async (id, expanded) => {
    await badge(id).locator('button.ptag-toggle[aria-expanded="' + expanded + '"]').waitFor({ state: 'attached' });
    assert.equal(await controls(id).count(), expanded ? 3 : 0);
    if (!expanded) {
      await p.waitForFunction(mon => {
        const el = TD.$('.pane[data-mon="' + mon + '"] .ptag-toggle');
        if (!el) return false;
        const s = getComputedStyle(el);
        return s.visibility === 'hidden' && s.opacity === '0' && s.pointerEvents === 'none';
      }, id);
    }
  };
  const revealToggle = async (id) => {
    // Approach from just outside the left handle without triggering hover-open yet.
    const point = await toggle(id).evaluate(el => {
      const r = el.getBoundingClientRect();
      return { x: r.right + 8, y: r.top + r.height / 2 };
    });
    await p.mouse.move(point.x, point.y);
    await p.waitForFunction(mon => {
      const el = TD.$('.pane[data-mon="' + mon + '"] .ptag-toggle');
      return !!el && getComputedStyle(el).opacity === '1';
    }, id);
  };
  const openDrawer = async (id) => {
    await revealToggle(id);
    await toggle(id).click();
  };
  await split();
  await alwaysShown();
  const oldMore = await badge(2).locator('.ptag-more').boundingBox();
  // Right-click on .ptag (left side of always-shown bar) opens context menu near click point, not pushed to .ptag-more.
  const tag2 = await badge(2).locator('.ptag').boundingBox();
  const clickX = tag2.x + 12, clickY = tag2.y + tag2.height / 2;
  await p.mouse.click(clickX, clickY, { button: 'right' });
  await p.locator('.monitor-menu').waitFor();
  const menuBox = await p.locator('.monitor-menu').boundingBox();
  assert.ok(Math.abs(menuBox.x - clickX) < 30, 'context menu must open at click X (' + clickX + '), got ' + menuBox.x);
  await p.keyboard.press('Escape');
  await p.locator('.monitor-menu').waitFor({ state: 'hidden' });

  await p.click('#b-custom');
  assert.equal(await setting.getAttribute('aria-checked'), 'false');
  await setting.click();
  await saved(true);
  assert.equal(await setting.getAttribute('aria-checked'), 'true');
  await p.keyboard.press('Escape');
  // Move away from pane bottom edge so edge cues hide completely (zero hit area over Windows Start key).
  await p.mouse.move(400, 300);
  await drawer(1, false);
  await drawer(2, false);
  await drawn(p);
  assert.ok(await p.evaluate(({ x, y, width, height }) =>
    document.elementFromPoint(x + width / 2, y + height / 2)?.matches('.pane[data-mon="2"] canvas'), oldMore));
  // Bottom-left corner (where Windows Start button sits) must pass straight through to canvas.
  const pane2Box = await p.locator('.pane[data-mon="2"]').boundingBox();
  assert.ok(await p.evaluate(({ x, y, height }) =>
    document.elementFromPoint(x + 16, y + height - 16)?.matches('.pane[data-mon="2"] canvas'), pane2Box));

  const active = await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.barInput = [];
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_input') barInput.push(args.event.kind);
      return invoke(cmd, args);
    };
    return TD.viewerState().activeMid;
  });
  // Right-click on folded edge-cue handle opens context menu at cursor WITHOUT auto-expanding the monitor bar.
  await revealToggle(2);
  const t2 = await toggle(2).boundingBox();
  const rtX = t2.x + t2.width / 2, rtY = t2.y + t2.height / 2;
  await p.mouse.click(rtX, rtY, { button: 'right' });
  await p.locator('.monitor-menu').waitFor();
  assert.equal(await controls(2).count(), 0, 'right-click on folded handle must not auto-expand monitor bar');
  const foldedMenu = await p.locator('.monitor-menu').boundingBox();
  assert.ok(Math.abs(foldedMenu.x - rtX) < 30 || foldedMenu.x + foldedMenu.width >= 1270,
    'folded right-click menu must open near pointer (' + rtX + '), got ' + foldedMenu.x);
  await p.keyboard.press('Escape');
  await p.locator('.monitor-menu').waitFor({ state: 'hidden' });

  await openDrawer(2);
  await drawer(2, true);
  assert.equal(await p.evaluate(() => TD.viewerState().activeMid), active);
  // In hover mode (!clickOnly), hovering the folded edge-cue opens the monitor bar and leaving retracts it.
  await p.evaluate(() => TD.ipc.setToolbarClickOnly(false));
  await p.waitForFunction(() => !TD.viewerState().clickOnly);
  await p.mouse.move(400, 300);
  await drawer(2, false);
  await revealToggle(2);
  const cue2 = await toggle(2).boundingBox();
  // Hovering the very bottom of the edge cue must keep the bar open across the edge-to-pill bridge (>RETRACT_MS).
  await p.mouse.move(cue2.x + cue2.width / 2, cue2.y + cue2.height - 2);
  await drawer(2, true);
  await p.mouse.move(cue2.x + cue2.width / 2 + 1, cue2.y + cue2.height - 2);
  await p.waitForTimeout(450);
  await drawer(2, true);
  await p.mouse.move(400, 300);
  await drawer(2, false);
  await p.evaluate(() => TD.ipc.setToolbarClickOnly(true));
  await p.waitForFunction(() => TD.viewerState().clickOnly);
  await openDrawer(2);
  await drawer(2, true);
  await openDrawer(1);
  await p.mouse.move(400, 300);
  await drawer(2, false);
  await drawer(1, true);
  const more = badge(1).locator('.ptag-more');
  const item = p.locator('.monitor-menu [data-op="monitor-bar"]');
  await more.click();
  await item.waitFor();
  await p.keyboard.press('Escape');
  await item.waitFor({ state: 'hidden' });
  await drawer(1, true);
  await more.focus();
  await p.keyboard.press('Escape');
  await p.mouse.move(400, 300);
  await drawn(p);
  assert.ok(await toggle(1).evaluate(el => el === document.activeElement));
  await p.keyboard.press('Enter');
  await drawer(1, true);
  assert.equal(await p.evaluate(() => TD.viewerState().activeMid), active);
  // Opening the monitor menu releases held keys; no local key or click is forwarded.
  assert.deepEqual(await p.evaluate(() => barInput.filter(k => k !== 'mouseMove')), ['releaseAllKeys', 'releaseAllKeys']);

  // Resizing a menu, a desktop switch or a sharing pause must not strand local controls.
  await more.click();
  await item.waitFor();
  await p.setViewportSize({ width: 900, height: 640 });
  await p.mouse.move(400, 300);
  await drawer(1, false);
  await item.waitFor({ state: 'hidden' });
  await openDrawer(1);
  await more.click();
  const beforeHold = await toggle(1).evaluate(el => {
    const r = el.getBoundingClientRect();
    return { x: r.right + 8, y: r.top + r.height / 2 };
  });
  const checkMasked = async () => {
    await p.mouse.move(beforeHold.x, beforeHold.y);
    await drawn(p);
    assert.equal(await toggle(1).isVisible(), false, 'mask covers the drawer handle even on approach');
    assert.equal(await more.isVisible(), false);
  };
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
  await p.waitForFunction(() => TD.viewerState().display === 'desktopHeld');
  await item.waitFor({ state: 'hidden' });
  await checkMasked();
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  await p.waitForFunction(() => TD.viewerState().canInput);
  await p.mouse.move(400, 300);
  await drawer(1, false);
  await openDrawer(1);
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, true));
  await p.waitForFunction(() => TD.viewerState().privacyPaused);
  await checkMasked();
  await p.evaluate(() => TD.mock.simulateHostPrivacy(null, false));
  await p.waitForFunction(() => TD.viewerState().canInput);
  await p.mouse.move(400, 300);
  await drawer(1, false);

  const sash = p.locator('.split-sash[aria-orientation="vertical"]');
  await sash.focus();
  for (let i = 0; i < 10; i++) await p.keyboard.press('ArrowLeft');
  await drawn(p);
  assert.ok((await p.locator('.pane').first().boundingBox()).width <= 141);
  await openDrawer(1);
  await drawer(1, true);
  await more.click();
  await item.waitFor();
  await p.keyboard.press('Escape');
  await more.focus();
  await p.keyboard.press('Escape');
  await p.mouse.move(400, 300);
  await p.keyboard.press('Escape');
  await sash.press('Home');

  await p.reload();
  await ready(p);
  await split();
  await saved(true);
  await p.mouse.move(400, 300);
  await drawer(1, false);
  await p.click('#b-scale');
  await p.waitForSelector('#stage.actual');
  await openDrawer(1);
  const zen = badge(1).locator('.ptag-zen');
  await zen.click();
  await p.waitForSelector('#stage.actual .pane.is-zen');
  // Hidden non-zen pane must never reveal its edge-cue over or under the active Zen pane.
  await revealToggle(1);
  assert.deepEqual(await p.evaluate(() => {
    const b2 = TD.$('.pane[data-mon="2"] .pane-badge');
    const t2 = TD.$('.pane[data-mon="2"] .ptag-toggle');
    return { inert: b2.inert, cueVisible: t2.classList.contains('cue-visible'), vis: getComputedStyle(t2).visibility };
  }), { inert: true, cueVisible: false, vis: 'hidden' });
  if (!await zen.isVisible()) await openDrawer(1);
  await zen.click();
  await p.waitForSelector('.pane.is-zen', { state: 'detached' });
  if (!await more.isVisible()) await openDrawer(1);
  await more.click();
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.barWrites = [];
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'set_monitor_bar_collapsed') {
        barWrites.push(args.enabled);
        if (args.enabled) return Promise.reject('pipe busy');
      }
      return invoke(cmd, args);
    };
  });
  await item.click();
  await saved(false);
  assert.deepEqual(await p.evaluate(() => barWrites), [false]);
  await ready(p);
  await p.click('#b-custom');
  await alwaysShown();
  assert.equal(await setting.getAttribute('aria-checked'), 'false');
  await setting.click();
  await p.locator('.toast.err').waitFor();
  assert.deepEqual(await p.evaluate(() => barWrites), [false, true]);
  assert.equal(await setting.getAttribute('aria-checked'), 'false');
  await alwaysShown();
  await p.context().close();
  console.log('Monitor bar: local drawers, Escape, actual-size zen, persistence and failed save passed.');
}

// Scrolling an actual-size pane moves the picture only. Its name and buttons have to stay within reach.
async function badgeStaysWhileScrolling(browser) {
  const p = await open(browser, { monitors: 2, prefs: { hiddenToolbarItems: [] } });
  await p.setViewportSize({ width: 1000, height: 640 });
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !document.querySelector('.pane.waiting'));
  await p.keyboard.press('Escape');
  const places = () => p.evaluate(() => TD.$$('.pane').map(el => {
    const at = n => { const r = n.getBoundingClientRect(); return [r.left, r.top, r.width, r.height].map(Math.round); };
    const pane = at(el), badge = at(el.querySelector('.pane-badge'));
    const reach = [...el.querySelectorAll('.pane-badge button')].every(b => {
      const r = b.getBoundingClientRect();
      return b.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2));
    });
    return { pane, left: badge[0] - pane[0], bottom: pane[1] + pane[3] - badge[1] - badge[3], reach, canvas: at(el.querySelector('canvas')) };
  }));
  const fit = await places();
  const placement = x => [x.left, x.bottom, x.reach];
  assert.equal(fit.length, 2);
  assert.ok(fit.every(x => x.left === 8 && x.bottom >= 16 && x.bottom <= 60 && x.reach));
  assert.ok(fit.every(x => x.canvas.join() === x.pane.join()), 'the fitted picture fills its pane');
  await p.evaluate(() => TD.$('#b-scale').click());
  await p.waitForFunction(() => TD.$('#stage').classList.contains('actual'));
  const before = await places();
  const paneView = p.locator('.pane-view').first();
  const { x, y, width, height } = await paneView.boundingBox();
  const dragThumb = async (x, y, dx, dy) => {
    await p.mouse.move(x, y);
    await p.mouse.down();
    await p.mouse.move(x + dx, y + dy, { steps: 5 });
    await p.mouse.up();
    await drawn(p);
  };
  // Drag real thumbs, including the one immediately beside the splitter.
  await dragThumb(x + 60, y + height - 3, 100, 0);
  await dragThumb(x + width - 3, y + 175, 0, 90);
  assert.ok(await paneView.evaluate(el => el.scrollLeft > 0 && el.scrollTop > 0));
  const scrolled = (await places())[0];
  assert.deepEqual(scrolled.pane, before[0].pane);
  assert.deepEqual(placement(scrolled), placement(fit[0]));
  for (const part of [0.4, 1]) {
    // With the wheel or the scroll bar this moves whichever box holds the picture.
    await p.evaluate(part => TD.$$('.pane canvas').forEach(canvas => {
      for (let el = canvas.parentElement; el.id !== 'stage'; el = el.parentElement) {
        el.scrollLeft = (el.scrollWidth - el.clientWidth) * part;
        el.scrollTop = (el.scrollHeight - el.clientHeight) * part;
      }
    }), part);
    const now = await places();
    assert.deepEqual(now.map(placement), fit.map(placement), 'scrolled to ' + part);
    assert.ok(now.every((x, i) => x.canvas[0] < before[i].canvas[0] && x.canvas[1] < before[i].canvas[1]), 'the picture itself moves');
  }
  // An upper pane has the same problem at its bottom edge.
  await p.click('#b-split');
  await p.click('#split-pop button[data-v="rows-2"]');
  await p.keyboard.press('Escape');
  await drawn(p);
  const upper = await paneView.boundingBox();
  const pos = await paneView.evaluate(el => el.scrollLeft);
  await dragThumb(upper.x + upper.width - 80, upper.y + upper.height - 3, -100, 0);
  assert.ok(await paneView.evaluate(el => el.scrollLeft) < pos);
  assert.deepEqual(await paneView.boundingBox(), upper);
  // The menu still opens from there, and one pane can fill the window.
  await p.click('.pane[data-mon="2"] .ptag-more');
  await p.waitForSelector('.monitor-menu');
  await p.keyboard.press('Escape');
  await p.click('.pane[data-mon="2"] .ptag-zen');
  await p.waitForFunction(() => TD.$('.pane.is-zen'));
  await p.context().close();
  console.log('Actual size: the monitor name and its buttons stay in place while the picture scrolls.');
}

// In a narrow window the file window and the connection card share the same place. The card has the only way on.
async function endedCardAboveFiles(browser) {
  const p = await open(browser, { monitors: 1, prefs: { hiddenToolbarItems: [] } });
  await p.click('#b-file');
  await p.waitForSelector('#fcard:not([hidden])');
  // Fill the list, so the window is as tall as it can get.
  await p.evaluate(() => { TD.$('#fcard').style.minHeight = 'calc(100vh - 20px)'; });
  await p.evaluate(() => TD.ipc.disconnectSession(TD.params().get('sessionId')));
  await p.waitForFunction(() => TD.viewerState().ended && !TD.$('#card').hidden);
  for (const width of [400, 560, 700, 768, 1280]) {
    await p.setViewportSize({ width, height: 600 });
    const hidden = await p.evaluate(() => TD.$$('#card button').filter(b => {
      const r = b.getBoundingClientRect();
      return [[1, 1], [r.width / 2, r.height / 2], [r.width - 1, r.height - 1]]
        .some(([x, y]) => !TD.$('#card').contains(document.elementFromPoint(r.left + x, r.top + y)));
    }).map(b => b.textContent));
    assert.deepEqual(hidden, [], 'covered at ' + width);
    assert.ok(await p.isVisible('#fcard'));
  }
  await p.locator('#card button.primary', { hasText: '다시 연결' }).click({ trial: true });
  await p.context().close();
  console.log('Connection card: its buttons stay reachable next to the open file window.');
}

// The full-screen cards (paused, secure screen, no monitor) stay behind the file window: it can be read and closed.
async function filesAboveFullCards(browser) {
  const p = await open(browser, { monitors: 1, prefs: { hiddenToolbarItems: [] } });
  const covered = () => p.evaluate(() => [...TD.$('#fcard').querySelectorAll('button, [role=tab]')].filter(b => {
    const r = b.getBoundingClientRect();
    return r.width && r.height && !TD.$('#fcard').contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2));
  }).map(b => b.textContent || b.getAttribute('aria-label')));
  const states = [
    [() => TD.mock.simulateHostPrivacy(null, true), () => TD.mock.simulateHostPrivacy(null, false), 'privacy'],
    [() => TD.mock.simulateDesktop(null, 'desktopHeld'), () => TD.mock.simulateDesktop(null, 'ready'), 'hold'],
  ];
  for (const [on, off, cls] of states) {
    // Open before the card comes ...
    await p.evaluate(() => TD.$('#b-file').click());
    await p.waitForSelector('#fcard:not([hidden])');
    await p.evaluate(on);
    await p.waitForSelector('#card.full.' + cls + ':not([hidden])');
    assert.deepEqual(await covered(), [], cls + ': covers the open file window');
    // ... and opened while it is shown.
    await p.evaluate(() => TD.$('#b-file').click());
    await p.waitForSelector('#fcard', { state: 'hidden' });
    await p.evaluate(() => TD.$('#b-file').click());
    await p.waitForSelector('#fcard:not([hidden])');
    assert.deepEqual(await covered(), [], cls + ': covers a file window opened later');
    await p.evaluate(() => TD.$('#b-file').click());
    await p.evaluate(off);
    await p.waitForFunction(() => !document.querySelector('#card.full:not([hidden])'));
  }
  await p.context().close();
  console.log('Full-screen cards: the file window stays in front of them.');
}

// One refused event subscription must not leave the viewer on its waiting card without a word.
async function startSurvivesListeners(browser) {
  const mock = fs.readFileSync(path.join(__dirname, '../ui/scripts/mock.js'), 'utf8');
  const start = async (events, once, language = 'ko') => {
    const ctx = await context(browser, errors, { viewport: { width: 1280, height: 800 } });
    await ctx.route('**/scripts/mock.js', route => route.fulfill({ contentType: 'text/javascript', body: mock + `
      ;(() => {
        const listen = TD.mock.listen;
        const refuse = !${once} || !sessionStorage.getItem('refused');
        TD.mock.listen = async (event, cb) => {
          if (refuse && ${JSON.stringify(events)}.includes(event)) { sessionStorage.setItem('refused', '1'); throw 'listener refused'; }
          return listen(event, cb);
        };
      })();` }));
    const p = await ctx.newPage();
    await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-start-' + ++session + '&lang=' + language + '&monitorId=1&monitors=1');
    return p;
  };
  // What only decorates the screen may be missing.
  const events = ['clipboard-sync-changed', 'ui-preferences-changed', 'display-mode-changed', 'host-curtain-changed', 'host-cursor-state',
    'clipboard-transferred', 'file-progress', 'file-transfer-updated', 'service-alert'].map(name => 'tailnet://' + name);
  const names = await (async () => {
    const p = await start([], false);
    await p.waitForFunction(() => window.TD?.ipc);
    const all = await p.evaluate(() => Object.values(TD.ipc.EVENTS));
    await p.context().close();
    return all;
  })();
  assert.deepEqual(events.filter(name => !names.includes(name)), []);
  const partial = await start(events, false);
  await partial.waitForFunction(() => TD.viewerState?.().canInput && !document.querySelector('.pane.waiting'));
  await partial.context().close();
  // Without session, desktop or sharing-pause events the screen could be wrong, so it says so and offers another try.
  for (const [event, language] of [['frame-ready', 'ko'], ['session-state', 'en'], ['host-privacy-changed', 'zh'], ['desktop-state', 'ja'], ['active-monitors', 'ko']]) {
    const name = names.find(n => n.endsWith(event) || n.endsWith(event + '-changed'));
    assert.ok(name, event);
    const p = await start([name], true, language);
    await p.locator('#start-retry').waitFor();
    const card = await p.evaluate(() => ({ title: TD.$('#card-title').textContent, expected: TD.t('화면을 준비하지 못했습니다'), ended: TD.viewerState().ended, missing: TD.i18n.missing }));
    assert.deepEqual(card, { title: card.expected, expected: card.expected, ended: true, missing: [] }, event);
    await p.click('#start-retry');
    await p.waitForFunction(() => window.TD?.viewerState?.().canInput && !document.querySelector('.pane.waiting'));
    await p.context().close();
  }
  console.log('Viewer start: minor listeners may fail, essential ones show a card with a retry.');
}

// While reconnecting the viewer asks for its state every second. An answer that takes longer than that still counts.
async function slowReconnectAnswerIsUsed(browser) {
  const p = await open(browser, { monitors: 1 });
  await p.evaluate(() => {
    const sid = TD.params().get('sessionId');
    TD.mock.simulateReconnect(sid, { fail: true, ms: 60000 });
  });
  await p.waitForFunction(() => TD.viewerState().reconnecting);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.reading = 0; window.overlap = 0;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd !== 'get_session_info') return invoke(cmd, args);
      overlap = Math.max(overlap, ++reading);
      await new Promise(resolve => setTimeout(resolve, 1400));
      reading -= 1;
      return invoke(cmd, args);
    };
    // The session comes back, but its event is lost.
    TD.mock.setSessionSilent(TD.params().get('sessionId'), { state: 'connected', reconnectAttempt: 0, reconnectReason: null });
  });
  await p.waitForFunction(() => !TD.viewerState().reconnecting && TD.viewerState().canInput, null, { timeout: 6000 });
  assert.equal(await p.evaluate(() => overlap), 1);
  await p.context().close();
  console.log('Reconnect watch: a state answer slower than the poll is used.');
}

// A background WebView can stop running animation frames before the next output is painted.
async function hiddenViewerReleasesFrames(browser) {
  const p = await open(browser, { monitors: 2, params: '&hevc=1' });
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !TD.$('.pane.waiting'));
  await p.click('#b-split');
  await p.evaluate(() => TD.$('#b-scale').click());
  await drawn(p);
  const result = await p.evaluate(async () => {
    const canvases = TD.$$('canvas.rc'), sizes = () => canvases.map(c => [c.width, c.height]);
    const scroller = canvases[0].parentElement;
    scroller.scrollLeft = 120;
    const left = scroller.scrollLeft;
    let hidden = false, now = performance.now(), keys = 0, polls = 0, closed = 0;
    performance.now = () => now;
    Object.defineProperty(document, 'hidden', { get: () => hidden });
    const visibility = value => { hidden = value; document.dispatchEvent(new Event('visibilitychange')); };
    const tick = () => new Promise(resolve => setTimeout(resolve, 0));
    const pending = [null, [], []], decoders = [];
    const frame = (mid, key = true, codec = TD.frame.CODEC.RAW) => {
      const video = TD.frame.isVideoCodec(codec);
      const buf = new ArrayBuffer(video ? 40 : 62), dv = new DataView(buf);
      dv.setUint32(8, mid); dv.setUint32(12, 1); dv.setUint32(16, 1);
      dv.setUint8(28, codec); dv.setUint8(29, Number(key));
      if (video) new Uint8Array(buf, 34).set([0, 0, 0, 1, 0x65, 1]);
      else {
        for (const offset of [30, 42, 46]) dv.setUint32(offset, 1);
        dv.setUint32(54, 4);
        new Uint8Array(buf, 58).set([0, 0, mid * 50, 255]);
      }
      return buf;
    };
    const feed = async (mid, reply) => {
      pending[mid].push(reply);
      TD.mock.simulateFrameReady(mid);
      await tick();
    };
    TD.ipc.pollViewerFrame = async (_, mid) => {
      polls++;
      const reply = pending[mid].shift();
      if (reply instanceof Error) throw reply;
      return reply || null;
    };
    TD.ipc.sendSessionControl = async (_, cmd) => { if (cmd.kind === 'requestKeyframe') keys++; };
    window.VideoDecoder = class {
      constructor(callbacks) { this.callbacks = callbacks; this.decodeQueueSize = 0; decoders.push(this); }
      configure() { this.state = 'configured'; }
      decode(chunk) { this.chunkType = chunk.type; }
      close() { this.state = 'closed'; }
    };
    window.EncodedVideoChunk = class { constructor(init) { Object.assign(this, init); } };
    const oldFrame = () => {
      const f = document.createElement('canvas');
      f.displayWidth = f.width = 1;
      f.displayHeight = f.height = 1;
      f.close = () => { closed++; };
      return f;
    };
    await feed(1, frame(1, true, TD.frame.CODEC.HEVC));
    const decoder = decoders[0], before = sizes(), start = TD.viewerStats.framesDrawn;
    window.dispatchEvent(new Event('blur'));
    const blur = [decoder.state, decoder.chunkType, sizes(), TD.viewerState().canInput];

    // A failing stream already has a failure timestamp when its last poll hangs.
    await feed(2, new Error('frame unavailable'));
    now += 100;
    let lateVideo, lateError;
    await feed(1, new Promise(resolve => { lateVideo = resolve; }));
    await feed(2, new Promise((_, reject) => { lateError = reject; }));
    decoder.callbacks.output(oldFrame());
    visibility(true);
    const retired = [decoder.state, closed, sizes(), TD.viewerState().canInput];
    const hiddenLeft = scroller.scrollLeft;
    now += 11000;
    keys = polls = 0;
    lateVideo(frame(1, true, TD.frame.CODEC.HEVC));
    lateError(new Error('frame unavailable'));
    decoder.callbacks.output(oldFrame());
    TD.mock.simulateFrameReady(1);
    await tick();
    const quiet = [polls, keys, closed, decoders.length, TD.viewerStats.framesDrawn - start, TD.viewerState().ended];

    // Neither the old video reference nor a tile delta can restore input.
    pending[1].push(frame(1, false, TD.frame.CODEC.H264));
    pending[2].push(frame(2, false));
    visibility(false);
    await tick();
    const deltas = [keys, decoders.length, TD.viewerState().canInput, sizes()];
    await feed(1, frame(1));
    await feed(2, frame(2));
    const live = [TD.viewerState().canInput, TD.viewerState().winIds, TD.viewerStats.framesDrawn - start];

    // A rapid hide/show must not wait for the old poll or apply its late
    // JSON fallback. Nor may an old async tile decode repaint a new screen.
    let finishTiles, finishPoll;
    const decode = TD.frame.decodeRects;
    TD.frame.decodeRects = async (...args) => {
      const rects = await decode(...args);
      rects[0].rgba[0] = 240;
      return new Promise(done => { finishTiles = () => done(rects); });
    };
    await feed(1, frame(1));
    TD.frame.decodeRects = decode;
    await feed(2, new Promise(done => { finishPoll = done; }));
    visibility(true);
    pending[1].push(frame(1));
    pending[2].push(frame(2));
    visibility(false);
    await tick();
    const resumed = [TD.viewerState().canInput, TD.viewerStats.framesDrawn - start];
    finishTiles();
    finishPoll([0, 0, 0]);
    await tick();
    const restored = [TD.viewerState().ended, TD.viewerState().canInput, TD.viewerStats.framesDrawn - start,
      canvases.map(c => c.getContext('2d').getImageData(0, 0, 1, 1).data[0])];
    visibility(true);
    TD.mock.simulateDesktop(null, 'desktopHeld');
    keys = polls = 0;
    visibility(false);
    await tick();
    const held = [TD.viewerState().display, TD.viewerState().canInput, polls, keys];
    return { before, blur, left, hiddenLeft, retired, quiet, deltas, live, resumed, restored, held };
  });
  assert(result.before.every(([w, h]) => w > 0 && h > 0));
  assert.deepEqual(result.blur, ['configured', 'key', result.before, true]);
  assert(result.left > 0 && result.hiddenLeft === result.left);
  assert.deepEqual(result.retired, ['closed', 1, [[0, 0], [0, 0]], false]);
  assert.deepEqual(result.quiet, [0, 0, 2, 1, 0, false]);
  assert.deepEqual(result.deltas, [1, 1, false, [[0, 0], [0, 0]]]);
  assert.deepEqual(result.live, [true, [1, 2], 2]);
  assert.deepEqual(result.resumed, [true, 4]);
  assert.deepEqual(result.restored, [false, true, 4, [50, 100]]);
  assert.deepEqual(result.held, ['desktopHeld', false, 0, 0]);
  await p.context().close();
}

// A poll from the preceding epoch can dequeue the only keyframe without
// another frame-ready notification. The watchdog clock is deliberately frozen.
async function latePollRestoresBaseline(browser) {
  const p = await open(browser, { monitors: 1 });
  const results = await p.evaluate(async () => {
    const sessionId = TD.params().get('sessionId');
    let { epoch } = await TD.ipc.getSessionInfo(sessionId, null);
    const now = performance.now();
    performance.now = () => now;
    const tick = () => new Promise(done => setTimeout(done, 0));
    const frame = (red, key = true) => {
      const buf = new ArrayBuffer(62), dv = new DataView(buf);
      for (const offset of [8, 12, 16, 30, 42, 46]) dv.setUint32(offset, 1);
      dv.setUint8(28, TD.frame.CODEC.RAW);
      dv.setUint8(29, Number(key));
      dv.setUint32(54, 4);
      dv.setUint8(60, red);
      return buf;
    };
    const results = [];
    for (const next of ['empty old', 'old array', 'key', 'empty', 'delta']) {
      const queue = [], before = TD.viewerStats.framesDrawn;
      let polls = 0, keys = 0, finish;
      await new Promise(started => {
        TD.ipc.pollViewerFrame = async () => {
          if (++polls > 1) return queue.shift() || null;
          return new Promise(done => { finish = done; started(); });
        };
        TD.mock.simulateFrameReady(1);
      });
      TD.ipc.sendSessionControl = async (_, cmd) => {
        if (cmd.kind !== 'requestKeyframe' || ++keys !== 2) return;
        queue.push(frame(80));
        TD.mock.simulateFrameReady(1);
        TD.mock.simulateFrameReady(1);
      };
      TD.mock.emit(TD.ipc.EVENTS.desktopState, { sessionId, displayState: 'ready', controllable: true, epoch: ++epoch });
      if (next === 'key') queue.push(frame(50));
      if (next === 'delta') queue.push(frame(160, false));
      finish(next === 'empty old' ? new ArrayBuffer(0) : next === 'old array' ? [1, 2] : frame(240));
      // Each coalesced drain runs in the task after the previous poll settles.
      await tick(); await tick(); await tick();
      const drawn = TD.viewerStats.framesDrawn - before;
      const pixel = drawn && TD.$('canvas.rc').getContext('2d').getImageData(0, 0, 1, 1).data[0];
      results.push([next, keys, polls, drawn, pixel]);
    }
    return results;
  });
  assert.deepEqual(results, [
    ['empty old', 1, 1, 0, 0],
    ['old array', 1, 1, 0, 0],
    ['key', 1, 3, 1, 50],
    ['empty', 2, 4, 1, 80],
    ['delta', 2, 4, 1, 80],
  ]);
  await p.context().close();
}

// A frame request from before a reconnect can fail long after the picture is back. It says nothing about the new connection.
async function oldFrameErrorIsIgnored(browser) {
  const p = await open(browser, { monitors: 1 });
  await p.waitForFunction(() => !document.querySelector('.pane.waiting'));
  await p.evaluate(() => {
    const invoke = TD.mock.invoke, now = performance.now.bind(performance);
    let skipped = 0;
    performance.now = () => now() + skipped;
    window.skip = ms => { skipped += ms; };
    window.polls = 'fail'; window.failed = 0;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd !== 'poll_viewer_frame' || polls === 'ok') return invoke(cmd, args);
      if (polls === 'fail') { failed += 1; throw 'frame unavailable'; }
      polls = 'held';
      return new Promise((_, reject) => { window.failOld = () => reject('frame unavailable'); });
    };
  });
  // The old connection is already failing when its last request hangs.
  await p.waitForFunction(() => failed >= 2);
  await p.evaluate(() => { polls = 'hold'; });
  await p.waitForFunction(() => polls === 'held');
  await reconnecting(p);
  await reconnected(p);
  await p.waitForFunction(() => !TD.viewerState().reconnecting);
  await p.evaluate(() => { polls = 'ok'; skip(11000); failOld(); });
  await p.waitForFunction(() => TD.viewerState().ended || !document.querySelector('.pane.waiting'));
  assert.equal(await p.evaluate(() => TD.viewerState().ended), false);
  assert.equal(await p.evaluate(() => TD.viewerState().canInput), true);
  await p.context().close();
  console.log('Frame errors: a failure from before the reconnect does not end the new connection.');
}

// The remote pixel that is clicked has to be the one painted under the pointer. The colour of each canvas pixel is its position.
async function clicksHitThePaintedPixel() {
  const wrong = [];
  let checked = 0;
  // The sizes matter: at 1201 a pane starts just short of half a physical pixel, 'small' and 'large' leave a part of a pixel above the picture.
  const sizes = { full: '1920,1080', small: '805,613', large: '1200,811' };
  for (const [dpr, monitors, size, frame = '1083,701'] of [[1, 1], [1, 2], [1.25, 1], [1.25, 2, '', '1201,900'], [1.5, 1], [1.5, 2], [1.75, 2], [1, 1, 'full'], [1, 1, 'small'], [1.5, 1, 'small'], [1.75, 1, 'large']]) {
    // An emulated scale snaps to CSS pixels. Only a real one lays the page out in physical pixels, as WebView2 does.
    const scaled = await launch(['--force-device-scale-factor=' + dpr, '--window-size=' + (sizes[size] || frame)]);
    const reader = await scaled.newPage(); // The viewer's CSP does not allow decoding a screenshot there.
    const ctx = await context(scaled, errors, { viewport: null });
    const p = await ctx.newPage();
    await p.addInitScript(() => localStorage.setItem('td.mock.prefs', JSON.stringify({ toolbarClickOnly: true, toolbarDefaultsV2: true, theme: 'dark', language: 'ko' })));
    await p.goto(origin + '/viewer.html?mock=1&sessionId=sess-pixel-' + ++session + '&monitorId=1&monitors=' + monitors);
    await ready(p);
    if (monitors > 1) {
      await p.click('#b-split');
      await p.waitForFunction(() => TD.viewerState().winIds.length === 2);
      await p.click('#b-split');
    }
    if (!size) await p.evaluate(() => TD.$('#b-scale').click());
    await p.waitForFunction(() => TD.viewerState().canInput && !document.querySelector('.pane.waiting'));
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      window.moves = [];
      window.parkedMids = new Set();
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'poll_viewer_frame') {
          parkedMids.add(args.monitorId);
          return new ArrayBuffer(0); // keep the painted pattern without tripping poll timeout
        }
        if (cmd === 'send_session_input' && args.event.kind === 'mouseMove') moves.push(args.event);
        return invoke(cmd, args);
      };
      for (const mid of TD.viewerState().winIds) TD.mock.simulateFrameReady(mid);
    });
    await p.waitForFunction((n) => parkedMids.size === n, monitors);
    await p.evaluate(() => {
      for (const canvas of TD.$$('.pane canvas.rc')) {
        const image = new ImageData(canvas.width, canvas.height);
        for (let y = 0, at = 0; y < canvas.height; y++) for (let x = 0; x < canvas.width; x++, at += 4)
          image.data.set([x & 255, y & 255, (x >> 8) << 4 | y >> 8, 255], at);
        canvas.getContext('2d').putImageData(image, 0, 0);
      }
      for (const el of TD.$$('#ov, #qa-dock, .toasts')) el.style.setProperty('display', 'none', 'important');
      // The shade over the inactive pane changes its colours, not its position.
      document.styleSheets[0].insertRule('.stage.split .pane::after { display: none !important; }', document.styleSheets[0].cssRules.length);
    });
    for (const scroll of size ? [0] : [0, 0.37, 1]) {
      const shown = await p.evaluate(({ part, fit }) => TD.$$('.pane canvas.rc').map(canvas => {
        for (let el = canvas.parentElement; el && el.id !== 'stage'; el = el.parentElement) {
          el.scrollLeft = (el.scrollWidth - el.clientWidth) * part;
          el.scrollTop = (el.scrollHeight - el.clientHeight) * part;
        }
        const c = canvas.getBoundingClientRect(), v = canvas.closest('.pane').getBoundingClientRect(), w = canvas.width, h = canvas.height;
        const s = Math.min(c.width / w, c.height / h), dx = fit ? (c.width - w * s) / 2 : 0, dy = fit ? (c.height - h * s) / 2 : 0;
        return { w, h, left: Math.max(c.left + dx, v.left), top: Math.max(c.top + dy, v.top), right: Math.min(c.right - dx, v.right), bottom: Math.min(c.bottom - dy, v.bottom) };
      }), { part: scroll, fit: !!size });
      await drawn(p);
      const png = (await p.screenshot()).toString('base64');
      await reader.evaluate(async data => {
        const image = await createImageBitmap(await (await fetch('data:image/png;base64,' + data)).blob());
        const c = new OffscreenCanvas(image.width, image.height).getContext('2d');
        c.drawImage(image, 0, 0);
        window.pixels = c.getImageData(0, 0, image.width, image.height);
      }, png);
      for (const box of shown) {
        const edge = [Math.round(box.left * dpr), Math.round(box.top * dpr), Math.round(box.right * dpr) - 1, Math.round(box.bottom * dpr) - 1];
        for (const part of [0, 0.21, 0.5, 0.77, 0.97, 1]) {
          const x = Math.round(edge[0] + (edge[2] - edge[0]) * part), y = Math.round(edge[1] + (edge[3] - edge[1]) * part);
          const under = await p.evaluate(([cx, cy]) => !!document.elementFromPoint(cx, cy)?.matches('canvas.rc'), [x / dpr, y / dpr]);
          if (!under) continue; // a scroll bar or the monitor label
          const back = part > 0.5 ? -4 : 4;
          await moveTo(p, (x + back) / dpr, (y + back) / dpr);
          await p.evaluate(() => { moves.length = 0; });
          await p.mouse.move(x / dpr, y / dpr);
          if (!await p.waitForFunction(() => moves.length, null, { timeout: 2000 }).catch(() => null)) { wrong.push([dpr, monitors, size || 'actual', scroll, part, 'nothing sent at', x, y, JSON.stringify(box)].join(' ')); continue; }
          const sent = await p.evaluate(() => moves.at(-1));
          // The host's rule, see map_axis in crates/input.
          const hit = [Math.round(Math.fround(sent.normX) * (box.w - 1)), Math.round(Math.fround(sent.normY) * (box.h - 1))];
          const seen = await reader.evaluate(([px, py]) => {
            const at = (py * pixels.width + px) * 4, [r, g, b] = pixels.data.slice(at, at + 3);
            return [r | (b >> 4) << 8, g | (b & 15) << 8];
          }, [x, y]);
          checked += 1;
          const label = [dpr, monitors, size || 'actual', scroll, part, 'at', x, y, 'sent', ...hit, 'painted', ...seen].join(' ');
          if (size === 'small') { // Several remote pixels share one screen pixel, but the outermost ones must be reachable.
            if (part === 0 && (hit[0] || hit[1])) wrong.push(label);
            if (part === 1 && (hit[0] !== box.w - 1 || hit[1] !== box.h - 1)) wrong.push(label);
          } else if (hit[0] !== seen[0] || hit[1] !== seen[1]) wrong.push(label);
        }
      }
    }
    await scaled.close();
  }
  assert.deepEqual(wrong, []);
  assert.ok(checked > 80, 'only ' + checked + ' points were on the canvas');
  console.log('Pointer: ' + checked + ' points click the painted pixel, at 1:1, scrolled, split and at fractional display scales.');
}

// After a reconnect the host's cursor can arrive before the window snapshot that rebuilds the panes. It is not sent again.
async function cursorSurvivesRecovery(browser) {
  const cursors = p => p.evaluate(() => Object.fromEntries(TD.$$('.pane').map(el => {
    const canvas = el.querySelector('canvas.rc');
    return [el.dataset.mon, canvas.classList.contains('host-cursor-baked') ? 'baked' : canvas.dataset.cursor || 'default'];
  })));
  // Reconnects, holds the snapshot, runs `during` and then lets the snapshot through.
  const recover = async (during, { change = null, settled, params = '', want = null, label } = {}) => {
    const p = await open(browser, { monitors: 2, params });
    await p.click('#b-split');
    await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !document.querySelector('.pane.waiting'));
    await p.click('#b-split');
    await reconnecting(p);
    await p.evaluate(change => {
      const invoke = TD.mock.invoke;
      window.held = [];
      window.hold = true;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd !== 'get_session_info') return invoke(cmd, args);
        if (hold && !TD.viewerState().reconnecting) await new Promise(done => held.push(done));
        const info = await invoke(cmd, args);
        return change && info ? { ...info, windowMonitors: change, openMonitorIds: change, activeMonitorId: change[0] } : info;
      };
      if (change) TD.mock.setSessionSilent(null, { monitors: change.map((id, i) => ({ id, name: 'M' + id, width: 1920, height: 1080, originX: i * 1920, originY: 0, dpiScalePercent: 100, isPrimary: !i, isVirtual: false })) });
    }, change);
    await reconnected(p);
    await p.waitForFunction(() => !TD.viewerState().reconnecting && held.length);
    await p.evaluate(during);
    await p.evaluate(() => { hold = false; held.splice(0).forEach(done => done()); });
    await p.waitForFunction(settled || (() => TD.viewerState().canInput));
    if (want) await becomes(() => cursors(p), want, label);
    let seen = await cursors(p);
    if (!want) { await p.waitForTimeout(100); seen = await cursors(p); } // something old would come back in this time
    await p.context().close();
    return seen;
  };
  const send = () => {
    TD.mock.simulateHostCursorState(null, 1, false, 'text');
    TD.mock.simulateHostCursorState(null, 1, false, 'ewResize');
    TD.mock.simulateHostCursorState(null, 2, true, 'default');
  };
  const applied = async (during, want, label, options = {}) => assert.deepEqual(await recover(during, { ...options, want, label }), want, label);
  await applied(send, { 1: 'ewResize', 2: 'baked' }, 'the last cursor of each monitor');
  await applied(send, { 1: 'ewResize', 2: 'baked' }, 'the epoch is known only with the snapshot', { params: '&stateepoch=0' });
  await applied(() => {
    TD.mock.simulateHostCursorState(null, 11, false, 'ewResize');
    TD.mock.simulateHostCursorState(null, 1, false, 'text');
  }, { 11: 'ewResize', 12: 'default' }, 'a monitor that had no pane yet', { change: [11, 12], settled: () => TD.viewerState().winIds[0] === 11 });
  // Nothing old may come back once the picture it belonged to is gone.
  const none = { 1: 'default', 2: 'default' };
  const text = send.toString();
  const after = step => new Function('(' + text + ')(); ' + step);
  assert.deepEqual(await recover(after('TD.mock.simulateDesktop(null, "ready");')), none, 'a newer epoch');
  assert.deepEqual(await recover(after('TD.mock.simulateDesktop(null, "ready");'), { params: '&stateepoch=0' }), none, 'the first epoch comes with a desktop event');
  assert.deepEqual(await recover(after('TD.mock.setSessionSilent(null, { epoch: 9 });')), none, 'a newer epoch in the snapshot');
  assert.deepEqual(await recover(after('TD.mock.simulateHostPrivacy(null, true); TD.mock.simulateHostPrivacy(null, false);')), none, 'a pause');
  assert.deepEqual(await recover(after('TD.mock.setSessionSilent(null, { viewOnly: true });'), { settled: () => TD.$('#stage').classList.contains('view-only') }), none, 'view-only');
  assert.deepEqual(await recover(after('TD.mock.simulateHostCursorState(null, null, false);')), none, 'cleared by the host');
  assert.deepEqual(await recover(after('hold = false; TD.mock.simulateReconnect(null, { okAt: 2, ms: 200 });')), none, 'another reconnect');
  console.log('Host cursor: one that arrives before the recovered panes is applied to them, and an outdated one is not.');
}

// The host tells the pointers of a new window arrangement before the page has made its panes.
async function cursorWaitsForItsPane(browser) {
  const change = async during => {
    const p = await open(browser, { monitors: 2 });
    await p.evaluate(() => {
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        const result = await invoke(cmd, args);
        if (cmd === 'set_window_monitors') await new Promise(done => { window.release = done; });
        return result;
      };
    });
    await p.click('#b-split');
    await p.waitForFunction(() => window.release);
    assert.deepEqual(await p.evaluate(() => TD.viewerState().winIds), [1]);
    await p.evaluate(during);
    await p.evaluate(() => release());
    await p.waitForFunction(() => TD.viewerState().winIds.length === 2);
    const seen = await p.evaluate(() => Object.fromEntries(TD.$$('.pane').map(el => {
      const canvas = el.querySelector('canvas.rc');
      return [el.dataset.mon, canvas.classList.contains('host-cursor-baked') ? 'baked' : canvas.dataset.cursor || 'default'];
    })));
    await p.context().close();
    return seen;
  };
  const send = `TD.mock.simulateHostCursorState(null, null, false);
    TD.mock.simulateHostCursorState(null, 1, false, 'text');
    TD.mock.simulateHostCursorState(null, 2, false, 'text');
    TD.mock.simulateHostCursorState(null, 2, false, 'ewResize');`;
  assert.deepEqual(await change(send), { 1: 'text', 2: 'ewResize' }, 'the last pointer of the old and of the new pane');
  const none = { 1: 'default', 2: 'default' };
  assert.deepEqual(await change('TD.mock.simulateHostPrivacy(null, true);' + send), none, 'sent while sharing is paused');
  assert.deepEqual(await change(send + 'TD.mock.simulateHostPrivacy(null, true);'), none, 'sharing paused afterwards');
  assert.deepEqual(await change(send + 'TD.mock.simulateHostPrivacy(null, true); TD.mock.simulateHostPrivacy(null, false);'), none, 'from before a pause');
  assert.deepEqual(await change(send + 'TD.mock.simulateHostCursorState(null, null, false);'), none, 'cleared by the host');
}

// Opened with its shortcut, the toolbar puts the keyboard on the monitor that is shown.
async function toolbarKeyStartsAtMonitor(browser) {
  const focus = p => p.evaluate(() => document.activeElement.dataset.mid || document.activeElement.id);
  const reopen = async p => {
    await p.keyboard.press('Control+Alt+Home');
    if (await p.locator('#tb').evaluate(el => el.inert)) await p.keyboard.press('Control+Alt+Home');
    return focus(p);
  };
  const p = await open(browser, { monitors: 2 });
  assert.equal(await reopen(p), '1');
  await p.keyboard.press('ArrowRight');
  assert.equal(await focus(p), '2');
  await p.keyboard.press('Enter');
  await p.waitForFunction(() => TD.viewerState().activeMid === 2 && TD.viewerState().canInput);
  assert.equal(await reopen(p), '2');
  await p.click('#b-split');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2 && !document.querySelector('.pane.waiting'));
  await p.click('#b-split');
  assert.equal(await reopen(p), String((await p.evaluate(() => TD.viewerState())).activeMid));
  await p.context().close();
  const single = await open(browser, { monitors: 1 });
  assert.equal(await reopen(single), 'b-perf');
  await single.context().close();
  console.log('Toolbar: its shortcut puts the keyboard on the monitor that is shown.');
}

// Only the current connection may update either the chip or the detached detail.
async function sessionLatency(browser) {
  const p = await open(browser, { monitors: 1 });
  await p.waitForFunction(() => /^\d+ms$/.test(TD.$('#c-ms').textContent));
  await p.click('#b-perf');
  await p.click('.perf-values');
  await p.evaluate(() => {
    window.getMetrics = TD.ipc.getViewerMetrics;
    TD.ipc.getViewerMetrics = async () => { throw new Error('viewer closed'); };
  });
  await p.waitForFunction(() => TD.$('#c-ms').textContent === '—' && TD.$('#perf-rtt').textContent === '—');
  assert.doesNotMatch(await p.getAttribute('#c-dot', 'class'), /\b(ok|vio)\b/);
  await p.evaluate(() => {
    TD.ipc.getViewerMetrics = async (...args) => {
      const values = await getMetrics(...args);
      TD.ipc.getViewerMetrics = async (...next) => ({ ...await getMetrics(...next),
        rttMs: 37, queueP50Us: 800, queueP95Us: 5600 });
      return new Promise(resolve => { window.finishOldRead = () => resolve({ ...values, rttMs: 981, queueP95Us: 99100 }); });
    };
  });
  await p.waitForFunction(() => !!window.finishOldRead);
  await reconnecting(p);
  await reconnected(p);
  await p.waitForFunction(() => !TD.viewerState().reconnecting && TD.$('#c-ms').textContent === '37ms');
  await p.evaluate(() => finishOldRead());
  await drawn(p);
  if (!await p.isVisible('#perf-details')) await p.click('.perf-values');
  assert.equal(await p.innerText('#perf-rtt'), '37 ms');
  assert.equal(await p.innerText('#perf-p50'), '0.8 ms');
  assert.equal(await p.innerText('#perf-p95'), '5.6 ms');
  assert.ok(!await p.evaluate(() => calls.includes('ping_peer')));
  // A held key dismisses only the surface on which it started.
  await ready(p);
  if (!await p.isVisible('#perf-details')) await p.click('.perf-values');
  for (const selector of ['#c-ms', '#c-fps']) {
    const r = await p.locator(selector).boundingBox();
    await p.mouse.move(r.x + r.width / 2, r.y + r.height / 2);
    assert.ok(await p.locator(selector).evaluate(el => {
      const box = el.getBoundingClientRect();
      return !document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2).closest('[data-tip]');
    }));
  }
  await p.keyboard.down('Escape');
  await p.keyboard.down('Escape');
  await p.keyboard.up('Escape');
  assert.equal(await p.isVisible('#perf-details'), false);
  assert.equal(await p.locator('#tb').evaluate(el => el.inert), false);
  await p.keyboard.press('Escape');
  assert.equal(await p.locator('#tb').evaluate(el => el.inert), true);
  await p.context().close();
}

// A list that could not be refreshed stays, but it has to say that it may be out of date.
async function staleTransfersSayRefreshFailed(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) for (const theme of ['dark', 'light']) {
    const p = await open(browser, { monitors: 1, language, theme, height: theme === 'dark' ? 800 : 480 });
    await p.evaluate(() => {
      const list = TD.ipc.listSessionTransfers;
      window.refuse = false;
      TD.ipc.listSessionTransfers = async id => {
        if (refuse) throw new Error('Unavailable');
        return (await list(id)).concat(Array.from({ length: 8 }, (_, i) => ({ sessionId: id, transferId: 'old-' + i, fileName: 'report-' + i + '.txt', direction: 'send', state: 'done', total: 10, sent: 10 })));
      };
    });
    await p.click('#b-file');
    await p.click('#file-refresh');
    await p.waitForFunction(() => TD.$$('#received-list .frow').length >= 8 && !TD.$('#file-refresh').disabled);
    const rows = await p.locator('#received-list .frow').count();
    const note = p.locator('#received-empty');
    assert.equal(await note.isVisible(), false);
    await p.evaluate(() => { refuse = true; });
    await p.click('#file-refresh');
    await note.locator('button').waitFor();
    assert.ok((await note.innerText()).includes(await p.evaluate(() => TD.t('전송 기록을 불러오지 못했습니다'))), language);
    assert.equal(await p.locator('#received-list .frow').count(), rows, 'the known rows stay');
    await geometry(p);
    await shot(p, 'files-stale-' + language + '-' + theme);
    // Keyboard focus stays on the retry while it fails, and goes to the tab once it is gone.
    await note.locator('button').focus();
    await p.keyboard.press('Enter');
    await p.waitForFunction(() => !TD.$('#file-refresh').disabled);
    assert.equal(await note.locator('button').evaluate(el => el === document.activeElement), true);
    await p.evaluate(() => { refuse = false; });
    await p.keyboard.press('Enter');
    await note.waitFor({ state: 'hidden' });
    assert.equal(await p.locator('#received-list .frow').count(), rows);
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), []);
    await p.context().close();
  }
  console.log('File list: a failed refresh is shown next to the rows it could not update.');
}

/* A disconnect that is never answered: the window can be closed, and nobody claims that the connection has ended. */
async function disconnectNeverAnswers(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) for (const way of ['button', 'toast', 'late']) {
    if (way !== 'toast' && language !== 'ko') continue;
    const p = await open(browser, { monitors: 1, language });
    await p.evaluate(() => {
      window.closes = 0;
      window.close = () => { closes++; };
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'close_viewer_window') return new Promise(() => {}); // the same backend does not answer this either
        if (cmd !== 'disconnect_session') return invoke(cmd, args);
        await new Promise(resolve => { window.answer = resolve; });
        throw 'State unavailable';
      };
    });
    await p.click('#b-disc');
    const note = p.locator('.toast.warn', { hasText: await p.evaluate(() => TD.t('연결 끊기가 끝나지 않았습니다 · 창을 닫아도 연결이 남아 있을 수 있으니 PC 목록에서 확인하세요')) });
    await note.waitFor({ timeout: 9000 });
    assert.deepEqual(await p.evaluate(() => [TD.viewerState().ended, closes, TD.i18n.missing]), [false, 0, []], language);
    if (language === 'en') await shot(p, 'disconnect-late');
    if (way === 'late') {
      // The answer comes after all: the connection stays and can be used and ended as before.
      await p.evaluate(() => answer());
      await note.waitFor({ state: 'detached' });
      await p.locator('.toast.err').waitFor();
      assert.deepEqual(await p.evaluate(() => [TD.viewerState().ended, TD.viewerState().canInput, closes]), [false, true, 0]);
    } else {
      if (way === 'button') await p.click('#b-disc'); else await note.getByRole('button').first().click();
      await p.waitForFunction(() => closes > 0, null, { timeout: 5000 });
      assert.equal(await p.evaluate(() => TD.viewerState().ended), false);
    }
    await p.context().close();
  }
  console.log('Disconnect: without an answer the window can be closed, and it does not say that the connection has ended.');
}

/* Whatever ends the wait for the answer also ends its notice, and nothing says that the connection is back meanwhile. */
async function disconnectWaitEnds(browser) {
  for (const way of ['lost', 'closing', 'unclosed', 'reload key', 'restored', 'keys', 'stuck']) {
    const p = await open(browser, { monitors: 1, language: 'ko' });
    if (way === 'reload key') {
      await p.evaluate(async () => {
        const { peerId } = await TD.ipc.invoke('get_session_info', { sessionId: new URLSearchParams(location.search).get('sessionId') });
        const now = await TD.ipc.getQuickActions(peerId);
        await TD.ipc.saveQuickActions(peerId, { ...now, viewerShortcuts: { ...now.viewerShortcuts, disconnect: 'F5' } }, now);
      });
      await p.reload();
      await ready(p);
      assert.equal(await p.getAttribute('#b-disc', 'aria-keyshortcuts'), 'F5');
    }
    await p.evaluate(way => {
      window.closes = 0;
      window.close = () => { closes++; };
      window.toasts = [];
      const toast = TD.toast;
      TD.toast = (text, ...rest) => { toasts.push(text); return toast(text, ...rest); };
      window.prevented = [];
      window.addEventListener('keydown', e => prevented.push([e.key, e.defaultPrevented]));
      const invoke = TD.mock.invoke;
      TD.mock.invoke = async (cmd, args) => {
        if (cmd === 'close_viewer_window') return new Promise(() => {});
        if (way === 'stuck' && cmd === 'send_session_input') return new Promise(() => {});
        if (cmd !== 'disconnect_session') return invoke(cmd, args);
        await new Promise(resolve => { window.answer = resolve; });
        throw 'State unavailable';
      };
    }, way);
    await p.click('#b-disc');
    await p.waitForFunction(() => window.answer, null, { timeout: 4000 });
    const note = p.locator('.toast.warn', { hasText: '연결 끊기가 끝나지 않았습니다' });
    const state = () => p.evaluate(() => { const s = TD.viewerState(); return [s.ended, s.canInput]; });
    if (way === 'lost') {
      await note.waitFor({ timeout: 9000 });
      await p.evaluate(() => TD.mock.simulateReconnect(null, { okAt: 1, reason: 'other' }));
      await p.waitForFunction(() => TD.viewerState().ended);
      await note.waitFor({ state: 'detached', timeout: 3000 });
      assert.equal(await p.locator('#card-title').innerText(), '연결을 끊었습니다');
      // The window is still there: its card can be used with the keyboard.
      await p.evaluate(() => document.activeElement.blur());
      await p.keyboard.press('Tab');
      assert.notEqual(await p.evaluate(() => document.activeElement.tagName), 'BODY');
    } else if (way === 'closing') {
      await note.waitFor({ timeout: 9000 });
      await note.getByRole('button').first().click();
      await note.waitFor({ state: 'detached', timeout: 1500 });
      await p.evaluate(() => answer());
      await p.waitForFunction(() => closes > 0, null, { timeout: 5000 });
      assert.deepEqual(await state(), [false, false]);
      assert.deepEqual(await p.evaluate(() => toasts.filter(text => text.startsWith('연결을 끊지 못했습니다'))), []);
      // A window that did not close can be closed again.
      await p.evaluate(() => { closes = 0; });
      await p.click('#b-disc');
      await p.waitForFunction(() => closes > 0, null, { timeout: 5000 });
    } else if (way === 'unclosed') {
      await note.waitFor({ timeout: 9000 });
      await note.getByRole('button').first().click();
      await p.waitForFunction(() => closes > 0, null, { timeout: 5000 });
      // The window is still there and the answer has not come: the keyboard reaches its button.
      await p.focus('#b-disc');
      await p.keyboard.press('Shift+Tab');
      assert.notEqual(await p.evaluate(() => document.activeElement.id), 'b-disc');
    } else if (way === 'reload key') {
      await p.keyboard.press('F5');
      await note.waitFor({ timeout: 9000 });
      assert.equal(await p.evaluate(() => closes), 0);
      await p.keyboard.press('F5');
      await p.waitForFunction(() => closes > 0, null, { timeout: 5000 });
      assert.deepEqual(await p.evaluate(() => prevented.filter(([key, off]) => !off && key === 'F5')), []);
    } else if (way === 'restored') {
      await reconnecting(p);
      await reconnected(p);
      await p.waitForFunction(() => !TD.viewerState().reconnecting);
      assert.equal((await p.evaluate(() => toasts)).includes('연결이 복구되었습니다'), false);
    } else if (way === 'keys') {
      const focused = () => p.evaluate(() => document.activeElement.id);
      assert.equal(await focused(), 'b-disc');
      for (const key of ['Tab', 'Shift+Tab', 'F5', 'Control+r', 'Control+Shift+r', 'Control+p']) await p.keyboard.press(key);
      await p.keyboard.press('Control+Alt+Home');
      assert.equal(await focused(), 'b-disc');
      assert.deepEqual(await p.evaluate(() => prevented.filter(([key, off]) => !off && /^(Tab|F5|r|p)$/i.test(key))), []);
      // Once the notice is there, Tab may lead to its button.
      await note.waitFor({ timeout: 9000 });
      await p.keyboard.press('Tab');
      assert.notEqual(await focused(), 'b-disc');
    }
    await p.context().close();
  }
  console.log('Disconnect: its notice ends with the wait, a late failure does not reopen a closing window, and no key or stuck input gets in the way.');
}

// Another window changes the same setting while this one waits for its answer: the newer value stays on show.
async function lateAnswersKeepNewerPrefs(browser) {
  const path = { cmd: 'set_auto_copy_sent_file_path', panel: '#b-clip', button: '#clip-file-path', args: on => ({ enabled: on }) };
  const snap = { cmd: 'set_magnetic_snap', button: '#b-snap', args: on => ({ enabled: on }) };
  const tool = { cmd: 'update_viewer_toolbar', panel: '#b-custom', button: eye('quality'), args: on => ({ hiddenToolbarItems: on ? [] : ['quality', 'help'] }) };
  for (const { cmd, panel, button, args } of [path, snap, tool]) for (const lost of [false, true]) {
    const p = await open(browser, { prefs: { hiddenToolbarItems: [] } }), label = cmd + (lost ? ' lost' : '');
    const shown = () => p.evaluate(() => [TD.viewerState().clipFilePath, TD.$('#b-snap').getAttribute('aria-pressed') === 'true', TD.$('#b-q').hidden === false]);
    const n = [path.cmd, snap.cmd, tool.cmd].indexOf(cmd);
    if (panel) await p.click(panel);
    await p.evaluate(([cmd, lost]) => {
      window.told = [];
      window.real = TD.mock.invoke;
      TD.mock.listen('tailnet://ui-preferences-changed', x => told.push(x));
      TD.mock.invoke = async (name, args) => {
        if (name !== cmd) return real(name, args);
        const reply = lost ? null : await real(name, args);
        await new Promise(resolve => { window.release = resolve; });
        if (lost) throw 'pipe busy';
        return reply;
      };
    }, [cmd, lost]);
    const before = (await shown())[n];
    // Lost: the other window makes the change that failed here. Otherwise it takes back the one that worked.
    await p.click(button);
    await p.waitForFunction(() => window.release);
    assert.equal((await shown())[n], !before, label);
    const newer = lost ? !before : before;
    await p.evaluate(([cmd, args]) => real(cmd, args), [cmd, args(newer)]);
    await p.evaluate(() => release());
    if (lost) await p.locator('.toasts .toast.err').waitFor();
    await p.waitForFunction(() => !document.querySelector('#clip-file-path[aria-busy], #b-snap[aria-busy]'));
    await p.waitForTimeout(50);
    assert.equal((await shown())[n], newer, label);
    // An event that was overtaken by a newer one changes nothing.
    await p.evaluate(([cmd, args]) => real(cmd, args), [cmd, args(!newer)]);
    assert.equal((await shown())[n], !newer, label);
    await p.evaluate(() => TD.mock.emit('tailnet://ui-preferences-changed', told.at(-2)));
    assert.equal((await shown())[n], !newer, label + ': an old event');
    await p.context().close();
  }
}

// The answers for the toolbar click and the magnifier count as news too: an event from before them changes nothing.
async function answersAreNews(browser) {
  const p = await open(browser);
  const shown = () => p.evaluate(() => { const { clickOnly, loupe } = TD.viewerState(); return [clickOnly, loupe.prefs.zoom]; });
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.answers = [];
    window.lose = false;
    TD.mock.invoke = async (cmd, args) => {
      if (!['set_toolbar_click_only', 'update_ui_preferences'].includes(cmd)) return invoke(cmd, args);
      if (lose) { await new Promise(resolve => { window.giveUp = resolve; }); throw 'pipe busy'; }
      // Other windows changed something as well. The answer is here before the news of that.
      const reply = await invoke(cmd, args);
      answers.push({ ...reply, revision: reply.revision + 1000 * (answers.length + 1) });
      return answers.at(-1);
    };
    window.late = changes => TD.mock.emit('tailnet://ui-preferences-changed', { ...answers.at(-1), revision: answers.at(-1).revision - 1, ...changes });
  });
  await p.click('#b-custom');
  assert.equal((await shown())[0], true);
  await p.click('#custom-click-only');
  await p.waitForFunction(() => answers.length === 1 && !TD.viewerState().clickOnly);
  await p.evaluate(() => late({ toolbarClickOnly: true }));
  assert.equal((await shown())[0], false);
  await p.keyboard.press('Escape');

  await p.mouse.move(500, 400);
  await p.keyboard.down('Alt');
  await p.waitForFunction(() => TD.viewerState().loupe.active);
  const [, zoom] = await shown();
  await p.mouse.wheel(0, -120);
  await p.waitForFunction(() => answers.length === 2);
  await p.keyboard.up('Alt');
  const chosen = (await shown())[1];
  assert.notEqual(chosen, zoom);
  await p.waitForTimeout(50);
  await p.evaluate(zoom => late({ loupeZoom: zoom }), zoom);
  assert.equal((await shown())[1], chosen);

  // The change fails, and a reading in the meantime found another value: that one is shown.
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    window.lose = true;
    TD.mock.invoke = async (cmd, args) => {
      if (cmd !== 'get_ui_preferences') return invoke(cmd, args);
      window.reads = (window.reads || 0) + 1;
      return { ...answers.at(-1), revision: answers.at(-1).revision + 1, toolbarClickOnly: true };
    };
  });
  await p.click('#b-custom');
  await p.click('#custom-click-only');
  await p.waitForFunction(() => window.giveUp);
  await p.evaluate(() => {
    const now = performance.now();
    performance.now = () => now + 20000; // the viewer reads them at most every 15 seconds
    window.dispatchEvent(new Event('focus'));
    delete performance.now;
  });
  await p.waitForFunction(() => window.reads);
  await p.waitForTimeout(50);
  await p.evaluate(() => giveUp());
  await p.locator('.toasts .toast.err').waitFor();
  assert.equal((await shown())[0], true);
  assert.equal(await p.locator('#custom-click-only').getAttribute('aria-checked'), 'true');
  await p.context().close();
}

async function findViewerTools(browser) {
  const p = await open(browser, { monitors: 2, prefs: { hiddenToolbarItems: ['quality', 'file', 'fileList'] } });
  await p.click('#b-custom');
  await p.click('.cp-find');
  const query = p.locator('#qpal input[type="search"]');
  await query.fill('화질');
  const local = id => p.locator('#qpal [data-viewer-command="' + id + '"]');
  assert.ok(await local('quality').isVisible());
  await query.press('Enter');
  await p.waitForSelector('#pop:not([hidden])');
  assert.ok(await p.isHidden('#b-q'));
  await p.keyboard.press('Escape');
  await p.click('#b-collapse');
  await p.keyboard.press('Control+Alt+Space');
  await query.fill('배율');
  await query.press('Enter');
  assert.equal(await p.getAttribute('#b-scale', 'aria-pressed'), 'true');
  assert.equal(await p.locator('#tb').evaluate(el => el.inert), true);
  assert.ok(await p.locator('canvas.rc').first().evaluate(el => el === document.activeElement));
  await p.keyboard.press('Control+Alt+Space');
  await query.fill('파일 관리');
  await query.press('Enter');
  await p.waitForSelector('#fcard:not([hidden])');
  assert.ok(await p.isHidden('#b-file'));
  assert.deepEqual(await p.evaluate(() => calls.filter(x => ['send_session_input', 'send_file_to_peer',
    'pick_and_send_files', 'run_quick_action', 'send_session_control'].includes(x))), []);
  await p.click('#bd-hide');
  await ready(p);
  await p.click('#b-split');
  await p.waitForSelector('#split-pop');
  await p.waitForFunction(() => TD.viewerState().winIds.length === 2);
  await p.keyboard.press('Escape');
  await p.keyboard.press('Control+Alt+Space');
  await query.fill('모니터 바');
  await local('monitorBar').click();
  await p.waitForSelector('.ptag-toggle[aria-expanded="false"]', { state: 'attached' });
  await p.keyboard.press('Control+Alt+Space');
  await query.fill('모니터 바');
  await local('monitorBar').click();
  await p.waitForSelector('.ptag-toggle', { state: 'detached' });
  assert.equal(await p.locator('.ptag-more:visible').count(), 2);
  await p.keyboard.press('Control+Alt+Space');
  await query.fill('화질');
  await reconnecting(p);
  await query.waitFor({ state: 'detached' });
  await p.keyboard.press('Control+Alt+Space');
  assert.equal(await p.locator('#qpal').count(), 0);
  await reconnected(p);
  await p.waitForFunction(() => !TD.viewerState().reconnecting && TD.viewerState().canInput);
  await p.keyboard.press('Control+Alt+Space');
  await query.fill('배율');
  await p.evaluate(() => TD.ipc.disconnectSession(TD.params().get('sessionId')));
  await p.waitForFunction(() => TD.viewerState().ended);
  await query.waitFor({ state: 'detached' });
  await p.context().close();

  const single = await open(browser, { monitors: 1 });
  await single.click('#b-custom');
  await single.click('#custom-click-only');
  await single.waitForFunction(() => !TD.viewerState().clickOnly);
  await single.click('.cp-find');
  await single.fill('#qpal input', '창 옮기기');
  assert.equal(await single.locator('#qpal [data-viewer-command=move]').count(), 0);
  await single.mouse.move(230, 270);
  await single.keyboard.press('Escape');
  await single.waitForSelector('#tb[inert]', { state: 'attached' });
  await single.context().close();
}

async function foldedTransfer(browser) {
  const p = await open(browser, { monitors: 1, prefs: { hiddenToolbarItems: ['file', 'fileList'] } });
  assert.ok(await p.isHidden('#b-file'));
  const update = (id, state, sent, total, extra) => p.evaluate(({ id, state, sent, total, extra }) => {
    TD.mock.emit('tailnet://file-progress', { sessionId: TD.params().get('sessionId'), transferId: id,
      direction: 'send', fileName: 'private.txt', state, bytesSent: sent, totalBytes: total, ...extra });
  }, { id, state, sent, total, extra });
  const indicator = p.locator('#folded-transfer');
  const grip = () => p.locator('#handle').evaluate(handle => ({
    label: handle.ariaLabel, text: handle.innerText, expanded: handle.ariaExpanded,
  }));
  const checkHistory = async (direction, summary) => {
    await p.keyboard.press('Control+Alt+Home');
    await p.click('#b-clip');
    assert.equal(await p.innerText('#clpop .pp-last-k'), direction);
    assert.match(await p.innerText('#clpop .pp-last'), summary);
    await p.keyboard.press('Escape');
    await p.click('#b-collapse');
    await p.mouse.move(135, 350);
  };
  const expectTransfer = async (count, percent) => {
    await indicator.waitFor({ state: 'visible' });
    await drawn(p);
    const info = await p.locator('#handle').evaluate(handle => {
      const el = handle.querySelector('#folded-transfer'), r = el.getBoundingClientRect();
      return [el.dataset.count, el.dataset.percent, handle.ariaLabel, el.textContent, r.left >= 0 && r.top >= 0 &&
        r.right <= innerWidth && r.bottom <= innerHeight && handle.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2))];
    });
    assert.deepEqual(info.slice(0, 2), [String(count), percent]);
    assert.match(info[2], /Ctrl\+Alt\+Home/);
    if (percent) assert.ok(info[2].endsWith(percent + '%'));
    else assert.doesNotMatch(info[2], /%/);
    assert.ok(info[3].includes(percent ? percent + '%' : '…'));
    assert.ok(info[4]);
    assert.ok(!info.join(' ').includes('private.txt'));
  };
  await p.click('#b-collapse');
  await p.mouse.move(135, 350);
  const folded = await grip();
  await p.evaluate(() => {
    TD.mock.simulateClipboard('send', 'image', 'foreign', 9);
    TD.mock.simulateClipboard('receive', 'text', null, 3);
    TD.mock.simulateClipboard('send', 'text', null, 2);
  });
  assert.deepEqual(await grip(), folded, 'receiving text must not announce a copy on the folded toolbar');
  await checkHistory('받음', /보고서/);
  await p.evaluate(() => TD.mock.simulateClipboard('send', 'image', null, 4));
  assert.deepEqual(await grip(), folded, 'sending an image must not announce a copy on the folded toolbar');
  await checkHistory('보냄', /1280×720/);
  await update('another', 'transferring', 20, 30, { sessionId: 'foreign' });
  await update('hosting', 'transferring', 20, 30, { isHost: true });
  assert.ok(await indicator.isHidden());
  await update('one', 'hashing', 20, 100);
  await expectTransfer(1, '');
  await p.evaluate(() => TD.mock.simulateClipboard('receive'));
  await expectTransfer(1, '');
  await update('one', 'transferring', 50, 100);
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
  await p.waitForFunction(() => TD.viewerState().display === 'desktopHeld');
  assert.ok(await indicator.isHidden());
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  await p.waitForFunction(() => TD.viewerState().canInput);
  await update('one', 'transferring', 50, 100);
  await update('two', 'transferring', 30, 300, { direction: 'receive' });
  await expectTransfer(2, '20');
  await update('one', 'transferring', 10, 100);
  await expectTransfer(2, '20');
  await p.click('#handle');
  assert.ok(await indicator.isHidden());
  await update('one', 'cancelled', 50, 100);
  await p.click('#b-collapse');
  await expectTransfer(1, '10');
  await update('two', 'transferring', 300, 300, { direction: 'receive' });
  await expectTransfer(1, '99');
  await update('two', 'done', 300, 300, { direction: 'receive' });
  await indicator.waitFor({ state: 'hidden' });
  await update('three', 'selecting', 0, 0, { direction: 'receive' });
  await expectTransfer(1, '');
  await reconnecting(p);
  assert.ok(await indicator.isHidden());
  const offline = await grip();
  await p.evaluate(() => TD.mock.simulateClipboard('receive'));
  assert.deepEqual(await grip(), offline);
  await reconnected(p);
  await p.waitForFunction(() => !TD.viewerState().reconnecting && TD.viewerState().canInput);
  // The active record was no longer in the native snapshot after the reconnect.
  await indicator.waitFor({ state: 'hidden' });
  await update('four', 'transferring', 30, 100);
  await expectTransfer(1, '30');
  await p.evaluate(() => TD.ipc.disconnectSession(TD.params().get('sessionId')));
  await p.waitForFunction(() => TD.viewerState().ended);
  assert.ok(await indicator.isHidden());
  await p.context().close();

  const repair = await open(browser, { monitors: 1 });
  await repair.evaluate(() => {
    const payload = { sessionId: TD.params().get('sessionId'), transferId: 'send', direction: 'send',
      fileName: 'finished.txt', state: 'transferring', totalBytes: 100 };
    TD.mock.emit('tailnet://file-progress', { ...payload, bytesSent: 5 });
    TD.ipc.listSessionTransfers = () => new Promise(resolve => {
      window.replyToList = () => {
        TD.mock.emit('tailnet://file-progress', { ...payload, bytesSent: 95 });
        TD.mock.emit('tailnet://file-progress', { ...payload, transferId: 'another', bytesSent: 40 });
        resolve([{ ...payload, state: 'done', bytesSent: 100 }]);
      };
    });
  });
  await repair.click('#b-file');
  await repair.waitForFunction(() => !!window.replyToList);
  await repair.evaluate(() => replyToList());
  await repair.waitForSelector('[data-tid="send"] .file-remote-reveal');
  await repair.click('#bd-hide');
  await repair.click('#b-collapse');
  await repair.waitForSelector('#folded-transfer[data-count="1"][data-percent="40"]');
  await repair.context().close();
}

async function peerEdgeSnap(browser) {
  const p = await open(browser, { width: 720, height: 480, monitors: 4 });
  const toggle = '#cpop #custom-edge-snap[role=switch]';
  async function settings(page) {
    await ready(page);
    await page.click('#b-custom');
    await page.waitForSelector('#cpop');
  }
  async function closeSettings(page) {
    await page.keyboard.press('Escape');
    await page.waitForSelector('#cpop', { state: 'hidden' });
  }
  const leftDown = { kind: 'mouseButton', button: 'left', pressed: true };
  const leftUp = { kind: 'mouseButton', button: 'left', pressed: false };
  async function recordInput(page) {
    await page.evaluate(() => {
      window.inputLog = [];
      const invoke = TD.mock.invoke;
      TD.mock.invoke = (cmd, args) => {
        if (cmd === 'send_session_input') inputLog.push(args.event);
        return invoke(cmd, args);
      };
    });
  }
  async function clickAndCheck(page, enabled) {
    await page.evaluate(() => { inputLog.length = 0; });
    await page.locator('canvas.rc').click();
    await until(page, () => inputLog.some(e => e.kind === 'mouseButton' && !e.pressed));
    assert.deepEqual(await page.evaluate(() => inputLog.filter(e => e.kind === 'mouseButton')),
      [enabled ? { ...leftDown, suppressEdgeSnap: true } : leftDown, leftUp]);
  }
  await recordInput(p);
  await clickAndCheck(p, false);
  await ready(p);
  await geometry(p);
  assert.equal(await p.locator('#tb').evaluate(el => el.offsetHeight), 40);
  assert.equal(await p.getByRole('toolbar').getByRole('button', { name: /창 맞춤/ }).count(), 0);
  const other = await p.context().newPage();
  async function sessionForPeer(params = '') {
    await other.goto(origin + '/viewer.html?mock=1&lang=ko&monitorId=1&monitors=1&sessionId=sess-snap-' + ++session + params);
    await ready(other);
    await recordInput(other);
  }
  await sessionForPeer();
  await settings(other);
  await settings(p);
  assert.equal(await p.getAttribute(toggle, 'aria-checked'), 'false');
  await p.getByRole('switch', { name: '창 맞춤 방지' }).click();
  await p.waitForSelector(toggle + '[aria-checked=true]');
  await other.waitForSelector(toggle + '[aria-checked=true]');
  await shot(p, 'peer-edge-snap');
  await closeSettings(other);
  await clickAndCheck(other, true);
  // Left pressed while right is held arrives as a button-mask change, not a pointerdown.
  await other.evaluate(() => { inputLog.length = 0; });
  await other.mouse.down({ button: 'right' });
  await other.mouse.down();
  await other.mouse.up();
  await other.mouse.up({ button: 'right' });
  await other.mouse.wheel(0, 120);
  await other.keyboard.press('a');
  await until(other, () => inputLog.some(e => e.kind === 'mouseWheel') && inputLog.some(e => e.kind === 'key' && !e.pressed));
  const events = await other.evaluate(() => inputLog);
  assert.deepEqual(events.filter(e => e.kind === 'mouseButton'), [
    { kind: 'mouseButton', button: 'right', pressed: true }, { ...leftDown, suppressEdgeSnap: true }, leftUp,
    { kind: 'mouseButton', button: 'right', pressed: false },
  ]);
  assert.deepEqual(events.filter(e => 'suppressEdgeSnap' in e), [{ ...leftDown, suppressEdgeSnap: true }]);

  await sessionForPeer('&peer=rP5m2DCNTRL');
  await clickAndCheck(other, false);
  await sessionForPeer('&edgeSnap=0');
  await settings(other);
  assert.equal(await other.isVisible(toggle), false);
  await closeSettings(other);
  await clickAndCheck(other, false);

  await sessionForPeer();
  await clickAndCheck(other, true);
  await other.evaluate(() => TD.mock.simulateDesktop(null, 'ready', { desktop: 'winlogon' }));
  await ready(other);
  await clickAndCheck(other, false);
  await settings(other);
  assert.equal(await other.getAttribute(toggle, 'aria-checked'), 'true');
  await other.locator(toggle).press('Space');
  await p.waitForSelector(toggle + '[aria-checked=false]');
  await closeSettings(p);
  await clickAndCheck(p, false);
  await p.context().close();
}

async function peerQualityChoices(browser) {
  const p = await open(browser, { monitors: 1 });
  const peer = await p.evaluate(async () => (await TD.ipc.getSessionInfo(TD.params().get('sessionId'), 1)).peerId);
  const saved = () => p.evaluate(id => TD.peerSetting('td.peerQuality', id), peer);
  const option = profile => p.locator('#pop-opts [data-v="' + profile + '"]');
  const remember = p.locator('#remember-peer-quality[role=switch]');
  await p.click('#b-q');
  assert.equal(await remember.getAttribute('aria-checked'), 'false');
  await option('sharpText').click();
  await p.waitForSelector('#pop-opts [data-v=sharpText][aria-checked=true]');
  assert.equal(await saved(), undefined);
  await remember.click();
  assert.equal(await saved(), 'sharpText');
  await option('lowBandwidth').click();
  await until(p, id => TD.peerSetting('td.peerQuality', id) === 'lowBandwidth', peer);
  await p.evaluate(() => {
    const invoke = TD.mock.invoke;
    TD.mock.invoke = (cmd, args) => {
      if (cmd === 'send_session_control' && args.command.kind === 'setQuality') {
        if (args.command.profile === 'balanced') return Promise.reject('No monitor');
        return new Promise(resolve => { window.finishQuality = () => resolve(invoke(cmd, args)); });
      }
      return invoke(cmd, args);
    };
  });
  await option('balanced').click();
  await p.waitForSelector('.toast.err');
  assert.equal(await saved(), 'lowBandwidth');
  await option('auto').click();
  await p.waitForFunction(() => !!window.finishQuality);
  await remember.click();
  await p.evaluate(() => finishQuality());
  await p.waitForSelector('#pop-opts [data-v=auto][aria-checked=true]');
  assert.equal(await saved(), undefined);
  assert.equal(await remember.getAttribute('aria-checked'), 'false');
  // Opting in after a choice but before its reply must follow the applied profile.
  await p.evaluate(() => { delete window.finishQuality; });
  await option('sharpText').click();
  await p.waitForFunction(() => !!window.finishQuality);
  await remember.click();
  await p.evaluate(() => finishQuality());
  await until(p, id => TD.peerSetting('td.peerQuality', id) === 'sharpText', peer);

  // Another window can submit the next change before the first IPC has finished.
  const sibling = await p.context().newPage();
  await sibling.goto(p.url());
  await ready(sibling);
  await sibling.click('#b-q');
  await sibling.waitForSelector('#remember-peer-quality[aria-checked=true]');
  await p.evaluate(() => { delete window.finishQuality; });
  await option('lowBandwidth').click();
  await p.waitForFunction(() => !!window.finishQuality);
  await sibling.click('#pop-opts [data-v=balanced]');
  await p.evaluate(() => finishQuality());
  await until(sibling, id => TD.peerSetting('td.peerQuality', id) === 'balanced', peer);
  await sibling.waitForSelector('#pop-opts [data-v=balanced][aria-checked=true]');
  assert.equal(await saved(), 'balanced');
  // The previous window's session notification can arrive after the next
  // lock holder sends its command but before that command's ACK.
  await sibling.evaluate(() => {
    const send = TD.ipc.sendSessionControl;
    TD.ipc.sendSessionControl = async (id, command) => {
      const result = await send(id, command);
      if (command.kind === 'setQuality') {
        TD.mock.emit('tailnet://session-state', { sessionId: id, state: 'connected', quality: 'sharpText', targetFps: 30 });
      }
      return result;
    };
  });
  await sibling.click('#pop-opts [data-v=auto]');
  await until(sibling, id => TD.peerSetting('td.peerQuality', id) === 'auto', peer);
  await sibling.waitForSelector('#pop-opts [data-v=auto][aria-checked=true]');
  await sibling.click('#remember-peer-quality');
  await p.waitForSelector('#remember-peer-quality[aria-checked=false]');
  await sibling.close();
  await p.evaluate(() => {
    const setItem = Storage.prototype.setItem;
    Storage.prototype.setItem = function(key, value) {
      if (key === 'td.peerQuality') throw new DOMException('Full', 'QuotaExceededError');
      return setItem.call(this, key, value);
    };
  });
  await remember.click();
  await p.locator('.toast.err').filter({ hasText: '화질 설정' }).waitFor();
  assert.equal(await saved(), undefined);
  assert.equal(await remember.getAttribute('aria-checked'), 'false');
  await p.context().close();
}

async function manualClipboardRerender(browser) {
  const p = await open(browser, { monitors: 1, prefs: { clipboardAutoSync: false } });
  await p.evaluate(() => {
    window.requests = [];
    for (const cmd of ['clipboardPull', 'clipboardPush']) {
      TD.ipc[cmd] = () => new Promise((resolve, reject) => requests.push({ cmd, resolve, reject }));
    }
  });
  await p.click('#b-clip');
  await p.click('#clip-pull');
  await p.evaluate(() => TD.mock.simulateClipboard('receive', 'image'));
  await p.waitForSelector('#clpop .pp-last-k');
  assert.ok(await p.isVisible('#clip-pull:disabled[aria-busy=true]'));
  assert.ok(await p.isEnabled('#clip-files'));
  await p.click('#clip-sync');
  await p.waitForSelector('#clip-sync[aria-checked=true]:enabled');
  await p.click('#clip-push');
  // A new display layout is still the same connection.
  await p.evaluate(async () => {
    const sessionId = TD.params().get('sessionId');
    const epoch = (await TD.ipc.getSessionInfo(sessionId, 1)).epoch + 1;
    TD.mock.setSessionSilent(sessionId, { epoch });
    TD.mock.emit('tailnet://desktop-state', { sessionId, desktop: 'default', displayState: 'ready', controllable: true, epoch });
  });
  await p.keyboard.press('Escape');
  await p.click('#b-clip');
  for (const id of ['#clip-pull', '#clip-push']) {
    assert.ok(await p.isVisible(id + ':disabled[aria-busy=true]'));
    await p.locator(id).click({ force: true });
  }
  assert.deepEqual(await p.evaluate(() => requests.map(r => r.cmd)), ['clipboardPull', 'clipboardPush']);
  await p.evaluate(() => requests[1].resolve(true));
  await p.waitForSelector('#clip-push:enabled[aria-busy=false]');
  assert.ok(await p.isDisabled('#clip-pull'));
  await p.evaluate(() => requests[0].reject('[td:clipboard.empty] Nothing available to share'));
  await p.waitForSelector('#clip-pull:enabled[aria-busy=false]');

  await p.evaluate(() => TD.ipc.sendSessionControl(TD.params().get('sessionId'), { kind: 'setViewOnly', viewOnly: true }));
  await p.waitForSelector('#clip-push:disabled');
  await p.waitForSelector('#clip-pull:disabled');
  assert.ok(await p.isDisabled('#clip-push'));
  assert.ok(await p.isDisabled('#clip-pull'));
  await p.evaluate(() => TD.ipc.sendSessionControl(TD.params().get('sessionId'), { kind: 'setViewOnly', viewOnly: false }));
  await p.waitForSelector('#clip-push:enabled');
  await p.waitForSelector('#clip-pull:enabled');
  await p.click('#clip-pull');
  assert.equal(await p.evaluate(() => requests[2].cmd), 'clipboardPull');
  await p.evaluate(() => requests[2].resolve(true));
  await p.waitForSelector('#clip-pull:enabled');
  await p.context().close();
}

async function manualClipboardReconnect(browser) {
  const p = await open(browser, { monitors: 1 });
  await p.evaluate(() => {
    window.pulls = [];
    TD.ipc.clipboardPull = () => new Promise(resolve => pulls.push(resolve));
    TD.ipc.clipboardPush = () => new Promise(resolve => { window.finishPush = resolve; });
  });
  await p.click('#b-clip');
  await p.click('#clip-pull');
  await reconnecting(p);
  await reconnected(p);
  await ready(p);
  await p.click('#b-clip');
  await p.click('#clip-pull');
  const success = p.locator('.toast', { hasText: '원격 클립보드를 가져왔습니다' });
  await p.evaluate(() => pulls[0](true));
  assert.equal(await success.count(), 0, 'The old connection cannot announce success');
  assert.ok(await p.isVisible('#clip-pull:disabled[aria-busy=true]'));
  await p.evaluate(() => pulls[1](true));
  await success.waitFor();
  await p.waitForSelector('#clip-pull:enabled[aria-busy=false]');
  await p.click('#clip-push');
  await p.evaluate(() => TD.ipc.disconnectSession(TD.params().get('sessionId')));
  await p.waitForFunction(() => TD.viewerState().ended);
  await p.evaluate(() => finishPush(true));
  assert.equal(await p.locator('.toast', { hasText: '내 클립보드를 보냈습니다' }).count(), 0, 'No completion toast after disconnect');
  await p.context().close();
}

async function copiedFiles(browser) {
  const p = await open(browser, { monitors: 1, prefs: { clipboardAutoSync: false } });
  const names = ['자료 & 요금표.pdf', 'notes.zip'];
  const copy = batch => p.evaluate(files => TD.mock.simulateCopiedFiles(files), batch);
  const grants = () => p.evaluate(() => calls.filter(c => c.endsWith('_copied_files')));
  const review = async () => {
    if (!await p.isVisible('#clpop')) await p.click('#b-clip');
    await p.click('#clip-files');
    await p.waitForSelector('#clip-files-review');
    assert.equal(await p.evaluate(() => document.activeElement.id), 'clip-files-cancel');
  };
  await copy(names);
  await p.keyboard.press('Control+v');
  await p.keyboard.press('Control+Shift+v');
  await p.click('#b-clip');
  await p.waitForSelector('#clip-files');
  assert.deepEqual(await grants(), [], 'Neither Paste nor opening the clipboard panel reads copied files');
  await review();
  assert.deepEqual(await p.locator('.clip-files-list bdi').allTextContents(), names);
  assert.match(await p.innerText('#clip-files-summary'), /^파일 2개 · [1-9][0-9]+ MB$/);
  assert.equal(await p.isVisible('#clip-push'), false);
  assert.equal(await p.locator('.clip-files-list li > span').count(), 2);
  assert.ok((await p.innerText('#clip-files-target')).length > '에 파일 보내기'.length);
  await geometry(p);
  await shot(p, 'copied-files');
  await p.keyboard.press('Enter');
  await p.waitForFunction(() => !TD.$('#clip-files-review'));
  assert.deepEqual(await grants(), ['prepare_copied_files', 'discard_copied_files']);
  await review();
  await copy(['replacement.txt']);
  await p.click('#clip-files-send');
  await p.getByText(/클립보드가 바뀌었습니다/).first().waitFor();
  assert.deepEqual(await p.evaluate(() => TD.ipc.listSessionTransfers(new URLSearchParams(location.search).get('sessionId'))), []);

  await copy(Array.from({ length: 9 }, (_, i) => 'report-' + i + '.pdf'));
  await p.click('#clip-files');
  await p.getByText(/최대 8개 파일/).first().waitFor();
  assert.equal(await p.locator('#clip-files-review').count(), 0);
  await copy(names);
  await review();
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'desktopHeld'));
  await p.waitForFunction(() => !TD.viewerState().canInput && !TD.$('#clip-files-review'));
  await p.evaluate(() => TD.mock.simulateDesktop(null, 'ready'));
  await p.waitForFunction(() => TD.viewerState().canInput);
  assert.equal((await grants()).filter(x => x === 'send_copied_files').length, 1);

  // A delayed native reply must not populate a reopened popover.
  await p.evaluate(() => {
    const prepare = TD.ipc.prepareCopiedFiles;
    TD.ipc.prepareCopiedFiles = async id => {
      TD.ipc.prepareCopiedFiles = prepare;
      const reply = await prepare(id);
      return new Promise(resolve => { window.finishRead = () => resolve(reply); });
    };
  });
  if (!await p.isVisible('#clpop')) await p.click('#b-clip');
  await p.click('#clip-files');
  await p.waitForFunction(() => !!window.finishRead);
  assert.equal(await p.evaluate(() => document.activeElement.id), 'clip-files');
  await p.keyboard.press('Escape');
  await p.waitForSelector('#clpop', { state: 'hidden' });
  const before = (await grants()).length;
  await p.click('#b-clip');
  await p.evaluate(() => window.finishRead());
  await p.waitForFunction(n => calls.filter(c => c.endsWith('_copied_files')).length > n, before);
  assert.equal((await grants()).at(-1), 'discard_copied_files');
  assert.equal(await p.locator('#clip-files-review').count(), 0);
  await review();
  await p.evaluate(async () => {
    const sessionId = new URLSearchParams(location.search).get('sessionId');
    const snapshot = await TD.ipc.getSessionInfo(sessionId, 1);
    TD.mock.emit('tailnet://desktop-state', { sessionId, desktop: 'default', displayState: 'ready',
      controllable: true, uipiBlocked: false, epoch: snapshot.epoch + 1 });
  });
  await p.waitForFunction(() => !TD.$('#clip-files-review'));
  assert.equal((await grants()).at(-1), 'discard_copied_files');
  await review();
  // Complete the native rejection only after the popover was closed and reopened.
  await p.evaluate(() => {
    const send = TD.ipc.sendCopiedFiles;
    TD.ipc.sendCopiedFiles = (sessionId, ticket) => {
      TD.ipc.sendCopiedFiles = send;
      return new Promise((resolve, reject) => {
        window.refuse = async () => {
          await TD.ipc.discardCopiedFiles(sessionId, ticket);
          reject('File transfer busy');
        };
      });
    };
  });
  await p.click('#clip-files-send');
  assert.equal(await p.evaluate(() => document.activeElement.id), 'clip-files');
  await p.keyboard.press('Escape');
  await p.click('#b-clip');
  assert.equal(await p.getAttribute('#clip-files', 'aria-busy'), 'true');
  await p.focus('#clip-files');
  const reads = (await grants()).length;
  await p.keyboard.press('Enter');
  assert.equal((await grants()).length, reads, 'A second confirmation cannot start during dispatch');
  await p.evaluate(() => window.refuse());
  await p.getByText('다른 파일을 전송 중입니다', { exact: true }).first().waitFor();
  await p.waitForSelector('#clip-files[aria-busy=false]');
  await p.keyboard.press('Escape');
  await p.keyboard.press('Control+Alt+Space');
  await p.fill('#qpal input', '복사한 파일 보내기');
  await p.click('#qpal [data-viewer-command=copiedFiles]');
  await p.waitForSelector('#clip-files-review');
  assert.equal(await p.locator('#file-received:visible').count(), 0);
  await p.click('#clip-files-send');
  await p.waitForSelector('#file-received[aria-selected=true]');
  await p.waitForFunction(() => TD.$$('#received-list .frow').length === 2);
  const sent = await p.innerText('#received-list');
  for (const name of names) assert.ok(sent.includes(name));
  assert.ok(!sent.includes('replacement.txt'));
  assert.equal((await grants()).filter(x => x === 'send_copied_files').length, 2);
  await p.context().close();
  console.log('Copied files: explicit preview, cancellation, changed selection, limits, held desktop, late answer and confirmed uploads passed.');
}

async function automaticQuality(browser) {
  for (const language of ['ko', 'en', 'zh', 'ja']) {
    const p = await open(browser, { language, width: 420, height: 440, prefs: { defaultQuality: 'auto' } });
    await p.click('#b-q');
    const auto = p.locator('#pop-opts [data-v=auto]');
    assert.match(await auto.getAttribute('data-tip'), /60/);
    const peer = await p.evaluate(async () => {
      const id = TD.params().get('sessionId');
      const initial = await TD.ipc.getViewerMetrics(id, 1);
      TD.ipc.getViewerMetrics = async () => ({ ...initial, rttMs: 8, effectiveQuality: 'auto', effectiveFps: 60 });
      return (await TD.ipc.getSessionInfo(id, 1)).peerId;
    });
    await p.waitForFunction(() => {
      const current = TD.$('#effective-quality').innerText;
      return current.includes('60') && current.includes(TD.$('#pop-opts [data-v=auto]').innerText.trim());
    });
    await p.evaluate(() => {
      const read = TD.ipc.getViewerMetrics;
      TD.ipc.getViewerMetrics = async (...args) => ({ ...await read(...args), rttMs: 300, effectiveQuality: 'lowBandwidth', effectiveFps: 20 });
    });
    await p.click('#remember-peer-quality');
    await p.waitForFunction(() => TD.$('#effective-quality').innerText.includes('20'));
    assert.ok(await p.isVisible('#effective-quality'));
    assert.equal(await auto.getAttribute('aria-checked'), 'true');
    await shot(p, 'automatic-quality-' + language);
    assert.equal(await p.evaluate(id => TD.peerSetting('td.peerQuality', id), peer), 'auto');
    await geometry(p);
    await p.click('#pop-opts [data-v=sharpText]');
    await p.waitForSelector('#pop-opts [data-v=sharpText][aria-checked=true]');
    assert.ok(await p.isHidden('#effective-quality'));
    assert.deepEqual(await p.evaluate(() => TD.i18n.missing), [], language);
    await p.context().close();
  }
}

async function videoDecoderSecurityHardening(browser) {
  const p = await open(browser, { monitors: 1, params: '&hevc=1' });
  const result = await p.evaluate(async () => {
    const queue = [];
    const decoders = [];
    let nextOutputDims = null;
    let closedBadFrames = 0;
    let now = performance.now();
    const origNow = performance.now.bind(performance);
    performance.now = () => now;
    const origVD = window.VideoDecoder, origChunk = window.EncodedVideoChunk;
    const origPoll = TD.ipc.pollViewerFrame;
    const tick = () => new Promise(resolve => setTimeout(resolve, 15));

    const makeVideo = (codec, w, h, key = true, rc = 0) => {
      const payload = new Uint8Array([0, 0, 0, 1, codec === 4 ? 0x26 : 0x65, 0x01]);
      const buf = new ArrayBuffer(34 + rc * 24 + payload.length), dv = new DataView(buf);
      dv.setBigUint64(0, 10n);
      dv.setUint32(8, 1);
      dv.setUint32(12, w);
      dv.setUint32(16, h);
      dv.setBigUint64(20, 100n);
      dv.setUint8(28, codec);
      dv.setUint8(29, key ? 1 : 0);
      dv.setUint32(30, rc);
      new Uint8Array(buf, 34 + rc * 24).set(payload);
      return buf;
    };
    const makeRaw1x1 = () => {
      const buf = new ArrayBuffer(62), dv = new DataView(buf);
      for (const off of [8, 12, 16, 30, 42, 46]) dv.setUint32(off, 1);
      dv.setUint8(28, TD.frame.CODEC.RAW);
      dv.setUint8(29, 1);
      dv.setUint32(54, 4);
      new Uint8Array(buf, 58).set([10, 20, 30, 255]);
      return buf;
    };

    window.EncodedVideoChunk = class { constructor(init) { Object.assign(this, init); } };
    window.VideoDecoder = class {
      constructor(init) { this.init = init; this.state = 'unconfigured'; this.decodeQueueSize = 0; decoders.push(this); }
      configure(cfg) { this.cfg = cfg; this.state = 'configured'; }
      decode() {
        const dims = nextOutputDims;
        if (!dims) return;
        const f = document.createElement('canvas');
        f.displayWidth = dims[0];
        f.displayHeight = dims[1];
        if (dims[3]) {
          f.codedWidth = dims[3][0];
          f.codedHeight = dims[3][1];
        }
        f.width = Math.min(dims[0], 16);
        f.height = Math.min(dims[1], 16);
        f.close = () => { if (dims[2]) closedBadFrames++; };
        this.init.output(f);
      }
      close() { this.state = 'closed'; }
    };
    TD.ipc.pollViewerFrame = async () => queue.shift() || new ArrayBuffer(0);
    const feed = async (buf) => { queue.push(buf); TD.mock.simulateFrameReady(1); await tick(); };

    try {
      // 1) Annex-B with rect_count > 0 fails closed in parseFrame without allocating rects.
      let h264RectErr = '', hevcRectErr = '';
      try { TD.frame.parseFrame(makeVideo(TD.frame.CODEC.H264, 1280, 720, true, 1)); } catch (e) { h264RectErr = e.message; }
      try { TD.frame.parseFrame(makeVideo(TD.frame.CODEC.HEVC, 1280, 720, true, 1)); } catch (e) { hevcRectErr = e.message; }

      // 2) Legitimate 1280x720 H.264 frame sizes canvas cleanly.
      const canvas = TD.$('.pane canvas.rc');
      nextOutputDims = [1280, 720, false];
      await feed(makeVideo(TD.frame.CODEC.H264, 1280, 720, true));
      await new Promise(requestAnimationFrame);
      const ok1280 = [canvas.width, canvas.height];

      // 3) Oversized SPS (16384x16384), SPS-cropped oversized coded surface (8192x4320 -> 1280x720),
      //    and mismatched SPS (1920x1080) on 1280x720 header must immediately close VideoFrame,
      //    never resize canvas, and accumulate backoff even when 1x1 Raw frames are interleaved.
      nextOutputDims = [16384, 16384, true];
      await feed(makeVideo(TD.frame.CODEC.H264, 1280, 720, true));
      const afterOversize = [canvas.width, canvas.height, closedBadFrames, decoders.at(-1).cfg.hardwareAcceleration];

      // Interleave 1x1 Raw frame (closes p.video) then send SPS-cropped 8K coded surface -> must switch to prefer-software!
      await feed(makeRaw1x1());
      nextOutputDims = [1280, 720, true, [8192, 4320]];
      await feed(makeVideo(TD.frame.CODEC.H264, 1280, 720, true));
      const after2ndBad = [canvas.width, canvas.height, closedBadFrames];

      // Interleave another 1x1 Raw frame -> 3rd H.264 decoder MUST start at prefer-software (accelIndex=1)
      // and on 3rd failure MUST enter backoff (200ms) even after another 1x1 Raw frame!
      await feed(makeRaw1x1());
      nextOutputDims = [1920, 1080, true];
      await feed(makeVideo(TD.frame.CODEC.H264, 1280, 720, true));
      const accelAfterRaw = decoders.at(-1).cfg.hardwareAcceleration;

      // Interleave 1x1 Raw while backed off -> next H.264 keyframe at same timestamp must NOT spawn a decoder!
      await feed(makeRaw1x1());
      const countBeforeHeld = decoders.length;
      nextOutputDims = [1280, 720, false];
      await feed(makeVideo(TD.frame.CODEC.H264, 1280, 720, true));
      const countWhileHeld = decoders.length;

      // 4) After backoff expires, a legitimate resolution update (wire header + SPS = 1920x1080) succeeds!
      now += 250;
      nextOutputDims = [1920, 1080, false];
      await feed(makeVideo(TD.frame.CODEC.H264, 1920, 1080, true));
      await new Promise(requestAnimationFrame);
      const ok1920 = [canvas.width, canvas.height];

      // 5) HEVC errors interleaved with 1x1 Raw frames still accumulate and lock HEVC on 3rd error!
      nextOutputDims = [4096, 2160, true];
      await feed(makeVideo(TD.frame.CODEC.HEVC, 1920, 1080, true));
      await feed(makeRaw1x1());
      await feed(makeVideo(TD.frame.CODEC.HEVC, 1920, 1080, true));
      await feed(makeRaw1x1());
      const lockedBefore3rd = TD.viewerState().hevcFallbackLocked;
      await feed(makeVideo(TD.frame.CODEC.HEVC, 1920, 1080, true));
      const lockedAfter3rd = TD.viewerState().hevcFallbackLocked;

      // 6) Saturated decoder retired by DesktopStateChanged epoch bump must respect recreate cooldown!
      now += 6000;
      nextOutputDims = null;
      await feed(makeVideo(TD.frame.CODEC.H264, 1920, 1080, true));
      decoders.at(-1).decodeQueueSize = TD.frame.MAX_DECODE_QUEUE;
      const countBeforeEpoch = decoders.length;
      const sessionId = TD.params().get('sessionId');
      TD.mock.emit('tailnet://desktop-state', {
        sessionId, desktop: 'default', displayState: 'ready', controllable: true, uipiBlocked: false, epoch: 99,
      });
      await feed(makeVideo(TD.frame.CODEC.H264, 1920, 1080, true));
      const countDuringEpochCooldown = decoders.length;

      return {
        h264RectErr, hevcRectErr, ok1280, afterOversize, after2ndBad, accelAfterRaw,
        countBeforeHeld, countWhileHeld, ok1920, lockedBefore3rd, lockedAfter3rd,
        countBeforeEpoch, countDuringEpochCooldown,
      };
    } finally {
      performance.now = origNow;
      window.VideoDecoder = origVD;
      window.EncodedVideoChunk = origChunk;
      TD.ipc.pollViewerFrame = origPoll;
    }
  });
  assert.match(result.h264RectErr, /annex-b/);
  assert.match(result.hevcRectErr, /annex-b/);
  assert.deepEqual(result.ok1280, [1280, 720]);
  assert.deepEqual(result.afterOversize, [1280, 720, 1, 'prefer-hardware']);
  assert.deepEqual(result.after2ndBad, [1, 1, 2]);
  assert.equal(result.accelAfterRaw, 'prefer-software');
  assert.equal(result.countWhileHeld, result.countBeforeHeld, 'backoff must survive Raw frame interleaving');
  assert.deepEqual(result.ok1920, [1920, 1080]);
  assert.equal(result.lockedBefore3rd, false);
  assert.equal(result.lockedAfter3rd, true, 'HEVC errors must survive Raw frame interleaving and lock on 3rd error');
  assert.equal(result.countDuringEpochCooldown, result.countBeforeEpoch, 'epoch bump on saturated decoder must engage recreate cooldown');
  await p.context().close();
  console.log('Video decoder security hardening: SPS bounds, Raw-interleaved backoff/fallback persistence, and Annex-B rect rejection passed.');
}

(async () => {
  const browser = await launch();
  try {
    for (const run of chosen([edgeBarPlacement, findViewerTools, foldedTransfer, fileSaveConfirmation, peerQualityChoices, peerEdgeSnap, automaticQuality, manualClipboardRerender, manualClipboardReconnect, copiedFiles, remoteTransferReconnect, hiddenViewerReleasesFrames, latePollRestoresBaseline,
      answersAreNews, lateAnswersKeepNewerPrefs, commands, files, remoteReveal, rowDrag, rawPointer, clicksHitThePaintedPixel, sessionLatency, toolbarKeyStartsAtMonitor, cursorSurvivesRecovery, cursorWaitsForItsPane, v12ReconnectAndPointerRegressions, hostCursorBakedFailOpen, hostCursorShapesAndCopyPolish, v131PerfAndUiRegressions, pinnedToolbarLeavesLabels, viewOnlyDropsPendingPaste, lateModeResponseKeepsHostDenial, fileManagerRegressions, fileDrop, deliberateReveal, toolbarIntro, leavingOnPurpose, unconfirmedTransfers, disconnectFails, disconnectNeverAnswers, disconnectWaitEnds, fullscreenRefused, refusedMonitorSwitch, removalSaysSo, virtualDisplayLimits, virtualDisplayBusy, reconnectNotStored, loupeButtonFollowsLens, loupeSaveFails, loupeSavesInTurn, staleTransfersSayRefreshFailed, oldFrameErrorIsIgnored, slowReconnectAnswerIsUsed, startSurvivesListeners, resolutionFollowsMonitor, pendingModeKeepsMonitor, endedCardAboveFiles, filesAboveFullCards, badgeStaysWhileScrolling, monitorBarDrawer, surfaces, preferences, sprint3Regressions, codecWiring, codecPerMonitor, codecFallbackAnswer, videoDecoderSecurityHardening, rebootRecovery, matrix, pauseBlocksFileAndSas], process.env.TND_CONTROLS || undefined)) {
      await run(browser);
      assert.deepEqual(errors, []);
    }
  } catch (e) {
    for (const ctx of browser.contexts()) for (const p of ctx.pages()) {
      console.error(await p.evaluate(() => [TD.viewerState?.(), document.activeElement?.outerHTML.slice(0,120),
        TD.$('#ov')?.className, TD.$('#qa-dock')?.outerHTML.slice(0, 110)]).catch(() => []));
      await shot(p, 'failure').catch(() => {});
    }
    console.error(errors);
    throw e;
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });

// Exercise the production toolbar and commands in a fresh, local Chromium profile.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { origin, launch, context } = require('./browser-support.cjs');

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
  await p.waitForSelector(eye('scale') + '[aria-pressed=true] .i-eye');
  assert.equal(await p.isVisible('#b-scale'), true);
  assert.equal(await p.getAttribute('#b-scale', 'aria-pressed'), 'false');
  const second = await p.locator(eye('scale')).boundingBox();
  assert.ok(Math.abs(second.x - first.x) < 1, 'Visibility column shifted as the toolbar grew');
  await p.click(eye('scale'));
  await p.waitForSelector(eye('scale') + '[aria-pressed=false] .i-eye-off');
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
  assert.equal(await p.locator('#received-list .frow.done .i-copy').count(), 0);
  assert.equal(await p.locator('#received-list .frow.done .fr-acts button').count(), 2);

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
    const result = await page.evaluate(() => [[
      'Too many folder open requests', 'Remote folder open already pending', 'Remote folder open timed out',
      'Unknown transfer', 'Remote folder reveal requires host update',
    ].map(e => TD.ipc.errText(e)).concat([
      '원격 PC에서 파일 위치 열기', '내 PC에서 파일 위치 열기', '내 PC 경로 복사', '원격 PC에서 폴더를 열었습니다',
      '원격 PC 폴더 열기 · 상대 PC 앱을 업데이트하세요', '보기 전용에서는 원격 폴더를 열 수 없습니다', '원격 PC가 잠금/보안 화면입니다',
    ].map(key => TD.t(key))), TD.i18n.missing]);
    assert.ok(result[0].every(text => text && !/[가-힣]/.test(text)), language + JSON.stringify(result[0]));
    assert.deepEqual(result[1], [], language);
    await page.context().close();
  }
  console.log('Remote reveal: sent and received targets, one request per click burst, blocked states, errors and translations passed.');
}

async function rawPointer(browser) {
  const p = await open(browser, { monitors: 1 });
  const box = await p.locator('canvas.rc').boundingBox();
  const x = box.x + box.width / 2, y = box.y + box.height / 2;
  await p.mouse.move(x, y);
  await p.waitForTimeout(50);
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
  // One material: the file manager and the dock wear exactly what the toolbar and its popovers wear.
  const glass = () => p.evaluate(() => ['#tb', '#cpop', '#fcard', '#rail', '#rail-pop', '.perf-values', '#perf-close']
    .map(s => getComputedStyle(TD.$(s)).backgroundColor));
  const colors = await glass();
  assert.deepEqual(await p.evaluate(() =>
    ['#tb', '#handle', '#fcard', '#rail', '#rail-tab', '.perf-values', '#perf-close']
      .filter(s => getComputedStyle(TD.$(s)).backdropFilter !== 'none')), []);
  // The slider spends half its travel on opacity, so its 40% maximum still leaves a readable 0.8.
  assert.ok(colors.every(color => color === colors[0] && /, 0\.8\)$/.test(color)), colors.join('/'));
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
  await p.evaluate(async () => {
    const get = TD.ipc.getUiPreferences;
    const initial = await get();
    TD.ipc.getUiPreferences = () => new Promise(resolve => { window.stale = () => resolve(initial); });
    window.dispatchEvent(new Event('focus'));
    TD.ipc.getUiPreferences = get;
    await TD.ipc.updateUiPreferences({ ...initial, theme: 'light' });
    stale();
  });
  await checkTheme('light', 'light');
  await p.evaluate(async () => TD.ipc.updateUiPreferences({ ...await TD.ipc.getUiPreferences(), theme: 'system' }));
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
    await p.waitForTimeout(40);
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
    assert.equal(notch.rH, 42);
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
          window.__deltaPolled = true;
          const buf = new ArrayBuffer(62), dv = new DataView(buf);
          dv.setUint32(8, mid); dv.setUint32(12, 1280); dv.setUint32(16, 720);
          dv.setUint8(28, 0); // isKeyframe = false
          dv.setUint8(29, 0); // RAW
          return buf;
        }
        return origPoll(sid, mid);
      };
    })();\n`;
    return route.fulfill({ body: hook + source, contentType: 'text/javascript' });
  });
  await pk.goto(origin + '/viewer.html?mock=1&sessionId=sess-keyguard&lang=ko&monitorId=1&monitors=1');
  await pk.waitForFunction(() => window.__deltaPolled && window.__keyReqs >= 2);
  assert.ok((await pk.evaluate(() => window.__keyReqs)) >= 2, 'Non-forced requestKey must fire immediately when performance.now() < 1000');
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

(async () => {
  const browser = await launch();
  try {
    for (const run of [commands, files, remoteReveal, rawPointer, fileManagerRegressions, fileDrop, deliberateReveal, surfaces, preferences, sprint3Regressions, matrix]) {
      if (!process.env.TND_CONTROLS || process.env.TND_CONTROLS === run.name) await run(browser);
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

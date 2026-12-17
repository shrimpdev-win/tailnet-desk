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
  assert.match(await p.innerText('#file-send-hint'), /내 PC 탐색기에서 이 창으로 파일을 끌어 놓거나/);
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
  assert.match(await p.innerText('#file-receive-hint'), /원격 화면에서는 끌어올 수 없습니다/);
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
  const glass = () => p.evaluate(() => ['#tb', '#handle', '#cpop', '#fcard', '#rail', '#rail-pop', '#rail-tab', '.perf-values', '#perf-close']
    .map(s => getComputedStyle(TD.$(s)).backgroundColor));
  const colors = await glass();
  assert.deepEqual(await p.evaluate(() =>
    ['#tb', '#handle', '#fcard', '#rail', '#rail-tab', '.perf-values', '#perf-close']
      .filter(s => getComputedStyle(TD.$(s)).backdropFilter !== 'none')), []);
  assert.ok(colors.every(color => color === colors[0] && /, 0\.6\)$/.test(color)), colors.join('/'));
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
  assert.ok((await glass()).every(color => /, 0\.61\)$/.test(color)));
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
        if (cmd === 'plugin:event|listen') return nextId++;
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
  await ctx2.close();
  console.log('File manager regressions: stage transition, relabel order, and native onDragDrop error visibility passed.');
}

(async () => {
  const browser = await launch();
  try {
    for (const run of [commands, files, fileManagerRegressions, fileDrop, deliberateReveal, surfaces, preferences, matrix]) {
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
